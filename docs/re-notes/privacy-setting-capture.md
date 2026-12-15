# Privacy server-sync — setting endpoint evidence (r2)

Date: 2026-12-15. Slice: `privacy-server-sync` (capture-gated).
Base: `feat/ipc-integration` @ `4db7afb` (worktree `wt-shell-privacy`, branch `feat/shell-privacy`).
Question: is there capture evidence for server keys behind the three
client-side Privacy Guard blockers (`block_typing` / `block_delivered` /
`block_seen`) — or for any other Privacy-tab setting — on
`GET {wpa_chat}/api/setting/me` / `GET {wpa_chat}/api/setting/update`?

Answer: **only `archived_chat_status` / `archivedChatStatus` is evidenced,
and it already ships in the base.** No typing/delivered/seen server key or
update param exists in any in-repo artifact, commit, test fixture, or
GitHub issue/PR found in this environment. Zero keys were guessed.

- `blocked_kind`: `capture-evidence`
- `blocked_on`: a decrypted official-client capture of `GET /api/setting/me`
  (cmd 12113) plus the `GET /api/setting/update` (cmd 12033) inner params for
  each Privacy-tab toggle, showing the exact key name(s), value encoding and
  envelope placement for typing / delivered / seen. No such capture exists
  in-repo or on any branch.
- `blocked_plan`: see "Capture plan" below.

All payloads below are shapes with secrets redacted. No session cookie,
`zpw_sek`/`zpw_enk`, `signkey`, IMEI, UIN, phone number, display name,
token, or proxy URL appears in this note.

## Sources searched (exact)

| # | Source | What it evidences |
| :--- | :--- | :--- |
| 1 | `docs/re-notes/01_login.md:159,167,254` | Endpoint + cmd id only: `/api/login/setting` "user settings (cmd 12113)", listed as `setting/me=12113` [O], login flow ends `getLoginInfo/setting/me`. No payload keys recorded. |
| 2 | `ctdozlite_landing/assets/github_issues.js:2192` (offline issue dump, PR #260 description) | Wire contract for the only evidenced subset: "Sync `archived_chat_status` via `GET {wpa_chat}/api/setting/me` (`cmd 12113`) and `GET {wpa_chat}/api/setting/update` (`cmd 12033`, `archivedChatStatus: 0\|1`)". Nothing about typing/delivered/seen. |
| 3 | Commit `5655fec` — `feat(ui): implement 2-way synced priority and other inbox (#260)` | Implementation commit for that subset; message states the same `setting/me` / `setting/update` contract and the real-time `my_settings` handling. |
| 4 | `src/chat.rs:14625-14629,14661-14679,14681-14705,14760-14790,14837-14881` | Existing standard-path code. Only key ever read/written: `archived_chat_status` / `archivedChatStatus`. `get_user_settings` returns the whole decrypted `setting/me` payload; `update_archived_chat_status` sends `encoded_params` through `GET /api/setting/update`. `find_archived_status_in_node` also probes a `privacy_settings` object, but only for the same archived key. |
| 5 | `src/gui/worker.rs:1352,1592,2090,3169,4330,4660,7804` | Hydrate-on-login already exists (`sync_archived_chat_status_for_session`, `spawn_archived_chat_sync_for_session`) and the update path is `crate::chat::update_archived_chat_status`. |
| 6 | `tests/archived_chat_regressions.rs:294-299,472-566,620-740` | Synthetic fixtures only (author-written, not captures). They prove parser behaviour for `archived_chat_status` incl. flat / nested `setting` / stringified-`data` variants and `my_settings` control events. The fixture at :474 carries `"show_online_status": 1` as filler next to `archived_chat_status`; :502 has it alone. That is a synthetic placeholder, **not** capture evidence of an own-account update param. |
| 7 | `src/session.rs:27-79`, `src/gui.rs:1940-1945,2060-2063`, `src/gui/modals.rs:3360-3450` | The three blockers and the other Privacy-tab fields are local-only: persisted in local GUI settings, applied in-process via `session::set_privacy_blocker` → `is_url_blocked_by_privacy` (URL prefix match for typing / delivered / seen). No outbound setting call references them. |
| 8 | `src/chat.rs:11259`, `src/chat.rs:13323,13365`, `src/feed.rs:763`, `src/gui/workspace.rs:355` | Every other `show_online_status` occurrence is unrelated to own-account settings: it is a request flag when fetching **friends'** profiles, a read of **another user's** `/settings/show_online_status` visibility, or a local UI presence dot. |
| 9 | `gh search issues "setting/me"` / `"setting/update"` / `"privacy typing seen"` / `"ẩn đã xem"` / `"typing status"`, `gh search prs "setting/me"`, `gh pr list --search "privacy setting"` (repo `ctdoteam1110/ctdozlite`, run 2026-12-15) | No issue/PR evidences a privacy-blocker server key. PR search returned unrelated PRs (#262, #268, #144, #137, #241, #275, #247, #260, #184, #148, #142, #271, #253, #255, #239, #129, #121). Issue #79 is about *displaying* typing/seen, not hiding them; #250 (phone sync) and #204 (UI bug) are unrelated. |
| 10 | All local refs (`git grep` over every branch head) for `blockSeen`, `block_seen_server`, `hideSeen`, `hideTyping`, `typingStatus`, `seenStatus`, `deliveredStatus`, `readReceipt`, `read_receipt`, `showOnlineStatus`, `privacySettings`, `privacy_settings` | Zero hits for any own-account privacy key, excluding one disclosed read-side probe: `privacy_settings` does occur at `src/chat.rs:14678` in `find_archived_status_in_node`, where it is probed read-only as a fallback location for the same `archived_chat_status` key (see source #4). That probe evidences no typing/seen/delivered key and is excluded from the zero-hit claim. Otherwise only the unrelated profile/UI occurrences from source #8. |
| 11 | Prior-round branch `feat/shell-privacy-r1` (commit `d35e0fc`, "shell privacy-server-sync r1") | A previous round recorded the same zero-hit result. Cited for transparency only; a prior note is not protocol evidence and is not counted as a capture. |

Searches with **zero hits everywhere**: `block_typing` as a server key,
`typingStatus`, `seenStatus`, `deliveredStatus`, `hideTyping`,
`readReceipt`, `typing_status`, `seen_status`. Any such name would be a
guess and is deliberately **not** implemented.

## Evidenced request/response shapes (redacted)

### Read — `GET {wpa_chat}/api/setting/me` (cmd 12113)

- Host resolved only via `src/endpoints.rs` (`s.get_endpoint("wpa_chat", …)` in `get_user_settings`).
- Query: common params only (`zpw_ver=…&zpw_type=…`). No inner params body is evidenced or sent.
- Response goes through the standard path: decrypted with the session key (`maybe_decrypt`), envelope `{ "error_code": 0, "error_message": "…", "data": … }`.
- Evidenced `data` key (value `0|1`, also `"1"` as string in fixtures):

```json
{ "error_code": 0, "error_message": "<redacted>", "data": { "archived_chat_status": 1 } }
{ "error_code": 0, "error_message": "<redacted>", "data": { "setting": { "archived_chat_status": "1" } } }
{ "error_code": 0, "error_message": "<redacted>", "data": "{\"setting\":{\"archived_chat_status\":1}}" }
```

All three placements (flat, nested under `setting`, stringified) are handled
by `parse_archived_chat_status_setting` / `find_archived_status_in_node`
(which also checks a `privacy_settings` object and the top level as
fallback locations, for the same archived key only).

### Write — `GET {wpa_chat}/api/setting/update` (cmd 12033)

- Inner JSON params, ParamCipher v2-encoded and signed via the standard path
  (`s.encoded_params(&body)`), carried as `&params=<encoded>`:

```json
{ "archivedChatStatus": 1 }
```

- Response validated by `parse_archived_chat_status_update` (object envelope, `error_code == 0`).

### Real-time — WebSocket / `lp_control`

- `act_type == "my_settings"`, `act == "update"`, `data` carrying
  `archived_chat_status` (same placements as above) →
  `extract_archived_chat_status_controls`.

### Privacy blockers (typing / delivered / seen)

No request or response shape exists in any artifact. Nothing is recorded
here because nothing was captured; inventing a key would be a blocker.

## Conclusion for this slice

- **Evidenced subset = `{ archivedChatStatus }` only**, from PR #260 /
  commit `5655fec` plus the issue dump and the shipped code/tests. It is
  already implemented end-to-end in the base (chat.rs builders/parsers/calls
  + worker hydrate-on-login + update command + optimistic rollback), so this
  slice adds no new server param; duplicating it would conflict with the
  shipped priority-inbox code.
- **Unevidenced (stays client-side, now labeled "chỉ trên máy này" in the
  Settings UI):** `block_typing`, `block_delivered`, `block_seen`, and the
  other purely-local Privacy-tab fields (`show_birthday`,
  `show_online_status`, `show_seen_status`, `allow_message_from`,
  `allow_call_from`).

## Capture plan (next round — unblocks the server leg)

Goal: for each Privacy-tab setting, prove (or refute) a server key with a
real before/after capture. No code changes until all four artefacts per
setting exist: exact key name, value encoding, envelope location in
`setting/me` data, and decrypted `setting/update` inner-params JSON.

1. **Session/tools needed:** one authenticated clone account logged into
   the *official* Zalo PC (or mobile) client; mitmproxy or Fiddler with
   HTTPS decryption per `docs/re-notes/capture.md` (Cách A/B); the
   ParamCipher-v2 decrypt/compare tooling from that note (or
   `src/bin/decrypt_capture.rs`) run locally only. This environment has no
   usable session and must not create one.
2. **Read capture:** on the official client, open Privacy settings; capture
   `GET …/api/setting/me` (cmd 12113). Record the *full decrypted key list*
   of `data` (key names + value types only).
3. **Per-setting toggle diff:** toggle exactly one setting at a time
   (typing-off, delivered-off, seen-off, birthday visibility, online status,
   seen-status display, allow-message, allow-call). After each toggle
   capture: (a) the `setting/update` (cmd 12033) decrypted inner params
   JSON, (b) a fresh `setting/me` read, (c) any `my_settings` WS/lp_control
   push. The changed key(s) are the evidence; if `setting/update` is never
   called for a toggle, that setting is client-only by observation and
   stays labeled as such.
4. **Cross-device check:** change the setting on device B, confirm device A
   reflects it via `setting/me` / `my_settings` — this separates real server
   sync from local persistence.
5. **Redaction rules (mandatory):** never write cookies, `zpw_sek`,
   `zpw_enk`, `signkey` values, IMEI, UIN, phone numbers, display names,
   tokens, or proxy URLs into the repo; record only endpoint, method, cmd
   id, key names, value encodings (`0|1`, string, …), and envelope
   placement. Raw captures stay outside Git; rotate the clone password
   afterwards (per `capture.md`).
6. **Write-up target:** append the matrix to this file
   (`docs/re-notes/privacy-setting-capture.md`), then a follow-up round
   implements exactly the evidenced keys in `src/chat.rs` (standard path,
   hosts via `src/endpoints.rs`) with hydrate-on-login in
   `src/gui/worker.rs` and regression tests patterned on
   `tests/archived_chat_regressions.rs` (tests/ is outside this slice's
   exclusive files — integrator/next slice to own).

## Slice verification

- Evidence: greps over `src/`, `docs/re-notes/`, `tests/`, the landing issue
  dumps and every local branch head; `git log --grep` for
  setting/privacy/archived; `gh` issue/PR searches above. All findings
  cited by file/commit/PR; zero-hit list recorded.
- Unconditional job: the three Privacy Guard rows in
  `src/gui/modals.rs` (Settings → Privacy → "Quyền riêng tư nâng cao") each
  end with "(chỉ trên máy này)". Manual check: open Settings → Privacy tab
  and confirm all three blocker descriptions carry the label.
