# Auto-Reply Rules

Users and automation scripts can configure keyword-triggered auto-reply rules via the local REST API and persist them atomically to `autoreply_rules.json` inside the active data directory.

## Sub-features

- `autoreply-write` accepts a `rules` array via `POST /api/v1/autoreply` and writes `autoreply_rules.json` atomically (`0600` on Unix).
- `autoreply-read` reads persisted rules back via `GET /api/v1/autoreply`.
- `autoreply-disk-proof` confirms `autoreply_rules.json` exists in `--data-dir` and matches the HTTP response.

## How to get to it (user POV)

- Send `POST http://127.0.0.1:<port>/api/v1/autoreply` with `{"rules": [...]}`.
- Query `GET http://127.0.0.1:<port>/api/v1/autoreply` to confirm saved rules.

## Driving it with verify_ctdozlite.py

Preconditions:

- `launch` and `doctor` succeeded against an isolated `--data-dir`.

- **Write rule.** `python -B .cursor/skills/verify-ctdozlite/scripts/verify_ctdozlite.py drive-autoreply --evidence-dir <proof-dir>` posts a sample rule (`verify-rule-1`) to `POST /api/v1/autoreply` and asserts HTTP `200`.
- **Second-view read.** The script immediately queries `GET /api/v1/autoreply` and asserts the returned `rules` array matches the posted rule.
- **On-disk side effect.** The script reads `<data_dir>/autoreply_rules.json` directly from disk and asserts byte-level equality with the saved rules.
- **Proof.** Results and on-disk payload are saved in `<proof-dir>/autoreply_proof.json`.

## Gotchas

- `AUTOREPLY_FILE` resolves relative to the process working directory (`data_dir`), so `launch` must start `ctdozlite` with `cwd=data_dir` in addition to `--data-dir`.
- Passing `{ "keyword": ..., "reply": ... }` without a `rules` array takes the `zalo_configure_autoreply` MCP tool branch rather than overwriting the full rule list.
