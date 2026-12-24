//! Copying photos to the favorites folder, and where that folder is.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::names::safe_name;
use super::Service;
use crate::config::{Config, Unparseable};
use crate::paths::Paths;
use crate::source::{favorites, SourceId};
use crate::store::Wallpaper;

/// Where "Save to favorites" copies photos: the folder the config names, or
/// the default one.
fn favorites_dir_in(config: &Config, paths: &Paths) -> PathBuf {
    config
        .favorites_dir
        .clone()
        .unwrap_or_else(|| paths.default_favorites_dir.clone())
}

/// The favorites folder, for the tray app to open in the file manager. It
/// reads the folder from the saved config itself, so a caller can't name any
/// other folder. Like saving a favorite, it creates the folder if it doesn't
/// exist yet. A config file that won't parse means the defaults, as it does
/// for the worker.
pub fn favorites_folder(paths: &Paths) -> Result<PathBuf> {
    let config = match Config::load_or_create(&paths.config_file) {
        Ok(config) => config,
        Err(e) if e.is::<Unparseable>() => Config::default(),
        Err(e) => return Err(e),
    };
    let dir = favorites_dir_in(&config, paths);
    fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;
    Ok(dir)
}
/// The file name "Save to favorites" gives a photo.
pub(super) fn saved_name(source: SourceId, author: &str, id: &str) -> String {
    let stem = favorites::stem(source, &safe_name(author), &safe_name(id));
    format!("{stem}.jpg")
}

/// Copies `src` to `dest` in one rename, so a copy that fails part-way (the
/// disk is full, a network folder goes away) leaves nothing behind. The
/// temporary name isn't an image's, so the favorites source never offers it,
/// and is short, because `dest`'s may already be as long as the disk allows.
fn copy_whole(src: &Path, dest: &Path) -> io::Result<()> {
    let part = dest.with_file_name(format!(".wallpaper-rotator-{}.part", std::process::id()));
    let mut photo = File::open(src)?;
    let copied = (|| {
        let mut out = File::create(&part)?;
        io::copy(&mut photo, &mut out)?;
        out.sync_all()?;
        drop(out);
        fs::rename(&part, dest)
    })();
    if copied.is_err() {
        let _ = fs::remove_file(&part);
    }
    copied
}

/// Whether `saved` holds only the first part of the photo at `cached`: what a
/// failed save left behind before saves were a rename (#113).
fn is_cut_off(saved: &Path, cached: &Path) -> bool {
    let (Ok(saved), Ok(photo)) = (fs::read(saved), fs::read(cached)) else {
        return false;
    };
    saved.len() < photo.len() && photo.starts_with(&saved)
}

impl Service {
    pub(super) fn favorites_dir(&self) -> PathBuf {
        favorites_dir_in(&self.config, &self.paths)
    }

    /// Copies one current photo (or all of them) to the favorites folder and
    /// says where they went.
    pub(super) fn favorite(&self, index: Option<usize>) -> Result<String> {
        let set = self
            .state
            .current
            .as_ref()
            .context("no wallpaper to save yet")?;
        let photos: Vec<&Wallpaper> = match index {
            Some(i) => vec![set.photos.get(i).context("that wallpaper has changed")?],
            None => set.photos.iter().collect(),
        };
        let photos: Vec<&Wallpaper> = photos
            .into_iter()
            .filter(|w| w.source != SourceId::Favorites)
            .collect();
        if photos.is_empty() {
            return Ok("Already in your favorites".into());
        }
        let dir = self.favorites_dir();
        fs::create_dir_all(&dir).with_context(|| format!("could not create {}", dir.display()))?;
        let mut saved = Vec::new();
        for photo in photos {
            let dest = dir.join(saved_name(photo.source, &photo.author, &photo.id));
            if !dest.exists() || is_cut_off(&dest, &photo.file) {
                copy_whole(&photo.file, &dest).context("could not copy the wallpaper")?;
            }
            if !saved.contains(&dest) {
                saved.push(dest);
            }
        }
        Ok(match saved.as_slice() {
            [one] => format!("Saved to {}", one.display()),
            many => format!("Saved {} photos to {}", many.len(), dir.display()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::test_support::{cached, service};

    /// Saves `favorites_dir` (or none) as the only change to the defaults.
    fn save_favorites_dir(paths: &Paths, dir: Option<PathBuf>) {
        let config = Config {
            favorites_dir: dir,
            ..Config::default()
        };
        config.save(&paths.config_file).unwrap();
    }

    #[test]
    fn favorites_folder_is_the_configured_folder_created_on_demand() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        let custom = root.path().join("Pictures").join("My Favorites");
        save_favorites_dir(&paths, Some(custom.clone()));
        assert!(!custom.exists());

        assert_eq!(favorites_folder(&paths).unwrap(), custom);
        assert!(custom.is_dir(), "the folder is created before it is opened");
        assert!(!paths.default_favorites_dir.exists(), "not the default");
        // Opening it again is fine and keeps what's inside.
        fs::write(custom.join("a.jpg"), b"jpeg").unwrap();
        assert_eq!(favorites_folder(&paths).unwrap(), custom);
        assert!(custom.join("a.jpg").is_file());
    }

    #[test]
    fn favorites_folder_is_where_save_to_favorites_puts_photos() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        save_favorites_dir(&paths, Some(root.path().join("saved")));
        let svc = service(root.path());
        assert_eq!(
            favorites_folder(&paths).unwrap().display().to_string(),
            svc.snapshot().favorites_dir
        );
    }

    #[test]
    fn favorites_folder_without_a_configured_folder_creates_the_default() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        save_favorites_dir(&paths, None);
        assert!(!paths.default_favorites_dir.exists());
        assert_eq!(
            favorites_folder(&paths).unwrap(),
            paths.default_favorites_dir
        );
        assert!(paths.default_favorites_dir.is_dir());
    }

    #[test]
    fn favorites_folder_uses_the_default_while_the_config_will_not_parse() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        fs::write(&paths.config_file, "favorites_dir = [broken").unwrap();
        assert_eq!(
            favorites_folder(&paths).unwrap(),
            paths.default_favorites_dir
        );
        assert_eq!(
            fs::read_to_string(&paths.config_file).unwrap(),
            "favorites_dir = [broken",
            "the broken file is left for the user to fix"
        );
    }

    #[test]
    fn favorites_folder_says_why_it_cannot_be_created() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::under(root.path());
        // A file where the folder should be: create_dir_all fails.
        let blocked = root.path().join("not-a-folder");
        fs::write(&blocked, b"file").unwrap();
        save_favorites_dir(&paths, Some(blocked.clone()));
        let message = format!("{:#}", favorites_folder(&paths).unwrap_err());
        assert!(
            message.starts_with(&format!("could not create {}", blocked.display())),
            "{message}"
        );
    }

    /// Files that versions before #113 left cut off are completed; any other
    /// file with that name is the user's and stays.
    #[test]
    fn saving_again_completes_a_cut_off_file_and_changes_no_other() {
        let root = tempfile::tempdir().unwrap();
        let mut svc = service(root.path());
        let set = cached(&svc, "abc123DEF45");
        let photo = b"the whole photo";
        fs::write(&set.photos[0].file, photo).unwrap();
        svc.state.current = Some(set);
        let saved = svc.favorites_dir().join("Ann _ Lee - abc123DEF45.jpg");
        fs::create_dir_all(svc.favorites_dir()).unwrap();

        for (there, after) in [
            (&b""[..], &photo[..]),
            (b"the whole", photo),
            (photo, photo),
            (b"edited", b"edited"),
            (b"the whole photo, longer", b"the whole photo, longer"),
        ] {
            fs::write(&saved, there).unwrap();
            assert!(svc.favorite(Some(0)).unwrap().starts_with("Saved to"));
            assert_eq!(fs::read(&saved).unwrap(), after);
            assert_eq!(fs::read_dir(svc.favorites_dir()).unwrap().count(), 1);
        }
    }

    #[test]
    fn a_save_that_cannot_be_put_in_place_leaves_no_temporary_file() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("photo.jpg");
        fs::write(&src, b"jpeg").unwrap();
        let dir = root.path().join("favorites");
        // A folder with the photo's name: the rename fails.
        fs::create_dir_all(dir.join("a.jpg").join("sub")).unwrap();
        assert!(copy_whole(&src, &dir.join("a.jpg")).is_err());
        // A cached photo that is gone.
        assert!(copy_whole(&root.path().join("gone.jpg"), &dir.join("b.jpg")).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    }
}
