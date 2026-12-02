# Milkrice plugin architecture, version 2 (revised)

Status: proposal, 2 Dec 2026, revised after review. It replaces the 20 Nov 2026 proposal that used to be this file (see its git history). Nothing in it is built yet.

## Summary (for Yas)

Most of the 20 Nov design survives. Plugins are separate processes that exchange JSON lines over stdio. Each declares what it reads and what it does in a `plugin.toml`. Milkrice draws a small fixed set of surfaces for them. Bounded queues, a restart policy and replay carry over too. What changes:

1. **The host lives in `milkrice-core`.** Only core and sync compile on Linux, so isolation code left in `src-tauri` could never run in CI's Linux job or in a cloud sandbox.
2. **One runner for every plugin, ours included.** A first-party plugin is the bundled `milkrice-cli`, started as `milkrice-cli plugin run <name>`. A hang in our own code gets killed the same way as a hang in anyone else's.
3. **Obsidian export is the first plugin, not the talk coach.** The 20 Nov doc started with the coach. Obsidian goes first because it already sits on a plugin-shaped seam and real users depend on it. If the interface can't carry it, we learn that before building the live path.
4. **The work is split small.** The segment-edit export bug (`src-tauri/src/commands.rs:613-616`) is a one-line fix, and it ships on its own first. A Store change hook comes next and is proven against today's exporter. Then a host that has only what Obsidian needs. Then the extraction. Lanes, the gate, TOML manifests, rate limits and resource sampling arrive in the phase that first uses them.
5. **Third-party plugins need a sandbox before they can be switched on.** macOS lets a child process use Milkrice's microphone, screen and calendar permissions. Without a sandbox that is checked to work, "plugins never get audio" would not be true.
6. **v2 is smaller than the first draft.** I dropped `does = ai`, `network = local`, `[limits]` overrides, `meeting.deleted`, N-1 protocol support, the Obsidian settings migration and templates-as-plugins. None of them has a v2 user, and several had safety holes the reviewers found.

**What I am not extracting.** Capture, transcription, diarization, AI notes, names, calendar, the scheduler, ICS, sync, models and the updater stay in core. Each one is either the product's promise ("never miss a meeting, notes afterwards") or a contract (the sync format, pinned model hashes, the signed updater). The core gets smaller in two ways. Every *new* integration (coach, consent notice, webhook, CRM, task export) is a plugin from day one. And the one existing feature that is already plugin-shaped moves out.

**What Yas gets from the first three PRs.** The segment-edit bug fixed. Change events coming from the store instead of ten hand-placed calls. A host in core with a fault suite of misbehaving `sh` plugins that runs on Linux. Obsidian running as a plugin, proven byte for byte against goldens taken from today's code, with no visible UI change except an "Obsidian: " prefix on its error.

## Goals and non-goals

In priority order:

1. **Reliability.** A plugin cannot stop, slow down or corrupt a recording. It cannot stop Milkrice from starting, quitting or restarting for an update.
2. **Performance.** With no plugin enabled, Milkrice does no extra work: no threads, no file descriptors, no allocations on the publish path. A running plugin adds under 1% of a core to Milkrice's own process.
3. **One app.** Plugins send data, and Milkrice draws everything with its own components. A plugin never speaks in core's voice. Its name is always shown, and it never borrows the recording colour.
4. **A minimal core.** Anything that only reads meetings and acts outside the store is a plugin. Obsidian is extracted to prove that.
5. **Extensible and agent-friendly.** A plugin is a folder with a manifest and an executable. `milkrice plugin replay` runs a plugin against past meetings offline.

Non-goals for v2:

- Plugins on the audio path, or plugins that read audio.
- Plugins that write synced meeting fields. This keeps the iPhone format untouched.
- Plugin-brokered AI (`does = ai`). No v2 plugin needs it. Two things must happen before it is added: the Codex refusal and the provider-locality consent described under Privacy.
- Plugin HTML, CSS, scripts, sidebar entries, tabs, banners, tray items or shortcuts.
- Plugin-contributed CLI verbs or MCP tools. The MCP server promises read-only access (`crates/milkrice-core/src/mcp.rs:1-2`).
- Plugin note templates. A template shapes `enhanced`, which syncs (`src-tauri/src/sync.rs:147-150`).
- A marketplace, install from a URL, WASM or dylib plugins.

## The boundary

**A feature is a plugin if it only reads meeting data and acts outside the store.** That means it writes files, draws on a fixed surface, posts a notification, or makes a network call the user allowed. A feature stays in core if any of these is true:

- it is on the audio path;
- it writes meetings or segments;
- it takes part in the sync contract;
- it is a trust anchor (updater, model hashes, permissions);
- a plugin outage would cost the user a recording.

## What changed from the 20 Nov proposal

| 20 Nov | v2 | Why |
|---|---|---|
| Out-of-process, JSON lines over stdio | **Keep**, for every plugin | The only boundary that survives an infinite loop, a segfault or a 2 GB allocation |
| Host in `src-tauri/src/plugins.rs` | **Change**: `crates/milkrice-core/src/plugin/`, plus a thin adapter in `src-tauri` | Linux-testable; `replay` shares it (rule 6) |
| First plugin is the talk coach | **Change**: Obsidian first, coach in phase 5 | A real feature tests the interface before speculative ones do |
| `plugin.toml` with `reads`/`does` | **Keep**, parsed into enums, from phase 4. Built-ins are `const` manifests | Rule 7. Nothing parses TOML until there is a third-party plugin |
| `reads = calendar` | **Drop** | No event uses it |
| `meeting` read includes attendees and URL | **Change**: the URL moves to its own `call-link` read | Meeting URLs carry passcodes |
| 4 Hz `talk` queued | **Change**: one `AtomicU64`, sampled by writers (phase 5) | The VAD thread pays the same cost for 0 or 20 plugins |
| 256-event queue, drop oldest | **Keep** for segments (phase 5). Lifecycle never drops. Settings are newest-wins | A coach that misses `recording.stopped` stays wrong; typing in a setting must not restart a plugin |
| PID sampling every 10 s | **Change**: whole process group, from phase 5, and the CPU budget applies only to `while-recording` plugins during a recording | Forked children would escape; Export all would trip a blanket CPU budget |
| Kill on quit | **Keep and make exact**: `process_group(0)` + `killpg`, from every exit and restart path, at most 2 s | `child.kill()` (`llm.rs:40`) leaves grandchildren running; `app.restart()` skips `ExitRequested` |
| No sandbox in v1 | **Drop**. A fail-closed `sandbox-exec` with a positive control is required before any third-party plugin is enabled | TCC grants pass to children |
| `plugin.log` in the plugin folder | **Change**: `plugin-logs/<id>.log`, written by the host, 1 MB with one rotation | A plugin can't forge notes or fill the disk |
| `~/.milkrice/plugins` | **Drop** | One folder |
| Python test plugins | **Change**: POSIX `sh` | Present on both runners; shellchecked (`ci.yml:29`) |
| "Done" means `MILKRICE_SELFTEST` | **Change**: a core fault suite in CI is the gate | Selftest needs a model and never runs in CI |
| "Don't move existing features yet" | **Drop**: Obsidian is extracted | Yas asked for extraction |
| One pill, placement open | **Decided**: one pill, top centre, draggable, plus a dock chip while the window is in front. No "hidden from screen sharing" promise | ScreenCaptureKit doesn't reliably honour `sharingType = .none` |
| Sections in CLI/MCP output | **Change**: off by default, per plugin | Third-party text can prompt-inject an agent |

## Architecture

### Overview

```mermaid
flowchart LR
  subgraph App["Milkrice.app (one process)"]
    ST[(Store)] -- "Change hook<br/>after the guard drops" --> H
    SY["src-tauri/sync.rs<br/>r.imported"] -- "host.changed(id)" --> H
    subgraph H["plugin::Host (milkrice-core)"]
      MAP["changed map<br/>per meeting, 1.5 s, held while recording"]
      SUP["supervisor thread<br/>timers, backoff, kills"]
      WQ["store-write thread<br/>bounded queue"]
      STAT[(status state)]
    end
    WQ --> ST
    STAT -- "plugin-status nudge" --> SH["src-tauri/plugins.rs"]
    SH -- "plugin_status command" --> UI["ui/plugins.js"]
  end
  MAP -- "writer thread, poll(250 ms)" --> P1["milkrice-cli plugin run obsidian<br/>own pgid"]
  P1 -- "reader thread<br/>gate + reads on its own RO connection" --> WQ
```

### 1. Where the code lives

```
crates/milkrice-core/src/plugin/
  mod.rs        Host, PluginId, Limits (one DEFAULT; tests pass shrunk copies)          [1b]
  protocol.rs   wire enums (serde tag = "type"), PROTOCOL = 1, bounded line reader      [1b]
  supervise.rs  lifecycle state machine, backoff, breaker; clock injected               [1b]
  proc.rs       spawn (process_group(0), env_clear), killpg, poll, run.pid sweep        [1b]
  changed.rs    per-meeting coalescing map with recording hold                          [1b]
  builtin/obsidian.rs  Obsidian plugin main loop (runs in milkrice-cli)                 [1c]
  manifest.rs   Manifest TOML parse + validate (toml_edit, already a dep)               [4]
  gate.rs       capability filter + rate limits, pure                                   [4]
  sandbox.rs    SBPL profile builder (pure text, tested on Linux)                       [4]
  bus.rs        talk atomic, segment lane, Recording lifecycle lane                     [5]
  rusage.rs     process-group sampling (macOS / Linux)                                  [5]
  store.rs      plugin_sections, plugin state tables                                    [5]
  replay.rs                                                                             [6]
src-tauri/src/plugins.rs   starts and stops the Host, nudges, plugin_* commands
ui/plugins.js              plugin UI (phase 3), loaded like pairing.js (ui/index.html:47)
```

Every new file stays under `DEFAULT_MAX_LINES = 900` (`scripts/checks/repo_checks.py:56`). `store.rs` is at 1043 of its 1100 ceiling (`repo_checks.py:62`). It gets only the hook field, one private `fn changed`, and one call in each of the six methods listed in §3, which is about 25 lines. Plugin tables live in `plugin/store.rs`. That means making `Store.conn` `pub(crate)` (`store.rs:94`) and running the tables' own `CREATE TABLE IF NOT EXISTS` on the host's first write, not in `Store::open`. `ui/app.js` is at 2053 of 2100, so plugin UI goes in `ui/plugins.js`. No ceiling is raised.

There is no separate protocol crate. First-party plugins run inside `milkrice-cli`, which already links core, and third-party plugins use the JSON Schema (phase 6).

### 2. Isolation: one runner, no in-process built-ins

An in-process thread runner for built-ins is rejected. A hung write to an iCloud-backed vault can't be killed inside our process, and the leaked thread keeps its file descriptors. Two runners would also mean two test suites. `milkrice-cli` is already bundled and signed (`scripts/sign-cli.sh`).

Each running plugin has:

| Thread | Owns | Waits on | Bounded by |
|---|---|---|---|
| writer | child stdin, `O_NONBLOCK` | `poll` with a 250 ms tick | 5 s with an unwritable pipe and pending work means stuck, so restart |
| reader | child stdout, `O_NONBLOCK` | `poll` with a 250 ms tick, then a 256 KB bounded line read | a token bucket (1 MB/s, 100 lines/s) that stops reading, so the plugin's own `write` blocks. It runs the gate and serves reads on this plugin's own read-only connection |
| stderr | child stderr | `poll` | log cap, 64 KB/s throttle |

The host also has one **supervisor** thread (timers, kills, backoff) and one **store-write** thread with a bounded queue of 32. Both start when the first plugin is enabled. **Spawning happens on a short-lived per-plugin thread** that reports back to the supervisor, so nothing slow (exec, the first `shell_path()` call, which can take up to 12 s: `llm.rs:49, 69, 91-114`) ever runs on the supervisor. Built-ins exec `milkrice-cli` by absolute path and never call `shell_path`. With no plugin enabled, the host has no threads.

**Exit detection.** The host detects exit with `waitpid` on the group leader, not with EOF. A descendant that escaped the group with `setsid` can hold the pipe ends open indefinitely. The host always calls `killpg` before it reaps the leader, so the pgid can't be reused. After a kill, the writer and reader see the exit flag at their next 250 ms poll and stop, whatever the pipes are doing.

**Process setup** (`proc.rs`):

- Spawn with `process_group(0)` and `env_clear()` only, with no `pre_exec`, so std keeps using `posix_spawn` and never forks a process that holds GBs of models with live audio threads.
- Env allowlist: `PATH` (from `shell_path()` for third-party plugins only), `HOME`, `USER`, `LANG`, `LC_ALL`, `LC_CTYPE`, `TZ`, a per-plugin `TMPDIR`, `MILKRICE_PLUGIN_ID` and `MILKRICE_PLUGIN_DATA`. `MILKRICE_HOME` and `MILKRICE_TEST_*` are dropped.
- The parent sets `setpriority(+10)` by pid after spawn. On macOS, on-event plugins also get `PRIO_DARWIN_BG`.
- Rlimits: a built-in `milkrice-cli plugin run` sets `RLIMIT_CORE=0`, `RLIMIT_FSIZE=1 GB` and `RLIMIT_NOFILE=256` on itself at start. A third-party plugin is started through `milkrice-cli plugin exec -- <cmd>` (phase 4), a trampoline that calls `setrlimit` and then `exec`s. There is no `RLIMIT_AS`, `RLIMIT_CPU` or `RLIMIT_NPROC`; each is either ignored by macOS, cumulative, or counted per user.
- **Orphan sweep.** At spawn the host writes `{pgid, start_time}` to `plugin-data/<id>/run.pid`. At host start it `killpg`s any recorded group whose leader's start time still matches. This covers a Milkrice crash or SIGKILL, though not a plugin that called `setsid` (documented).
- **Protocol rule:** a plugin exits on stdin EOF. The orphan sweep is the backstop for plugins that ignore it.
- `libc` (already in `Cargo.lock`) becomes a direct dependency of core.

### 3. Change events: Store hook plus one explicit sync publish

The claim in the first draft, that "the Store sees every write, including sync imports", was wrong. `desktop.rs::apply` writes `duration_ms` (`crates/milkrice-sync/src/desktop.rs:322`) and replaces transcripts (`:330-349`) through its own `db_conn()` (`:280`), not through `Store`. So there are two sources:

1. **A Store change hook** for app writes.
2. **An explicit publish in `src-tauri/src/sync.rs`** for imports, in the existing loop over `r.imported` (`sync.rs:108-111`). `PassReport::imported` is the source of truth for what sync changed. milkrice-sync is not touched.

```rust
pub enum Change { Content(String), Started(String), Stopped(String) }
// on Store: hook: OnceLock<Box<dyn Fn(Change) + Send + Sync>>
fn changed(&self, c: Change) { if let Some(h) = self.hook.get() { h(c) } }
```

The hook is raised from exactly these methods, always after the connection guard is dropped (each body gets a scoped block):

| Method | Raises |
|---|---|
| `set_field` (`store.rs:350`), any field except `export_path` | `Content` |
| `update_segment_text` (`:467`), with `RETURNING meeting_id` | `Content` |
| `reassign_speaker` (`:473`) | `Content` |
| `create_meeting` (`:249`) | `Content` |
| `mark_started` (`:359`) | `Started` |
| `mark_stopped` (`:368`) | `Stopped` |

Silent on purpose: `add_segment` (`mark_stopped` covers the end of a recording), `add_chat`, folders and hints, event flags, settings, `purge_empty_drafts` and `delete_meeting`. None of them changes what the Obsidian note contains. Nothing removes a vault note today (`export.rs:57` returns `Ok(None)` for a missing meeting), and that is correct, because the vault note is the user's file. So there is no `meeting.deleted` in v2. The crash sweep in `Store::open` (`store.rs:194`) runs before the hook is set, so it raises nothing, and nothing is recording at that point anyway.

The list above is the one source of truth for "what can change an export". A table test calls each listed method and asserts its `Change`, then calls each silent method and asserts none.

**Recording state comes from `Started`/`Stopped`**, not from recorder events. `stop_and_wait` (`recorder.rs:358-366`), `swap_input` (`recorder.rs:760`) and the auto path (`recorder.rs:598, 608`) all go through `mark_*`. So the changed map's hold rule and, from phase 5, `recording.*` events are derived from one place.

**Lock order:** Store connection, then host map or lane, never the reverse. Map and lane critical sections only push and pop. The hook must not block. `parking_lot::Mutex` (`store.rs:5`) is not reentrant, so a test runs a store-write-thread write alongside a publish on another thread under a 1 s watchdog.

**PR 1a ships this hook against today's exporter.** `src-tauri` sets the hook to call `export::schedule` for `Content`/`Stopped`. The nine non-sync `export::schedule` calls are deleted, and `sync.rs:109` keeps its explicit call. `rename_speaker` currently schedules *before* its write (`commands.rs:707`) and relies on the debounce. The hook fires after the write, which is the correct order.

### 4. The changed map

Each plugin subscribed to meeting changes has a map keyed by `meeting_id`, where the newest entry wins. An entry is delivered after 1.5 s with no further change. It is never delivered between `Started(id)` and `Stopped(id)`, and is delivered once after `Stopped`. That is today's rule (`src-tauri/src/export.rs:10, 59`) moved into the host, so subscribers don't wake on every keystroke. The map has no cap, but its size is bounded by the number of meetings in the library.

Change events carry `origin: Option<PluginId>`. The host never delivers a change to the plugin that caused it (relevant from phase 5, when sections exist).

**Export all** puts every meeting id into the Obsidian plugin's map with no debounce. The plugin then handles them one at a time, each with its own deadline. The host counts `file.written` replies and returns the total when the batch drains. No single action has to fit inside one deadline.

### 5. Store access

- **Reads** (`meeting.get`, `meetings.list`) run on the requesting plugin's reader thread, through a read-only connection that plugin owns (`Store::open_readonly`, `store.rs:238`). WAL (`store.rs:103`) lets them run alongside the writer. One plugin's large read never blocks another's. `meetings.list` takes `limit <= 500` and a cursor.
- **Writes** (`export_path` now; sections and plugin state from phase 5) go to the store-write thread through a bounded queue, using the app's `Arc<Store>` (`src-tauri/src/state.rs:144`). That connection has `busy_timeout(5 s)` (`store.rs:206`), and sync writes through other connections, so a write can wait seconds. It waits on its own thread, and no surface or other plugin waits behind it. When the queue is full, the request gets a `reply` error.

### 6. Host to shell

Plugin status is **host state**. `ui/plugins.js` pulls it with a `plugin_status` command. The host sends only a coalesced `plugin-status {id}` nudge, one pending per plugin, so it can't be lost. Plugin text never goes on the `warning` event. `ui/app.js:2006-2007` matches `warning` text against `/Screen Recording/i`, so a vault path containing that phrase would raise a false permission banner. Glances (phase 5) get one newest-wins slot per plugin. Notifications go through a global limiter. There is no shared lossy channel.

### 7. Capabilities

```rust
pub enum Read { Talk, Transcript, Meeting, CallLink, Notes }
pub enum Does { Glance, Notify, NoteSection, Files, Action }
pub enum Network { None, Internet }          // default None
pub enum RunMode { WhileRecording, OnEvent }
```

| `reads` | Fields sent, nothing else |
|---|---|
| `talk` | `t_ms`, `me`, `them` |
| `meeting` | id, title, created_at, started/ended, duration, `stt_model`, `is_interview_guess`, attendees (name, `is_self`; a name may come from the email's local part, `calendar.rs:237`), the raw `speakers` map |
| `call-link` | `meeting_url` |
| `transcript` | segment text, speaker, times |
| `notes` | `notes`, `enhanced`, `enhanced_by`, `enhanced_edited` |

`meeting` never includes `status` or `export_path`. The host enforces the recording hold itself, and only the Obsidian built-in receives `previous_path` (its own `export_path`) in `meeting.changed`. Third-party `files` plugins keep their own state in `plugin-data/<id>/`.

The consent copy is literally true: "meeting titles, times, and who was invited (their names, or the start of their email address)".

`gate::check(&Manifest, &Request, &mut Limits, now)` (phase 4) is the one place where checks happen, shared by live use and replay. Built-ins in PR 1 have a `const` manifest, and the reader checks only that each request type is one the manifest's `does` allows.

**`file.written`.** In PR 1 the host records the path in `export_path`. The plugin has already written the file and runs unsandboxed, so a check there would prevent nothing. From phase 4 the gate accepts it only if `canonicalize` shows a regular file (not a symlink) ending in `.md` under the canonical folder grant. In the same phase, `open_in_obsidian` drops its `/usr/bin/open <path>` fallback (`commands.rs:978-983`) and uses `open -R` instead (reveal in Finder). So a plugin can never get Milkrice to run a `.command` or `.app` outside the sandbox.

### 8. Protocol (version 1)

UTF-8 JSON, one object per line. Host to plugin on stdin, plugin to host on stdout. `PROTOCOL = 1..=1`, with no compatibility promise until there is a version 2. Plugins ignore unknown events and fields. The host ignores unknown fields and rejects unknown request types.

PR 1b implements only what Obsidian uses:

- Host → plugin: `hello {protocol, milkrice, settings}`, `meeting.changed {id, meeting_id, previous_path?}`, `settings`, `action {id, action, meeting_id?}`, `reply {to, ok, data|error}`, `shutdown`.
- Plugin → host: `ready`, `done {id}`, `meeting.get {id, meeting_id, with: ["transcript","notes"]}`, `file.written {meeting_id, path}`, `status {kind, meeting_id?}` (`kind` is an enum: `ok`, `wrote`, `failed`, `nothing_to_write`), `log {level, msg}`.

Phase 5 adds `recording.started|paused|resumed|stopped`, `talk`, `segment`, `glance`, `notify`, `note-section` and `meetings.list`. Phase 3 adds settings-scope actions.

Rules:

- **Line cap:** 256 KB. A longer line is discarded up to the next `\n` and counts as one bad message. 256 KB rather than 128 KB because JSON escaping can double a 64 KB section.
- **Bad messages:** malformed JSON, an unknown request type, a request `does` doesn't allow, or anything sent before `ready`. Each is logged and counted, and the pipe stays open. Ten in a minute switches the plugin off.
- **Settings** go to a single newest-wins slot per plugin. Typing in a setting never overflows anything.

**Rate limits** (phase 4/5, all in `Limits::DEFAULT`):

- glance: 4 per second per plugin, newest wins, at most 4 emits per second across all plugins;
- notify: 1 per 30 s across **all** plugins, excess dropped;
- note-section: 64 KB, one row per (meeting, plugin). A write whose content hash equals the stored row is a no-op and raises no change. At most every 10 s while live, 16 MB in total per plugin.

### 9. Manifest (phase 4)

```toml
id = "talk-coach"            # [a-z0-9-]{1,40}, must match the folder name
name = "Talk coach"
version = "0.1.0"
protocol = 1
command = ["python3", "main.py"]
run = "while-recording"      # or "on-event"
reads = ["talk"]
does = ["glance", "note-section"]
network = "none"             # none | internet
[[settings]]                 # at most 12
key = "amber_s"
label = "Amber after (seconds)"
type = "number"              # toggle | choice | number | text | folder
default = 90
[[actions]]                  # at most one per scope
id = "open"
label = "Open note"          # verb phrase, at most 28 chars
scope = "meeting"            # meeting | settings
```

Unknown keys and values are errors, shown in Settings and by `plugin validate`, never ignored. A test round-trips every enum variant. Limits are fixed and can't be overridden from the manifest. There is no `opens` key: only the built-in Obsidian has an "Open in" action, and it stays a core command.

### 10. Lifecycle

`supervise.rs` is a pure state machine with an injected clock:

`Disabled → Starting (3 s for ready) → Ready → Stopping (2 s) → Stopped`, plus `Failed{reason, retry_at}` and `Off{reason}`.

- **Crash breaker.** Restart after 1, 5, 30 and 60 s. Five crashes in 10 minutes, or two handshake failures in a row, means `Off`. Only spawn failures, handshake failures and exits outside an event count. **A per-event deadline kill does not count.** A slow iCloud vault produces `EventFailed`, not `Off`.
- **Built-ins are never saved as Off.** A built-in in `Failed` retries on the next change, as Obsidian export does today (`export.rs:44-47`). For third-party plugins, `Off` is saved in the store, and any error saving it is shown.
- **`on-event`** starts on its first event and gets `shutdown` after 30 s idle. Each event has a 60 s deadline (up to 300 s for third-party plugins via a fixed manifest key, phase 4) and needs a `done`. A missed `done` is retried twice, then becomes `EventFailed` with **Run again**. There is no durable outbox; today's pending exports live only in memory too (`export.rs:9`).
- **`while-recording`** (phase 5) starts on `Started`, gets `shutdown` 10 s after `Stopped`, and is killed 2 s after that.
- **Budget kill** (phase 5): the circuit stays open for the rest of that recording, and the plugin is not restarted.
- Third-party plugins are never started at launch.
- **Shutdown.** `Host::shutdown(deadline)` sends `shutdown` to every plugin, waits at most `min(2 s, remaining)`, then calls `killpg(SIGKILL)` on every group unconditionally. It runs on its own thread, alongside `stop_and_wait`, at every path that exits or restarts: `ExitRequested` (`src-tauri/src/lib.rs:181`), tray quit (`tray.rs:138`), the updater (`updater.rs:51-52`) and the restart command (`commands.rs:139-140`). `app.restart()` doesn't go through `ExitRequested`. **Honest bound: plugins add at most 2 s to quit, and none while a recording is finishing (both waits overlap).**

## Reliability and performance

### Mechanisms

- No Milkrice thread waits on a plugin. Each wait sits on that plugin's own threads, with a deadline.
- The audio thread (phase 5) does one atomic store per speech flip. `levels` never reaches plugins.
- The transcription worker (phase 5) does one relaxed atomic load per segment when nobody subscribes.
- Resource sampling (phase 5) sums the process group. On macOS it uses `proc_listpgrppids` with `proc_pid_rusage(RUSAGE_INFO_V4)` (`ri_phys_footprint`, Mach ticks via `mach_timebase_info`); on Linux, `/proc/*/stat` filtered by pgrp. It samples every 2 s while recording and every 10 s otherwise.
- Budgets (phase 5):
  - Memory, all plugins: above 200 MB means `shutdown`; above 400 MB means SIGKILL.
  - CPU, `while-recording` plugins during a recording: 10% of a core averaged over 30 s means `shutdown`; above 100% for 10 s means SIGKILL.
  - `on-event` plugins have no CPU budget. They are bounded by their per-event deadline, `PRIO_DARWIN_BG` and the memory ceiling, so Export all can use a core in the background.
- Disk: 2 MB of logs per plugin, 16 MB of sections per plugin, `RLIMIT_FSIZE` 1 GB.

### Deadlines

| Wait | Deadline | On expiry |
|---|---|---|
| spawn (own thread) | exec errors are immediate | logged; counts as a crash |
| `ready` after `hello` | 3 s | killed; twice in a row means Off |
| unwritable stdin with pending work | 5 s | stuck, restart |
| on-event `done` | 60 s | killed, retried twice, then `EventFailed` (not counted as a crash) |
| store-write queue full | immediate | `reply` error |
| `shutdown` to exit | 2 s | `killpg(SIGKILL)` |
| reap after SIGKILL | 1 s of `waitpid(WNOHANG)` polling | logged, abandoned |
| app quit or restart, all plugins | 2 s total, alongside `stop_and_wait` | SIGKILL every group |
| `open_in_obsidian` waiting for `file.written` | 10 s | toast "Obsidian: Couldn't update the note" |
| sandbox self-test (phase 4) | 2 s, on the spawn thread | treated as unavailable |
| AI CLI (phase 2, no plugin involvement) | the caller's `timeout`, today 240 s | group killed |

### Measurable targets

| Target | CI gate (Linux and macOS) | Real Mac |
|---|---|---|
| Store hook with no host set | 0 allocations, under 100 ns | same |
| changed-map push with a stalled plugin | p99.9 under 200 µs, max under 50 ms | p99 under 5 µs |
| host RSS growth from a 100 MiB line with no newline | under 4 MiB | same |
| kill-to-reaped (`ignore-shutdown` + `fork-children`) | under grace + 500 ms, no pid left in the pgid | same |
| host thread count after `setsid-holds-pipes` | back to baseline | same |
| `milkrice-cli plugin run obsidian` spawn to `ready` | under 1 s | under 300 ms |
| Obsidian edit to file written | 1.5 s + under 500 ms | same |
| Export all, 500 synthetic meetings | all 500 files | same |
| idle app, no plugins enabled | 0 host threads, 0 fds | same |
| plugin spawn during a recording (phase 5) | n/a | no gap in `SELFTEST seg` timing |

Structural gates (allocations, kills, counts, deadlines) fail the build. Timing gates fail only beyond 3× the target and always print the measured figure.

## UX

### The rule

A plugin sends data. Milkrice draws it with existing components. Every plugin string goes through `esc()` (`ui/app.js:9`) or `md()` (`ui/app.js:121`), which escapes first and produces no links, images or raw HTML. The CSP (`src-tauri/tauri.conf.json:38`) gets no new host. The host sends typed states, and `ui/plugins.js` owns every sentence. Plugin name in front is always added by the host.

### Surfaces, and only these

| # | Surface | Where | Built from | Limit |
|---|---|---|---|---|
| 1 | Note section | note page, after "Your notes" | `.yours` + `md()`. The hint reads "{plugin name} · only on this Mac" | 1 per plugin per meeting; folds past about 14 lines |
| 2 | Glance pill | `ui/glance.html`, top centre, draggable, never takes focus. Becomes a chip in the dock while the window is in front. Has a one-click hide that lasts the rest of the recording | `.rec-badge` font; `--sage`, `--amber`, and a new `--alert` that is **not** `--ember`. `--ember` stays Milkrice's own recording colour (`ui/styles.css:197, 404`) | one pill; alert beats amber beats ok; plugin name always shown |
| 3 | Notification | macOS | title = plugin name, body = plugin text truncated (the builder has no subtitle, `recorder.rs:17-21`) | 1 per 30 s across all plugins |
| 4 | Settings form | generated rows, third-party plugins only | `sw()`, `seg()`, `select.field`, `input.field`, folder picker | 12 settings, 1 settings action |
| 5 | Note-menu action | the More dialog, above export (`ui/app.js:1208`) | `.btn` | 1 per plugin |
| 6 | Status | the plugin's card; failures also as a toast | `.hint`, `toast(msg, ms, action)` (`ui/app.js:60`) | see the toast rule |

Rejected surfaces: sidebar entries, home cards, note tabs, toolbar buttons, `#banner`, tray text (`tray.rs:115`), shortcuts, onboarding steps, custom windows, inline transcript marks, and a generic export-target registry.

### The toast rule (one rule, one place)

A pure function in core, `plugin::toast_for(prev, next, recording_live) -> Option<Toast>`, tested on Linux:

- Every transition into `Off`, `EventFailed` or `MissingRuntime` toasts once, whether or not a recording is live. Today every Obsidian failure toasts (`export.rs:46`), and that must not go silent.
- While a recording is live, each plugin gets at most one toast for that recording.
- "Your recording wasn't affected." is added only if the state machine recorded a live recording when the failure happened.
- The toast's **Details** action opens the plugin's card.

### Settings → Plugins (phase 3)

A new `h2` **Plugins** goes after Agents. Each third-party plugin is a `.provider` card with:

- a status dot, name and version, and the description;
- an on/off switch;
- one plain line summarising `reads`/`does`/`network`;
- its generated rows (when on), then the status line;
- **View log** (last 200 lines, Copy log, path shown);
- **Remove plugin**. Its confirm says exactly what it deletes: the plugin's sections, settings, saved state, `plugin-data/<id>/` and its log.

**Add plugin…** opens a folder dialog. A new plugin always starts off, and the CLI has no `enable`.

**Obsidian has one owner.** It keeps its "Obsidian & second brain" section (`ui/app.js:1519`), its hand-written controls, `loadObsidian` (`ui/app.js:1546-1583`) and `Settings.obsidian`, permanently. The host passes `Settings.obsidian` to the plugin as `hello.settings`. Its status line and **Turn on again** render inside that section. The Plugins list shows it as a read-only row (status dot, "Built in", a link "Settings in Obsidian & second brain") with no switch. There is no settings migration, no `settings.suggest` and no downgrade window.

**Consent** opens when a third-party plugin is switched on for the first time:

| Capability | Wording |
|---|---|
| talk | "when you and others are speaking, but not what's said" |
| transcript | "everything said in your meetings" |
| meeting | "meeting titles, times, and who was invited (their names, or the start of their email address)" |
| call-link | "the call link, which can include its passcode" |
| notes | "your notes and Milkrice's summaries" |
| glance | "show a small pill during calls. It may appear if you share your whole screen." |
| notify | "send you notifications" |
| note-section | "add a section to your notes on this Mac" |
| files | "write files in the folder you choose. If that folder syncs (iCloud, Dropbox, Obsidian Sync), what it writes leaves this Mac." |
| action | "add a button to a note's More menu" |
| network = internet | in red: "Can send what Milkrice shows it, and anything it writes in its own folder, anywhere on the internet. Turn it on only if you trust who made it." |

Consent is tied to the SHA-256 of `plugin.toml`. If the manifest changes, the plugin moves to "Changed, review again" and stays off.

A single derived flag, `can_leave_mac = network == Internet || does ∋ Files || (does ∋ NoteSection && sections_shared)`, is computed in core. It drives both the consent dialog and the header line "N plugins can send data off this Mac". `sections_shared` is a per-plugin switch, off by default, labelled "Include in Obsidian export and for agents".

### Failure copy

| State (host enum) | Copy |
|---|---|
| Idle, on-event | "Runs when a meeting changes." |
| Idle, while-recording | "Starts with your next recording." |
| Running | "Running in this recording." |
| Restarting | "Restarting after a crash…" |
| CrashLimit | "{name} stopped because it kept crashing. **Turn on again**" + "It crashed 5 times in 10 minutes." (+ "Your recording wasn't affected." only per the toast rule) |
| CpuBudget | "{name} stopped because it was using too much of your Mac's processor. **Turn on again**" |
| MemoryBudget | "{name} stopped because it used more than {n} MB of memory. **Turn on again**" |
| Handshake | "{name} stopped because it didn't start properly twice in a row. **Turn on again**" |
| BadMessages | "{name} stopped because it kept sending requests Milkrice doesn't understand. **Turn on again**" |
| MissingRuntime | "{name} can't start because this Mac doesn't have {program}." For the built-in: "Obsidian export can't run: Milkrice's command-line tool is missing." |
| BadManifest | "Milkrice can't read this plugin's plugin.toml: {error}." (no switch) |
| Protocol | "{name} needs a newer version of Milkrice. Update Milkrice or the plugin." |
| SandboxUnavailable | "Plugins you added are off: this macOS version doesn't support Milkrice's plugin sandbox." (third-party only; built-ins are unaffected) |
| EventFailed | "Couldn't finish for "{meeting}". **Run again**" |

The one intended copy change for Obsidian: "Couldn't update your Obsidian note: {e}" (`export.rs:46`) becomes "Obsidian: Couldn't update the note: {e}", delivered through `plugin-status`, not `warning`. The Agents copy "Connected through the Milkrice plugin" (`ui/app.js:1697`) becomes "Connected through the Claude Code plugin".

**Deleting a meeting.** `plugin_sections.meeting_id REFERENCES meetings(id) ON DELETE CASCADE` (as `store.rs:105, 127` already do for other tables), with a test. When any enabled plugin reads `transcript` or `notes`, the delete confirm (`ui/app.js:1221`) adds "Copies made by plugins ({names}) aren't deleted." Obsidian counts, since its vault note survives today too.

## Privacy and security

**Threat model.** We defend against buggy plugins, plugins that take more than their manifest declares (including one that turns bad in an update), data leaving through channels Milkrice provides, and plugins inheriting Milkrice's macOS permissions. We do not defend against other malware running as the user. The data folder is owner-only (`paths.rs:77-89`).

**Why the sandbox is required.** macOS charges TCC permissions to the *responsible* process, which is the app that spawns the child. Milkrice holds the microphone and calendar entitlements and the system-audio and screen-capture usage keys (`src-tauri/Entitlements.plist`, `src-tauri/Info.plist`). An unsandboxed child could record the mic under Milkrice's grant, open `milkrice.sqlite`, or run `milkrice-cli mcp` (`mcp.rs:20-72`).

**Sandbox** (phase 4). `plugin/sandbox.rs` builds the profile; the command is `sandbox-exec -p <profile> -- milkrice-cli plugin exec -- <cmd>`, and children inherit the rules.

- `(deny default)`, with **read allowlisting, not a denylist**. Reads are allowed only for:
  - the plugin's code folder and `plugin-data/<id>/`;
  - the `folder` grant;
  - system and runtime paths: `/usr`, `/System`, `/Library`, `/bin`, `/opt/homebrew`, `/usr/local`, and the resolved interpreter.

  A denylist would break as macOS and other apps add new places that hold secrets. The probe suite already has to find the minimal set for `python3` (the xcrun shim) and Homebrew Node.
- Writes are allowed only to `plugin-data/<id>/` (with `TMPDIR` inside it), plus the folder grant.
- **The folder grant is `file-read*` and `file-write*` on that subpath.** For Obsidian the folder grant is `opts.root` (`obsidian.rs:23-26`), not `root/folder`. Without read access, the existing-note read at `obsidian.rs:217, 220` would fail with EPERM, `.ok()` would turn that into "no note", and the user's text around the block would be overwritten.
- `network = none` means no sockets and no resolver. `internet` means any host. There is no host list, because Seatbelt can't filter by hostname.
- Always denied: coreaudiod and the mic and camera devices, `com.apple.replayd` and the ScreenCaptureKit services, CalendarAgent and `~/Library/Calendars`, the pasteboard, SecurityServer, `lsopen` and `appleevent-send`.
- **Fail-closed self-test with a positive control.** It runs on the spawn thread with a 2 s deadline, at the first third-party start in each launch:
  1. The host binds a listener on `127.0.0.1:0`.
  2. A connect without the profile must succeed.
  3. The same connect under the `network = none` profile must fail, and the listener must see no accept.
  4. A sandboxed write outside `plugin-data/<id>/` must fail with EPERM.

  Any other result is `SandboxUnavailable`, and no third-party plugin starts. There is no "run unsandboxed" switch. `Sandbox::Off` exists only under `cfg(test)`.
- **Built-ins** run under the same profile from phase 4. If the self-test fails, they keep today's trust and run unsandboxed, as in PR 1, and their status says nothing about it. A test covers that branch.

**Channels Milkrice itself provides:**

- **Note sections in the app** are safe through `md()`/`esc()` and the CSP.
- **Note sections in exports and MCP** are off by default per plugin (`sections_shared`). When the switch is on:
  - Sections are defanged on export: images, raw HTML and autolinks are wrapped in inline code, so Obsidian can't fetch `![](https://…?q=<transcript>)`. A test covers it.
  - In `agent::show`/MCP they appear in a labelled `plugin:<id>` block. Today's MCP promise covers the user's own notes, summaries and transcripts (`ui/app.js:1525`), not third-party text, which is why sharing is opt-in.
- **iPhone sync** reads only synced fields (`src-tauri/src/sync.rs:147-150`). Sections never sync.
- **Plugin setting values** are never logged.
- **Before `does = ai` is ever added:**
  1. Codex must be refused for plugin prompts, because `--sandbox read-only` (`llm.rs:334`) can still read any file.
  2. Consent must be keyed on `sha256(plugin.toml)` plus whether the provider is local or cloud, so a switch from Ollama to a cloud provider sends every AI plugin back to "review again".
  3. A typed `AiUnavailable` state must exist.

**Install integrity.** `milkrice plugin install <path>` copies the folder and refuses symlinks that point outside it. A folder not owned by the user, or group- or world-writable, is refused. Quarantine flags are left alone. Code changes without a manifest change don't prompt again; the sandbox bounds what new code can do.

**Repo checks** (`scripts/checks/repo_checks.py`, phase 4):

1. `check_app_hosts` (`:137-154`) also scans `plugins/` and `.py`, `.mjs`, `.ts` and `.sh` files.
2. A new `check_plugin_manifests` (`tomllib`): every manifest parses and uses only known values. `network = internet` needs a `FIRST_PARTY_NETWORK` entry with a reason, and nothing bundled may be on that list.
3. First-party plugin code must not name `milkrice.sqlite` or `Store::open`.

**What we may say.**

- "Milkrice itself makes no network call you didn't ask for."
- From phase 4, once the mic, screen-capture and calendar probes pass on the macOS job: "Plugins never get your audio or this Mac's microphone, screen or calendar access."
- From phase 4: "A plugin you allow only to read and show things on this Mac can't send anything off it."

We may not say that an `internet` or `files` plugin keeps transcripts on the Mac. The README and site gain one sentence on plugins in the PR that lets third-party plugins be enabled.

## Feature inventory

| Feature | Code | Verdict | Reason |
|---|---|---|---|
| Capture, VAD, STT, session | `audio/*`, `vad.rs`, `stt.rs`, `session.rs` | Core | audio path |
| Diarization, speaker tidy-up | `diarize/*`, `recorder.rs:414-438` | Core | audio path; writes speakers |
| Kept audio, playback | `audio_rec.rs`, `ui/playback.js` | Core | audio never leaves core |
| Store, search, folders | `store.rs` | Core | it is the store |
| AI notes, titles, names | `llm.rs`, `names.rs`, `recorder.rs:470-557` | Core | writes synced fields |
| AI folder pick | `recorder.rs:128-237`, `folders.rs` | Core | writes `folder_hints` |
| Ask / Ask all | `commands.rs:839-900` | Core | part of the note page |
| Calendar, detection, scheduler | `calendar.rs`, `detect.rs`, `scheduler.rs` | Core | an outage must not cost a recording |
| ICS feeds | `core/ics.rs`, `src-tauri/ics.rs` | Core in v2 | feeds the scheduler; secret URL plus network |
| iPhone sync | `milkrice-sync`, `src-tauri/sync.rs` | Core | format contract |
| Updater, catalog, models, permissions | `updater.rs`, `catalog.rs`, `models.rs`, `permissions.rs` | Core | trust anchors |
| CLI / MCP | `agent.rs`, `mcp.rs` | Core | gains `plugin` verbs and an opt-in sections block |
| Agents installer | `agents_install.rs` | Core | edits other tools' configs; no events |
| Markdown copy/save | `commands.rs:989-1034` | Core | user-clicked; not merged with Obsidian's renderer, whose output differs on purpose |
| **Obsidian / folder mirror** | `obsidian.rs`, `src-tauri/export.rs`, `commands.rs:940-987` | **Built-in plugin, PR 1c** | event-driven, writes only outside the store |
| Note templates | `llm.rs:367-375` | Core | shape synced `enhanced` |
| Talk coach, filler counter, consent notice, webhook, CRM, task export | none | New plugins | |

## Migration: extracting Obsidian

**PR 0, segment-edit fix.** `update_segment` (`commands.rs:613-616`) looks up the segment's meeting and calls `export::schedule`. A test proves it. It is one commit on a branch, ahead of any host work.

**PR 1a, Store hook.** Add the hook from §3, set it in `src-tauri` to call `export::schedule`, and delete the nine non-sync calls (`commands.rs:543, 580, 609, 707, 808, 832`, `recorder.rs:346, 552`, plus the PR 0 call). `sync.rs:109` stays explicit. Tests:

- the method table;
- the lock-order watchdog;
- `desktop::apply` with only a `transcript` change (and separately only `duration_ms`) leads to the explicit publish, through a core helper that `sync.rs` calls.

**PR 1b, minimal host plus the fault suite.** See the build plan.

**PR 1c, extract.** Commits, in order:

1. **Capture goldens** under `crates/milkrice-core/tests/golden/obsidian/` (`MILKRICE_WRITE_GOLDEN=1`). They come from today's `obsidian::export` (`obsidian.rs:210`) and the skip rules (`export.rs:57-63`). Cases:
   - an empty meeting, which writes nothing;
   - a unicode or unsafe title;
   - CRLF notes;
   - a 2-hour meeting;
   - multi-line segments;
   - user text around the block;
   - `stt_model` present and absent, `enhanced_by` present and absent;
   - a self attendee;
   - a call link;
   - a rename, where `previous` moves the file.

   The golden test runs with `TZ=Pacific/Auckland`, because file names come from `chrono::Local` (`obsidian.rs:86-87, 97, 142`).
2. **Fix the existing-note reads** (`obsidian.rs:217, 220`): only `ErrorKind::NotFound` is treated as empty, and any other error is returned (AGENTS.md rule 3). A test makes the note unreadable and asserts an error with the file unchanged. It fails on today's code.
3. **Plugin.** `plugin/builtin/obsidian.rs` runs inside `milkrice-cli plugin run obsidian`. It receives `meeting.changed` with `previous_path`, pulls `meeting.get` with transcript and notes, applies the "nothing worth a note" skip, calls the unchanged `obsidian::export`, and replies `file.written` or `status nothing_to_write`. The host writes `export_path` through the store-write thread, which raises no change. The integration test drives the real binary (`env!("CARGO_BIN_EXE_milkrice-cli")`) and must match every golden byte for byte, including a rename done through the protocol.
4. **Commands.**
   - `obsidian_export_all` queues every meeting and returns the `file.written` count. A test exports 500 synthetic meetings and expects 500 files.
   - `open_in_obsidian` waits up to 10 s for `file.written`.
   - A missing `milkrice-cli` (for example under `cargo tauri dev`, `commands.rs:902-905`) becomes `MissingRuntime` with a toast. `scripts/check.sh` and the dev instructions build `milkrice-cli` alongside the app.
5. **Delete** `src-tauri/src/export.rs`. `MILKRICE_TEST_OBSIDIAN` (read at `recorder.rs:675`) must pass unchanged.

`meetings.export_path` stays. There is one exporter, so there is no `plugin_exports` table.

## Test strategy

Everything except the shell adapter, the UI and the sandbox enforcement lives in `milkrice-core`, so it runs in the Linux job (`ci.yml:47-48`) and the macOS job (`ci.yml:76`).

1. **Unit tests, with a synthetic clock:**
   - the Store method table, and the hook firing after the guard drops;
   - the changed map: coalescing, the hold between `Started` and `Stopped`, `swap_input`-style Stop→Start→Stop, back-to-back `start_locked` (`recorder.rs:276`), and origin suppression;
   - the settings slot: 100 changes in 10 ms deliver the last one with no restart;
   - the supervisor:
     - backoff 1/5/30/60;
     - 5 crashes in 10 min means Off, 11 min does not;
     - deadline kills don't count;
     - a built-in is never saved as Off;
     - 10 bad messages in 59 s means Off, 61 s does not;
   - `toast_for`;
   - the bounded line reader: a 10 MiB line, a split line, CRLF, invalid UTF-8, a missing final newline.
2. **Integration tests** (`tests/plugin_host.rs`, `tests/plugin_faults.rs`) with `sh` fixtures in `tests/plugins/<name>/`. Each test also asserts that no pid is left in the pgid and no zombie remains.

   | Fixture | Expected |
   |---|---|
   | `record-stdin` | event order; settings in `hello`; `SECRET_TOKEN` from the parent env is absent |
   | `crash-on-start` | exactly 2 spawns, then Off |
   | `crash-mid-stream` | backoff, then a fresh `hello` |
   | `hang-handshake` | killed at 3 s |
   | `never-reads` | the push stays non-blocking; stuck restart |
   | `giant-line` | RSS growth under 4 MiB; the next line is delivered |
   | `invalid-json` | each counted, pipe open; Off at 10 |
   | `talks-before-ready` | a bad message |
   | `ignore-shutdown` | SIGKILL after grace |
   | `fork-children` | no pid left |
   | `setsid-holds-pipes` | host threads back to baseline after the kill |
   | `ignores-eof` + simulated host restart | swept from `run.pid` |
   | `closes-stdout` | treated as a crash |
   | `no-done` | retried twice, then `EventFailed`, not Off |
   | `slow-done` (5 calls past the deadline) | `EventFailed` each time, never Off |
   | `stderr-flood` | logs capped at 2 MB |
   | `section-on-change` (phase 5) | at most one section write per user edit |
   | `burn-cpu`, `burn-cpu-in-child`, `alloc-memory` (phase 5) | killed with a reason; not restarted |

3. **Perf** (`tests/plugin_perf.rs`, `#[ignore]`, release mode, a new CI step on both jobs). A counting `#[global_allocator]` in that binary.
4. **Golden:** the Obsidian corpus through the real CLI.
5. **AI CLI (phase 2):** a `sh` CLI that backgrounds `sleep 600` holding stdout and exits 0 must return within the timeout with no pid left in its group. It fails on today's `llm.rs:158-159`.
6. **Sandbox (phase 4):**
   - On Linux: profile text unit tests.
   - On macOS, the self-test's positive and negative controls, plus probes that must all fail: TCP and DNS, `open URL`, `osascript`, `pbcopy`, reading outside the allowlist (`~/.ssh`, `~/.claude`, `milkrice.sqlite`), `milkrice-cli mcp`, opening the default input device, `screencapture -x`, an SCK display capture, EventKit/CalendarAgent access, and reading `~/Library/Calendars`.
   - An Obsidian golden whose vault sits under `~/Documents/…` runs sandboxed and asserts that user text survives.
7. **Manual (macOS):** `MILKRICE_TEST_OBSIDIAN`, Open in Obsidian, Export all, quit and update-restart with a plugin that ignores `shutdown` (no orphan). From phase 5: a selftest soak with hang/burn/flood plugins and a 60-minute coach soak.

## Phased build plan

| Phase | PR | Linux-testable |
|---|---|---|
| 0 | Segment-edit export fix | logic yes (the shell is macOS) |
| 1a | Store hook + explicit sync publish, against today's exporter | yes |
| 1b | Minimal host + fault suite | yes |
| 1c | Obsidian extracted behind goldens; the existing-note read fix | yes, except the shell adapter |
| 2 | AI CLIs: `timeout` parameter, own process group, killpg on every exit, reader joins with a deadline | yes |
| 3 | Settings → Plugins UI, status pull, the toast rule, generated forms for third-party plugins | rules yes, UI no |
| 4 | Manifest, gate, sandbox with controls, trampoline, consent, install, repo checks, `file.written` validation, `open -R` | profile yes, enforcement macOS |
| 5 | Live path, sections, pill, rusage budgets, talk coach | core yes, pill no |
| 6 | `plugin new/validate/replay/logs`, PROTOCOL.md, schema, webhook example | yes |

## Open decisions (engineering calls, listed for review)

- Should while-recording plugins run during the mic test so the coach can be previewed? I lean yes, in phase 5.
- Should `responsibility_spawnattrs_setdisclaim` be a second layer under the sandbox? Not unless a probe finds a TCC leak.
- Should `HTTP(S)_PROXY` be passed to `internet` plugins? Default no, because proxy URLs can hold credentials.
- Plugins that `setsid` to escape the sweep: documented, out of scope for v2.
- Codex prompt injection in normal notes (`llm.rs:334-338`) exists today. Fix it separately before 0.2.
- Can the macOS CI job cache a small speech model so a cut-down selftest runs in CI?

## Appendix: Review notes

**Accepted, all blocking issues:**

- Sync bypasses the Store, so there is an explicit publish from `r.imported` (§3).
- The projection gaps: `stt_model` and the speaker map added, `previous_path` for the built-in, the hold enforced by the host, and the grant equal to `opts.root`.
- The section feedback loop: content hash, `origin`, and a fixture.
- Export all versus deadlines and the CPU budget: per-meeting queueing, and the CPU budget only for while-recording.
- The AI deadline and unbounded joins: fixed in phase 2, and `ai` removed from v2.
- The vacuous sandbox probe: listener plus positive controls.
- `file.written` turning into executed code: `.md`-only canonical check and `open -R`.
- The oversized PR 1: split into 0/1a/1b/1c.
- The segment-edit fix ships first.
- `meeting.deleted` dropped.
- Sandboxed Obsidian wiping user text: a read+write grant, the NotFound-only fix and a Documents golden.
- The false "no internet means nothing leaves" claim: `can_leave_mac`, opt-in section sharing, narrowed public copy, and `local` dropped.
- AI consent locality: recorded as a precondition, since `ai` is gone.
- The understated internet warning: a read allowlist plus accurate copy.
- "Hidden from screen sharing": dropped, plus a hide button.

**Accepted, should-fix items:**

- Deadline kills don't feed the breaker.
- Settings are newest-wins.
- Status is host state.
- One shutdown path with an honest 2 s bound.
- The `run.pid` sweep.
- `O_NONBLOCK` + poll + `waitpid`.
- No `pre_exec` (rlimits via self-limit or a trampoline).
- Spawn off the supervisor.
- No single apply thread.
- Recording state from `mark_*`.
- Lock order.
- `TZ`.
- A smaller hook list.
- No settings migration.
- `MissingRuntime` for dev builds.
- `ai`, phase 7, `[limits]` overrides, `local`, N-1 and the debug logger all dropped.
- Path validation deferred to phase 4.
- `pub(crate) conn` and lazy tables.
- Factual corrections (`recorder.rs:675`, `rename_speaker` ordering, first plugin).
- The `warning` misrouting.
- Notification title and a global cap.
- One owner for Obsidian.
- One toast rule.
- Cascade and delete copy.
- A non-ember alert colour.
- Screen and calendar probes.
- Built-ins unaffected by `SandboxUnavailable`.
- Email-derived names in the consent copy.
- "only on this Mac".

**Rejected or changed:**

- *A private `write<T>` wrapper used by every Store write method, plus a test enumerating every `&self` writer* (reviewer 1). I took reviewer 2's narrower position instead: six methods raise a change, and the rest are listed as deliberately silent and tested as such. Wrapping all 30-odd methods costs more of `store.rs`'s 57 lines of headroom than the hook itself, and raising changes from `add_chat` or folder writes would rewrite Obsidian notes after every Ask question.
- *Deliver `meeting.deleted` on the never-drop lane* (reviewer 3). The event is dropped altogether (reviewer 2), because no v2 consumer exists and it invites deleting the user's vault files. The delete-confirm copy covers the user-facing half of that concern.
- *Count `note-section` toward `can_leave_mac` unconditionally* (reviewer 3). Instead, sections stay out of exports and MCP unless the user turns on sharing for that plugin. Only then do they count. Otherwise nearly every plugin would carry the warning, and warnings that are always shown get ignored.
- *1000-meeting Export all test* (reviewer 2). 500 meetings exercises the same queueing and keeps the fault suite under 60 s.
- *Measure spawn latency during a recording as a CI gate* (reviewer 1). It needs a live recording, which CI can't run. Removing `pre_exec` addresses the cause, and the measurement is a manual phase-5 soak item.
