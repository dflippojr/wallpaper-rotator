//! `install.sh --uninstall` removes the folders the app really uses and
//! nothing else (#120).
//!
//! Every run is in a throwaway folder: HOME and every XDG variable point
//! into it or, where a test is about that, are unset or no path at all. The
//! PATH holds a few plain tools and harmless stand-ins, so the script can't
//! find sudo, apt-get or the real pkill.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const CONFIG: &str = "XDG_CONFIG_HOME";
const DATA: &str = "XDG_DATA_HOME";
const CACHE: &str = "XDG_CACHE_HOME";

/// What a file in the sandbox is, which is also its content.
const SETTINGS: &str = "settings";
const CACHED: &str = "cache";
const KEEP: &str = "not the uninstaller's";

struct Sandbox {
    dir: tempfile::TempDir,
    home: PathBuf,
    vars: BTreeMap<&'static str, String>,
}

impl Sandbox {
    fn new() -> Self {
        Self::with_home("home")
    }

    fn with_home(home: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let home = root.join(home);
        for folder in [
            &home,
            &root.join("bin"),
            &root.join("cwd"),
            &root.join("tmp"),
        ] {
            fs::create_dir_all(folder).unwrap();
        }
        let path = std::env::var_os("PATH").unwrap();
        for tool in [
            "cat", "dirname", "grep", "ls", "mktemp", "rm", "sed", "tail",
        ] {
            let real = std::env::split_paths(&path)
                .map(|p| p.join(tool))
                .find(|p| p.is_file())
                .unwrap_or_else(|| panic!("{tool} is not installed"));
            symlink(real, root.join("bin").join(tool)).unwrap();
        }
        // The Linux part of the script, on a Mac too.
        for (name, body) in [
            ("uname", "echo Linux"),
            ("pkill", ""),
            ("gsettings", "exit 1"),
        ] {
            let file = root.join("bin").join(name);
            fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self {
            home,
            vars: BTreeMap::new(),
            dir,
        }
    }

    /// The macOS part of the script, on Linux too. It also deletes the app in
    /// /Applications, so here `rm` refuses every path outside the sandbox.
    fn on_a_mac() -> Self {
        let s = Self::new();
        let root = s.root().display();
        let real = |tool| fs::read_link(s.root().join("bin").join(tool)).unwrap();
        // With the usual PATH, in case that `rm` is itself a script.
        let rm = format!(
            "for p; do case \"$p\" in -*|'{root}'/*) ;; *) exit 0 ;; esac; done\n\
             PATH='{}' exec '{}' \"$@\"",
            std::env::var("PATH").unwrap(),
            real("rm").display()
        );
        // On a Mac, mktemp doesn't look at TMPDIR first.
        let mktemp = format!(
            "exec '{}' -d '{root}/tmp/run.XXXXXX'",
            real("mktemp").display()
        );
        for (name, body) in [
            ("uname", "echo Darwin"),
            ("sw_vers", "echo 15.0"),
            ("launchctl", ""),
            ("rm", &rm),
            ("mktemp", &mktemp),
        ] {
            let file = s.root().join("bin").join(name);
            let _ = fs::remove_file(&file);
            fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        s
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    /// Points `var` at the folder `name` in the sandbox.
    fn point(&mut self, var: &'static str, name: &str) -> PathBuf {
        let folder = self.root().join(name);
        self.vars.insert(var, folder.to_str().unwrap().into());
        folder
    }

    fn put(&self, file: &Path, what: &str) {
        assert!(file.starts_with(self.root()), "{}", file.display());
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, what).unwrap();
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let root = self.root();
        assert!(self.home.starts_with(root));
        let mut command = Command::new(program);
        command
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", root.join("bin"))
            .env("TMPDIR", root.join("tmp"))
            .env("XDG_STATE_HOME", root.join("xdg/state"))
            .env("XDG_RUNTIME_DIR", root.join("xdg/runtime"))
            .env("XDG_CONFIG_DIRS", root.join("xdg/config-dirs"))
            .env("XDG_DATA_DIRS", root.join("xdg/data-dirs"))
            .envs(&self.vars)
            // Where a relative value would lead, if it were used.
            .current_dir(root.join("cwd"));
        command
    }

    /// Runs `install.sh --uninstall` with `args`; returns what it printed.
    fn uninstall(&self, args: &[&str]) -> String {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh");
        let output = self
            .command("/bin/bash")
            .arg(script)
            .arg("--uninstall")
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(output.status.success(), "{:?}: {text}", self.vars);
        text
    }

    /// Checks that the script stops, names `config` and deletes no file.
    fn refuses(&self, config: &Path) {
        let before = self.files();
        for args in [&["--uninstall", "--purge"][..], &["--uninstall"]] {
            let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh");
            let output = self
                .command("/bin/bash")
                .arg(script)
                .args(args)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stderr);
            let toml = &before[config];
            assert_eq!(self.files(), before, "{toml} {args:?}\n{text}");
            assert!(!output.status.success(), "{toml} {args:?}\n{text}");
            let why = format!(
                "can't tell from {} where your favorites are",
                config.display()
            );
            assert!(text.contains(&why), "{text}");
        }
    }

    /// The paths a dry run says it would delete, in order.
    fn listed(&self, args: &[&str]) -> Vec<PathBuf> {
        let before = self.files();
        let text = self.uninstall(&[args, &["--dry-run"]].concat());
        assert_eq!(self.files(), before, "a dry run changed something");
        text.lines()
            .filter_map(|l| l.trim().strip_prefix("would run: rm -rf "))
            .map(PathBuf::from)
            .collect()
    }

    /// Every file but the tools, with what it is.
    fn files(&self) -> BTreeMap<PathBuf, String> {
        let mut files = BTreeMap::new();
        let mut folders = vec![self.root().to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path == self.root().join("bin") {
                    continue;
                }
                if path.is_dir() {
                    folders.push(path);
                } else {
                    files.insert(path.clone(), fs::read_to_string(path).unwrap());
                }
            }
        }
        files
    }

    /// Uninstalls for real and checks that every file of the kinds in `gone`
    /// is deleted and every other file is as it was. Returns what it printed.
    fn uninstalls_only(&self, args: &[&str], gone: &[&str]) -> String {
        let mut expected = self.files();
        expected.retain(|_, what| !gone.contains(&what.as_str()));
        let text = self.uninstall(args);
        assert_eq!(self.files(), expected, "{args:?} {:?}\n{text}", self.vars);
        text
    }
}

/// The dry run in the issue.
#[test]
fn the_folders_the_xdg_variables_name_are_listed() {
    let mut s = Sandbox::new();
    let folders = [(CONFIG, "conf"), (DATA, "data"), (CACHE, "cache")]
        .map(|(var, name)| s.point(var, name).join("wallpaperrotator"));
    let [config, data, cache] = &folders;
    s.put(&config.join("config.toml"), SETTINGS);
    s.put(&data.join("state.json"), SETTINGS);
    s.put(&cache.join("images/a.jpg"), CACHED);

    assert_eq!(
        s.listed(&["--purge"]),
        [cache.clone(), config.clone(), data.clone()]
    );
    assert_eq!(s.listed(&[]), std::slice::from_ref(cache));

    s.uninstalls_only(&[], &[CACHED]);
    s.uninstalls_only(&["--purge"], &[SETTINGS]);
}

/// Everything the script has always removed, as it has always listed it.
fn default_install(s: &Sandbox) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let paths = |names: &[&str]| -> Vec<PathBuf> { names.iter().map(|n| s.home.join(n)).collect() };
    let app = paths(&[
        ".config/autostart/Wallpaper Rotator.desktop",
        ".local/bin/wallpaper-rotator",
        ".local/share/applications/wallpaper-rotator.desktop",
        ".local/share/wallpaper-rotator",
        ".cache/wallpaperrotator",
        ".cache/dev.dflippojr.wallpaper-rotator",
        ".local/share/dev.dflippojr.wallpaper-rotator",
    ]);
    let settings = paths(&[".config/wallpaperrotator", ".local/share/wallpaperrotator"]);
    for file in &app[..3] {
        s.put(file, CACHED);
    }
    for folder in &app[3..] {
        s.put(&folder.join("file"), CACHED);
    }
    for folder in &settings {
        s.put(&folder.join("file"), SETTINGS);
    }
    for other in [
        "Pictures/Wallpaper Favorites/a.jpg",
        ".config/other/wallpaperrotator.txt",
        ".local/share/wallpaperrotator2/file",
        ".cache/other",
    ] {
        s.put(&s.home.join(other), KEEP);
    }
    (app, settings)
}

/// Unset, empty and relative values all mean the default folders, as they do
/// for the app. None of them adds a folder to delete.
#[test]
fn values_that_are_not_absolute_paths_mean_the_default_folders() {
    for value in [
        None,
        Some(""),
        Some(" "),
        Some("."),
        Some(".."),
        Some("relative"),
        Some("~/tilde"),
        Some("$HOME"),
        Some("*"),
        Some("-rf"),
    ] {
        let mut s = Sandbox::new();
        let (app, settings) = default_install(&s);
        // Where the value would lead from the current folder.
        for base in ["", "relative", "~/tilde", "$HOME", "-rf", " "] {
            let folder = s.root().join("cwd").join(base).join("wallpaperrotator");
            s.put(&folder.join("file"), KEEP);
        }
        s.put(&s.root().join("wallpaperrotator/file"), KEEP);
        for var in [CONFIG, DATA, CACHE] {
            if let Some(value) = value {
                s.vars.insert(var, value.into());
            }
        }
        assert_eq!(s.listed(&[]), app, "{value:?}");
        assert_eq!(
            s.listed(&["--purge"]),
            [app, settings].concat(),
            "{value:?}"
        );
        s.uninstalls_only(&["--purge"], &[CACHED, SETTINGS]);
    }
}

/// A folder with a space or another special character in its name is one path.
#[test]
fn special_characters_in_a_path_never_make_it_another_path() {
    for name in [
        "my files",
        " ",
        "a * b",
        "tab\tand\nnewline",
        "back\\nslash",
        "quo'te\"s",
    ] {
        // In the variables, and in HOME with the default folders.
        for in_home in [false, true] {
            let mut s = if in_home {
                Sandbox::with_home(&format!("{name}/home"))
            } else {
                Sandbox::new()
            };
            let bases = if in_home {
                [".config", ".local/share", ".cache"].map(|base| s.home.join(base))
            } else {
                [(CONFIG, "c"), (DATA, "d"), (CACHE, "e")]
                    .map(|(var, base)| s.point(var, &format!("{name}/{base}")))
            };
            for (base, what) in bases.iter().zip([SETTINGS, SETTINGS, CACHED]) {
                s.put(&base.join("wallpaperrotator/file"), what);
                s.put(&base.join("other/file"), KEEP);
            }
            // What the parts of a split or expanded path would name.
            for part in ["my", "files", "a", "b", "tab", "back", "quo"] {
                s.put(&s.root().join(part).join("file"), KEEP);
                s.put(&s.root().join("cwd").join(part).join("file"), KEEP);
            }
            s.put(&s.root().join("cwd/files/c/wallpaperrotator/file"), KEEP);
            s.uninstalls_only(&["--purge"], &[SETTINGS, CACHED]);
        }
    }
}

/// Without a Pictures folder the app keeps favorites in its data folder, and
/// the config can put them in any folder.
#[test]
fn favorites_inside_an_app_folder_stay() {
    for (folder, set_in_config) in [
        ("data/wallpaperrotator/Wallpaper Favorites", false),
        ("data/wallpaperrotator/mine/deeper", true),
        ("conf/wallpaperrotator/mine", true),
        ("cache/wallpaperrotator/images/mine", true),
        ("cache/wallpaperrotator", true),
        ("data/wallpaperrotator/Dan's photos", true),
        // `link` leads to `data`.
        ("link/wallpaperrotator/mine", true),
        ("elsewhere", true),
    ] {
        let mut s = Sandbox::new();
        let config = s.point(CONFIG, "conf").join("wallpaperrotator");
        let data = s.point(DATA, "data").join("wallpaperrotator");
        let cache = s.point(CACHE, "cache").join("wallpaperrotator");
        fs::create_dir_all(s.root().join("data")).unwrap();
        symlink("data", s.root().join("link")).unwrap();
        let favorites = s.root().join(folder);
        // Both are settings; only the second has a favorites folder in it.
        let text = format!(
            "access_key = \"k\"\nfavorites_dir = \"{}\" # mine\n",
            favorites.display()
        );
        let toml = if set_in_config {
            text.as_str()
        } else {
            SETTINGS
        };
        s.put(&config.join("config.toml"), toml);
        s.put(&data.join("state.json"), SETTINGS);
        s.put(
            &cache.join("other/a.jpg"),
            if favorites == cache { KEEP } else { CACHED },
        );
        s.put(&favorites.join("photo.jpg"), KEEP);
        s.put(&favorites.join(".hidden/photo.jpg"), KEEP);

        let listed = s.listed(&["--purge"]);
        assert!(
            listed
                .iter()
                .all(|p| !favorites.starts_with(p) && !p.starts_with(&favorites)),
            "{folder}: {listed:?}"
        );
        s.uninstalls_only(&["--purge"], &[CACHED, SETTINGS, toml]);
    }
}

/// The script reads only a plain path from the config. If the app had to
/// write the favorites folder in another way, the script deletes no folder
/// that might hold it, and says why.
#[test]
fn nothing_is_removed_when_the_favorites_setting_cannot_be_read() {
    for name in ["both \" and '", "new\nline '", "back\\slash \" '"] {
        let mut s = Sandbox::new();
        let config = s.point(CONFIG, "conf").join("wallpaperrotator/config.toml");
        let data = s.point(DATA, "data").join("wallpaperrotator");
        let cache = s.point(CACHE, "cache").join("wallpaperrotator");
        let favorites = data.join(name);
        // As the app writes it.
        let setting = BTreeMap::from([("favorites_dir", &favorites)]);
        s.put(&config, &toml::to_string_pretty(&setting).unwrap());
        s.put(&favorites.join("photo.jpg"), KEEP);
        s.put(&cache.join("images/a.jpg"), CACHED);
        s.refuses(&config);
    }
}

/// The app takes a relative folder from wherever it was started, so the
/// script can't know which one it is. The same goes for an empty setting.
#[test]
fn nothing_is_removed_when_the_favorites_setting_is_relative() {
    for value in ["mine", "./mine", "../mine", "~/Pictures", "$HOME/mine", ""] {
        for quote in ['"', '\''] {
            for mac in [false, true] {
                let (s, config, data, cache) = if mac {
                    let s = Sandbox::on_a_mac();
                    let library = s.home.join("Library");
                    let data = library.join(MAC_SETTINGS);
                    (s, data.clone(), data, library.join(MAC_CACHE))
                } else {
                    let mut s = Sandbox::new();
                    let [config, data, cache] =
                        [(CONFIG, "conf"), (DATA, "data"), (CACHE, "cache")]
                            .map(|(var, name)| s.point(var, name).join("wallpaperrotator"));
                    (s, config, data, cache)
                };
                let config = config.join("config.toml");
                s.put(&config, &format!("favorites_dir = {quote}{value}{quote}\n"));
                s.put(&data.join("mine/photo.jpg"), KEEP);
                s.put(&cache.join("images/a.jpg"), CACHED);
                s.refuses(&config);
            }
        }
    }
}

const MAC_SETTINGS: &str = "Application Support/dev.dflippojr.Wallpaper-Rotator";
const MAC_CACHE: &str = "Caches/dev.dflippojr.Wallpaper-Rotator";

/// Every file the app has on a Mac, with the favorites in `folder` of
/// ~/Library. `named` is what the config calls that folder, if anything.
/// Returns the config's text.
fn mac_install(s: &Sandbox, folder: &str, named: Option<&Path>) -> String {
    let library = s.home.join("Library");
    let toml = match named {
        Some(path) => format!("favorites_dir = \"{}\"\n", path.display()),
        None => SETTINGS.to_string(),
    };
    s.put(&library.join(MAC_SETTINGS).join("config.toml"), &toml);
    s.put(&library.join(MAC_SETTINGS).join("state.json"), SETTINGS);
    for cached in [
        "LaunchAgents/Wallpaper Rotator.plist",
        "Caches/dev.dflippojr.Wallpaper-Rotator/images/a.jpg",
        "Caches/dev.dflippojr.wallpaper-rotator/b",
        "WebKit/dev.dflippojr.wallpaper-rotator/c",
    ] {
        s.put(&library.join(cached), CACHED);
    }
    s.put(&library.join("Caches/other/file"), KEEP);
    s.put(&library.join(folder).join("photo.jpg"), KEEP);
    s.put(&library.join(folder).join(".hidden/photo.jpg"), KEEP);
    toml
}

/// #128: on a Mac too, the favorites stay wherever the config puts them, and
/// everything else of the app goes.
#[test]
fn favorites_inside_an_app_folder_stay_on_a_mac() {
    for (folder, set_in_config) in [
        (format!("{MAC_SETTINGS}/mine"), true),
        (format!("{MAC_SETTINGS}/mine/deeper"), true),
        (format!("{MAC_SETTINGS}/Wallpaper Favorites"), false),
        (format!("{MAC_CACHE}/images/mine"), true),
        ("Caches/dev.dflippojr.wallpaper-rotator/mine".into(), true),
        ("WebKit/dev.dflippojr.wallpaper-rotator/mine".into(), true),
        ("elsewhere".into(), true),
    ] {
        let s = Sandbox::on_a_mac();
        let favorites = s.home.join("Library").join(&folder);
        let toml = mac_install(&s, &folder, set_in_config.then_some(&favorites));
        s.uninstalls_only(&[], &[CACHED]);
        let text = s.uninstalls_only(&["--purge"], &[SETTINGS, &toml]);
        let untouched = format!("untouched: {}", favorites.display());
        assert!(text.contains(&untouched), "{text}");
    }
}

/// Most Macs take a path in any case, so the config can too.
#[test]
fn favorites_stay_when_the_config_names_them_in_another_case() {
    let s = Sandbox::on_a_mac();
    let folder = format!("{MAC_SETTINGS}/mine");
    let named = s.home.join("Library").join(folder.to_uppercase());
    let toml = mac_install(&s, &folder, Some(&named));
    if !named.is_dir() {
        return; // This disk tells the two apart, so they are two folders.
    }
    s.uninstalls_only(&["--purge"], &[CACHED, SETTINGS, &toml]);
}

/// The variables may name one folder, or one inside another. Without --purge
/// the settings still stay.
#[test]
fn settings_stay_without_purge_when_the_folders_overlap() {
    for (config, data, cache) in [
        ("all", "all", "all"),
        ("one", "one", "two"),
        ("two", "one", "two"),
        ("all/wallpaperrotator", "all/wallpaperrotator/images", "all"),
        ("all", "all/wallpaperrotator", "all/wallpaperrotator"),
        // `link` leads to `all`.
        ("all", "all", "link"),
        ("link", "all", "all"),
    ] {
        let mut s = Sandbox::new();
        fs::create_dir_all(s.root().join("all")).unwrap();
        symlink("all", s.root().join("link")).unwrap();
        let config = s.point(CONFIG, config).join("wallpaperrotator");
        let data = s.point(DATA, data).join("wallpaperrotator");
        let cache = s.point(CACHE, cache).join("wallpaperrotator");
        s.put(&config.join("config.toml"), SETTINGS);
        s.put(&data.join("state.json"), SETTINGS);
        s.put(&cache.join("images/a.jpg"), CACHED);
        s.uninstalls_only(&[], &[CACHED]);
        s.uninstalls_only(&["--purge"], &[SETTINGS]);
    }
}

/// Folders from before a variable was set aren't the app's any more. They
/// stay, and the script says so rather than leaving a key behind in silence.
#[test]
fn app_folders_no_longer_in_use_stay_and_are_named() {
    let mut s = Sandbox::new();
    let used = s.point(CONFIG, "conf").join("wallpaperrotator");
    let old = s.home.join(".config/wallpaperrotator");
    s.put(&used.join("config.toml"), SETTINGS);
    s.put(&old.join("config.toml"), KEEP);
    let left = format!("Not removed: {}", old.display());

    assert!(!s.uninstall(&[]).contains(&left), "settings stay anyway");
    assert!(s.uninstall(&["--purge", "--dry-run"]).contains(&left));
    let text = s.uninstall(&["--purge"]);
    assert!(text.contains(&left), "{text}");
    assert!(old.join("config.toml").exists() && !used.exists());
}

/// Such a folder can still hold favorites. The line that says to delete it
/// names them: the default ones, those the settings in use name, and those
/// the old settings name.
#[test]
fn favorites_in_a_folder_no_longer_in_use_are_named() {
    let mut s = Sandbox::new();
    let used = s.point(CONFIG, "conf").join("wallpaperrotator");
    s.point(DATA, "data");
    s.point(CACHE, "cache");
    let old =
        [".cache", ".config", ".local/share"].map(|f| s.home.join(f).join("wallpaperrotator"));
    let [in_cache, in_config, in_data] = [
        old[0].join("mine"),
        old[1].join("older ones"),
        old[2].join("Wallpaper Favorites"),
    ];
    let setting = |folder: &Path| format!("favorites_dir = \"{}\"\n", folder.display());
    s.put(&used.join("config.toml"), &setting(&in_cache));
    s.put(&old[1].join("config.toml"), &setting(&in_config));
    for favorites in [&in_cache, &in_config, &in_data] {
        s.put(&favorites.join("photo.jpg"), KEEP);
    }
    let text = s.uninstall(&["--purge"]);
    for (folder, favorites) in old.iter().zip([&in_cache, &in_config, &in_data]) {
        let line = text
            .lines()
            .find(|l| l.starts_with(&format!("Not removed: {} ", folder.display())))
            .unwrap_or_else(|| panic!("{}: {text}", folder.display()));
        for named in [&in_cache, &in_config, &in_data] {
            let named_here = line.contains(named.to_str().unwrap());
            assert_eq!(named_here, named == favorites, "{line}");
        }
        assert!(favorites.join("photo.jpg").exists());
    }
}

/// The class of bug behind #120: the script works out on its own where the
/// app keeps its files. Whatever the variables hold, what the app's own
/// `paths` command names is what gets removed, except the favorites.
#[cfg(target_os = "linux")]
#[test]
fn the_script_and_the_app_agree_on_every_folder() {
    let values = [
        None,
        Some(""),
        Some("relative"),
        Some("/one"),
        Some("/two words/"),
    ];
    for config in values {
        for data in values {
            for cache in values {
                let mut s = Sandbox::new();
                for (var, value) in [(CONFIG, config), (DATA, data), (CACHE, cache)] {
                    // Absolute ones go into the sandbox.
                    let value = value.map(|v| match v.starts_with('/') {
                        true => format!("{}{v}", s.root().display()),
                        false => v.to_string(),
                    });
                    s.vars.extend(value.map(|v| (var, v)));
                }
                let output = s
                    .command(env!("CARGO_BIN_EXE_wallpaper-rotator-cli"))
                    .arg("paths")
                    // Under cargo llvm-cov, not into the sandbox.
                    .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|f| ("LLVM_PROFILE_FILE", f)))
                    .output()
                    .unwrap();
                let text = String::from_utf8(output.stdout).unwrap();
                let named: BTreeMap<&str, PathBuf> = text
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .map(|(name, path)| (name, PathBuf::from(path.trim_start())))
                    .collect();
                assert_eq!(named.len(), 5, "{text}");
                for (name, path) in &named {
                    match *name {
                        "images" => s.put(&path.join("a.jpg"), CACHED),
                        "favorites" => s.put(&path.join("a.jpg"), KEEP),
                        _ => s.put(path, SETTINGS),
                    }
                }
                s.uninstalls_only(&[], &[CACHED]);
                s.uninstalls_only(&["--purge"], &[SETTINGS]);
            }
        }
    }
}
