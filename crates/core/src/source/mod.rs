//! Where photos come from. Each source turns one request into a batch of
//! [`Candidate`]s; the worker queues them, picks ones that fit each display
//! and downloads each at that display's size.

pub mod daily;
pub mod favorites;
pub mod pexels;
pub mod unsplash;
pub mod wallhaven;

use std::fs;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use serde::{Deserialize, Serialize};

use crate::config::Keys;
use crate::net::{part_path, Http};
use crate::probe::{Fixture, Probe, ProbeArgs};
use crate::store;

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum SourceId {
    #[default]
    Unsplash,
    Pexels,
    Wallhaven,
    /// Picture-of-the-day feeds: Bing and Wikimedia Commons.
    Daily,
    Favorites,
}

impl SourceId {
    pub const ALL: [SourceId; 5] = [
        SourceId::Unsplash,
        SourceId::Pexels,
        SourceId::Wallhaven,
        SourceId::Daily,
        SourceId::Favorites,
    ];

    pub fn name(self) -> &'static str {
        spec(self).name
    }

    /// Used in favorite file names, so a saved photo's credit can be rebuilt.
    pub fn key(self) -> &'static str {
        spec(self).slug
    }
}

// ---- The table of sources ----

/// Which saved key a source needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyKind {
    Unsplash,
    Pexels,
}

/// One API a source calls. Errors, the fixture recorder and the live check
/// name it by `name`.
#[derive(Debug)]
pub struct Api {
    pub name: &'static str,
    /// Where it lives, without a trailing slash. A test can send it
    /// elsewhere with [`Http::with_bases`].
    pub base: &'static str,
    /// It answers 403, not 429, when its rate limit is used up.
    pub forbidden_is_rate_limit: bool,
    /// The live check's requests and parser (`live-sources`).
    pub probe: fn(ProbeArgs<'_>) -> Probe<'_>,
    /// The replies `record-fixtures` records for the tests.
    pub fixtures: fn(ProbeArgs<'_>) -> Vec<Fixture>,
}

/// Everything the app knows about one source, apart from how to ask it for
/// photos (see [`batch`]).
#[derive(Debug)]
pub struct Spec {
    pub id: SourceId,
    /// Shown in Settings and in credits.
    pub name: &'static str,
    /// Used in favorite file names; the same as the config's spelling.
    pub slug: &'static str,
    /// The key it needs, if any.
    pub key: Option<KeyKind>,
    /// The APIs it calls (the picture of the day has two).
    pub apis: &'static [Api],
    /// Photo and credit links the app may open in the browser.
    pub link_prefixes: &'static [&'static str],
    /// Origins its popover previews load from. The CSP's `img-src` in
    /// `app/tauri.conf.json` must list exactly these, which a test checks.
    pub preview_hosts: &'static [&'static str],
    /// Its credit names a photographer, not the site or a file.
    pub credits_a_person: bool,
}

pub const UNSPLASH: Api = Api {
    name: "Unsplash",
    base: "https://api.unsplash.com",
    // Unsplash answers 403 when the hourly limit is used up.
    forbidden_is_rate_limit: true,
    probe: unsplash::probe,
    fixtures: unsplash::fixtures,
};
pub const PEXELS: Api = Api {
    name: "Pexels",
    base: "https://api.pexels.com",
    forbidden_is_rate_limit: false,
    probe: pexels::probe,
    fixtures: pexels::fixtures,
};
pub const WALLHAVEN: Api = Api {
    name: "Wallhaven",
    base: "https://wallhaven.cc",
    forbidden_is_rate_limit: false,
    probe: wallhaven::probe,
    fixtures: wallhaven::fixtures,
};
pub const BING: Api = Api {
    name: "Bing",
    base: "https://www.bing.com",
    forbidden_is_rate_limit: false,
    probe: daily::bing_probe,
    fixtures: daily::bing_fixtures,
};
pub const WIKIMEDIA: Api = Api {
    name: "Wikimedia",
    base: "https://api.wikimedia.org",
    forbidden_is_rate_limit: false,
    probe: daily::wikimedia_probe,
    fixtures: daily::wikimedia_fixtures,
};

/// One row per source, in [`SourceId::ALL`] order.
pub const SPECS: [Spec; 5] = [
    Spec {
        id: SourceId::Unsplash,
        name: UNSPLASH.name,
        slug: "unsplash",
        key: Some(KeyKind::Unsplash),
        apis: &[UNSPLASH],
        link_prefixes: &["https://unsplash.com/", "https://www.unsplash.com/"],
        preview_hosts: &["https://images.unsplash.com", "https://plus.unsplash.com"],
        credits_a_person: true,
    },
    Spec {
        id: SourceId::Pexels,
        name: PEXELS.name,
        slug: "pexels",
        key: Some(KeyKind::Pexels),
        apis: &[PEXELS],
        link_prefixes: &["https://www.pexels.com/"],
        preview_hosts: &["https://images.pexels.com"],
        credits_a_person: true,
    },
    Spec {
        id: SourceId::Wallhaven,
        name: WALLHAVEN.name,
        slug: "wallhaven",
        key: None,
        apis: &[WALLHAVEN],
        link_prefixes: &["https://wallhaven.cc/"],
        preview_hosts: &["https://th.wallhaven.cc"],
        // Search results don't name the uploader.
        credits_a_person: false,
    },
    Spec {
        id: SourceId::Daily,
        name: "Photo of the day",
        slug: "daily",
        key: None,
        apis: &[BING, WIKIMEDIA],
        link_prefixes: &["https://www.bing.com/", "https://commons.wikimedia.org/"],
        preview_hosts: &[
            "https://www.bing.com",
            "https://thumb.wikimedia.org",
            "https://upload.wikimedia.org",
        ],
        credits_a_person: true,
    },
    Spec {
        id: SourceId::Favorites,
        name: "Favorites",
        slug: "favorites",
        key: None,
        apis: &[],
        link_prefixes: &[],
        // Previews are the cached files, which the CSP allows as `asset:`.
        preview_hosts: &[],
        // The credit comes from the file name.
        credits_a_person: false,
    },
];

/// Everything a source may need to make a batch. Each takes what it uses.
pub struct Request<'a> {
    pub http: &'a Http,
    pub keys: &'a Keys,
    pub query: &'a str,
    /// Unsplash topics, already resolved to IDs (the worker caches them).
    pub topic_ids: &'a [String],
    pub collections: &'a [String],
    pub username: &'a str,
    /// The display size, the smallest photo Wallhaven should offer.
    pub size: (u32, u32),
    /// Unix seconds, for the picture of the day.
    pub today: u64,
    pub favorites_dir: &'a Path,
    /// The number of result pages Pexels last reported, if known.
    pub pexels_pages: Option<u64>,
    /// A random number, to pick a Pexels page.
    pub random: u64,
}

/// What one request to a source gave.
pub struct Batch {
    pub candidates: Vec<Candidate>,
    /// The Pexels page count to remember: the request's, or the one a
    /// Pexels search just reported.
    pub pexels_pages: Option<u64>,
}

/// Asks source `id` for a batch of photos.
pub fn batch(id: SourceId, r: &Request<'_>) -> Result<Batch> {
    let mut pexels_pages = r.pexels_pages;
    let candidates = match id {
        SourceId::Unsplash => unsplash::batch(
            r.http,
            &r.keys.unsplash,
            r.query,
            r.topic_ids,
            r.collections,
            r.username,
        )?,
        SourceId::Pexels => {
            let (photos, pages) =
                pexels::batch(r.http, &r.keys.pexels, r.query, r.pexels_pages, r.random)?;
            pexels_pages = Some(pages);
            photos
        }
        SourceId::Wallhaven => wallhaven::batch(r.http, r.query, r.size.0, r.size.1)?,
        SourceId::Daily => daily::batch(r.http, r.today)?,
        SourceId::Favorites => favorites::batch(r.favorites_dir)?,
    };
    Ok(Batch {
        candidates,
        pexels_pages,
    })
}

/// `id`'s row in [`SPECS`].
pub fn spec(id: SourceId) -> &'static Spec {
    // SPECS is in SourceId::ALL order, which a test checks.
    &SPECS[id as usize]
}

/// Every source's APIs, in table order.
pub fn apis() -> impl Iterator<Item = &'static Api> {
    SPECS.iter().flat_map(|s| s.apis)
}

/// The API called `name`.
pub fn api(name: &str) -> Option<&'static Api> {
    apis().find(|a| a.name == name)
}

/// True for a photo or credit link on one of the sources' sites: the only
/// links the popover may open.
pub fn is_source_link(url: &str) -> bool {
    SPECS
        .iter()
        .flat_map(|s| s.link_prefixes)
        .any(|prefix| url.starts_with(prefix))
}

/// Whether a credit for `provider` (a [`WallpaperView`]'s `source`, such as
/// "Unsplash" or "Bing") names a person. Only the sources that never do
/// say no.
///
/// [`WallpaperView`]: crate::service::WallpaperView
pub fn credits_a_person(provider: &str) -> bool {
    !SPECS
        .iter()
        .any(|s| s.name == provider && !s.credits_a_person)
}

/// How to get a candidate's image at a given size.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Image {
    /// The server crops: `{w}` and `{h}` in the URL become the size.
    Sized { url: String },
    /// Download the full image and crop it here.
    Full { url: String },
    /// Wikimedia: `{w}` in the thumbnail URL picks one of the widths the
    /// server allows; `original` is used when it's smaller anyway.
    Thumb { template: String, original: String },
    /// A file on disk (favorites); cropped into the cache, never touched.
    File { path: PathBuf },
}

/// A photo a source offered, not downloaded yet.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub source: SourceId,
    pub id: String,
    /// Pixel size, or 0 when the source doesn't say.
    pub width: u32,
    pub height: u32,
    pub author: String,
    pub author_url: String,
    /// The photo's page; the popover's credit links here.
    pub photo_url: String,
    /// Small hotlinked image for the popover; empty for local files.
    pub preview_url: String,
    pub location: Option<String>,
    pub description: Option<String>,
    pub color: Option<String>,
    pub image: Image,
    /// Unsplash: called when the photo becomes a wallpaper.
    #[serde(default)]
    pub track_url: Option<String>,
}

/// Widths Wikimedia serves thumbnails at (others get HTTP 400).
const THUMB_WIDTHS: [u32; 2] = [1920, 3840];

/// Puts `candidate`'s image at exactly `width`x`height` in `dest` (a JPEG).
pub fn fetch_image(
    http: &Http,
    candidate: &Candidate,
    width: u32,
    height: u32,
    dest: &Path,
) -> Result<()> {
    let name = candidate.source.name();
    let original = dest.with_extension("orig.jpg");
    let result = (|| -> Result<()> {
        match (&candidate.image, image_url(candidate, width, height)) {
            (Image::File { path }, _) => crop(path, width, height, dest, false)?,
            (Image::Sized { .. }, Some(url)) => {
                // Not to `dest`: that can be the photo on screen, and it isn't
                // known yet whether this is a photo at all.
                http.download(name, &url, &original)?;
                if image::image_dimensions(&original).ok() == Some((width, height)) {
                    store::rename(&original, dest)?;
                } else {
                    // The server ignored the size.
                    crop(&original, width, height, dest, false)?;
                }
            }
            (image, Some(url)) => {
                http.download(name, &url, &original)?;
                let landscape_only = matches!(image, Image::Full { .. }) && candidate.width == 0;
                crop(&original, width, height, dest, landscape_only)?;
            }
            (_, None) => bail!("{name} gave no image URL"),
        }
        Ok(())
    })();
    let _ = store::remove_file(&original);
    result
}

/// The URL [`fetch_image`] downloads for a `width`x`height` wallpaper, or
/// `None` for a local file.
pub fn image_url(candidate: &Candidate, width: u32, height: u32) -> Option<String> {
    Some(match &candidate.image {
        Image::Sized { url } => url
            .replace("{w}", &width.to_string())
            .replace("{h}", &height.to_string()),
        Image::Full { url } => url.clone(),
        Image::Thumb { template, original } => {
            // Wide enough for `width`, and, at the photo's shape, for `height`.
            let needed = match (candidate.width, candidate.height) {
                (w, h) if w > 0 && h > 0 => {
                    let wide = (u64::from(height) * u64::from(w)).div_ceil(u64::from(h));
                    width.max(u32::try_from(wide).unwrap_or(u32::MAX))
                }
                _ => width,
            };
            let step = THUMB_WIDTHS.iter().find(|&&w| w >= needed);
            match step {
                Some(&w) if candidate.width == 0 || candidate.width > w => {
                    template.replace("{w}", &w.to_string())
                }
                _ => original.clone(),
            }
        }
        Image::File { .. } => return None,
    })
}

/// A decoder for the image at `path`, and how the image must be turned to be
/// upright: cameras store the sensor's pixels as they are and say so in an
/// EXIF tag (#110). A tag that can't be read turns nothing.
fn open_image(path: &Path) -> Result<(impl ImageDecoder, Orientation)> {
    let mut decoder = ImageReader::open(path)
        .and_then(|r| r.with_guessed_format())
        .with_context(|| format!("could not open {}", path.display()))?
        .into_decoder()
        .with_context(|| format!("could not read the image in {}", path.display()))?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    Ok((decoder, orientation))
}

/// The width and height of the image at `path` when it is upright, from its
/// header only.
pub(crate) fn upright_size(path: &Path) -> Result<(u32, u32)> {
    let (decoder, orientation) = open_image(path)?;
    let (width, height) = decoder.dimensions();
    Ok(match orientation {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => (height, width),
        Orientation::NoTransforms
        | Orientation::Rotate180
        | Orientation::FlipHorizontal
        | Orientation::FlipVertical => (width, height),
    })
}

/// Decodes the image at `path` and turns it upright.
fn decode_upright(path: &Path) -> Result<DynamicImage> {
    let (mut decoder, orientation) = open_image(path)?;
    let decoded = (|| {
        // As `ImageReader::decode` does: `into_decoder` alone doesn't count
        // the decoded image against the memory limit.
        let mut limits = Limits::default();
        limits.reserve(decoder.total_bytes())?;
        decoder.set_limits(limits)?;
        DynamicImage::from_decoder(decoder)
    })();
    let mut photo =
        decoded.with_context(|| format!("could not read the image in {}", path.display()))?;
    photo.apply_orientation(orientation);
    Ok(photo)
}

/// Turns `src` upright, scales it to cover `width`x`height`, crops the overflow from the
/// middle and writes a JPEG to `dest` (which may be `src`). With
/// `landscape_only`, portrait images are refused: a 16:9 crop of one would
/// keep only a strip.
pub fn crop(src: &Path, width: u32, height: u32, dest: &Path, landscape_only: bool) -> Result<()> {
    let photo = decode_upright(src)?;
    if landscape_only && photo.height() > photo.width() {
        bail!("skipped a portrait image");
    }
    fit_rgb8(photo, width, height, |rgb| write_jpeg(rgb, dest))
}

/// Cuts off most of what [`fit_rgb8`]'s crop would throw away, if that is a
/// lot: the photo is scaled whole before it is cropped, and a 4000x20 strip
/// covers a 4K display only at 432000x2160, 2.8 GB (#116). Half as much again
/// as the display shows stays, so the crop has the same middle and the same
/// neighbouring pixels to blend; an ordinary photo has no more than that and
/// is left as it is.
fn trim_overflow(photo: DynamicImage, width: u32, height: u32) -> DynamicImage {
    let (w, h) = (photo.width(), photo.height());
    // One and a half times the part of a side that is shown, given the other
    // side. The rest is even, so that the middle stays the middle.
    let keep = |side: u32, other: u32, shown: u32, by: u32| {
        let most = (3 * u64::from(other) * u64::from(shown)).div_ceil(2 * u64::from(by.max(1)));
        let most = most.max(1);
        let most = most + (u64::from(side).abs_diff(most) % 2);
        u32::try_from(most).map_or(side, |most| most.min(side))
    };
    let (kept_w, kept_h) = (keep(w, h, width, height), keep(h, w, height, width));
    if (kept_w, kept_h) == (w, h) {
        return photo;
    }
    photo.crop_imm((w - kept_w) / 2, (h - kept_h) / 2, kept_w, kept_h)
}

/// Hands `use_it` the photo as RGB8 at `width`x`height`: scaled to cover that
/// size and cropped from the middle, unless it has that size already. An RGB8
/// photo is moved, not copied. A resized original is freed before `use_it`
/// runs, so the decoded image is not held while the result is used.
pub(crate) fn fit_rgb8<T>(
    photo: DynamicImage,
    width: u32,
    height: u32,
    use_it: impl FnOnce(&image::RgbImage) -> T,
) -> T {
    let rgb = if (photo.width(), photo.height()) == (width, height) {
        photo.into_rgb8()
    } else {
        let photo = trim_overflow(photo, width, height);
        let fitted = photo.resize_to_fill(width, height, FilterType::CatmullRom);
        drop(photo);
        fitted.into_rgb8()
    };
    use_it(&rgb)
}

pub fn write_jpeg(img: &image::RgbImage, dest: &Path) -> Result<()> {
    if let Some(dir) = dest.parent() {
        fs::create_dir_all(dir)?;
    }
    let part = part_path(dest);
    let result = (|| -> Result<()> {
        let mut out = BufWriter::new(store::NewFile::create(&part)?);
        JpegEncoder::new_with_quality(&mut out, 90).encode_image(img)?;
        out.into_inner()?.sync_all()?;
        Ok(())
    })();
    match result {
        Ok(()) => Ok(store::rename(&part, dest)?),
        Err(e) => {
            let _ = store::remove_file(&part);
            Err(e.context("could not write the wallpaper image"))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::alloc_probe::{large_allocations, live, unwatch, watch};
    use image::{DynamicImage, GrayImage, ImageBuffer, Rgb, RgbImage, Rgba, RgbaImage};

    pub fn png(dir: &Path, name: &str, w: u32, h: u32) -> PathBuf {
        let file = dir.join(name);
        RgbImage::from_pixel(w, h, Rgb([10, 120, 200]))
            .save(&file)
            .unwrap();
        file
    }

    pub fn candidate(source: SourceId, id: &str, image: Image) -> Candidate {
        Candidate {
            source,
            id: id.into(),
            width: 400,
            height: 300,
            author: "Ann".into(),
            author_url: String::new(),
            photo_url: String::new(),
            preview_url: String::new(),
            location: None,
            description: None,
            color: None,
            image,
            track_url: None,
        }
    }

    #[test]
    fn the_table_has_one_row_per_source_in_order() {
        assert_eq!(SPECS.map(|s| s.id), SourceId::ALL);
        for id in SourceId::ALL {
            assert_eq!(spec(id).id, id);
            // The file-name key is the config's spelling.
            let config = serde_json::to_value(id).unwrap();
            assert_eq!(config.as_str(), Some(id.key()));
        }
    }

    #[test]
    fn api_names_are_unique_and_found_by_name() {
        let names: Vec<&str> = apis().map(|a| a.name).collect();
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "{names:?}");
        for name in names {
            assert_eq!(api(name).map(|a| a.name), Some(name));
        }
        assert!(api("Photo of the day").is_none());
        assert!(apis().all(|a| a.base.starts_with("https://") && !a.base.ends_with('/')));
    }

    #[test]
    fn links_and_previews_are_https_origins() {
        for s in &SPECS {
            for prefix in s.link_prefixes {
                // A trailing slash, so "https://unsplash.com.evil" is refused.
                assert!(prefix.starts_with("https://") && prefix.ends_with('/'));
            }
            for host in s.preview_hosts {
                assert!(host.starts_with("https://"));
                assert_eq!(host.matches('/').count(), 2, "{host} is an origin");
            }
        }
    }

    #[test]
    fn only_source_sites_can_be_opened() {
        assert!(is_source_link("https://unsplash.com/photos/x?utm_source=a"));
        assert!(is_source_link(
            "https://commons.wikimedia.org/wiki/File:A.jpg"
        ));
        assert!(!is_source_link("https://unsplash.com.example.com/"));
        assert!(!is_source_link("http://unsplash.com/photos/x"));
        assert!(!is_source_link("https://example.com/"));
        assert!(!is_source_link("file:///etc/passwd"));
    }

    #[test]
    fn credits_name_a_person_except_for_wallhaven_and_favorites() {
        for provider in ["Unsplash", "Pexels", "Bing", "Wikimedia Commons"] {
            assert!(credits_a_person(provider), "{provider}");
        }
        assert!(!credits_a_person(SourceId::Wallhaven.name()));
        assert!(!credits_a_person(SourceId::Favorites.name()));
    }

    #[test]
    fn thumbnails_cover_the_height_too() {
        let thumb = |width, height| {
            let image = Image::Thumb {
                template: "t/{w}px".into(),
                original: "orig".into(),
            };
            Candidate {
                width,
                height,
                ..candidate(SourceId::Daily, "c", image)
            }
        };
        assert_eq!(
            image_url(&thumb(3935, 3263), 1920, 1080).as_deref(),
            Some("t/1920px")
        );
        // 1920 wide would be 720 high; 3840 wide is 1440.
        assert_eq!(
            image_url(&thumb(4000, 1500), 1920, 1080).as_deref(),
            Some("t/3840px")
        );
        // No thumbnail covers 1080 high: the original does.
        assert_eq!(
            image_url(&thumb(9000, 1100), 1920, 1080).as_deref(),
            Some("orig")
        );
    }

    #[test]
    fn crops_local_files_to_size_without_touching_them() {
        let dir = tempfile::tempdir().unwrap();
        let src = png(dir.path(), "fav.png", 400, 300);
        let before = fs::read(&src).unwrap();
        let dest = dir.path().join("out.jpg");
        let c = candidate(
            SourceId::Favorites,
            "fav",
            Image::File { path: src.clone() },
        );
        fetch_image(&Http::default(), &c, 160, 90, &dest).unwrap();
        assert_eq!(image::image_dimensions(&dest).unwrap(), (160, 90));
        assert_eq!(fs::read(&src).unwrap(), before);
        assert!(!dir.path().join("out.jpg.part").exists());
    }

    #[test]
    fn refuses_portraits_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let src = png(dir.path(), "tall.png", 100, 300);
        let dest = dir.path().join("out.jpg");
        assert!(crop(&src, 160, 90, &dest, true).is_err());
        crop(&src, 160, 90, &dest, false).unwrap();
        assert_eq!(image::image_dimensions(&dest).unwrap(), (160, 90));
    }

    /// Pixels that vary, so the PNG stays small while the decoded image is
    /// full size.
    fn gradient(dir: &Path, name: &str, w: u32, h: u32) -> PathBuf {
        let file = dir.join(name);
        RgbImage::from_fn(w, h, |x, y| Rgb([x as u8, y as u8, (x ^ y) as u8]))
            .save(&file)
            .unwrap();
        file
    }

    /// The crop as it was written before `into_rgb8`: every image that is not
    /// already RGB8 was copied with `to_rgb8`. Same pixels, same JPEG bytes.
    fn previous_crop(src: &Path, width: u32, height: u32, dest: &Path) {
        let photo = image::open(src).unwrap();
        let photo = if (photo.width(), photo.height()) == (width, height) {
            photo
        } else {
            photo.resize_to_fill(width, height, FilterType::CatmullRom)
        };
        write_jpeg(&photo.to_rgb8(), dest).unwrap();
    }

    #[test]
    fn crop_output_is_byte_identical_to_the_previous_pipeline() {
        let dir = tempfile::tempdir().unwrap();
        let rgba = RgbaImage::from_fn(320, 240, |x, y| {
            Rgba([x as u8, y as u8, 90, (x % 255) as u8])
        });
        let gray = GrayImage::from_fn(160, 90, |x, y| image::Luma([(x + y) as u8]));
        let rgb16: ImageBuffer<image::Rgb<u16>, Vec<u16>> =
            ImageBuffer::from_fn(320, 180, |x, y| {
                image::Rgb([(x * 200) as u16, (y * 300) as u16, 4000])
            });
        let rgba_file = dir.path().join("rgba.png");
        DynamicImage::ImageRgba8(rgba).save(&rgba_file).unwrap();
        let gray_file = dir.path().join("gray.png");
        DynamicImage::ImageLuma8(gray).save(&gray_file).unwrap();
        let rgb16_file = dir.path().join("rgb16.png");
        DynamicImage::ImageRgb16(rgb16).save(&rgb16_file).unwrap();
        let cases = [
            ("rgb8 at size", png(dir.path(), "same.png", 160, 90)),
            ("rgb8 scaled", gradient(dir.path(), "big.png", 640, 400)),
            ("rgba scaled", rgba_file),
            ("gray at size", gray_file),
            ("rgb16 scaled", rgb16_file),
        ];
        for (name, src) in cases {
            let new = dir.path().join("new.jpg");
            let old = dir.path().join("old.jpg");
            crop(&src, 160, 90, &new, false).unwrap();
            previous_crop(&src, 160, 90, &old);
            assert_eq!(fs::read(&new).unwrap(), fs::read(&old).unwrap(), "{name}");
        }
    }

    #[test]
    fn crop_of_an_rgb8_original_makes_no_copy_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let (w, h) = (640, 400);
        let src = gradient(dir.path(), "same.png", w, h);
        let dest = dir.path().join("out.jpg");
        // Already the requested size, so nothing is resized: the decoded
        // original is the only full-size buffer, and a copy would be a second.
        let full = w as usize * h as usize * 3;
        let (result, full_size_buffers) =
            large_allocations(full, || crop(&src, w, h, &dest, false));
        result.unwrap();
        assert_eq!(full_size_buffers, 1, "full-size buffers made by crop");
    }

    #[test]
    fn an_rgb8_photo_is_used_in_place() {
        let (w, h) = (160, 90);
        watch(w as usize * h as usize * 3);
        let photo =
            DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |x, y| Rgb([x as u8, y as u8, 7])));
        let mut live_while_used = 0;
        fit_rgb8(photo, w, h, |_| live_while_used = live());
        unwatch();
        // Moved, not copied: the photo's buffer is the only one alive.
        assert_eq!(live_while_used, 1);
    }

    #[test]
    fn a_resized_photo_is_freed_before_it_is_used() {
        let (w, h) = (640, 400);
        watch(w as usize * h as usize * 3);
        let photo =
            DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |x, y| Rgb([x as u8, y as u8, 7])));
        let mut live_while_used = 0;
        fit_rgb8(photo, 160, 90, |_| live_while_used = live());
        unwatch();
        // The decoded original is gone by the time the resized image is used.
        assert_eq!(live_while_used, 0);
    }

    /// `upright` as a camera held at `orientation` (EXIF 1 to 8) stores it: a
    /// JPEG with the sensor's pixels and a tag that says how to turn them.
    pub fn jpeg_with_orientation(upright: &RgbImage, orientation: u8) -> Vec<u8> {
        use image::imageops::{flip_horizontal, flip_vertical, rotate180, rotate270, rotate90};
        // The opposite of what a viewer does for each value.
        let stored = match orientation {
            1 => upright.clone(),
            2 => flip_horizontal(upright),
            3 => rotate180(upright),
            4 => flip_vertical(upright),
            5 => rotate270(&flip_horizontal(upright)),
            6 => rotate270(upright),
            7 => rotate90(&flip_horizontal(upright)),
            8 => rotate90(upright),
            other => panic!("no such orientation: {other}"),
        };
        let mut jpg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpg, 95)
            .encode_image(&stored)
            .unwrap();
        // A big-endian TIFF header and one directory with one SHORT, 0x0112.
        let mut exif =
            b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\0\0\0\0\0\0\0".to_vec();
        exif[25] = orientation;
        let len = (exif.len() + 2) as u16;
        let mut file = vec![0xFF, 0xD8, 0xFF, 0xE1];
        file.extend(len.to_be_bytes());
        file.extend(exif);
        file.extend(&jpg[2..]);
        file
    }

    /// Red, green, blue and white quarters, clockwise from the top left: no
    /// two orientations of it look the same.
    pub fn quarters(w: u32, h: u32) -> RgbImage {
        RgbImage::from_fn(w, h, |x, y| match (x < w / 2, y < h / 2) {
            (true, true) => Rgb([250, 0, 0]),
            (false, true) => Rgb([0, 250, 0]),
            (false, false) => Rgb([0, 0, 250]),
            (true, false) => Rgb([250, 250, 250]),
        })
    }

    /// The class of bug behind #110: whatever way up a file is stored, the
    /// wallpaper is the upright photo.
    #[test]
    fn crop_turns_every_exif_orientation_upright() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("phone.jpg");
        let dest = dir.path().join("out.jpg");
        for (w, h) in [(300, 200), (200, 300)] {
            let upright = quarters(w, h);
            for orientation in 1..=8 {
                let bytes = jpeg_with_orientation(&upright, orientation);
                fs::write(&src, &bytes).unwrap();
                crop(&src, 160, 90, &dest, false).unwrap();
                let out = image::open(&dest).unwrap().into_rgb8();
                assert_eq!(out.dimensions(), (160, 90), "orientation {orientation}");
                for (x, y) in [(20, 10), (140, 10), (140, 80), (20, 80)] {
                    let expected = quarters(160, 90).get_pixel(x, y).0;
                    let got = out.get_pixel(x, y).0;
                    assert!(
                        got.iter().zip(expected).all(|(a, b)| a.abs_diff(b) < 20),
                        "{w}x{h}, orientation {orientation}, ({x}, {y}): {got:?}, not {expected:?}"
                    );
                }
                assert_eq!(fs::read(&src).unwrap(), bytes, "the original changed");
            }
        }
    }

    #[test]
    fn a_portrait_is_refused_by_its_upright_shape() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("phone.jpg");
        let dest = dir.path().join("out.jpg");
        for (w, h, orientation, refused) in [
            (200, 300, 6, true),  // stored as landscape, 300x200
            (300, 200, 6, false), // stored as portrait, 200x300
        ] {
            fs::write(&src, jpeg_with_orientation(&quarters(w, h), orientation)).unwrap();
            let result = crop(&src, 160, 90, &dest, true);
            assert_eq!(result.is_err(), refused, "upright {w}x{h}: {result:?}");
        }
    }

    #[test]
    fn a_photo_untagged_or_tagged_upright_keeps_its_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let photo = RgbImage::from_fn(320, 180, |x, y| Rgb([x as u8, y as u8, 7]));
        let tagged = jpeg_with_orientation(&photo, 1);
        // The same JPEG without its EXIF segment.
        let mut untagged = tagged[..2].to_vec();
        untagged.extend(&tagged[4 + usize::from(tagged[5])..]);
        for (name, bytes) in [("tagged.jpg", tagged), ("untagged.jpg", untagged)] {
            let src = dir.path().join(name);
            fs::write(&src, bytes).unwrap();
            let new = dir.path().join("new.jpg");
            let old = dir.path().join("old.jpg");
            crop(&src, 160, 90, &new, false).unwrap();
            previous_crop(&src, 160, 90, &old);
            assert_eq!(fs::read(&new).unwrap(), fs::read(&old).unwrap(), "{name}");
        }
    }

    /// The decoder's memory limit still holds when the orientation is read
    /// first: this header promises 50000x50000 pixels, 7.5 GB.
    #[test]
    fn an_image_too_big_to_decode_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("huge.jpg");
        let mut bytes = jpeg_with_orientation(&quarters(16, 16), 1);
        // The start-of-frame segment: length, precision, height, width.
        let sof = bytes.windows(2).position(|b| b == [0xFF, 0xC0]).unwrap();
        for at in [sof + 5, sof + 7] {
            bytes[at..at + 2].copy_from_slice(&50_000u16.to_be_bytes());
        }
        fs::write(&src, bytes).unwrap();
        assert_eq!(upright_size(&src).unwrap(), (50_000, 50_000));
        let error = format!("{:#}", decode_upright(&src).unwrap_err());
        assert!(error.contains("limit"), "{error}");
    }

    /// Fits a `w`x`h` photo and returns how many buffers were bigger than a
    /// few times the photo and the output. A photo one pixel wide on an
    /// ultrawide display needs the most, 4.8 times.
    fn oversized_buffers((w, h): (u32, u32), (width, height): (u32, u32)) -> usize {
        let photo = DynamicImage::ImageRgb8(RgbImage::from_pixel(w, h, Rgb([9, 9, 9])));
        let bytes = |w: u32, h: u32| w as usize * h as usize * 3;
        let few = 5 * (bytes(w, h) + bytes(width, height));
        let (size, oversized) = large_allocations(few, || {
            fit_rgb8(photo, width, height, |rgb| rgb.dimensions())
        });
        assert_eq!(size, (width, height), "from {w}x{h}");
        oversized
    }

    /// The class of bug behind #116: memory depends on the photo's and the
    /// display's size, whatever their shapes. Small displays first, so a
    /// regression fails here and never gets to the gigabytes of a 4K one.
    #[test]
    fn no_shape_makes_the_fit_allocate_more_than_a_few_times_its_output() {
        let displays = [(192, 108), (108, 192), (344, 144), (100, 100)];
        for display in displays {
            for photo in [
                (400, 2),
                (2, 400),
                (400, 1),
                (1, 400),
                (1, 1),
                (333, 7),
                (7, 333),
                (300, 200),
                (200, 300),
            ] {
                assert_eq!(
                    oversized_buffers(photo, display),
                    0,
                    "{photo:?} on {display:?}"
                );
            }
        }
        assert_eq!(oversized_buffers((4000, 20), (3840, 2160)), 0);
    }

    /// Red counts columns and green rows, one level per pixel, so the output
    /// shows which part of the photo it is.
    #[test]
    fn ordinary_photos_show_the_same_part_as_before() {
        for (w, h) in [(240, 160), (240, 135), (240, 180), (160, 240)] {
            let photo =
                DynamicImage::ImageRgb8(RgbImage::from_fn(w, h, |x, y| Rgb([x as u8, y as u8, 7])));
            for (width, height) in [(320, 180), (96, 54), (180, 320), (54, 96)] {
                let before = photo
                    .resize_to_fill(width, height, FilterType::CatmullRom)
                    .into_rgb8();
                fit_rgb8(photo.clone(), width, height, |now| {
                    assert_eq!(now.dimensions(), (width, height));
                    for (x, y, pixel) in now.enumerate_pixels() {
                        let was = before.get_pixel(x, y);
                        assert!(
                            pixel.0.iter().zip(was.0).all(|(a, b)| a.abs_diff(b) <= 1),
                            "{w}x{h} on {width}x{height} at ({x}, {y}): {pixel:?}, was {was:?}"
                        );
                    }
                });
            }
        }
    }
}
