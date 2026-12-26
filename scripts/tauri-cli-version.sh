#!/usr/bin/env bash
# Prints the Tauri CLI version that every build uses, from
# scripts/tauri-cli/package.json. Fails unless that is one exact version.
set -euo pipefail
manifest="$(dirname "$0")/tauri-cli/package.json"
version=$(sed -n 's/^ *"@tauri-apps\/cli": "\([0-9][0-9]*\.[0-9][0-9]*\.[0-9][0-9]*\)".*$/\1/p' "$manifest")
if [ -z "$version" ]; then
  echo "error: no exact @tauri-apps/cli version in $manifest" >&2
  exit 1
fi
echo "$version"
