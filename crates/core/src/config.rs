use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::source::{spec, KeyKind, SourceId};

/// The smallest image cache, in megabytes. `ui/app.js` and `ui/index.html`
/// repeat it for the settings form, which can't import it.
pub const MIN_CACHE_MB: u64 = 20;

/// User settings, stored as TOML in the platform config folder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Unsplash access key. `UNSPLASH_ACCESS_KEY` in the environment wins.
    pub access_key: String,
    /// Pexels API key. `PEXELS_API_KEY` in the environment wins.
    pub pexels_key: String,
    /// Photo sources to mix; each photo comes from one of these.
    pub sources: Vec<SourceId>,
    /// Search text, such as "mountains", for Unsplash, Pexels and Wallhaven.
    /// Unsplash uses one selection: search, then collections, then
    /// `username`, then topics.
    pub query: String,
    /// Unsplash topic slugs or IDs, such as "wallpapers" or "nature".
    pub topics: Vec<String>,
    /// Public Unsplash collection IDs; used when search is empty, before topics.
    pub collections: Vec<String>,
    /// Optional Unsplash photographer, used instead of topics when search and
    /// collections are empty. Unsplash can't combine it with either.
    pub username: String,
    /// Minutes between rotations. 0 means only rotate on request.
    pub interval_minutes: u64,
    pub paused: bool,
    /// Hard cap for the image cache in megabytes.
    pub cache_cap_mb: u64,
    /// Where "Save to favorites" copies photos. Defaults to
    /// `<Pictures>/Wallpaper Favorites`.
    pub favorites_dir: Option<PathBuf>,
    pub start_at_login: bool,
    /// A different photo on each display, each sized for it.
    pub per_display: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            access_key: String::new(),
            pexels_key: String::new(),
            sources: vec![SourceId::Unsplash],
            query: String::new(),
            topics: vec!["wallpapers".into()],
            collections: Vec::new(),
            username: String::new(),
            interval_minutes: 24 * 60,
            paused: false,
            cache_cap_mb: 200,
            favorites_dir: None,
            start_at_login: true,
            per_display: false,
        }
    }
}

impl Config {
    /// Loads the config, writing the defaults on first run. A file that exists
    /// but can't be parsed is an [`Unparseable`] error and stays as it is.
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if let Some(config) = Self::read(path)? {
            return Ok(config);
        }
        let _writing = write_lock();
        // Another thread may have written the file since the read above.
        if let Some(config) = Self::read(path)? {
            return Ok(config);
        }
        let config = Self::default();
        config.save(path)?;
        Ok(config)
    }

    /// Loads the config (the defaults if there is no file), applies `change`
    /// and saves the result, all under one process-wide lock (#92). Every
    /// write of `config.toml` goes through here or `load_or_create`, so the
    /// settings screen and the worker's Pause can't each write back a copy
    /// that is missing the other's change. Nothing is written if `change`
    /// fails or the file can't be parsed.
    pub fn update(path: &Path, change: impl FnOnce(&mut Self) -> Result<()>) -> Result<Self> {
        let _writing = write_lock();
        let mut config = Self::read(path)?.unwrap_or_default();
        change(&mut config)?;
        config.save(path)?;
        Ok(config)
    }

    /// The saved config, or `None` if there is no file.
    fn read(path: &Path) -> Result<Option<Self>> {
        match fs::read(path) {
            Ok(bytes) => Self::parse(&bytes).map(Some).map_err(|problem| {
                Unparseable {
                    path: path.to_path_buf(),
                    problem,
                }
                .into()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("could not read {}", path.display())),
        }
    }

    /// The settings in `bytes`, or what is wrong with them. The parser's own
    /// `Display` quotes the offending line, which can hold an API key, and
    /// this text goes to the log, so it gives only the line number and message.
    fn parse(bytes: &[u8]) -> std::result::Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(|_| "the file is not UTF-8 text")?;
        toml::from_str(text).map_err(|e: toml::de::Error| match e.span() {
            Some(span) => {
                let before = &bytes[..span.start.min(bytes.len())];
                let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
                format!("line {line}: {}", e.message())
            }
            None => e.message().to_string(),
        })
    }

    /// Writes this config over the file, for the current user only, without
    /// taking the lock. App code changes the file through [`Config::update`]
    /// instead, so a concurrent writer's change isn't lost; this is for
    /// first-run writes under the lock and for tests that set up a file.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        crate::store::write_for_current_user(path, text.as_bytes())
    }

    /// The keys in use, trimmed. With `env`, `UNSPLASH_ACCESS_KEY` and
    /// `PEXELS_API_KEY` win over the saved keys when they are set.
    pub fn keys(&self, env: bool) -> Keys {
        Keys {
            unsplash: env_or("UNSPLASH_ACCESS_KEY", env, &self.access_key),
            pexels: env_or("PEXELS_API_KEY", env, &self.pexels_key),
        }
    }

    pub fn cache_cap_bytes(&self) -> u64 {
        self.cache_cap_mb
            .max(MIN_CACHE_MB)
            .saturating_mul(1024 * 1024)
    }

    /// The settings that shape fetched photos; prefetched photos are dropped
    /// when these change.
    pub fn same_source(&self, other: &Config) -> bool {
        self.query.trim() == other.query.trim()
            && self.topics == other.topics
            && self.collections == other.collections
            && self.username == other.username
            && self.per_display == other.per_display
            && self.sources == other.sources
    }
}

/// Held while a thread reads, changes and writes `config.toml`. It guards no
/// data, so a thread that panicked while holding it leaves nothing broken:
/// the poison is ignored rather than failing every later save.
fn write_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The config file exists but doesn't hold valid settings. Only a hand edit
/// gets it there.
#[derive(Debug)]
pub struct Unparseable {
    path: PathBuf,
    problem: String,
}

impl std::fmt::Display for Unparseable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "could not parse {}: {}",
            self.path.display(),
            self.problem
        )
    }
}

impl std::error::Error for Unparseable {}

/// The keys for the keyed sources; empty when not set.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Keys {
    pub unsplash: String,
    pub pexels: String,
}

impl Keys {
    /// The key of this kind; empty when not set.
    pub fn get(&self, kind: KeyKind) -> &str {
        match kind {
            KeyKind::Unsplash => &self.unsplash,
            KeyKind::Pexels => &self.pexels,
        }
    }

    /// Whether `source` has the key it needs, if it needs one.
    pub fn allow(&self, source: SourceId) -> bool {
        spec(source)
            .key
            .is_none_or(|kind| !self.get(kind).is_empty())
    }
}

fn env_or(var: &str, env: bool, fallback: &str) -> String {
    let from_env = if env { std::env::var(var).ok() } else { None };
    from_env
        .filter(|k| !k.trim().is_empty())
        .unwrap_or_else(|| fallback.to_string())
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_load_writes_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/config.toml");
        let config = Config::load_or_create(&path).unwrap();
        assert_eq!(config, Config::default());
        assert!(path.exists());
        assert_eq!(Config::load_or_create(&path).unwrap(), config);
    }

    #[test]
    fn update_starts_from_the_defaults_and_saves_the_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/config.toml");
        let updated = Config::update(&path, |c| {
            c.paused = true;
            Ok(())
        })
        .unwrap();
        let expected = Config {
            paused: true,
            ..Config::default()
        };
        assert_eq!(updated, expected);
        assert_eq!(Config::load_or_create(&path).unwrap(), expected);
    }

    #[test]
    fn update_writes_nothing_when_the_change_fails_or_the_file_is_broken() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        Config::default().save(&path).unwrap();
        let before = fs::read(&path).unwrap();
        let err = Config::update(&path, |c| {
            c.paused = true;
            anyhow::bail!("bad collection")
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "bad collection");
        assert_eq!(fs::read(&path).unwrap(), before);

        fs::write(&path, b"paused = [").unwrap();
        let err = Config::update(&path, |_| Ok(())).unwrap_err();
        assert!(err.downcast_ref::<Unparseable>().is_some(), "{err:#}");
        assert_eq!(fs::read(&path).unwrap(), b"paused = [");
    }

    /// The permission bits of `path`.
    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn settings_are_saved_for_the_current_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/config.toml");
        Config::load_or_create(&path).unwrap();
        assert_eq!(format!("{:o}", mode(&path)), "600");
    }

    #[cfg(unix)]
    #[test]
    fn the_next_save_updates_the_mode_of_an_existing_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for before in [0o644, 0o666, 0o640] {
            fs::write(&path, "query = \"mountains\"\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(before)).unwrap();
            let config = Config::update(&path, |c| {
                c.paused = true;
                Ok(())
            })
            .unwrap();
            assert_eq!(config.query, "mountains");
            assert_eq!(format!("{:o}", mode(&path)), "600", "was {before:o}");
        }
    }

    /// A child process with a file size limit is killed by the system part-way
    /// through a save. The temporary file it leaves has the same mode as the
    /// finished one, and `config.toml` is as it was. The app finds that file
    /// at a later start.
    #[cfg(unix)]
    #[test]
    fn an_interrupted_save_leaves_a_file_for_the_current_user() {
        let child = "ROTATOR_SAVE_TEST_CHILD";
        if let Some(path) = std::env::var_os(child) {
            let config = Config {
                query: "m".repeat(100_000),
                ..Config::default()
            };
            let saved = config.save(Path::new(&path));
            panic!("the save was not interrupted: {saved:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        Config::default().save(&path).unwrap();
        let before = fs::read(&path).unwrap();
        let output = std::process::Command::new("sh")
            .args(["-c", "ulimit -c 0; ulimit -f 8; exec \"$0\" \"$@\""])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "config::tests::an_interrupted_save_leaves_a_file_for_the_current_user",
            ])
            .env(child, &path)
            .output()
            .unwrap();
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| *p != path)
            .collect();
        assert_eq!(left.len(), 1, "{left:?} {output:?}");
        assert!(fs::metadata(&left[0]).unwrap().len() > 0);
        assert_eq!(format!("{:o}", mode(&left[0])), "600");
        assert_eq!(fs::read(&path).unwrap(), before);

        let hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
        let file = fs::OpenOptions::new().write(true).open(&left[0]).unwrap();
        file.set_modified(hours_ago).unwrap();
        let found = crate::store::remove_leftovers(dir.path(), "config.toml.", ".tmp");
        assert_eq!(found, 1);
        assert!(!left[0].exists() && path.exists());
    }

    /// #92: the first-run write in `load_or_create` takes the same lock and
    /// looks again, so it can't put the defaults over a change saved while
    /// it was deciding the file was missing. Bounded rounds, no spinning.
    #[test]
    fn first_run_defaults_never_overwrite_an_overlapping_update() {
        use std::sync::{Arc, Barrier};
        use std::thread;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for round in 0..200 {
            let _ = fs::remove_file(&path);
            let barrier = Arc::new(Barrier::new(2));
            let updater = {
                let (barrier, path) = (barrier.clone(), path.clone());
                thread::spawn(move || {
                    barrier.wait();
                    Config::update(&path, |c| {
                        c.paused = true;
                        Ok(())
                    })
                    .unwrap();
                })
            };
            barrier.wait();
            Config::load_or_create(&path).unwrap();
            updater.join().unwrap();
            assert!(
                Config::load_or_create(&path).unwrap().paused,
                "round {round}: the defaults overwrote the update"
            );
        }
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "query = \"mountains\"\ninterval_minutes = 60\n").unwrap();
        let config = Config::load_or_create(&path).unwrap();
        assert_eq!(config.query, "mountains");
        assert_eq!(config.interval_minutes, 60);
        assert_eq!(config.cache_cap_mb, 200);
        assert!(config.collections.is_empty());
        assert!(config.username.is_empty());
        assert_eq!(config.sources, [SourceId::Unsplash]);
    }

    #[test]
    fn sources_are_saved_by_name() {
        let config = Config {
            sources: vec![SourceId::Pexels, SourceId::Daily],
            ..Config::default()
        };
        let text = toml::to_string(&config).unwrap();
        assert!(text.contains(r#"sources = ["pexels", "daily"]"#), "{text}");
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), config);
    }

    #[test]
    fn cache_cap_has_a_floor() {
        let config = Config {
            cache_cap_mb: 0,
            ..Config::default()
        };
        assert_eq!(config.cache_cap_bytes(), 20 * 1024 * 1024);
    }

    #[test]
    fn cache_cap_saturates_instead_of_overflowing() {
        // The first size whose bytes don't fit in a u64, and the largest.
        for cache_cap_mb in [u64::MAX / (1024 * 1024) + 1, u64::MAX] {
            let config = Config {
                cache_cap_mb,
                ..Config::default()
            };
            assert_eq!(config.cache_cap_bytes(), u64::MAX, "{cache_cap_mb} MB");
        }
        let config = Config {
            cache_cap_mb: u64::MAX / (1024 * 1024),
            ..Config::default()
        };
        assert_eq!(
            config.cache_cap_bytes(),
            u64::MAX / (1024 * 1024) * 1024 * 1024
        );
    }

    #[test]
    fn keys_are_trimmed_and_the_environment_wins() {
        let config = Config {
            access_key: "  saved\n".into(),
            pexels_key: " px ".into(),
            ..Config::default()
        };
        assert_eq!(
            config.keys(false),
            Keys {
                unsplash: "saved".into(),
                pexels: "px".into(),
            }
        );
        // The environment is set on a child process, so this one's environment
        // and the parallel tests stay as they are.
        let child = "ROTATOR_KEYS_TEST_CHILD";
        if std::env::var_os(child).is_some() {
            assert_eq!(
                config.keys(true),
                Keys {
                    unsplash: "env".into(),
                    pexels: "env px".into(),
                }
            );
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "config::tests::keys_are_trimmed_and_the_environment_wins",
            ])
            .env(child, "1")
            .env("UNSPLASH_ACCESS_KEY", "  env\n")
            .env("PEXELS_API_KEY", " env px ")
            .output()
            .unwrap();
        // A name that matches no test exits 0, so also require that it ran.
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
    }
}
