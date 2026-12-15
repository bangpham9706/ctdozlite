# MCP JSON-RPC

`ctdozlite` exposes a Model Context Protocol (MCP) JSON-RPC 2.0 endpoint over `POST /api/v1/mcp` (and `--mcp` over stdio) so external agents can discover and invoke local Zalo tools safely.

## Sub-features

- `mcp-tools-list` answers JSON-RPC `tools/list` with declared tools (`zalo_status`, `zalo_list_threads`, `zalo_get_messages`, `zalo_search_messages`, `zalo_send_message`, `zalo_schedule_message`, etc.).
- `mcp-logged-out-threads` keeps `GET /api/v1/threads` safe on an empty disposable session (`{"threads": []}` without crashing or exposing other accounts).
- `api-404-envelope` returns HTTP `404` with `available_endpoints` on unknown routes.

## How to get to it (user POV)

- Send `POST http://127.0.0.1:<port>/api/v1/mcp` with JSON-RPC 2.0 requests (`tools/list`, `tools/call`), or invoke `ctdozlite --mcp` in stdio mode.

## Driving it with verify_ctdozlite.py

Preconditions:

- `launch` and `doctor` succeeded against an isolated `--data-dir`.

- **Tool catalog discovery.** `python -B .cursor/skills/verify-ctdozlite/scripts/verify_ctdozlite.py drive-mcp --evidence-dir <proof-dir>` calls `POST /api/v1/mcp` with `method: "tools/list"` and asserts HTTP `200` returning `zalo_status` and `zalo_list_threads`.
- **Safe empty-session thread read.** The same command verifies `GET /api/v1/threads` returns HTTP `200` with an empty `threads` array when unlogged.
- **Unknown route envelope.** The script queries `GET /api/v1/does_not_exist` and verifies HTTP `404` with `"ok": false`.
- **Proof.** Responses are stored in `<proof-dir>/mcp_proof.json`.

## Gotchas

- `tools/call` mutations that send Zalo messages require an active logged-in session and live network access; offline verification intentionally stops at local tool discovery and local read/config paths rather than mocking network calls.
- Over stdio (`ctdozlite --mcp`), human diagnostics go to `stderr` so `stdout` carries strict newline-delimited JSON-RPC frames.
