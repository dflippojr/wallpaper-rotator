//! Telling when a new photo looks almost the same as a recent one.
//!
//! Each photo leaves a [`Fingerprint`]: for neighbouring patches of an 8 by 8
//! grid, which one is brighter (a difference hash, across and down), plus the
//! photo's shape and average tint. That is 19 bytes, and no image can be made
//! from it. [`Recent`] keeps the last [`RECENT_LIMIT`].
//!
//! The same photo can come back cropped to another screen, or cropped higher
//! or lower by another site. An old fingerprint can't be cropped again, but
//! the new photo is at hand in full ([`Look`]). So the old grid is laid over
//! it at each place such a crop could have come from, and only the part both
//! photos show is compared.
//!
//! Plain skies and gradients agree on most patches by chance, so a match is
//! judged against how many patches two unrelated photos with as many brighter
//! ones would differ in. A photo too plain to tell apart matches nothing.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use image::{ImageReader, RgbImage};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Fingerprints kept; the oldest go first.
pub const RECENT_LIMIT: usize = 200;

/// Patches along each side of the grid.
const GRID: usize = 8;
/// Steps from one patch to the next: across in the low half of the bits,
/// down in the high half.
const STEPS: usize = 2 * GRID * GRID;
const ACROSS: u128 = (1 << (GRID * GRID)) - 1;
/// A photo is reduced to this many points a side before it is compared.
const SIDE: usize = 128;

// The numbers behind these are in the pull request for #108; the test
// `the_limit_separates_the_same_photo_from_others` prints them again.

/// Patches closer in brightness than this (of 255) aren't compared: JPEG
/// noise decides which one is brighter.
const CLEAR_STEP: f32 = 1.0;
/// Two photos look alike when they differ in at most this share of the steps
/// unrelated photos would differ in.
const LIMIT: f32 = 0.3;
/// Steps added to the difference, so a match needs some detail to rest on.
const DOUBT: f32 = 2.0;
/// How far apart (of 255) the average tints of two alike photos can be.
const TINT_LIMIT: f32 = 18.0;
/// The same between an upright and a wide photo. Two such crops share only a
/// third of the picture, so there is less to go by.
const DOUBT_TURNED: f32 = 3.0;
const TINT_LIMIT_TURNED: f32 = 12.0;
/// How far off the middle a crop is looked for, as a share of the photo's
/// side, and in what steps.
const REACH: f32 = 0.3;
const REACH_STEP: f32 = 0.04;

/// What is kept of a photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    /// One bit per step: whether the second patch is brighter.
    brighter: u128,
    /// Width to height, see [`shape_of`].
    shape: u8,
    /// Average blue and red difference from grey, around 128.
    tint: [u8; 2],
}

/// Characters one fingerprint takes in the saved state, 6 bits each.
const TEXT_LEN: usize = 26;
const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

impl Fingerprint {
    fn to_bytes(self) -> [u8; 19] {
        let mut bytes = [0; 19];
        bytes[..16].copy_from_slice(&self.brighter.to_be_bytes());
        bytes[16] = self.shape;
        bytes[17..].copy_from_slice(&self.tint);
        bytes
    }

    fn write(self, text: &mut String) {
        for six in self.to_bytes().chunks(3).flat_map(|three| {
            let bits = (0..3).fold(0, |bits, i| {
                bits << 8 | u32::from(three.get(i).copied().unwrap_or(0))
            });
            (0..=three.len()).map(move |i| bits >> (18 - 6 * i) & 63)
        }) {
            text.push(char::from(DIGITS[six as usize]));
        }
    }

    /// `None` unless `text` is exactly what [`write`](Self::write) gives.
    fn read(text: &[u8]) -> Option<Self> {
        let mut bytes = Vec::with_capacity(TEXT_LEN);
        for four in text.chunks(4) {
            let bits = (0..4).try_fold(0u32, |bits, i| {
                let six = match four.get(i) {
                    Some(c) => DIGITS.iter().position(|d| d == c)?,
                    None => 0,
                };
                Some(bits << 6 | six as u32)
            })?;
            bytes.extend_from_slice(&bits.to_be_bytes()[1..four.len()]);
        }
        let bytes: [u8; 19] = bytes.try_into().ok()?;
        let (brighter, rest) = bytes.split_first_chunk::<16>()?;
        let read = Self {
            brighter: u128::from_be_bytes(*brighter),
            shape: rest[0],
            tint: [rest[1], rest[2]],
        };
        // The last character has 4 bits to spare, which are always 0.
        let mut written = String::with_capacity(TEXT_LEN);
        read.write(&mut written);
        (written.as_bytes() == text).then_some(read)
    }

    /// Whether a photo seen like this at some place is the same picture.
    fn matches(&self, seen: &Seen, turned: bool) -> bool {
        let n = |bits: u128| bits.count_ones() as f32;
        let differ = n((self.brighter ^ seen.brighter) & seen.clear);
        // What chance would give, from how many steps go brighter in each.
        // Across and down apart: a sky gets brighter downwards in any photo.
        let by_chance: f32 = [ACROSS, !ACROSS]
            .map(|half| {
                let clear = seen.clear & half;
                let (all, old, new) =
                    (n(clear), n(self.brighter & clear), n(seen.brighter & clear));
                (old * (all - new) + new * (all - old)) / all.max(1.0)
            })
            .iter()
            .sum();
        let doubt = if turned { DOUBT_TURNED } else { DOUBT };
        differ + doubt <= LIMIT * by_chance
    }
}

/// Width to height as a byte, in steps of about 2 %.
fn shape_of(aspect: f32) -> u8 {
    (aspect.log2() * 32.0 + 128.0).round().clamp(0.0, 255.0) as u8
}

fn aspect_of(shape: u8) -> f32 {
    ((f32::from(shape) - 128.0) / 32.0).exp2()
}

/// The steps an old photo's grid finds in a new photo at one place.
struct Seen {
    /// Steps inside the photo and large enough to trust.
    clear: u128,
    brighter: u128,
}

/// A rectangle on a photo whose own sides run from 0 to 1.
#[derive(Clone, Copy)]
struct Frame {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

const WHOLE: Frame = Frame {
    x: 0.0,
    y: 0.0,
    w: 1.0,
    h: 1.0,
};

impl Frame {
    /// The part of this frame that `part` is of the whole.
    fn part(self, part: Frame) -> Frame {
        Frame {
            x: self.x + part.x * self.w,
            y: self.y + part.y * self.h,
            w: part.w * self.w,
            h: part.h * self.h,
        }
    }

    /// Inside the photo, give or take rounding in the shape.
    fn on_photo(self) -> bool {
        const SLOP: f32 = 0.01;
        self.x >= -SLOP
            && self.y >= -SLOP
            && self.x + self.w <= 1.0 + SLOP
            && self.y + self.h <= 1.0 + SLOP
    }
}

/// A new photo, reduced to what comparing it needs.
pub struct Look {
    /// For each point, the brightness of all points above and left of it, so
    /// the average of any patch takes four look-ups.
    sums: Vec<f32>,
    aspect: f32,
    tint: [f32; 2],
}

impl Look {
    /// Reads a downloaded photo. The decoded image is freed again before this
    /// returns.
    pub fn read(file: &Path) -> Result<Self> {
        let photo = ImageReader::open(file)
            .and_then(|r| r.with_guessed_format())
            .with_context(|| format!("could not open {}", file.display()))?
            .decode()
            .with_context(|| format!("could not read the image in {}", file.display()))?;
        Ok(Self::of(&photo.into_rgb8()))
    }

    fn of(photo: &RgbImage) -> Self {
        let small = image::imageops::thumbnail(photo, SIDE as u32, SIDE as u32);
        let mut sums = vec![0.0; (SIDE + 1) * (SIDE + 1)];
        let mut tint = [0.0; 2];
        for y in 0..SIDE {
            let mut row = 0.0;
            for x in 0..SIDE {
                let [r, g, b] = small.get_pixel(x as u32, y as u32).0.map(f32::from);
                let luma = 0.299 * r + 0.587 * g + 0.114 * b;
                tint[0] += (b - luma) * 0.564;
                tint[1] += (r - luma) * 0.713;
                row += luma;
                sums[(y + 1) * (SIDE + 1) + x + 1] = sums[y * (SIDE + 1) + x + 1] + row;
            }
        }
        Self {
            sums,
            aspect: photo.width().max(1) as f32 / photo.height().max(1) as f32,
            tint: tint.map(|t| t / (SIDE * SIDE) as f32 + 128.0),
        }
    }

    /// The brightness of everything above and left of (`x`, `y`).
    fn sum(&self, x: f32, y: f32) -> f32 {
        let point = |v: f32| {
            let v = v.clamp(0.0, 1.0) * SIDE as f32;
            let i = (v as usize).min(SIDE - 1);
            (i, v - i as f32)
        };
        let ((x, right), (y, down)) = (point(x), point(y));
        let at = |x: usize, y: usize| self.sums[y * (SIDE + 1) + x];
        let across = |y| at(x, y) * (1.0 - right) + at(x + 1, y) * right;
        across(y) * (1.0 - down) + across(y + 1) * down
    }

    fn brightness(&self, f: Frame) -> f32 {
        let (right, low) = (f.x + f.w, f.y + f.h);
        let total =
            self.sum(right, low) - self.sum(f.x, low) - self.sum(right, f.y) + self.sum(f.x, f.y);
        total / (f.w * f.h * (SIDE * SIDE) as f32)
    }

    /// Lays the grid over this photo at `frame`.
    fn seen_at(&self, frame: Frame) -> Seen {
        let mut seen = Seen {
            clear: 0,
            brighter: 0,
        };
        // One more patch than steps along the way the steps go.
        let (along, beside) = (1.0 / (GRID + 1) as f32, 1.0 / GRID as f32);
        for i in 0..STEPS {
            let cell = i % (GRID * GRID);
            let patch = |n: usize| {
                let (a, b) = (n as f32 * along, (cell / GRID) as f32 * beside);
                let (x, y, w, h) = if i < GRID * GRID {
                    (a, b, along, beside)
                } else {
                    (b, a, beside, along)
                };
                frame.part(Frame { x, y, w, h })
            };
            let (one, two) = (patch(cell % GRID), patch(cell % GRID + 1));
            if one.on_photo() && two.on_photo() {
                let step = self.brightness(two) - self.brightness(one);
                seen.clear |= u128::from(step.abs() >= CLEAR_STEP) << i;
                seen.brighter |= u128::from(step > 0.0) << i;
            }
        }
        seen
    }

    fn fingerprint(&self) -> Fingerprint {
        Fingerprint {
            brighter: self.seen_at(WHOLE).brighter,
            shape: shape_of(self.aspect),
            tint: self.tint.map(|t| t.round() as u8),
        }
    }

    /// What a photo of shape `old` could show of this one, if it is the same.
    fn views(&self, old: u8) -> Vec<Seen> {
        places(aspect_of(old), self.aspect)
            .into_iter()
            .map(|frame| self.seen_at(frame))
            .collect()
    }

    fn like(&self, old: &Fingerprint, views: &[Seen]) -> bool {
        let turned = (aspect_of(old.shape) < 1.0) != (self.aspect < 1.0);
        let limit = if turned {
            TINT_LIMIT_TURNED
        } else {
            TINT_LIMIT
        };
        self.tint
            .iter()
            .zip(old.tint)
            .all(|(new, old)| (new - f32::from(old)).abs() <= limit)
            && views.iter().any(|seen| old.matches(seen, turned))
    }
}

/// Everywhere a photo with aspect ratio `old` could lie on one with ratio
/// `new`, if both were cropped from one original of a usual shape: one of
/// them from the middle, the other from there or to a side.
fn places(old: f32, new: f32) -> Vec<Frame> {
    // The crops themselves too: neither may have lost anything.
    let mut originals = vec![old, new];
    if old.max(new) >= 1.0 {
        originals.extend([4.0 / 3.0, 3.0 / 2.0, 16.0 / 9.0]);
    }
    if old.min(new) < 1.0 {
        originals.extend([3.0 / 4.0, 2.0 / 3.0, 9.0 / 16.0]);
    }
    let shifts = |slack: f32| {
        let n = (slack / REACH_STEP).ceil() as i32;
        (-n..=n).map(move |i| slack * i as f32 / n.max(1) as f32)
    };
    let mut places = Vec::new();
    for original in originals {
        // The largest crop of each shape, from an original 1 high.
        let crop = |aspect: f32| (aspect.min(original), (original / aspect).min(1.0));
        let ((old_w, old_h), (new_w, new_h)) = (crop(old), crop(new));
        let slack = |old: f32, new: f32, full: f32| ((full - old.min(new)) / 2.0 / new).min(REACH);
        let (w, h) = (old_w / new_w, old_h / new_h);
        for dx in shifts(slack(old_w, new_w, original)) {
            for dy in shifts(slack(old_h, new_h, 1.0)) {
                places.push(Frame {
                    x: (1.0 - w) / 2.0 + dx,
                    y: (1.0 - h) / 2.0 + dy,
                    w,
                    h,
                });
            }
        }
    }
    places
}

/// The fingerprints of the last [`RECENT_LIMIT`] photos, oldest first.
///
/// Saved as one string. Anything in it that isn't a fingerprint is left out
/// when it is read, so damage here never costs the rest of the state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Recent(Vec<Fingerprint>);

impl Recent {
    /// Adds a photo as the newest.
    pub fn add(&mut self, photo: &Look) {
        self.0.push(photo.fingerprint());
        self.trim();
    }

    fn trim(&mut self) {
        let excess = self.0.len().saturating_sub(RECENT_LIMIT);
        self.0.drain(..excess);
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// How many photos ago one that looks like `photo` was last added: 0 for
    /// the newest, `None` if none does.
    pub fn last_like(&self, photo: &Look) -> Option<usize> {
        // Most of the list has the shape of one of the user's few screens.
        let mut views = HashMap::new();
        self.0.iter().rev().position(|old| {
            let views = views
                .entry(old.shape)
                .or_insert_with(|| photo.views(old.shape));
            photo.like(old, views)
        })
    }
}

impl Serialize for Recent {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut text = String::with_capacity(self.0.len() * TEXT_LEN);
        for fingerprint in &self.0 {
            fingerprint.write(&mut text);
        }
        s.serialize_str(&text)
    }
}

impl<'de> Deserialize<'de> for Recent {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let saved = serde_json::Value::deserialize(d)?;
        let text = saved.as_str().unwrap_or_default().as_bytes();
        let mut recent = Self(
            text.chunks(TEXT_LEN)
                .filter_map(Fingerprint::read)
                .collect(),
        );
        recent.trim();
        Ok(recent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alloc_probe::{live, unwatch, watch};
    use crate::source::write_jpeg;
    use image::codecs::jpeg::JpegEncoder;
    use image::imageops::{crop_imm, resize, FilterType};
    use image::Rgb;

    /// Set to measure more scenes and a 4K photo, in a release build:
    /// `SIMILAR_REPORT=1 cargo test --release -p rotator-core similar -- --nocapture`
    fn report() -> bool {
        std::env::var_os("SIMILAR_REPORT").is_some()
    }

    struct Dice(u64);

    impl Dice {
        /// From `low` to `high`.
        fn roll(&mut self, low: f32, high: f32) -> f32 {
            // splitmix64
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut x = self.0;
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            low + (high - low) * ((x ^ (x >> 31)) >> 40) as f32 / (1u64 << 24) as f32
        }

        fn color(&mut self, low: f32, high: f32) -> [f32; 3] {
            [0; 3].map(|_| self.roll(low, high))
        }
    }

    /// A generated landscape, 3:2 like most cameras: a sky with a sun over
    /// ridges that get darker towards the front, and things standing in it.
    fn scene(seed: u64) -> RgbImage {
        const W: u32 = 240;
        const H: u32 = 160;
        let mut dice = Dice(seed.wrapping_mul(7919));
        let (top, low) = (dice.color(20.0, 200.0), dice.color(90.0, 250.0));
        let sun = [0.1, 0.05, 0.03].map(|least| dice.roll(least, least * 9.0));
        let ridges: Vec<_> = (0..dice.roll(2.0, 5.0) as usize)
            .map(|i| {
                let waves = [2.0, 5.0, 11.0]
                    .map(|f| (dice.roll(f * 0.5, f * 1.5), dice.roll(0.0, 6.3), 0.16 / f));
                let shade = 1.0 - 0.2 * i as f32;
                let color = dice.color(30.0, 190.0).map(|c| c * shade);
                (
                    0.35 + 0.17 * i as f32 + dice.roll(-0.08, 0.08),
                    waves,
                    color,
                )
            })
            .collect();
        let things: Vec<_> = (0..dice.roll(3.0, 14.0) as usize)
            .map(|_| {
                let (x, y) = (dice.roll(0.0, 1.5), dice.roll(0.3, 1.0));
                let (w, h) = (dice.roll(0.01, 0.12), dice.roll(0.03, 0.2));
                (x, y, w, h, dice.color(0.0, 255.0))
            })
            .collect();
        RgbImage::from_fn(W, H, |px, py| {
            let (x, y) = (px as f32 / H as f32, py as f32 / H as f32);
            let mut color = [0, 1, 2].map(|i| top[i] + (low[i] - top[i]) * y);
            if (x - sun[0] * 1.5).hypot(y - sun[1]) < sun[2] {
                color = [250.0, 240.0, 210.0];
            }
            for (height, waves, shade) in &ridges {
                let edge: f32 = waves.iter().map(|(f, at, a)| a * (f * x + at).sin()).sum();
                if y > height + edge {
                    color = shade.map(|c| c * (1.2 - 0.5 * y));
                }
            }
            for (tx, ty, w, h, paint) in &things {
                if ((x - tx) / w).powi(2) + ((y - ty) / h).powi(2) < 1.0 {
                    color = *paint;
                }
            }
            let grain = (px.wrapping_mul(7919) ^ py.wrapping_mul(104_729)) % 9;
            Rgb(color.map(|c| (c + grain as f32 - 4.0).clamp(0.0, 255.0) as u8))
        })
    }

    /// `photo` as a site would send it: cropped to `aspect` (`off` the middle,
    /// -1 to 1), scaled to `width` and saved as a JPEG of this quality.
    fn sent(photo: &RgbImage, aspect: f32, off: f32, width: u32, quality: u8) -> Look {
        let (w, h) = (photo.width() as f32, photo.height() as f32);
        let (cw, ch) = (w.min(h * aspect), h.min(w / aspect));
        let at = |spare: f32| (spare / 2.0 * (1.0 + off)) as u32;
        let cut = crop_imm(photo, at(w - cw), at(h - ch), cw as u32, ch as u32).to_image();
        let height = (width as f32 / aspect).round() as u32;
        let sized = resize(&cut, width, height, FilterType::Triangle);
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, quality)
            .encode_image(&sized)
            .unwrap();
        Look::of(&image::load_from_memory(&jpeg).unwrap().into_rgb8())
    }

    fn like(new: &Look, old: &Look) -> bool {
        let old = old.fingerprint();
        new.like(&old, &new.views(old.shape))
    }

    const WIDE: f32 = 16.0 / 9.0;
    const UPRIGHT: f32 = 9.0 / 16.0;

    /// The numbers behind the limits: the same photo at another size, JPEG
    /// quality and crop is found, and other photos aren't.
    #[test]
    fn the_limit_separates_the_same_photo_from_others() {
        let count = if report() { 300 } else { 24 };
        let scenes: Vec<RgbImage> = (1..=count).map(scene).collect();
        let pairs = scenes.len() * (scenes.len() - 1);
        let mut results = Vec::new();
        for (was, shapes) in [
            (WIDE, &[WIDE, 1.6, 21.0 / 9.0, 1.5, UPRIGHT][..]),
            (UPRIGHT, &[UPRIGHT]),
        ] {
            let old: Vec<Fingerprint> = scenes
                .iter()
                .map(|s| sent(s, was, 0.0, 240, 90).fingerprint())
                .collect();
            for &shape in shapes {
                // Off the middle too, unless hardly anything would be shared.
                let offs: &[f32] = if shape < 1.0 {
                    &[0.0]
                } else {
                    &[0.0, -0.8, 0.8]
                };
                let (mut missed, mut wrong) = (0, 0);
                for (i, s) in scenes.iter().enumerate() {
                    for &off in offs {
                        let new = sent(s, shape, off, 160, 40);
                        let views = new.views(old[i].shape);
                        missed += usize::from(!new.like(&old[i], &views));
                        if off == 0.0 {
                            let alike = |j: &usize| *j != i && new.like(&old[*j], &views);
                            wrong += (0..old.len()).filter(alike).count();
                        }
                    }
                }
                let same = scenes.len() * offs.len();
                let missed = 100.0 * missed as f64 / same as f64;
                let wrong = 100.0 * wrong as f64 / pairs as f64;
                println!(
                    "shape {shape:.2} against {was:.2}: {missed:.2} % of {same} copies missed, \
                     {wrong:.4} % of {pairs} other pairs taken for the same"
                );
                results.push((was, shape, missed, wrong));
            }
        }
        for (was, shape, missed, wrong) in results {
            let turned = (was < 1.0) != (shape < 1.0);
            let most = if turned { 45.0 } else { 3.0 };
            assert!(missed <= most, "{shape} against {was}: {missed} % missed");
            assert!(wrong <= 0.2, "{shape} against {was}: {wrong} % wrong");
        }
    }

    /// The next photo of a series: the camera moved a little and it got darker.
    #[test]
    fn the_next_photo_of_a_series_is_alike() {
        let found = (1..=20)
            .filter(|&seed| {
                let first = scene(seed);
                let mut next = crop_imm(&first, 7, 3, 230, 154).to_image();
                next.pixels_mut()
                    .for_each(|p| p.0 = p.0.map(|c| (f32::from(c) * 0.92) as u8));
                like(
                    &sent(&next, WIDE, 0.0, 240, 85),
                    &sent(&first, WIDE, 0.0, 240, 85),
                )
            })
            .count();
        assert!(found >= 17, "{found} of 20");
    }

    #[test]
    fn the_same_picture_in_other_colors_is_another_photo() {
        let day = scene(3);
        let mut dusk = day.clone();
        dusk.pixels_mut()
            .for_each(|p| p.0[2] = (f32::from(p.0[2]) * 0.4) as u8);
        let (day, dusk) = (
            sent(&day, WIDE, 0.0, 240, 90),
            sent(&dusk, WIDE, 0.0, 240, 90),
        );
        assert!(like(&day, &day));
        assert!(!like(&dusk, &day));
    }

    /// Nothing tells two plain walls or two clear skies apart, so neither is
    /// ever a reason to skip a photo.
    #[test]
    fn a_plain_photo_matches_nothing() {
        let flat = Look::of(&RgbImage::from_pixel(320, 180, Rgb([30, 90, 160])));
        let sky = Look::of(&RgbImage::from_fn(320, 180, |_, y| Rgb([y as u8, 90, 160])));
        let photo = sent(&scene(1), WIDE, 0.0, 240, 90);
        for (new, old) in [
            (&flat, &flat),
            (&sky, &sky),
            (&photo, &flat),
            (&flat, &photo),
            (&photo, &sky),
        ] {
            assert!(!like(new, old));
        }
        // The smallest and thinnest images are no trouble either.
        for (w, h) in [(1, 1), (4000, 1), (1, 4000)] {
            let odd = Look::of(&RgbImage::from_pixel(w, h, Rgb([200, 10, 10])));
            assert!(!like(&odd, &photo) && !like(&photo, &odd), "{w}x{h}");
        }
    }

    #[test]
    fn the_newest_look_alike_counts_and_the_oldest_are_dropped() {
        let looks: Vec<Look> = (1..=3)
            .map(|s| sent(&scene(s), WIDE, 0.0, 240, 90))
            .collect();
        let mut recent = Recent::default();
        assert!(recent.is_empty());
        assert_eq!(recent.last_like(&looks[0]), None);
        for i in [0, 1, 0, 2] {
            recent.add(&looks[i]);
        }
        assert_eq!(recent.last_like(&looks[0]), Some(1));
        assert_eq!(recent.last_like(&looks[1]), Some(2));

        for _ in 0..RECENT_LIMIT - 2 {
            recent.add(&looks[2]);
        }
        assert_eq!(recent.len(), RECENT_LIMIT);
        assert_eq!(recent.last_like(&looks[1]), None, "the oldest went first");
        assert_eq!(recent.last_like(&looks[0]), Some(RECENT_LIMIT - 1));
    }

    #[test]
    fn a_full_list_is_saved_in_a_few_kilobytes_and_read_back() {
        let mut dice = Dice(1);
        let mut recent = Recent::default();
        for _ in 0..RECENT_LIMIT {
            let mut half = || u128::from(dice.roll(0.0, 1e6).to_bits()) * 0x1_0000_0001_0001;
            recent.0.push(Fingerprint {
                brighter: half() << 64 | half(),
                shape: half() as u8,
                tint: [half() as u8, half() as u8],
            });
        }
        let saved = serde_json::to_string(&recent).unwrap();
        println!("{RECENT_LIMIT} fingerprints: {} bytes saved", saved.len());
        assert_eq!(saved.len(), RECENT_LIMIT * TEXT_LEN + 2);
        let read: Recent = serde_json::from_str(&saved).unwrap();
        assert_eq!(read, recent);

        // One damaged character costs one fingerprint; a cut end, the last.
        let damaged = saved.replacen(|c: char| c.is_ascii_alphanumeric(), "?", 1);
        let read: Recent = serde_json::from_str(&damaged).unwrap();
        assert_eq!(read.0, recent.0[1..]);
        // So does one whose spare bits are set: "_" is all ones.
        let spare = format!("{}_\"", &saved[..saved.len() - 2]);
        let read: Recent = serde_json::from_str(&spare).unwrap();
        assert_eq!(read.0, recent.0[..RECENT_LIMIT - 1]);
        let cut = format!("{}\"", &saved[..saved.len() - 5]);
        let read: Recent = serde_json::from_str(&cut).unwrap();
        assert_eq!(read.0, recent.0[..RECENT_LIMIT - 1]);
        // Too many, by hand or from a later version: the newest are kept.
        let twice = format!("{}{}", &saved[..saved.len() - 1], &saved[1..]);
        let read: Recent = serde_json::from_str(&twice).unwrap();
        assert_eq!(read, recent);
    }

    /// What the check adds to a prefetch: one decoded copy of the photo, gone
    /// again when it returns, and the time printed here.
    #[test]
    fn looking_at_a_photo_holds_one_decoded_copy_of_it() {
        let (w, h) = if report() { (3840, 2160) } else { (640, 360) };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("photo.jpg");
        write_jpeg(&resize(&scene(1), w, h, FilterType::Triangle), &file).unwrap();
        let mut recent = Recent::default();
        // The worst case: nothing matches, and every screen shape is there.
        for i in 0..RECENT_LIMIT {
            let aspect = [WIDE, 1.6, 1.5, UPRIGHT][i % 4];
            recent.add(&sent(&scene(2 + i as u64 % 8), aspect, 0.0, 160, 90));
        }

        watch(w as usize * h as usize * 3);
        let start = std::time::Instant::now();
        let look = Look::read(&file).unwrap();
        let read = start.elapsed();
        let left = live();
        let copies = unwatch();
        let start = std::time::Instant::now();
        let found = recent.last_like(&look);
        println!(
            "{w}x{h}: read in {read:?}, compared with {RECENT_LIMIT} in {:?}",
            start.elapsed()
        );
        assert_eq!((copies, left), (1, 0), "full-size buffers made, and left");
        assert_eq!(found, None);
        assert!(Look::read(&dir.path().join("none.jpg")).is_err());
    }
}
