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
[ "$failures" = 0 ]
