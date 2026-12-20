#!/usr/bin/env python3
"""Repository invariant checker (Inner Loop enforcement).

Every failure prints the exact rule violated and a concrete FIX ROOT CAUSE hint
so agents and developers repair the underlying invariant instead of patching
symptoms.
"""

from __future__ import annotations

import json
import pathlib
import re
import subprocess
import sys
from dataclasses import dataclass

ROOT = pathlib.Path(__file__).resolve().parent.parent

LEGACY_GUI_RATCHET: dict[str, int] = {
    "src/call.rs": 2,
    "src/media.rs": 8,
    "src/tui.rs": 1,
}

def discover_gui_files() -> list[pathlib.Path]:
    return [ROOT / "src/gui.rs", *sorted((ROOT / "src/gui").rglob("*.rs"))]


def discover_ui_thread_files() -> list[pathlib.Path]:
    return [
        path
        for path in discover_gui_files()
        if path.relative_to(ROOT).as_posix() != "src/gui/worker.rs"
    ]


def discover_strict_non_gui_modules() -> list[pathlib.Path]:
    excluded = {
        "src/gui.rs",
        "src/lib.rs",
        "src/main.rs",
        *LEGACY_GUI_RATCHET.keys(),
    }
    return [
        path
        for path in sorted((ROOT / "src").glob("*.rs"))
        if path.relative_to(ROOT).as_posix() not in excluded
    ]


def discover_crate_src_files() -> list[pathlib.Path]:
    crates_dir = ROOT / "crates"
    if not crates_dir.is_dir():
        return []
    return sorted(
        path
        for src_dir in crates_dir.glob("*/src")
        if src_dir.is_dir()
        for path in src_dir.rglob("*.rs")
    )


def discover_all_prod_rs_files() -> list[pathlib.Path]:
    return [*sorted((ROOT / "src").rglob("*.rs")), *discover_crate_src_files()]


GUI_FILES = discover_gui_files()
UI_THREAD_FILES = discover_ui_thread_files()
STRICT_NON_GUI_MODULES = discover_strict_non_gui_modules()
ALL_PROD_RS_FILES = discover_all_prod_rs_files()

LITERAL_NUM_RE = re.compile(
    r"^[+-]?(?:\d+(?:_\d+)*(?:\.\d+(?:_\d+)*)?)(?:_?(?:f32|f64|usize|isize|u\d+|i\d+))?$"
)
WORKAROUND_COMMENT_RE = re.compile(
    r"//.*\b(?:HACK|WORKAROUND|TEMP\s*FIX|TEMPORARY\s*FIX|KLUDGE|XXX|FIXME|TODO)\b",
    re.IGNORECASE,
)
ZALO_HOST_LITERAL_RE = re.compile(
    r"https?://[a-z0-9._-]*zalo[a-z0-9._-]*(?:\.me|\.vn|\.com)"
)
ALLOW_ATTR_RE = re.compile(r"#!?\[allow\(([^)]+)\)\]")

LEGACY_HARDCODED_HOST_RATCHET: dict[str, int] = {
    "src/call.rs": 1,
    "src/chat.rs": 17,
    "src/gui/messages.rs": 1,
    "src/gui/stickers.rs": 2,
    "src/gui/worker.rs": 4,
    "src/login.rs": 2,
    "src/session.rs": 51,
    "src/socket.rs": 1,
}

MAX_LINT_SUPPRESSIONS: dict[str, int] = {
    "unused_variables": 1,
    "clippy::result_large_err": 1,
    "clippy::too_many_arguments": 21,
}

# `eframe` features that `default-features = false` drops but Linux window identity needs (R13).
EFRAME_LINUX_FEATURES = ("wayland", "x11")

# Ratchets: these technical-debt ceilings may only shrink, never grow.
MAX_REGULAR_COMMENTS = 1238
MAX_GUI_MANUAL_TIMERS = 33


@dataclass
class Violation:
    rule: str
    location: str
    snippet: str
    fix_hint: str


def split_prod_lines(path: pathlib.Path) -> list[tuple[int, str]]:
    """Return 1-based production lines before the file's `#[cfg(test)]` block."""
    if not path.exists():
        return []
    lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    out: list[tuple[int, str]] = []
    for idx, line in enumerate(lines, start=1):
        if line.strip().startswith("#[cfg(test)]"):
            break
        out.append((idx, line))
    return out


def strip_strings_and_comments(line: str) -> str:
    """Mask string literals and line comments so code-pattern scans ignore prose."""
    out: list[str] = []
    i = 0
    n = len(line)
    in_str = False
    while i < n:
        ch = line[i]
        if not in_str and ch == "/" and i + 1 < n and line[i + 1] == "/":
            break
        if ch == '"' and (i == 0 or line[i - 1] != "\\"):
            if in_str:
                in_str = False
                out.append('"')
                i += 1
                continue
            # Ignore raw byte/string prefixes lightly; standard string toggle
            in_str = True
            out.append('"')
            i += 1
            continue
        if not in_str:
            out.append(ch)
        i += 1
    return "".join(out)


def check_r1_no_gui_unwrap() -> list[Violation]:
    violations: list[Violation] = []
    fix = (
        "FIX ROOT CAUSE: Replace `.unwrap()` / `.expect(...)` with `if let`, `match`, "
        "`let ... else`, or `unwrap_or_else` so UI/worker threads cannot panic on "
        "unexpected network payloads, cache misses, or window states."
    )
    for path in GUI_FILES:
        for lineno, raw in split_prod_lines(path):
            code = strip_strings_and_comments(raw)
            if ".unwrap()" in code or ".expect(" in code:
                violations.append(
                    Violation(
                        rule="R1:no-gui-unwrap",
                        location=f"{path.relative_to(ROOT)}:{lineno}",
                        snippet=raw.strip(),
                        fix_hint=fix,
                    )
                )
    return violations


def extract_clamp_calls(text: str) -> list[tuple[int, str, str]]:
    """Find `.clamp(arg1, arg2)` calls and return (line_number, arg1, arg2)."""
    results: list[tuple[int, str, str]] = []
    needle = ".clamp("
    start = 0
    while True:
        idx = text.find(needle, start)
        if idx == -1:
            break
        lineno = text.count("\n", 0, idx) + 1
        pos = idx + len(needle)
        depth = 1
        comma_pos = -1
        end_pos = -1
        while pos < len(text) and depth > 0:
            c = text[pos]
            if c == "(":
                depth += 1
            elif c == ")":
                depth -= 1
                if depth == 0:
                    end_pos = pos
                    break
            elif c == "," and depth == 1 and comma_pos == -1:
                comma_pos = pos
            pos += 1
        if end_pos != -1 and comma_pos != -1:
            arg1 = " ".join(text[idx + len(needle) : comma_pos].split())
            arg2 = " ".join(text[comma_pos + 1 : end_pos].split())
            results.append((lineno, arg1, arg2))
            start = idx + len(needle)
        else:
            start = idx + len(needle)
    return results


def parse_literal(expr: str) -> float | None:
    m = LITERAL_NUM_RE.match(expr.strip())
    if not m:
        return None
    cleaned = re.sub(r"_?(?:f32|f64|usize|isize|u\d+|i\d+)$", "", expr.strip())
    cleaned = cleaned.replace("_", "")
    try:
        return float(cleaned)
    except ValueError:
        return None


def check_r2_safe_clamp() -> list[Violation]:
    violations: list[Violation] = []
    fix = (
        "FIX ROOT CAUSE: On minimized/narrow windows or malformed media metadata, dynamic "
        "bounds can invert (`max < min`) and panic `f32::clamp`. Guard with "
        "`.clamp(MIN.min(max), max)` or `.clamp(min, max.max(min))`."
    )
    for path in GUI_FILES:
        prod_text = "\n".join(raw for _, raw in split_prod_lines(path))
        for lineno, arg1, arg2 in extract_clamp_calls(prod_text):
            lit1 = parse_literal(arg1)
            lit2 = parse_literal(arg2)
            if lit1 is not None and lit2 is not None:
                if lit1 > lit2:
                    violations.append(
                        Violation(
                            rule="R2:safe-clamp",
                            location=f"{path.relative_to(ROOT)}:{lineno}",
                            snippet=f".clamp({arg1}, {arg2})",
                            fix_hint=fix,
                        )
                    )
                continue
            # Dynamic bound(s): require explicit `.min(` on min or `.max(` on max
            has_guard = (".max(" in arg2) or (".min(" in arg1)
            # Zero lower bound vs non-negative upper expressions is still safer if .max(0.0),
            # flag positive literal min without .min(...) against dynamic max without .max(...)
            if not has_guard and lit1 is not None and lit1 > 0.0 and lit2 is None:
                violations.append(
                    Violation(
                        rule="R2:safe-clamp",
                        location=f"{path.relative_to(ROOT)}:{lineno}",
                        snippet=f".clamp({arg1}, {arg2})",
                        fix_hint=fix,
                    )
                )
    return violations


def check_r3_architecture_boundaries() -> list[Violation]:
    violations: list[Violation] = []
    fix = (
        "FIX ROOT CAUSE: Domain/protocol/storage modules under `src/` must not import "
        "`crate::gui`. Emit domain events, return `Result`, or accept a trait/sender "
        "injected by `src/gui/worker.rs` instead."
    )
    for path in STRICT_NON_GUI_MODULES:
        for lineno, raw in split_prod_lines(path):
            code = strip_strings_and_comments(raw)
            if "crate::gui" in code:
                violations.append(
                    Violation(
                        rule="R3:arch-boundary",
                        location=f"{path.relative_to(ROOT)}:{lineno}",
                        snippet=raw.strip(),
                        fix_hint=fix,
                    )
                )
    for rel, max_allowed in LEGACY_GUI_RATCHET.items():
        path = ROOT / rel
        hits: list[tuple[int, str]] = []
        for lineno, raw in split_prod_lines(path):
            if "crate::gui" in strip_strings_and_comments(raw):
                hits.append((lineno, raw.strip()))
        if len(hits) > max_allowed:
            lineno, snippet = hits[-1]
            violations.append(
                Violation(
                    rule="R3:arch-boundary-ratchet",
                    location=f"{rel}:{lineno} (found {len(hits)} > limit {max_allowed})",
                    snippet=snippet,
                    fix_hint=fix,
                )
            )
    return violations


def check_r4_fragile_patterns_and_workaround_comments() -> list[Violation]:
    violations: list[Violation] = []
    sleep_fix = (
        "FIX ROOT CAUSE: Never call `thread::sleep` on the immediate-mode egui UI thread; "
        "it freezes IME input and scrolling. Move blocking waits into `src/gui/worker.rs` "
        "or use non-blocking frame state transitions."
    )
    for path in UI_THREAD_FILES:
        for lineno, raw in split_prod_lines(path):
            code = strip_strings_and_comments(raw)
            if "thread::sleep(" in code:
                violations.append(
                    Violation(
                        rule="R4:no-ui-thread-sleep",
                        location=f"{path.relative_to(ROOT)}:{lineno}",
                        snippet=raw.strip(),
                        fix_hint=sleep_fix,
                    )
                )

    comment_fix = (
        "FIX ROOT CAUSE: Remove HACK/WORKAROUND/TEMP FIX/FIXME justification comments by "
        "fixing the underlying state or API invariant and locking it with a unit/property test."
    )
    for path in ALL_PROD_RS_FILES:
        for lineno, raw in split_prod_lines(path):
            if WORKAROUND_COMMENT_RE.search(raw):
                violations.append(
                    Violation(
                        rule="R4:no-workaround-comments",
                        location=f"{path.relative_to(ROOT)}:{lineno}",
                        snippet=raw.strip(),
                        fix_hint=comment_fix,
                    )
                )
    return violations


def check_r5_data_hygiene() -> list[Violation]:
    violations: list[Violation] = []
    tracked_fix = (
        "FIX ROOT CAUSE: Never commit runtime account databases, session tokens, or logs. "
        "Run `git rm --cached <file>` and ensure `.gitignore` covers `session.json`, "
        "`accounts/`, `*.db`, and `crash.log`."
    )
    try:
        res = subprocess.run(
            ["git", "ls-files"],
            cwd=ROOT,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
        if res.returncode == 0:
            forbidden_re = re.compile(
                r"(^|/)session\.json$|^accounts/|\.db$|\.db-(?:wal|shm)$|(^|/)crash\.log$|(^|/)app_lock\.json$"
            )
            for tracked in res.stdout.splitlines():
                if forbidden_re.search(tracked.strip()):
                    violations.append(
                        Violation(
                            rule="R5:no-tracked-secrets",
                            location=tracked.strip(),
                            snippet=tracked.strip(),
                            fix_hint=tracked_fix,
                        )
                    )
    except OSError:
        pass

    allowed_session_writers = {"src/session.rs", "src/account_manager.rs"}
    write_fix = (
        "FIX ROOT CAUSE: Route all `session.json` writes through `Session::save` / "
        "`account_manager` so multi-account isolation and atomic writes are never bypassed."
    )
    for path in sorted((ROOT / "src").rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        if rel in allowed_session_writers:
            continue
        for lineno, raw in split_prod_lines(path):
            if "fs::write" in raw and "session.json" in raw:
                violations.append(
                    Violation(
                        rule="R5:no-direct-session-write",
                        location=f"{rel}:{lineno}",
                        snippet=raw.strip(),
                        fix_hint=write_fix,
                    )
                )
    return violations


def check_r6_comment_budget() -> list[Violation]:
    violations: list[Violation] = []
    regular_count = 0
    for path in ALL_PROD_RS_FILES:
        for _, raw in split_prod_lines(path):
            s = raw.strip()
            if s.startswith("//") and not (s.startswith("///") or s.startswith("//!")):
                regular_count += 1
    if regular_count > MAX_REGULAR_COMMENTS:
        violations.append(
            Violation(
                rule="R6:comment-budget-ratchet",
                location=f"src/**/*.rs + crates/*/src/**/*.rs (count={regular_count} > limit={MAX_REGULAR_COMMENTS})",
                snippet=f"{regular_count} regular // comments in production code",
                fix_hint=(
                    f"FIX ROOT CAUSE: Agents must not add `//` comments to justify workarounds or "
                    f"restate obvious code. Express intent with clear types/helpers/tests and keep "
                    f"regular `//` comments <= {MAX_REGULAR_COMMENTS}."
                ),
            )
        )
    return violations


def check_r7_no_new_manual_timers() -> list[Violation]:
    violations: list[Violation] = []
    timer_count = 0
    last_hit = ""
    for path in GUI_FILES:
        for lineno, raw in split_prod_lines(path):
            code = strip_strings_and_comments(raw)
            if "Instant::now()" in code:
                timer_count += 1
                last_hit = f"{path.relative_to(ROOT)}:{lineno}"
    if timer_count > MAX_GUI_MANUAL_TIMERS:
        violations.append(
            Violation(
                rule="R7:no-new-manual-timers",
                location=f"{last_hit} (count={timer_count} > limit={MAX_GUI_MANUAL_TIMERS})",
                snippet=f"{timer_count} Instant::now() calls in src/gui/",
                fix_hint=(
                    f"FIX ROOT CAUSE: Do not add ad-hoc `Instant::now()` manual timers in GUI code; "
                    f"they introduce subtle polling/debounce bugs. Model transitions explicitly or drive "
                    f"timed events from `src/gui/worker.rs` (limit <= {MAX_GUI_MANUAL_TIMERS})."
                ),
            )
        )
    return violations


def check_r8_no_windows_powershell_gui_notify() -> list[Violation]:
    violations: list[Violation] = []
    fix = (
        "FIX ROOT CAUSE: On Windows, chat/reaction/background alerts must use the custom "
        "ctdozlite corner popup (`IncomingPopupState`) and `crate::media::play_notification_chime()`, "
        "never PowerShell `os_notify`. Gate any `os_notify::notify*`/`play_notification_sound` in "
        "GUI files behind `#[cfg(not(target_os = \"windows\"))]`."
    )
    notify_re = re.compile(r"os_notify::(?:notify|notify_chat_batch|play_notification_sound)\s*\(")
    for path in GUI_FILES:
        lines = split_prod_lines(path)
        for idx, (lineno, raw) in enumerate(lines):
            code = strip_strings_and_comments(raw)
            if not notify_re.search(code):
                continue
            window_prev = "\n".join(prev_raw for _, prev_raw in lines[max(0, idx - 6) : idx])
            if 'not(target_os = "windows")' not in window_prev:
                violations.append(
                    Violation(
                        rule="R8:no-windows-powershell-notify",
                        location=f"{path.relative_to(ROOT)}:{lineno}",
                        snippet=raw.strip(),
                        fix_hint=fix,
                    )
                )
    return violations


def strip_line_comment(line: str) -> str:
    """Strip trailing `//` line comments while preserving string literal contents."""
    out: list[str] = []
    i = 0
    n = len(line)
    in_str = False
    while i < n:
        ch = line[i]
        if not in_str and ch == "/" and i + 1 < n and line[i + 1] == "/":
            break
        if ch == '"' and (i == 0 or line[i - 1] != "\\"):
            in_str = not in_str
        out.append(ch)
        i += 1
    return "".join(out)


def check_r9_hardcoded_zalo_hosts() -> list[Violation]:
    violations: list[Violation] = []
    fix = (
        "FIX ROOT CAUSE: All Zalo service hosts belong in `src/endpoints.rs` (`DEFAULT_BASE`, "
        "`SERVICE_SPECS`, etc.). Replace inline `https://*zalo*` literals with constants or "
        "getters from `crate::endpoints`."
    )
    for path in ALL_PROD_RS_FILES:
        rel = path.relative_to(ROOT).as_posix()
        if rel == "src/endpoints.rs" or rel.startswith("src/bin/"):
            continue
        hits: list[tuple[int, str]] = []
        for lineno, raw in split_prod_lines(path):
            code = strip_line_comment(raw)
            if ZALO_HOST_LITERAL_RE.search(code):
                hits.append((lineno, raw.strip()))
        max_allowed = LEGACY_HARDCODED_HOST_RATCHET.get(rel, 0)
        if len(hits) > max_allowed:
            lineno, snippet = hits[-1]
            violations.append(
                Violation(
                    rule="R9:no-hardcoded-zalo-hosts",
                    location=f"{rel}:{lineno} (found {len(hits)} > limit {max_allowed})",
                    snippet=snippet,
                    fix_hint=fix,
                )
            )
    return violations


def check_r10_lint_suppressions() -> list[Violation]:
    violations: list[Violation] = []
    fix = (
        "FIX ROOT CAUSE: Do not silence warnings with `#[allow(...)]` or `#![allow(...)]`. "
        "Remove dead items, narrow platform compilation with `#[cfg(...)]`, or refactor the "
        "signature/control flow cleanly."
    )
    found_map: dict[str, list[tuple[str, int, str]]] = {}
    for path in ALL_PROD_RS_FILES:
        rel = path.relative_to(ROOT).as_posix()
        for lineno, raw in split_prod_lines(path):
            code = strip_line_comment(raw)
            for match in ALLOW_ATTR_RE.finditer(code):
                for token in match.group(1).split(","):
                    name = token.strip()
                    if name:
                        found_map.setdefault(name, []).append((rel, lineno, raw.strip()))
    for name, entries in sorted(found_map.items()):
        max_allowed = MAX_LINT_SUPPRESSIONS.get(name, 0)
        if len(entries) > max_allowed:
            rel, lineno, snippet = entries[-1]
            violations.append(
                Violation(
                    rule="R10:lint-suppression-ratchet",
                    location=f"{rel}:{lineno} (allow({name}) count={len(entries)} > limit {max_allowed})",
                    snippet=snippet,
                    fix_hint=fix,
                )
            )
    return violations


def check_r11_no_legacy_root_re_notes() -> list[Violation]:
    legacy_dir = ROOT / "re-notes"
    if not legacy_dir.is_dir():
        return []
    files = sorted(p for p in legacy_dir.rglob("*") if p.is_file())
    if not files:
        return []
    first = files[0].relative_to(ROOT).as_posix()
    return [
        Violation(
            rule="R11:no-legacy-root-re-notes",
            location=f"{first} (found {len(files)} file(s) under re-notes/)",
            snippet=first,
            fix_hint=(
                "FIX ROOT CAUSE: Legacy top-level `re-notes/` was consolidated into `docs/re-notes/`. "
                "Place protocol notes in `docs/re-notes/` and never dump retired code comments into markdown files."
            ),
        )
    ]


def check_r12_canonical_group_id_boundary() -> list[Violation]:
    """Allow `format!(\"g{...}\")` strictly inside `chat::group_wire_id` (`#287`)."""
    violations: list[Violation] = []
    pattern = re.compile(r'format!\(\s*"g(?:\{|\{\})')
    fix = (
        "FIX ROOT CAUSE: Use canonical bare `<gid>` (`crate::chat::canonical_group_id`) in domain/"
        "store code, and format `g<gid>` wire IDs exclusively through `crate::chat::group_wire_id`."
    )
    in_wire_helper = False
    for path in ALL_PROD_RS_FILES:
        rel = path.relative_to(ROOT).as_posix()
        for lineno, raw in split_prod_lines(path):
            code = strip_line_comment(raw)
            if rel == "src/chat.rs":
                if "pub fn group_wire_id(" in code:
                    in_wire_helper = True
                elif in_wire_helper and raw.strip() == "}":
                    in_wire_helper = False
            if pattern.search(code) and not (rel == "src/chat.rs" and in_wire_helper):
                violations.append(
                    Violation(
                        rule="R12:canonical-group-id-boundary",
                        location=f"{rel}:{lineno}",
                        snippet=raw.strip(),
                        fix_hint=fix,
                    )
                )
    return violations
def check_r13_eframe_linux_window_features(manifest: pathlib.Path = ROOT / "Cargo.toml") -> list[Violation]:
    """Keep egui-winit's Linux window attributes compiled in.

    winit still gets its Wayland/X11 backends through glutin-winit, so the app starts either way. But egui-winit
    only applies `ViewportBuilder::with_app_id` (Wayland `xdg_toplevel.set_app_id`) and the X11 window type behind
    its own `wayland` / `x11` features, which `eframe` forwards and `default-features = false` turns off.

    The manifest is read through `cargo metadata`, Cargo's own parser, so every TOML spelling Cargo accepts
    (quoted keys, either string quote, inline or `[dependencies.eframe]` tables, renames) is judged the same way.
    """
    rule = "R13:eframe-linux-window-features"
    fix = (
        'FIX ROOT CAUSE: Keep "wayland" and "x11" in the `eframe` features in Cargo.toml (or drop '
        "`default-features = false`). Without them the Wayland app_id is never sent, so GNOME/KDE docks cannot "
        "match the window to ctdozlite.desktop and show a second, unpinned icon."
    )
    location = manifest.relative_to(ROOT).as_posix() if manifest.is_relative_to(ROOT) else str(manifest)
    try:
        res = subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version", "1", "--offline", "--manifest-path", str(manifest)],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except FileNotFoundError:
        return [
            Violation(
                rule=rule,
                location=location,
                snippet="`cargo` was not found on PATH",
                fix_hint="FIX ROOT CAUSE: Install the Rust toolchain (or put `cargo` on PATH) before running this "
                "checker; R13 reads the manifest through `cargo metadata`.",
            )
        ]
    if res.returncode != 0:
        lines = res.stderr.strip().splitlines()
        return [
            Violation(
                rule=rule,
                location=location,
                snippet=lines[-1] if lines else f"cargo metadata exited with {res.returncode}",
                fix_hint="FIX ROOT CAUSE: Make `cargo metadata --no-deps --offline` succeed on this manifest; "
                "R13 cannot verify the `eframe` features otherwise.",
            )
        ]

    manifest_path = manifest.resolve()
    packages = [
        pkg for pkg in json.loads(res.stdout)["packages"] if pathlib.Path(pkg["manifest_path"]).resolve() == manifest_path
    ]
    declarations = [
        dep
        for pkg in packages
        for dep in pkg["dependencies"]
        if dep["name"] == "eframe" and dep["kind"] is None
    ]
    if not declarations:
        return [
            Violation(
                rule=rule,
                location=location,
                snippet="no `eframe` dependency found",
                fix_hint="FIX ROOT CAUSE: R13 guards the `eframe` dependency of this package; update R13 together "
                "with any change that drops or renames that dependency.",
            )
        ]

    violations: list[Violation] = []
    for dep in declarations:
        if dep["uses_default_features"]:
            continue
        missing = [name for name in EFRAME_LINUX_FEATURES if name not in dep["features"]]
        if not missing:
            continue
        table = f"target.'{dep['target']}'.dependencies" if dep["target"] else "dependencies"
        violations.append(
            Violation(
                rule=rule,
                location=f"{location} [{table}] {dep['rename'] or 'eframe'} (missing {', '.join(missing)})",
                snippet=f"default-features = false, features = {dep['features']}",
                fix_hint=fix,
            )
        )
    return violations

def main() -> int:
    checks = [
        ("R1 Panic-free GUI (.unwrap/.expect)", check_r1_no_gui_unwrap),
        ("R2 Safe dynamic .clamp(min, max)", check_r2_safe_clamp),
        ("R3 Layer boundaries (non-GUI -> GUI)", check_r3_architecture_boundaries),
        (
            "R4 No UI sleep & no HACK/WORKAROUND comments",
            check_r4_fragile_patterns_and_workaround_comments,
        ),
        ("R5 Session/data & git tracking hygiene", check_r5_data_hygiene),
        (f"R6 Regular comment ratchet (<= {MAX_REGULAR_COMMENTS})", check_r6_comment_budget),
        (f"R7 Manual GUI timer ratchet (<= {MAX_GUI_MANUAL_TIMERS})", check_r7_no_new_manual_timers),
        ("R8 Custom popup on Windows (no PowerShell notify)", check_r8_no_windows_powershell_gui_notify),
        ("R9 Single source of truth for Zalo hosts (endpoints.rs)", check_r9_hardcoded_zalo_hosts),
        ("R10 Lint suppression ratchet (allow attributes)", check_r10_lint_suppressions),
        ("R11 Legacy top-level re-notes prohibition", check_r11_no_legacy_root_re_notes),
        ("R12 Canonical group ID boundary (group_wire_id)", check_r12_canonical_group_id_boundary),
        ("R13 eframe keeps Linux window features (wayland, x11)", check_r13_eframe_linux_window_features),
    ]

    all_violations: list[Violation] = []
    for label, fn in checks:
        found = fn()
        status = "PASS" if not found else f"FAIL ({len(found)})"
        print(f"[{status}] {label}")
        all_violations.extend(found)

    if not all_violations:
        print("\nAll repository invariants satisfied (0 violations).")
        return 0

    print(f"\nFound {len(all_violations)} invariant violation(s):\n")
    for v in all_violations:
        print(f"- [{v.rule}] {v.location}")
        print(f"    code: {v.snippet}")
        print(f"    {v.fix_hint}\n")
    return 1


if __name__ == "__main__":
    sys.exit(main())
