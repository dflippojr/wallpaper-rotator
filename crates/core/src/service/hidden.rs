//! "Never show this again": the hidden list, and which photos it covers.
//!
//! The list itself is in the saved state ([`State::hidden`]); the picker asks
//! [`HiddenPhotos`] before it queues or picks a photo.
//!
//! [`State::hidden`]: crate::store::State::hidden

use std::collections::HashSet;
use std::fmt;

use super::favorites::{older_name, saved_name};
use super::names::{hashed_id, safe_name};
use super::Service;
use crate::source::{favorites, Candidate, SourceId};
use crate::store::HiddenPhoto;

/// The hidden list, ready to look photos up in.
///
/// A photo saved to favorites is there under another ID, but it is still the
/// same photo: hiding either one covers both.
pub(super) struct HiddenPhotos<'a> {
    listed: HashSet<(SourceId, &'a str)>,
    /// The same photos with the ID as a favorite's file name spells it: whole
    /// or with a hash, and, in names from before #114, cut or with characters
    /// replaced. Two photos can share such an older name, and then nothing
    /// tells which one the file is, so hiding either covers it.
    as_saved: HashSet<(SourceId, String)>,
}

impl<'a> HiddenPhotos<'a> {
    pub(super) fn of(list: &'a [HiddenPhoto]) -> Self {
        Self {
            listed: list.iter().map(|h| (h.source, h.id.as_str())).collect(),
            as_saved: list
                .iter()
                .flat_map(|h| [safe_name(&h.id), hashed_id(&h.id)].map(|id| (h.source, id)))
                .collect(),
        }
    }

    pub(super) fn contains(&self, photo: &Candidate) -> bool {
        self.covers(photo.source, &photo.author, &photo.id)
    }

    fn covers(&self, source: SourceId, author: &str, id: &str) -> bool {
        if self.listed.contains(&(source, id)) {
            return true;
        }
        if source == SourceId::Favorites {
            return favorites::saved_photo(id)
                .is_some_and(|(source, id)| self.as_saved.contains(&(source, id.to_string())));
        }
        [saved_name, older_name].iter().any(|name| {
            let copy = favorites::id_of(&name(source, author, id));
            self.listed.contains(&(SourceId::Favorites, copy.as_str()))
        })
    }

    /// `batch` without the hidden photos.
    pub(super) fn without(&self, mut batch: Vec<Candidate>) -> Vec<Candidate> {
        batch.retain(|c| !self.contains(c));
        batch
    }
}

/// A source had nothing to pick because the user has hidden what it offered.
/// It rests like one that failed, so it isn't asked again and again.
#[derive(Debug)]
pub(super) struct OnlyHidden(pub(super) SourceId);

impl fmt::Display for OnlyHidden {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} offered only photos you've hidden", self.0.name())
    }
}

impl std::error::Error for OnlyHidden {}

impl Service {
    /// Puts the current photo at `index` on the hidden list and replaces it.
    pub(super) fn hide(&mut self, index: usize, id: &str) {
        let shown = self
            .state
            .current
            .as_ref()
            .and_then(|set| set.photos.get(index))
            .filter(|w| w.id == id)
            .map(|w| HiddenPhoto {
                source: w.source,
                id: w.id.clone(),
            });
        let Some(photo) = shown else {
            self.notice = Some("The wallpaper had already changed, so nothing was hidden".into());
            self.publish();
            return;
        };
        self.log(&format!("hidden: {} ({})", photo.id, photo.source.name()));
        self.notice = Some(if photo.source == SourceId::Favorites {
            "Hidden. The file stays in your favorites.".into()
        } else {
            "Hidden. It won't be shown again.".into()
        });
        self.state.hide(photo.clone());
        self.last_hidden = Some(photo);
        self.drop_hidden();
        // Before the rotation, which saves and cleans up only if it succeeds.
        self.save_state();
        self.cleanup();
        self.rotate_and_prefetch(Some(index));
    }

    /// Takes hidden photos out of the queues and the prefetched set, whose
    /// other photos stay; the prefetch fills the gaps.
    fn drop_hidden(&mut self) {
        let hidden = HiddenPhotos::of(&self.state.hidden);
        for queue in self.state.queue.values_mut() {
            queue.retain(|c| !hidden.contains(c));
        }
        if let Some(next) = &mut self.state.next {
            let before = next.photos.len();
            next.photos
                .retain(|w| !hidden.covers(w.source, &w.author, &w.id));
            if next.photos.len() < before {
                next.spanned = None;
            }
            if next.photos.is_empty() {
                self.state.next = None;
            }
        }
    }

    /// Takes the photo hidden last off the list. It can be picked again; it
    /// doesn't come back on screen by itself.
    pub(super) fn undo_hide(&mut self, id: &str) {
        let Some(photo) = self.last_hidden.take_if(|h| h.id == id) else {
            return;
        };
        self.state.hidden.retain(|h| *h != photo);
        self.unhid("Undone. That photo can be shown again.");
    }

    pub(super) fn clear_hidden(&mut self) {
        self.state.hidden.clear();
        self.last_hidden = None;
        self.unhid("Hidden photos can be shown again.");
    }

    /// Photos left the hidden list: sources that had only hidden ones to
    /// offer can be asked again.
    fn unhid(&mut self, notice: &str) {
        self.notice = Some(notice.into());
        if !self.all_hidden.is_empty() {
            self.error = None;
            for source in self.all_hidden.drain() {
                self.resting.remove(&source);
            }
            self.last_failed_fetch = 0;
        }
        self.save_state();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::tests::candidate;
    use crate::source::Image;

    fn photo(source: SourceId, id: &str) -> Candidate {
        let url = String::new();
        candidate(source, id, Image::Full { url })
    }

    /// The favorite that saving `photo` makes.
    fn copy_of(photo: &Candidate) -> Candidate {
        let name = saved_name(photo.source, &photo.author, &photo.id);
        self::photo(SourceId::Favorites, &favorites::id_of(&name))
    }

    fn listed(photo: &Candidate) -> [HiddenPhoto; 1] {
        [HiddenPhoto {
            source: photo.source,
            id: photo.id.clone(),
        }]
    }

    #[test]
    fn a_long_title_and_its_saved_copy_are_hidden_together_and_no_other_photo_is() {
        let title =
            "A panoramic view of the old harbour and the lighthouse at sunset in late autumn";
        for (one, other) in [
            (
                format!("{title}, part 1.jpg"),
                format!("{title}, part 2.jpg"),
            ),
            ("山".repeat(90) + "1.jpg", "山".repeat(90) + "2.jpg"),
            ("Bridge (north).jpg".into(), "Bridge [north].jpg".into()),
        ] {
            let one = photo(SourceId::Daily, &format!("commons-{one}"));
            let other = photo(SourceId::Daily, &format!("commons-{other}"));
            // Whichever of the two is hidden, the photo or its copy.
            for hidden in [&one, &copy_of(&one)] {
                let list = listed(hidden);
                let hidden = HiddenPhotos::of(&list);
                assert!(hidden.contains(&one), "{}", one.id);
                assert!(hidden.contains(&copy_of(&one)), "{}", one.id);
                assert!(!hidden.contains(&other), "{}", other.id);
                assert!(!hidden.contains(&copy_of(&other)), "{}", other.id);
            }
        }
    }

    /// Before #114 a long ID was cut at 80 characters and nothing told the
    /// rest apart. Those files and hidden entries are still there.
    #[test]
    fn copies_saved_under_the_older_names_are_still_covered() {
        let long = "x".repeat(100);
        for (id, older) in [
            (
                format!("commons-{long}.jpg"),
                format!("fav-Ann - daily-commons-{}.jpg", &long[..72]),
            ),
            (
                "commons-Bridge (north).jpg".into(),
                "fav-Ann - daily-commons-Bridge _north_.jpg.jpg".into(),
            ),
        ] {
            let original = photo(SourceId::Daily, &id);
            let copy = photo(SourceId::Favorites, &older);
            assert!(HiddenPhotos::of(&listed(&original)).contains(&copy), "{id}");
            assert!(HiddenPhotos::of(&listed(&copy)).contains(&original), "{id}");
        }
    }
}
