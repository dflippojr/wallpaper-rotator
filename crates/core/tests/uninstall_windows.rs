//! `install.ps1 -Uninstall` never deletes the favorites (#128).
//!
//! Every run is in a throwaway folder: APPDATA, LOCALAPPDATA and TEMP point
//! into it. The commands that would reach the machine's processes, registry
//! or installed programs are replaced with harmless stand-ins.
#![cfg(windows)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// What a file in the sandbox is, which is also its content.
const SETTINGS: &str = "settings";
const CACHED: &str = "cache";
const KEEP: &str = "not the uninstaller's";

const OWN: &str = "dflippojr/Wallpaper Rotator";
const WEBVIEW: &str = "dev.dflippojr.wallpaper-rotator";

/// Functions win over commands of the same name, in the script they call too.
const DRIVER: &str = r#"
function Get-CimInstance { [pscustomobject]@{ Caption = 'Windows'; BuildNumber = '22631' } }
function Get-Process {}
function Stop-Process {}
function Get-ItemProperty {}
function Remove-ItemProperty { throw 'a test must not change the registry' }
function Start-Process { throw 'a test must not start a program' }
$options = @{}
foreach ($name in $args[1..9]) { if ($name) { $options[$name] = $true } }
& $args[0] -Uninstall -Verbose @options
"#;

struct Sandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
    roaming: PathBuf,
    local: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // The long form of the path: TEMP can hold a short one (RUNNER~1).
        let root = fs::canonicalize(dir.path()).unwrap();
        let root = PathBuf::from(root.to_str().unwrap().trim_start_matches(r"\\?\"));
        fs::create_dir(root.join("temp")).unwrap();
        fs::write(root.join("driver.ps1"), DRIVER).unwrap();
        Self {
            _dir: dir,
            roaming: root.join("Roaming"),
            local: root.join("Local"),
            root,
        }
    }

    fn config(&self) -> PathBuf {
        self.roaming.join(OWN).join("config").join("config.toml")
    }

    fn put(&self, file: &Path, what: &str) {
        assert!(file.starts_with(&self.root), "{}", file.display());
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, what).unwrap();
    }

    /// Everything the app keeps, with `toml` as its settings.
    fn install(&self, toml: &str) {
        self.put(&self.config(), toml);
        self.put(&self.roaming.join(OWN).join("data/state.json"), SETTINGS);
        self.put(&self.local.join(OWN).join("cache/images/a.jpg"), CACHED);
        self.put(&self.local.join(OWN).join("cache/[1].jpg"), CACHED);
        self.put(&self.local.join(WEBVIEW).join("EBWebView/b"), CACHED);
        self.put(&self.local.join("other/file"), KEEP);
    }

    fn run(&self, options: &[&str]) -> Output {
        Command::new("powershell")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(self.root.join("driver.ps1"))
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.ps1"))
            .args(options)
            .env("APPDATA", &self.roaming)
            .env("LOCALAPPDATA", &self.local)
            .env("PROCESSOR_ARCHITECTURE", "AMD64")
            .env("TEMP", self.root.join("temp"))
            .env("TMP", self.root.join("temp"))
            .current_dir(self.root.join("temp"))
            .output()
            .unwrap()
    }

    /// Every file, with what it is.
    fn files(&self) -> BTreeMap<PathBuf, String> {
        let mut files = BTreeMap::new();
        let mut folders = vec![self.root.clone()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    files.insert(path.clone(), fs::read_to_string(path).unwrap());
                }
            }
        }
        files
    }

    /// Uninstalls and checks that every file of the kinds in `gone` is
    /// deleted and every other file is as it was. Returns what was printed.
    fn uninstalls_only(&self, options: &[&str], gone: &[&str]) -> String {
        let mut expected = self.files();
        expected.retain(|_, what| !gone.contains(&what.as_str()));
        let output = self.run(options);
        let text = printed(&output);
        assert!(output.status.success(), "{text}");
        assert_eq!(self.files(), expected, "{options:?}\n{text}");
        text
    }

    /// Checks that the script stops, says why and deletes no file.
    fn refuses(&self) {
        let before = self.files();
        for options in [&["Purge"][..], &[]] {
            let output = self.run(options);
            let text = printed(&output);
            let toml = &before[&self.config()];
            assert_eq!(self.files(), before, "{toml}\n{text}");
            assert!(!output.status.success(), "{toml}\n{text}");
            // An error message is wrapped to the width of the console.
            let words: String = text.split_whitespace().collect();
            assert!(words.contains("whereyourfavoritesare"), "{toml}\n{text}");
        }
    }
}

fn printed(output: &Output) -> String {
    let [out, err] = [&output.stdout, &output.stderr].map(|b| String::from_utf8_lossy(b));
    format!("{out}{err}")
}

/// The setting as the app writes it.
fn setting(folder: &Path) -> String {
    toml::to_string_pretty(&BTreeMap::from([("favorites_dir", folder)])).unwrap()
}

/// Another path to the folder `to`, which needs no special rights to make.
fn junction(from: &Path, to: &Path) {
    let made = Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .args([from, to])
        .output()
        .unwrap();
    assert!(made.status.success(), "{}", printed(&made));
}

#[test]
fn everything_goes_when_no_favorites_are_inside() {
    let s = Sandbox::new();
    s.install(SETTINGS);
    let before = s.files();
    s.uninstalls_only(&["Purge", "DryRun"], &[]);
    assert_eq!(s.files(), before);
    s.uninstalls_only(&[], &[CACHED]);
    s.uninstalls_only(&["Purge"], &[SETTINGS]);
    assert!(!s.roaming.join("dflippojr").exists());
    assert!(!s.local.join("dflippojr").exists());
}

#[test]
fn favorites_inside_an_app_folder_stay() {
    let own = |rest: &str| format!("{OWN}/{rest}");
    for (local, folder, set_in_config) in [
        (false, own("data/Wallpaper Favorites"), false),
        (false, own("mine"), true),
        (false, own("config/mine/deeper"), true),
        // The app writes a path with an apostrophe in another way.
        (false, own("Dan's photos"), true),
        (false, own("caf\u{e9} [1]"), true),
        (true, own("cache/images/mine"), true),
        (true, format!("{WEBVIEW}/mine"), true),
        (true, "elsewhere".into(), true),
    ] {
        let s = Sandbox::new();
        let base = if local { &s.local } else { &s.roaming };
        // With this system's separators, as a folder picker gives it.
        let favorites: PathBuf = base.join(&folder).components().collect();
        let toml = if set_in_config {
            setting(&favorites)
        } else {
            SETTINGS.into()
        };
        s.install(&toml);
        s.put(&favorites.join("photo.jpg"), KEEP);
        s.put(&favorites.join("more/photo.jpg"), KEEP);
        s.uninstalls_only(&[], &[CACHED]);
        let text = s.uninstalls_only(&["Purge"], &[SETTINGS, &toml]);
        assert!(text.contains("favorites folder is untouched"), "{text}");
        if folder.is_ascii() {
            assert!(text.contains(favorites.to_str().unwrap()), "{text}");
        }
    }
}

/// Windows takes a path in any case and with either slash.
#[test]
fn favorites_stay_when_the_config_names_them_in_another_way() {
    let s = Sandbox::new();
    let favorites = s.roaming.join(OWN).join("mine");
    let named = favorites
        .to_str()
        .unwrap()
        .to_uppercase()
        .replace('\\', "/");
    let toml = format!("favorites_dir = \"{named}/\"\n");
    s.install(&toml);
    s.put(&favorites.join("photo.jpg"), KEEP);
    s.uninstalls_only(&["Purge"], &[CACHED, SETTINGS, &toml]);
}

/// The script reads only a plain full path from the config. With anything
/// else it can't know which folder to keep.
#[test]
fn nothing_is_removed_when_it_is_unclear_where_the_favorites_are() {
    for value in [
        "'mine'",
        "\"mine\"",
        "''",
        "\"\"",
        "'.\\mine'",
        "'\\mine'",
        "'/mine'",
        "'C:mine'",
        "\"C:\\\\mine\"",
        "\"\"\"C:/mine\"\"\"",
    ] {
        let s = Sandbox::new();
        s.install(&format!("favorites_dir = {value}\n"));
        s.refuses();
    }
}

#[test]
fn nothing_is_removed_when_the_favorites_are_behind_a_link() {
    let s = Sandbox::new();
    let favorites = s.roaming.join(OWN).join("mine");
    s.put(&favorites.join("photo.jpg"), KEEP);
    let link = s.root.join("link");
    junction(&link, &s.roaming.join(OWN));
    s.install(&setting(&link.join("mine")));
    // Not through the link: files() would list everything twice.
    let before = favorites.join("photo.jpg");
    let output = s.run(&["Purge"]);
    let text = printed(&output);
    assert!(!output.status.success(), "{text}");
    assert!(before.exists() && s.config().exists(), "{text}");
    assert!(s.local.join(OWN).join("cache/[1].jpg").exists(), "{text}");
}
