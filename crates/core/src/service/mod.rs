//! The rotation worker. One thread owns the state and cache; the UI talks
//! to it through [`Command`]s and gets [`Snapshot`]s back, so nothing else
//! touches `state.json` or the images folder.
//!
//! `config.toml` has more than one writer: the settings screen's Save (on
//! the Tauri command thread), this worker's Pause, and the first-run
//! defaults that `Config::load_or_create` writes from either side (for
//! example via [`favorites_folder`]). They all go through
//! `Config::update` or `Config::load_or_create`, which hold one
//! process-wide lock while they read, change and write the file (#92). The
//! worker never saves its own copy of the config; after a write it adopts
//! the file (`Reload`).
//!
//! Photos come from the sources ticked in Settings. Each source's answers
//! are queued, so most rotations need no search request; each photo is
//! taken from a randomly ordered source, and a source that fails or is
//! rate-limited rests while the others (and finally the favorites folder)
//! fill in.

mod favorites;
mod hidden;
mod names;
mod picker;
mod rotation;
#[cfg(test)]
mod test_support;
mod view;

pub use favorites::favorites_folder;
pub use view::{Settings, Snapshot, WallpaperView};

use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Result;

use crate::config::{Config, Keys, Unparseable};
use crate::net::Http;
use crate::paths::Paths;
use crate::source::{unsplash, SourceId};
use crate::store::{HiddenPhoto, Set, State};
use crate::wallpaper::{Display, Layout};
use crate::{log, net, store};

const TICK: Duration = Duration::from_secs(60);
/// Wait this long after every source failed before trying again on a tick.
const RETRY_AFTER_SECS: u64 = 15 * 60;
const FALLBACK_SIZE: (u32, u32) = (3840, 2160);
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Rotate now: every display, or (with a photo per display) only the
    /// display showing the current photo at this position.
    Next(Option<usize>),
    /// Copy a current photo (by position) or all of them into the
    /// favorites folder.
    Favorite(Option<usize>),
    /// Never show the current photo at this position again, and replace it as
    /// `Next` does. The ID says which photo was meant: if another one is there
    /// by the time this is handled, nothing is hidden.
    Hide {
        index: usize,
        id: String,
    },
    /// Take the photo with this ID off the hidden list, if it was the last
    /// one hidden.
    UndoHide {
        id: String,
    },
    /// Empty the hidden list.
    ClearHidden,
    /// Re-read the config file (after the settings screen saves it).
    Reload,
    SetPaused(bool),
    /// Check whether a rotation or prefetch is due.
    Tick,
    Shutdown,
}
pub type ApplyFn = Box<dyn Fn(&Layout) -> Result<()> + Send>;
pub type DisplaysFn = Box<dyn Fn() -> Vec<Display> + Send>;
pub type NotifyFn = Box<dyn Fn(&Snapshot) + Send>;
/// Seconds since the Unix epoch.
pub type ClockFn = Box<dyn Fn() -> u64 + Send>;

/// How the worker reaches the platform and the UI.
pub struct Hooks {
    /// Sets the wallpaper. Must hop to the main thread on macOS.
    pub apply: ApplyFn,
    /// The connected displays, sized in physical pixels. Empty if unknown.
    pub displays: DisplaysFn,
    /// Called whenever the snapshot changes.
    pub notify: NotifyFn,
}
/// A source is left alone for `secs` from `since`.
#[derive(Debug, Clone, Copy)]
struct Rest {
    since: u64,
    secs: u64,
}

impl Rest {
    /// Seconds left at `now`; 0 once it is over.
    fn left(self, now: u64) -> u64 {
        self.since.saturating_add(self.secs).saturating_sub(now)
    }
}

pub struct Service {
    paths: Paths,
    config: Config,
    state: State,
    hooks: Hooks,
    http: Http,
    clock: ClockFn,
    /// Displays as of the last check, to notice monitors coming and going.
    displays: Vec<Display>,
    busy: bool,
    error: Option<String>,
    notice: Option<String>,
    last_failed_fetch: u64,
    /// The error on show, if it says that placing the photos again failed.
    placing_error: Option<String>,
    /// Why the state couldn't be saved, until it is. Every tick tries again.
    save_error: Option<String>,
    /// The displays for which the cache cap had to drop a prefetched set.
    /// Prefetching waits until the cap, the sources or the displays
    /// change; without this, every tick would download a set only to
    /// delete it again.
    prefetch_over_cap: Option<Vec<Display>>,
    /// Sources resting after an error.
    resting: HashMap<SourceId, Rest>,
    /// Sources that couldn't give a new batch while they still had photos
    /// queued. Those are used, but no batch is asked for until this is over.
    no_batches: HashMap<SourceId, Rest>,
    /// The resting sources that had offered only hidden photos. They needn't
    /// rest once a photo leaves the hidden list.
    all_hidden: HashSet<SourceId>,
    /// The photo hidden last, until that is undone or the list is cleared.
    last_hidden: Option<HiddenPhoto>,
    rng: u64,
    /// Whether `UNSPLASH_ACCESS_KEY` and `PEXELS_API_KEY` win over the
    /// config's keys.
    env_keys: bool,
    /// The config file couldn't be parsed, so `config` is the defaults rather
    /// than what the user saved.
    on_fallback_defaults: bool,
}
impl Service {
    pub fn new(paths: Paths, hooks: Hooks) -> Result<Self> {
        Self::build(paths, hooks, Http::default(), true)
    }

    /// A worker that sends its requests through `http` (tests point it at a
    /// local stub) and takes keys only from the config file, never from the
    /// environment.
    pub fn with_http(paths: Paths, hooks: Hooks, http: Http) -> Result<Self> {
        Self::build(paths, hooks, http, false)
    }

    /// Decides what is due by `clock` instead of the system's (tests move it).
    pub fn with_clock(mut self, clock: ClockFn) -> Self {
        self.clock = clock;
        self
    }

    /// Makes the same random choices for the same `seed`, so that a test can
    /// be repeated.
    pub fn with_random(mut self, seed: u64) -> Self {
        self.rng = seed | 1;
        self
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    fn build(paths: Paths, hooks: Hooks, http: Http, env_keys: bool) -> Result<Self> {
        // A file from an older version, or one the user made. A save would do
        // this too, but there may never be one.
        let limited = store::limit_to_current_user(&paths.config_file);
        // A broken file is logged and left for the user to fix: Save and Pause
        // keep failing on it, so nothing writes these defaults over it.
        let (config, broken) = match Config::load_or_create(&paths.config_file) {
            Ok(config) => (config, None),
            Err(e) if e.is::<Unparseable>() => (Config::default(), Some(e)),
            Err(e) => return Err(e),
        };
        let state = State::load(&paths.state_file);
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1);
        let service = Self {
            paths,
            config,
            state,
            hooks,
            http,
            clock: Box::new(crate::now),
            displays: Vec::new(),
            busy: false,
            error: None,
            notice: None,
            last_failed_fetch: 0,
            placing_error: None,
            save_error: None,
            prefetch_over_cap: None,
            resting: HashMap::new(),
            no_batches: HashMap::new(),
            all_hidden: HashSet::new(),
            last_hidden: None,
            rng: seed | 1,
            env_keys,
            on_fallback_defaults: broken.is_some(),
        };
        if service.state.keep_cache {
            service.log(
                "the saved state was lost, so cached images are kept until a new photo is on screen",
            );
        }
        if let Err(e) = limited {
            service.log(&format!(
                "could not limit the settings to the current user: {e}"
            ));
        }
        if let Some(e) = broken {
            service.log(&format!("error: {e:#}; using the default settings"));
        }
        Ok(service)
    }

    /// The user's "start at login" choice, or `None` while a broken config
    /// has the service on defaults: those say nothing about what the user
    /// chose, so they mustn't change the login item.
    pub fn saved_start_at_login(&self) -> Option<bool> {
        (!self.on_fallback_defaults).then_some(self.config.start_at_login)
    }

    /// The Unsplash and Pexels keys in use.
    fn keys(&self) -> Keys {
        self.config.keys(self.env_keys)
    }

    /// Starts the worker thread and returns its command channel.
    pub fn spawn(self) -> (Sender<Command>, JoinHandle<()>) {
        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("rotator".into())
            .spawn(move || self.run(rx))
            .expect("could not start the rotator thread");
        (tx, handle)
    }

    /// What the worker does first.
    pub fn start(&mut self) {
        // Clean up anything left from a crash before doing anything else.
        for file in [&self.paths.state_file, &self.paths.config_file] {
            if let (Some(dir), Some(name)) = (file.parent(), file.file_name()) {
                store::remove_leftovers(dir, &format!("{}.", name.to_string_lossy()), ".tmp");
            }
        }
        let (start, end) = favorites::PART;
        store::remove_leftovers(&self.favorites_dir(), start, end);
        self.cleanup();
        self.handle(Command::Tick);
    }

    fn run(mut self, rx: Receiver<Command>) {
        self.start();
        loop {
            let command = match rx.recv_timeout(TICK) {
                Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(command) => command,
                Err(RecvTimeoutError::Timeout) => Command::Tick,
            };
            self.handle(command);
        }
    }

    /// Every wait is counted from a time on the computer's clock. One from the
    /// future means that clock has been put back (#117), so the wait starts
    /// again now: it is never longer than usual, and never skipped.
    fn restart_waits_from_the_future(&mut self) {
        let now = self.now();
        self.last_failed_fetch = self.last_failed_fetch.min(now);
        let rests = self
            .resting
            .values_mut()
            .chain(self.no_batches.values_mut());
        for rest in rests {
            rest.since = rest.since.min(now);
        }
        if self.state.last_rotated > now {
            self.log("the last rotation is in the future, so the clock was changed");
            self.state.last_rotated = now;
            self.save_state();
        }
    }

    pub fn handle(&mut self, command: Command) {
        self.restart_waits_from_the_future();
        match command {
            Command::Next(only) => {
                self.notice = None;
                self.rotate_and_prefetch(only);
            }
            Command::Favorite(index) => {
                match self.favorite(index) {
                    Ok(saved) => self.notice = Some(saved),
                    Err(e) => self.fail(e),
                }
                self.publish();
            }
            Command::Hide { index, id } => self.hide(index, &id),
            Command::UndoHide { id } => {
                self.undo_hide(&id);
                self.publish();
            }
            Command::ClearHidden => {
                self.clear_hidden();
                self.publish();
            }
            Command::Reload => {
                self.notice = None;
                self.reload();
                self.handle(Command::Tick);
            }
            Command::SetPaused(paused) => {
                // The settings screen writes the file too, and may have saved
                // since this was queued: change only `paused` on disk, then
                // adopt the file, so its settings aren't lost.
                match self.save_paused(paused) {
                    Ok(()) => self.reload(),
                    Err(e) => self.fail(e),
                }
                self.publish();
            }
            Command::Tick => {
                if self.save_error.is_some() {
                    self.save_state();
                }
                self.check_displays();
                if self.rotation_due() {
                    self.notice = None;
                    self.rotate_and_prefetch(None);
                } else {
                    self.prefetch_if_needed();
                    self.publish();
                }
            }
            Command::Shutdown => {}
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let next_rotation_at = (!self.config.paused && self.config.interval_minutes > 0)
            .then(|| self.state.last_rotated.saturating_add(self.interval_secs()));
        let keys = self.keys();
        Snapshot {
            current: self
                .state
                .current
                .iter()
                .flat_map(|set| &set.photos)
                .map(WallpaperView::from)
                .collect(),
            busy: self.busy,
            error: self.error.clone(),
            notice: self.notice.clone(),
            needs_setup: !self.can_fetch(),
            has_unsplash_key: !keys.unsplash.is_empty(),
            has_pexels_key: !keys.pexels.is_empty(),
            settings: Settings::from_config(&self.config),
            photographer_note: unsplash::photographer_ignored(
                &self.config.query,
                &self.config.collections,
                &self.config.username,
            ),
            next_rotation_at,
            favorites_dir: self.favorites_dir().display().to_string(),
            hidden_count: self.state.hidden.len(),
            last_hidden: self.last_hidden.as_ref().map(|h| h.id.clone()),
        }
    }

    pub fn current_layout(&self) -> Option<Layout> {
        self.state.current.as_ref().map(Set::layout)
    }

    fn publish(&self) {
        (self.hooks.notify)(&self.snapshot());
    }

    fn fail(&mut self, e: anyhow::Error) {
        let message = self.scrub(&format!("{e:#}"));
        log::write(&self.paths.log_file, &format!("error: {message}"));
        self.error = Some(message);
    }

    fn log(&self, message: &str) {
        log::write(&self.paths.log_file, &self.scrub(message));
    }

    /// `text` without the keys: the saved ones and the environment's. A
    /// source's error can quote its reply, and a reply can quote a key.
    fn scrub(&self, text: &str) -> String {
        let env = self.config.keys(true);
        let saved = self.config.keys(false);
        net::scrub(
            text,
            &[&env.unsplash, &env.pexels, &saved.unsplash, &saved.pexels],
        )
    }

    fn save_paused(&self, paused: bool) -> Result<()> {
        Config::update(&self.paths.config_file, |config| {
            config.paused = paused;
            Ok(())
        })
        .map(drop)
    }

    fn reload(&mut self) {
        match Config::load_or_create(&self.paths.config_file) {
            Ok(config) => {
                if !config.same_source(&self.config) {
                    // Prefetched and queued photos came from the old settings.
                    self.state.next = None;
                    self.state.queue.clear();
                    self.state.pexels_pages = None;
                    self.last_failed_fetch = 0;
                    self.resting.clear();
                    self.no_batches.clear();
                    self.all_hidden.clear();
                    self.prefetch_over_cap = None;
                }
                if config.cache_cap_mb != self.config.cache_cap_mb {
                    self.prefetch_over_cap = None;
                }
                if config.keys(self.env_keys) != self.keys() {
                    self.last_failed_fetch = 0;
                    self.resting.clear();
                    self.no_batches.clear();
                    self.all_hidden.clear();
                }
                self.config = config;
                self.on_fallback_defaults = false;
                self.error = None;
                self.save_state();
                self.cleanup();
            }
            Err(e) => self.fail(e),
        }
    }

    /// Asks the platform for the displays. Keeps the last known list and
    /// returns false if it can't say. Logs each new list with every display's
    /// size and scale.
    fn read_displays(&mut self) -> bool {
        let live = (self.hooks.displays)();
        if live.is_empty() {
            return false;
        }
        if live != self.displays {
            let list: Vec<String> = live.iter().map(Display::describe).collect();
            self.log(&format!("displays: {}", list.join("; ")));
            self.displays = live;
        }
        true
    }

    /// The displays now, or the last known ones if the platform can't say.
    fn live_displays(&mut self) -> Vec<Display> {
        self.read_displays();
        self.displays.clone()
    }

    /// Whether to show a different photo on each of these displays.
    fn each(&self, displays: &[Display]) -> bool {
        self.config.per_display && displays.len() > 1
    }

    /// Places the current photos again when the displays aren't the ones they
    /// were last placed for, so a new display isn't left with an old or
    /// deleted photo: monitors came, went or changed, now or while the app
    /// was closed. Tried on every tick until the system accepts it. Fresh
    /// photos sized for the new layout come with the next rotation.
    fn check_displays(&mut self) {
        if !self.read_displays() {
            return;
        }
        let live = self.displays.clone();
        let Some(current) = self.state.current.clone() else {
            return;
        };
        // A photo that is gone can't be placed; it is due to be replaced.
        if store::same_displays(&self.state.placed_for, &live)
            || !current.photos.iter().all(|w| w.file.exists())
        {
            return;
        }
        self.log(&format!("displays changed: {} connected", live.len()));
        let set = match current.spanned {
            Some(_) => self.stitch(current, &live),
            None => Ok(current),
        };
        match set.and_then(|set| self.place(set, live)) {
            Ok(()) => {
                if self.placing_error.is_some() && self.placing_error == self.error {
                    self.error = None;
                }
                self.placing_error = None;
                self.save_state();
            }
            Err(e) => {
                self.fail(e);
                self.placing_error = self.error.clone();
            }
        }
        // Either way one stitched image is no longer needed.
        self.cleanup();
    }

    fn rotation_due(&self) -> bool {
        if !self.can_fetch() {
            return false;
        }
        let current_missing = self.state.current.as_ref().is_none_or(|s| !s.on_disk());
        if current_missing {
            // No wallpaper yet (or the OS purged the cache): get one, unless
            // the last attempt just failed.
            return self.now() >= self.last_failed_fetch + RETRY_AFTER_SECS;
        }
        !self.config.paused
            && self.config.interval_minutes > 0
            && self.now() >= self.state.last_rotated.saturating_add(self.interval_secs())
            && self.now() >= self.last_failed_fetch + RETRY_AFTER_SECS
    }

    /// The rotation interval in seconds; a huge hand-edited value saturates.
    fn interval_secs(&self) -> u64 {
        self.config.interval_minutes.saturating_mul(60)
    }

    fn save_state(&mut self) {
        match self.state.save(&self.paths.state_file) {
            Ok(()) => {
                let old = self.save_error.take();
                if old.is_some() && old == self.error {
                    self.error = None;
                }
            }
            Err(e) => {
                let message = self.scrub(&format!("{e:#}"));
                if self.save_error.is_none() {
                    self.log(&format!("error: {message}"));
                    self.save_error = Some(message);
                }
                // What went wrong before this says more.
                if self.error.is_none() {
                    self.error = self.save_error.clone();
                }
            }
        }
    }

    fn cleanup(&mut self) {
        match store::cleanup(
            &self.paths.images_dir,
            &mut self.state,
            self.config.cache_cap_bytes(),
        ) {
            Ok(report) => {
                if report.removed_files > 0 {
                    self.log(&format!(
                        "cleanup removed {} files ({} KB)",
                        report.removed_files,
                        report.removed_bytes / 1024
                    ));
                }
                if report.dropped_next {
                    self.save_state();
                    if self.prefetch_over_cap.as_ref() != Some(&self.displays) {
                        self.prefetch_over_cap = Some(self.displays.clone());
                        self.log(
                            "prefetch paused: the cache cap is too small for a prefetched photo",
                        );
                    }
                }
            }
            Err(e) => self.fail(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::now;
    use crate::service::rotation::largest;
    use crate::service::test_support::{cached, screen, service};
    use std::fs;

    #[test]
    fn interval_and_pause_control_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let mut svc = service(dir.path());
        svc.config.access_key = "k".into();
        svc.state.current = Some(cached(&svc, "cur"));
        svc.state.last_rotated = now();
        assert!(!svc.rotation_due());
        svc.state.last_rotated = now() - 25 * 3600;
        assert!(svc.rotation_due());
        svc.config.paused = true;
        assert!(!svc.rotation_due());
        svc.config.paused = false;
        svc.config.interval_minutes = 0;
        assert!(!svc.rotation_due());
        // A purged cache file triggers a fresh photo even when paused.
        svc.config.paused = true;
        fs::remove_file(&svc.state.current.as_ref().unwrap().photos[0].file).unwrap();
        assert!(svc.rotation_due());
    }

    #[test]
    fn huge_intervals_saturate_instead_of_overflowing() {
        let dir = tempfile::tempdir().unwrap();
        let mut svc = service(dir.path());
        svc.config.access_key = "k".into();
        svc.state.current = Some(cached(&svc, "cur"));
        svc.state.last_rotated = now();
        // The first interval whose seconds don't fit in a u64, and the largest.
        for minutes in [u64::MAX / 60 + 1, u64::MAX] {
            svc.config.interval_minutes = minutes;
            assert!(!svc.rotation_due(), "{minutes} minutes");
            assert_eq!(svc.snapshot().next_rotation_at, Some(u64::MAX));
        }
    }

    #[test]
    fn largest_covers_every_display() {
        let screens = [screen("1", 3024, 1964), screen("2", 2560, 2880)];
        assert_eq!(largest(&screens), Some((3024, 2880)));
        assert_eq!(largest(&[]), None);
    }
}
