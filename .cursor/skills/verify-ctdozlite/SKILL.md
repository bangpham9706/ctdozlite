---
name: verify-ctdozlite
description: Drive the compiled `ctdozlite` (`zalo-rust`) desktop binary end to end through its isolated `--data-dir` CLI, authenticated `127.0.0.1` HTTP REST API (`--api-port --api-only`), auto-reply persistence, and MCP JSON-RPC endpoints. Use when verifying runtime startup, HTTP/MCP handlers, `--data-dir` isolation, or before accepting UI/CLI/API behavior changes in `ctdozlite`.
---

# Verify `ctdozlite` (`zalo-rust`)

Empirical runtime verification harness for `ctdozlite`. Launches the real binary with an isolated disposable `--data-dir` and an ephemeral `127.0.0.1` port, proves HTTP auth fail-closed behavior, health/status readiness, CLI isolation, `autoreply_rules.json` round-trip persistence, and MCP JSON-RPC `tools/list`, captures durable proof artifacts outside the data directory, and tears down only the spawned PID.

## Isolation

- Each verification run creates a fresh temporary `--data-dir` (or uses the caller's disposable `--data-dir`) and binds a distinct loopback port (`--api-port`).
- Never point `--data-dir` at a live user session directory or share a running instance's port.
- Always require an explicit `CTDOZLITE_API_TOKEN` for `--api-port --api-only`; the server refuses to start without it.

## Launch

Build the binary once if missing (reusing the repository toolchain requirements on Windows CMake 4.x):

```sh
CMAKE_POLICY_VERSION_MINIMUM=3.5 cargo build --locked --bin ctdozlite
```

Launch the helper (which starts `ctdozlite --data-dir <tmp> --api-port <port> --api-only` directly with `CTDOZLITE_API_TOKEN` in the child environment and waits until `GET /health` returns HTTP `200` with `"app": "ctdozlite"`):

```sh
python -B .cursor/skills/verify-ctdozlite/scripts/verify_ctdozlite.py launch --binary <path-to-ctdozlite> --evidence-dir <proof-dir>
```

The helper records `pid`, `port`, `token`, and `data_dir` into `<proof-dir>/instance.json` and captures `ctdozlite`'s stdout/stderr into `<proof-dir>/server.log`.

## Doctor

Read-only check answering whether our launched instance is alive, authenticated cleanly, and matching our expected version/build:

```sh
python -B .cursor/skills/verify-ctdozlite/scripts/verify_ctdozlite.py doctor --evidence-dir <proof-dir>
```

Verifies:
1. The recorded `pid` is still alive.
2. Unauthenticated `GET /health` is rejected with HTTP `401`.
3. Authenticated `GET /health` and `GET /api/v1/status` return HTTP `200` with `"ok": true` and `"app": "ctdozlite"`.

## Drive

See [features/README.md](./features/README.md) for the maintained feature index and user-POV journeys:

- [Data Directory & CLI](./features/data-dir-and-cli.md)
- [Local HTTP API](./features/local-http-api.md)
- [Auto-Reply Rules](./features/autoreply-rules.md)
- [MCP JSON-RPC](./features/mcp-jsonrpc.md)

Run the full automated drive + cleanup workflow against an isolated build:

```sh
python -B .cursor/skills/verify-ctdozlite/scripts/verify_ctdozlite.py all --binary <path-to-ctdozlite> --evidence-dir <proof-dir>
```

Individual feature subcommands (`drive-cli`, `drive-autoreply`, `drive-mcp`) can also run against a launched instance via `--evidence-dir <proof-dir>`.

## Evidence

Proof artifacts are written directly to `--evidence-dir` (never inside `--data-dir`) and survive cleanup:

- `instance.json` — PID, loopback port, disposable `data_dir` path, binary path, and startup timestamps.
- `server.log` — raw stdout/stderr from the launched `ctdozlite` daemon.
- `doctor.json` — unauthenticated `401` check + authenticated `/health` and `/api/v1/status` JSON responses.
- `cli_proof.json` — `--version` and `--print-data-dir --data-dir <tmp>` exit codes, stdout, stderr, and empty-session checks.
- `autoreply_proof.json` — `POST /api/v1/autoreply`, second-view `GET /api/v1/autoreply`, and raw on-disk `autoreply_rules.json` bytes read directly from `--data-dir`.
- `mcp_proof.json` — `POST /api/v1/mcp` `tools/list` JSON-RPC 2.0 response and `GET /api/v1/threads` logged-out read check.
- `cleanup.json` — terminated PID verification, deleted `data_dir` check, and surviving evidence file list.

Proof standards enforced by the script:
- Every run drives the real compiled binary (`ctdozlite`), never unit stubs.
- Mutations (`autoreply-rules`) verify both the API round-trip and the side effect persisted to disk (`autoreply_rules.json`).
- Fail-closed guarantees (`401` without Bearer token; missing `CTDOZLITE_API_TOKEN` startup refusal when tested) are verified directly.

## Cleanup

Stops only the exact PID recorded in `<proof-dir>/instance.json` (never kills by executable name) and removes only the disposable `--data-dir` while leaving every proof file in `--evidence-dir` untouched:

```sh
python -B .cursor/skills/verify-ctdozlite/scripts/verify_ctdozlite.py cleanup --evidence-dir <proof-dir>
```

Always run `cleanup` even after a failed drive run so stray child processes and temporary data directories are reclaimed.

## Helpers

- [.cursor/skills/verify-ctdozlite/scripts/verify_ctdozlite.py](./scripts/verify_ctdozlite.py) — Python 3 stdlib driver supporting `all`, `launch`, `doctor`, `drive-cli`, `drive-autoreply`, `drive-mcp`, and `cleanup`. Uses only stdlib modules (`argparse`, `http.client`, `json`, `os`, `pathlib`, `secrets`, `shutil`, `socket`, `subprocess`, `sys`, `tempfile`, `time`).

For keeping this skill and feature map aligned as `ctdozlite` evolves, invoke `/maintain-verification-skill`.
