//! Journeys through the worker as the app and the CLI drive it: `Command`s
//! in, snapshots, saved state and files out, with every photo API answered
//! by a local stub.

mod common;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;

use common::stub_api::{self, picture, Reply, Route};
use common::{config, screen, World, PEXELS_KEY, UNSPLASH_KEY};
use image::{Rgb, RgbImage};
use rotator_core::config::Config;
use rotator_core::paths::Paths;
use rotator_core::service::{Command, Hooks, Service, Settings};
use rotator_core::source::SourceId;
use rotator_core::store::{watch_disk, DiskOp, Set};
use rotator_core::wallpaper::{Display, Layout};

/// The topic ID `unsplash/topic.json` gives for "wallpapers".
const WALLPAPERS_TOPIC: &str = "bo8jQKTaE0Y";

#[test]
fn first_run_without_a_key_opens_setup() {
    let mut w = World::new(
        Config {
            access_key: String::new(),
            sources: vec![SourceId::Unsplash],
            ..Config::default()
        },
        vec![screen("1", 160, 90)],
    );

    w.run(Command::Tick);
    let snap = w.run(Command::Next(None));

    assert!(snap.needs_setup);
    assert!(!snap.has_unsplash_key);
    let error = snap.error.expect("Next without a source says why");
    assert!(error.contains("photo source"), "{error}");
    assert!(w.applied().is_empty());
    assert!(w.api.requests().is_empty(), "{:?}", w.api.requests());
}

/// The popover opens on Settings only while `needs_setup` holds (#82), so
/// it must clear once a saved source can supply a photo.
#[test]
fn setup_is_no_longer_needed_once_a_source_can_supply_a_photo() {
    let mut w = World::new(
        Config {
            access_key: String::new(),
            sources: vec![SourceId::Unsplash],
            ..Config::default()
        },
        vec![screen("1", 160, 90)],
    );
    assert!(w.run(Command::Tick).needs_setup);

    // What the Settings screen saves: a keyless source ticked too.
    let mut saved = Config::load_or_create(&w.paths.config_file).unwrap();
    saved.sources = vec![SourceId::Unsplash, SourceId::Wallhaven];
    saved.save(&w.paths.config_file).unwrap();
    assert!(!w.run(Command::Reload).needs_setup, "a keyless source");

    // An Unsplash key alone also ends setup.
    let mut saved = Config::load_or_create(&w.paths.config_file).unwrap();
    saved.sources = vec![SourceId::Unsplash];
    saved.access_key = UNSPLASH_KEY.into();
    saved.save(&w.paths.config_file).unwrap();
    assert!(!w.run(Command::Reload).needs_setup, "an Unsplash key");
}

#[test]
fn rotate_then_next_uses_the_prefetched_photo() {
    let mut w = World::new(config(&[SourceId::Unsplash]), vec![screen("1", 160, 90)]);

    let first = w.run(Command::Next(None)).current[0].id.clone();
    let second = w.run(Command::Next(None)).current[0].id.clone();

    let applied = w.applied();
    let files: Vec<_> = applied
        .iter()
        .map(|layout| match layout {
            Layout::Same(file) => file.clone(),
            other => panic!("one photo for one display, got {other:?}"),
        })
        .collect();
    assert_eq!(files.len(), 2);
    assert_ne!(first, second);
    assert!(!files[0].exists(), "the old wallpaper is deleted");

    let state = w.state();
    let current = &state.current.as_ref().unwrap().photos[0];
    let next = &state.next.as_ref().expect("a photo is prefetched").photos[0];
    assert_eq!(current.id, second);
    assert_eq!(current.file, files[1]);
    assert_ne!(next.id, second);
    let mut kept = vec![current.file.clone(), next.file.clone()];
    kept.sort();
    assert_eq!(w.cached_files(), kept, "only current and next stay cached");
    assert_eq!(image::image_dimensions(&current.file).unwrap(), (160, 90));

    // One search fills the queue for both rotations and the prefetches.
    assert_eq!(w.api.to(Route::UnsplashTopic).len(), 1);
    let random = w.api.to(Route::UnsplashRandom);
    assert_eq!(random.len(), 1);
    assert_eq!(random[0].param("topics"), Some(WALLPAPERS_TOPIC));
    // Unsplash's terms: report each photo once, when it goes on screen.
    let downloads = w.api.to(Route::UnsplashDownload);
    let reported: Vec<&str> = downloads
        .iter()
        .map(|r| r.path.split('/').nth(2).unwrap())
        .collect();
    assert_eq!(reported, [first.as_str(), second.as_str()]);
    for request in random.iter().chain(&downloads) {
        assert_eq!(request.method, "GET");
        assert_eq!(
            request.header("Authorization"),
            Some(format!("Client-ID {UNSPLASH_KEY}").as_str())
        );
        assert_eq!(request.header("Accept-Version"), Some("v1"));
    }
    assert!(downloads
        .iter()
        .all(|r| r.host.as_deref() == Some("api.unsplash.com")));
}

#[test]
fn rate_limited_source_rests_and_favorites_fill_in() {
    let mut w = World::new(
        config(&[SourceId::Unsplash, SourceId::Pexels]),
        vec![screen("1", 160, 90)],
    );
    w.add_favorites(&["Ann - a1.png"]);
    // Unsplash says its hourly limit is used up with a 403.
    w.api.status(Route::UnsplashRandom, 403);
    w.api.status(Route::PexelsCurated, 429);

    let snap = w.run(Command::Next(None));

    assert_eq!(snap.error, None);
    assert_eq!(snap.current[0].source, "Favorites");
    // Sources are tried in random order.
    let notice = snap.notice.unwrap();
    assert!(
        [
            "Unsplash is rate-limited and Pexels is rate-limited, so this one is from Favorites",
            "Pexels is rate-limited and Unsplash is rate-limited, so this one is from Favorites",
        ]
        .contains(&notice.as_str()),
        "{notice}"
    );
    // Resting sources aren't asked again.
    let asked = w.api.requests().len();
    let snap = w.run(Command::Next(None));
    assert_eq!(snap.current[0].source, "Favorites");
    assert_eq!(w.api.requests().len(), asked);

    // A rate limit rests a source longer than other errors.
    for (status, says, rest_minutes) in [(429, "is rate-limited", 20), (500, "failed", 10)] {
        let mut w = World::new(config(&[SourceId::Pexels]), vec![screen("1", 160, 90)]);
        w.add_favorites(&["Ann - a1.png"]);
        w.api.status(Route::PexelsCurated, status);

        let snap = w.run(Command::Next(None));
        assert_eq!(
            snap.notice.as_deref(),
            Some(format!("Pexels {says}, so this one is from Favorites").as_str())
        );

        // With nothing left to fill in, the wait is reported.
        fs::remove_dir_all(w.favorites_dir()).unwrap();
        w.run(Command::Next(None)); // shows the prefetched photo
        let error = w.run(Command::Next(None)).error.unwrap();
        assert!(
            error.contains(&format!("trying again in {rest_minutes} min")),
            "{error}"
        );
        assert_eq!(w.api.to(Route::PexelsCurated).len(), 1);
    }
}

/// Pexels with `count` photos that each cover two thirds of the screen, as a
/// 4000 pixel wide photo does on a 6016x3384 one: every pick asks for a new
/// batch first. One is on screen, one is prefetched, the others are queued.
fn photos_smaller_than_the_screen(count: usize) -> World {
    let mut w = World::new(config(&[SourceId::Pexels]), vec![screen("1", 600, 338)]);
    let photos: Vec<_> = (1..=count)
        .map(|id| {
            let image = format!("{}/images.pexels.com/photos/{id}/p.jpeg", w.api.url());
            serde_json::json!({
                "id": id, "width": 400, "height": 225, "url": "", "photographer": "Ann",
                "photographer_url": "", "avg_color": null, "alt": null,
                "src": {"original": image, "medium": image},
            })
        })
        .collect();
    let page = serde_json::json!({"total_results": count, "photos": photos});
    w.api.reply(Route::PexelsCurated, &page.to_string());
    assert_eq!(w.run(Command::Next(None)).error, None);
    w
}

/// #121: a new batch would only have been nicer to have.
#[test]
fn queued_photos_are_used_while_new_batches_are_refused() {
    for status in [429, 500] {
        let mut w = photos_smaller_than_the_screen(7);
        // Nothing is ready, so Next has to pick from the queue itself.
        fs::remove_file(&w.state().next.unwrap().photos[0].file).unwrap();
        w.api.status(Route::PexelsCurated, status);
        let batches = w.api.to(Route::PexelsCurated).len();
        let mut seen = vec![w.state().current.unwrap().photos[0].id.clone()];
        for _ in 0..5 {
            let snap = w.run(Command::Next(None));
            assert_eq!((snap.error, snap.notice), (None, None), "HTTP {status}");
            seen.push(snap.current[0].id.clone());
        }
        assert_eq!(seen[1..].iter().collect::<HashSet<_>>().len(), 5);
        assert_eq!(
            w.api.to(Route::PexelsCurated).len(),
            batches + 1,
            "asked once, then left alone until its rest is over"
        );
    }
}

/// Once the queue is used up, the source rests as one that failed always has:
/// no more requests, and the others fill in.
#[test]
fn a_source_without_batches_rests_when_its_queue_is_used_up() {
    let mut w = photos_smaller_than_the_screen(3);
    w.api.status(Route::PexelsCurated, 429);
    let batches = w.api.to(Route::PexelsCurated).len();
    let mut shown = 0;
    let error = loop {
        match w.run(Command::Next(None)).error {
            None => shown += 1,
            Some(error) => break error,
        }
        assert!(shown < 10, "three photos can't last this long");
    };
    assert!(shown >= 2, "{shown} shown from the queue");
    assert!(error.contains("trying again in 20 min"), "{error}");
    assert_eq!(w.api.to(Route::PexelsCurated).len(), batches + 1);

    w.add_favorites(&["Ann - a1.png"]);
    let snap = w.run(Command::Next(None));
    assert_eq!(snap.error, None);
    assert_eq!(snap.current[0].source, "Favorites");
    assert_eq!(w.api.to(Route::PexelsCurated).len(), batches + 1);
}

#[test]
fn topics_are_resolved_once_and_skipped_for_collections() {
    let mut w = World::new(config(&[SourceId::Unsplash]), vec![screen("1", 160, 90)]);
    let last_random = |w: &World| w.api.to(Route::UnsplashRandom).pop().unwrap();

    w.run(Command::Next(None));
    w.run(Command::Next(None));
    let topics = w.api.to(Route::UnsplashTopic);
    assert_eq!(topics.len(), 1);
    assert_eq!(topics[0].path, "/topics/wallpapers");
    assert_eq!(w.state().topic_ids["wallpapers"], WALLPAPERS_TOPIC);

    // Collections win over a photographer and topics.
    let snap = w.configure(|c| {
        c.collections = vec!["123".into()];
        c.username = "ann".into();
    });
    assert_eq!(
        snap.photographer_note.as_deref(),
        Some("Photographer is ignored while Collections is set.")
    );
    w.run(Command::Next(None));
    let random = last_random(&w);
    assert_eq!(random.param("collections"), Some("123"));
    assert_eq!(random.param("username"), None);
    assert_eq!(random.param("topics"), None);

    let snap = w.configure(|c| c.collections.clear());
    assert_eq!(snap.photographer_note, None);
    let random = last_random(&w);
    assert_eq!(random.param("username"), Some("ann"));
    assert_eq!(random.param("topics"), None);

    // Back to topics: the saved topic ID is reused.
    w.configure(|c| c.username.clear());
    assert_eq!(last_random(&w).param("topics"), Some(WALLPAPERS_TOPIC));
    assert_eq!(w.api.to(Route::UnsplashTopic).len(), 1);
}

#[test]
fn pexels_learns_the_page_count_and_drops_portraits() {
    let mut w = World::new(config(&[SourceId::Pexels]), vec![screen("1", 160, 90)]);

    let snap = w.run(Command::Next(None));

    let shown = &snap.current[0];
    assert_eq!(
        (shown.id.as_str(), shown.source.as_str()),
        ("417074", "Pexels")
    );
    assert_eq!(shown.description.as_deref(), Some("Lake and mountains"));
    // The first search learns there are 81 results (3 pages of 40); the
    // prefetch's refill picks one of those pages.
    let asks = w.api.to(Route::PexelsCurated);
    assert_eq!(asks.len(), 2);
    assert_eq!(asks[0].param("page"), Some("1"));
    let page: u64 = asks[1].param("page").unwrap().parse().unwrap();
    assert!((1..=3).contains(&page), "{page}");
    for ask in &asks {
        assert_eq!(ask.param("per_page"), Some("40"));
        assert_eq!(ask.header("Authorization"), Some(PEXELS_KEY));
    }
    let images = w.api.to(Route::Image);
    assert!(images.iter().any(|r| r.path.starts_with("/photos/417074/")));
    assert!(
        images.iter().all(|r| !r.path.starts_with("/photos/2/")),
        "the portrait is never downloaded"
    );
    assert!(images
        .iter()
        .all(|r| r.host.as_deref() == Some("images.pexels.com")));
}

#[test]
fn per_display_refresh_changes_only_that_display() {
    let screens = vec![screen("1", 120, 80), screen("2", 160, 90)];
    let mut w = World::new(
        Config {
            per_display: true,
            ..config(&[SourceId::Favorites])
        },
        screens.clone(),
    );
    w.add_favorites(&["Ann - a1.png", "Bo - b2.png", "Cy - c3.png", "Di - d4.png"]);

    let snap = w.run(Command::Next(None));
    assert_eq!(snap.current.len(), 2);
    assert_eq!(snap.current[1].display.as_deref(), Some("Screen 2"));
    let before = w.state();
    let before_set = before.current.clone().unwrap();
    let applies = w.applied().len();

    let snap = w.run(Command::Next(Some(1)));

    assert_eq!(snap.error, None);
    let after = w.state();
    let after_set = after.current.clone().unwrap();
    assert_eq!(
        after_set.photos[0], before_set.photos[0],
        "the other display keeps its photo"
    );
    let replaced = &after_set.photos[1];
    assert_ne!(replaced.id, before_set.photos[1].id);
    assert_eq!(replaced.display.as_ref().unwrap().id, "2");
    assert_eq!(image::image_dimensions(&replaced.file).unwrap(), (160, 90));
    // The replaced photo is deleted unless the prefetch picked it again.
    let mut kept: Vec<_> = [&after.current, &after.next]
        .into_iter()
        .flatten()
        .flat_map(|set| set.files().map(Path::to_path_buf))
        .collect();
    kept.sort();
    kept.dedup();
    assert_eq!(w.cached_files(), kept);
    assert_eq!(after.last_rotated, before.last_rotated, "same schedule");
    assert_eq!(w.applied().len(), applies + 1);
    // The prefetched set is whole again after lending one photo.
    assert!(after.next.unwrap().fits(&screens, true));

    // With per-display off, one photo covers both, and refreshing one
    // display rotates everything.
    w.configure(|c| c.per_display = false);
    let snap = w.run(Command::Next(None));
    assert_eq!(snap.current.len(), 1);
    assert_eq!(snap.current[0].display, None);
    let shared = snap.current[0].id.clone();
    let snap = w.run(Command::Next(Some(0)));
    assert_eq!(snap.error, None);
    assert_eq!(snap.current.len(), 1);
    assert_ne!(snap.current[0].id, shared);
}

/// Two displays with a favorite each, and the option for that just turned off.
fn per_display_just_turned_off() -> World {
    let mut w = World::new(
        Config {
            per_display: true,
            ..config(&[SourceId::Favorites])
        },
        vec![at("1", 0), at("2", 160)],
    );
    w.add_favorites(&["a.png", "b.png", "c.png", "d.png", "e.png", "f.png"]);
    w.run(Command::Next(None));
    let snap = w.configure(|c| c.per_display = false);
    assert_eq!(snap.current.len(), 2, "until the next rotation");
    w
}

/// #119: the popover's refresh names a photo while it lists two.
#[test]
fn refresh_after_turning_per_display_off_gives_one_photo() {
    for index in [0, 1] {
        let mut w = per_display_just_turned_off();
        let next = w.state().next.expect("a shared photo is prefetched");
        let snap = w.run(Command::Next(Some(index)));
        assert_eq!(snap.error, None);
        assert_eq!(snap.current.len(), 1);
        assert_eq!(w.state().current, Some(next), "the prefetched one");
        assert!(matches!(w.applied().last(), Some(Layout::Same(_))));
    }
}

#[test]
fn hiding_after_turning_per_display_off_gives_one_photo() {
    for index in [0, 1] {
        let mut w = per_display_just_turned_off();
        let (hidden, snap) = hide(&mut w, index);
        assert_eq!((snap.error, snap.hidden_count), (None, 1));
        assert_eq!(snap.current.len(), 1);
        assert_eq!(snap.current[0].display, None);
        assert!(!chosen(&w).contains(&hidden));
        assert_eq!(w.cached_files(), kept(&w));
    }
}

#[test]
fn per_display_refresh_without_a_ready_photo_skips_current_and_prefetched() {
    // Favorites cover only half of the second display, so every pick for it
    // refills the queue with the photos already in use.
    let screens = vec![screen("1", 120, 80), screen("2", 600, 400)];
    let mut w = World::new(
        Config {
            per_display: true,
            ..config(&[SourceId::Favorites])
        },
        screens,
    );
    w.add_favorites(&["Ann - a1.png", "Bo - b2.png", "Cy - c3.png", "Di - d4.png"]);
    w.run(Command::Next(None));
    let before = w.state();
    let current = before.current.clone().unwrap();
    let next = before.next.clone().expect("a set is prefetched");
    assert_eq!((current.photos.len(), next.photos.len()), (2, 2));
    // The second display's prefetched photo is gone from the cache, and the
    // only unused favorite fits that display worse than the ones in use.
    let lost = next
        .photos
        .iter()
        .find(|p| p.display.as_ref().unwrap().id == "2")
        .unwrap();
    fs::remove_file(&lost.file).unwrap();
    image::RgbImage::from_pixel(150, 100, image::Rgb([200, 60, 10]))
        .save(w.favorites_dir().join("Fay - f6.png"))
        .unwrap();

    let snap = w.run(Command::Next(Some(1)));

    assert_eq!(snap.error, None);
    let after = w.state().current.unwrap();
    assert_eq!(after.photos[0], current.photos[0]);
    let in_use: Vec<&str> = current
        .photos
        .iter()
        .chain(&next.photos)
        .map(|p| p.id.as_str())
        .collect();
    let replaced = &after.photos[1];
    assert!(
        replaced.id.contains("f6"),
        "{} was picked over the unused favorite; in use: {in_use:?}",
        replaced.id
    );
    assert_eq!(image::image_dimensions(&replaced.file).unwrap(), (600, 400));
}

#[test]
fn display_hotplug_re_places_the_current_photos() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 100, 100)]);
    w.add_favorites(&["Ann - a1.png", "Bo - b2.png"]);

    w.run(Command::Tick);
    assert_eq!(w.applied().len(), 1, "the first tick sets a wallpaper");
    w.run(Command::Tick);
    assert_eq!(w.applied().len(), 1, "nothing changed");

    w.screens.lock().unwrap().push(screen("2", 200, 100));
    w.run(Command::Tick);
    let applied = w.applied();
    assert_eq!(applied.len(), 2);
    assert_eq!(
        applied[1],
        w.state().current.unwrap().layout(),
        "the same photo is placed again"
    );

    // An empty answer means "unknown", not "every display unplugged".
    w.screens.lock().unwrap().clear();
    w.run(Command::Tick);
    assert_eq!(w.applied().len(), 2);
}

fn at(id: &str, x: i32) -> Display {
    Display {
        x,
        ..screen(id, 160, 90)
    }
}

/// Two displays with a favorite each.
fn a_favorite_on_each_of_two_displays() -> World {
    let mut w = World::new(
        Config {
            per_display: true,
            ..config(&[SourceId::Favorites])
        },
        vec![at("1", 0), at("2", 160)],
    );
    w.add_favorites(&["a.png", "b.png", "c.png", "d.png"]);
    assert_eq!(w.run(Command::Next(None)).error, None);
    w
}

/// #111: what counts is the displays the wallpaper was placed for, not the
/// ones this run of the app has seen.
#[test]
fn a_display_unplugged_while_the_app_was_closed_is_noticed_at_startup() {
    let w = a_favorite_on_each_of_two_displays();
    *w.screens.lock().unwrap() = vec![at("1", 0)];
    let mut w = w.restart();
    for _ in 0..3 {
        w.run(Command::Tick);
    }
    let applied = w.applied();
    assert_eq!(applied.len(), 1, "placed again once for the one display");
    assert_eq!(applied[0], w.state().current.unwrap().layout());
    assert_eq!(w.cached_files(), kept(&w));
}

#[test]
fn a_failed_next_does_not_hide_a_display_change() {
    let mut w = World::new(
        Config {
            per_display: true,
            ..config(&[SourceId::Pexels])
        },
        vec![at("1", 0), at("2", 160)],
    );
    w.run(Command::Next(None));
    let before = w.applied().len();
    w.screens.lock().unwrap().push(at("3", 320));
    for route in [Route::PexelsCurated, Route::PexelsSearch, Route::Image] {
        w.api.status(route, 500);
    }
    assert!(w.run(Command::Next(None)).error.is_some());
    for _ in 0..3 {
        w.run(Command::Tick);
    }
    assert_eq!(w.applied().len(), before + 1, "the third display, once");
}

/// Whatever their scale, and in whatever order the system lists them.
#[test]
fn starting_with_the_same_displays_places_nothing() {
    for scale in [
        1.0,
        1.25,
        4.0 / 3.0,
        1.7518248558044434,
        2.0 / 3.0,
        0.1 + 0.2,
    ] {
        let mut w = a_favorite_on_each_of_two_displays();
        for display in w.screens.lock().unwrap().iter_mut() {
            display.scale = scale;
            display.layout_scale = Some(1.0 / scale);
        }
        w.run(Command::Tick);
        w.screens.lock().unwrap().reverse();
        let mut w = w.restart();
        for _ in 0..3 {
            w.run(Command::Tick);
        }
        assert!(w.applied().is_empty(), "scale {scale}: {:?}", w.applied());
    }
}

#[test]
fn a_placement_that_failed_is_tried_again_on_the_next_tick() {
    let mut w = a_favorite_on_each_of_two_displays();
    let before = w.applied().len();
    let shown = w.state().current.unwrap();
    w.screens.lock().unwrap().pop();
    w.apply_fails.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        assert!(w.run(Command::Tick).error.unwrap().contains("no display"));
        assert_eq!(w.state().current.as_ref(), Some(&shown));
        assert_eq!(w.cached_files(), kept(&w), "a failed try leaves no files");
    }
    // Displays that can't be listed are unknown, not gone.
    w.apply_fails.store(false, Ordering::SeqCst);
    let live = std::mem::take(&mut *w.screens.lock().unwrap());
    w.run(Command::Tick);
    assert_eq!(w.applied().len(), before);

    *w.screens.lock().unwrap() = live;
    let snap = w.run(Command::Tick);
    assert_eq!(snap.error, None, "the error went with its cause");
    assert_eq!(w.applied().len(), before + 1);
    w.run(Command::Tick);
    assert_eq!(w.applied().len(), before + 1);
}

/// A state file from 0.3.2 doesn't say what the wallpaper was placed for: it
/// is placed once, and nothing else in the file is lost.
#[test]
fn a_state_file_without_the_displays_places_the_photos_once() {
    let mut w = World::new(config(&[SourceId::Unsplash]), vec![screen("1", 160, 90)]);
    w.run(Command::Next(None));
    hide(&mut w, 0);
    let before = w.state();
    let file = w.paths.state_file.clone();
    let mut saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    saved.as_object_mut().unwrap().remove("placed_for");
    fs::write(&file, saved.to_string()).unwrap();

    let mut w = w.restart();
    w.run(Command::Tick);
    w.run(Command::Tick);

    assert_eq!(w.applied(), [before.current.as_ref().unwrap().layout()]);
    let state = w.state();
    assert_eq!(state.next, before.next);
    assert_eq!(state.queue, before.queue);
    assert_eq!((state.hidden.len(), state.hidden), (1, before.hidden));
    let mut w = w.restart();
    w.run(Command::Tick);
    assert!(w.applied().is_empty(), "remembered from then on");
}

#[test]
fn changing_sources_drops_the_prefetched_photo() {
    let mut w = World::new(config(&[SourceId::Unsplash]), vec![screen("1", 160, 90)]);
    w.add_favorites(&["Ann - a1.png"]);
    w.run(Command::Next(None));
    let old_next = w.state().next.unwrap();
    assert!(old_next.on_disk());

    w.configure(|c| c.sources = vec![SourceId::Favorites]);

    assert!(!old_next.on_disk(), "the prefetched photo is deleted");
    let state = w.state();
    assert!(!state.queue.contains_key(&SourceId::Unsplash));
    assert_eq!(state.next.unwrap().photos[0].source, SourceId::Favorites);

    // Switching back asks Unsplash again instead of reusing its old queue.
    w.configure(|c| {
        c.sources = vec![SourceId::Unsplash];
        c.query = "mountains".into();
    });
    let random = w.api.to(Route::UnsplashRandom);
    assert_eq!(random.len(), 2);
    assert_eq!(random[1].param("query"), Some("mountains"));
    assert_eq!(w.state().next.unwrap().photos[0].source, SourceId::Unsplash);
    let snap = w.run(Command::Next(None));
    assert_eq!(snap.current[0].source, "Unsplash");
}

const HOUR: i64 = 3600;
const YEAR: i64 = 365 * 24 * HOUR;

/// #117: a rotation time that hasn't come yet can't be right.
#[test]
fn a_clock_that_was_ahead_does_not_stop_rotation() {
    let mut w = World::new(
        Config {
            interval_minutes: 60,
            ..config(&[SourceId::Favorites])
        },
        vec![screen("1", 160, 90)],
    );
    w.add_favorites(&["a.png", "b.png"]);
    w.run(Command::Next(None));
    // As saved by a rotation while the clock was a year ahead.
    let mut state = w.state();
    state.last_rotated = rotator_core::now() + YEAR as u64;
    state.save(&w.paths.state_file).unwrap();
    let mut w = w.restart();
    let snap = w.run(Command::Tick);
    assert!(snap.next_rotation_at.unwrap() <= rotator_core::now() + 3600);
    assert!(w.state().last_rotated <= rotator_core::now(), "and saved");
}

#[test]
fn a_clock_that_jumps_causes_one_early_rotation_at_most() {
    let mut w = World::new(
        Config {
            interval_minutes: 60,
            ..config(&[SourceId::Favorites])
        },
        vec![screen("1", 160, 90)],
    );
    w.add_favorites(&["a.png", "b.png", "c.png"]);
    // Rotations after each jump, in ticks that take no time.
    for (ahead, rotations) in [
        (0, 1), // the first photo
        (YEAR, 1),
        (0, 0),
        (HOUR - 60, 0),
        (HOUR + 1, 1), // one interval after the clock was put right
        (-YEAR, 0),
        (HOUR - YEAR - 60, 0),
        (HOUR - YEAR + 1, 1),
        (0, 1),
    ] {
        w.clock_ahead.store(ahead, Ordering::SeqCst);
        let before = w.applied().len();
        for _ in 0..4 {
            w.run(Command::Tick);
        }
        assert_eq!(w.applied().len() - before, rotations, "{ahead} s ahead");
        let clock = rotator_core::now().saturating_add_signed(ahead);
        assert!(w.svc.snapshot().next_rotation_at.unwrap() <= clock + 3600);
    }
}

/// Waits that began while the clock was ahead last no longer than usual once
/// it is right again, and no shorter: the source isn't asked at once.
#[test]
fn waits_from_the_future_are_not_longer_than_usual() {
    let minutes = |w: &World, m: i64| w.clock_ahead.store(m * 60 + 1, Ordering::SeqCst);

    // Ticks retry 15 minutes after a failure, and the source rests for 10.
    let mut w = World::new(config(&[SourceId::Pexels]), vec![screen("1", 160, 90)]);
    w.clock_ahead.store(YEAR, Ordering::SeqCst);
    w.api.status(Route::PexelsCurated, 500);
    assert!(w.run(Command::Tick).error.is_some());
    w.api.status(Route::PexelsCurated, 200);
    let asked = w.api.requests().len();
    for m in [0, 14] {
        minutes(&w, m);
        w.run(Command::Tick);
        assert_eq!(w.api.requests().len(), asked, "{m} minutes");
    }
    minutes(&w, 15);
    assert_eq!(w.run(Command::Tick).current.len(), 1, "15 minutes");

    // A rate-limited source rests for 20, also when only batches are refused.
    let mut empty = World::new(config(&[SourceId::Pexels]), vec![screen("1", 160, 90)]);
    empty.clock_ahead.store(YEAR, Ordering::SeqCst);
    let queued = photos_smaller_than_the_screen(9);
    queued.clock_ahead.store(YEAR, Ordering::SeqCst);
    for w in [&mut empty, &mut { queued }] {
        w.api.status(Route::PexelsCurated, 429);
        w.run(Command::Next(None));
        let asked = w.api.to(Route::PexelsCurated).len();
        for m in [0, 19] {
            minutes(w, m);
            w.run(Command::Next(None));
            assert_eq!(w.api.to(Route::PexelsCurated).len(), asked, "{m} minutes");
        }
        w.api.status(Route::PexelsCurated, 200);
        minutes(w, 20);
        assert_eq!(w.run(Command::Next(None)).error, None);
        assert!(w.api.to(Route::PexelsCurated).len() > asked, "20 minutes");
    }
}

/// The app dies: unwinds out of the worker without running anything else.
fn die() -> ! {
    std::panic::resume_unwind(Box::new("the app died"))
}

fn layout_files(layout: &Layout) -> Vec<PathBuf> {
    match layout {
        Layout::Same(file) | Layout::Spanned(file) => vec![file.clone()],
        Layout::Each(files) => files.iter().map(|(_, file)| file.clone()).collect(),
    }
}

/// Files in the image cache that the saved state doesn't name.
fn unknown_files(w: &World) -> Vec<PathBuf> {
    let state = w.state();
    let known: Vec<&Path> = [&state.current, &state.next]
        .into_iter()
        .flatten()
        .flat_map(Set::files)
        .collect();
    let mut files = w.cached_files();
    files.retain(|f| !known.contains(&f.as_path()));
    files
}

/// Found by the rough months (#109): the photo of the day asks two services,
/// and what is left when both refuse has to say so.
#[test]
fn a_rate_limited_photo_of_the_day_rests_for_twenty_minutes() {
    let mut w = World::new(config(&[SourceId::Daily]), vec![screen("1", 160, 90)]);
    w.api.status(Route::Bing, 429);
    w.api.status(Route::Wikimedia, 429);
    let error = w.run(Command::Next(None)).error.unwrap();
    assert!(error.contains("rate limit reached"), "{error}");
    let asked = w.api.requests().len();
    w.clock_ahead.store(19 * 60, Ordering::SeqCst);
    w.run(Command::Next(None));
    assert_eq!(w.api.requests().len(), asked, "19 minutes");
    w.clock_ahead.store(20 * 60 + 5, Ordering::SeqCst);
    w.run(Command::Next(None));
    assert!(w.api.requests().len() > asked, "20 minutes");
}

/// Found while writing the rough months (#109): a small source repeats the
/// photo on screen, and a hotel's sign-in page comes instead of it.
#[test]
fn a_bad_download_never_replaces_the_photo_on_screen() {
    let mut w = World::new(config(&[SourceId::Pexels]), vec![screen("1", 160, 90)]);
    w.run(Command::Next(None));
    w.api.answer(Box::new(|request| {
        (request.route == Route::Image).then(|| Reply::Json("<html>Sign in</html>".into()))
    }));
    for _ in 0..6 {
        w.clock_ahead.fetch_add(30 * 60, Ordering::SeqCst);
        w.run(Command::Next(None));
        for file in layout_files(w.applied().last().unwrap()) {
            image::open(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        }
    }
}

/// Found by the rough months (#109): a server that closes the connection
/// early without having said how long the photo is.
#[test]
fn a_photo_that_was_cut_off_is_not_shown() {
    let mut w = World::new(config(&[SourceId::Pexels]), vec![screen("1", 160, 90)]);
    w.add_favorites(&["whole.png"]);
    w.api.answer(Box::new(|request| {
        (request.route == Route::Image).then(|| {
            let body = stub_api::jpeg(&stub_api::picture(1, 160, 90));
            let sent = body.len() / 2;
            Reply::Cut {
                body,
                sent,
                length: false,
            }
        })
    }));
    let snap = w.run(Command::Next(None));
    assert_eq!(snap.current[0].id, "fav-whole.png");
}

/// Found by the rough months (#109).
#[test]
fn a_state_the_full_disk_refused_is_saved_once_there_is_room() {
    let mut w = World::new(config(&[SourceId::Pexels]), vec![screen("1", 160, 90)]);
    w.run(Command::Next(None));
    watch_disk(Some(Box::new(|op, _| match op {
        DiskOp::Write(_) => Err(std::io::ErrorKind::StorageFull.into()),
        _ => Ok(usize::MAX),
    })));
    let id = w.svc.snapshot().current[0].id.clone();
    let snap = w.run(Command::Hide { index: 0, id });
    assert_eq!((snap.hidden_count, w.state().hidden.len()), (1, 0));
    assert!(snap.error.is_some());
    watch_disk(None);
    w.run(Command::Tick);
    assert_eq!(w.state().hidden.len(), 1, "a minute later");
}

/// Found by the rough months (#109): the wallpaper call fails while the
/// screens change.
#[test]
fn a_rotation_that_fails_leaves_no_files_behind() {
    let mut w = World::new(config(&[SourceId::Pexels]), vec![screen("1", 160, 90)]);
    w.run(Command::Next(None));
    w.apply_fails.store(true, Ordering::SeqCst);
    for width in [170, 180, 190] {
        *w.screens.lock().unwrap() = vec![screen("1", width, 90)];
        assert!(w.run(Command::Next(None)).error.is_some());
        assert_eq!(unknown_files(&w), Vec::<PathBuf>::new());
    }
}

/// The same for the photos fetched ahead, one for each of three displays: the
/// service has photos for some of them only.
#[test]
fn a_prefetch_that_fails_leaves_no_files_behind() {
    let screens = [("1", 0, 300), ("2", 300, 200), ("3", 500, 100)];
    let screens = screens.map(|(id, x, width)| Display {
        x,
        ..screen(id, width, 90)
    });
    let config = Config {
        per_display: true,
        ..config(&[SourceId::Pexels])
    };
    let mut w = World::new(config, screens.to_vec());
    // How many more photos of each width there are.
    let left = Arc::new(Mutex::new(HashMap::from([
        ("300", 9),
        ("200", 9),
        ("100", 1),
    ])));
    w.api.answer(Box::new({
        let (left, mut n) = (left.clone(), 0);
        move |request| {
            if request.route == Route::PexelsCurated {
                let photos: Vec<_> = (0..9)
                    .map(|_| {
                        n += 1;
                        let original = format!("https://images.pexels.com/photos/{n}/a.jpeg");
                        serde_json::json!({
                            "id": n, "width": 5184, "height": 3456, "url": "",
                            "photographer": "Ann", "photographer_url": "",
                            "src": {"original": original, "medium": ""},
                        })
                    })
                    .collect();
                let page = serde_json::json!({ "photos": photos });
                return Some(Reply::Json(page.to_string()));
            }
            let mut left = left.lock().unwrap();
            let left = left.get_mut(request.param("w")?)?;
            *left -= 1;
            (*left < 0).then_some(Reply::Status(500))
        }
    }));
    let later = |w: &World| w.clock_ahead.fetch_add(16 * 60, Ordering::SeqCst);

    // The first two displays' next photos come, the third's doesn't.
    assert_eq!(w.run(Command::Next(None)).current.len(), 3);
    assert_eq!(unknown_files(&w), Vec::<PathBuf>::new());

    // All three; then two are used and only one of them can be replaced.
    left.lock().unwrap().insert("100", 1);
    later(&w);
    w.run(Command::Tick);
    assert_eq!(w.state().next.unwrap().photos.len(), 3);
    *left.lock().unwrap() = HashMap::from([("300", 0), ("200", 0), ("100", 0)]);
    w.run(Command::Next(Some(0)));
    w.run(Command::Next(Some(1)));
    left.lock().unwrap().insert("300", 1);
    later(&w);
    w.run(Command::Tick);
    let next = w.state().next.unwrap();
    assert_eq!(next.photos.len(), 2, "the third's and the new first");
    assert_eq!(unknown_files(&w), Vec::<PathBuf>::new());
}

/// Found by the rough months (#109): the app dies after the system took the
/// wallpaper and before that is saved.
#[test]
fn a_crash_after_the_wallpaper_changed_keeps_its_file() {
    for (per_display, only) in [(false, None), (true, None), (true, Some(0))] {
        let config = Config {
            per_display,
            ..config(&[SourceId::Pexels])
        };
        let mut w = World::new(config, vec![at("1", 0), at("2", 160)]);
        w.run(Command::Next(None));
        // The prefetched photo, which the saved state knows, doesn't fit now.
        for screen in w.screens.lock().unwrap().iter_mut() {
            screen.height += 10;
        }
        let changes = w.applied().len() + 1;
        let applied = w.applied_so_far();
        watch_disk(Some(Box::new(move |_, _| {
            if applied.lock().unwrap().len() >= changes {
                die();
            }
            Ok(usize::MAX)
        })));
        let died = catch_unwind(AssertUnwindSafe(|| w.run(Command::Next(only))));
        watch_disk(None);
        assert!(died.is_err());
        let shown = w.applied().pop().unwrap();

        let mut w = w.restart();
        // The worst case: the wallpaper can't be set again either.
        w.apply_fails.store(true, Ordering::SeqCst);
        w.svc.start();
        for file in layout_files(&shown) {
            assert!(file.exists(), "{} is on screen", file.display());
        }
        // Once it can, the files of before the crash go.
        w.apply_fails.store(false, Ordering::SeqCst);
        w.run(Command::Tick);
        assert_eq!(w.applied().len(), 1);
        assert_eq!(unknown_files(&w), Vec::<PathBuf>::new());
    }
}

/// Found by the rough months (#109): a crash leaves the temporary file of a
/// write behind, one for each crash. The settings' ones hold the keys.
#[test]
fn old_temporary_files_are_deleted_at_startup() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 160, 90)]);
    w.add_favorites(&["a.png"]);
    let next_to = |path: &Path, more: &str| {
        let name = path.file_name().unwrap().to_string_lossy();
        path.with_file_name(format!("{name}{more}"))
    };
    let (state, config) = (w.paths.state_file.clone(), w.paths.config_file.clone());
    let part = w.favorites_dir().join(".wallpaper-rotator-12.part");
    let old = [
        next_to(&state, ".12.0.tmp"),
        next_to(&config, ".12.3.tmp"),
        part,
    ];
    let kept = [
        next_to(&state, ".13.0.tmp"), // being written now
        next_to(&state, ".tmp"),
        next_to(&config, ".old.tmp"),
        state.with_file_name("notes.12.0.tmp"),
        w.favorites_dir().join("mine.part"),
    ];
    let hours_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    for file in old.iter().chain(&kept) {
        fs::write(file, "x").unwrap();
        if *file != kept[0] {
            let file = fs::File::options().write(true).open(file).unwrap();
            file.set_modified(hours_ago).unwrap();
        }
    }
    w.svc.start();
    assert_eq!(old.map(|f| f.exists()), [false; 3]);
    assert_eq!(kept.map(|f| f.exists()), [true; 5]);
}

#[test]
fn failed_apply_keeps_the_photo_for_later() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 100, 100)]);
    w.add_favorites(&["Ann - a1.png", "Bo - b2.png", "Cy - c3.png"]);
    w.run(Command::Next(None));
    let before = w.state();
    let next = before.next.clone().unwrap();

    w.apply_fails.store(true, Ordering::SeqCst);
    let snap = w.run(Command::Next(None));

    assert!(snap.error.unwrap().contains("no display"));
    let state = w.state();
    assert_eq!(state.current, before.current);
    assert_eq!(state.next.as_ref(), Some(&next));
    assert!(next.on_disk());

    w.apply_fails.store(false, Ordering::SeqCst);
    let snap = w.run(Command::Next(None));
    assert_eq!(snap.error, None);
    assert_eq!(snap.current[0].id, next.photos[0].id);
}

#[test]
fn favorites_copy_outside_the_cache_named_by_source() {
    let mut w = World::new(
        Config {
            per_display: true,
            ..config(&[SourceId::Pexels])
        },
        vec![screen("1", 160, 90), screen("2", 120, 80)],
    );
    w.run(Command::Next(None));
    // An Unsplash photo on the first display, Pexels' on the second.
    w.configure(|c| c.sources = vec![SourceId::Unsplash]);
    let snap = w.run(Command::Next(Some(0)));
    assert_eq!(snap.current[0].source, "Unsplash");
    assert_eq!(
        (snap.current[1].source.as_str(), snap.current[1].id.as_str()),
        ("Pexels", "417074")
    );
    let unsplash = &snap.current[0];
    let favorites = w.favorites_dir();
    let pexels_copy = favorites.join("Pixabay - pexels-417074.jpg");
    // Unsplash favorites keep the older "{author} - {id}" name.
    let unsplash_copy = favorites.join(format!("{} - {}.jpg", unsplash.author, unsplash.id));

    let snap = w.run(Command::Favorite(Some(1)));
    assert!(snap.notice.unwrap().starts_with("Saved to"));
    assert!(pexels_copy.exists());
    let snap = w.run(Command::Favorite(None));
    assert!(snap.notice.unwrap().starts_with("Saved 2 photos"));
    assert!(unsplash_copy.exists());

    // Rotating (and the cache cleanup after it) never touches favorites.
    w.run(Command::Next(None));
    assert!(pexels_copy.exists() && unsplash_copy.exists());
    let snap = w.run(Command::Favorite(Some(5)));
    assert!(snap.error.is_some());
}

#[test]
fn rotates_through_favorites_without_the_network() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 100, 100)]);
    w.add_favorites(&["Ann - a1.png", "Bo - pexels-2.png", "Cy - a3.png"]);
    let originals = |w: &World| {
        let mut files: Vec<(String, Vec<u8>)> = fs::read_dir(w.favorites_dir())
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.file_name().into_string().unwrap(),
                    fs::read(e.path()).unwrap(),
                )
            })
            .collect();
        files.sort();
        files
    };
    let before = originals(&w);

    let mut seen = HashSet::new();
    for _ in 0..3 {
        let snap = w.run(Command::Next(None));
        assert_eq!(snap.error, None);
        let current = w.state().current.unwrap();
        assert_eq!(
            image::image_dimensions(&current.photos[0].file).unwrap(),
            (100, 100)
        );
        seen.insert(snap.current[0].id.clone());
    }

    // A shuffle bag: three rotations show all three favorites.
    assert_eq!(seen.len(), 3);
    assert_eq!(w.applied().len(), 3);
    let view = &w.svc.snapshot().current[0];
    assert_eq!(view.source, "Favorites");
    assert!(view.preview_file.is_some());
    assert_eq!(originals(&w), before, "the originals are untouched");
    let snap = w.run(Command::Favorite(Some(0)));
    assert_eq!(snap.notice.as_deref(), Some("Already in your favorites"));
    assert!(w.api.requests().is_empty());
}

fn delete_favorites(w: &World) {
    for file in fs::read_dir(w.favorites_dir()).unwrap() {
        fs::remove_file(file.unwrap().path()).unwrap();
    }
}

/// Thirty favorites, all queued, with one shown and one prefetched.
fn thirty_favorites() -> World {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 160, 90)]);
    let old: Vec<String> = (0..30).map(|i| format!("old{i}.png")).collect();
    w.add_favorites(&old.iter().map(String::as_str).collect::<Vec<_>>());
    w.run(Command::Next(None));
    w
}

/// #115: a deleted file isn't a failed try, and the folder is listed again.
#[test]
fn many_deleted_favorites_do_not_stop_rotation() {
    let mut w = thirty_favorites();
    delete_favorites(&w);
    w.add_favorites(&["new1.png", "new2.png", "new3.png"]);
    w.run(Command::Next(None)); // the prefetched one, already in the cache
    let mut seen = HashSet::new();
    for _ in 0..3 {
        let snap = w.run(Command::Next(None));
        assert_eq!(snap.error, None);
        let id = snap.current[0].id.clone();
        assert!(id.starts_with("fav-new"), "{id}");
        seen.insert(id);
    }
    assert_eq!(seen.len(), 3, "each new favorite once");
}

/// One file gone is reason enough to look: the user is changing the folder.
#[test]
fn a_renamed_favorite_is_found_under_its_new_name() {
    let mut w = thirty_favorites();
    let state = w.state();
    let (shown, next) = current_and_next(&w);
    let renamed = state.queue[&SourceId::Favorites]
        .iter()
        .find(|c| c.id != shown && c.id != next)
        .unwrap();
    let name = renamed.id.strip_prefix("fav-").unwrap();
    fs::rename(
        w.favorites_dir().join(name),
        w.favorites_dir().join("renamed.png"),
    )
    .unwrap();
    w.run(Command::Next(None));
    let queue = &w.state().queue[&SourceId::Favorites];
    let queued = |id: &str| queue.iter().filter(|c| c.id == id).count();
    let next = current_and_next(&w).1;
    assert_eq!(queued(&renamed.id), 0);
    assert_eq!(
        queued("fav-renamed.png") + usize::from(next == "fav-renamed.png"),
        1
    );
}

#[test]
fn an_emptied_favorites_folder_says_so() {
    let mut w = thirty_favorites();
    delete_favorites(&w);
    w.run(Command::Next(None)); // the prefetched one, already in the cache
    let snap = w.run(Command::Next(None));
    assert_eq!(
        snap.error.as_deref(),
        Some("the favorites folder is empty: save some favorites first")
    );
}

/// A file that is there but can't be read is a failed try as before, so a
/// folder full of them ends in an error and not in a loop.
#[test]
fn unreadable_favorites_still_count_as_failed_tries() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 160, 90)]);
    let names: Vec<String> = (0..8).map(|i| format!("cut{i}.png")).collect();
    w.add_favorites(&names.iter().map(String::as_str).collect::<Vec<_>>());
    for name in &names {
        let file = w.favorites_dir().join(name);
        let whole = fs::read(&file).unwrap();
        // The header, with the size, is intact; the picture isn't.
        fs::write(&file, &whole[..60]).unwrap();
    }
    let snap = w.run(Command::Next(None));
    assert!(snap.error.is_some());
    assert_eq!(log_text(&w.paths).matches("skipped fav-cut").count(), 3);
}

#[test]
fn a_hidden_favorite_stays_hidden_when_the_folder_is_listed_again() {
    let mut w = thirty_favorites();
    let (hidden, _) = hide(&mut w, 0);
    let keep = hidden.strip_prefix("fav-").unwrap().to_string();
    let file = w.favorites_dir().join(&keep);
    let photo = fs::read(&file).unwrap();
    delete_favorites(&w);
    fs::write(&file, photo).unwrap();
    w.add_favorites(&["new1.png", "new2.png"]);
    w.run(Command::Next(None)); // the prefetched one, already in the cache
    for _ in 0..5 {
        let snap = w.run(Command::Next(None));
        assert_eq!(snap.error, None);
        assert!(snap.current[0].id.starts_with("fav-new"));
        assert!(!chosen(&w).contains(&hidden));
    }
}

#[test]
fn wallhaven_and_photos_of_the_day_are_cropped_to_the_display() {
    let mut w = World::new(config(&[SourceId::Wallhaven]), vec![screen("1", 160, 90)]);

    let snap = w.run(Command::Next(None));

    assert_eq!(snap.error, None);
    assert_eq!(snap.current[0].source, "Wallhaven");
    let search = w.api.to(Route::WallhavenSearch);
    assert_eq!(search[0].param("atleast"), Some("160x90"));
    assert_eq!(search[0].header("Authorization"), None, "no key needed");
    let current = w.state().current.unwrap();
    assert_eq!(
        image::image_dimensions(&current.photos[0].file).unwrap(),
        (160, 90),
        "the full image is cropped here"
    );

    w.configure(|c| c.sources = vec![SourceId::Daily]);
    let snap = w.run(Command::Next(None));

    assert_eq!(snap.error, None);
    let source = snap.current[0].source.as_str();
    assert!(["Bing", "Wikimedia Commons"].contains(&source), "{source}");
    assert_eq!(w.api.to(Route::Bing).len(), 1);
    // Five days of Wikimedia history, one request each.
    assert_eq!(w.api.to(Route::Wikimedia).len(), 5);
    let current = w.state().current.unwrap();
    assert_eq!(
        image::image_dimensions(&current.photos[0].file).unwrap(),
        (160, 90)
    );
}

#[test]
fn unsplash_errors_say_what_went_wrong() {
    for (status, collections, says) in [
        (
            404,
            vec!["123".to_string()],
            "Unsplash couldn't find that collection",
        ),
        (401, Vec::new(), "Unsplash rejected the key"),
        (500, Vec::new(), "Unsplash returned HTTP 500"),
    ] {
        let mut w = World::new(
            Config {
                collections,
                ..config(&[SourceId::Unsplash])
            },
            vec![screen("1", 160, 90)],
        );
        w.api.status(Route::UnsplashTopic, status);
        w.api.status(Route::UnsplashRandom, status);

        let snap = w.run(Command::Next(None));

        let error = snap.error.unwrap();
        assert!(error.contains(says), "{status}: {error}");
        assert!(w.applied().is_empty());
    }
}

#[test]
fn errors_and_logs_never_show_the_configured_keys() {
    // Fake keys without any credential marker (`client_id=` ...), quoted
    // back by a reply the parser rejects.
    let (unsplash_key, pexels_key) = ("FAKE-unsplash-key-0000", "FAKE-pexels-key-1111");
    let mut w = World::new(
        Config {
            access_key: unsplash_key.into(),
            pexels_key: pexels_key.into(),
            ..config(&[SourceId::Unsplash, SourceId::Pexels])
        },
        vec![screen("1", 160, 90)],
    );
    w.api.reply(
        Route::UnsplashRandom,
        &format!(r#"[{{"width":"{unsplash_key}"}}]"#),
    );
    for route in [Route::PexelsSearch, Route::PexelsCurated] {
        w.api.reply(
            route,
            &format!(r#"{{"photos":[{{"width":"{pexels_key}"}}]}}"#),
        );
    }

    let snap = w.run(Command::Next(None));

    let error = snap.error.expect("no source could give a photo");
    let log = fs::read_to_string(&w.paths.log_file).unwrap();
    // Both parser errors reached the log, so there was something to leak.
    assert!(
        log.contains("Unsplash sent a reply this app could not read"),
        "{log}"
    );
    assert!(
        log.contains("Pexels sent a reply this app could not read"),
        "{log}"
    );
    for key in [unsplash_key, pexels_key] {
        assert!(!error.contains(key), "a key leaked into the error: {error}");
        assert!(!log.contains(key), "a key leaked into the log: {log}");
    }
}

#[test]
fn own_photos_in_favorites_get_no_unsplash_link() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 160, 90)]);
    w.add_favorites(&["Paris - Eiffel tower.png"]);
    let snap = w.run(Command::Next(None));
    let p = &snap.current[0];
    assert!(
        !p.photo_url.starts_with("https://unsplash.com/"),
        "{}",
        p.photo_url
    );
}

#[test]
fn pause_handled_after_a_settings_save_keeps_the_saved_settings() {
    let mut w = World::new(config(&[SourceId::Unsplash]), vec![screen("1", 160, 90)]);
    // save_settings on the UI thread: read, change and write the file, then queue Reload.
    let mut saved = Config::load_or_create(&w.paths.config_file).unwrap();
    saved.query = "mountains".into();
    saved.pexels_key = "new-pexels-key".into();
    saved.sources = vec![SourceId::Unsplash, SourceId::Pexels];
    saved.save(&w.paths.config_file).unwrap();
    // The tray's Pause was queued before that Reload.
    w.run(Command::SetPaused(true));
    let snap = w.run(Command::Reload);
    let on_disk = Config::load_or_create(&w.paths.config_file).unwrap();
    assert_eq!(
        on_disk.query, "mountains",
        "settings the user saved are gone"
    );
    assert!(on_disk.paused);
    assert!(snap.has_pexels_key);
}

#[test]
fn pause_handled_after_a_settings_reload_keeps_the_saved_settings() {
    // No Pexels key at first, so the snapshot only has one if the save is kept.
    let start = Config {
        pexels_key: String::new(),
        ..config(&[SourceId::Unsplash])
    };
    let mut w = World::new(start, vec![screen("1", 160, 90)]);
    let mut saved = Config::load_or_create(&w.paths.config_file).unwrap();
    saved.query = "mountains".into();
    saved.pexels_key = "new-pexels-key".into();
    saved.sources = vec![SourceId::Unsplash, SourceId::Pexels];
    saved.save(&w.paths.config_file).unwrap();

    w.run(Command::Reload);
    let snap = w.run(Command::SetPaused(true));

    let on_disk = Config::load_or_create(&w.paths.config_file).unwrap();
    assert_eq!(on_disk.query, "mountains");
    assert_eq!(on_disk.pexels_key, "new-pexels-key");
    assert_eq!(on_disk.sources, [SourceId::Unsplash, SourceId::Pexels]);
    assert!(on_disk.paused);
    assert!(snap.settings.paused);
    assert_eq!(snap.settings.query, "mountains");
    assert!(snap.has_pexels_key);
    assert_eq!(
        snap.settings.sources,
        [SourceId::Unsplash, SourceId::Pexels]
    );
    assert_eq!(snap.next_rotation_at, None, "paused: nothing is scheduled");
}

#[test]
fn pause_and_resume_persist_and_show_in_the_snapshot() {
    let mut w = World::new(config(&[SourceId::Unsplash]), vec![screen("1", 160, 90)]);

    let snap = w.run(Command::SetPaused(true));
    assert!(
        snap.settings.paused,
        "the tray checkbox follows the snapshot"
    );
    assert!(Config::load_or_create(&w.paths.config_file).unwrap().paused);
    assert_eq!(snap.next_rotation_at, None);

    let snap = w.run(Command::SetPaused(false));
    assert!(!snap.settings.paused);
    assert!(!Config::load_or_create(&w.paths.config_file).unwrap().paused);
    assert!(snap.next_rotation_at.is_some());
}

/// Every command, for the test below. A new variant makes the match fail to
/// compile, which points whoever adds it here; add it to `all` too. `shown`
/// is the ID of the photo on screen.
fn every_command(shown: &str) -> Vec<Command> {
    let all = vec![
        Command::Tick,
        Command::Next(None),
        Command::Next(Some(0)),
        Command::Favorite(None),
        Command::Favorite(Some(0)),
        Command::Hide {
            index: 0,
            id: shown.into(),
        },
        Command::UndoHide { id: shown.into() },
        Command::ClearHidden,
        Command::Reload,
        Command::SetPaused(true),
        Command::SetPaused(false),
        Command::Shutdown,
    ];
    for command in &all {
        match command {
            Command::Next(_)
            | Command::Favorite(_)
            | Command::Hide { .. }
            | Command::UndoHide { .. }
            | Command::ClearHidden
            | Command::Reload
            | Command::SetPaused(_)
            | Command::Tick
            | Command::Shutdown => {}
        }
    }
    all
}

/// Class-level check for #60: the settings screen writes `config.toml` from
/// another thread, so no worker command may write its own (possibly stale)
/// copy of the config over the file. Whatever the command, a setting saved
/// just before it is handled is still on disk afterwards.
#[test]
fn no_command_overwrites_settings_saved_while_it_was_queued() {
    for i in 0..every_command("").len() {
        let mut w = World::new(config(&[SourceId::Unsplash]), vec![screen("1", 160, 90)]);
        // A photo on screen, so Favorite, Hide and per-display Next have work
        // to do.
        let shown = w.run(Command::Next(None)).current[0].id.clone();
        let command = every_command(&shown).swap_remove(i);

        let mut saved = Config::load_or_create(&w.paths.config_file).unwrap();
        saved.query = "saved while queued".into();
        saved.pexels_key = "saved-pexels-key".into();
        saved.interval_minutes = 7;
        saved.save(&w.paths.config_file).unwrap();

        w.run(command.clone());

        let on_disk = Config::load_or_create(&w.paths.config_file).unwrap();
        assert_eq!(on_disk.query, "saved while queued", "{command:?}");
        assert_eq!(on_disk.pexels_key, "saved-pexels-key", "{command:?}");
        assert_eq!(on_disk.interval_minutes, 7, "{command:?}");
    }
}

/// What `save_settings` (app/src/commands.rs) does on the Tauri command
/// thread when the user presses Save.
fn save_settings(path: &Path, settings: &Settings) {
    Config::update(path, |config| settings.apply_to(config, None, None)).unwrap();
}

/// #92: Save runs on the Tauri command thread while the worker handles the
/// tray's Pause, so the two can overlap, not just queue (#60). The form has
/// Pause rotation ticked too, so either order ends paused; what must
/// survive is the rest of the Save, which a Pause that read the file first
/// would write back over. Bounded rounds, no spinning.
#[test]
fn a_save_and_a_pause_that_overlap_keep_both_changes() {
    let mut w = World::new(config(&[SourceId::Unsplash]), vec![screen("1", 160, 90)]);
    let path = w.paths.config_file.clone();
    for round in 0..200 {
        let mut start = Config::load_or_create(&path).unwrap();
        start.paused = false;
        start.save(&path).unwrap();
        w.run(Command::Reload);

        // Not a source setting, so the Reload above has no photos to refetch.
        let interval = 1000 + round;
        let settings = Settings {
            interval_minutes: interval,
            paused: true,
            ..Settings::from_config(&start)
        };
        let barrier = Arc::new(Barrier::new(2));
        let saver = {
            let (barrier, path) = (barrier.clone(), path.clone());
            thread::spawn(move || {
                barrier.wait();
                save_settings(&path, &settings);
            })
        };
        barrier.wait();
        w.svc.handle(Command::SetPaused(true));
        saver.join().unwrap();

        let on_disk = Config::load_or_create(&path).unwrap();
        assert_eq!(
            on_disk.interval_minutes, interval,
            "round {round}: the Save was lost"
        );
        assert!(on_disk.paused, "round {round}: the Pause was lost");
    }
}

fn noise(path: &std::path::Path, w: u32, h: u32, seed: u32) {
    let mut x = seed | 1;
    image::RgbImage::from_fn(w, h, |_, _| {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        image::Rgb([x as u8, (x >> 8) as u8, (x >> 16) as u8])
    })
    .save(path)
    .unwrap();
}

#[test]
fn a_cap_smaller_than_two_sets_does_not_refetch_every_tick() {
    let (wp, hp) = (3400, 2300); // ~13 MB per JPEG at q90, so 2 sets > 20 MB
    let mut w = World::new(
        Config {
            cache_cap_mb: 20,
            ..config(&[SourceId::Favorites])
        },
        vec![screen("1", wp, hp)],
    );
    let dir = w.favorites_dir();
    fs::create_dir_all(&dir).unwrap();
    for i in 0..4 {
        noise(&dir.join(format!("n{i}.png")), wp, hp, 7 + i);
    }
    w.run(Command::Next(None));
    let log = w.paths.log_file.clone();
    let drops = || {
        fs::read_to_string(&log)
            .unwrap()
            .matches("cleanup removed")
            .count()
    };
    let before = drops();
    for _ in 0..3 {
        w.run(Command::Tick);
    }
    assert_eq!(
        drops() - before,
        0,
        "each tick prefetched a set and deleted it again"
    );
}

/// 11 MB per photo: one set fits under a 20 MB cap, two don't.
const HEAVY: usize = 11 * 1024 * 1024;

/// #118: when a source has a single photo, the prefetched photo is the one on
/// screen. It is one file, so it counts once and there is nothing to delete.
#[test]
fn cleanup_never_deletes_a_current_file_the_prefetch_shares() {
    let mut w = World::new(
        Config {
            cache_cap_mb: 20,
            ..config(&[SourceId::Pexels])
        },
        vec![screen("1", 160, 90)],
    );
    w.api.pad_images(HEAVY);
    w.run(Command::Next(None));
    let state = w.state();
    let current = state.current.unwrap();
    assert!(
        current.photos[0].file.exists(),
        "cleanup deleted the photo on screen"
    );
    assert_eq!(state.next, Some(current));
    assert!(!log_text(&w.paths).contains("cleanup removed"));
}

#[test]
fn a_cap_smaller_than_two_sets_fetches_on_demand_until_it_is_raised() {
    let mut w = World::new(
        Config {
            cache_cap_mb: 20,
            ..config(&[SourceId::Unsplash])
        },
        vec![screen("1", 160, 90)],
    );
    w.api.pad_images(HEAVY);
    let downloads = |w: &World| w.api.to(Route::Image).len();

    let first = w.run(Command::Next(None));
    assert_eq!(first.error, None);
    assert!(w.state().next.is_none(), "the prefetch is over the cap");
    let after_next = downloads(&w);
    for _ in 0..3 {
        w.run(Command::Tick);
    }
    assert_eq!(downloads(&w), after_next, "ticks download nothing");

    // Next still works, fetching on demand, and keeps the shown photo.
    let second = w.run(Command::Next(None));
    assert_eq!(second.error, None);
    assert_ne!(second.current[0].id, first.current[0].id);
    assert_eq!(downloads(&w), after_next + 1, "only the shown photo");
    let current = w.state().current.unwrap();
    assert!(current.on_disk(), "the current photo is never deleted");
    assert_eq!(w.cached_files(), vec![current.photos[0].file.clone()]);
    w.run(Command::Tick);
    assert_eq!(downloads(&w), after_next + 1);

    // Raising the cap in Settings lets the next tick prefetch again.
    w.configure(|c| c.cache_cap_mb = 200);
    assert_eq!(downloads(&w), after_next + 2);
    assert!(w.state().next.is_some_and(|s| s.on_disk()));
    w.run(Command::Tick);
    assert_eq!(downloads(&w), after_next + 2);
}

/// The class behind issue #58: whatever the cap, the photo sizes and the
/// display layout, a tick with no rotation due settles. Once a rotation
/// has run, further ticks neither download nor delete anything.
#[test]
fn ticks_between_rotations_never_download_or_delete() {
    let one = vec![screen("1", 160, 90)];
    let two = vec![screen("1", 160, 90), {
        let mut s = screen("2", 160, 90);
        s.x = 160;
        s
    }];
    let cases = [20, 30, 200]
        .into_iter()
        .flat_map(|cap_mb| [(cap_mb, 0), (cap_mb, HEAVY)]);
    for (cap_mb, padding) in cases {
        for (screens, per_display) in [(&one, false), (&two, false), (&two, true)] {
            let case = format!(
                "cap {cap_mb} MB, {} KB photos, {} displays, per display {per_display}",
                padding / 1024,
                screens.len()
            );
            let mut w = World::new(
                Config {
                    cache_cap_mb: cap_mb,
                    per_display,
                    ..config(&[SourceId::Unsplash])
                },
                screens.clone(),
            );
            w.api.pad_images(padding);
            let snap = w.run(Command::Next(None));
            assert_eq!(snap.error, None, "{case}");
            let log_file = w.paths.log_file.clone();
            let log = || fs::read_to_string(&log_file).unwrap();

            let (downloads, logged) = (w.api.to(Route::Image).len(), log().len());
            for _ in 0..3 {
                w.run(Command::Tick);
            }
            assert_eq!(w.api.to(Route::Image).len(), downloads, "{case}");
            let since = &log()[logged..];
            assert!(!since.contains("cleanup removed"), "{case}: {since}");
        }
    }
}

#[test]
fn a_display_change_before_the_next_tick_resumes_prefetching() {
    let mut w = World::new(
        Config {
            cache_cap_mb: 40,
            per_display: true,
            ..config(&[SourceId::Unsplash])
        },
        vec![screen("1", 160, 90), {
            let mut s = screen("2", 160, 90);
            s.x = 160;
            s
        }],
    );
    w.api.pad_images(HEAVY);
    // Two 22 MB sets don't fit under 40 MB, so prefetching pauses.
    w.run(Command::Next(None));
    assert!(w.state().next.is_none());

    // Unplug a display and press Next before any tick notices: two 11 MB
    // sets fit now.
    w.screens.lock().unwrap().truncate(1);
    let snap = w.run(Command::Next(None));
    assert_eq!(snap.error, None);
    assert!(
        w.state().next.is_some_and(|s| s.on_disk()),
        "prefetching resumes for the new layout"
    );

    // Plug it back in: the 11 MB current photo and a 22 MB prefetch fit,
    // so the old pause must not come back with the old layout.
    w.screens.lock().unwrap().push({
        let mut s = screen("2", 160, 90);
        s.x = 160;
        s
    });
    w.run(Command::Tick);
    let next = w
        .state()
        .next
        .expect("a set is prefetched for both displays");
    assert_eq!(next.photos.len(), 2);
    assert!(next.on_disk());
}

/// Whether `file` is mostly red, not mostly blue. JPEG shifts the exact values.
fn is_red(file: &Path) -> bool {
    let image = image::open(file).unwrap().to_rgb8();
    let [r, _, b] = image.get_pixel(0, 0).0;
    r > b
}

/// Two displays of one size, each with its own favorite.
fn two_displays_of_favorites(names: [&str; 2]) -> World {
    let mut s2 = screen("2", 160, 90);
    s2.x = 160;
    let w = World::new(
        Config {
            per_display: true,
            ..config(&[SourceId::Favorites])
        },
        vec![screen("1", 160, 90), s2],
    );
    let dir = w.favorites_dir();
    fs::create_dir_all(&dir).unwrap();
    RgbImage::from_pixel(300, 200, Rgb([250, 0, 0]))
        .save(dir.join(names[0]))
        .unwrap();
    RgbImage::from_pixel(300, 200, Rgb([0, 0, 250]))
        .save(dir.join(names[1]))
        .unwrap();
    w
}

#[test]
fn favorites_with_similar_names_get_their_own_cache_files() {
    let mut w = two_displays_of_favorites(["trip (1).png", "trip [1].png"]);
    w.run(Command::Next(None));
    let state = w.state();
    let cur = state.current.unwrap();
    assert_ne!(
        cur.photos[0].file, cur.photos[1].file,
        "two photos, one file"
    );
    for photo in &cur.photos {
        let red = photo.id.contains("(1)");
        assert_eq!(
            is_red(&photo.file),
            red,
            "{} has the wrong pixels",
            photo.id
        );
    }
    // Still only what's on screen and what's next, stitched or not.
    let mut kept: Vec<_> = [&cur]
        .into_iter()
        .chain(&state.next)
        .flat_map(|s| s.files())
        .map(Path::to_path_buf)
        .collect();
    kept.sort();
    kept.dedup();
    assert_eq!(w.cached_files(), kept);
}

#[test]
fn favorites_differing_only_by_extension_are_two_candidates() {
    let mut w = two_displays_of_favorites(["sunset.jpg", "sunset.png"]);
    w.run(Command::Next(None));
    let cur = w.state().current.unwrap();
    let mut ids: Vec<&str> = cur.photos.iter().map(|p| p.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["fav-sunset.jpg", "fav-sunset.png"]);
    assert_ne!(cur.photos[0].file, cur.photos[1].file);
    for photo in &cur.photos {
        assert_eq!(
            is_red(&photo.file),
            photo.id.ends_with(".jpg"),
            "{}",
            photo.id
        );
    }
}

/// Config files only a hand edit can produce: each with what the log must
/// say about it.
const BROKEN_CONFIGS: [(&str, &[u8], &str); 3] = [
    (
        "invalid TOML",
        b"query = \"mountains\"\ninterval_minutes = = 5\n",
        "line 2",
    ),
    (
        "a wrong-typed value",
        b"query = \"mountains\"\ninterval_minutes = 1.5\n",
        "expected u64",
    ),
    (
        "not UTF-8, as Notepad's UTF-16 is",
        b"\xff\xfeq\x00u\x00e\x00r\x00y\x00",
        "UTF-8",
    ),
];

fn log_text(paths: &Paths) -> String {
    fs::read_to_string(&paths.log_file).unwrap_or_default()
}

#[test]
fn service_new_starts_on_defaults_with_a_broken_config() {
    for (what, bytes, problem) in BROKEN_CONFIGS {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        fs::create_dir_all(paths.config_file.parent().unwrap()).unwrap();
        fs::write(&paths.config_file, bytes).unwrap();
        let hooks = Hooks {
            apply: Box::new(|_| Ok(())),
            displays: Box::new(Vec::new),
            notify: Box::new(|_| {}),
        };

        let service = Service::new(paths.clone(), hooks)
            .unwrap_or_else(|e| panic!("{what} stopped the service: {e:#}"));

        let settings = service.snapshot().settings;
        let defaults = Config::default();
        assert_eq!(
            settings.interval_minutes, defaults.interval_minutes,
            "{what}"
        );
        assert_eq!(settings.cache_cap_mb, defaults.cache_cap_mb, "{what}");
        assert_eq!(settings.query, defaults.query, "{what}");
        let log = log_text(&paths);
        assert!(
            log.contains(&paths.config_file.display().to_string()) && log.contains(problem),
            "{what}: {log}"
        );
        assert_eq!(fs::read(&paths.config_file).unwrap(), bytes, "{what}");
    }
}

#[test]
fn a_broken_config_stays_byte_for_byte_while_the_worker_runs() {
    for (what, bytes, _) in BROKEN_CONFIGS {
        let mut w = World::with_config_file(bytes, vec![screen("a", 320, 200)]);
        w.run(Command::Tick);
        // Pause and Save re-read the file to change one setting; neither may
        // write defaults over it.
        let snap = w.run(Command::SetPaused(true));
        assert!(snap.error.is_some(), "{what}");
        assert!(!snap.settings.paused, "{what}");
        let snap = w.run(Command::Reload);
        assert!(snap.error.is_some(), "{what}");
        assert_eq!(fs::read(&w.paths.config_file).unwrap(), bytes, "{what}");
    }
}

#[test]
fn fixing_a_broken_config_takes_effect_on_reload() {
    let (_, bytes, _) = BROKEN_CONFIGS[0];
    let mut w = World::with_config_file(bytes, vec![screen("a", 320, 200)]);
    assert_eq!(w.run(Command::Tick).settings.query, "");

    fs::write(&w.paths.config_file, "query = \"mountains\"\n").unwrap();

    let snap = w.run(Command::Reload);
    assert_eq!(snap.settings.query, "mountains");
    assert_eq!(snap.error, None);
}

#[test]
fn a_saved_key_on_a_broken_line_stays_out_of_the_log() {
    // The parser's own error text quotes the line it stopped on.
    let secret = "my-unquoted-key";
    let file = format!("access_key = {secret}\n");
    let mut w = World::with_config_file(file.as_bytes(), vec![screen("a", 320, 200)]);

    let snap = w.run(Command::Reload);

    let log = log_text(&w.paths);
    assert!(log.contains("config.toml"), "{log}");
    assert!(!log.contains(secret), "{log}");
    assert!(!snap.error.unwrap().contains(secret));
}

/// The settings are for the current user only from the first start on, also
/// when nobody saves them, and also when they can't be parsed.
#[cfg(unix)]
#[test]
fn starting_limits_an_existing_config_to_the_current_user() {
    use std::os::unix::fs::PermissionsExt;

    let valid = &b"query = \"mountains\" # mine\n"[..];
    for (bytes, before, after) in [
        (valid, 0o644, 0o600),
        (valid, 0o640, 0o600),
        (valid, 0o604, 0o600),
        // Nobody else can read these, but others can write to them.
        (valid, 0o620, 0o600),
        (valid, 0o602, 0o600),
        (BROKEN_CONFIGS[0].1, 0o644, 0o600),
        // These are for the current user already, so they stay as they are.
        (valid, 0o600, 0o600),
        (valid, 0o400, 0o400),
    ] {
        let w = World::with_config_file(bytes, vec![]);
        let file = w.paths.config_file.clone();
        fs::set_permissions(&file, fs::Permissions::from_mode(before)).unwrap();
        let written = fs::metadata(&file).unwrap().modified().unwrap();

        let w = w.restart();

        let now = fs::metadata(&file).unwrap();
        let mode = now.permissions().mode() & 0o777;
        assert_eq!(format!("{mode:o}"), format!("{after:o}"), "was {before:o}");
        assert_eq!(now.modified().unwrap(), written);
        assert_eq!(fs::read(&file).unwrap(), bytes);
        assert!(!log_text(&w.paths).contains("current user"));
    }
}

/// A link can lead to a file that isn't the app's to change.
#[cfg(unix)]
#[test]
fn starting_leaves_a_config_behind_a_link_as_it_is() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let mut w = World::with_config_file(b"", vec![]);
    let file = w.paths.config_file.clone();
    let target = file.with_file_name("elsewhere.toml");
    fs::write(&target, "query = \"mountains\"\n").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
    fs::remove_file(&file).unwrap();
    symlink(&target, &file).unwrap();

    w = w.restart();

    assert_eq!(w.svc.snapshot().settings.query, "mountains");
    assert!(file.is_symlink());
    let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(format!("{mode:o}"), "644");
}

/// Linux never lets anybody change the mode of this file, so it stands in
/// for a config on a disk that refuses.
#[cfg(target_os = "linux")]
#[test]
fn a_config_whose_mode_cannot_change_is_logged_and_the_worker_starts() {
    let mut w = World::with_config_file(b"", vec![]);
    w.paths.config_file = "/proc/self/status".into();

    let w = w.restart();

    let log = log_text(&w.paths);
    let line = log
        .lines()
        .find(|l| l.contains("current user"))
        .unwrap_or_else(|| panic!("not logged: {log}"));
    assert!(line.contains("not permitted"), "{line}");
    assert!(!line.contains("/proc"), "{line}");
}

#[test]
fn only_a_saved_config_decides_the_login_item() {
    // Defaults say true, so a fallback that passed them on would turn the
    // login item back on for someone who turned it off.
    let (_, bytes, _) = BROKEN_CONFIGS[0];
    let mut w = World::with_config_file(bytes, vec![screen("a", 320, 200)]);
    assert!(w.run(Command::Tick).settings.start_at_login);
    assert_eq!(w.svc.saved_start_at_login(), None);

    // A failed reload leaves it on the defaults.
    w.run(Command::Reload);
    assert_eq!(w.svc.saved_start_at_login(), None);

    fs::write(&w.paths.config_file, "start_at_login = false\n").unwrap();
    w.run(Command::Reload);
    assert_eq!(w.svc.saved_start_at_login(), Some(false));

    let w = World::with_config_file(b"start_at_login = false\n", vec![]);
    assert_eq!(w.svc.saved_start_at_login(), Some(false));
}

/// No source can fetch: no key, and only Unsplash ticked.
fn no_fetching() -> Config {
    Config {
        access_key: String::new(),
        sources: vec![SourceId::Unsplash],
        ..Config::default()
    }
}

fn names(files: &[std::path::PathBuf]) -> Vec<String> {
    files
        .iter()
        .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn an_unparseable_state_file_keeps_the_cache_at_startup() {
    // The desktop may still point at one of these; with the state lost,
    // nothing says which, so none is deleted.
    let w = World::with_state_file(
        no_fetching(),
        |_| b"{not json".to_vec(),
        &["shown.jpg", "older.jpg"],
        vec![screen("1", 160, 90)],
    );

    let (files, applied) = w.start_up();

    assert_eq!(names(&files), ["older.jpg", "shown.jpg"]);
    assert!(applied.is_empty());
}

#[test]
fn an_unparseable_state_file_also_keeps_the_cache_through_a_reload() {
    let mut w = World::with_state_file(
        no_fetching(),
        |_| b"{not json".to_vec(),
        &["shown.jpg"],
        vec![screen("1", 160, 90)],
    );

    w.configure(|c| c.cache_cap_mb = 30);

    assert_eq!(names(&w.cached_files()), ["shown.jpg"]);
}

#[test]
fn an_unparseable_state_file_keeps_the_cache_after_a_save_and_a_restart() {
    // Saving Settings writes a valid state.json before any new photo is on
    // screen; the next start must still keep the cache.
    let mut w = World::with_state_file(
        no_fetching(),
        |_| b"{not json".to_vec(),
        &["shown.jpg"],
        vec![screen("1", 160, 90)],
    );
    w.configure(|c| c.cache_cap_mb = 30);

    let (files, _) = w.restart().start_up();

    assert_eq!(names(&files), ["shown.jpg"]);
}

#[test]
fn an_unparseable_state_file_cleans_up_once_a_new_photo_is_on_screen() {
    let w = World::with_state_file(
        config(&[SourceId::Unsplash]),
        |_| b"{not json".to_vec(),
        &["shown.jpg"],
        vec![screen("1", 160, 90)],
    );

    let (files, applied) = w.start_up();

    assert_eq!(
        applied.len(),
        1,
        "startup rotates: there's no current photo"
    );
    let Layout::Same(file) = &applied[0] else {
        panic!("one photo for one display, got {applied:?}");
    };
    assert!(files.contains(file));
    assert!(
        !names(&files).contains(&"shown.jpg".to_string()),
        "{files:?}"
    );
}

#[test]
fn a_valid_state_file_cleans_up_stale_images_at_startup() {
    let w = World::with_state_file(
        no_fetching(),
        |paths| {
            serde_json::to_vec(&serde_json::json!({
                "current": {
                    "id": "cur", "file": paths.images_dir.join("cur.jpg"),
                    "author": "Ann", "author_url": "", "photo_url": "",
                    "preview_url": "", "location": null, "description": null,
                    "download_location": "", "color": null,
                },
            }))
            .unwrap()
        },
        &["cur.jpg", "stale.jpg"],
        vec![screen("1", 160, 90)],
    );

    let (files, applied) = w.start_up();

    assert_eq!(names(&files), ["cur.jpg"]);
    // The file doesn't say which displays it was placed for (#111).
    assert_eq!(applied, [Layout::Same(files[0].clone())]);
}

/// A Retina panel (scale 2), an external monitor (scale 1) and a rotated
/// portrait one, as macOS and Windows list them: each in its own physical
/// pixels. Sizes are a tenth of 3024x1964, 2560x1440 and 1440x2560 to keep
/// the test light; positions are in the logical layout.
fn mixed_layout() -> Vec<Display> {
    let at = |x: i32, scale: f64, s: Display| Display { x, scale, ..s };
    vec![
        at(0, 2.0, screen("retina", 302, 196)),
        at(151, 1.0, screen("external", 256, 144)),
        at(407, 1.0, screen("portrait", 144, 256)),
    ]
}

#[test]
fn each_display_gets_a_photo_fetched_and_cropped_at_its_own_size() {
    let screens = mixed_layout();
    let mut w = World::new(
        Config {
            per_display: true,
            ..config(&[SourceId::Favorites])
        },
        screens.clone(),
    );
    w.add_favorites(&["a.png", "b.png", "c.png", "d.png", "e.png", "f.png"]);
    let snap = w.run(Command::Next(None));
    assert_eq!(snap.error, None);

    for set in [w.state().current.unwrap(), w.state().next.unwrap()] {
        assert_eq!(set.photos.len(), screens.len());
        for (photo, screen) in set.photos.iter().zip(&screens) {
            let display = photo.display.as_ref().expect("a photo per display");
            assert_eq!(display.id, screen.id, "photos follow the display order");
            assert_eq!(
                image::image_dimensions(&photo.file).unwrap(),
                (screen.width, screen.height),
                "{}'s photo is cropped to its own size, not another display's",
                screen.id
            );
        }
        let ids: HashSet<_> = set.photos.iter().map(|p| &p.id).collect();
        assert_eq!(
            ids.len(),
            screens.len(),
            "a different photo on each display"
        );
        assert_eq!(set.photos[0].display.as_ref().unwrap().scale, 2.0);
        // GNOME stitches them on a canvas at the sharpest scale: the
        // logical layout is 551x128, so twice that.
        if cfg!(target_os = "linux") {
            let spanned = set.spanned.as_ref().expect("GNOME gets one stitched image");
            assert_eq!(image::image_dimensions(spanned).unwrap(), (1102, 512));
        }
    }
    let log = log_text(&w.paths);
    assert!(
        log.contains("displays: Screen retina: 302x196 pixels, scale 2; "),
        "the log lists each display's size and scale: {log}"
    );
}

#[test]
fn a_resolution_or_scale_change_re_sizes_the_next_rotation() {
    let mut w = World::new(
        Config {
            per_display: true,
            ..config(&[SourceId::Favorites])
        },
        mixed_layout(),
    );
    w.add_favorites(&["a.png", "b.png", "c.png", "d.png", "e.png", "f.png"]);
    assert_eq!(w.run(Command::Next(None)).error, None);
    assert!(
        w.state().next.is_some(),
        "a set is prefetched for this layout"
    );

    // The panel switches to "More Space" (more pixels, same scale) and the
    // external monitor to 150 % (same pixels, new scale).
    let changed = {
        let mut screens = mixed_layout();
        screens[0].width = 346;
        screens[0].height = 223;
        screens[1].scale = 1.5;
        screens
    };
    *w.screens.lock().unwrap() = changed.clone();
    w.run(Command::Tick);
    let next = w.state().next.expect("a set prefetched for the new layout");
    let displays: Vec<_> = next
        .photos
        .iter()
        .map(|p| p.display.clone().unwrap())
        .collect();
    assert_eq!(
        displays, changed,
        "the prefetched set follows the new layout"
    );

    assert_eq!(w.run(Command::Next(None)).error, None);
    let current = w.state().current.unwrap();
    for (photo, screen) in current.photos.iter().zip(&changed) {
        assert_eq!(
            image::image_dimensions(&photo.file).unwrap(),
            (screen.width, screen.height),
            "{} after the change",
            screen.id
        );
        assert_eq!(photo.display.as_ref(), Some(screen));
    }
    assert!(log_text(&w.paths).contains("displays changed: 3 connected"));
}

#[test]
fn a_resolution_change_re_sizes_the_next_shared_photo() {
    // One monitor with per-display on, and per-display off, both use one
    // shared photo; a photo prefetched before the change must not be used.
    for per_display in [true, false] {
        let mut w = World::new(
            Config {
                per_display,
                ..config(&[SourceId::Favorites])
            },
            vec![mixed_layout().remove(1)],
        );
        w.add_favorites(&["a.png", "b.png", "c.png", "d.png"]);
        assert_eq!(w.run(Command::Next(None)).error, None);
        let next = w.state().next.expect("a photo is prefetched");
        assert_eq!(
            image::image_dimensions(&next.photos[0].file).unwrap(),
            (256, 144)
        );

        let mut changed = mixed_layout().remove(1);
        changed.width = 320;
        changed.height = 200;
        *w.screens.lock().unwrap() = vec![changed];
        w.run(Command::Tick);
        assert_eq!(w.run(Command::Next(None)).error, None);
        let current = w.state().current.unwrap();
        let [photo] = current.photos.as_slice() else {
            panic!("one shared photo (per_display {per_display})");
        };
        assert_eq!(
            image::image_dimensions(&photo.file).unwrap(),
            (320, 200),
            "the photo after the change is sized for it (per_display {per_display})"
        );
        let next = w.state().next.expect("a photo is prefetched again");
        assert_eq!(
            image::image_dimensions(&next.photos[0].file).unwrap(),
            (320, 200),
            "the prefetched photo follows the change (per_display {per_display})"
        );
    }
}

#[test]
fn one_photo_for_every_display_covers_the_widest_and_tallest() {
    let mut w = World::new(config(&[SourceId::Favorites]), mixed_layout());
    w.add_favorites(&["a.png", "b.png"]);
    let snap = w.run(Command::Next(None));
    assert_eq!(snap.error, None);
    let current = w.state().current.unwrap();
    let [photo] = current.photos.as_slice() else {
        panic!("one photo for every display");
    };
    assert_eq!(photo.display, None);
    assert_eq!(
        image::image_dimensions(&photo.file).unwrap(),
        (302, 256),
        "the widest width and the tallest height of any display"
    );
    assert_eq!(current.layout(), Layout::Same(photo.file.clone()));
}

// ---- Never show this again (#105) ----

/// Hides the photo at `index`, as the popover does.
fn hide(w: &mut World, index: usize) -> (String, rotator_core::service::Snapshot) {
    let id = w.svc.snapshot().current[index].id.clone();
    let snap = w.run(Command::Hide {
        index,
        id: id.clone(),
    });
    (id, snap)
}

/// Every photo ID on screen or prefetched, from the saved state.
fn chosen(w: &World) -> Vec<String> {
    let state = w.state();
    [state.current, state.next]
        .into_iter()
        .flatten()
        .flat_map(|set| set.photos)
        .map(|p| p.id)
        .collect()
}

/// The files of the current and prefetched sets, sorted: all the cache may hold.
fn kept(w: &World) -> Vec<std::path::PathBuf> {
    let state = w.state();
    let mut files: Vec<_> = [&state.current, &state.next]
        .into_iter()
        .flatten()
        .flat_map(|set| set.files().map(Path::to_path_buf))
        .collect();
    files.sort();
    files.dedup();
    files
}

/// Each photo ID reported to Unsplash as downloaded.
fn reported(w: &World) -> Vec<String> {
    w.api
        .to(Route::UnsplashDownload)
        .iter()
        .map(|r| r.path.split('/').nth(2).unwrap().to_string())
        .collect()
}

#[test]
fn a_hidden_photo_is_replaced_and_never_picked_again_even_after_a_restart() {
    let mut w = World::new(config(&[SourceId::Unsplash]), vec![screen("1", 160, 90)]);
    let first = w.run(Command::Next(None)).current[0].id.clone();
    let mut shown = vec![first.clone()];

    let (hidden, snap) = hide(&mut w, 0);

    assert_eq!(hidden, first);
    assert_eq!(snap.error, None);
    assert_ne!(snap.current[0].id, hidden, "it moved on");
    assert_eq!(snap.hidden_count, 1);
    assert_eq!(snap.last_hidden.as_deref(), Some(hidden.as_str()));
    shown.push(snap.current[0].id.clone());
    let state = w.state();
    assert_eq!(
        (state.hidden[0].source, state.hidden[0].id.as_str()),
        (SourceId::Unsplash, hidden.as_str())
    );
    assert!(state.next.is_some(), "the next photo is prefetched");
    assert_eq!(w.cached_files(), kept(&w), "only current and next stay");

    // Photos that went on screen are reported; no others are.
    assert_eq!(reported(&w), shown);

    // The stub answers every request with the same few photos, so each new
    // batch offers the hidden one again.
    let mut w = w.restart();
    assert_eq!(w.svc.snapshot().hidden_count, 1);
    assert_eq!(w.svc.snapshot().last_hidden, None, "Undo ends with the app");
    for _ in 0..8 {
        let snap = w.run(Command::Next(None));
        assert_eq!(snap.error, None);
        assert!(!chosen(&w).contains(&hidden));
        assert!(w
            .state()
            .queue
            .values()
            .flatten()
            .all(|candidate| candidate.id != hidden));
    }
    assert!(
        !w.api.to(Route::UnsplashRandom).is_empty(),
        "a new batch was asked for"
    );
    assert!(
        !reported(&w).contains(&hidden),
        "never set, so not reported"
    );
}

#[test]
fn undo_takes_only_the_last_hidden_photo_off_the_list() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 160, 90)]);
    w.add_favorites(&["a.png", "b.png", "c.png", "d.png"]);
    w.run(Command::Next(None));
    let (first, _) = hide(&mut w, 0);
    let (second, snap) = hide(&mut w, 0);
    let on_screen = snap.current[0].id.clone();
    assert_eq!(snap.last_hidden.as_deref(), Some(second.as_str()));

    // Undo for a photo that isn't the last one hidden does nothing.
    let snap = w.run(Command::UndoHide { id: first.clone() });
    assert_eq!(snap.hidden_count, 2);

    let snap = w.run(Command::UndoHide { id: second.clone() });
    assert_eq!(snap.hidden_count, 1);
    assert_eq!(snap.last_hidden, None);
    assert_eq!(snap.current[0].id, on_screen, "the wallpaper stays");
    assert_eq!(w.state().hidden[0].id, first);
    // A second Undo has nothing left to undo.
    let snap = w.run(Command::UndoHide { id: second.clone() });
    assert_eq!(snap.hidden_count, 1);

    let back = (0..6).any(|_| w.run(Command::Next(None)).current[0].id == second);
    assert!(back, "the undone photo can be picked again");
    assert!(!chosen(&w).contains(&first));
}

#[test]
fn hiding_on_one_display_changes_only_that_display() {
    let screens = vec![screen("1", 160, 90), screen("2", 160, 90)];
    let mut w = World::new(
        Config {
            per_display: true,
            ..config(&[SourceId::Favorites])
        },
        screens.clone(),
    );
    w.add_favorites(&["a.png", "b.png", "c.png", "d.png", "e.png", "f.png"]);
    w.run(Command::Next(None));
    let before = w.state();

    let (hidden, snap) = hide(&mut w, 1);

    assert_eq!(snap.error, None);
    let after = w.state();
    let (old, new) = (before.current.unwrap(), after.current.unwrap());
    assert_eq!(new.photos[0], old.photos[0], "the other display keeps its");
    assert_ne!(new.photos[1].id, hidden);
    assert_eq!(new.photos[1].display, old.photos[1].display);
    assert_eq!(after.last_rotated, before.last_rotated, "same schedule");
    assert!(after.next.unwrap().fits(&screens, true), "whole again");
    assert_eq!(w.cached_files(), kept(&w));
}

/// With as few photos as displays, the prefetched set repeats the ones on
/// screen, so the photo being hidden is also prefetched.
#[test]
fn a_prefetched_copy_of_the_hidden_photo_is_dropped_and_replaced() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 160, 90)]);
    w.add_favorites(&["a.png"]);
    let snap = w.run(Command::Next(None));
    let only = snap.current[0].id.clone();
    assert_eq!(chosen(&w), [only.clone(), only.clone()], "prefetched too");
    w.add_favorites(&["b.png", "c.png"]);

    let (hidden, snap) = hide(&mut w, 0);

    assert_eq!(hidden, only);
    assert_eq!(snap.error, None);
    let chosen_now = chosen(&w);
    assert_eq!(chosen_now.len(), 2, "a replacement is prefetched");
    assert!(!chosen_now.contains(&hidden), "{chosen_now:?}");
    assert_eq!(w.cached_files(), kept(&w));

    // Per display, only the hidden photo's slot is refilled.
    let screens = vec![screen("1", 160, 90), screen("2", 160, 90)];
    let mut w = World::new(
        Config {
            per_display: true,
            ..config(&[SourceId::Favorites])
        },
        screens.clone(),
    );
    w.add_favorites(&["a.png", "b.png"]);
    w.run(Command::Next(None));
    assert!(chosen(&w)[2..].contains(&chosen(&w)[0]), "prefetched too");
    w.add_favorites(&["c.png", "d.png"]);
    let (hidden, snap) = hide(&mut w, 0);
    assert_eq!(snap.error, None);
    assert!(!chosen(&w).contains(&hidden), "{:?}", chosen(&w));
    assert!(w.state().next.unwrap().fits(&screens, true));
    assert_eq!(w.cached_files(), kept(&w));
}

/// AC5: a source whose every photo is hidden counts as one with nothing new.
/// It is asked once, then rests while the other ticked source fills in.
#[test]
fn a_source_that_returns_only_hidden_photos_is_not_asked_in_a_loop() {
    // Hide everything the stub's Wallhaven offers, one photo at a time.
    let mut w = World::new(config(&[SourceId::Wallhaven]), vec![screen("1", 160, 90)]);
    w.run(Command::Next(None));
    for _ in 0..20 {
        if hide(&mut w, 0).1.error.is_some() {
            break;
        }
    }
    let error = w.svc.snapshot().error.expect("nothing is left to show");
    assert!(
        error.contains("Wallhaven offered only photos you've hidden"),
        "{error}"
    );
    assert_eq!(w.cached_files(), kept(&w));
    let hidden: HashSet<String> = w.state().hidden.into_iter().map(|h| h.id).collect();
    assert!(hidden.len() > 1);

    // Alone, it rests: more rotations and ticks send nothing.
    let asked = w.api.requests().len();
    for _ in 0..5 {
        w.run(Command::Next(None));
        w.run(Command::Tick);
    }
    assert_eq!(w.api.requests().len(), asked, "no requests while resting");

    // With Pexels ticked too, Pexels fills in.
    let before = w.api.to(Route::WallhavenSearch).len();
    w.configure(|c| c.sources = vec![SourceId::Wallhaven, SourceId::Pexels]);
    for _ in 0..12 {
        let snap = w.run(Command::Next(None));
        assert_eq!(snap.error, None);
        assert_eq!(snap.current[0].source, "Pexels");
    }
    let searches = w.api.to(Route::WallhavenSearch).len() - before;
    assert_eq!(searches, 1, "one search, then it rests");
    assert!(chosen(&w).iter().all(|id| !hidden.contains(id)));

    // Clearing the list ends the rest that only the list had caused.
    let snap = w.run(Command::ClearHidden);
    assert_eq!((snap.hidden_count, snap.last_hidden), (0, None));
    assert!(w.state().hidden.is_empty(), "and it is saved");
    let back = (0..12).any(|_| w.run(Command::Next(None)).current[0].source == "Wallhaven");
    assert!(back, "Wallhaven is asked again");
}

#[test]
fn a_photo_is_hidden_even_when_nothing_can_replace_it() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 160, 90)]);
    w.add_favorites(&["a.png"]);
    w.run(Command::Next(None));

    let (hidden, snap) = hide(&mut w, 0);

    assert!(snap.error.unwrap().contains("photos you've hidden"));
    assert_eq!(snap.last_hidden.as_deref(), Some(hidden.as_str()));
    assert_eq!(w.state().hidden.len(), 1, "saved before the rotation");
    assert_eq!(w.state().next, None);
    assert_eq!(w.cached_files(), kept(&w), "only the one still on screen");

    // Undo works, and rotation with it, without waiting for a rest to end.
    let snap = w.run(Command::UndoHide { id: hidden.clone() });
    assert_eq!((snap.error, snap.hidden_count), (None, 0));
    let snap = w.run(Command::Next(None));
    assert_eq!(snap.error, None);
    assert_eq!(snap.current[0].id, hidden);
}

/// The popover names the photo it shows. If a rotation got in first, the new
/// photo must not be hidden in its place.
#[test]
fn a_photo_that_is_no_longer_on_screen_is_not_hidden() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 160, 90)]);
    w.add_favorites(&["a.png", "b.png", "c.png"]);
    let old = w.run(Command::Next(None)).current[0].id.clone();
    let new = w.run(Command::Next(None)).current[0].id.clone();
    let applies = w.applied().len();
    for (index, id) in [(0, old), (3, new.clone())] {
        let snap = w.run(Command::Hide { index, id });
        assert_eq!((snap.hidden_count, snap.error), (0, None));
        assert!(snap.notice.unwrap().contains("nothing was hidden"));
        assert_eq!(snap.current[0].id, new);
    }
    assert_eq!(w.applied().len(), applies);
}

#[test]
fn hiding_a_favorite_keeps_its_file_and_says_so() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 160, 90)]);
    w.add_favorites(&["a.png", "b.png", "c.png"]);
    let files = || -> Vec<(std::path::PathBuf, Vec<u8>)> {
        let mut all: Vec<_> = fs::read_dir(w.favorites_dir())
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p| (p.clone(), fs::read(p).unwrap()))
            .collect();
        all.sort();
        all
    };
    let before = files();
    let dir = w.favorites_dir();
    assert!(w.run(Command::Next(None)).current[0].from_favorites);

    let (_, snap) = hide(&mut w, 0);

    assert_eq!(
        snap.notice.as_deref(),
        Some("Hidden. The file stays in your favorites.")
    );
    let after: Vec<_> = before
        .iter()
        .map(|(p, _)| (p.clone(), fs::read(p).unwrap()))
        .collect();
    assert_eq!(after, before);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 3);
}

/// Saving a photo to favorites makes a copy with another ID. Hiding either
/// one covers the other, or the photo would come back from the other source.
#[test]
fn a_photo_and_its_copy_in_favorites_are_hidden_together() {
    // Hide the original: the copy is skipped, and stays in the folder.
    let mut w = World::new(config(&[SourceId::Wallhaven]), vec![screen("1", 160, 90)]);
    w.run(Command::Next(None));
    w.run(Command::Favorite(Some(0)));
    let copy = fs::read_dir(w.favorites_dir())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let copy_id = format!("fav-{}", copy.file_name().to_str().unwrap());
    w.add_favorites(&["own.png"]);
    let (original, _) = hide(&mut w, 0);
    w.configure(|c| c.sources = vec![SourceId::Favorites]);
    for _ in 0..4 {
        w.run(Command::Next(None));
        assert!(!chosen(&w).contains(&copy_id));
    }
    assert!(copy.path().exists());

    // Hide the copy instead: the original is skipped.
    w.run(Command::ClearHidden);
    while w.svc.snapshot().current[0].id != copy_id {
        w.run(Command::Next(None));
    }
    hide(&mut w, 0);
    w.configure(|c| c.sources = vec![SourceId::Wallhaven]);
    for _ in 0..8 {
        w.run(Command::Next(None));
        assert!(!chosen(&w).contains(&original));
    }
}

/// The IDs on screen and prefetched.
fn current_and_next(w: &World) -> (String, String) {
    let state = w.state();
    let id = |set: Option<rotator_core::store::Set>| set.unwrap().photos[0].id.clone();
    (id(state.current), id(state.next))
}

/// Three of Wallhaven's four photos are one picture (#108). Two of them are
/// never shown one after the other, and the search for another photo happens
/// ahead: "Next" shows the prefetched photo without downloading anything.
#[test]
fn a_photo_that_looks_like_a_recent_one_is_passed_over_ahead_of_time() {
    for _ in 0..4 {
        let mut w = World::new(config(&[SourceId::Wallhaven]), vec![screen("1", 160, 90)]);
        w.api
            .draw_images(|path| if path.contains("pk97re") { 2 } else { 1 });

        w.run(Command::Next(None));

        let (first, next) = current_and_next(&w);
        assert_eq!(
            [&first, &next].iter().filter(|id| **id == "pk97re").count(),
            1,
            "{first} and {next} are the same picture"
        );
        // The first photo, then at most three looks for the prefetch.
        assert!((2..=4).contains(&w.api.to(Route::Image).len()));
        assert_eq!(w.cached_files(), kept(&w), "the others are deleted");
        assert_eq!(w.state().recent.len(), 2);

        // No image can be downloaded any more, and Next still works.
        w.api.status(Route::Image, 500);
        let snap = w.run(Command::Next(None));
        assert_eq!(snap.error, None);
        assert_eq!(snap.current[0].id, next);
    }
}

/// With nothing but look-alikes, each rotation looks at three photos and then
/// shows one of them. The user hears nothing of it.
#[test]
fn only_look_alikes_still_rotate_after_three_looks() {
    let mut w = World::new(config(&[SourceId::Wallhaven]), vec![screen("1", 160, 90)]);
    w.api.draw_images(|_| 1);

    let snap = w.run(Command::Next(None));

    assert_eq!((snap.error, snap.notice), (None, None));
    assert_eq!(
        w.api.to(Route::Image).len(),
        1 + 3,
        "one shown, three looks"
    );
    for round in 0..5 {
        let (shown, next) = current_and_next(&w);
        assert_ne!(shown, next);
        let before = w.api.to(Route::Image).len();
        let snap = w.run(Command::Next(None));
        assert_eq!((snap.error, snap.notice), (None, None), "round {round}");
        assert_eq!(snap.current[0].id, next);
        assert!(w.api.to(Route::Image).len() - before <= 3);
        assert_eq!(w.cached_files(), kept(&w));
    }
    assert_eq!(w.applied().len(), 6);
}

/// The limit is for the rotation, not for each display.
#[test]
fn displays_share_the_three_looks_of_a_rotation() {
    let mut w = World::new(
        Config {
            per_display: true,
            ..config(&[SourceId::Unsplash])
        },
        vec![screen("1", 160, 90), screen("2", 120, 80)],
    );
    w.api.draw_images(|_| 1);

    let snap = w.run(Command::Next(None));

    assert_eq!(snap.error, None);
    assert_eq!(snap.current.len(), 2);
    assert_ne!(snap.current[0].id, snap.current[1].id);
    let sizes: Vec<_> = w
        .api
        .to(Route::Image)
        .iter()
        .map(|r| r.param("w").unwrap().to_string())
        .collect();
    // One fresh photo for the first display; one and two more for the second.
    assert_eq!(sizes[..4], ["160", "120", "120", "120"]);
}

/// One photo is all the source has: it stays, and the source isn't treated as
/// failing or asked again and again.
#[test]
fn a_collection_of_one_photo_keeps_working() {
    let mut w = World::new(config(&[SourceId::Pexels]), vec![screen("1", 160, 90)]);
    w.api.draw_images(|_| 1);
    for round in 1..=4 {
        let snap = w.run(Command::Next(None));
        assert_eq!((snap.error, snap.notice), (None, None));
        assert_eq!(snap.current[0].id, "417074");
        assert_eq!(w.applied().len(), round);
        // One batch for the photo and one for the prefetch, as before.
        assert!(w.api.to(Route::PexelsCurated).len() <= round + 1);
        assert!(w.api.to(Route::Image).len() <= round + 1);
    }
}

/// A source that fails while only a better photo is wanted costs nothing:
/// the look-alike is used, without an error or a notice.
#[test]
fn a_failure_while_looking_for_another_photo_is_quiet() {
    for (route, status) in [(Route::UnsplashRandom, 429), (Route::Image, 500)] {
        let mut w = World::new(config(&[SourceId::Unsplash]), vec![screen("1", 160, 90)]);
        w.api.draw_images(|_| 1);
        // Four photos: one on screen, three looked at for the prefetch.
        w.run(Command::Next(None));
        w.run(Command::Next(None));
        w.api.status(route, status);
        let (_, next) = current_and_next(&w);
        let snap = w.run(Command::Next(None));
        assert_eq!((snap.error, snap.notice), (None, None));
        assert_eq!(snap.current[0].id, next);
        assert!(log_text(&w.paths).contains("Unsplash skipped"), "it failed");
        assert_eq!(w.cached_files().len(), kept(&w).len());
    }
}

/// The user chose these, so a series among them is shown in full; a photo
/// from elsewhere that looks like one just shown is still passed over.
#[test]
fn favorites_that_look_alike_are_all_shown() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 160, 90)]);
    w.add_favorites(&[]);
    for name in ["Ann - a1.png", "Bo - b2.png", "Cy - c3.png"] {
        picture(1, 400, 300)
            .save(w.favorites_dir().join(name))
            .unwrap();
    }
    let mut seen = HashSet::new();
    for _ in 0..3 {
        seen.insert(w.run(Command::Next(None)).current[0].id.clone());
    }
    assert_eq!(seen.len(), 3, "a shuffle bag, as without look-alikes");
    assert!(!log_text(&w.paths).contains("looks like"));

    w.api
        .draw_images(|path| if path.contains("pk97re") { 2 } else { 1 });
    w.configure(|c| c.sources = vec![SourceId::Wallhaven]);
    let (_, next) = current_and_next(&w);
    assert!(
        next == "pk97re" || log_text(&w.paths).matches("looks like").count() == 3,
        "{next} looks like the favorite on screen"
    );
}

/// What was shown before a restart still counts after it, and a damaged list
/// only means starting a new one.
#[test]
fn recent_photos_are_remembered_across_a_restart_and_damage() {
    let mut w = World::new(config(&[SourceId::Wallhaven]), vec![screen("1", 160, 90)]);
    w.api.draw_images(|_| 1);
    w.run(Command::Next(None));
    hide(&mut w, 0);
    let before = w.state();
    let mut w = w.restart();
    assert_eq!(w.state().recent, before.recent);

    let file = w.paths.state_file.clone();
    let mut saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    saved["recent"] = serde_json::json!({"not": ["a", "list"]});
    fs::write(&file, saved.to_string()).unwrap();
    w = w.restart();
    let snap = w.run(Command::Next(None));
    assert_eq!((snap.error, snap.hidden_count), (None, 1));
    let state = w.state();
    assert_eq!(state.hidden, before.hidden);
    assert!(!state.recent.is_empty() && state.recent.len() < before.recent.len());
}

// ---- Favorites: cut off, sideways, long-named and huge (#113, #110, #114, #116) ----

/// Runs the test called `name` again in a child process under a shell limit,
/// such as `ulimit -f 40`, with `ROTATOR_LIMITED_HOME` set to `home`.
#[cfg(target_os = "linux")]
fn run_limited(name: &str, limit: &str, home: &Path) {
    let output = std::process::Command::new("bash")
        .args(["-c", &format!("{limit}; exec \"$0\" \"$@\"")])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("ROTATOR_LIMITED_HOME", home)
        .output()
        .unwrap();
    // A name that matches no test exits 0, so also require that it ran.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{}: {stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The files in `dir`, hidden ones too.
fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// A file-size limit stands in for a full disk: the copy stops part-way.
#[cfg(target_os = "linux")]
#[test]
fn a_save_that_fails_part_way_leaves_nothing_and_the_next_one_is_whole() {
    const NAME: &str = "a_save_that_fails_part_way_leaves_nothing_and_the_next_one_is_whole";
    if let Some(home) = std::env::var_os("ROTATOR_LIMITED_HOME") {
        let paths = Paths::under(Path::new(&home));
        let hooks = Hooks {
            apply: Box::new(|_| Ok(())),
            displays: Box::new(Vec::new),
            notify: Box::new(|_| {}),
        };
        let mut service = Service::new(paths.clone(), hooks).unwrap();
        service.handle(Command::Favorite(Some(0)));
        let snap = service.snapshot();
        let error = snap.error.expect("the popover shows the error");
        assert!(error.contains("could not copy the wallpaper"), "{error}");
        assert_eq!(snap.notice, None);
        assert_eq!(
            listing(&paths.default_favorites_dir),
            Vec::<String>::new(),
            "left behind by the failed save"
        );
        return;
    }

    let mut w = World::new(config(&[SourceId::Wallhaven]), vec![screen("1", 160, 90)]);
    w.run(Command::Next(None));
    let cached = w.state().current.unwrap().photos[0].file.clone();
    noise(&cached, 400, 300, 7);
    let photo = fs::read(&cached).unwrap();
    assert!(photo.len() > 100_000, "must not fit under the limit");

    // In a coverage run the child writes a profile too, which the limit cuts
    // off: keep it away from the ones that get merged.
    run_limited(
        NAME,
        "export LLVM_PROFILE_FILE=$ROTATOR_LIMITED_HOME/cut.profraw; trap '' XFSZ; ulimit -f 40",
        w.paths.config_file.parent().unwrap(),
    );

    // There is room again: the same click makes a complete copy.
    let snap = w.run(Command::Favorite(Some(0)));
    assert!(snap.notice.unwrap().starts_with("Saved to"));
    let saved = listing(&w.favorites_dir());
    assert_eq!(saved.len(), 1, "{saved:?}");
    let saved = w.favorites_dir().join(&saved[0]);
    assert_eq!(fs::read(&saved).unwrap(), photo);

    // And once more: already there in full, so it isn't written again.
    let before = fs::metadata(&saved).unwrap().modified().unwrap();
    let snap = w.run(Command::Favorite(Some(0)));
    assert!(snap.notice.unwrap().starts_with("Saved to"));
    assert_eq!(fs::metadata(&saved).unwrap().modified().unwrap(), before);
    assert_eq!(fs::read(&saved).unwrap(), photo);
}

/// The class of bug behind #113: a file written straight to its final name is
/// left cut off when the write stops part-way. The app writes to a temporary
/// file, called `part` or `tmp`, and renames it. All of it goes through
/// `store::NewFile`, so that a test can fill the disk or stop the app there.
#[test]
fn files_are_never_written_under_their_final_name() {
    const CREATES: [&str; 2] = ["File::create(", "File::create_for_current_user("];
    // Developer tools and a test helper: none of them writes a user's file.
    const NOT_THE_APP: [&str; 3] = ["probe.rs", "live_sources.rs", "test_support.rs"];
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut folders = vec![core.join("src"), core.join("../../app/src")];
    let (mut writes, mut wrappers) = (0, 0);
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            if !name.ends_with(".rs") || NOT_THE_APP.contains(&name) {
                continue;
            }
            let source = fs::read_to_string(&path).unwrap();
            let app = source.lines().take_while(|l| !l.ends_with("mod tests {"));
            for (n, line) in app.enumerate() {
                let at = format!("{}:{}: {}", path.display(), n + 1, line.trim());
                assert!(!line.contains("fs::copy("), "{at}");
                assert!(!line.contains("fs::write("), "{at}");
                if line.trim() == "file: File::create(path)?," && name == "store.rs" {
                    wrappers += 1; // `NewFile` itself.
                    continue;
                }
                for (before, target) in CREATES.iter().filter_map(|c| line.split_once(c)) {
                    assert!(
                        before.ends_with("New")
                            && (target.starts_with("&part)") || target.starts_with("&tmp)")),
                        "{at}"
                    );
                    writes += 1;
                }
            }
        }
    }
    assert!(
        writes >= 5,
        "found only {writes} writes: is the scan broken?"
    );
    assert_eq!(wrappers, 1);
}

/// `img` as a JPEG whose EXIF data says to show it turned as `orientation`
/// (1 to 8).
fn jpeg_with_orientation(img: &RgbImage, orientation: u8) -> Vec<u8> {
    let mut jpg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, 95)
        .encode_image(img)
        .unwrap();
    let mut tiff =
        b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\0\0\0\0\0\0\0".to_vec();
    tiff[25] = orientation;
    let len = (tiff.len() + 2) as u16;
    let mut file = vec![0xFF, 0xD8, 0xFF, 0xE1, (len >> 8) as u8, len as u8];
    file.extend_from_slice(&tiff);
    file.extend_from_slice(&jpg[2..]);
    file
}

#[test]
fn a_favorite_with_an_exif_orientation_is_turned_upright() {
    let mut w = World::new(config(&[SourceId::Favorites]), vec![screen("1", 160, 90)]);
    fs::create_dir_all(w.favorites_dir()).unwrap();
    // Red sky over blue sea, stored upside down with orientation 3 (turn by
    // 180 degrees).
    let stored = RgbImage::from_fn(300, 200, |_, y| {
        if y < 100 {
            Rgb([0, 0, 250])
        } else {
            Rgb([250, 0, 0])
        }
    });
    let original = w.favorites_dir().join("phone.jpg");
    let bytes = jpeg_with_orientation(&stored, 3);
    fs::write(&original, &bytes).unwrap();

    w.run(Command::Next(None));

    let shown = w.state().current.unwrap().photos[0].file.clone();
    let top = *image::open(shown).unwrap().to_rgb8().get_pixel(80, 10);
    assert!(
        top[0] > 200 && top[2] < 50,
        "the red sky should be on top, got {top:?}"
    );
    assert_eq!(fs::read(&original).unwrap(), bytes, "the original changed");
}

/// Makes Wikimedia Commons' picture of the day `title` by `artist`.
fn potd(w: &World, title: &str, artist: &str) {
    let image = format!("{}/wikipedia/commons/a/ab/x.jpg", w.api.url());
    w.api.status(Route::Bing, 500);
    w.api.reply(
        Route::Wikimedia,
        &format!(
            r#"{{"image": {{"title": "File:{title}",
            "thumbnail": {{"source": "{image}", "width": 640, "height": 427}},
            "image": {{"source": "{image}", "width": 400, "height": 300}},
            "file_page": "https://commons.wikimedia.org/wiki/File:x.jpg",
            "artist": {{"text": "{artist}"}}, "license": {{"type": "CC BY-SA 4.0"}}}}}}"#
        ),
    );
}

#[test]
fn a_photo_with_a_long_non_latin_name_can_be_saved_to_favorites() {
    let mut w = World::new(config(&[SourceId::Daily]), vec![screen("1", 160, 90)]);
    potd(
        &w,
        "Миколаївська церква та дзвіниця Свято-Троїцького монастиря взимку на світанку.jpg",
        "Олександр Володимирович Константинопольський-Бондаренко молодший",
    );
    w.run(Command::Next(None));
    let snap = w.run(Command::Favorite(Some(0)));
    assert_eq!(snap.error, None);
    assert_eq!(listing(&w.favorites_dir()).len(), 1);
}

#[test]
fn two_photos_with_the_same_long_start_are_both_saved() {
    let mut w = World::new(config(&[SourceId::Daily]), vec![screen("1", 160, 90)]);
    for n in 1..=2 {
        potd(
            &w,
            &format!("Panoramic view of the old harbour and the lighthouse at sunset in late autumn, part {n}.jpg"),
            "Ann",
        );
        w.configure(|c| c.query = n.to_string()); // drops the queue and the prefetch
        w.run(Command::Next(None));
        w.run(Command::Favorite(Some(0)));
        assert_eq!(fs::read_dir(w.favorites_dir()).unwrap().count(), n);
    }
}

/// Scaled to cover a 4K display before it is cropped, this strip would take
/// 2.8 GB. On Linux the rotation runs under a memory limit, so a failure
/// can't take the computer down.
#[test]
fn a_thin_strip_in_favorites_does_not_exhaust_memory() {
    #[cfg(target_os = "linux")]
    if std::env::var_os("ROTATOR_LIMITED_HOME").is_none() {
        let home = tempfile::tempdir().unwrap();
        run_limited(
            "a_thin_strip_in_favorites_does_not_exhaust_memory",
            "ulimit -c 0; ulimit -v 1500000",
            home.path(),
        );
        return;
    }
    let mut w = World::new(
        config(&[SourceId::Favorites]),
        vec![screen("1", 3840, 2160)],
    );
    w.add_favorites(&["normal.png"]);
    RgbImage::from_pixel(4000, 20, Rgb([9, 9, 9]))
        .save(w.favorites_dir().join("strip.png"))
        .unwrap();
    w.run(Command::Next(None)); // shows normal.png, then prefetches the strip
    let next = w.state().next.expect("the strip is prefetched");
    assert_eq!(next.photos[0].id, "fav-strip.png");
    assert_eq!(
        image::image_dimensions(&next.photos[0].file).unwrap(),
        (3840, 2160)
    );
}
