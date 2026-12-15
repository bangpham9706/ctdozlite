# Contact safety capture note (block / unblock / report / unfriend)

Slice: `contact-safety` · Worktree branch `feat/wt-contacts-cap-safety` · Base `4db7afb`.
Date: 2026-12-15.

Result: **no evidence found for any of the four gated operations**. No endpoint, parameter,
response key, parser symbol or capture file could be traced in this repository, so no gated
operation was implemented. No key or reason enum was guessed.

## Per operation

| Operation | Endpoint | Params | Response keys | Parser symbol | Capture file |
| :--- | :--- | :--- | :--- | :--- | :--- |
| block | none traced | none | none | none | none |
| unblock | none traced | none | none | none | none |
| report | none traced | none | none | none | none |
| unfriend | none traced | none | none | none | none |

A report-reason enum is therefore also unevidenced; report stays blocked rather than
inventing reasons or assuming free text.

## What was searched (in-repo artifacts only)

1. **`re-notes/**`** (root, all history): 20 distinct files ever added
   (`01_login.md` … `45_phone_sync_v2_protocol.md`, `capture.md`,
   `privacy-setting-capture.md`). Grepped for `unfriend`, `block`, `report`,
   `friend`, `chặn`, `báo xấu`, `báo cáo`, `kết bạn`, `xóa bạn`:
   - `privacy-setting-capture.md` mentions only the local Privacy Guard blockers
     (`block_typing` / `block_delivered` / `block_seen`) and records that their server
     keys are unevidenced.
   - `02_chat_data.md` lists existing friend-list/verify paths only
     (`/api/social/friend/verify`, `/api/social/friend/getfriends`,
     `/api/friend/profile/multiget`).
   - `04_session_fix.md` documents `chat::get_friends` host resolution.
   - No note contains a block, unblock, report or unfriend endpoint.
2. **`docs/re-notes/**`** (current tree): same family of notes; no block/report/unfriend
   capture. `capture.md` is the login-capture how-to; `09_feed_and_zalo_video.md`
   mentions only an unrelated feed "HideOrReportAdsUseCase".
3. **`src/chat.rs` existing APIs/parsers** (all use the standard path
   params → `ParamCipher v2` → `signkey` → session cookie):
   - `get_friends` (`src/chat.rs:2339`): GET `/api/social/friend/getfriends`.
   - `get_friend_request_status` (`src/chat.rs:11205`): GET
     `{domains.friend}/api/friend/reqstatus?{COMMON_PARAMS}&params={enc}`,
     body `{fid, imei}`, cmd `11430`.
   - `parse_friendship_status_response` (`src/chat.rs:11091`): reads
     `data.is_friend`/`isFriend`, `is_requested`, `is_requesting`
     (doc comment traces it to `compact-app-pc.js:8351970`).
   - `check_friendship_status` (`src/chat.rs:11185`) and
     `check_friendship_or_oa` (`src/chat.rs:11191`): the resync path to reuse after a
     mutation.
   - `send_friend_request` (`src/chat.rs:11298`, POST `/api/friend/sendreq`, cmd `11424`),
     `accept_friend_request` (`src/chat.rs:11335`, POST `/api/friend/accept`, cmd `11427`),
     `undo_friend_request` (`src/chat.rs:11366`, POST `/api/friend/undo`, cmd `11441`),
     `reject_friend_request` (`src/chat.rs:11387`, POST `/api/friend/reject`, cmd `11428`).
   - Nothing in `src/chat.rs` refers to blocking, unblocking, reporting or unfriending.
4. **Other `src/` search**: whole-tree grep for
   `unfriend|remove_?friend|block_?user|unblock|report_?user|fban|friendship/(block|remove)`
   returns no protocol code. `src/endpoints.rs` has no host constant for such an API.
5. **Git history / PR diffs already in the tree**: `git log --all -S` for
   `api/friend/block`, `friend/remove`, `removefriend`, `blockUser`, `api/report`,
   `unfriend` returns no commit. The only `fban` hits are unrelated substrings in
   obfuscated login web bundles (`web-bundle/zlogin-main.js`, removed from later trees),
   matched by the browser user-agent regex `(fban/fbios|fb_iab/fb4a)`, not a Zalo API.
6. **Official-client artifacts already present**: no Zalo PC/Web client bundle in the
   current tree; the historical `web-bundle/` (initial commit only) is a login bundle and
   contains no block/report/unfriend endpoint string.

## Capture plan (needed before implementation)

For each operation, capture the official client performing it on a clone account and
record: full URL path, host, HTTP method, every query and body parameter (names and value
shapes), `signkey`-signed request, decrypted response keys (success and error codes),
and whether report takes a fixed reason enum or free text.

- **block**: open a 1:1 chat with a clone contact → Block (Chặn) → capture the request.
- **unblock**: Settings → blocked list → Unblock (Bỏ chặn) → capture.
- **report**: report a 1:1 conversation or a user → capture each reason choice offered by
  the dialog, so the reason values come from the client itself.
- **unfriend**: contact profile → Remove friend (Xóa bạn) → capture.

Capture method: mitmproxy/Fiddler against Zalo PC or the DevTools fetch hook described in
`docs/re-notes/capture.md`; redact `zpw_sek`, `zpw_enk`, `imei`, cookies and any account
identifiers before committing. Write the redacted exchange into this file (or a new
`re-notes/contact-safety-<op>.md`) and only then implement that operation.

## Stopgap (this slice, no protocol)

The fake Report affordances and their success toasts were removed from
`src/gui/workspace.rs`: the thread context-menu "Báo xấu" item and its
`ThreadCtxAction::ReportConv` handler, and the info-drawer Report row is now labelled
"Báo xấu (chưa hỗ trợ)" in Vietnamese with no action. No endpoint, parameter or signing
was introduced.
