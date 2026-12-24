use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer, Serialize};

use crate::similar::Recent;
use crate::source::{Candidate, SourceId};
use crate::wallpaper::{Display, Layout};

/// A downloaded photo and the credit Unsplash asks apps to show.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Wallpaper {
    pub id: String,
    pub file: PathBuf,
    pub author: String,
    pub author_url: String,
    pub photo_url: String,
    /// Small hotlinked image for the popover preview.
    pub preview_url: String,
    pub location: Option<String>,
    pub description: Option<String>,
    /// Unsplash's download-tracking URL; empty for other sources.
    pub download_location: String,
    pub color: Option<String>,
    #[serde(default)]
    pub source: SourceId,
    /// The display this photo was sized for; `None` means every display.
    #[serde(default)]
    pub display: Option<Display>,
}

/// The photos on screen together: one for every display, or one per display.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Set {
    pub photos: Vec<Wallpaper>,
    /// GNOME: the per-display photos stitched into one image.
    #[serde(default)]
    pub spanned: Option<PathBuf>,
}

impl Set {
    pub fn single(photo: Wallpaper) -> Self {
        Self {
            photos: vec![photo],
            spanned: None,
        }
    }

    pub fn files(&self) -> impl Iterator<Item = &Path> {
        self.photos
            .iter()
            .map(|w| w.file.as_path())
            .chain(self.spanned.as_deref())
    }

    /// Whether every file is still on disk (the OS may purge caches).
    pub fn on_disk(&self) -> bool {
        self.files().all(Path::exists)
    }

    pub fn layout(&self) -> Layout {
        if let Some(spanned) = &self.spanned {
            return Layout::Spanned(spanned.clone());
        }
        match self.photos.as_slice() {
            [only] if only.display.is_none() => Layout::Same(only.file.clone()),
            photos => Layout::Each(
                photos
                    .iter()
                    .map(|w| {
                        let id = w.display.as_ref().map(|d| d.id.clone());
                        (id.unwrap_or_default(), w.file.clone())
                    })
                    .collect(),
            ),
        }
    }

    /// Whether this set was chosen for these displays: one shared photo when
    /// `each` is off, or exactly one photo per display (same size and place)
    /// when it is on.
    ///
    /// Photos are saved at exactly the size they were fetched for, so a
    /// shared photo whose pixels differ from [`covering`] these displays was
    /// fetched before a resolution change. One that can't be read is kept;
    /// applying it reports the problem.
    pub fn fits(&self, displays: &[Display], each: bool) -> bool {
        if !each {
            let [only] = self.photos.as_slice() else {
                return false;
            };
            return only.display.is_none()
                && covering(displays).is_none_or(|size| {
                    image::image_dimensions(&only.file).map_or(true, |found| found == size)
                });
        }
        let mut ours: Vec<&Display> = self
            .photos
            .iter()
            .filter_map(|w| w.display.as_ref())
            .collect();
        let mut live: Vec<&Display> = displays.iter().collect();
        ours.sort_by(|a, b| a.id.cmp(&b.id));
        live.sort_by(|a, b| a.id.cmp(&b.id));
        ours.len() == self.photos.len() && ours == live
    }
}

/// The size one shared photo is fetched at: the widest width and the
/// tallest height of any display.
pub fn covering(displays: &[Display]) -> Option<(u32, u32)> {
    let width = displays.iter().map(|d| d.width).max()?;
    let height = displays.iter().map(|d| d.height).max()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// Whether two lists name the same displays in the same places, in any order.
/// Scales may differ by what saving them as text rounds off.
pub fn same_displays(a: &[Display], b: &[Display]) -> bool {
    let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
    let same = |a: &Display, b: &Display| {
        a.id == b.id
            && (a.x, a.y, a.width, a.height) == (b.x, b.y, b.width, b.height)
            && near(a.scale, b.scale)
            && match (a.layout_scale, b.layout_scale) {
                (Some(a), Some(b)) => near(a, b),
                (a, b) => a == b,
            }
    };
    a.len() == b.len() && a.iter().all(|a| b.iter().any(|b| same(a, b)))
}

/// Hidden photos the state remembers; the oldest go first. A limit, so the
/// saved state can't grow for ever.
pub const HIDDEN_LIMIT: usize = 2000;

/// A photo the user asked never to see again. Only its identity is kept,
/// never its image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HiddenPhoto {
    pub source: SourceId,
    pub id: String,
}

/// What the app remembers between runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    #[serde(deserialize_with = "set_or_photo")]
    pub current: Option<Set>,
    /// Downloaded ahead of time so "Next" is instant.
    #[serde(deserialize_with = "set_or_photo")]
    pub next: Option<Set>,
    /// The displays `current` was last placed for, once the system accepted
    /// it. Empty if that isn't known. Compare with [`same_displays`].
    pub placed_for: Vec<Display>,
    pub last_rotated: u64,
    /// Topic slug to Unsplash topic ID.
    pub topic_ids: BTreeMap<String, String>,
    /// Photos each source offered but that haven't been used yet, so most
    /// rotations need no search request.
    pub queue: BTreeMap<SourceId, Vec<Candidate>>,
    /// How many result pages the last Pexels search had.
    pub pexels_pages: Option<u64>,
    /// Photos never to show again, oldest first, at most [`HIDDEN_LIMIT`].
    /// Add to it with [`State::hide`].
    pub hidden: Vec<HiddenPhoto>,
    /// What the last photos looked like, to skip a new one that looks the
    /// same. Fingerprints only, no images.
    pub recent: Recent,
    /// Files the desktop may still show instead of `current`, because it isn't
    /// known whether `current` was placed: the app stopped while it did that.
    /// Cleanup keeps them until a wallpaper is placed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub maybe_shown: Vec<PathBuf>,
    /// The saved state was lost (`state.json` couldn't be read or parsed),
    /// so nothing says which cached image the desktop shows. Cleanup deletes
    /// nothing until a newly fetched photo is on screen. Saved, so a restart
    /// before then keeps the cache too.
    #[serde(skip_serializing_if = "is_false")]
    pub keep_cache: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl State {
    /// Loads saved state. A missing file starts fresh; so does an unreadable
    /// one rather than blocking rotation, but with `keep_cache` set because
    /// the fresh state knows nothing about the images on disk.
    pub fn load(path: &Path) -> Self {
        let lost = Self {
            keep_cache: true,
            ..Self::default()
        };
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or(lost),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(_) => lost,
        }
    }

    /// Adds a photo to the hidden list as its newest entry, dropping the
    /// oldest ones over the limit.
    pub fn hide(&mut self, photo: HiddenPhoto) {
        self.hidden.retain(|h| *h != photo);
        self.hidden.push(photo);
        let excess = self.hidden.len().saturating_sub(HIDDEN_LIMIT);
        self.hidden.drain(..excess);
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        write_atomic(path, &serde_json::to_vec_pretty(self)?)
    }
}

/// Reads a set, or a single photo as saved by version 0.1.
fn set_or_photo<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Set>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Set(Set),
        Photo(Box<Wallpaper>),
    }
    Ok(Option::<Saved>::deserialize(d)?.map(|saved| match saved {
        Saved::Set(set) => set,
        Saved::Photo(photo) => Set::single(*photo),
    }))
}

/// A change the app is about to make on the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskOp<'a> {
    Create,
    /// Write this many bytes.
    Write(usize),
    /// Wait until the file is safe from a power cut.
    Sync,
    /// Rename to this path.
    Rename(&'a Path),
    Remove,
}

/// Decides what happens to a change to the file at this path: an error stops
/// it. Otherwise it returns how many bytes to write at most; a `Sync` that
/// gets 0 is left out.
pub type DiskFn = Box<dyn FnMut(DiskOp, &Path) -> io::Result<usize>>;

thread_local! {
    static DISK: RefCell<Option<DiskFn>> = const { RefCell::new(None) };
}

/// Sends every change this thread makes to the cache, the state and the
/// config through `disk` first. For tests that fill the disk or stop the app
/// between two writes; the app never calls it.
pub fn watch_disk(disk: Option<DiskFn>) {
    DISK.with(|d| *d.borrow_mut() = disk);
}

fn ask(op: DiskOp, path: &Path) -> io::Result<usize> {
    DISK.with(|d| match d.borrow_mut().as_mut() {
        Some(disk) => disk(op, path),
        None => Ok(usize::MAX),
    })
}

/// A file being written. Images, the state and the config all go through it.
#[derive(Debug)]
pub(crate) struct NewFile {
    file: File,
    path: PathBuf,
}

impl NewFile {
    pub(crate) fn create(path: &Path) -> io::Result<Self> {
        ask(DiskOp::Create, path)?;
        Ok(Self {
            file: File::create(path)?,
            path: path.to_path_buf(),
        })
    }

    /// Creates the file with mode 600 from the start. A crashed run whose
    /// process ID came round again can have left a file of this name. It is
    /// deleted first, since opening it would keep its mode, or follow it if
    /// it is a link.
    #[cfg(unix)]
    fn create_for_current_user(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;

        ask(DiskOp::Create, path)?;
        let mut new = fs::OpenOptions::new();
        new.write(true).create_new(true).mode(0o600);
        let file = match new.open(path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                remove_file(path)?;
                new.open(path)?
            }
            opened => opened?,
        };
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }

    /// Other systems have no file modes.
    #[cfg(not(unix))]
    fn create_for_current_user(path: &Path) -> io::Result<Self> {
        Self::create(path)
    }

    pub(crate) fn sync_all(&self) -> io::Result<()> {
        match ask(DiskOp::Sync, &self.path)? {
            0 => Ok(()),
            _ => self.file.sync_all(),
        }
    }
}

impl Write for NewFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let most = ask(DiskOp::Write(bytes.len()), &self.path)?;
        self.file.write(&bytes[..bytes.len().min(most)])
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub(crate) fn rename(from: &Path, to: &Path) -> io::Result<()> {
    ask(DiskOp::Rename(to), from)?;
    fs::rename(from, to)
}

pub(crate) fn remove_file(path: &Path) -> io::Result<()> {
    ask(DiskOp::Remove, path)?;
    fs::remove_file(path)
}

/// Replaces `path` with `bytes` in one rename, so a reader sees the old file
/// or the new one, never part of either. Each write gets its own temporary
/// file next to `path` (#92): two writes at once can't mix, and the last
/// rename wins whole. The temporary file is deleted if the write fails.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = temporary_beside(path)?;
    let file = NewFile::create(&tmp);
    write_and_rename(file, bytes, &tmp, path)
}

/// [`write_atomic`] for a file that belongs to the current user only: on
/// Unix the temporary file, and so the finished one, has mode 600 whatever
/// `path` had before. If `path` is a link, the link is replaced by the new
/// file, and the file it pointed to stays as it is.
pub fn write_for_current_user(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = temporary_beside(path)?;
    let file = NewFile::create_for_current_user(&tmp);
    write_and_rename(file, bytes, &tmp, path)
}

/// Limits an existing file to the current user, with mode 600, without
/// touching its content. If `path` is a link, nothing changes. The change is
/// made to the opened file, and only if that is the one `path` was seen to
/// name: it may have been replaced in between.
#[cfg(unix)]
pub(crate) fn limit_to_current_user(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let named = match fs::symlink_metadata(path) {
        Ok(named) => named,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if !named.is_file() || named.mode() & 0o044 == 0 {
        return Ok(());
    }
    let file = File::open(path)?;
    let opened = file.metadata()?;
    if (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
        return Ok(());
    }
    file.set_permissions(fs::Permissions::from_mode(0o600))
}

/// Other systems have no file modes.
#[cfg(not(unix))]
pub(crate) fn limit_to_current_user(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// A temporary name next to `path` that no other write of this process uses.
/// Creates the folder if it is missing.
fn temporary_beside(path: &Path) -> Result<PathBuf> {
    static WRITES: AtomicU64 = AtomicU64::new(0);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    Ok(path.with_file_name(name))
}

/// Writes `bytes` to `file`, which is at `tmp`, and renames it to `path`.
/// Deletes `tmp` on any failure.
fn write_and_rename(
    file: io::Result<NewFile>,
    bytes: &[u8],
    tmp: &Path,
    path: &Path,
) -> Result<()> {
    let written = file
        .and_then(|mut file| {
            file.write_all(bytes)?;
            // Or a power cut could leave the new name on an empty file.
            file.sync_all()
        })
        .with_context(|| format!("could not write {}", tmp.display()))
        .and_then(|()| {
            rename(tmp, path).with_context(|| format!("could not replace {}", path.display()))
        });
    if written.is_err() {
        let _ = remove_file(tmp);
    }
    written
}

/// Deletes the temporary files that crashes left in `dir`: those named
/// `start`, digits and dots, `end`. One that changed in the last hour may
/// still be written by another process, such as the command-line tool.
pub fn remove_leftovers(dir: &Path, start: &str, end: &str) -> usize {
    const OLD: Duration = Duration::from_secs(3600);
    let is_leftover = |entry: &fs::DirEntry| {
        let name = entry.file_name();
        let numbers = name
            .to_str()
            .and_then(|n| n.strip_prefix(start)?.strip_suffix(end));
        let ours = numbers.is_some_and(|n| {
            n.starts_with(|c: char| c.is_ascii_digit())
                && n.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        });
        let changed = || entry.metadata().and_then(|m| m.modified()).ok();
        ours && changed().is_some_and(|at| at.elapsed().is_ok_and(|age| age > OLD))
    };
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .filter(is_leftover)
        .filter(|entry| remove_file(&entry.path()).is_ok())
        .count()
}

/// Files this app writes into the images folder.
fn is_ours(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    name.ends_with(".jpg") || name.ends_with(".jpg.part")
}

#[derive(Debug, Default, PartialEq)]
pub struct CleanupReport {
    pub removed_files: usize,
    pub removed_bytes: u64,
    /// The prefetched photo was dropped to stay under the cap.
    pub dropped_next: bool,
}

/// Deletes every image except the current and prefetched sets (and
/// [`State::maybe_shown`]), then drops
/// the prefetched set too if the cache is still over `cap_bytes`. No file of
/// the current set is ever deleted. Deletes nothing while the state says
/// `keep_cache`.
pub fn cleanup(images_dir: &Path, state: &mut State, cap_bytes: u64) -> Result<CleanupReport> {
    let mut report = CleanupReport::default();
    if state.keep_cache {
        return Ok(report);
    }
    let keep: HashSet<PathBuf> = [&state.current, &state.next]
        .into_iter()
        .flatten()
        .flat_map(Set::files)
        .map(Path::to_path_buf)
        .chain(state.maybe_shown.iter().cloned())
        .collect();

    let entries = match fs::read_dir(images_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        Err(e) => {
            return Err(e).with_context(|| format!("could not list {}", images_dir.display()))
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || !is_ours(&path) || keep.contains(&path) {
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if remove_file(&path).is_ok() {
            report.removed_files += 1;
            report.removed_bytes += size;
        }
    }

    // A small source repeats photos, so both sets can use one file: it counts
    // once, and it stays as long as the current set needs it.
    let size = |file: &Path| fs::metadata(file).map_or(0, |m| m.len());
    let files_of = |set: &Option<Set>| -> BTreeSet<PathBuf> {
        let files = set.iter().flat_map(Set::files);
        files.map(Path::to_path_buf).collect()
    };
    let mut current = files_of(&state.current);
    current.extend(state.maybe_shown.iter().cloned());
    let mut only_next = files_of(&state.next);
    only_next.retain(|file| !current.contains(file));
    let total = |files: &BTreeSet<PathBuf>| files.iter().map(|f| size(f)).sum::<u64>();
    let freed = total(&only_next);
    if freed > 0 && total(&current) + freed > cap_bytes {
        state.next = None;
        for file in only_next {
            let size = size(&file);
            if remove_file(&file).is_ok() {
                report.removed_files += 1;
                report.removed_bytes += size;
            }
        }
        report.dropped_next = true;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wallpaper(dir: &Path, id: &str, bytes: usize) -> Wallpaper {
        let file = dir.join(format!("{id}.jpg"));
        fs::write(&file, vec![0u8; bytes]).unwrap();
        Wallpaper {
            id: id.into(),
            file,
            author: "A".into(),
            author_url: String::new(),
            photo_url: String::new(),
            preview_url: String::new(),
            location: None,
            description: None,
            download_location: String::new(),
            color: None,
            source: SourceId::Unsplash,
            display: None,
        }
    }

    fn one(dir: &Path, id: &str, bytes: usize) -> Option<Set> {
        Some(Set::single(wallpaper(dir, id, bytes)))
    }

    #[test]
    fn keeps_only_current_and_next() {
        let dir = tempfile::tempdir().unwrap();
        let images = dir.path();
        let mut state = State {
            current: one(images, "cur", 10),
            next: one(images, "nxt", 10),
            ..State::default()
        };
        for old in ["a", "b", "c"] {
            wallpaper(images, old, 100);
        }
        fs::write(crate::net::part_path(&images.join("half.jpg")), b"xx").unwrap();

        let report = cleanup(images, &mut state, u64::MAX).unwrap();

        assert_eq!(report.removed_files, 4);
        assert_eq!(report.removed_bytes, 302);
        let mut left: Vec<_> = fs::read_dir(images)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["cur.jpg", "nxt.jpg"]);
    }

    #[test]
    fn leaves_files_it_did_not_write() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("notes.txt"), b"mine").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        cleanup(dir.path(), &mut State::default(), u64::MAX).unwrap();
        assert!(dir.path().join("notes.txt").exists());
        assert!(dir.path().join("sub").exists());
    }

    #[test]
    fn over_cap_drops_next_but_never_current() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State {
            current: one(dir.path(), "cur", 600),
            next: one(dir.path(), "nxt", 600),
            ..State::default()
        };
        let report = cleanup(dir.path(), &mut state, 1000).unwrap();
        assert!(report.dropped_next);
        assert!(state.next.is_none());
        assert!(dir.path().join("cur.jpg").exists());
        assert!(!dir.path().join("nxt.jpg").exists());

        // Current alone over the cap stays.
        let report = cleanup(dir.path(), &mut state, 100).unwrap();
        assert_eq!(report, CleanupReport::default());
        assert!(dir.path().join("cur.jpg").exists());
    }

    /// #118: a small source repeats photos, so the two sets can share files.
    #[test]
    fn dropping_next_leaves_the_files_current_shares_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let set = |ids: [&str; 2]| Set {
            photos: ids.map(|id| wallpaper(dir.path(), id, 400)).to_vec(),
            spanned: None,
        };
        let current = set(["a", "shared"]);
        let mut state = State {
            current: Some(current.clone()),
            next: Some(set(["shared", "b"])),
            ..State::default()
        };
        // Three files of 400 bytes.
        let report = cleanup(dir.path(), &mut state, 1200).unwrap();
        assert_eq!(report, CleanupReport::default(), "each counted once");
        assert!(state.next.is_some());

        let report = cleanup(dir.path(), &mut state, 1199).unwrap();
        assert!(report.dropped_next && state.next.is_none());
        assert_eq!((report.removed_files, report.removed_bytes), (1, 400));
        assert!(current.on_disk());
        assert!(!dir.path().join("b.jpg").exists());
    }

    #[test]
    fn a_next_set_without_files_of_its_own_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let shared = one(dir.path(), "only", 600);
        let mut state = State {
            current: shared.clone(),
            next: shared,
            ..State::default()
        };
        // Under the cap when counted once, and over it: dropping the set
        // would free nothing.
        for cap in [1000, 100] {
            let report = cleanup(dir.path(), &mut state, cap).unwrap();
            assert_eq!(report, CleanupReport::default(), "cap {cap}");
            assert!(state.current.as_ref().unwrap().on_disk());
            assert_eq!(state.next, state.current);
        }
    }

    /// Found by the rough months (#109): a rename can reach the disk before
    /// what is in the file, and then a power cut leaves an empty one.
    #[test]
    fn a_file_is_safe_on_the_disk_before_it_replaces_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, ops) = std::sync::mpsc::channel();
        watch_disk(Some(Box::new(move |op, _| {
            let op = match op {
                DiskOp::Sync => "sync",
                DiskOp::Rename(_) => "rename",
                _ => return Ok(usize::MAX),
            };
            tx.send(op).unwrap();
            Ok(usize::MAX)
        })));
        write_atomic(&dir.path().join("state.json"), b"{}").unwrap();
        watch_disk(None);
        assert_eq!(ops.iter().collect::<Vec<_>>(), ["sync", "rename"]);
    }

    #[test]
    fn missing_images_dir_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let report = cleanup(&dir.path().join("nope"), &mut State::default(), 1).unwrap();
        assert_eq!(report, CleanupReport::default());
    }

    #[test]
    fn state_round_trips_and_survives_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let state = State {
            current: one(dir.path(), "cur", 1),
            last_rotated: 42,
            ..State::default()
        };
        state.save(&path).unwrap();
        assert_eq!(State::load(&path), state);
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("keep_cache"), "{text}");
        let lost = State {
            keep_cache: true,
            ..State::default()
        };
        fs::write(&path, b"{not json").unwrap();
        assert_eq!(State::load(&path), lost);
        fs::write(&path, b"\xff\xfe not utf-8").unwrap();
        assert_eq!(State::load(&path), lost);
        // The hold is saved until a new photo clears it.
        lost.save(&path).unwrap();
        assert_eq!(State::load(&path), lost);
        fs::remove_file(&path).unwrap();
        assert_eq!(State::load(&path), State::default());
    }

    /// #92: the settings screen and the worker can save `config.toml` at the
    /// same moment. Two writes released together must both succeed and leave
    /// one payload whole, never a mix. Bounded rounds, no spinning.
    #[test]
    fn concurrent_writes_to_one_path_never_fail_or_tear() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let long = format!("paused = false\nquery = \"{}\"\n", "m".repeat(4000));
        let short = "paused = true\n".to_string();
        for round in 0..200 {
            let barrier = Arc::new(Barrier::new(2));
            let writers: Vec<_> = [long.clone(), short.clone()]
                .into_iter()
                .map(|text| {
                    let (barrier, path) = (barrier.clone(), path.clone());
                    thread::spawn(move || {
                        barrier.wait();
                        write_atomic(&path, text.as_bytes()).map_err(|e| format!("{e:#}"))
                    })
                })
                .collect();
            for writer in writers {
                if let Err(e) = writer.join().unwrap() {
                    panic!("round {round}: a write failed: {e}");
                }
            }
            let got = fs::read_to_string(&path).unwrap();
            assert!(
                got == long || got == short,
                "round {round}: the file is neither payload ({} bytes)",
                got.len()
            );
        }
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["config.toml"], "temporary files left behind");
    }

    /// A write whose rename fails removes its temporary file.
    #[test]
    fn a_failed_write_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        // A non-empty folder where the file should go: the rename can't replace it.
        let target = dir.path().join("config.toml");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), b"x").unwrap();

        let err = write_atomic(&target, b"paused = true\n").unwrap_err();
        assert!(format!("{err:#}").contains("could not replace"), "{err:#}");
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["config.toml"], "temporary file left behind");
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path).unwrap().permissions().mode();
        format!("{:o}", mode & 0o777)
    }

    /// The mode is there while the file is still empty, also when a file or a
    /// link of the same name was left behind.
    #[cfg(unix)]
    #[test]
    fn a_temporary_file_is_for_the_current_user_from_the_start() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join("config.toml.1.0.tmp");
        let other = dir.path().join("other");
        fs::write(&other, b"other").unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o644)).unwrap();

        for left in ["nothing", "a file", "a link"] {
            let _ = fs::remove_file(&tmp);
            match left {
                "a file" => {
                    fs::write(&tmp, b"left behind").unwrap();
                    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).unwrap();
                }
                "a link" => symlink(&other, &tmp).unwrap(),
                _ => {}
            }
            let new = NewFile::create_for_current_user(&tmp).unwrap();
            assert_eq!(new.file.metadata().unwrap().len(), 0, "{left}");
            assert!(!tmp.is_symlink(), "{left}");
            assert_eq!(mode(&tmp), "600", "{left}");
            assert_eq!(fs::read(&other).unwrap(), b"other", "{left}");
            assert_eq!(mode(&other), "644", "{left}");
        }
    }

    /// Something at the temporary name that can't be deleted fails the write.
    #[cfg(unix)]
    #[test]
    fn a_folder_at_the_temporary_name_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(NewFile::create_for_current_user(dir.path()).is_err());
        assert!(dir.path().is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_replaced_and_its_target_stays_as_it_is() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.toml");
        fs::write(&target, b"paused = false\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let path = dir.path().join("config.toml");
        symlink(&target, &path).unwrap();

        write_for_current_user(&path, b"paused = true\n").unwrap();
        assert!(!path.is_symlink());
        assert_eq!(fs::read(&path).unwrap(), b"paused = true\n");
        assert_eq!(mode(&path), "600");
        assert_eq!(fs::read(&target).unwrap(), b"paused = false\n");
        assert_eq!(mode(&target), "644");
    }

    /// The state has the mode any new file gets here.
    #[cfg(unix)]
    #[test]
    fn the_state_keeps_the_default_mode() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain");
        fs::write(&plain, b"x").unwrap();
        let path = dir.path().join("state.json");
        State::default().save(&path).unwrap();
        assert_eq!(mode(&path), mode(&plain));
    }

    #[test]
    fn keep_cache_deletes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("shown.jpg"), b"jpeg").unwrap();
        let mut state = State {
            keep_cache: true,
            ..State::default()
        };
        let report = cleanup(dir.path(), &mut state, 1).unwrap();
        assert_eq!(report, CleanupReport::default());
        assert!(dir.path().join("shown.jpg").exists());
    }

    fn display(id: &str, width: u32) -> Display {
        Display {
            id: id.into(),
            name: id.into(),
            x: 0,
            y: 0,
            width,
            height: 1000,
            scale: 1.0,
            layout_scale: None,
        }
    }

    #[test]
    fn a_shared_photo_fits_only_the_size_it_was_fetched_for() {
        let dir = tempfile::tempdir().unwrap();
        let photo = wallpaper(dir.path(), "s", 0);
        image::RgbImage::new(3000, 1000)
            .save_with_format(&photo.file, image::ImageFormat::Jpeg)
            .unwrap();
        let shared = Set::single(photo);
        let live = [display("1", 2000), display("2", 3000)];
        assert_eq!(covering(&live), Some((3000, 1000)));
        assert!(shared.fits(&live, false));
        assert!(shared.fits(&[], false), "no displays: nothing to compare");
        assert!(
            !shared.fits(&[display("1", 2560)], false),
            "after a resolution change"
        );
        assert!(!shared.fits(&live, true));
        assert_eq!(covering(&[display("0", 0)]), None);
    }

    #[test]
    fn the_same_displays_are_recognized_in_any_order() {
        let (one, two) = (display("1", 2000), display("2", 3000));
        let both = [one.clone(), two.clone()];
        assert!(same_displays(&both, &[two.clone(), one.clone()]));
        assert!(!same_displays(&both, &both[..1]) && !same_displays(&[], &both));
        let changes: [fn(&mut Display); 5] = [
            |d| d.id = "3".into(),
            |d| d.x = 1,
            |d| d.height = 999,
            |d| d.scale = 1.25,
            |d| d.layout_scale = Some(1.0),
        ];
        for change in changes {
            let mut other = both.clone();
            change(&mut other[1]);
            assert!(!same_displays(&both, &other), "{other:?}");
        }
        // Only the rounding of saved numbers is forgiven.
        let near = Display {
            scale: 1.0 + f64::EPSILON,
            ..one
        };
        assert!(same_displays(&[near, two], &both));
    }

    #[test]
    fn per_display_sets_keep_every_file_and_match_their_displays() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = wallpaper(dir.path(), "a", 10);
        a.display = Some(display("1", 2000));
        let mut b = wallpaper(dir.path(), "b", 10);
        b.display = Some(display("2", 3000));
        let spanned = dir.path().join("span-a.jpg");
        fs::write(&spanned, b"x").unwrap();
        let set = Set {
            photos: vec![a, b],
            spanned: Some(spanned.clone()),
        };
        let mut state = State {
            current: Some(set.clone()),
            ..State::default()
        };
        wallpaper(dir.path(), "old", 10);
        let report = cleanup(dir.path(), &mut state, u64::MAX).unwrap();
        assert_eq!(report.removed_files, 1);
        assert!(set.on_disk());
        assert_eq!(set.layout(), Layout::Spanned(spanned));

        let live = [display("2", 3000), display("1", 2000)];
        assert!(set.fits(&live, true));
        assert!(!set.fits(&live, false));
        assert!(!set.fits(&live[..1], true));
        assert!(!set.fits(&[display("1", 2000), display("2", 1280)], true));
        let single = Set::single(wallpaper(dir.path(), "s", 1));
        assert!(single.fits(&live, false));
        assert!(!single.fits(&live, true));
    }

    #[test]
    fn stale_stitched_images_go_and_current_and_next_ones_stay() {
        let dir = tempfile::tempdir().unwrap();
        let images = dir.path();
        let stitched = |name: &str| {
            let file = images.join(name);
            fs::write(&file, b"x").unwrap();
            file
        };
        let state_current = Set {
            photos: vec![wallpaper(images, "cur", 10)],
            spanned: Some(stitched("span-cur.jpg")),
        };
        let state_next = Set {
            photos: vec![wallpaper(images, "nxt", 10)],
            spanned: Some(stitched("span-nxt.jpg")),
        };
        stitched("span-old.jpg");
        stitched("span-old-1.jpg");
        let mut state = State {
            current: Some(state_current),
            next: Some(state_next),
            ..State::default()
        };

        let report = cleanup(images, &mut state, u64::MAX).unwrap();

        assert_eq!(report.removed_files, 2);
        let mut left: Vec<_> = fs::read_dir(images)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["cur.jpg", "nxt.jpg", "span-cur.jpg", "span-nxt.jpg"]);
    }

    #[test]
    fn the_hidden_list_drops_the_oldest_over_its_limit() {
        let photo = |i: usize| HiddenPhoto {
            source: SourceId::Pexels,
            id: i.to_string(),
        };
        let mut state = State::default();
        for i in 0..HIDDEN_LIMIT {
            state.hide(photo(i));
        }
        // Hiding a listed photo again makes it the newest, not a second entry.
        state.hide(photo(0));
        assert_eq!(state.hidden.len(), HIDDEN_LIMIT);
        assert_eq!(state.hidden.last(), Some(&photo(0)));

        state.hide(photo(HIDDEN_LIMIT));
        assert_eq!(state.hidden.len(), HIDDEN_LIMIT);
        assert!(!state.hidden.contains(&photo(1)), "the oldest is dropped");
        assert_eq!(state.hidden[0], photo(2));
        assert_eq!(state.hidden[HIDDEN_LIMIT - 1], photo(HIDDEN_LIMIT));
    }

    /// `state.json` as the version before the hidden list (#105) wrote it.
    #[test]
    fn reads_state_saved_before_photos_could_be_hidden() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let set = r#"{"photos": [{"id": "ID", "file": "/c/ID.jpg", "author": "A",
            "author_url": "", "photo_url": "", "preview_url": "", "location": null,
            "description": null, "download_location": "", "color": null,
            "source": "pexels", "display": {"id": "1", "name": "One", "x": 0, "y": 0,
            "width": 160, "height": 90, "scale": 1.0, "layout_scale": null}}],
            "spanned": null}"#;
        let old = r#"{"current": CURRENT, "next": NEXT, "last_rotated": 7,
            "topic_ids": {"wallpapers": "bo8jQKTaE0Y"},
            "queue": {"wallhaven": [{"source": "wallhaven", "id": "q1", "width": 400,
            "height": 300, "author": "A", "author_url": "", "photo_url": "",
            "preview_url": "", "location": null, "description": null, "color": null,
            "image": {"kind": "full", "url": "https://w.example/q1.jpg"},
            "track_url": null}]}, "pexels_pages": 3}"#
            .replace("CURRENT", &set.replace("ID", "cur"))
            .replace("NEXT", &set.replace("ID", "nxt"));
        fs::write(&path, old).unwrap();

        let mut state = State::load(&path);

        assert!(!state.keep_cache, "the file was read, not given up on");
        assert_eq!(state.current.as_ref().unwrap().photos[0].id, "cur");
        assert_eq!(state.next.as_ref().unwrap().photos[0].id, "nxt");
        assert_eq!(state.queue[&SourceId::Wallhaven][0].id, "q1");
        assert_eq!((state.last_rotated, state.pexels_pages), (7, Some(3)));
        assert!(state.hidden.is_empty());
        assert!(state.recent.is_empty(), "saved before #108");

        // And it keeps a hidden photo from then on.
        state.hide(HiddenPhoto {
            source: SourceId::Wallhaven,
            id: "q1".into(),
        });
        state.save(&path).unwrap();
        assert_eq!(State::load(&path), state);
    }

    /// Whatever is where the fingerprints should be, the rest is read as if
    /// they weren't there (#108).
    #[test]
    fn a_damaged_list_of_recent_photos_costs_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let mut state = State {
            current: one(dir.path(), "cur", 1),
            last_rotated: 42,
            pexels_pages: Some(3),
            ..State::default()
        };
        state.hide(HiddenPhoto {
            source: SourceId::Favorites,
            id: "fav-a.jpg".into(),
        });
        state.save(&path).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        let empty = r#""recent": """#;
        assert!(saved.contains(empty), "{saved}");
        for damage in [
            "null",
            "7",
            "[1, 2]",
            r#"{"a": 1}"#,
            r#""?""#,
            r#""\u0000 \u00e9\ud83d\ude00 not a list of fingerprints at all""#,
        ] {
            let text = saved.replace(empty, &format!(r#""recent": {damage}"#));
            fs::write(&path, text).unwrap();
            assert_eq!(State::load(&path), state, "{damage}");
        }
    }

    #[test]
    fn reads_state_saved_by_version_0_1() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        let old = r#"{"current": {"id": "x", "file": "/c/x.jpg", "author": "A",
            "author_url": "", "photo_url": "", "preview_url": "", "location": null,
            "description": null, "download_location": "", "color": null},
            "next": null, "last_rotated": 7, "topic_ids": {}}"#;
        fs::write(&path, old).unwrap();
        let state = State::load(&path);
        assert_eq!(state.last_rotated, 7);
        let current = state.current.unwrap();
        assert_eq!(current.layout(), Layout::Same("/c/x.jpg".into()));
    }
}
