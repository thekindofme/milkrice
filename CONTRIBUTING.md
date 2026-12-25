# Contributing to Milkrice

Thanks for helping. Milkrice is a Rust + Tauri v2 app for macOS and Linux: the engine lives in `crates/milkrice-core`, the desktop shell in `src-tauri`, and the UI in `ui` (plain HTML/CSS/JS, no build step).

## Prerequisites

- macOS 14.2 or later on Apple Silicon, or a recent x86_64 Linux (Ubuntu 24.04 or newer)
- Rust (stable) via [rustup](https://rustup.rs)
- Tauri CLI: `cargo install tauri-cli --version "~2.11" --locked` (the version the release build uses)
- cmake (`brew install cmake`), needed to build whisper.cpp
- On Linux, the system libraries (Debian and Ubuntu names; `patchelf` and `rpm` are for packaging):

  ```bash
  sudo apt install build-essential libclang-dev cmake libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libpulse-dev patchelf rpm
  ```

## Build and run

```bash
scripts/build-local.sh
open target/release/bundle/macos/Milkrice.app            # macOS
sudo apt install ./target/release/bundle/deb/*.deb       # Debian, Ubuntu
```

To try a Mac build day to day, install it instead: `scripts/install-dev.sh` builds this checkout as **Milkrice Dev** in `~/Applications`, separate from the released Milkrice in `/Applications`, so you always know which one you opened (Settings shows "Dev build" and the commit, and `milkrice.log` records the build at every launch). Both use the same data folder, so run one at a time. Fixes only reach the released app once they're merged and released.

On a Mac, `build-local.sh` runs `cargo tauri build --bundles app` with updater artifacts turned off, so it needs no signing keys. macOS ties privacy grants (microphone, calendars, screen and system audio) to the app's code signature, so an ad-hoc build asks again after every rebuild. To avoid that, create a self-signed code-signing certificate in Keychain Access and put its name in `src-tauri/tauri.local.conf.json` (git-ignored). The script uses that file instead of its built-in config when it exists, so keep `createUpdaterArtifacts` off in it:

```json
{"bundle": {"createUpdaterArtifacts": false, "macOS": {"signingIdentity": "My Dev Cert"}}}
```

Release builds are described in [docs/RELEASING.md](docs/RELEASING.md).

## Tests and checks

```bash
cargo test --workspace
cargo clippy --workspace --all-targets
```

CI runs both on every pull request. Please don't add new clippy warnings.

## Headless tools

`milkrice-cli` runs the engine without the UI:

```bash
cargo run --release -p milkrice-core --bin milkrice-cli -- models
cargo run --release -p milkrice-core --bin milkrice-cli -- simulate parakeet-v2 mic.wav system.wav claude
```

`simulate` streams two 16 kHz mono WAVs (mic and call audio) through the live pipeline, then names speakers, writes notes and answers a question. Run it without arguments for the full list of `dev` subcommands.

Set `MILKRICE_HOME=/some/dir` to point Milkrice at a throwaway data directory instead of `~/Library/Application Support/Milkrice` (macOS) or `~/.local/share/Milkrice` (Linux).

### End-to-end self-test hooks

These run the real app binary with test audio in place of live devices (see the README for details; on Linux the binary is `milkrice-desktop`):

```bash
MILKRICE_SELFTEST=dir/ target/release/milkrice
MILKRICE_TEST_EVENT=50 MILKRICE_QUIET_SECS=15 MILKRICE_TEST_AUDIO=dir/ target/release/milkrice
```

`dir/` holds `mic.wav` and `system.wav`. `MILKRICE_SELFTEST_MODEL` picks the speech model (default `parakeet-v2`; it must already be downloaded).

## Pull requests

- Keep changes focused, with a short description of what and why.
- Use made-up names and data in tests, fixtures and examples. Never commit real meetings, transcripts, calendar data, keys or tokens.
- Don't bump the version or edit the changelog's released sections; maintainers do that when cutting a release.

By contributing you agree your work is released under the project's MIT license.
