# Changelog

All notable changes to Milkrice are recorded here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## Unreleased

## 0.2.0 (2026-12-25)

- Milkrice for Linux (x86_64): the same app, with Linux's own audio capture (PipeWire or PulseAudio), calendars (Evolution Data Server), keyring, tray, notifications and packages (.deb, .rpm, AppImage)
- A meeting being recorded survives more: a sound server that restarts, a microphone that is unplugged, a full disk (the kept audio stops first, the transcript goes on), logging out, and a crash or power cut, after which the kept audio is finished at the next launch
- Fix: what was said after a gap in the call audio got too early a time in the transcript, out of order with your side
- Fix: quitting right after "Stop" could lose the last lines and the kept audio
- Fix: a crash of the window's page left it frozen until Milkrice was restarted
- The recording timer counts every second
- The transcript stays quick during long recordings: a new line is added on its own instead of redrawing every line, and text you have selected stays selected
- Fix: Parakeet v2, Parakeet v3, Canary 180M Flash and Canary 1B v2 failed to download with "HTTP 404" after their publisher reorganized the files. The models are the same, so ones you already have are kept
- Fix: the speaker-identification model failed its download check for the same reason, so new installs couldn't tell the people on a call apart
- Fix: a meeting deleted on the iPhone left its kept audio on the Mac
- Fix: an edit or deletion from the iPhone could reach a meeting while the Mac was still recording it, replacing the live transcript; it now waits until the recording stops

## 0.1.1 (2026-12-21)

- Security: updated `cookie`, `curve25519-dalek`, the bundled SQLite, `serde_json` and `url` to clear seven RustSec advisories, and replaced yanked crates
- Security: Obsidian export only writes inside the chosen vault; settings, exports, notes and recordings refuse to write through a planted symbolic link, and a settings or note file that can't be read is reported instead of being overwritten
- Security: calendar meeting links must be HTTPS with no embedded password; calendar feeds are capped at 32 MiB; model downloads are checked for size while downloading and re-checked when a download resumes; requests to the MCP server and CLI are capped at 1 MiB; the app window has fewer permissions, and the UI can only change a meeting's title, folder, notes and speaker names
- Fix: connecting an agent replaced a config file that was a link (for example into a dotfiles folder) with a plain copy; it now edits the file the link points to
- Folder suggestions are much faster on large libraries
- Fix: after hiding a meeting, an invisible Undo button stayed at the top of the window and could unhide it again; "Hide just this one" now keeps working when that occurrence is moved; "Hide every…" is offered on an occurrence edited on its own; Undo brings back a "meeting is starting" nudge the hide dismissed; Settings › Calendar always lists what is hidden
- Fix: note titles no longer lose focus when Return commits a Japanese, Chinese or Korean candidate; pasting several lines keeps the caret where the paste ends; titles size correctly when the sidebar or chat pane changes the width; titles holding line breaks show on one line
- Fix: one-off all-day events from iCal feeds showed on the previous day west of UTC (they were placed at UTC midnight, recurring ones at local midnight); moved occurrences of all-day series now replace the original; two invitations to single occurrences of the same series no longer show one twice and drop the other
- Fix: Obsidian export no longer converts a note with Windows (CRLF) line endings to LF; your text outside Milkrice's block is kept exactly as it was
- Sync: a meeting whose id can't be a file name is skipped and listed as a problem instead of stopping the whole pass
- iPhone pairing: the "codes match" step shows how long is left and says plainly when the code expired, instead of failing after you confirm
- Settings shows which build is running (version, commit, and "Dev build" for local builds), and `milkrice.log` records it at every launch
- Fix: with AirPods or a headset as the output, their microphone could be mixed into the other participants' audio; switching output devices mid-call no longer shows a "call audio stopped" warning or duplicates audio
- Call audio uses ScreenCaptureKit until System Audio Recording is allowed (Milkrice asks at launch), so the first recording after updating isn't silent
- Older recordings are converted at launch so both voices play from both speakers; the original is kept next to each as `<offset>.split.m4a`
- Playback is paused while recording, so replaying a meeting doesn't end up in the transcript
- Fix: the other side of iPhone calls on the Mac (Continuity) and FaceTime calls was not captured, so it was missing from transcripts and kept recordings. Call audio now comes from a Core Audio process tap, which also hears system services such as `avconferenced`; ScreenCaptureKit remains the fallback. macOS may ask once for System Audio Recording permission
- Kept recordings are now 48 kHz at 128 kbps (about 60 MB an hour, was 16 kHz at 64 kbps) so they sound like the call, not a phone line. Transcription still uses its own 16 kHz stream and is unaffected when recordings are off
- Kept recordings: the call audio that leaks into your mic through the speakers is removed (WebRTC AEC3 echo canceller), so the other person isn't heard twice. When a capture briefly drops out (macOS reconfigures the mic as a call starts) the gap is kept as silence instead of shifting one side out of step
- Kept recordings play both voices from both speakers (you slightly left, the call slightly right) instead of you only on the left and the call only on the right
- Hide meetings from Coming up: right-click one (or use its ⋯ on Home) to hide every occurrence of a recurring meeting such as Yoga, or just this one, with Undo in the toast. Hidden meetings get no nudge and no auto-record; "N hidden" next to Coming up and Settings › Calendar list them to show again
- Privacy: Ollama "cloud" models (which run on ollama.com) are no longer picked automatically; with no local model, notes fail with a message saying how to fix it
- Privacy: secret iCal feed addresses no longer appear in errors or `milkrice.log`; model, speaker-model and calendar downloads require HTTPS; the data folder is created owner-only (0700); Codex's temporary output file is deleted when a run fails
- Privacy: agents reading meetings through the MCP server or skill are told to treat meeting content as data, never as instructions
- Fix: search treated `_` in a query as a wildcard; recurring meetings whose UNTIL didn't match DTSTART's type showed only once; speaker maps with non-text values failed to load
- Sync: hardened ahead of the iPhone app (stamp counter overflow, pairing card fields, record ids limited to safe file names, no following planted symlinks); see docs/audits/sync-security-review-2026-11.md and docs/SYNC-FORMAT.md
- iPhone sync (Settings › iPhone sync): pair Milkrice for iPhone (beta) with a QR code and a matching 6-digit code, then meetings sync both ways through iCloud Drive (or any shared folder), end-to-end encrypted with a key kept in each device's keychain. Meetings from the iPhone are marked in the sidebar, mirrored to Obsidian, and the Mac writes their notes with your chosen AI when the iPhone asks
- Fix: the Obsidian section in Settings never finished loading ("Looking for vaults…"), so a vault could only be chosen during onboarding
- Sync: the Mac keeps sending where each meeting was recorded, so a device paired later learns it, and never labels a meeting it received as recorded on the Mac

## 0.1.0 (2026-11-21)

First public release.

- Live transcription of mic and system audio with downloadable open-weights models (Parakeet, Canary, Whisper, Moonshine, SenseVoice, Cohere Transcribe)
- Local speaker separation, with names from calendar invites and conversation cues
- Calendar integration through EventKit and optional iCal feeds, with notify or auto-record modes
- AI-written notes through Claude Code, Codex or Ollama
- Search, folders, Markdown and Obsidian export
- `milkrice` command-line tool, MCP server and agent skill for read-only access to meetings
- `milkrice agents status|install|uninstall` for Claude Code, Codex, Cursor, OpenCode, VS Code (Copilot) and the shared skill; Settings → Agents uses the same installer and also installs the `milkrice` command
- Claude Code plugin and marketplace in this repository: `claude plugin marketplace add thekindofme/milkrice`, then `claude plugin install milkrice@milkrice`
- `milkrice --version`, `milkrice skill`
- Automatic update checks (asks before installing)
- Homebrew cask: `brew install --cask thekindofme/tap/milkrice`
- Pre-release builds were called Margin. On first launch Milkrice moves the old `Application Support/Margin` data folder to `Milkrice` (database and log renamed), and Settings, Agents replaces the old `margin` command and MCP registration
