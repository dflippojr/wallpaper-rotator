#!/usr/bin/env bash
# Copy the installers that `tauri build` made into one directory, with dashes
# for the spaces in their names. The Release workflow uploads that directory.
# Usage: scripts/collect-installers.sh <bundle-dir> <dist-dir>
#   e.g. scripts/collect-installers.sh target/release/bundle dist
set -euo pipefail
bundle=${1:?pass the Tauri bundle directory}
dist=${2:?pass the output directory}
# Fails on an existing directory, so old files never reach a release.
mkdir "$dist"
# Tauri puts each installer directly in its format's folder. Deeper files are
# build tools: CLI 2.13 keeps linuxdeploy's own AppImages in appimage/tools.
find "$bundle" -mindepth 2 -maxdepth 2 -type f \
  \( -name '*.deb' -o -name '*.AppImage' -o -name '*.dmg' -o -name '*-setup.exe' \) \
  -exec cp {} "$dist/" \;
for f in "$dist"/*\ *; do
  if [ -e "$f" ]; then mv "$f" "${f// /-}"; fi
done
test -n "$(ls -A "$dist")"
ls -l "$dist"
