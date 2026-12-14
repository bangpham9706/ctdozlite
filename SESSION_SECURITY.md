# Session Security Notice

`session.json` stores live authentication credentials, session tokens (`zpw_sek`, `zpw_enk`), encryption keys, and hardware identifiers (IMEI) for your Zalo account.

**Encryption at Rest (`v0.1.7+`, introduced in `v0.1.7-beta`):**
- Local session files are encrypted on disk by `session_vault` (Windows DPAPI scoped to the current user; machine/user-bound AEAD key on macOS and Linux) so copying `session.json` to another machine cannot replay your account session.
- Local history databases under `accounts/` (`accounts/<uin>_history.db`, SQLite schema v8) bind `owner_uin` via `storage_meta` and store summary-only thread metadata in `accounts/<uin>_threads.json`; never commit or share `accounts/` or `*.db*`.

**Local IPC socket (`ctdozlite-ipc.sock`):**
- The daemon/GUI IPC socket is a Unix socket in the `0700` data directory with `0600` permissions — the same trust boundary as `session.json`: same-user processes only, never a network/TCP listener.
- IPC frame payloads are never logged. On a recoverable decode failure (InvalidData) the daemon replies UnknownMessage and keeps the connection and the GUI viewer skips the frame (fixed log line, no payload, no frame bytes); only fatal framing errors (InvalidInput) and EOF/other transport errors close the connection, and for those the viewer logs at most the I/O error kind, never frame bytes or message content.
- Socket content scope (M1): thread snapshots and live events cross the socket — full thread/message content (message text and attachment metadata included), thread/contact lists, account identity fields (uin, display name, avatar, send2me_id, is_logged_in, expired, epoch — never session tokens, cookies, or keys), call signalling, and outbound commands from the viewer (message-send text, history/refresh requests, seen markers, call commands, and Logout). Credential-bearing flows (e.g. login over IPC) are deferred to a later milestone and, when added, must stay within the same boundary.

**Security Requirements:**
- **Never commit** `session.json` to version control (ensure it remains in `.gitignore`).
- **Never share** the file or its contents with anyone or paste it into issue trackers or public chats.
- Never run untrusted code under the same OS user account that holds your active session.
- If your machine or credentials are compromised, log out of Zalo immediately from your mobile app (Settings > Account & Security > Login History / Active Sessions) to invalidate all session keys and cookies.
