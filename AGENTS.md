# Working on Milkrice

Local-first AI meeting notes for macOS and Linux. This file is the working agreement for anyone changing the code, human or agent. `CONTRIBUTING.md` covers setup; this covers how to make a change that stays healthy.

## Map

| Path | What it is |
|---|---|
| `crates/milkrice-core` | The engine: audio capture, VAD, speech-to-text, diarization, SQLite store, LLM calls, calendar, the `milkrice` CLI and MCP server. No UI code. |
| `crates/milkrice-sync` | End-to-end encrypted iPhone sync. The wire format is `docs/SYNC-FORMAT.md` and the iPhone app (`thekindofme/milkrice-ios`) implements the same format. |
| `src-tauri` | The desktop shell: Tauri commands, recorder, scheduler, tray. Thin; logic belongs in core. |
| `ui` | The app's UI. Plain HTML/CSS/JS, no build step. Talks to Rust only through `invoke`. |
| `site`, `functions` | The marketing website (static) and its one Cloudflare Pages function. |
| `scripts/checks` | The repo checks CI runs. |

## Before you push

```bash
scripts/check.sh          # everything CI runs that your OS can run
scripts/check.sh --fast   # static checks only, a few seconds
```

The app ships on macOS and Linux from this one tree. Each system compiles only its own parts, so code for the other one is checked by CI alone. If a Linux sandbox can't download ONNX Runtime, run `source scripts/checks/linux-env.sh` first. If you change code you could not compile, say so in the pull request and read the CI result before calling it done.

## Product rules that are not negotiable

- **Telemetry-free.** The app makes no network call the user didn't ask for. No analytics, crash reporting or "anonymous usage" pings. A new host must be added to `APP_HOSTS` in `scripts/checks/repo_checks.py` with the reason a user would accept.
- **Audio and transcripts stay on the computer** unless the user chose a cloud AI provider, and then only the text needed for that request is sent.
- **The website says "beta"** until the iPhone app is on the App Store. Don't remove that wording.
- **Docs and site copy describe what ships.** If the catalog, a size, a command or a version changes, change every place that states it in the same pull request.
- **macOS and Linux stay in step.** A feature lands on both, or the pull request says why not. Put the difference in one small module per concern in core (`audio`, `calendar`, `detect`, `permissions`, `recording_file`, the sync `keyring`) and in `ui/platform.js`, not in scattered checks.
- **The sync format is a contract.** A change to bytes on the wire, file names or merge rules needs a format version bump, new test vectors in `crates/milkrice-sync/tests/vectors/`, and the matching change in the iPhone repo.

## Engineering rules

1. **Do the smallest change that solves the problem.** No speculative options, wrappers that only forward, or abstractions with one user. Three similar lines beat a premature helper; the fourth copy is when you extract it.
2. **Delete, don't disable.** No commented-out code, no `#[allow(dead_code)]` to keep something "for later", no unused commands, assets or dependencies. Git remembers.
3. **Errors are handled or propagated with context, never dropped.** `let _ =`, `.ok()`, `unwrap_or_default()` and empty `catch` are only acceptable when losing the error is harmless, and then a short comment says why. A failed read must never be treated as "empty": that is how settings and sync state get overwritten.
4. **No panics on runtime paths.** `unwrap`/`expect` are for tests and for invariants the same function just established. Anything reachable from user input, files, the network or the MCP server returns an error.
5. **Nothing blocks without a deadline.** Subprocesses, HTTP calls and waits on other threads get a timeout. Slow work stays off the main thread and off the audio threads; don't hold a lock across I/O, a subprocess or `emit`.
6. **One source of truth.** A value, SQL column list, format rule or string that appears twice will drift. Put shared logic in core and call it from the shell, CLI and sync.
7. **Types over strings** for anything with a fixed set of values (status, provider, event kind).
8. **Comments explain why, not what.** Don't narrate the code, the history of a change, or who wrote it. A comment that could be deleted without losing information should be.
9. **A bug fix comes with a test that fails without it.** Tests assert behaviour, not that a function ran. Use made-up names and data, never real meetings.
10. **Keep files navigable.** `repo_checks.py` holds a line ceiling per file. When you hit it, split by responsibility; don't raise the number to get green.
11. **UI changes:** every `invoke` handles failure visibly, user and meeting text is escaped before it reaches `innerHTML`, listeners and timers are removed when their view goes away, and a small state change doesn't redraw the whole page.
12. **Lint suppressions carry a reason:** `#[allow(lint, reason = "...")]`. CI treats warnings as errors; fix the cause instead of silencing it.

## What CI enforces

`.github/workflows/ci.yml` runs three jobs on every pull request:

- **checks**: `scripts/checks/repo_checks.py` (UI commands match registered Rust commands, no host outside the allowlist, no third-party scripts on the site, site links resolve, no orphaned site assets or scripts, no untracked TODOs or debug logging, file size ceilings, version numbers agree), plus syntax checks for JS, shell and Python.
- **linux**: clippy for the whole workspace with warnings as errors, all tests, and `cargo machete` for unused dependencies.
- **macos**: clippy for the whole workspace with warnings as errors, and all tests.

When a check fails, fix the code. Changing an allowlist or a ceiling is a decision the pull request description has to justify. Never skip, disable or delete a test to get green.

## Pull requests

- One purpose per pull request. Refactors and behaviour changes go in separate commits so each can be reviewed and reverted alone.
- Say what changed, why, and how you verified it, including anything you could not run.
- Don't bump the version or edit released sections of the changelog.
