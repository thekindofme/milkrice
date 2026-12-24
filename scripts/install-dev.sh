#!/usr/bin/env bash
# Build this checkout and install it as "Milkrice Dev" in ~/Applications.
#
# A dev build gets its own name and its own place, so it can't be mistaken for the released
# Milkrice in /Applications (Homebrew / auto-update), and cleaning target/ doesn't delete it.
# macOS only: on Linux, install the package scripts/build-local.sh makes.
# Settings shows "Dev build" with the commit it came from; milkrice.log logs it at launch.
# Both apps share the same data folder: run one at a time.
set -euo pipefail
cd "$(dirname "$0")/.."
[ "$(uname)" = "Darwin" ] || { echo "macOS only; on Linux run scripts/build-local.sh and install the package" >&2; exit 1; }
scripts/build-local.sh --config '{"productName":"Milkrice Dev"}' "$@"
src="target/release/bundle/macos/Milkrice Dev.app"
dst="$HOME/Applications/Milkrice Dev.app"
[ -d "$src" ] || { echo "build did not produce $src" >&2; exit 1; }
mkdir -p "$HOME/Applications"
osascript -e 'tell application "Milkrice Dev" to quit' >/dev/null 2>&1 || true
rm -rf "$dst"
ditto "$src" "$dst"
echo "Installed $dst ($(git rev-parse --short=9 HEAD)$(git diff --quiet HEAD -- || echo +changes), $(git rev-parse --abbrev-ref HEAD))"
