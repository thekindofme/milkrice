#!/usr/bin/env bash
# Everything CI checks, in one command. Run it before you push.
#
# It checks the whole workspace as built for this system. Code for the other one (macOS or
# Linux) is compiled only by CI.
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

step "Clippy"
cargo clippy --workspace --all-targets --all-features -- -D warnings
step "Tests"
cargo test --workspace --all-features
cargo test -p milkrice-sync
printf '\nNot checked here: code for the other system (macOS or Linux). CI covers it.\n'

if command -v cargo-machete >/dev/null; then
  step "Unused dependencies"
  cargo machete
fi
