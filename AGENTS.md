# AGENTS.md

Native Rust Zalo client (`ctdozlite`). Commands: `python -B scripts/check_invariants.py` | `cargo build --locked` | `cargo build --release --locked --bin ctdozlite` | `cargo test --locked` | `cargo clippy --all-targets -- -D warnings`. Requires `CMAKE_POLICY_VERSION_MINIMUM=3.5` on CMake 4.x.

## Irreducible Guardrails

- **Language contract:** Rust comments and log lines are English; user-facing UI/warning/error strings are Vietnamese.
- **Verification placement:** Put regression suites under `tests/` (not `#[cfg(test)]` inside `src/`), use `:memory:` SQLite, and make zero live network or real `session.json` calls.
- **Protocol & crypto safety:** Do not alter cipher/signing flows without `docs/re-notes/` capture evidence; compare secrets in constant time, zeroize key buffers, and never log/commit `session.json`, `*.db`, cookies, `zpw_sek`, `zpw_enk`, or IMEI.
- **Git gate:** Never run `git commit` or `git push` without explicit approval.

## Automated Rule Enforcement

| Rule | Enforced by |
| :--- | :--- |
| Panic-free `.unwrap()`/`.expect()` & `.clamp()` (`R1`, `R2`); boundaries, timers & popup (`R3`–`R8`) | `scripts/check_invariants.py` |
| `endpoints.rs` hosts (`R9`), `allow` ratchet (`R10`), no `re-notes/` (`R11`), `group_wire_id` (`R12`) | `scripts/check_invariants.py` |

## Commands

| Task | Command |
| :--- | :--- |
| Test | `cargo nextest run --locked` |
| Test (doctests) | `cargo test --locked --doc` |
| Test (single test / filter) | `cargo test --locked <filter>` |

**Build cache in multi-worktree work:** give each worktree its own `CARGO_TARGET_DIR` under `~/.cache/` (e.g. `ctdozlite-target-<lane>` on the home disk — never a worktree-local `target/` on the 7G `/tmp` tmpfs) and delete lane targets after merge. A single target dir shared across worktrees poisons cargo fingerprints (dep-info paths differ per tree), producing stale test binaries or forced full rebuilds. Never run cargo in the main checkout with a worktree's target dir. If a binary looks stale, run `cargo clean -p ctdozlite` in that worktree (keeps warm dependencies) instead of switching to a fresh target dir. The integrator tree may keep one shared target of its own.

## CodeGraph

When a `.codegraph/` index exists at the repo root, reach for CodeGraph before grep/glob/Read to locate or understand code: the MCP tool `codegraph_codegraph_explore` (pass `projectPath`; OpenCode prefixes the server key, other agents may list it as `codegraph_explore`) or the shell fallback `codegraph explore "<symbol names or question>"`. One call returns the relevant symbols' verbatim source plus the call paths between them (including dynamic-dispatch hops grep cannot follow) and a blast-radius list.

- **Subagents and lanes:** the index is per path (nearest `.codegraph/` at or above `projectPath`), so run `codegraph init` once inside your own worktree before exploring (seconds for this repo) and pass that worktree as `projectPath`. The index auto-syncs while the project is open, and a new index is picked up live without a restart.
- `.codegraph/` is machine-local and never committed (ignored through the developer's global git ignore here). Indexing any other project is the user's decision.
- Keep Read/Grep for exact-line verification, configuration and non-source files. Explore payloads are dense and stay in context, so prefer narrow queries in long sessions.
- **Memory cap:** this machine has ~13Gi RAM; each worktree index spawns a ~0.5GB serve process. Cap concurrent lanes at ~10-12 and do not `codegraph init` in dozens of lane worktrees.
