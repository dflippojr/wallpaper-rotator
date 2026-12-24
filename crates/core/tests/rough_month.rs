//! A month of rotations with a bad network, a full disk and vanishing
//! screens (#109). Everything around the worker is made up here: the photo
//! services, the disk's free space, the desktop, the screens and the clock.
//! One random number, the seed, decides the whole month, so a month that
//! fails can be run again.
//!
//! `cargo test` runs the first days of five months. For whole months, or one month again:
//!
//! ```sh
//! ROUGH_SEED=1 ROUGH_MONTHS=100 cargo test --release -p rotator-core --test rough_month
//! ```

#[allow(dead_code)] // The worker journeys use the rest.
mod common;

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use common::stub_api::{jpeg, picture, Reply, Request, Route, StubApi};
use common::{config, screen};
use rotator_core::config::Config;
use rotator_core::paths::Paths;
use rotator_core::service::{Command, Hooks, Service, Snapshot};
use rotator_core::source::SourceId;
use rotator_core::store::{same_displays, watch_disk, DiskOp, State};
use rotator_core::wallpaper::{Display, Layout};
use serde_json::{json, Value};

const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;
/// October 2026.
const START: u64 = 1_792_000_000;

/// The longest a source rests plus the wait after a failed rotation, and a few
/// more: how many minutes late a rotation can be after a failure.
const LATE: u64 = 20 + 15 + 4;

// ---- Random numbers ----

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // splitmix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn between(&mut self, low: u64, high: u64) -> u64 {
        low + self.below(high - low + 1)
    }

    /// True once in `n` times.
    fn once_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len() as u64) as usize]
    }
}

// ---- The world the worker sees ----

/// How far all the months are, for one that doesn't end.
static STEPS: AtomicU64 = AtomicU64::new(0);
static REQUESTS: AtomicU64 = AtomicU64::new(0);

/// How a service, or its image server, behaves for a while.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Weather {
    Fine,
    /// Takes most of the two minutes a request may take.
    Slow,
    Down,
    Limited,
    /// Text that isn't what was asked for.
    Wrong,
    /// The right kind of reply with nothing in it, or another size.
    Odd,
    /// Part of the reply; the header says how long it should be.
    Cut,
    /// Part of the reply, and nothing says so.
    CutQuietly,
    HangsUp,
}

const WEATHER: [Weather; 9] = [
    Weather::Fine,
    Weather::Slow,
    Weather::Down,
    Weather::Limited,
    Weather::Wrong,
    Weather::Odd,
    Weather::Cut,
    Weather::CutQuietly,
    Weather::HangsUp,
];

const ONLINE: [SourceId; 4] = [
    SourceId::Unsplash,
    SourceId::Pexels,
    SourceId::Wallhaven,
    SourceId::Daily,
];

struct Asked {
    /// When the answer came, in seconds awake.
    at: u64,
    source: SourceId,
    kind: Kind,
    weather: Weather,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Batch,
    Image,
    /// Unsplash's download report, one per photo shown.
    Report,
}

struct Net {
    rng: Rng,
    api: HashMap<SourceId, Weather>,
    images: HashMap<SourceId, Weather>,
    offline: bool,
    /// Pads photos to several MB.
    heavy: bool,
    /// Photos each source has.
    pool: u64,
    /// The requests of this step.
    asked: Vec<Asked>,
    /// When the last download of a photo was cut off without a sign.
    cut: HashMap<u32, SystemTime>,
}

/// Seconds on the wall clock and seconds the computer was awake.
#[derive(Default)]
struct Time {
    wall: u64,
    awake: u64,
}

#[derive(Default)]
struct Disk {
    /// Bytes left while the disk is full.
    free: Option<u64>,
    /// Stops the app at this many more changes (disk or wallpaper).
    crash_in: Option<u64>,
    /// The app died and is only being unwound: nothing it still tries works.
    dead: bool,
    /// Written in this step but not synced: lost if the power goes.
    unsynced: BTreeSet<PathBuf>,
    /// Whether the last attempt to save the state worked.
    saved: bool,
    changes: u64,
    state_file: PathBuf,
}

#[derive(Default)]
struct Desktop {
    shown: Option<Layout>,
    placed_for: Vec<Display>,
    screens: Vec<Display>,
    /// The last screens there were: the app goes by those while it hears of
    /// none.
    known: Vec<Display>,
    refuses: bool,
    trouble: Option<String>,
}

/// Unwinds out of the worker where the app would have died.
struct Crash;

type Shared<T> = Arc<Mutex<T>>;

/// A crash unwinds past these, so a poisoned lock is no news.
fn lock<T>(shared: &Shared<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

fn files_of(layout: &Layout) -> Vec<PathBuf> {
    match layout {
        Layout::Same(file) | Layout::Spanned(file) => vec![file.clone()],
        Layout::Each(files) => files.iter().map(|(_, f)| f.clone()).collect(),
    }
}

/// The number of a made-up photo: seven digits that start with a 7, in its ID
/// and in every URL and file name of it.
fn number(text: &str) -> Option<u32> {
    text.split(|c: char| !c.is_ascii_digit())
        .find(|run| run.len() == 7 && run.starts_with('7'))
        .and_then(|run| run.parse().ok())
}

/// What tells photos apart: a saved copy is the same photo.
fn identity(id: &str) -> String {
    number(id).map_or_else(|| id.to_string(), |n| n.to_string())
}

fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/sources")
        .join(name);
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

impl Net {
    fn source_of(request: &Request) -> SourceId {
        match request.route {
            Route::UnsplashRandom | Route::UnsplashTopic | Route::UnsplashDownload => {
                SourceId::Unsplash
            }
            Route::PexelsSearch | Route::PexelsCurated => SourceId::Pexels,
            Route::WallhavenSearch => SourceId::Wallhaven,
            Route::Bing | Route::Wikimedia => SourceId::Daily,
            Route::Image => match request.host.as_deref() {
                Some("images.unsplash.com") => SourceId::Unsplash,
                Some("images.pexels.com") => SourceId::Pexels,
                Some("w.wallhaven.cc") => SourceId::Wallhaven,
                _ => SourceId::Daily,
            },
        }
    }

    /// `n` photos of `source`, each made from the fixture's first one.
    fn photos(&mut self, source: SourceId, n: u64, like: &Value) -> Vec<Value> {
        (0..n)
            .map(|_| {
                let n = 7_000_000 + 100_000 * source as u64 + self.rng.below(self.pool);
                let mut p = like.clone();
                match source {
                    SourceId::Unsplash => {
                        p["id"] = json!(format!("unsp{n}"));
                        p["urls"]["raw"] =
                            json!(format!("https://images.unsplash.com/photo-{n}?ixid=x"));
                        p["links"]["download_location"] =
                            json!(format!("https://api.unsplash.com/photos/unsp{n}/download"));
                    }
                    SourceId::Pexels => {
                        p["id"] = json!(n);
                        p["src"]["original"] =
                            json!(format!("https://images.pexels.com/photos/{n}/a.jpeg"));
                    }
                    _ => {
                        p["id"] = json!(format!("wh{n}"));
                        p["path"] = json!(format!("https://w.wallhaven.cc/full/wh-{n}.jpg"));
                    }
                }
                p
            })
            .collect()
    }

    fn batch(&mut self, request: &Request, today: u64) -> Value {
        let source = Self::source_of(request);
        let n = self.rng.between(1, 12);
        match request.route {
            Route::UnsplashRandom => {
                let like = &fixture("unsplash/random.json")[0];
                Value::Array(self.photos(source, n, like))
            }
            Route::PexelsSearch | Route::PexelsCurated => {
                let mut page = fixture("pexels/search.json");
                let photos = self.photos(source, n, &page["photos"][0]);
                page["photos"] = Value::Array(photos);
                page
            }
            Route::WallhavenSearch => {
                let mut page = fixture("wallhaven/search.json");
                let photos = self.photos(source, n, &page["data"][0]);
                page["data"] = Value::Array(photos);
                page
            }
            Route::Bing => {
                let mut page = fixture("daily/bing.json");
                let like = page["images"][0].clone();
                let images = (0..8).map(|back| {
                    let n = 7_500_000 + (today - back) % 10_000;
                    let mut image = like.clone();
                    image["urlbase"] = json!(format!("/th?id=OHR.Bing{n}_EN-US1"));
                    image
                });
                page["images"] = images.collect();
                page
            }
            Route::Wikimedia => {
                // One picture per day, named after its date.
                let day: String = request.path.chars().filter(char::is_ascii_digit).collect();
                let n = 7_600_000 + day[1..].parse::<u64>().unwrap() % 100_000;
                let mut page = fixture("daily/wikimedia.json");
                page["image"]["title"] = json!(format!("File:Day {n}.jpg"));
                page["image"]["image"]["source"] = json!(format!(
                    "https://upload.wikimedia.org/wikipedia/commons/1/1b/Day_{n}.jpg"
                ));
                page
            }
            Route::UnsplashTopic => fixture("unsplash/topic.json"),
            Route::UnsplashDownload => fixture("unsplash/download.json"),
            Route::Image => unreachable!(),
        }
    }

    fn image(&mut self, request: &Request) -> Vec<u8> {
        let of = format!("{}?{}", request.path, request.query);
        let n = number(&of).unwrap_or_else(|| panic!("no photo in {of}"));
        let side = |name| request.param(name).and_then(|v| v.parse::<u32>().ok());
        let (w, h) = match (side("w"), side("h")) {
            (Some(w), Some(h)) => (w, h),
            _ => (90, 60),
        };
        // One photo in twenty is another photo again.
        let shows = if n.is_multiple_of(20) { n / 100 } else { n };
        jpeg(&picture(shows, w, h))
    }

    fn reply(&mut self, request: &Request, time: &Shared<Time>) -> Reply {
        REQUESTS.fetch_add(1, Ordering::Relaxed);
        let source = Self::source_of(request);
        let kind = match request.route {
            Route::Image => Kind::Image,
            Route::UnsplashDownload => Kind::Report,
            _ => Kind::Batch,
        };
        let weather = match kind {
            _ if self.offline => Weather::HangsUp,
            Kind::Image => self.images[&source],
            _ => self.api[&source],
        };
        let seconds = match weather {
            Weather::Slow => self.rng.between(5, 110),
            // Half the time, nothing comes until the request gives up.
            Weather::HangsUp if self.rng.once_in(2) => 120,
            _ => self.rng.below(3),
        };
        let (today, at) = {
            let mut time = lock(time);
            time.wall += seconds;
            time.awake += seconds;
            (time.wall / DAY, time.awake)
        };
        self.asked.push(Asked {
            at,
            source,
            kind,
            weather,
        });
        match weather {
            Weather::Down => return Reply::Status(self.rng.pick(&[500, 502, 503, 404])),
            Weather::Limited if source == SourceId::Unsplash => {
                return Reply::Status(self.rng.pick(&[403, 429]))
            }
            Weather::Limited => return Reply::Status(429),
            Weather::HangsUp => return Reply::HangUp,
            Weather::Wrong => {
                return Reply::Json(self.rng.pick(&["<html>Sign in</html>", "", "{}"]).into())
            }
            _ => {}
        }
        if kind != Kind::Image {
            let page = self.batch(request, today).to_string();
            return match weather {
                Weather::Odd => Reply::Json(match request.route {
                    Route::UnsplashRandom => "[]".into(),
                    Route::WallhavenSearch => r#"{"data": []}"#.into(),
                    Route::Bing => r#"{"images": []}"#.into(),
                    Route::Wikimedia => "{}".into(),
                    Route::PexelsSearch | Route::PexelsCurated => {
                        r#"{"photos": [], "total_results": 0}"#.into()
                    }
                    _ => page,
                }),
                Weather::Cut | Weather::CutQuietly => {
                    let sent = page.len() / 2;
                    Reply::Cut {
                        body: page.into_bytes(),
                        sent,
                        length: weather == Weather::Cut,
                    }
                }
                _ => Reply::Json(page),
            };
        }
        let mut body = if weather == Weather::Odd {
            jpeg(&picture(1, 50, 70))
        } else {
            self.image(request)
        };
        let n = number(&format!("{}?{}", request.path, request.query)).unwrap();
        self.cut.remove(&n);
        match weather {
            Weather::Cut | Weather::CutQuietly => {
                if weather == Weather::CutQuietly {
                    self.cut.insert(n, SystemTime::now());
                }
                let sent = body.len() * self.rng.between(1, 9) as usize / 10;
                Reply::Cut {
                    body,
                    sent,
                    length: weather == Weather::Cut,
                }
            }
            _ => {
                if self.heavy {
                    // As comments, which come before the picture.
                    let comments = self.rng.between(30, 170) as usize;
                    let mut comment = vec![0; 65_537];
                    comment[..4].copy_from_slice(&[0xFF, 0xFE, 0xFF, 0xFF]);
                    body.splice(2..2, comment.repeat(comments));
                }
                Reply::Image(body)
            }
        }
    }
}

impl Disk {
    /// Whether the app dies here.
    fn dies(&mut self) -> bool {
        self.changes += 1;
        match &mut self.crash_in {
            Some(0) => {
                self.dead = true;
                true
            }
            Some(n) => {
                *n -= 1;
                false
            }
            None => false,
        }
    }

    fn change(&mut self, op: DiskOp, path: &Path) -> io::Result<usize> {
        if self.dead {
            return Err(io::ErrorKind::Other.into());
        }
        let size = |path: &Path| fs::metadata(path).map_or(0, |m| m.len());
        let for_state = path
            .to_string_lossy()
            .starts_with(&*self.state_file.to_string_lossy());
        match op {
            DiskOp::Create => {
                self.unsynced.insert(path.to_path_buf());
                Ok(0)
            }
            DiskOp::Write(bytes) => {
                self.unsynced.insert(path.to_path_buf());
                let Some(free) = &mut self.free else {
                    return Ok(bytes);
                };
                if *free == 0 {
                    if for_state {
                        self.saved = false;
                    }
                    return Err(io::ErrorKind::StorageFull.into());
                }
                let fits = (*free).min(bytes as u64);
                *free -= fits;
                Ok(fits as usize)
            }
            DiskOp::Sync => {
                self.unsynced.remove(path);
                Ok(0)
            }
            DiskOp::Rename(to) => {
                if let Some(free) = &mut self.free {
                    *free += size(to);
                }
                let unsynced = self.unsynced.remove(path);
                self.unsynced.remove(to);
                if unsynced {
                    self.unsynced.insert(to.to_path_buf());
                }
                if to == self.state_file {
                    self.saved = true;
                }
                Ok(0)
            }
            DiskOp::Remove => {
                self.unsynced.remove(path);
                if let Some(free) = &mut self.free {
                    *free += size(path);
                }
                Ok(0)
            }
        }
    }
}

/// Asks the disk whether the app dies at this point.
fn may_crash(disk: &Shared<Disk>) {
    let dies = {
        let mut disk = lock(disk);
        !disk.dead && disk.dies()
    };
    if dies {
        // Not `panic!`: this is no failure, so nothing should be printed.
        resume_unwind(Box::new(Crash));
    }
}

// ---- One month ----

/// Which kinds of trouble a month has. Not all at once every time: some
/// problems only show when nothing else hides them.
#[derive(Debug)]
struct Plan {
    network: bool,
    /// Photos of several MB, now and then. Slow without optimization, so not
    /// in the short set.
    heavy_photos: bool,
    disk_full: bool,
    cache_vanishes: bool,
    sleeps: bool,
    clock_jumps: bool,
    screens_change: bool,
    crashes: bool,
    wallpaper_fails: bool,
    user: bool,
}

struct Month {
    rng: Rng,
    plan: Plan,
    _dir: tempfile::TempDir,
    paths: Paths,
    api: StubApi,
    svc: Option<Service>,
    net: Shared<Net>,
    time: Shared<Time>,
    disk: Shared<Disk>,
    desktop: Shared<Desktop>,
    /// All the screens there are, connected or not.
    all_screens: Vec<Display>,
    /// The settings as saved last.
    config: Config,
    /// Every file in the favorites folder: its size and when it changed.
    favorites: BTreeMap<PathBuf, (u64, SystemTime)>,
    /// Photos the user hid, and whether that is known to be saved.
    hidden: BTreeMap<String, bool>,
    /// When each kind of trouble is over, in seconds awake.
    offline_until: u64,
    full_until: u64,
    refuses_until: u64,
    heavy_until: u64,
    /// The clock is this far off until then.
    clock_off: (i64, u64),
    /// Steps so far. What is late is counted in these: each is a minute, or
    /// more if requests took their time.
    ticks: u64,
    /// The tick since which nothing has stood in the way of a rotation.
    calm_since: u64,
    /// Ticks since the disk was full.
    ticks_with_room: u64,
    /// When the next rotation is due, and the tick at which that changed.
    rotated: (Option<u64>, u64),
    /// The cache folder was deleted and nothing new is on screen yet.
    cache_gone: bool,
    shown_before: BTreeSet<String>,
    /// Sources that failed aren't asked before then.
    quiet_until: HashMap<SourceId, u64>,
    /// Requests, and commands of the user, in the last hour awake.
    busy: VecDeque<(u64, u64, u64)>,
    events: VecDeque<String>,
    counts: BTreeMap<&'static str, u64>,
}

type Checked = Result<(), String>;

macro_rules! ensure {
    ($ok:expr, $($why:tt)+) => {
        if !$ok {
            return Err(format!($($why)+));
        }
    };
}

impl Month {
    fn new(seed: u64, days: u64) -> Self {
        let mut rng = Rng(seed);
        let mut likely = || rng.below(4) > 0;
        let plan = Plan {
            network: likely(),
            heavy_photos: days == 30,
            disk_full: likely(),
            cache_vanishes: likely(),
            sleeps: likely(),
            clock_jumps: likely(),
            screens_change: likely(),
            crashes: likely(),
            wallpaper_fails: likely(),
            user: likely(),
        };
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        let time = Arc::new(Mutex::new(Time {
            wall: START,
            awake: 0,
        }));
        let fine = || ONLINE.iter().map(|&s| (s, Weather::Fine)).collect();
        let net = Arc::new(Mutex::new(Net {
            rng: Rng(rng.next()),
            api: fine(),
            images: fine(),
            offline: false,
            heavy: false,
            pool: rng.pick(&[4, 60, 5000]),
            asked: Vec::new(),
            cut: HashMap::new(),
        }));
        let api = StubApi::start();
        api.answer(Box::new({
            let (net, time) = (net.clone(), time.clone());
            move |request| Some(lock(&net).reply(request, &time))
        }));
        let disk = Arc::new(Mutex::new(Disk {
            saved: true,
            state_file: paths.state_file.clone(),
            ..Disk::default()
        }));
        watch_disk(Some(Box::new({
            let disk = disk.clone();
            move |op, path| {
                if let DiskOp::Write(bytes @ 2..) = op {
                    // A crash in the middle of a write: half of it arrives.
                    let mut disk = lock(&disk);
                    if disk.crash_in == Some(0) && disk.free.is_none() {
                        disk.unsynced.insert(path.to_path_buf());
                        disk.crash_in = Some(1);
                        disk.dies();
                        return Ok(bytes / 2);
                    }
                }
                may_crash(&disk);
                let result = lock(&disk).change(op, path);
                result
            }
        })));
        let at = |id: &str, x, y, w, h| Display {
            x,
            y,
            ..screen(id, w, h)
        };
        let all_screens = vec![
            at("built-in", 0, 0, 64, 40),
            at("left", -48, 0, 48, 27),
            at("tall", 64, 0, 27, 48),
        ];
        let mut month = Self {
            plan,
            _dir: dir,
            paths,
            api,
            svc: None,
            net,
            time,
            disk,
            desktop: Arc::default(),
            all_screens,
            config: Config::default(),
            favorites: BTreeMap::new(),
            hidden: BTreeMap::new(),
            offline_until: 0,
            full_until: 0,
            refuses_until: 0,
            heavy_until: 0,
            clock_off: (0, 0),
            calm_since: 0,
            ticks_with_room: 0,
            ticks: 0,
            rotated: (None, 0),
            cache_gone: false,
            shown_before: BTreeSet::new(),
            quiet_until: HashMap::new(),
            busy: VecDeque::new(),
            events: VecDeque::new(),
            counts: BTreeMap::new(),
            rng,
        };
        lock(&month.desktop).screens = vec![month.all_screens[0].clone()];
        month.config = month.some_config();
        month.config.save(&month.paths.config_file).unwrap();
        for i in 0..4 {
            month.add_favorite(&format!("mine{i}.png"), 100 + i);
        }
        month
    }

    fn some_config(&mut self) -> Config {
        let rng = &mut self.rng;
        let mut sources: Vec<SourceId> = ONLINE.to_vec();
        sources.push(SourceId::Favorites);
        sources.retain(|_| rng.once_in(2));
        if sources.is_empty() {
            sources.push(rng.pick(&ONLINE));
        }
        Config {
            interval_minutes: rng.pick(&[15, 60, 60, 240, 1440]),
            per_display: rng.once_in(2),
            cache_cap_mb: 20,
            ..config(&sources)
        }
    }

    fn add_favorite(&mut self, name: &str, picture_number: u32) {
        let file = self.paths.default_favorites_dir.join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        picture(picture_number, 90, 60).save(&file).unwrap();
        self.favorites.insert(file.clone(), stamp(&file).unwrap());
    }

    fn event(&mut self, name: &'static str, more: impl std::fmt::Debug) {
        *self.counts.entry(name).or_default() += 1;
        let awake = self.awake();
        if self.events.len() == 40 {
            self.events.pop_front();
        }
        self.events.push_back(format!(
            "day {} {:02}:{:02}  {name} {more:?}",
            awake / DAY,
            awake % DAY / HOUR,
            awake % HOUR / MINUTE
        ));
    }

    fn awake(&self) -> u64 {
        lock(&self.time).awake
    }

    fn wall(&self) -> u64 {
        lock(&self.time).wall
    }

    /// Something that may hold up the next rotation, or let a source be asked
    /// again at once: the waits are counted from here.
    fn unsettled(&mut self) {
        self.calm_since = self.ticks;
    }

    // ---- Starting, stopping and stepping ----

    fn open(&mut self) -> Service {
        // Without any screen the app fetches 4K photos: slow, so rarely.
        if lock(&self.desktop).screens.is_empty() && !self.rng.once_in(20) {
            lock(&self.desktop).screens = vec![self.all_screens[0].clone()];
        }
        let hooks = Hooks {
            apply: Box::new({
                let (desktop, disk) = (self.desktop.clone(), self.disk.clone());
                move |layout| {
                    may_crash(&disk);
                    lock(&desktop).apply(layout)?;
                    may_crash(&disk);
                    Ok(())
                }
            }),
            displays: Box::new({
                let desktop = self.desktop.clone();
                move || {
                    let mut desktop = lock(&desktop);
                    if !desktop.screens.is_empty() {
                        desktop.known = desktop.screens.clone();
                    }
                    desktop.screens.clone()
                }
            }),
            notify: Box::new(|_| {}),
        };
        let time = self.time.clone();
        Service::with_http(self.paths.clone(), hooks, self.api.http())
            .expect("the worker starts")
            .with_clock(Box::new(move || lock(&time).wall))
            .with_random(self.rng.next())
    }

    /// Runs `work` on the worker. If the app dies in it, it is started again.
    fn with_worker(&mut self, work: impl FnOnce(&mut Service)) -> Checked {
        lock(&self.disk).unsynced.clear();
        let mut svc = match self.svc.take() {
            Some(svc) => svc,
            None => self.open(),
        };
        match catch_unwind(AssertUnwindSafe(|| work(&mut svc))) {
            Ok(()) => {
                self.svc = Some(svc);
                Ok(())
            }
            Err(e) if e.is::<Crash>() => {
                drop(svc);
                self.after_crash();
                self.start()
            }
            Err(e) => Err(format!("the worker panicked: {}", panic_text(&*e))),
        }
    }

    fn start(&mut self) -> Checked {
        // It doesn't remember which sources it asked.
        self.quiet_until.clear();
        lock(&self.net).asked.clear();
        self.unsettled();
        self.with_worker(Service::start)
    }

    /// What a crash leaves on the disk. If the power went, anything not
    /// synced may be gone.
    fn after_crash(&mut self) {
        let power = self.rng.once_in(2);
        let lost = {
            let mut disk = lock(&self.disk);
            disk.crash_in = None;
            disk.dead = false;
            std::mem::take(&mut disk.unsynced)
        };
        self.event("crash", if power { "and the power went" } else { "" });
        for file in lost.iter().filter(|_| power) {
            if let Ok(file) = File::options().write(true).open(file) {
                let _ = file.set_len(0);
            }
        }
        // It takes a while to start again.
        for folder in [&self.paths.state_file, &self.paths.config_file] {
            for entry in fs::read_dir(folder.parent().unwrap()).unwrap().flatten() {
                if entry.path().extension().is_some_and(|e| e == "tmp") {
                    let file = File::options().write(true).open(entry.path()).unwrap();
                    let then = SystemTime::now() - Duration::from_secs(2 * HOUR);
                    file.set_modified(then).unwrap();
                }
            }
        }
        // Hiding a photo and dying before that is saved is no promise broken.
        self.hidden.retain(|_, saved| *saved);
        lock(&self.disk).saved = true;
    }

    fn run(&mut self, days: u64) -> Checked {
        self.start()?;
        self.check(true)?;
        while self.awake() < days * DAY {
            {
                let mut time = lock(&self.time);
                time.wall += MINUTE;
                time.awake += MINUTE;
            }
            self.ticks += 1;
            STEPS.fetch_add(1, Ordering::Relaxed);
            self.ticks_with_room += 1;
            self.trouble();
            let changes = lock(&self.disk).changes;
            let by_user = self.plan.user && self.rng.once_in(120);
            if by_user {
                self.user()?;
            } else {
                self.with_worker(|svc| svc.handle(Command::Tick))?;
            }
            let quiet = lock(&self.disk).changes == changes && !by_user;
            self.check(!quiet)?;
        }
        Ok(())
    }

    /// Starts and ends trouble.
    fn trouble(&mut self) {
        let now = self.awake();
        if self.plan.network {
            for source in ONLINE {
                for images in [false, true] {
                    if self.rng.once_in(2500) {
                        // Mostly fine, or nothing would ever be fetched.
                        let weather = if self.rng.once_in(2) {
                            Weather::Fine
                        } else {
                            self.rng.pick(&WEATHER)
                        };
                        {
                            let mut net = lock(&self.net);
                            let of = if images {
                                &mut net.images
                            } else {
                                &mut net.api
                            };
                            of.insert(source, weather);
                        }
                        self.event(
                            if images { "image server" } else { "service" },
                            (source, weather),
                        );
                    }
                }
            }
            if self.rng.once_in(4000) {
                self.offline_until = now + self.rng.between(1, 48 * 60) * MINUTE;
                self.event("offline", ());
            }
            if self.rng.once_in(20_000) && self.plan.heavy_photos {
                self.heavy_until = now + DAY;
                self.event("heavy photos", ());
            }
        }
        if self.plan.disk_full && now >= self.full_until && self.rng.once_in(4000) {
            self.full_until = now + self.rng.between(1, 24 * 60) * MINUTE;
            let free = self.rng.pick(&[0, 100, 3_000, 60_000]);
            lock(&self.disk).free = Some(free);
            self.event("disk full", free);
        }
        if now >= self.full_until {
            lock(&self.disk).free = None;
        } else {
            self.ticks_with_room = 0;
            self.unsettled();
        }
        if self.plan.wallpaper_fails && self.rng.once_in(4000) {
            self.refuses_until = now + self.rng.between(1, 10 * 60) * MINUTE;
            self.event("wallpaper call fails", ());
        }
        let refuses = now < self.refuses_until;
        lock(&self.desktop).refuses = refuses;
        if refuses {
            self.unsettled();
        }
        if self.plan.cache_vanishes && self.rng.once_in(8000) {
            let images = self.paths.images_dir.clone();
            if self.rng.once_in(2) {
                let _ = fs::remove_dir_all(&images);
                self.event("cache folder deleted", ());
            } else if let Some(file) = files_in(&images).first() {
                fs::remove_file(file).unwrap();
                self.event("cached file deleted", ());
            }
            self.cache_gone = true;
            self.unsettled();
        }
        if self.plan.sleeps && self.rng.once_in(900) {
            let hours = self.rng.between(1, 60);
            lock(&self.time).wall += hours * HOUR;
            // The network needs a moment after waking up.
            let minutes = self.rng.below(5);
            self.offline_until = self.offline_until.max(now + minutes * MINUTE);
            self.event("sleep", (hours, "hours"));
            self.quiet_until.clear();
        }
        if self.plan.clock_jumps {
            let (off, until) = self.clock_off;
            if off != 0 && now >= until {
                self.turn_clock(-off);
                self.clock_off = (0, 0);
            } else if off == 0 && self.rng.once_in(6000) {
                let far = self.rng.pick(&[5 * MINUTE, 2 * HOUR, 40 * DAY, 700 * DAY]) as i64;
                let off = if self.rng.once_in(2) { far } else { -far };
                self.turn_clock(off);
                self.clock_off = (off, now + self.rng.between(1, 3 * 24 * 60) * MINUTE);
            }
        }
        if self.plan.screens_change && self.rng.once_in(700) {
            let mut screens = self.all_screens.clone();
            screens.retain(|_| self.rng.once_in(2));
            if self.rng.once_in(5) {
                for s in &mut screens {
                    (s.width, s.height, s.x) = (s.height, s.width, s.x + 7);
                }
            }
            let ids: Vec<String> = screens.iter().map(|s| s.id.clone()).collect();
            lock(&self.desktop).screens = screens;
            self.event("screens", ids);
        }
        if self.plan.crashes && self.rng.once_in(600) {
            let after = self.rng.pick(&[3, 12, 60]);
            let after = self.rng.below(after);
            lock(&self.disk).crash_in = Some(after);
        }
        let mut net = lock(&self.net);
        net.offline = now < self.offline_until;
        net.heavy = now < self.heavy_until;
    }

    fn turn_clock(&mut self, by: i64) {
        {
            let mut time = lock(&self.time);
            time.wall = time.wall.saturating_add_signed(by);
        }
        self.event("clock moved by", (by / 60, "minutes"));
        self.quiet_until.clear();
        self.unsettled();
    }

    /// Something the user does.
    fn user(&mut self) -> Checked {
        let current = self.snapshot().current;
        let index = self.rng.below(4) as usize;
        let shown = current.get(index).map(|w| w.id.clone());
        let command = match (self.rng.below(12), shown) {
            (0..=2, _) => Command::Next(None),
            (3..=4, _) => Command::Next(Some(index)),
            (5..=6, Some(id)) => Command::Hide { index, id },
            (7, Some(_)) => Command::Favorite(Some(index)),
            (8, _) => {
                if self.rng.once_in(2) {
                    self.new_settings();
                }
                Command::Reload
            }
            (9, _) => Command::SetPaused(!self.config.paused && self.rng.once_in(3)),
            (10, _) => return self.quit_and_start(),
            (11, _) if self.rng.once_in(4) => Command::ClearHidden,
            (11, _) => match self.snapshot().last_hidden {
                Some(id) => Command::UndoHide { id },
                None => Command::Tick,
            },
            _ => Command::Favorite(None),
        };
        self.event("user", &command);
        self.unsettled();
        self.quiet_until.clear();
        self.with_worker(|svc| svc.handle(command.clone()))?;
        let crashed = self.events.back().is_some_and(|e| e.contains("crash"));
        let after = self.snapshot();
        let saved = lock(&self.disk).saved;
        match command {
            Command::Hide { id, .. } if !crashed => {
                self.hidden.insert(identity(&id), saved);
            }
            Command::UndoHide { id } => {
                self.hidden.remove(&identity(&id));
            }
            Command::ClearHidden => self.hidden.clear(),
            Command::SetPaused(_) => {
                self.config = Config::load_or_create(&self.paths.config_file)
                    .map_err(|e| format!("the settings were lost: {e:#}"))?;
            }
            Command::Favorite(_) => {
                for w in &current {
                    self.saved_favorite(&w.id, after.notice.as_deref());
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Takes a copy that "Save to favorites" made into the books.
    fn saved_favorite(&mut self, id: &str, notice: Option<&str>) {
        if !notice.is_some_and(|n| n.starts_with("Saved")) {
            return;
        }
        for file in files_in(&self.paths.default_favorites_dir) {
            if number(&file.to_string_lossy()).is_some_and(|n| Some(n) == number(id)) {
                // It may only be there whole.
                let name = file.display();
                image::open(&file).unwrap_or_else(|e| panic!("{name}: {e}"));
                let stamp = stamp(&file).unwrap();
                self.favorites.entry(file).or_insert(stamp);
            }
        }
    }

    fn new_settings(&mut self) {
        let config = Config {
            paused: self.config.paused,
            ..self.some_config()
        };
        // The settings screen isn't the worker: it doesn't crash here.
        let crash = lock(&self.disk).crash_in.take();
        if config.save(&self.paths.config_file).is_ok() {
            self.config = config;
        }
        lock(&self.disk).crash_in = crash;
    }

    fn quit_and_start(&mut self) -> Checked {
        self.event("quit and start again", ());
        self.svc = None;
        if !lock(&self.disk).saved {
            // The disk was full until the end; there was nowhere to save it.
            self.hidden.retain(|_, saved| *saved);
            lock(&self.disk).saved = true;
        }
        self.start()
    }

    fn snapshot(&self) -> Snapshot {
        self.svc.as_ref().expect("a worker").snapshot()
    }

    // ---- What must hold after every step ----

    fn check(&mut self, changed: bool) -> Checked {
        let now = self.awake();
        let snap = self.snapshot();
        if let Some(trouble) = lock(&self.desktop).trouble.take() {
            return Err(trouble);
        }
        ensure!(!self.net.is_poisoned(), "the fake services broke down");
        self.check_requests(now, changed)?;
        self.check_schedule(&snap)?;
        self.check_desktop(&snap, changed)?;
        let saved = lock(&self.disk).saved;
        ensure!(
            saved || self.ticks_with_room <= 1,
            "the disk has room again, but the state isn't saved"
        );
        if changed {
            self.check_files(&snap, saved)?;
        }
        Ok(())
    }

    /// No source is asked again before it had its rest, and never too often.
    fn check_requests(&mut self, now: u64, busy: bool) -> Checked {
        let asked = std::mem::take(&mut lock(&self.net).asked);
        let mut refused = Vec::new();
        for source in ONLINE {
            let of = |kind| {
                asked
                    .iter()
                    .filter(move |a| a.source == source && a.kind == kind)
            };
            let batches = of(Kind::Batch).count();
            if let Some(first) = of(Kind::Batch).next() {
                let until = self.quiet_until.get(&source).copied().unwrap_or(0);
                // The clock runs on while the first answer comes.
                ensure!(
                    first.at + 5 >= until,
                    "{source:?} was asked again {} s before its rest was over",
                    until - first.at
                );
            }
            ensure!(batches <= 14, "{batches} requests to {source:?} in a step");
            // An empty reply is odd, but no failure.
            let failed =
                |a: &&Asked| !matches!(a.weather, Weather::Fine | Weather::Slow | Weather::Odd);
            if let Some(last) = of(Kind::Batch).next_back() {
                if of(Kind::Batch).all(|a| failed(&a)) {
                    let weather: Vec<Weather> = of(Kind::Batch).map(|a| a.weather).collect();
                    refused.push((source, weather));
                    let limited = of(Kind::Batch).all(|a| a.weather == Weather::Limited);
                    let rest = if limited { 20 } else { 10 } * MINUTE;
                    self.quiet_until.insert(source, last.at + rest);
                }
            }
            let images = of(Kind::Image).filter(failed).count();
            ensure!(
                images <= 18,
                "{images} photos from {source:?} failed in a step"
            );
        }
        for (source, weather) in refused {
            self.event("refused", (source, weather));
        }
        self.busy
            .push_back((now, asked.len() as u64, u64::from(busy)));
        while self.busy.front().is_some_and(|(at, ..)| at + HOUR < now) {
            self.busy.pop_front();
        }
        let requests: u64 = self.busy.iter().map(|b| b.1).sum();
        let steps: u64 = self.busy.iter().map(|b| b.2).sum();
        ensure!(
            requests <= 100 + 30 * steps,
            "{requests} requests in an hour with {steps} busy steps"
        );
        Ok(())
    }

    /// A rotation that is due comes, however the last one ended.
    fn check_schedule(&mut self, snap: &Snapshot) -> Checked {
        let interval = self.config.interval_minutes * MINUTE;
        if snap.next_rotation_at != self.rotated.0 {
            self.rotated = (snap.next_rotation_at, self.ticks);
        }
        // Favorites fill in for everything else, unless all are hidden.
        let some_favorite = self.favorites.keys().any(|file| {
            let name = file.file_name().unwrap().to_string_lossy().to_string();
            !self.hidden.contains_key(&identity(&format!("fav-{name}")))
        });
        if self.config.paused || !some_favorite {
            self.unsettled();
            return Ok(());
        }
        if let Some(next) = snap.next_rotation_at {
            ensure!(
                next <= self.wall() + interval,
                "the next rotation is {} minutes away",
                (next - self.wall()) / 60
            );
        }
        let since = self.calm_since.max(self.rotated.1);
        ensure!(
            self.ticks <= since + self.config.interval_minutes + LATE,
            "no rotation for {} minutes, with one due every {}; error {:?}",
            self.ticks - since,
            self.config.interval_minutes,
            snap.error
        );
        Ok(())
    }

    /// The wallpaper is there, made for these screens, and none is hidden.
    fn check_desktop(&mut self, snap: &Snapshot, changed: bool) -> Checked {
        let ids: BTreeSet<String> = snap.current.iter().map(|w| w.id.clone()).collect();
        if ids != self.shown_before {
            for id in ids.difference(&self.shown_before) {
                ensure!(
                    !self.hidden.contains_key(&identity(id)),
                    "{id} is hidden but was shown again"
                );
            }
            self.shown_before = ids;
        }
        let desktop = lock(&self.desktop);
        let Some(shown) = &desktop.shown else {
            return Ok(());
        };
        let files = files_of(shown);
        let missing = files.iter().find(|f| !f.exists());
        if let Some(file) = missing {
            ensure!(
                self.cache_gone,
                "the photo on screen was deleted: {}",
                file.display()
            );
            return Ok(());
        }
        self.cache_gone = false;
        for file in files.iter().filter(|_| changed) {
            // GNOME reads the file again when it likes.
            if let Err(e) = image::open(file) {
                return Err(format!("{} on screen is broken: {e}", file.display()));
            }
        }
        ensure!(
            desktop.refuses
                || desktop.screens.is_empty()
                || same_displays(&desktop.placed_for, &desktop.screens)
                || self.calm_since + LATE > self.ticks,
            "the wallpaper wasn't placed for the screens there are now"
        );
        Ok(())
    }

    fn check_files(&mut self, snap: &Snapshot, saved: bool) -> Checked {
        let size = |file: &PathBuf| fs::metadata(file).map_or(0, |m| m.len());
        let text = fs::read(&self.paths.state_file).unwrap_or_default();
        let state = match serde_json::from_slice::<State>(&text) {
            Ok(state) => state,
            Err(_) if !saved => State::default(),
            Err(e) => return Err(format!("the saved state is broken: {e}")),
        };
        let current: BTreeSet<PathBuf> = {
            let layout = self.svc.as_ref().and_then(Service::current_layout);
            let shown = layout.iter().flat_map(files_of);
            let state = state.current.iter().flat_map(|s| s.files());
            shown.chain(state.map(Path::to_path_buf)).collect()
        };
        let in_doubt = &state.maybe_shown;
        for file in &current {
            // Favorites were copied from an earlier download, and stitched
            // images are made from the others.
            let name = file.file_name().unwrap().to_string_lossy();
            let cut = number(&name).and_then(|n| lock(&self.net).cut.get(&n).copied());
            let (Some(cut), Ok((_, written))) = (cut, stamp(file)) else {
                continue;
            };
            ensure!(
                name.starts_with("fav-") || name.starts_with("span-") || written < cut,
                "{name} is on screen, but only a part of it"
            );
        }
        let cached = files_in(&self.paths.images_dir);
        if saved {
            let next: Vec<PathBuf> = state
                .next
                .iter()
                .flat_map(|s| s.files().map(Path::to_path_buf))
                .collect();
            for file in &cached {
                ensure!(
                    current.contains(file) || next.contains(file) || in_doubt.contains(file),
                    "{} is in the cache but not in use",
                    file.display()
                );
            }
            for (id, kept) in &mut self.hidden {
                let there = state.hidden.iter().any(|h| identity(&h.id) == *id);
                ensure!(there, "{id} was hidden, but that is forgotten");
                *kept = true;
            }
            // One that the app saved just before it died counts too.
            for photo in &state.hidden {
                self.hidden.entry(identity(&photo.id)).or_insert(true);
            }
        }
        let total: u64 = cached.iter().map(size).sum();
        let in_use: u64 = current.iter().chain(in_doubt).map(size).sum();
        ensure!(
            total <= self.config.cache_cap_bytes().max(in_use),
            "the cache holds {total} bytes, {in_use} of them on screen; error {:?}",
            snap.error
        );
        for (file, before) in &self.favorites {
            ensure!(
                stamp(file).is_ok_and(|now| now == *before),
                "the favorite {} is lost or changed",
                file.display()
            );
        }
        let settings = Config::load_or_create(&self.paths.config_file)
            .map_err(|e| format!("the settings can't be read: {e:#}"))?;
        ensure!(
            settings.same_source(&self.config)
                && settings.interval_minutes == self.config.interval_minutes
                && settings.keys(false) == self.config.keys(false),
            "the settings were lost"
        );
        self.config.paused = settings.paused;
        // One may be there from a crash; more means nobody clears them away.
        for file in [&self.paths.state_file, &self.paths.config_file] {
            let left = files_in(file.parent().unwrap())
                .into_iter()
                .filter(|f| f.extension().is_some_and(|e| e == "tmp"))
                .count();
            ensure!(left <= 1, "{left} temporary files next to {file:?}");
        }
        ensure!(size(&self.paths.log_file) < 600 * 1024, "the log grows");
        Ok(())
    }

    /// What led to a failure.
    fn story(&self) -> String {
        let mut text = format!("{:?}\n{:?}\n", self.plan, self.config.sources);
        for event in &self.events {
            let _ = writeln!(text, "  {event}");
        }
        let log = fs::read_to_string(&self.paths.log_file).unwrap_or_default();
        let lines: Vec<&str> = log.lines().collect();
        text.push_str("The end of the log:\n");
        for line in &lines[lines.len().saturating_sub(25)..] {
            let _ = writeln!(text, "  {line}");
        }
        text
    }
}

impl Desktop {
    fn apply(&mut self, layout: &Layout) -> anyhow::Result<()> {
        if self.refuses {
            anyhow::bail!("the system refused the wallpaper");
        }
        for file in files_of(layout) {
            if let Err(e) = image::open(&file) {
                self.trouble
                    .get_or_insert(format!("{} was set: {e}", file.display()));
            }
        }
        self.shown = Some(layout.clone());
        self.placed_for = self.known.clone();
        Ok(())
    }
}

/// The size of a file and when it changed.
fn stamp(file: &Path) -> io::Result<(u64, SystemTime)> {
    let meta = fs::metadata(file)?;
    Ok((meta.len(), meta.modified()?))
}

fn files_in(folder: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    files.sort();
    files
}

fn panic_text(e: &(dyn Any + Send)) -> String {
    let text = e.downcast_ref::<String>().cloned();
    text.or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

/// Runs the first `days` of the month of `seed` and returns what happened.
fn month(seed: u64, days: u64) -> Result<BTreeMap<&'static str, u64>, String> {
    let mut month = Month::new(seed, days);
    let result = month.run(days);
    watch_disk(None);
    result.map_err(|why| {
        let awake = month.awake();
        format!(
            "{why}\nseed {seed}, day {} {:02}:{:02}; run it again with\n  \
             ROUGH_SEED={seed} ROUGH_MONTHS=1 cargo test -p rotator-core --test rough_month\n{}",
            awake / DAY,
            awake % DAY / HOUR,
            awake % HOUR / MINUTE,
            month.story()
        )
    })?;
    Ok(month.counts)
}

/// As [`month`], but one that is stuck, or far too slow, fails too.
fn month_in_time(seed: u64, days: u64) -> Result<BTreeMap<&'static str, u64>, String> {
    // Three days take a few seconds and a month up to a minute.
    let limit = Duration::from_secs(if days == 30 { 900 } else { 60 });
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || tx.send(month(seed, days)));
    match rx.recv_timeout(limit) {
        Ok(result) => result,
        Err(RecvTimeoutError::Disconnected) => {
            resume_unwind(worker.join().expect_err("it sends or panics"))
        }
        Err(RecvTimeoutError::Timeout) => Err(format!(
            "seed {seed} is not done after {limit:?}: at step {} and request {}",
            STEPS.load(Ordering::Relaxed),
            REQUESTS.load(Ordering::Relaxed),
        )),
    }
}

#[test]
fn rough_months_never_stop_the_rotation() {
    let number = |name| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    let first = number("ROUGH_SEED").unwrap_or(2);
    // Without a number of months: a few days of each of five, for every run of
    // the tests.
    let (months, days) = match number("ROUGH_MONTHS") {
        Some(months) => (months, 30),
        None => (5, 3),
    };
    let mut counts: BTreeMap<&str, u64> = BTreeMap::new();
    let mut failed = Vec::new();
    for seed in first..first + months {
        let began = Instant::now();
        let result = month_in_time(seed, days);
        println!("month {seed}: {:.1} s", began.elapsed().as_secs_f32());
        match result {
            Ok(more) => {
                for (what, n) in more {
                    *counts.entry(what).or_default() += n;
                }
            }
            Err(why) => {
                println!("MONTH FAILED: {why}");
                failed.push(seed);
            }
        }
    }
    let (steps, requests) = (
        STEPS.load(Ordering::Relaxed),
        REQUESTS.load(Ordering::Relaxed),
    );
    println!("{steps} steps, {requests} requests");
    println!("{months} months of {days} days from seed {first}: {counts:?}");
    // About one every ten minutes; far fewer mean that little was tested.
    assert!(
        requests > steps / 100,
        "{requests} requests in {steps} steps"
    );
    assert!(failed.is_empty(), "these seeds failed: {failed:?}");
}
