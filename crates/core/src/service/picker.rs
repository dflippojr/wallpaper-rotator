//! Choosing photos: source order, each source's queue and resting, and the
//! random picks that mix the sources.

use std::collections::HashSet;

use anyhow::{anyhow, bail, Context, Result};

use super::hidden::{HiddenPhotos, OnlyHidden};
use super::names::cache_stem;
use super::rotation::wallpaper_from;
use super::{Rest, Service};
use crate::similar::Look;
use crate::source::{unsplash, Candidate, Image, SourceId};
use crate::store::{Set, Wallpaper};
use crate::wallpaper::Display;
use crate::{net, source};

/// How long a source rests after a rate limit, or after another error.
const RATE_LIMIT_REST_SECS: u64 = 20 * 60;
const ERROR_REST_SECS: u64 = 10 * 60;
/// Ask a source for a fresh batch when its best queued photo covers less
/// of the display than this.
const GOOD_ENOUGH: f64 = 0.75;
/// Photos to try from one source before moving on to the next.
const TRIES_PER_SOURCE: usize = 3;
/// Queued candidates kept per source.
const QUEUE_LIMIT: usize = 120;
/// Photos to look at in one rotation, over all displays, to find ones that
/// don't look like a recent photo: the first and two more.
const LOOKS_PER_ROTATION: usize = 3;

/// What the picks of one rotation (or one prefetch) share.
pub(super) struct Round {
    /// Photos not to pick: on screen, prefetched or picked already.
    used: HashSet<String>,
    /// What to tell the user about sources that failed.
    pub(super) notes: Vec<String>,
    /// How many more photos may be downloaded to replace one that looks like
    /// a recent photo.
    spare: usize,
    /// Sources that already gave a new batch.
    asked: HashSet<SourceId>,
}

impl Round {
    pub(super) fn new<'a>(in_use: impl IntoIterator<Item = &'a Set>) -> Self {
        Self {
            used: ids(in_use),
            notes: Vec::new(),
            spare: LOOKS_PER_ROTATION - 1,
            asked: HashSet::new(),
        }
    }
}

/// The IDs of every photo in `sets`.
fn ids<'a>(sets: impl IntoIterator<Item = &'a Set>) -> HashSet<String> {
    sets.into_iter()
        .flat_map(|s| &s.photos)
        .map(|w| w.id.clone())
        .collect()
}
/// How much of a display a photo covers without upscaling, up to 1.0.
/// Unknown sizes count as half.
fn coverage(photo: (u32, u32), size: (u32, u32)) -> f64 {
    if photo.0 == 0 || photo.1 == 0 {
        return 0.5;
    }
    let w = f64::from(photo.0) / f64::from(size.0.max(1));
    let h = f64::from(photo.1) / f64::from(size.1.max(1));
    w.min(h).min(1.0)
}

/// Whether to ask for a fresh batch before using this best queued photo.
fn needs_batch(best: Option<(usize, f64)>) -> bool {
    best.is_none_or(|(_, cover)| cover < GOOD_ENOUGH)
}

impl Service {
    /// Whether a source can be asked at all (it has the key it needs).
    fn usable(&self, source: SourceId) -> bool {
        self.keys().allow(source)
    }

    pub(super) fn can_fetch(&self) -> bool {
        self.config.sources.iter().any(|&s| self.usable(s))
    }

    fn random(&mut self) -> u64 {
        // xorshift64: plenty for shuffling photo sources.
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        x
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = (self.random() % (i as u64 + 1)) as usize;
            items.swap(i, j);
        }
    }

    /// Ticked, usable sources not resting, in random order, then the
    /// favorites folder as a last resort even when it isn't ticked. A source
    /// that gives no batches now counts as resting once its queue has nothing
    /// but `used` photos.
    fn source_order(&mut self, used: &HashSet<String>) -> Vec<SourceId> {
        let now = self.now();
        let mut order: Vec<SourceId> = self
            .config
            .sources
            .clone()
            .into_iter()
            .filter(|&s| self.usable(s))
            .filter(|s| self.resting.get(s).is_none_or(|rest| rest.left(now) == 0))
            .filter(|&s| !self.gives_no_batch(s) || self.best_queued(s, (1, 1), used).is_some())
            .collect();
        order.dedup();
        self.shuffle(&mut order);
        if !order.contains(&SourceId::Favorites) {
            order.push(SourceId::Favorites);
        }
        order
    }

    /// How long to leave a source alone after this error.
    fn rest_after(&self, e: &anyhow::Error) -> Rest {
        Rest {
            since: self.now(),
            secs: if net::is_rate_limited(e) {
                RATE_LIMIT_REST_SECS
            } else {
                ERROR_REST_SECS
            },
        }
    }

    fn rest(&mut self, source: SourceId, e: &anyhow::Error) {
        self.resting.insert(source, self.rest_after(e));
        if e.is::<OnlyHidden>() {
            self.all_hidden.insert(source);
        } else {
            self.all_hidden.remove(&source);
        }
    }

    /// One photo at `size`. If it looks like a recent one, others are tried
    /// while the round allows; if they all do, the one whose look-alike is
    /// longest ago is used, so a small collection keeps rotating.
    ///
    /// The photos passed over stay in the cache folder until the cleanup that
    /// follows every rotation and prefetch.
    pub(super) fn photo_for(
        &mut self,
        size: (u32, u32),
        display: Option<Display>,
        round: &mut Round,
    ) -> Result<Wallpaper> {
        let mut photo = self.any_photo(size, &display, round)?;
        let mut best: Option<(usize, Look, Wallpaper)> = None;
        loop {
            let look = match Look::read(&photo.file) {
                Ok(look) => look,
                Err(e) => {
                    self.log(&format!("could not compare {}: {e:#}", photo.id));
                    if best.is_some() {
                        break;
                    }
                    return Ok(photo);
                }
            };
            // Favorites are the user's own choice: remembered, never skipped.
            let alike = match photo.source {
                SourceId::Favorites => None,
                _ => self.state.recent.last_like(&look),
            };
            let Some(ago) = alike else {
                self.state.recent.add(&look);
                return Ok(photo);
            };
            self.log(&format!(
                "{} looks like the photo {} before it",
                photo.id,
                ago + 1
            ));
            if best.as_ref().is_none_or(|(oldest, ..)| ago > *oldest) {
                best = Some((ago, look, photo));
            }
            let another = if round.spare > 0 {
                round.spare -= 1;
                self.another_photo(size, &display, round)
            } else {
                None
            };
            match another {
                Some(next) => photo = next,
                None => break,
            }
        }
        let (_, look, photo) = best.context("no photo was kept")?;
        self.state.recent.add(&look);
        Ok(photo)
    }

    /// One photo at `size`, from the first source that can give one.
    fn any_photo(
        &mut self,
        size: (u32, u32),
        display: &Option<Display>,
        round: &mut Round,
    ) -> Result<Wallpaper> {
        let mut first_error = None;
        for source in self.source_order(&round.used) {
            // Favorites fill in quietly when they weren't asked for.
            let ticked = self.config.sources.contains(&source);
            match self.photo_from(source, size, display, round) {
                Ok(photo) => return Ok(photo),
                Err(e) => {
                    self.log(&format!("{} skipped: {e:#}", source.name()));
                    if ticked {
                        self.rest(source, &e);
                        let note = if net::is_rate_limited(&e) {
                            format!("{} is rate-limited", source.name())
                        } else if e.is::<OnlyHidden>() {
                            e.to_string()
                        } else {
                            format!("{} failed", source.name())
                        };
                        if !round.notes.contains(&note) {
                            round.notes.push(note);
                        }
                        first_error.get_or_insert(e);
                    }
                }
            }
        }
        Err(first_error.unwrap_or_else(|| {
            let now = self.now();
            let wait = self
                .resting
                .values()
                .chain(self.no_batches.values())
                .map(|rest| rest.left(now))
                .filter(|&left| left > 0)
                .min()
                .unwrap_or(0)
                .div_ceil(60);
            anyhow!("every photo source is resting after an error; trying again in {wait} min")
        }))
    }

    /// A photo to use instead of one that looks like a recent one, or `None`
    /// if there is nothing better than what the round already has. Only
    /// ticked sources, no photo twice, and a source that fails is no news to
    /// the user: there is a photo to show.
    fn another_photo(
        &mut self,
        size: (u32, u32),
        display: &Option<Display>,
        round: &mut Round,
    ) -> Option<Wallpaper> {
        for source in self.source_order(&round.used) {
            if !self.config.sources.contains(&source) {
                continue;
            }
            let changed = self.drop_deleted_favorites(source);
            let best = self.best_queued(source, size, &round.used);
            if (changed || needs_batch(best)) && !round.asked.contains(&source) {
                if let Err(e) = self.new_batch(source, size, round) {
                    self.log(&format!("{} skipped: {e:#}", source.name()));
                    self.rest(source, &e);
                    continue;
                }
            }
            let Some((index, _)) = self.best_queued(source, size, &round.used) else {
                continue;
            };
            match self.download(source, index, size, display, round) {
                Ok(photo) => return Some(photo),
                Err(e) => self.log(&format!("no other photo from {}: {e:#}", source.name())),
            }
        }
        None
    }

    /// The best-fitting queued photo from `source` (refilling the queue
    /// when nothing fits well), downloaded at `size`.
    fn photo_from(
        &mut self,
        source: SourceId,
        size: (u32, u32),
        display: &Option<Display>,
        round: &mut Round,
    ) -> Result<Wallpaper> {
        // A folder that lost files may have gained some.
        let changed = self.drop_deleted_favorites(source);
        let mut refilled = false;
        let mut offered_hidden = false;
        let mut tries = 0;
        let mut failed = None;
        loop {
            let best = self.best_queued(source, size, &round.used);
            if !refilled && (changed || needs_batch(best)) {
                offered_hidden = self.new_batch(source, size, round)?;
                refilled = true;
                continue;
            }
            // A small pool (a few favorites, say) may have nothing unused
            // left: repeat one rather than fail, preferring one that isn't
            // on screen right now. Not while the source gives no batches:
            // there may be more, and other sources can fill in.
            let repeat = !self.gives_no_batch(source);
            let best = best.or_else(|| {
                if !repeat {
                    return None;
                }
                let on_screen = ids(&self.state.current);
                self.best_queued(source, size, &on_screen)
                    .or_else(|| self.best_queued(source, size, &HashSet::new()))
            });
            let Some((index, _)) = best else {
                if offered_hidden {
                    return Err(OnlyHidden(source).into());
                }
                return Err(failed.unwrap_or_else(|| anyhow!("{} had no photos", source.name())));
            };
            match self.download(source, index, size, display, round) {
                Ok(photo) => return Ok(photo),
                Err(e) => {
                    tries += 1;
                    if net::is_rate_limited(&e) || tries >= TRIES_PER_SOURCE {
                        return Err(e);
                    }
                    failed = Some(e);
                }
            }
        }
    }

    /// Whether `source` is known to give no new batch for now.
    fn gives_no_batch(&self, source: SourceId) -> bool {
        self.no_batches
            .get(&source)
            .is_some_and(|rest| rest.left(self.now()) > 0)
    }

    /// Asks `source` for a new batch if it may be asked. Fails only if that
    /// leaves nothing to pick: queued photos do without. Returns whether the
    /// batch offered hidden photos.
    fn new_batch(&mut self, source: SourceId, size: (u32, u32), round: &mut Round) -> Result<bool> {
        round.asked.insert(source);
        let queued = self.best_queued(source, size, &round.used).is_some();
        if self.gives_no_batch(source) {
            if !queued {
                bail!("{} is resting after an error", source.name());
            }
            return Ok(false);
        }
        match self.refill(source, size) {
            Err(e) if queued => {
                self.log(&format!("no new photos from {}: {e:#}", source.name()));
                // The favorites folder is free to list again at any time.
                if source != SourceId::Favorites {
                    self.no_batches.insert(source, self.rest_after(&e));
                }
                Ok(false)
            }
            done => done,
        }
    }

    /// Takes favorites whose file is gone off the queue, and returns whether
    /// there were any. A deleted file is the user's doing, not a failed try.
    fn drop_deleted_favorites(&mut self, source: SourceId) -> bool {
        let Some(queue) = self.state.queue.get_mut(&source) else {
            return false;
        };
        let before = queue.len();
        queue.retain(|c| !matches!(&c.image, Image::File { path } if !path.exists()));
        queue.len() < before
    }

    /// Takes the photo at `index` off `source`'s queue and downloads it.
    fn download(
        &mut self,
        source: SourceId,
        index: usize,
        (width, height): (u32, u32),
        display: &Option<Display>,
        round: &mut Round,
    ) -> Result<Wallpaper> {
        let candidate = self
            .state
            .queue
            .get_mut(&source)
            .map(|q| q.remove(index))
            .context("queue changed")?;
        round.used.insert(candidate.id.clone());
        let file = self.paths.images_dir.join(format!(
            "{}-{width}x{height}.jpg",
            cache_stem(&candidate.id)
        ));
        match source::fetch_image(&self.http, &candidate, width, height, &file) {
            Ok(()) => Ok(wallpaper_from(candidate, file, display.clone())),
            Err(e) => {
                self.log(&format!("skipped {}: {e:#}", candidate.id));
                Err(e)
            }
        }
    }

    /// The queued photo that covers `size` best, leaving out the `used` and
    /// the hidden ones. Every pick goes through here.
    fn best_queued(
        &self,
        source: SourceId,
        size: (u32, u32),
        used: &HashSet<String>,
    ) -> Option<(usize, f64)> {
        let queue = self.state.queue.get(&source)?;
        let hidden = HiddenPhotos::of(&self.state.hidden);
        queue
            .iter()
            .enumerate()
            .filter(|(_, c)| !used.contains(&c.id) && !hidden.contains(c))
            .map(|(i, c)| (i, coverage((c.width, c.height), size)))
            .fold(None, |best, (i, cover)| match best {
                Some((_, b)) if b >= cover => best,
                _ => Some((i, cover)),
            })
    }

    /// Asks `source` for a new batch and queues the photos it didn't have,
    /// without the hidden ones. Returns whether it offered any of those.
    fn refill(&mut self, source: SourceId, (width, height): (u32, u32)) -> Result<bool> {
        let keys = self.keys();
        // Unsplash topics resolve once and are cached in the state.
        let topic_ids = match source {
            SourceId::Unsplash => self.topic_ids(&keys.unsplash)?,
            _ => Vec::new(),
        };
        let random = self.random();
        let favorites_dir = self.favorites_dir();
        let request = source::Request {
            http: &self.http,
            keys: &keys,
            query: &self.config.query,
            topic_ids: &topic_ids,
            collections: &self.config.collections,
            username: &self.config.username,
            size: (width, height),
            today: self.now(),
            favorites_dir: &favorites_dir,
            pexels_pages: self.state.pexels_pages,
            random,
        };
        let source::Batch {
            candidates: batch,
            pexels_pages,
        } = source::batch(source, &request)?;
        self.state.pexels_pages = pexels_pages;
        let offered = batch.len();
        let batch = HiddenPhotos::of(&self.state.hidden).without(batch);
        let offered_hidden = batch.len() < offered;
        let mut fresh: Vec<Candidate> = {
            let queued: HashSet<&str> = self
                .state
                .queue
                .get(&source)
                .into_iter()
                .flatten()
                .map(|c| c.id.as_str())
                .collect();
            batch
                .into_iter()
                .filter(|c| !queued.contains(c.id.as_str()))
                .collect()
        };
        self.shuffle(&mut fresh);
        let queue = self.state.queue.entry(source).or_default();
        queue.extend(fresh);
        let excess = queue.len().saturating_sub(QUEUE_LIMIT);
        queue.drain(..excess);
        self.save_state();
        Ok(offered_hidden)
    }

    fn topic_ids(&mut self, key: &str) -> Result<Vec<String>> {
        let c = &self.config;
        if unsplash::selection(&c.query, &c.collections, &c.username) != unsplash::Selection::Topics
        {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for topic in self.config.topics.clone() {
            let id = match self.state.topic_ids.get(&topic) {
                Some(id) => id.clone(),
                None => {
                    let id = unsplash::topic_id(&self.http, key, &topic)?;
                    self.state.topic_ids.insert(topic, id.clone());
                    id
                }
            };
            ids.push(id);
        }
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::test_support::{photo, screen, service};
    use crate::source::tests::png;

    #[test]
    fn small_unsplash_pool_prefers_photos_outside_the_current_set() {
        for each in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut svc = service(dir.path());
            let screens = [screen("1", 100, 100), screen("2", 100, 100)];
            let current = photo(&svc, "current", each.then(|| screens[0].clone()));
            svc.state.current = Some(Set::single(current));
            let image = png(dir.path(), "image.png", 100, 100);
            let candidate = |id: &str| Candidate {
                source: SourceId::Unsplash,
                id: id.into(),
                width: 100,
                height: 100,
                author: String::new(),
                author_url: String::new(),
                photo_url: String::new(),
                preview_url: String::new(),
                location: None,
                description: None,
                color: None,
                image: Image::File {
                    path: image.clone(),
                },
                track_url: None,
            };
            svc.config.access_key = "unused-test-key".into();
            svc.state.queue.insert(
                SourceId::Unsplash,
                vec![candidate("current"), candidate("other"), candidate("third")],
            );
            let (next, _) = svc.fetch(&screens, each).unwrap();
            assert!(next.photos.iter().all(|w| w.id != "current"));
            let ids: HashSet<_> = next.photos.iter().map(|w| &w.id).collect();
            assert_eq!(ids.len(), next.photos.len());
        }
    }

    /// Five photos wait, all like one shown before: three are looked at, and
    /// of those the one whose look-alike is longest ago is used.
    #[test]
    fn of_three_look_alikes_the_one_seen_longest_ago_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let mut svc = service(dir.path());
        svc.config.access_key = "unused-test-key".into();
        let waiting = [2, 1, 3, 0, 4].map(|number: u32| {
            let path = dir.path().join(format!("{number}.png"));
            let image = image::RgbImage::from_fn(320, 180, |x, y| {
                let (x, y, n) = (x as f32 / 32.0, y as f32 / 32.0, number as f32 + 1.0);
                let light = (x * n.sqrt()).sin() + (y * 1.7 + n * x.cos()).cos();
                image::Rgb([(light * 60.0 + 125.0) as u8; 3])
            });
            image.save(&path).unwrap();
            let image = Image::File { path };
            crate::source::tests::candidate(SourceId::Unsplash, &number.to_string(), image)
        });
        for number in 0..5 {
            let look = Look::read(&dir.path().join(format!("{number}.png"))).unwrap();
            assert_eq!(svc.state.recent.last_like(&look), None);
            svc.state.recent.add(&look);
        }
        svc.state.queue.insert(SourceId::Unsplash, waiting.to_vec());

        let mut round = Round::new(None);
        let photo = svc.photo_for((160, 90), None, &mut round).unwrap();

        assert_eq!(photo.id, "1", "2, 1 and 3 were looked at");
        assert_eq!(svc.state.queue[&SourceId::Unsplash].len(), 2);
        let look = Look::read(&photo.file).unwrap();
        assert_eq!(svc.state.recent.last_like(&look), Some(0), "remembered");
    }

    /// #121: what a failed batch leaves to pick from is the queue without the
    /// hidden photos and the ones in use.
    #[test]
    fn a_failed_batch_never_brings_back_a_hidden_photo() {
        let dir = tempfile::tempdir().unwrap();
        let mut svc = service(dir.path());
        // Nothing answers there, and the photos are files.
        svc.http = net::Http::with_bases([("Pexels", "http://127.0.0.1:1".into())].into());
        svc.config.sources = vec![SourceId::Pexels];
        svc.config.pexels_key = "unused-test-key".into();
        let path = png(dir.path(), "image.png", 400, 300);
        let queue = ["hidden", "current", "free"].map(|id| {
            let image = Image::File { path: path.clone() };
            crate::source::tests::candidate(SourceId::Pexels, id, image)
        });
        svc.state.queue.insert(SourceId::Pexels, queue.to_vec());
        svc.state.current = Some(Set::single(photo(&svc, "current", None)));
        svc.state.hidden = vec![crate::store::HiddenPhoto {
            source: SourceId::Pexels,
            id: "hidden".into(),
        }];
        let screens = [screen("1", 1000, 700)];

        let (set, notes) = svc.fetch(&screens, false).unwrap();
        assert_eq!(set.photos[0].id, "free");
        assert!(notes.is_empty(), "{notes:?}");
        assert!(svc.fetch(&screens, false).is_err(), "nothing else to use");
    }

    #[test]
    fn coverage_prefers_photos_that_fill_the_display() {
        let monitor = (3840, 2160);
        assert_eq!(coverage((6000, 4000), monitor), 1.0);
        assert!((coverage((1920, 1080), monitor) - 0.5).abs() < 1e-9);
        assert_eq!(coverage((0, 0), monitor), 0.5);
    }
}
