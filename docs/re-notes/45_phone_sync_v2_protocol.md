# Phone Sync V2 Protocol (REA-Verified Reference)

## Goal

Document the reverse-engineered PC-to-phone message synchronization protocol (Sync V2 and V1 fallback) verified against Zalo PC's shipped JavaScript bundles so `ctdozlite` can implement Sync V2 natively in Rust without drifting from upstream wire contracts.

No real account IDs, cookies (`zpw_sek`), encryption keys (`zpw_enk`), IMEIs, or message payloads are included in this note.

## Sources & Verification

All protocol details were cross-referenced against `ZaloPC/reference_src/app` via static AST and line-level analysis (2026-12-08):

| Bundle | Location / Artifact | Verified behaviour |
| :--- | :--- | :--- |
| `default-login-main-startup-shared-worker-znotification.82f32878081d885b6bdd.js` | `L90295-90298` | `Y(12111, "/api/syncmsg/confirm")` is bound to `Q.default.authDomain` (NOT the `chat` domain). |
| `default-login-main-startup-shared-worker-znotification.82f32878081d885b6bdd.js` | `L523756-523775` | WS `590` (`requestSyncMessage`, `10_000 ms`) and `591` (`ackDeleteSyncSession`, `3_000 ms`) wrap payload in `{ data: e }`; WS `592` (`requestMobileWakeUp`, `3_000 ms`) sends `{ syncId, toDevice: 0, reqId }` flat. |
| `main-startup.41abf8e6af2a55551e3b.js` | `L86493-86505` | Sync V2 timeout overrides (`batchSize = 2000`, `batchTimeout = 30_000 ms`, `connectTimeout = 10_000 ms`, `wakeupTimeout = 180_000 ms`, `sessionRecordTimeout = 60_000 ms`). |
| `pc-dist/shared-worker.0cd2e653e67efaa4bf4b.js` | `L9885-9909` | `pauseBatchWait` / `resumeBatchWait` across mobile `Idle` -> `Active` with `10_000 ms` minimum floor. |
| `pc-dist/shared-worker.0cd2e653e67efaa4bf4b.js` | `L6985-7045`, `L12317-12418` | Complete `xi` -> `ji` `msgType` mapping and `syncMessage2SVMessage` normalization entrypoint; `libzproto_wasm_bg` call-site. |

Note: WASM binary parity for `libzproto_wasm_bg` is verified via sanitized golden vectors (`GV-055` / `GV-056`) and can be cross-checked against `ZprotoHost` (`wasmtime`) when a local `.wasm` is supplied.

## WebSocket Commands (`590`, `591`, `592`)

| Cmd | Name | Timeout | Envelope | Notes |
| ---: | :--- | ---: | :--- | :--- |
| `590` | `requestSyncMessage` | `10_000 ms` | `{ data: <payload>, reqId }` | Max `< 30` queries per request (use cap `25`), `priority` (`0 = HIGH`, `1 = NORMAL`), monotonic `ussidx`, incremental `from`/`to` cursors. Server errors `211` / `1034` trigger immediate V1 fallback. |
| `591` | `ackDeleteSyncSession` | `3_000 ms` | `{ data: <payload>, reqId }` | Session disposal (`SYNC_DISPOSE_SUCCESS`, `USER_CANCEL`, `ERROR`, `OUTDATED`). |
| `592` | `requestMobileWakeUp` | `3_000 ms` | `{ syncId, toDevice: 0, reqId }` | **Flat** JSON object (must NOT be nested inside `data: {}`). |

- `reqId` must be collision-free (e.g., `now_ms()` combined with an atomic sequence counter) and correlated with server ACK frames.
- Pending `reqId` waiters must fail immediately on WebSocket disconnect or account switch.

## HTTP Endpoints & Service Map Routing

All HTTP requests go through `ParamCipher v2` -> `signkey` -> session cookie attachment (`INV-1`) with explicit `10_000 ms` request timeouts and all hosts centralized in `src/endpoints.rs`:

| Cmd | Method & Path | Service Map Domain | Request Payload | Notes |
| ---: | :--- | :--- | :--- | :--- |
| `12111` | `POST /api/syncmsg/confirm` | `auth` (`authDomain`) | `{ syncId, confirmed: 0\|1, imei }` | Must route via `auth` domain, not `chat`. |
| `16213` | `POST /api/sync_action/media` | `sync_action` | `{ syncList, imei }` | Post-sync media action submission. |
| `12054` | `GET /api/gid/decrypt` | `profile` | `{ globalUids: JSON.stringify(ids) }` | Chunked at 100 IDs per request (up to 2 retries). |
| `12053` | `GET /api/gid/encrypt` | `profile` | `{ noiseUids }` | Global noise ID encryption. |
| `12390` | `GET /api/znoise` | `zwid` (`https://zwid.api.zalo.me`) / `profile` | `{ fids, gids }` | Resolves friend/group noise IDs. |
| `12888` | HTTP Sync V2 request (`/api/transfer-sync-v2/request-sync`) | `file` (deprecated / unused) | Same `< 30` query payload as `590` | Returns HTTP 404 Not Found (nginx) on `tt-files-wpa.chat.zalo.me`; `ctdozlite` dispatches Sync V2 exclusively via WS `cmd 590` with reconnect backoff reset and bounded retries. |

## Timeouts, Mobile Status Codes & Control Events

### Timers

- `batchSize`: `2000`
- `connectTimeout`: `10_000 ms` (`0 ms` for subsequent sessions after the first confirmation within the same user sync session)
- `batchTimeout`: `30_000 ms` (overrides `10_000 ms` default fallback)
- `wakeupTimeout`: `180_000 ms`
- `sessionRecordTimeout`: `60_000 ms` (used when `batchType == 1` arrives before `batchType == 2`)
- **Idle/Active pause-resume**: pause batch timeout on `Idle` (`status == 2`); on `Active` (`status == 1`), resume with a `10_000 ms` minimum floor: `max(0, min(floor, timeout + floor - spent))`.

### `Sync2MobileStatus` Codes

| Code | Meaning |
| ---: | :--- |
| `1` | `Active` (resumes paused batch timer) |
| `2` | `Idle` (pauses batch timer) |
| `3` | `WaitingConfirm` |
| `4` | `Confirmed` |
| `5` | `BypassConfirmed` |
| `6` | `UserReject` |
| `7` | `UserCancel` |
| `8` | `MasterDeviceBusy` |
| `9` | `MasterDeviceLowStorage` |
| `10` | `MasterDeviceLogout` |

### Control Events

- Delivered via `act_type` values `"transfer_sync2"`, `"transfer_msg"`, and `"syncmsgmb"` (note: `n.data` may be a stringified JSON payload).
- Relevant event kinds: `transfer_status` (carrying `sync_id` and `Sync2MobileStatus`), `transfer_error`, and `upload_batch` (carrying `idx`, `batchType`, `last_idx`, `msgUrl`, `err`).
- `batchType == 2` (`MetadataEmbedded`) establishes the session record and may also carry non-empty decrypted metadata plaintext that must be decompressed, decoded, and persisted.
- `batchType == 1` (`Message`) requires the session record from `batchType == 2`; batches are ordered by `idx` with a consecutive check (`idx - prev <= 1`) and bounded queue capacity (`512`).

## Cryptography & Framing

See `docs/adr/0004-pure-rust-sync-v2-crypto.md` for full cryptographic details:

- **Identity key (`ik`)**: Clamped X25519 private key (`32` bytes), public key `0x05 || 32B`, stored per account in `accounts/<uin>/sync_identity.json`.
- **Metadata (`MetadataProto`)**: `version == 1`, `ssk.len() == 125`, `ssk[32] == 1`, Signal XEdDSA verification over `b"\x06\x03" || session_aad_le || ssk`, constant-time `session_id` check, triple-X25519 DH, HKDF-SHA256 (`b"\x01ZaloTrustedSync"`, `b"ZaloSyncKey"`), ChaCha20-Poly1305 with PCG32 + ChaCha20 derived AAD.
- **Message (`MessageCipher`)**: `salt[0..32] || nonce[32..44] || ct_and_tag[44..]`, HKDF-SHA256 (`b"ZaloSyncMsgSecure"`), ChaCha20-Poly1305 with AAD `session_id || session_aad_le || 0x01 || salt`.
- **Binary framing (`Gl`)**: `[u32 LE len][frame_bytes]` with strict bounds checks.
- **Compression**: Zstd (plus gzip/zlib support), capped at `64 MiB` decompressed per payload to prevent zip bombs.

## Protobuf Schemas & Message Normalization

- **`Sync2.Conversation.SyncChunk` (`Ho1Y`)**: `platform` + repeated `Conversation` (`conv_id`, `conv_type` `1 = 1:1` / `2 = Group`, `responded_by_me`, `last_ts`, `last_global_id`, `last_client_id`). Conversation discovery paginates in descending `lastTs` with a stuck-timestamp (`n - 1`) guard.
- **`Sync2.Message.SyncChunk` (`1y5R`)**: `PlatformType`, `Partition`, `Message`, `MetaData` (`attachs`, `mentions`, `reference`, `quote`, `property`, `ttl`).
- **Verified `xi` -> `ji` `msgType` mapping**:
  - `0` Text (+ `rtf` attach), `2` Doodle (`oriUrl = href`), `3/4/31` Photo/PhotoV2 (HD/normal/thumb), `6` Voice, `10` Sticker, `12` Contact (`recommened.user`/`recommened.vip` params ID remapping), `15` OA (`attachsList`), `18` Location (`lat`/`lo`/`placeId`/`isUserLocation`/`sourceID`), `19` Video (`duration`, `oriUrl`, `thumbUrl`), `20` ChatInfo, `21` ECard (`versionEcardNewFr`), `22` File (append `.fileExt`), `23` Gift (`chat.gif`), `24` Webcontent (`pcItem` filter), `25` VideoLive, `26` Poll, `33` ChatDelete, `36` Undo (`highLightsV2[0].uid` -> `uidSenderDel` & `chat.delete.everyone`), `53` WebcontentV2 (`zinstant_msg`/`zinstant_data`).
- **ID Normalization & Phantom-Thread Guard (`GV-065`)**:
  - Resolve `conv_id` via `12390` (`/api/znoise`) and `12054` (`/api/gid/decrypt`).
  - Drop unresolved base32 `globalNoisedId` threads rather than inserting phantom threads into `MessageStore`.
  - Normalize `sender_id` (self -> `"0"`), preserve `mentions[].uid == "-1"`, and remap `quote.owner_id`, `contact.params`, and `undo.uidSenderDel`.

## Download Security & Limits

- Every server-supplied download URL (`msgUrl` in V2, `BackupReady.url` in V1) must pass `endpoints::is_trusted_zalo_download_url`:
  - `https` scheme only, domain host only (rejects IPv4/IPv6 literals), empty username/password, port absent or `443`, and domain suffix matching `*.zalo.me`, `*.zdn.vn`, `*.zadn.vn`, or `*.zaloapp.com`.
  - Use a no-redirect or redirect-host-validated HTTP policy before attaching `zpw_sek` cookies (`INV-2`).
- Streaming download limits: `60_000 ms` timeout, `64 MiB` compressed cap for Sync V2 batches (`concurrency = 2`, `max_retries = 3`, `1_000 ms` backoff), `256 MiB` compressed cap for Sync V1 backup containers, and `64 MiB` decompressed cap for both Zstd and V1 XZ entries.
- V1 backup container hardening: verify `BackupReady.checksum` in constant time when present, require `raw_key.len() >= 16`, cap `n_files <= 100_000`, reject TOC path traversal (`..`, absolute paths, NUL bytes), and clean up temporary decrypted SQLite directories via RAII guards.
