#!/usr/bin/env bash
# Regression checks without installing software or launching a desktop app.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$root/.verify"
scratch=$(mktemp -d "$root/.verify/smoke.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
failures=0

# Exercise the actual log inspector with no rotator.log, as on a fresh startup.
sed -n '/^inspect_log() {$/,/^}$/p' "$root/scripts/smoke-installed.sh" > "$scratch/inspect.sh"
check_log() {
  local output=$1 expected=$2 result=0
  printf '%s\n' "$output" > "$scratch/test-output.log"
  bash -c 'set -euo pipefail; source "$1"; evidence=$2; kind=test; log="$2/absent.log"; inspect_log' \
    _ "$scratch/inspect.sh" "$scratch" > "$scratch/result.txt" 2>&1 || result=$?
  if [ "$result" = "$expected" ]; then
    printf 'PASS: launch output %s (exit %s)\n' "$output" "$result"
  else
    printf 'FAIL: launch output %s: expected exit %s, got %s\n' "$output" "$expected" "$result"
    cat "$scratch/result.txt"
    failures=$((failures + 1))
  fi
}
check_log 'startup ready' 0
check_log 'failed to initialize tray' 1
check_log 'Gtk-ERROR: initialization failed' 1

# Mock only the compiler tools; run the real preparer in an isolated tree.
mkdir -p "$scratch/project/scripts" "$scratch/bin"
cp "$root/scripts/prepare-bundle-cli.sh" "$scratch/project/scripts/"
cat > "$scratch/bin/cargo" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
while [ "$1" != --target ]; do shift; done
triple=$2
mkdir -p "target/$triple/release"
printf '%s\n' "$triple" > "target/$triple/release/wallpaper-rotator-cli"
MOCK
cat > "$scratch/bin/lipo" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
while [ "$1" != -output ]; do shift; done
printf 'universal\n' > "$2"
MOCK
chmod +x "$scratch/bin/cargo" "$scratch/bin/lipo"
PATH="$scratch/bin:$PATH" CARGO_TARGET_DIR=target bash "$scratch/project/scripts/prepare-bundle-cli.sh" universal-apple-darwin
for triple in aarch64-apple-darwin x86_64-apple-darwin universal-apple-darwin; do
  if [ -s "$scratch/project/app/binaries/wallpaper-rotator-cli-$triple" ]; then
    printf 'PASS: prepared %s sidecar\n' "$triple"
  else
    printf 'FAIL: missing %s sidecar needed by Tauri\n' "$triple"
    failures=$((failures + 1))
  fi
done

# Collect a bundle tree laid out as Tauri CLI 2.13 leaves it, then look the
# installers up with the smoke script's own one_asset. CLI 2.13 keeps
# linuxdeploy, which is an AppImage itself, in appimage/tools (#104).
sed -n '/^one_asset() {$/,/^}$/p' "$root/scripts/smoke-installed.sh" > "$scratch/one-asset.sh"
check_asset() { # $1 = dist directory, $2 = glob, $3 = expected file name, or none
  local found result=0
  found=$(bash -c 'set -euo pipefail; source "$1"; assets=$2; one_asset "$3"' \
    _ "$scratch/one-asset.sh" "$1" "$2" 2> "$scratch/result.txt") || result=$?
  if [ "$3" != none ] && [ "$result" = 0 ] && [ "$found" = "$1/$3" ]; then
    printf 'PASS: %s finds only %s\n' "$2" "$3"
  elif [ "$3" = none ] && [ "$result" = 1 ] && grep -qF "Expected exactly one $2" "$scratch/result.txt"; then
    printf 'PASS: %s is refused in %s\n' "$2" "${1##*/}"
  else
    printf 'FAIL: %s in %s: expected %s, got "%s" (exit %s)\n' "$2" "${1##*/}" "$3" "$found" "$result"
    cat "$scratch/result.txt"
    ls "$1"
    failures=$((failures + 1))
  fi
}
bundle="$scratch/bundle"
mkdir -p "$bundle/deb" "$bundle/appimage/tools" "$bundle/dmg" "$bundle/nsis"
for file in 'deb/Wallpaper Rotator_1.0.0_amd64.deb' \
  'appimage/Wallpaper Rotator_1.0.0_amd64.AppImage' \
  appimage/tools/linuxdeploy-07333c6-x86_64.AppImage \
  appimage/tools/linuxdeploy-plugin-appimage.AppImage \
  'dmg/Wallpaper Rotator_1.0.0_universal.dmg' \
  'nsis/Wallpaper Rotator_1.0.0_x64-setup.exe'; do
  printf 'mock\n' > "$bundle/$file"
done
collect() { bash "$root/scripts/collect-installers.sh" "$bundle" "$scratch/$1" > /dev/null; }
collect dist
check_asset "$scratch/dist" '*amd64.deb' Wallpaper-Rotator_1.0.0_amd64.deb
check_asset "$scratch/dist" '*.AppImage' Wallpaper-Rotator_1.0.0_amd64.AppImage
check_asset "$scratch/dist" '*.dmg' Wallpaper-Rotator_1.0.0_universal.dmg
check_asset "$scratch/dist" '*-setup.exe' Wallpaper-Rotator_1.0.0_x64-setup.exe
# The smoke step must still refuse a second real AppImage, and a missing one.
printf 'mock\n' > "$bundle/appimage/Wallpaper Rotator_1.0.1_amd64.AppImage"
collect dist-two-appimages
check_asset "$scratch/dist-two-appimages" '*.AppImage' none
# The tools stay in appimage/tools, and must not count as the installer.
rm "$bundle/appimage/"*.AppImage
collect dist-no-appimage
check_asset "$scratch/dist-no-appimage" '*.AppImage' none

# One Tauri CLI version (#132): scripts/tauri-cli/package.json names it, and
# the release workflow, the build image and install.sh take it from there.
check() { # $1 = what must hold, then the command that proves it
  local what=$1
  shift
  if "$@"; then
    printf 'PASS: %s\n' "$what"
  else
    printf 'FAIL: %s\n' "$what"
    failures=$((failures + 1))
  fi
}
pinned=$(bash "$root/scripts/tauri-cli-version.sh" 2> /dev/null) || pinned=""
check "scripts/tauri-cli/package.json names one exact version (${pinned:-none})" test -n "$pinned"

lock_agrees() {
  local lock="$root/scripts/tauri-cli/package-lock.json"
  [ -f "$lock" ] && grep -qF "\"@tauri-apps/cli\": \"$pinned\"" "$lock" \
    && grep -qF "/@tauri-apps/cli/-/cli-$pinned.tgz\"" "$lock"
}
check 'its package-lock.json holds the same version' lock_agrees

# The release workflow installs from that lock file and runs that copy.
workflow_agrees() {
  local workflow="$root/.github/workflows/release.yml"
  grep -qF 'npm ci --prefix ../scripts/tauri-cli' "$workflow" \
    && grep -qF '../scripts/tauri-cli/node_modules/.bin/tauri build ' "$workflow"
}
check 'release.yml builds with the CLI from scripts/tauri-cli' workflow_agrees

# A second version, written anywhere people or scripts install the CLI from.
no_other_version() {
  # 1 is "no match"; 2 is a missing or unreadable file, which proves nothing.
  local status=0
  grep -nE 'tauri-apps/cli@|tauri-cli.*--version +["'\'']?[\^~=<>*0-9]' \
    "$root/README.md" "$root/AGENTS.md" "$root/install.sh" "$root/scripts/Dockerfile.build" \
    "$root/scripts/build-release.sh" "$root/.github/workflows/"*.yml || status=$?
  [ "$status" = 1 ]
}
check 'no other file writes a Tauri CLI version of its own' no_other_version

# A pull request that changes the CLI version runs the builds and the smoke
# test by itself. It runs changed code, so no job it starts may write or publish.
release_yml="$root/.github/workflows/release.yml"
pull_request_trigger() {
  local trigger
  trigger=$(awk '/^ *(#|$)/ { next } /^[^ ]/ { on = ($0 == "on:") } !on { next }
    /^  [^ ]/ { here = ($0 ~ /^  pull_request/) } here' "$release_yml")
  [ "$trigger" = '  pull_request:
    paths: ["scripts/tauri-cli/**"]' ] && return 0
  printf 'pull request trigger found: %s\n' "${trigger:-none}"
  return 1
}
check 'a pull request that changes the CLI version, and no other, starts release.yml' pull_request_trigger

# A job that writes, uses a secret or changes a release or an issue must ask
# for a push or the schedule in its own "if", where no "||" can get around it.
pull_requests_cannot_write() {
  awk '
    function finish(  guard, guarded) {
      if (job == "") return
      guard = cond
      while (sub(/\([^()]*\)/, "", guard)) { }
      gsub(/[ \t]+/, " ", guard)
      guard = "&&" guard "&&"
      gsub(/ *&& */, "\\&\\&", guard)
      guarded = guard !~ /\|\|/ && guard ~ /&&github\.event_name == .(push|schedule).&&/
      if (risky != "" && !guarded) { print "job " job " can run on a pull request and has: " risky; bad = 1 }
      if (!guarded) open_jobs = open_jobs " " job
    }
    /^ *(#|$)/ { next }
    /^[^ ]/ { section = $0; in_if = 0 }
    section ~ /^permissions:/ { top = top $0 "\n" }
    section != "jobs:" { next }
    /^  [^ ]/ { finish(); job = $1; sub(/:$/, "", job); cond = ""; risky = ""; in_if = 0; next }
    /^    [^ ]/ {
      in_if = 0
      if ($1 == "if:") { in_if = 1; line = $0; sub(/^ *if: *(>-)?/, "", line); cond = line; next }
    }
    in_if { cond = cond " " $0; next }
    /: *["\x27]?write/ || /permissions:.*write/ || /secrets[.[]/ || /gh (release|issue|api|pr) / {
      line = $0; sub(/^ */, "", line); risky = risky " [" line "]"
    }
    END {
      finish()
      if (top != "permissions:\n  contents: read\n") { print "the default permissions are not just contents: read"; bad = 1 }
      if (open_jobs !~ / build/ || open_jobs !~ / smoke/) { print "build or smoke does not run on a pull request:" open_jobs; bad = 1 }
      exit bad
    }' "$release_yml"
}
check 'no job of release.yml that a pull request runs can write or publish' pull_requests_cannot_write

# Run the real scripts against a manifest with a made-up version, so a number
# written into one of them can't pass by being the same as today's.
pin="$scratch/pin"
mkdir -p "$pin/scripts/tauri-cli" "$pin/bin"
cp "$root/scripts/build-release.sh" "$root/scripts/Dockerfile.build" "$pin/scripts/"
cp "$root/scripts/tauri-cli-version.sh" "$pin/scripts/" 2> /dev/null || true
printf '{\n  "dependencies": {\n    "@tauri-apps/cli": "9.8.7"\n  }\n}\n' > "$pin/scripts/tauri-cli/package.json"
for tool in docker cargo; do
  cat > "$pin/bin/$tool" <<'MOCK'
#!/usr/bin/env bash
if [ "${0##*/} $*" = 'cargo tauri --version' ]; then
  [ -n "$MOCK_INSTALLED" ] || exit 101
  echo "tauri-cli $MOCK_INSTALLED"
else
  echo "${0##*/} $*" >> "$MOCK_LOG"
fi
MOCK
  chmod +x "$pin/bin/$tool"
done
image_agrees() {
  : > "$scratch/docker.log"
  PATH="$pin/bin:$PATH" MOCK_LOG="$scratch/docker.log" bash "$pin/scripts/build-release.sh" linux > /dev/null \
    && grep -q '^docker build .*--build-arg TAURI_CLI_VERSION=9\.8\.7 ' "$scratch/docker.log" \
    && grep -q '^ARG TAURI_CLI_VERSION$' "$pin/scripts/Dockerfile.build" \
    && grep -q 'cargo install --locked tauri-cli --version "${TAURI_CLI_VERSION' "$pin/scripts/Dockerfile.build"
}
check 'build-release.sh builds the image with the named version' image_agrees

sed -n '/^install_tauri_cli() {/,/^}$/p' "$root/install.sh" > "$scratch/install-cli.sh"
installer_runs() { # $1 = the installed version, $2 = source folder, $3 = the cargo call it must make
  : > "$scratch/cargo.log"
  PATH="$pin/bin:$PATH" MOCK_LOG="$scratch/cargo.log" MOCK_INSTALLED=$1 DRY_RUN=${4:-0} bash -c '
    set -euo pipefail
    ok() { :; }; miss() { :; }; note() { :; }
    die() { echo "died: $*" >> "$MOCK_LOG"; exit 1; }
    busy() { shift 3; "$@"; }
    source "$1"; install_tauri_cli "$2"' _ "$scratch/install-cli.sh" "$2" 2> /dev/null || true
  if [ -s "$scratch/install-cli.sh" ] && [ "$(cat "$scratch/cargo.log")" = "$3" ]; then return 0; fi
  cat "$scratch/cargo.log"
  return 1
}
install_call='cargo install --locked tauri-cli --version 9.8.7'
check 'install.sh installs the named version when there is none' installer_runs '' "$pin" "$install_call"
check 'install.sh replaces another 2.x version' installer_runs 2.12.6 "$pin" "$install_call"
check 'install.sh keeps the named version' installer_runs 9.8.7 "$pin" ''
check 'install.sh stops when the source names no version' installer_runs '' "$scratch/absent" \
  "died: can't tell which Tauri CLI version $scratch/absent needs"
check 'install.sh --dry-run goes on before the source is there' installer_runs '' "$scratch/absent" '' 1

# On a Mac the build uses the installed CLI, so it must be the named version.
# uname, rustup, the preparer and the finished .dmg are stand-ins.
mac="$scratch/mac"
mkdir -p "$mac/app" "$mac/bin" "$mac/target/universal-apple-darwin/release/bundle/dmg"
cp -R "$pin/scripts" "$mac/"
cp "$pin/bin/cargo" "$mac/bin/"
cp "$pin/bin/cargo" "$mac/bin/rustup"
printf '#!/usr/bin/env bash\necho Darwin\n' > "$mac/bin/uname"
printf 'echo "prepare $*" >> "$MOCK_LOG"\n' > "$mac/scripts/prepare-bundle-cli.sh"
printf 'mock\n' > "$mac/target/universal-apple-darwin/release/bundle/dmg/mock.dmg"
chmod +x "$mac/bin/uname"
mac_build() { # $1 = the installed version
  : > "$scratch/mac.log"
  PATH="$mac/bin:$PATH" MOCK_LOG="$scratch/mac.log" MOCK_INSTALLED=$1 \
    bash "$mac/scripts/build-release.sh" macos > "$scratch/mac.txt" 2>&1
}
mac_stops() { # $1 = the installed version; nothing may be installed or built
  local result=0
  mac_build "$1" || result=$?
  [ "$result" = 1 ] && [ ! -s "$scratch/mac.log" ] \
    && grep -qF 'cargo install --locked tauri-cli --version 9.8.7' "$scratch/mac.txt" && return 0
  cat "$scratch/mac.txt" "$scratch/mac.log"
  return 1
}
mac_builds() {
  mac_build 9.8.7 && grep -q '^cargo tauri build .*--bundles dmg ' "$scratch/mac.log" \
    && [ -s "$mac/dist/mock.dmg" ] && return 0
  cat "$scratch/mac.txt" "$scratch/mac.log"
  return 1
}
check 'build-release.sh macos stops when there is no Tauri CLI' mac_stops ''
check 'build-release.sh macos stops on an older Tauri CLI' mac_stops 9.8.6
check 'build-release.sh macos stops on a newer Tauri CLI' mac_stops 9.8.70
check 'build-release.sh macos builds with the named version' mac_builds

# The image's other build tool (#134). Only the Dockerfile names its version.
xwin_pinned() {
  local installs
  installs=$(grep -v '^ *#' "$root/scripts/Dockerfile.build" | grep -F cargo-xwin) || installs=""
  [ "$(printf '%s\n' "$installs" | wc -l)" -eq 1 ] \
    && printf '%s\n' "$installs" \
      | grep -qE '^RUN cargo install --locked cargo-xwin --version [0-9]+\.[0-9]+\.[0-9]+$' && return 0
  printf 'cargo-xwin install found: %s\n' "${installs:-none}"
  return 1
}
check 'the build image installs one exact cargo-xwin version' xwin_pinned

# The image's Rust (#137). Nothing else in the Dockerfile may choose a toolchain.
rust_pinned() { # $1 = the Dockerfile
  local lines installs others
  # Drop comments, then join continued lines.
  lines=$(sed '/^ *#/d' "$1" | sed -e ':a' -e '/\\$/{N;s/\\\n/ /;ba' -e '}')
  installs=$(printf '%s\n' "$lines" | grep -F sh.rustup.rs) || installs=""
  others=$(printf '%s\n' "$lines" \
    | grep -E 'rustup +(update|default|override|toolchain)|RUSTUP_TOOLCHAIN|rust-toolchain|(cargo|rustc) +\+') || others=""
  [ "$(printf '%s\n' "$installs" | wc -l)" -eq 1 ] && [ -z "$others" ] \
    && [ "$(printf '%s\n' "$installs" | grep -o -e '--default-toolchain' | wc -l)" -eq 1 ] \
    && printf '%s\n' "$installs" \
      | grep -qE ' --default-toolchain [0-9]+\.[0-9]+\.[0-9]+( |$)' && return 0
  printf 'Rust install found: %s\n' "${installs:-none}" ${others:+"$others"}
  return 1
}
check 'the build image installs one exact Rust version' rust_pinned "$root/scripts/Dockerfile.build"
[ "$failures" = 0 ]
