#!/usr/bin/env bash
# Builds release installers into dist/.
#
#   scripts/build-release.sh linux     .deb and .AppImage (in Docker)
#   scripts/build-release.sh windows   NSIS setup .exe, cross-built (in Docker)
#   scripts/build-release.sh macos     universal .dmg (run on a Mac)
#
# Then publish with: gh release create vX.Y.Z dist/*
set -euo pipefail

cd "$(dirname "$0")/.."
root=$(pwd)
mkdir -p dist

in_docker() {
  local cli_version
  cli_version=$(bash scripts/tauri-cli-version.sh)
  docker build --build-arg "TAURI_CLI_VERSION=$cli_version" -t wallpaper-rotator-build -f scripts/Dockerfile.build scripts
  # Build from a copy so the host's target/ and line endings don't matter.
  MSYS_NO_PATHCONV=1 docker run --rm \
    -v "$root:/repo:ro" -v "$root/dist:/dist" \
    -v wallpaper-rotator-registry:/root/.cargo/registry \
    -v wallpaper-rotator-target:/target -e CARGO_TARGET_DIR=/target \
    wallpaper-rotator-build bash -euo pipefail -c "
      rm -rf /src/* && cp -r /repo/. /src && cd /src/app
      # Bundles from earlier builds share the cached target folder.
      rm -rf /target/release/bundle /target/*/release/bundle
      $1
    "
}

case "${1:-}" in
  linux)
    in_docker '
      bash ../scripts/prepare-bundle-cli.sh
      cargo tauri build --config tauri.bundle.conf.json --bundles deb,appimage
      cp /target/release/bundle/deb/*.deb /target/release/bundle/appimage/*.AppImage /dist/
    '
    ;;
  windows)
    in_docker '
      bash ../scripts/prepare-bundle-cli.sh x86_64-pc-windows-msvc xwin
      cargo tauri build --config tauri.bundle.conf.json --runner cargo-xwin --target x86_64-pc-windows-msvc --bundles nsis
      cp /target/x86_64-pc-windows-msvc/release/bundle/nsis/*.exe /dist/
    '
    ;;
  macos)
    [ "$(uname -s)" = Darwin ] || { echo "macOS builds must run on a Mac" >&2; exit 1; }
    wanted=$(bash scripts/tauri-cli-version.sh)
    installed=$(cargo tauri --version 2>/dev/null | awk '{print $2}') || installed=""
    if [ "$installed" != "$wanted" ]; then
      echo "error: this build needs Tauri CLI $wanted, found ${installed:-none}. Install it with:" >&2
      echo "  cargo install --locked tauri-cli --version $wanted" >&2
      exit 1
    fi
    # CI=true skips the Finder AppleScript that lays out the disk image
    # window, which would otherwise ask for automation permission.
    rustup target add aarch64-apple-darwin x86_64-apple-darwin
    bash scripts/prepare-bundle-cli.sh universal-apple-darwin
    (cd app && CI=true cargo tauri build --config tauri.bundle.conf.json --bundles dmg --target universal-apple-darwin)
    cp target/universal-apple-darwin/release/bundle/dmg/*.dmg dist/
    ;;
  *)
    sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'
    exit 1
    ;;
esac

# Spaces in Tauri's file names make install commands awkward; use dashes.
for f in dist/*\ *; do
  [ -e "$f" ] && mv "$f" "${f// /-}"
done
ls -l dist
