//! A worker wired to a local stub API, a temporary folder and fake
//! displays, driven only through its public surface.

pub mod stub_api;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use image::{Rgb, RgbImage};
use rotator_core::config::Config;
use rotator_core::paths::Paths;
use rotator_core::service::{Command, Hooks, Service, Snapshot};
use rotator_core::source::SourceId;
use rotator_core::store::State;
use rotator_core::wallpaper::{Display, Layout};
use tempfile::TempDir;

use stub_api::StubApi;

pub const UNSPLASH_KEY: &str = "test-key";
pub const PEXELS_KEY: &str = "test-pexels-key";

pub struct World {
    pub api: StubApi,
    pub paths: Paths,
    pub svc: Service,
    /// The displays the worker sees; change it to plug screens in or out.
    pub screens: Arc<Mutex<Vec<Display>>>,
    /// Makes setting the wallpaper fail while set.
    pub apply_fails: Arc<AtomicBool>,
    /// How many seconds the worker's clock is ahead of the real one.
    pub clock_ahead: Arc<AtomicI64>,
    applied: Arc<Mutex<Vec<Layout>>>,
    _dir: TempDir,
}

impl World {
    pub fn new(config: Config, screens: Vec<Display>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        config.save(&paths.config_file).unwrap();
        Self::start(dir, paths, screens)
    }

    /// A worker that starts on this exact config file, valid or not.
    pub fn with_config_file(bytes: &[u8], screens: Vec<Display>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        fs::create_dir_all(paths.config_file.parent().unwrap()).unwrap();
        fs::write(&paths.config_file, bytes).unwrap();
        Self::start(dir, paths, screens)
    }

    /// A worker that starts on the exact `state.json` that `state` writes
    /// for these paths, valid or not, with `cached` files already in the
    /// image cache.
    pub fn with_state_file(
        config: Config,
        state: impl FnOnce(&Paths) -> Vec<u8>,
        cached: &[&str],
        screens: Vec<Display>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        config.save(&paths.config_file).unwrap();
        fs::create_dir_all(paths.state_file.parent().unwrap()).unwrap();
        fs::write(&paths.state_file, state(&paths)).unwrap();
        fs::create_dir_all(&paths.images_dir).unwrap();
        for name in cached {
            fs::write(paths.images_dir.join(name), b"jpeg").unwrap();
        }
        Self::start(dir, paths, screens)
    }

    fn start(dir: TempDir, paths: Paths, screens: Vec<Display>) -> Self {
        let api = StubApi::start();
        let applied = Arc::new(Mutex::new(Vec::new()));
        let screens = Arc::new(Mutex::new(screens));
        let apply_fails = Arc::new(AtomicBool::new(false));
        let hooks = Hooks {
            apply: Box::new({
                let (applied, fails) = (applied.clone(), apply_fails.clone());
                move |layout| {
                    if fails.load(Ordering::SeqCst) {
                        anyhow::bail!("no display");
                    }
                    applied.lock().unwrap().push(layout.clone());
                    Ok(())
                }
            }),
            displays: Box::new({
                let screens = screens.clone();
                move || screens.lock().unwrap().clone()
            }),
            notify: Box::new(|_| {}),
        };
        let clock_ahead = Arc::new(AtomicI64::new(0));
        let clock = Box::new({
            let ahead = clock_ahead.clone();
            move || rotator_core::now().saturating_add_signed(ahead.load(Ordering::SeqCst))
        });
        let svc = Service::with_http(paths.clone(), hooks, api.http())
            .unwrap()
            .with_clock(clock);
        Self {
            api,
            paths,
            svc,
            screens,
            apply_fails,
            clock_ahead,
            applied,
            _dir: dir,
        }
    }

    /// Quits this worker and starts a new one on the same files, as when
    /// the app restarts.
    pub fn restart(self) -> Self {
        let screens = self.screens.lock().unwrap().clone();
        drop(self.svc);
        Self::start(self._dir, self.paths, screens)
    }

    /// Starts the worker thread as the app does, lets it finish its startup
    /// work (cleanup and the first tick) and stops it. Returns what the
    /// worker left: the files in the image cache, sorted, and the layouts it
    /// set.
    pub fn start_up(self) -> (Vec<PathBuf>, Vec<Layout>) {
        let (tx, handle) = self.svc.spawn();
        tx.send(Command::Shutdown).unwrap();
        handle.join().unwrap();
        let mut files: Vec<PathBuf> = fs::read_dir(&self.paths.images_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        let applied = self.applied.lock().unwrap().clone();
        (files, applied)
    }

    pub fn run(&mut self, command: Command) -> Snapshot {
        self.svc.handle(command);
        self.svc.snapshot()
    }

    /// Saves a changed config, as the settings screen does, and reloads.
    pub fn configure(&mut self, change: impl FnOnce(&mut Config)) -> Snapshot {
        let mut config = Config::load_or_create(&self.paths.config_file).unwrap();
        change(&mut config);
        config.save(&self.paths.config_file).unwrap();
        self.run(Command::Reload)
    }

    /// The state as saved on disk.
    pub fn state(&self) -> State {
        State::load(&self.paths.state_file)
    }

    /// Every layout the worker set, oldest first.
    pub fn applied(&self) -> Vec<Layout> {
        self.applied.lock().unwrap().clone()
    }

    /// The same list, to look at while the worker is busy.
    pub fn applied_so_far(&self) -> Arc<Mutex<Vec<Layout>>> {
        self.applied.clone()
    }

    /// Files in the image cache, sorted.
    pub fn cached_files(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = fs::read_dir(&self.paths.images_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        files.sort();
        files
    }

    pub fn favorites_dir(&self) -> PathBuf {
        self.paths.default_favorites_dir.clone()
    }

    /// Puts 300x200 PNGs in the favorites folder.
    pub fn add_favorites(&self, names: &[&str]) {
        let dir = self.favorites_dir();
        fs::create_dir_all(&dir).unwrap();
        for name in names {
            RgbImage::from_pixel(300, 200, Rgb([10, 120, 200]))
                .save(dir.join(name))
                .unwrap();
        }
    }
}

/// A config using `sources`, with both keys set.
pub fn config(sources: &[SourceId]) -> Config {
    Config {
        access_key: UNSPLASH_KEY.into(),
        pexels_key: PEXELS_KEY.into(),
        sources: sources.to_vec(),
        ..Config::default()
    }
}

pub fn screen(id: &str, width: u32, height: u32) -> Display {
    Display {
        id: id.into(),
        name: format!("Screen {id}"),
        x: 0,
        y: 0,
        width,
        height,
        scale: 1.0,
        layout_scale: None,
    }
}
