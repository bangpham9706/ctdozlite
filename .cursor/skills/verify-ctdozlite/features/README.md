# `ctdozlite` verification map

This directory is the maintained feature verification source for `ctdozlite`. Read this index before driving the application, then follow the matching feature recipe.

## Baseline preconditions

- Build `ctdozlite` cleanly (`cargo build --locked --bin ctdozlite`).
- Every run uses a fresh disposable `--data-dir` and a fresh loopback port chosen by `verify_ctdozlite.py`.
- Never reuse a user session folder or share `--data-dir` across concurrent runs.
- Always run `verify_ctdozlite.py doctor --evidence-dir <proof-dir>` before driving an already-launched instance.
- Run `verify_ctdozlite.py cleanup --evidence-dir <proof-dir>` in a `finally` / teardown step so only the spawned PID is stopped and the disposable `--data-dir` is deleted while preserving `--evidence-dir`.

## Driving conventions

- Drive all features through [verify_ctdozlite.py](../scripts/verify_ctdozlite.py) against the real `ctdozlite` binary.
- Treat CLI flags, JSON payloads, and header names literally (`Authorization: Bearer <CTDOZLITE_API_TOKEN>`).
- Verify side effects on disk (`autoreply_rules.json`) or read-only second HTTP views in addition to write responses.
- Keep proof artifacts outside `--data-dir` in `--evidence-dir`.

## Proof and skip reporting

- Record every CLI command exit code, stdout/stderr, HTTP status code, and JSON body in `--evidence-dir`.
- When offline / logged out (no live `session.json`), features requiring authenticated Zalo network calls remain unverified and must be reported as skipped with the missing precondition rather than mocked.

## Feature entry contract

Each feature file begins with an H1 title and one summary paragraph, followed by exactly four H2 sections in order: `Sub-features`, `How to get to it (user POV)`, `Driving it with verify_ctdozlite.py`, and `Gotchas`.

## Features

- [Data Directory & CLI](./data-dir-and-cli.md) covers `--version`, `--data-dir --print-data-dir`, and fail-closed startup without `CTDOZLITE_API_TOKEN`.
- [Local HTTP API](./local-http-api.md) covers unauthenticated `401` enforcement, `/health` & `/api/v1/status` readiness, and 404 endpoint discovery.
- [Auto-Reply Rules](./autoreply-rules.md) covers `POST /api/v1/autoreply`, read-back via `GET /api/v1/autoreply`, and disk persistence in `autoreply_rules.json`.
- [MCP JSON-RPC](./mcp-jsonrpc.md) covers `POST /api/v1/mcp` `tools/list` schema discovery and fail-safe empty-session `GET /api/v1/threads`.
