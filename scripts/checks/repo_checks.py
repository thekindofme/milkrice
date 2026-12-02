#!/usr/bin/env python3
"""Repo-wide checks that compilers and linters can't do.

Run from anywhere: `python3 scripts/checks/repo_checks.py`. CI runs it on every pull
request. Each check prints the offending file and line and says how to fix it. Standard
library only, so it needs no install.

The allowlists below are part of the contract: adding an entry is a decision that shows up
in review, with its reason next to it.
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

# --- Allowlists -------------------------------------------------------------------------

# Every host the shipped code names, and why. Milkrice is telemetry-free: a new host here
# needs a user-visible reason, and "analytics" is never one.
APP_HOSTS = {
    "huggingface.co": "speech and speaker model downloads, started by the user",
    "github.com": "release downloads, update checks and links to the project",
    "ollama.com": "link shown when the user picks the Ollama provider",
    "opencode.ai": "schema URL written into the OpenCode config",
    "127.0.0.1": "local Ollama server",
    "meet.google.com": "meeting-link detection (never contacted)",
    "zoom.us": "meeting-link detection (never contacted)",
    "calendar.google.com": "help text and test data for calendar feeds",
    "milkrice.yasithfernando.com": "links to the project's own website",
    "schema.tauri.app": "JSON schema reference in tauri.conf.json",
    "example.com": "placeholder in tests and examples",
    "www.w3.org": "XML/SVG namespace",
    "asset.localhost": "Tauri's local asset protocol",
}

# Hosts the website may load resources from. Scripts may never come from another host.
SITE_RESOURCE_HOSTS = {
    "fonts.googleapis.com": "web fonts",
    "fonts.gstatic.com": "web fonts",
    "milkrice.yasithfernando.com": "canonical and social-card URLs",
}

# Commands registered in Rust that the UI doesn't call. Should shrink, not grow.
COMMANDS_WITHOUT_UI_CALLER = {
    "pause_recording": "kept for the tray/shortcut path; remove if that never ships",
}

# Largest allowed line count per source file. Files not listed get DEFAULT_MAX_LINES.
# These are ceilings for files that are already too big, set a little above their current
# size. When a file hits its ceiling, split it; raise the number only with a reason.
DEFAULT_MAX_LINES = 900
MAX_LINES = {
    "ui/app.js": 2100,
    "crates/milkrice-core/src/agents_install.rs": 1550,
    "site/css/site.css": 1100,
    "src-tauri/src/commands.rs": 1100,
    "crates/milkrice-core/src/store.rs": 1100,
    "crates/milkrice-core/src/session.rs": 1000,
}
SIZE_CHECKED_SUFFIXES = {".rs", ".js", ".css", ".py", ".sh"}

# ----------------------------------------------------------------------------------------

errors: list[str] = []


def fail(check: str, where: str, message: str) -> None:
    errors.append(f"[{check}] {where}: {message}")


def tracked_files() -> list[Path]:
    out = subprocess.run(
        ["git", "ls-files", "-z"], cwd=ROOT, check=True, capture_output=True
    ).stdout.decode()
    return [ROOT / p for p in out.split("\0") if p and (ROOT / p).is_file()]


def rel(p: Path) -> str:
    return p.relative_to(ROOT).as_posix()


def read(p: Path) -> str:
    return p.read_text(encoding="utf-8", errors="replace")


FILES = tracked_files()


def files_under(*prefixes: str, suffixes: set[str]) -> list[Path]:
    return [
        p
        for p in FILES
        if p.suffix in suffixes and any(rel(p).startswith(pre) for pre in prefixes)
    ]


def check_commands() -> None:
    """Every `invoke("x")` in the UI has a registered Rust command, and the reverse."""
    # Every UI script except the design-preview stubs.
    ui = "\n".join(read(p) for p in sorted((ROOT / "ui").glob("*.js")) if p.name != "mock.js")
    called = set(re.findall(r"""\binvoke\(\s*["']([a-z_0-9]+)["']""", ui))
    lib = read(ROOT / "src-tauri/src/lib.rs")
    m = re.search(r"generate_handler!\[(.*?)\]", lib, re.S)
    if not m:
        fail("commands", "src-tauri/src/lib.rs", "could not find generate_handler![...]")
        return
    registered = {name.split("::")[-1] for name in re.findall(r"[a-z_0-9:]+", m.group(1))}
    for name in sorted(called - registered):
        fail(
            "commands",
            "ui/app.js",
            f'invoke("{name}") has no command registered in src-tauri/src/lib.rs',
        )
    for name in sorted(registered - called - set(COMMANDS_WITHOUT_UI_CALLER)):
        fail(
            "commands",
            "src-tauri/src/lib.rs",
            f"command `{name}` is registered but the UI never calls it. Remove it, or add "
            "it to COMMANDS_WITHOUT_UI_CALLER with a reason",
        )
    for name in sorted(set(COMMANDS_WITHOUT_UI_CALLER) & called):
        fail(
            "commands",
            "scripts/checks/repo_checks.py",
            f"`{name}` is called by the UI now; drop it from COMMANDS_WITHOUT_UI_CALLER",
        )


HOST_RE = re.compile(r"https?://([A-Za-z0-9.-]+)")


def check_app_hosts() -> None:
    """The app only names hosts on the allowlist (the telemetry-free rule)."""
    for p in files_under(
        "crates/", "src-tauri/", "ui/", suffixes={".rs", ".js", ".html", ".json", ".toml"}
    ):
        if p.name == "Cargo.lock":
            continue
        for n, line in enumerate(read(p).splitlines(), 1):
            for host in HOST_RE.findall(line):
                host = host.rstrip(".")
                if host not in APP_HOSTS:
                    fail(
                        "network",
                        f"{rel(p)}:{n}",
                        f"new host `{host}`. Milkrice is telemetry-free; if the user "
                        "benefits from this connection, add the host to APP_HOSTS with "
                        "the reason",
                    )


def check_site() -> None:
    """Website: no third-party scripts, links resolve, one stylesheet version, no orphans."""
    site = ROOT / "site"
    pages = [p for p in FILES if p.suffix == ".html" and rel(p).startswith("site/")]
    css_versions: dict[str, list[str]] = {}
    referenced: set[str] = set()
    site_text = ""
    for p in files_under("site/", "functions/", suffixes={".html", ".css", ".js"}):
        site_text += read(p)

    for p in pages:
        text = read(p)
        for tag, url in re.findall(r"<(script|link|img|source|video|iframe)\b[^>]*?\b(?:src|href)=\"([^\"]+)\"", text):
            m = HOST_RE.match(url)
            if m:
                host = m.group(1)
                if tag in ("script", "iframe"):
                    fail("site", rel(p), f"<{tag}> loads from {host}; the site ships no third-party scripts")
                elif tag != "link" and host not in SITE_RESOURCE_HOSTS:
                    fail("site", rel(p), f"<{tag}> loads from `{host}`, which is not in SITE_RESOURCE_HOSTS")
        for url in re.findall(r"<link\b[^>]*\brel=\"(?:stylesheet|preconnect|preload)\"[^>]*\bhref=\"([^\"]+)\"", text):
            m = HOST_RE.match(url)
            if m and m.group(1) not in SITE_RESOURCE_HOSTS:
                fail("site", rel(p), f"stylesheet/preload from `{m.group(1)}`, which is not in SITE_RESOURCE_HOSTS")
        for url in re.findall(r"\b(?:src|href|poster)=\"([^\"]+)\"", text):
            if re.match(r"(?:[a-z][a-z0-9+.-]*:|//|#|\{)", url):
                continue
            path, _, _frag = url.partition("#")
            path, _, query = path.partition("?")
            if not path:
                continue
            if path.startswith("/"):
                # Root-relative: a page, a Pages function, or a file under site/.
                target = site / path.lstrip("/")
                ok = (
                    target.exists()
                    or (site / (path.strip("/") + ".html")).exists()
                    or (ROOT / "functions" / (path.strip("/") + ".js")).exists()
                    or path == "/"
                )
            else:
                target = (p.parent / path).resolve()
                ok = target.exists() or target.with_suffix(".html").exists()
            if not ok:
                fail("site", rel(p), f'broken link "{url}"')
            if path.endswith("site.css"):
                css_versions.setdefault(query, []).append(rel(p))

    if len(css_versions) > 1:
        detail = "; ".join(f"?{v or '(none)'} in {', '.join(ps)}" for v, ps in sorted(css_versions.items()))
        fail("site", "site/", f"pages load different site.css versions ({detail}). Use one value everywhere")

    for p in FILES:
        r = rel(p)
        if r.startswith("site/assets/") and p.name not in site_text:
            fail("site", r, "asset is not referenced by any page, stylesheet or script. Delete it")
    for p in files_under("site/js/", "site/film/", suffixes={".js"}):
        if p.name not in "".join(read(q) for q in pages):
            fail("site", rel(p), "script is not loaded by any page. Delete it")


def check_markers() -> None:
    """Leftovers: untracked TODOs, debug logging, generator tags."""
    todo = re.compile(r"\b(TODO|FIXME|XXX|HACK)\b(?!\s*\(#\d+\))")
    for p in files_under(
        "crates/", "src-tauri/", "ui/", "site/", "functions/", "scripts/",
        suffixes={".rs", ".js", ".css", ".py", ".sh", ".html"},
    ):
        r = rel(p)
        if r == "scripts/checks/repo_checks.py":
            continue
        for n, line in enumerate(read(p).splitlines(), 1):
            if todo.search(line):
                fail("markers", f"{r}:{n}", "TODO/FIXME without an issue. Do it now, or write `TODO(#123)`")
            if p.suffix == ".js" and re.search(r"\bconsole\.(log|debug)\(", line):
                fail("markers", f"{r}:{n}", "debug logging left in. Remove it (console.warn/error are fine)")
            if p.suffix == ".rs" and re.search(r"//.*\bOWNER:", line):
                fail("markers", f"{r}:{n}", "`OWNER:` tag describes how the code was written, not the code. Remove it")


def check_sizes() -> None:
    """No source file grows past its ceiling."""
    for p in FILES:
        r = rel(p)
        if p.suffix not in SIZE_CHECKED_SUFFIXES or "/tests/" in r or r.startswith("site/film/"):
            continue
        lines = read(p).count("\n")
        limit = MAX_LINES.get(r, DEFAULT_MAX_LINES)
        if lines > limit:
            fail(
                "size",
                r,
                f"{lines} lines, over its ceiling of {limit}. Split the file by "
                "responsibility instead of growing it",
            )
    for r in MAX_LINES:
        if not (ROOT / r).exists():
            fail("size", "scripts/checks/repo_checks.py", f"MAX_LINES names `{r}`, which no longer exists")


def check_versions() -> None:
    """The three places that carry the app version agree (see docs/RELEASING.md)."""
    found = {}
    for path, pattern in (
        ("Cargo.toml", r'(?m)^version = "([^"]+)"'),
        ("src-tauri/tauri.conf.json", r'"version": "([^"]+)"'),
        (".claude-plugin/plugin.json", r'"version": "([^"]+)"'),
    ):
        m = re.search(pattern, read(ROOT / path))
        if not m:
            fail("version", path, "no version found")
        else:
            found[path] = m.group(1)
    if len(set(found.values())) > 1:
        fail("version", "Cargo.toml", "versions differ: " + ", ".join(f"{k}={v}" for k, v in found.items()))


def main() -> int:
    for check in (check_commands, check_app_hosts, check_site, check_markers, check_sizes, check_versions):
        check()
    if errors:
        print("\n".join(errors))
        print(f"\n{len(errors)} problem(s). See CONTRIBUTING.md, 'Checks'.")
        return 1
    print("repo checks: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())
