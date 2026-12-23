//! Headless control for testing and scripting:
//!
//!   wallpaper-rotator-cli rotate [--dry-run]   rotate now (ROTATOR_SIZE=WxH
//!                                           overrides the display size)
//!   wallpaper-rotator-cli hide [--dry-run] [--display N]
//!                                           never show the current photo again
//!                                           and rotate; N counts displays from
//!                                           1, for a photo on each
//!   wallpaper-rotator-cli clear-hidden      let hidden photos show again
//!   wallpaper-rotator-cli status   show the current wallpaper and cache size
//!   wallpaper-rotator-cli cleanup  enforce the cache rules
//!   wallpaper-rotator-cli displays list displays, their scale and the photo
//!                                  size (physical pixels) for each
//!   wallpaper-rotator-cli paths    show where files live
//!
//! Don't run `rotate`, `hide` or `clear-hidden` while the tray app is running;
//! both would manage the same state and cache.

use std::fs;

use anyhow::{bail, Result};
use rotator_core::config::Config;
use rotator_core::paths::Paths;
use rotator_core::service::{Command, Hooks, Service};
use rotator_core::store::{self, State};
use rotator_core::wallpaper::{self, Display};

fn main() -> Result<()> {
    let paths = Paths::discover()?;
    let mut args = std::env::args().skip(1);
    let command = args.next();
    let options: Vec<_> = args.collect();
    match command.as_deref() {
        Some("rotate") => {
            let dry_run = match options.as_slice() {
                [] => false,
                [flag] if flag == "--dry-run" => true,
                _ => bail!("usage: wallpaper-rotator-cli rotate [--dry-run]"),
            };
            rotate(paths, dry_run)
        }
        Some("hide") => {
            let (dry_run, display) = hide_options(&options)?;
            hide(paths, dry_run, display)
        }
        Some("clear-hidden") => {
            if !options.is_empty() {
                bail!("usage: wallpaper-rotator-cli clear-hidden");
            }
            clear_hidden(paths)
        }
        Some("status") => status(&paths),
        Some("cleanup") => {
            let config = Config::load_or_create(&paths.config_file)?;
            let mut state = State::load(&paths.state_file);
            if state.keep_cache {
                bail!(
                    "{} was lost, so it's unknown which cached image the desktop shows; \
                     rotate first, then clean up",
                    paths.state_file.display()
                );
            }
            let report = store::cleanup(&paths.images_dir, &mut state, config.cache_cap_bytes())?;
            state.save(&paths.state_file)?;
            println!(
                "removed {} files ({} KB)",
                report.removed_files,
                report.removed_bytes / 1024
            );
            Ok(())
        }
        Some("displays") => {
            let Some(displays) = wallpaper::displays() else {
                bail!(
                    "GNOME's display service did not answer, so this platform lists displays \
                     only from the tray app here"
                );
            };
            for d in displays {
                println!("{}, at {},{} (id {})", d.describe(), d.x, d.y, d.id);
            }
            Ok(())
        }
        Some("paths") => {
            println!("config:    {}", paths.config_file.display());
            println!("state:     {}", paths.state_file.display());
            println!("images:    {}", paths.images_dir.display());
            println!("log:       {}", paths.log_file.display());
            println!("favorites: {}", paths.default_favorites_dir.display());
            Ok(())
        }
        _ => bail!(
            "usage: wallpaper-rotator-cli <rotate|hide|clear-hidden|status|cleanup|displays|paths>"
        ),
    }
}

/// Whether to leave the desktop alone, and the display (from 1) if one was
/// named.
fn hide_options(options: &[String]) -> Result<(bool, Option<usize>)> {
    const USAGE: &str = "usage: wallpaper-rotator-cli hide [--dry-run] [--display N]";
    let (mut dry_run, mut display) = (false, None);
    let mut options = options.iter();
    while let Some(option) = options.next() {
        match option.as_str() {
            "--dry-run" => dry_run = true,
            "--display" => match options.next().and_then(|n| n.parse().ok()) {
                Some(n) if n > 0 => display = Some(n),
                _ => bail!(USAGE),
            },
            _ => bail!(USAGE),
        }
    }
    Ok((dry_run, display))
}

/// The worker's hooks here: `dry_run` prints the layout instead of setting it.
fn hooks(dry_run: bool) -> Hooks {
    Hooks {
        apply: Box::new(move |layout| {
            if dry_run {
                println!("would set {layout:?}");
                Ok(())
            } else {
                wallpaper::set(layout)
            }
        }),
        displays: Box::new(|| {
            size_from_env()
                .or_else(wallpaper::displays)
                .unwrap_or_default()
        }),
        notify: Box::new(|_| {}),
    }
}

fn rotate(paths: Paths, dry_run: bool) -> Result<()> {
    let mut service = Service::new(paths.clone(), hooks(dry_run))?;
    service.handle(Command::Next(None));
    report(&service, &paths)
}

fn hide(paths: Paths, dry_run: bool, display: Option<usize>) -> Result<()> {
    let mut service = Service::new(paths.clone(), hooks(dry_run))?;
    let shown = service.snapshot().current;
    let index = match (display, shown.len()) {
        (_, 0) => bail!("no wallpaper to hide yet"),
        (Some(n), count) if n > count => bail!("there is no photo {n}, only {count}"),
        (Some(n), _) => n - 1,
        (None, 1) => 0,
        (None, count) => {
            bail!("each display has its own photo; name one with --display 1 to {count}")
        }
    };
    let photo = &shown[index];
    service.handle(Command::Hide {
        index,
        id: photo.id.clone(),
    });
    println!("hid photo {} by {}", photo.id, photo.author);
    if photo.from_favorites {
        println!("its file stays in your favorites folder; rotation skips it");
    }
    report(&service, &paths)
}

fn clear_hidden(paths: Paths) -> Result<()> {
    let mut service = Service::new(paths, hooks(true))?;
    let count = service.snapshot().hidden_count;
    service.handle(Command::ClearHidden);
    if let Some(error) = service.snapshot().error {
        bail!(error);
    }
    println!("cleared {count} hidden photos");
    Ok(())
}

/// Prints what a rotation put on screen, or fails with its error.
fn report(service: &Service, paths: &Paths) -> Result<()> {
    let snap = service.snapshot();
    if let Some(error) = snap.error {
        bail!(error);
    }
    for w in snap.current {
        let place = w.display.map(|d| format!(" on {d}")).unwrap_or_default();
        println!(
            "set photo {} by {}{place} ({})",
            w.id, w.author, w.photo_url
        );
    }
    status(paths)
}

fn size_from_env() -> Option<Vec<Display>> {
    let size = std::env::var("ROTATOR_SIZE").ok()?;
    let (w, h) = size.split_once('x')?;
    Some(vec![Display {
        id: "screen".into(),
        name: "Screen".into(),
        x: 0,
        y: 0,
        width: w.parse().ok()?,
        height: h.parse().ok()?,
        scale: 1.0,
        layout_scale: None,
    }])
}

fn status(paths: &Paths) -> Result<()> {
    let state = State::load(&paths.state_file);
    let describe = |w: &store::Wallpaper| {
        let place = w
            .display
            .as_ref()
            .map(|d| format!(" on {}", d.name))
            .unwrap_or_default();
        format!("{} by {}{place}", w.id, w.author)
    };
    match &state.current {
        Some(set) => {
            for w in &set.photos {
                println!("current: {} -> {}", describe(w), w.file.display());
            }
            if let Some(spanned) = &set.spanned {
                println!("stitched: {}", spanned.display());
            }
        }
        None => println!("current: none"),
    }
    for w in state.next.iter().flat_map(|set| &set.photos) {
        println!("next:    {}", describe(w));
    }
    if !state.hidden.is_empty() {
        println!("hidden:  {}", state.hidden.len());
    }
    let (count, bytes) = fs::read_dir(&paths.images_dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .fold((0, 0u64), |(c, b), m| (c + 1, b + m.len()))
        })
        .unwrap_or((0, 0));
    println!(
        "cache:   {count} files, {:.1} MB",
        bytes as f64 / 1024.0 / 1024.0
    );
    Ok(())
}
