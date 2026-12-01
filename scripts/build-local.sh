#!/usr/bin/env bash
# Local build of Milkrice.app. Needs no Developer ID and no updater key.
#
# Optional: put a stable personal signing identity in src-tauri/tauri.local.conf.json (git-ignored)
# so macOS privacy grants survive rebuilds, e.g.
#   {"bundle":{"createUpdaterArtifacts":false,"macOS":{"signingIdentity":"My Dev Cert"}}}
# Without that file the build turns updater artifacts off itself, since they need the private
# updater key. Release builds use APPLE_SIGNING_IDENTITY (Developer ID) instead; see docs/RELEASING.md.
set -euo pipefail
cd "$(dirname "$0")/.."

local_conf=src-tauri/tauri.local.conf.json
if [ -f "$local_conf" ]; then
  config=$local_conf
else
  config='{"bundle":{"createUpdaterArtifacts":false}}'
fi

cargo tauri build --bundles app --config "$config" "$@"
