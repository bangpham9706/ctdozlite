# Local HTTP API

The local HTTP REST server exposes status, health, thread queries, scheduling, auto-reply configuration, and export routes bound strictly to `127.0.0.1` and guarded by a Bearer token.

## Sub-features

- `api-auth-guard` rejects requests missing `Authorization: Bearer <CTDOZLITE_API_TOKEN>` with HTTP `401`.
- `api-health-status` answers `GET /health` and `GET /api/v1/status` with `ok: true`, `app: "ctdozlite"`, version, and login state.
- `api-discovery-404` answers unknown routes with HTTP `404` and lists supported endpoints.

## How to get to it (user POV)

- Start `ctdozlite --data-dir <dir> --api-port <port> --api-only` with `CTDOZLITE_API_TOKEN` set.
- Send HTTP requests to `http://127.0.0.1:<port>/health` or `/api/v1/...` using `Authorization: Bearer <token>`.

## Driving it with verify_ctdozlite.py

Preconditions:

- `launch` started an isolated `ctdozlite --api-only` daemon with `CTDOZLITE_API_TOKEN` recorded in `<proof-dir>/instance.json`.

- **Unauthenticated rejection.** `python -B .cursor/skills/verify-ctdozlite/scripts/verify_ctdozlite.py doctor --evidence-dir <proof-dir>` calls `GET /health` without headers and asserts HTTP `401`.
- **Health and status readiness.** The same `doctor` run sends `Authorization: Bearer <token>` to `GET /health` and `GET /api/v1/status`, verifying HTTP `200`, `"ok": true`, and `"app": "ctdozlite"`.
- **Proof.** `<proof-dir>/doctor.json` captures PID liveness, the `401` denial, and both `200` status responses.

## Gotchas

- Authentication strictly expects the prefix `Bearer ` (with trailing space) on the `Authorization` header.
- `GET /health` is routed identically to `GET /api/v1/status` and requires the Bearer token just like every other route.
