# Wallpaper Rotator

A tray app for macOS, Windows and Ubuntu GNOME that sets a new photo as the desktop wallpaper on a schedule, from Unsplash, Pexels, Wallhaven, Bing and Wikimedia Commons, or your own favorites, and **never lets its image cache grow**.

Other rotators save every photo they cycle through. This one keeps only the wallpaper in use and the next one, downloaded ahead so "Next" is instant (one photo each, or one per display). Everything else in its cache folder is deleted after each rotation, and a hard size cap (200 MB by default) backs that up. Photos you want to keep go to a separate favorites folder that cleanup never touches.

## Features

- Rotates hourly, every 6 hours, daily (default), weekly, or only on request.
- Mixes photo sources, and fills in from the others when one is rate-limited or offline (see below).
- One search ("mountains") for Unsplash, Pexels and Wallhaven, plus Unsplash topics (default: `wallpapers`), public collections or one photographer's photos.
- Every photo is cropped to your screen's resolution instead of keeping the multi-MB original.
- Optional different photo on each display, each downloaded and cropped to that display's own physical pixels (its logical size times its scale factor, so a Retina panel and a 1x external monitor each get a sharp photo of their own shape). With it off, one photo covers every display: it is sized to the widest width and the tallest height of any display, in physical pixels, and each display crops it to fill. The popover's refresh button then changes only the display you're viewing; the tray menu's "Next wallpaper" and the schedule change them all.
- Tray popover: preview, location, next, save to favorites, open the favorites folder (also in Settings beside "My favorites"), photographer credit, settings.
- **Never show this again:** one click in the popover replaces the photo on screen (only the display you're viewing) and keeps that photo from ever being picked again, with Undo until the popover closes. Files in your favorites folder are never deleted; rotation just skips them. Settings → Rotation shows how many photos are hidden and clears the list.
- Starts at login (release builds).

## Setup

Tick the photo sources you want in Settings (it opens on first run). Wallhaven, Photo of the day and My favorites work without a key.

Settings opens on its own only while none of the ticked sources can supply a photo (an Unsplash or Pexels source with no key). During setup it reopens on Settings with your unsaved changes kept. Otherwise the popover always opens on the wallpaper, from the tray icon or the menu's **Show**, and Settings changes you didn't save are dropped, as Cancel does.

For the sources that need a key:

- **Unsplash:** create a free app at <https://unsplash.com/developers> and paste its **Access Key**, or set `UNSPLASH_ACCESS_KEY`. Demo keys allow 50 requests an hour; Unsplash raises that to 5,000 for free once you apply for production access on the app's page.
- **Pexels:** get a free key at <https://www.pexels.com/api/> and paste it, or set `PEXELS_API_KEY`. About 200 requests an hour.

In Settings → More sources, paste Unsplash collection URLs or comma-separated IDs, and optionally an `@photographer` or profile URL. Unsplash uses one of these at a time: Search wins over collections, collections over the photographer, and the photographer over topics (Unsplash ignores collections and topics when a photographer is sent). Settings says when a saved photographer is being ignored. Clearing them restores topics.

## Photo sources

| Source | Key | Limits | Notes |
| --- | --- | --- | --- |
| Unsplash | yes | 50/hour (demo) | Server-side crop. Each photo you get is reported to Unsplash, as its terms require. |
| Pexels | yes | about 200/hour | Server-side crop. Random page of a search, or curated photos. |
| Wallhaven | no | 45/minute | Only the general category, safe for work, landscape, at least your screen size. User uploads with unclear copyright: personal use. |
| Photo of the day | no | | Bing's last 8 daily images (4K, licensed stock: personal use) and the last 5 days of Wikimedia Commons' Picture of the Day (free licenses, credited with the license). NASA's APOD feed is left out: in October 2026 it returned a NASA logo for every day. |
| My favorites | no | none | Your `Wallpaper Favorites` folder, in shuffled order. Originals are never moved or changed. |

How the mix works:
- Each photo comes from a randomly picked ticked source.
- Each source's answer is a batch (up to 30 for Unsplash), kept in a queue, so most rotations need no search request. Unsplash's required download report still counts.
- A source that fails rests for 10 minutes, or 20 after a rate limit, and the popover says what filled in, for example "Unsplash is rate-limited, so this one is from Pexels". Photos it already has in its queue are used first.
- Photos you hid are skipped in every batch. The list holds the last 2,000, by source and photo ID; a photo and the copy "Save to Favorites" made of it count as one. A source that offers only hidden photos rests for 10 minutes like one that failed.
- A photo that looks almost the same as one of the last 200 is passed over, even from another source, at another size or cropped to another screen. The app looks at up to three photos per rotation, while downloading ahead, and if all look familiar it uses the one whose look-alike was longest ago. Favorites are never passed over. Only a fingerprint of 19 bytes per photo is kept, no image.
- If every ticked source is resting, your favorites fill in, even if they aren't ticked.

## Install

One command per system. The installer checks your machine and which dependencies are already there, installs only what's missing, then installs the latest release. **Run the same command again to update.**

**macOS (one app for Apple silicon and Intel):**
```sh
curl -fsSL https://raw.githubusercontent.com/dflippojr/wallpaper-rotator/main/install.sh | bash
```

**Ubuntu GNOME** (stock Ubuntu has `wget`, not `curl`):
```sh
wget -qO- https://raw.githubusercontent.com/dflippojr/wallpaper-rotator/main/install.sh | bash
```

**Windows 10 or 11** (PowerShell):
```powershell
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/dflippojr/wallpaper-rotator/main/install.ps1)))
```

Then add your Unsplash key (see Setup above): click the tray or menu-bar icon (on GNOME choose **Show**), then the gear.

### What the installer does

| Machine | It installs |
| --- | --- |
| Mac (Apple silicon or Intel) | the universal `.dmg`'s app into `/Applications` |
| Ubuntu 22.04+ / Debian 12+, x86_64 or arm64 | the `.deb` with apt; the package lists are only refreshed if a library is missing |
| Other x86_64 Linux | the AppImage in `~/.local/bin`, plus a menu entry |
| Older Linux, or ARM without apt | a build from source (apt-based only): installs only the missing build packages, builds with `cargo` (no link-time optimization, so it's quicker) and installs into `~/.local/bin` with a menu entry |
| Windows 10/11 x64 (ARM64 runs it emulated) | the setup `.exe`, silently, for the current user; it adds WebView2 if missing |
| WSL | nothing: WSL has no desktop of its own. Install on Windows instead. |

Before installing, the app is stopped if it's running, and it's started again afterwards. Your settings and favorites are kept.

The installer shows one progress bar. The download stage fills as bytes arrive, and slow steps such as apt show a seconds counter. The details go to a log, `wallpaper-rotator-install.log` in your temp folder, and its path is printed if something fails. On Ubuntu it asks for your `sudo` password once, before the bar starts.

Options:
- **macOS and Linux:** end the command with `| bash -s -- --dry-run` instead of `| bash`.
  - `--dry-run` reports what it finds and would do, without changing anything.
  - `--verbose` prints every check and command instead of the progress bar. This is also the default when the output isn't a terminal.
  - `--force` reinstalls the same version, or continues on a desktop other than GNOME.
  - `--from-source` builds locally.
  - `--version v0.2.0` picks a release.
- **Windows:** add `-DryRun` after the last parenthesis. `-Verbose`, `-Force` and `-Version v0.2.0` also work.

From a clone of the repo, run `bash install.sh` or `powershell -ExecutionPolicy Bypass -File install.ps1`.

### Uninstall

The same scripts remove the app, its start-at-login entry and its cache:

- **macOS / Linux:** `curl -fsSL https://raw.githubusercontent.com/dflippojr/wallpaper-rotator/main/install.sh | bash -s -- --uninstall` (or `wget -qO-` on Ubuntu).
- **Windows:** `& ([scriptblock]::Create((irm https://raw.githubusercontent.com/dflippojr/wallpaper-rotator/main/install.ps1))) -Uninstall`

What it removes:
- **Your settings and keys** stay, in case you reinstall. Add `--purge` (`-Purge` on Windows) to remove them too.
- **The favorites folder** is never touched.
- **On GNOME**, the desktop background goes back to the default, since the cached photo is deleted.
- **`--dry-run`** shows what would be removed.

## Manual install on Ubuntu (GNOME)

This is what the installer automates. Use it if the installer fails. Tested on Ubuntu 24.04; run these in order in a terminal:

1. Check that this is a real GNOME desktop and not WSL. The kernel line must not contain `microsoft`, and the second line should include `GNOME`:
   ```sh
   uname -r; echo "$XDG_CURRENT_DESKTOP"
   ```
2. Install the build tools and libraries:
   ```sh
   sudo apt update
   sudo apt install -y build-essential curl git libwebkit2gtk-4.1-dev \
     libayatana-appindicator3-dev librsvg2-dev libssl-dev libxdo-dev
   ```
3. Install Rust. It should end with "Rust is installed now. Great!":
   ```sh
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
   ```
   Don't use `sudo apt install cargo`: Ubuntu's Rust is too old for Tauri 2.
4. Load Rust into this terminal (new terminals do this automatically):
   ```sh
   source "$HOME/.cargo/env"
   ```
5. Check that it worked. If this says `command not found`, step 3 failed; rerun it and read its output:
   ```sh
   cargo --version
   ```
6. Download the code:
   ```sh
   git clone https://github.com/dflippojr/wallpaper-rotator.git ~/wallpaper-rotator
   cd ~/wallpaper-rotator
   ```
7. Install the Tauri build tool. It compiles from source, which takes a few minutes:
   ```sh
   cargo install tauri-cli --version "$(bash scripts/tauri-cli-version.sh)" --locked
   ```
8. Build the installer package:
   ```sh
   (cd app && cargo tauri build --bundles deb)
   ```
9. Install it:
    ```sh
    sudo apt install -y ./target/release/bundle/deb/*.deb
    ```
10. Start it from Activities (search for "Wallpaper Rotator"), or from the terminal:
    ```sh
    wallpaper-rotator &
    ```
11. Click the new icon in the top bar, choose **Show**, open Settings (the gear) and paste your Unsplash access key (see Setup above). The first wallpaper arrives within a few seconds.

To update later:
```sh
cd ~/wallpaper-rotator && git pull
(cd app && cargo tauri build --bundles deb)
sudo apt install -y ./target/release/bundle/deb/*.deb
```
Then quit the app from its menu and start it again.

To uninstall: `sudo apt remove wallpaper-rotator`. Your settings stay in `~/.config`, and favorites in `~/Pictures/Wallpaper Favorites`.

The top-bar icon needs the AppIndicator extension. Ubuntu ships it turned on. On other GNOME distributions, install "AppIndicator and KStatusNotifierItem Support".

## Build

Needs Rust (stable) plus the Tauri prerequisites for your platform:

- **macOS:** Xcode Command Line Tools.
- **Windows:** Visual Studio 2022 Build Tools with the C++ workload; WebView2 (built into Windows 11).
- **Ubuntu:** the packages in step 2 of [Manual install on Ubuntu](#manual-install-on-ubuntu-gnome).

```sh
cargo test --workspace          # core tests
cargo run -p wallpaper-rotator  # run the tray app (debug)
cargo build --release -p wallpaper-rotator
```

Before opening a PR, run the same checks CI runs: `scripts/check.sh` (or `scripts\check.ps1` on Windows). [AGENTS.md](AGENTS.md) explains how to prove a change works.

For an installable bundle (`.app`/`.dmg`, `.msi`, `.deb`), install the Tauri CLI version named in [`scripts/tauri-cli/package.json`](scripts/tauri-cli/package.json) (in Bash: `cargo install tauri-cli --version "$(bash scripts/tauri-cli-version.sh)" --locked`) and run `cargo tauri build` inside `app/`.

The headless CLI is handy for testing: `cargo run -p rotator-core --bin wallpaper-rotator-cli -- rotate` (also `hide`, `clear-hidden`, `status`, `cleanup`, `displays`, `paths`). `hide` never shows the current photo again and rotates; with a photo on each display, name one with `--display N`. `clear-hidden` empties the list. Use `rotate --dry-run` or `hide --dry-run` to print `would set <layout>` instead of applying the desktop wallpaper; it still fetches photos and updates the state and cache. `ROTATOR_SIZE=320x200` overrides the detected display size. Set `WALLPAPER_ROTATOR_HOME` to a separate root to keep the CLI and tray app's config, state, log, images and default favorites there (`paths` prints all five paths). Don't run `rotate`, `hide` (including dry runs) or `clear-hidden` while the tray app manages the same root.

### Popover and real-app checks

The committed popover suite runs `npx playwright test --workers=1` after
`npm ci` and `npx playwright install --with-deps chromium webkit` (Node.js 22+).
It checks the actual UI at 340 by 452 with recorded fake Tauri IPC in Chromium
and WebKit, in light and dark modes.

`npm run test:app` drives the real debug tray app through `tauri-driver`,
opens the popover and clicks Refresh using only bundled synthetic favorites in
a temporary home. **It changes the desktop wallpaper**; quit your tray app and
use a disposable session. The journey reuses the OS read-back helper from the
opt-in wallpaper tests to confirm the initial and refreshed photos independently of app state, checks
live state/CLI status and error-free app logs, then restores the original
wallpaper after the app exits (including on assertion failures).

Direct `tauri-driver` supports Windows (matching Edge WebDriver) and Linux
(WebKitWebDriver under Xvfb), **not macOS**. Playwright WebKit tests are renderer
checks and do not verify the native Mac app. Both suites are required CI jobs.
See [AGENTS.md](AGENTS.md#popover-and-real-app-journeys) for complete build, driver,
Windows/Linux commands, diagnostic artifacts and the deliberate-break proof.

### Photo sources against the real APIs

The source tests parse replies recorded from the real APIs, in `crates/core/tests/fixtures/sources/`. To record them again:

```sh
cargo run -p rotator-core --bin record-fixtures              # every source you have keys for
cargo run -p rotator-core --bin record-fixtures -- wallhaven # or only some
```

It sends the app's own requests, keeps the first 4 photos of each list, drops fields about the key's account, checks the result with the app's parser, and refuses to record a reply that contains a key. Keys come from `UNSPLASH_ACCESS_KEY` and `PEXELS_API_KEY`, else from the app's settings. Its messages and errors, and the live check's report and issue, have keys and other credentials (`client_id=`, `api_key=`, `Authorization` values) replaced with `[redacted]`. Review the diff before committing. The Pexels fixtures are still hand-written until they are recorded with a key.

The [Live sources](.github/workflows/live-sources.yml) workflow runs nightly and on demand, never on pull requests. For each source it makes one real request through the app's code, checks a photo comes back with a credit and a download URL, then downloads that image and checks it decodes at least 1920 wide and 1080 high. For Unsplash it also reports the download, as the app does. Unsplash and Pexels run only when the `UNSPLASH_ACCESS_KEY` and `PEXELS_API_KEY` repository secrets exist; otherwise the job summary warns "NOT VERIFIED". A failure opens (or updates) one `bug` issue naming the source, the HTTP status and the field that failed. Run it locally with `cargo run -p rotator-core --bin live-sources`.

## Releasing

The installers fetch the files attached to the latest GitHub release. To publish a new version:

1. Bump `version` in `Cargo.toml` and `app/tauri.conf.json`, and commit.
2. Tag and push:
   ```sh
   git tag v0.3.0 && git push origin v0.3.0
   ```
   The **Release** workflow checks that the tag matches the version, then builds all the installers and uploads them to a draft release:
   - the `.deb` and AppImage on Ubuntu 22.04, so they run on 22.04 and later
   - an arm64 `.deb`
   - a universal `.dmg`
   - the Windows setup `.exe`

   Fresh hosted Ubuntu, macOS and Windows runners install those draft assets, launch the app for 20 seconds without API keys, run the bundled CLI, inspect logs, and uninstall with purge. Linux checks the .deb and AppImage independently. A failed build or smoke leaves the release in draft; publication depends on both. Each OS uploads CLI, launch and purge evidence.

To build the installers by hand instead, use `scripts/build-release.sh linux|windows|macos`. Linux and Windows build in Docker (Windows is cross-built, so no MSVC is needed); the macOS build runs on a Mac. Then publish with `gh release create vX.Y.Z dist/*`.

The same **Release** workflow builds fresh installers weekly from `main` and on manual dispatch without publishing. A weekly failure opens or updates a `bug` issue with the run link. To prove the failure gate on a development branch, temporarily commit a failing smoke assertion, dispatch the workflow and confirm that `passed-without-publishing` is skipped; then revert that commit and dispatch again to confirm all smoke legs pass. The smoke job timeout is 15 minutes per OS.

The standalone smoke scripts are destructive: run them only on a fresh disposable VM. They refuse machines outside hosted runners unless `SMOKE_DISPOSABLE=1` is explicitly set. Never run them on your desktop or the owner's MacBook. On Linux run `xvfb-run -a dbus-run-session -- bash scripts/smoke-installed.sh dist`; on a disposable Mac run `bash scripts/smoke-installed.sh dist`; on Windows use `powershell -ExecutionPolicy Bypass -File scripts/smoke-installed.ps1 -Assets dist`. The machine needs no API keys and must have no existing app/config. The default favorites path must stay absent; existing favorites are never purged. A fresh no-key startup may produce no application log, which the evidence records explicitly.

Release builds use `scripts/prepare-bundle-cli.sh` and `app/tauri.bundle.conf.json` to include the CLI as a Tauri sidecar. `scripts/build-release.sh` does both automatically; the normal development configuration does not require a prebuilt sidecar.

`scripts/collect-installers.sh <bundle-dir> <dist-dir>` copies the installers out of Tauri's bundle folder into a new directory. It takes only files directly in a format's folder (such as `appimage/`), because Tauri CLI 2.13 and later keeps build tools that are AppImages themselves in `appimage/tools/`.

### Tauri CLI version

`scripts/tauri-cli/package.json` is the one place that names the Tauri CLI version. The Release workflow installs from it, and `scripts/build-release.sh` (for the Docker image) and `install.sh` read it through `scripts/tauri-cli-version.sh`. `scripts/test-release-smoke.sh` fails when one of them uses anything else. On a Mac, `scripts/build-release.sh macos` runs the `cargo tauri` you have installed. It stops and prints the install command when that is another version or missing.

Dependabot looks for a new 2.x version weekly and opens a pull request that changes that folder. A pull request that changes the folder starts the **Release** workflow, which builds the installers and runs the installer smoke test on all three OSes, with a read-only token and without publishing. It isn't a required check, so wait for its smoke jobs to pass before merging.

### cargo-xwin version

`scripts/build-release.sh windows` cross-builds with `cargo-xwin`. Its version is written only in `scripts/Dockerfile.build`. The **Release** workflow builds on Windows itself and doesn't use it.

Dependabot doesn't see this version, because it doesn't read `cargo install` lines in a Dockerfile, so nothing announces a new one. Before you build the Windows installer by hand, compare it with the newest on [crates.io](https://crates.io/crates/cargo-xwin) (`cargo search cargo-xwin --limit 1`). To move to a new version, change that line and run `scripts/build-release.sh windows`.

### Rust version in the build image

`scripts/build-release.sh linux` and `windows` build with the Rust in the Docker image. Its version is written only in `scripts/Dockerfile.build`, and `scripts/test-release-smoke.sh` fails when that isn't one exact version. The **Release** workflow doesn't use it: it installs the newest stable Rust each time it runs, so the two are the same only until the next Rust release.

Dependabot doesn't see this version either. Before you build an installer by hand, compare it with the newest stable on the [Rust blog](https://blog.rust-lang.org/releases/). To move to a new version, change it in that file and run `scripts/build-release.sh linux` and `scripts/build-release.sh windows`: the first build with a new version also compiles `cargo-xwin` and the Tauri CLI with it.

### Branch ruleset

The ruleset for `main` requires a pull request and the status checks `gate` (from `ci.yml`) and `gate-guard`, both from GitHub Actions. `gate-guard` is the check run that `.github/workflows/gate-guard-target.yml` posts from `main` under `pull_request_target`. A pull request can't rewrite it, and it counts the owner's `gate-change-approved` label only when the label was applied after the newest push.

## How it works

| Piece | Where |
| --- | --- |
| Photo sources (Unsplash, Pexels, Wallhaven, Bing + Commons, favorites) and cropping | `crates/core/src/source/` |
| HTTP, downloads, rate-limit detection | `crates/core/src/net.rs` |
| Cache rules: keep current + next, cap, never touch other files | `crates/core/src/store.rs` |
| Fingerprints of recent photos, to pass over look-alikes | `crates/core/src/similar.rs` |
| Rotation worker: schedule, prefetch, source mixing, queues, fallback, favorites | `crates/core/src/service.rs` |
| Wallpaper setters: `IDesktopWallpaper` (Windows), `NSWorkspace` (macOS), `gsettings` (GNOME) | `crates/core/src/wallpaper/` |
| Tray, popover window, commands | `app/src/main.rs`, `ui/` |

Files live in the platform folders (`wallpaper-rotator-cli paths` prints them): config TOML in the config folder, state and a size-capped log in the data folder, images in the cache folder, favorites in `Pictures/Wallpaper Favorites`.

### Platform notes

- **macOS** sets wallpapers per Space. When you switch to a Space still showing an older photo from the cache, the app switches it to the current one.
- **GNOME** has no click events for tray icons, so the tray icon opens a menu (Show, Next, Save to favorites, Pause, Quit). Ubuntu's AppIndicator extension, on by default, shows it. GNOME has a single wallpaper for all monitors, so with a photo per display the app stitches them into one image laid out like your monitors and sets it as "spanned". The stitched image is drawn at the highest scale factor of any monitor; a lower-scale monitor's photo is scaled up evenly there and GNOME scales it back down to that monitor's pixels.
- **Per display:** bigger displays pick first, each taking the queued photo that covers it best (asking its source for a new batch when none fits well). When monitors come or go, or a display's resolution or scale changes, the current photos are re-placed (a new display borrows one) and the next rotation fetches photos sized for the new layout. This holds for the one shared photo too (per-display off, or a single display): a photo prefetched at the old size is not used. `wallpaper-rotator-cli displays` lists each display's physical size and scale factor; on GNOME it asks GNOME's display service (Mutter), which knows fractional scales such as 150 %. The tray app uses the same list, and falls back to GTK's monitors (whole scales only) on a Linux desktop without Mutter. The app's log records the list whenever it changes.
- **Windows** copies the wallpaper into its own cache, so deleting old files is always safe.

### API terms

- **Unsplash:** the app hotlinks Unsplash's preview image, calls each photo's `download_location` when it becomes your wallpaper, and credits the photographer and Unsplash with links.
- **Pexels:** credits the photographer and Pexels with links.
- **Wikimedia Commons:** credits the author and license.
- **Bing and Wallhaven:** these images are for personal use.
