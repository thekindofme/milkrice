#!/usr/bin/env bash
# End-to-end check that agents can read Milkrice through the CLI, the skill and MCP.
#
# Everything runs against a throwaway MILKRICE_HOME seeded with one made-up meeting, so your
# real meetings are never read and never sent to Claude or Codex. Agent configs are temporary
# too: your Claude Code / Codex settings and your real ~/.cursor, ~/.codex, ~/.agents are not
# modified. The claude and codex checks are skipped when that CLI isn't installed.
#
# Needs: sqlite3 (ships with macOS). Usage: scripts/e2e-agents.sh [path/to/milkrice-cli]
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CLI="${1:-$ROOT/target/release/milkrice-cli}"
CLI="$(cd "$(dirname "$CLI")" && pwd)/$(basename "$CLI")"
[ -x "$CLI" ] || { echo "milkrice-cli not found at $CLI (build it with: cargo build --release -p milkrice-core)" >&2; exit 2; }
command -v sqlite3 >/dev/null || { echo "sqlite3 is needed to seed the test data" >&2; exit 2; }

T="$(mktemp -d)"; trap 'rm -rf "$T"' EXIT
mkdir -p "$T/bin" "$T/data" "$T/proj/.claude/skills/milkrice"
ln -s "$CLI" "$T/bin/milkrice"
cp "$ROOT/skills/milkrice/SKILL.md" "$T/proj/.claude/skills/milkrice/"

# --- Fixture: one meeting in a throwaway data directory. The schema is read from store.rs so
# it can't drift from the app's.
export MILKRICE_HOME="$T/data"
TITLE="Kumquat supply review"
ID="e2e0f1x7-0000-4000-8000-000000000001"
now="$(date -u +%Y-%m-%dT%H:%M:%S+00:00)"
schema="$(sed -n '/^const SCHEMA: &str = r#"$/,/^"#;$/p' "$ROOT/crates/milkrice-core/src/store.rs" | sed '1d;$d')"
[ -n "$schema" ] || { echo "could not read SCHEMA from crates/milkrice-core/src/store.rs" >&2; exit 2; }
sqlite3 "$MILKRICE_HOME/milkrice.sqlite" <<SQL
$schema
INSERT INTO meetings (id, title, created_at, started_at, ended_at, duration_ms, notes, enhanced, status)
VALUES ('$ID', '$TITLE', '$now', '$now', '$now', 600000,
        'order more kumquats', '## Decisions'||char(10)||'- Order 40 crates of kumquats.', 'done');
INSERT INTO segments (meeting_id, start_ms, end_ms, source, speaker, text) VALUES
  ('$ID', 0, 4000, 'mic', 'me', 'Shall we order more kumquats?'),
  ('$ID', 4000, 9000, 'system', 's1', 'Yes, forty crates.');
PRAGMA journal_mode = DELETE;
SQL

pass=0; fail=0; skip=0
# check NAME OUTPUT PATTERN... : passes only if OUTPUT matches every PATTERN (case-insensitive ERE).
check() {
  local name=$1 out=$2; shift 2
  local p
  for p in "$@"; do
    if ! grep -qiE -- "$p" <<<"$out"; then
      echo "FAIL  $name (no match for /$p/)"; echo "$out" | head -20; fail=$((fail+1)); return 0
    fi
  done
  echo "PASS  $name"; pass=$((pass+1))
}
skip() { echo "SKIP  $1"; skip=$((skip+1)); }

# --- CLI and MCP server
out=$("$T/bin/milkrice" ls 2>&1 || true)
check "cli ls" "$out" "^id +date" "${ID:0:8}" "$TITLE"
out=$("$T/bin/milkrice" show "${ID:0:8}" all 2>&1 || true)
check "cli show labels sources" "$out" "$TITLE" "== AI SUMMARY" "== NOTES" "== TRANSCRIPT" "forty crates"
out=$(printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_meetings","arguments":{}}}' \
  | "$T/bin/milkrice" mcp 2>&1 || true)
check "mcp tools/list + readOnly + list_meetings" "$out" "readOnlyHint" "$TITLE"

# --- Agents. The fixture title must come back, so an error message can't pass.
q="Using Milkrice, what is my most recent meeting called? Reply with just the title."
if command -v claude >/dev/null; then
  out=$( (cd "$T/proj" && echo "$q" | PATH="$T/bin:$PATH" claude -p --model haiku --setting-sources project \
    --allowedTools "Bash(milkrice:*)" "Skill" --no-session-persistence) 2>&1 || true)
  check "claude + skill" "$out" "$TITLE"
  cat > "$T/mcp.json" <<JSON
{"mcpServers":{"milkrice":{"command":"$CLI","args":["mcp"],"env":{"MILKRICE_HOME":"$MILKRICE_HOME"}}}}
JSON
  out=$( (cd "$T" && echo "$q" | claude -p --model haiku --mcp-config "$T/mcp.json" --strict-mcp-config --setting-sources "" \
    --allowedTools "mcp__milkrice__list_meetings,mcp__milkrice__get_meeting,mcp__milkrice__search,mcp__milkrice__get_transcript" \
    --no-session-persistence) 2>&1 || true)
  check "claude + mcp" "$out" "$TITLE"
else
  skip "claude + skill (claude not installed)"; skip "claude + mcp (claude not installed)"
fi
if command -v codex >/dev/null; then
  (cd "$T" && codex exec --skip-git-repo-check --ephemeral --sandbox read-only -c model_reasoning_effort=low -c 'notify=[]' \
    -c "mcp_servers.milkrice.command=\"$CLI\"" -c 'mcp_servers.milkrice.args=["mcp"]' \
    -c "mcp_servers.milkrice.env={MILKRICE_HOME=\"$MILKRICE_HOME\"}" \
    -o "$T/c.txt" "$q Use the milkrice MCP tools." </dev/null >/dev/null 2>&1) || true
  out=$(cat "$T/c.txt" 2>/dev/null || true)
  check "codex + mcp" "$out" "$TITLE"
else
  skip "codex + mcp (codex not installed)"
fi

# --- Installer: a throwaway HOME, so nothing in your real ~/.cursor, ~/.codex or ~/.agents changes.
H="$T/home"; mkdir -p "$H/.cursor" "$H/.codex"
echo '{"mcpServers":{"other":{"command":"x"}}}' > "$H/.cursor/mcp.json"
agents() { env -u CLAUDE_CONFIG_DIR -u CODEX_HOME -u COPILOT_HOME -u XDG_CONFIG_HOME HOME="$H" "$CLI" agents "$@" 2>&1; }
agents install cursor >/dev/null || true
agents install codex >/dev/null || true
check "agents install keeps other cursor servers" "$(cat "$H/.cursor/mcp.json" 2>&1)" '"other"' '"milkrice"'
check "agents install adds codex server" "$(cat "$H/.codex/config.toml" 2>&1)" 'mcp_servers\.milkrice'
out=$(agents status || true); check "agents status" "$out" "Cursor +connected"
out=$(agents uninstall all; cat "$H/.cursor/mcp.json"; ls "$H/.agents/skills" "$H/.codex" 2>&1)
if grep -q '"milkrice"' <<<"$out" || [ -e "$H/.codex/config.toml" ] || [ -e "$H/.agents/skills/milkrice" ]; then
  echo "FAIL  agents uninstall all"; echo "$out" | head -20; fail=$((fail+1))
else
  echo "PASS  agents uninstall all"; pass=$((pass+1))
fi

# --- Claude Code plugin
out=$(printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' | HOME="$T" PATH="$T/bin:$PATH" "$ROOT/scripts/milkrice-mcp" 2>&1 || true)
check "plugin MCP shim" "$out" "serverInfo"
if command -v claude >/dev/null; then
  out=$(claude plugin validate "$ROOT" 2>&1 || true); check "claude plugin validate" "$out" "Validation passed"
else
  skip "claude plugin validate (claude not installed)"
fi

echo "$pass passed, $fail failed, $skip skipped"; [ "$fail" = 0 ]
