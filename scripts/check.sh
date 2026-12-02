#!/usr/bin/env bash
# Everything CI checks, in one command. Run it before you push.
#
# On macOS it checks the whole workspace. On Linux it checks what builds there (the engine
# and sync crates; the desktop shell needs macOS) and says so.
# `scripts/check.sh --fast` skips the Rust build and runs only the static checks.
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '\n== %s\n' "$1"; }

step "Repo checks"
python3 scripts/checks/repo_checks.py

step "JavaScript syntax"
git ls-files -z '*.js' | xargs -0 -n1 node --check

if command -v shellcheck >/dev/null; then
  step "Shell scripts"
  git ls-files -z '*.sh' | xargs -0 shellcheck --severity=warning
fi

[ "${1:-}" = "--fast" ] && exit 0

if [ "$(uname)" = "Darwin" ]; then
  step "Clippy (workspace)"
  cargo clippy --workspace --all-targets -- -D warnings
  step "Tests (workspace)"
  cargo test --workspace
  step "Plugin host timing (release)"
  cargo test -p milkrice-core --release --test plugin_perf -- --ignored
else
  step "Clippy (core, sync)"
  cargo clippy -p milkrice-core -p milkrice-sync --all-targets --all-features -- -D warnings -A dead_code
  step "Tests (core, sync)"
  cargo test -p milkrice-core -p milkrice-sync --all-features
  cargo test -p milkrice-sync
  step "Plugin host timing (release)"
  cargo test -p milkrice-core --release --test plugin_perf -- --ignored
  printf '\nNot checked on Linux: src-tauri and the macOS-only parts of milkrice-core. CI covers them.\n'
fi

if command -v cargo-machete >/dev/null; then
  step "Unused dependencies"
  cargo machete
fi
