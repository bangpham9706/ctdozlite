# Contacts inbox capture — slice `contacts-inbox`

- Base: `4db7afb` (`feat/ipc-integration`), worktree `/tmp/opencode/wt-contacts-cap-inbox`, branch `feat/wt-contacts-cap-inbox`.
- Job items: (a) friend-request list incoming, (b) friend-request list outgoing, (c) group invite parse,
  (d) community invite parse, (e) accept/reject/undo.
- Evidence rule: only in-repo artifacts count (existing captures, existing parsers, git history already in
  the tree). No endpoint, param or response key is guessed. Anything not evidenced below stays
  unimplemented and is listed in `blocked_on` with a capture plan.

## Verdicts

| Item | Verdict | Traced source |
| :--- | :--- | :--- |
| (a) friend-request list incoming | **NO EVIDENCE** | searches in §1; only per-user mutations exist |
| (b) friend-request list outgoing | **NO EVIDENCE** | searches in §1; only per-user mutations exist |
| (c) group invite parse | **NO EVIDENCE** | searches in §1; no invite list/accept path for groups |
| (d) community invite parse | **NO EVIDENCE** | searches in §1; no community concept in the tree at all |
| (e) accept/reject/undo | **EVIDENCED** | `src/chat.rs:11335` `accept_friend_request`, `src/chat.rs:11366` `undo_friend_request`, `src/chat.rs:11387` `reject_friend_request` |

There is no `re-notes/` directory on base `4db7afb`; the only protocol notes in the tree are
`docs/re-notes/` (`01_login.md` … `45_phone_sync_v2_protocol.md`, `capture.md`). None of them contains a
friend-request list or a group/community invite capture.

## 1. Search log (in-repo artifacts only)

Commands run in the worktree at `4db7afb`:

- `grep -rn -iE "friend.?req|request.?list|getrequest|invite" src/chat.rs`
  → only `get_friend_request_status` (`/api/friend/reqstatus`), `send_friend_request`,
  `accept_friend_request`, `undo_friend_request`, `reject_friend_request`. No list function.
- `grep -rn -iE "friendreq|friend_request|requested_friend|get_request|recommended_friend|suggest_friend|invite_group|group_invite|join_group" src`
  → only the same mutation handlers in `src/gui/worker.rs:7531-7650` and `src/chat.rs:11184-11414`
  plus call-invite code (`InviteGroupCallMembers`, `/api/voicecall/group/join`). No inbox list.
- `grep -oE '"[a-z_]+\.[a-z_.]+"' src/sync_proto.rs | sort -u`
  → the only friend-related Sync V2 actions are `chat.contact` and `chat.ecard` (contact card and
  friend-accept card messages). There is no friend-request or group/community-invite sync action.
- `grep -rn -iE "inbox|FriendRequest|GroupInvite" src/ipc.rs src/gui.rs src/gui/worker.rs src/store.rs src/socket.rs`
  → no inbox wire command/event, no inbox table, no invite push command. `src/store.rs` `CREATE TABLE`
  list has `messages`, `threads`, `thread_vanish`, `backup_media`, `profile_owner`, `storage_meta`,
  `group_notes`, `saved_items`, `drafts`, `message_reminders`, … but no inbox/request table.
- `grep -rn -iE "community" src` → only UI labels ("Nhóm và cộng đồng") in `src/gui/modals.rs`.
  There is no community discriminator or invite handling on this base.
- `grep -rn -iE "friend/|/friend|invite" docs/` → `docs/re-notes/02_chat_data.md:25-27` lists
  `/api/social/friend/verify`, `/api/social/friend/getfriends`, `/api/friend/profile/multiget`;
  `docs/GIAO_THUC_ZALO.md:21` lists `getfriends`/`getminiprofiles`. No request-list or invite capture.
- `git log --all -S "friend/list" -- src` → only `f36adf4:src/session.rs:1985`, where the URL
  `https://tt-friend-wpa.chat.zalo.me/api/friend/list` appears inside a cookie-jar unit test, removed by
  `17953fc`. That is a host/path string only: no params, no response, no parser. It cannot evidence a list.
- `git log --all -S "getrequests" -- src`, `-S "friend/request"`, `-S "FriendRequest"`,
  `-S "friend_request"`, `-S "makefriend"`, `-S "addFriend"`, `-S "joinGroup"` → no commits.
- `git log --all --oneline --grep="invite"` / `--grep="request"` → call-invite, transfer/multi-select and
  IPC fixes only; nothing for the contacts inbox.
- `grep -rn -iE "friend|invite" tests/` → no friend-request or invite fixtures (only stranger-box and
  session-host tests using `getfriends`).
- `docs/TINH_NANG.md:94-96` claims only the mutations: "Gửi lời mời kết bạn", "Chấp nhận / từ chối lời mời",
  "Huỷ lời mời đã gửi". No list/inbox feature is claimed.

Conclusion: the inbox list endpoints, their params and response keys, and the group/community invite
paths are not present anywhere in this tree or its history. They need a fresh capture.

## 2. Item (e) — EVIDENCED (pre-existing parsers/APIs)

All on `src/chat.rs`; every call goes through the standard path (params → `ParamCipher v2` →
`signkey` → session cookie) and uses the `friend` host from `src/endpoints.rs:12`
(`("friend", "https://tt-friend-wpa.chat.zalo.me")`), with `s.domains.friend` as override.

- Accept, `src/chat.rs:11335`:
  - doc: ``/// Accept a pending incoming friend request (`/api/friend/accept`, cmd `11427`).``
  - body: `obj(&[("fid", json!(fid)), ("language", json!("vi"))])`
  - URL: `{friend_host}/api/friend/accept?{COMMON_PARAMS}`, POST form `params={enc}`
  - response: decrypted JSON; `error_code`/`error_message` are checked, `code != 0` bails.
- Undo, `src/chat.rs:11366`:
  - doc: ``/// Cancel / undo a pending outgoing friend request (`/api/friend/undo`, cmd `11441`).``
  - body: `obj(&[("fid", json!(fid)), ("imei", json!(s.imei))])`
  - URL: `{friend_host}/api/friend/undo?{COMMON_PARAMS}`, POST form `params={enc}`
  - response: decrypted JSON returned as-is (no keys parsed yet).
- Reject, `src/chat.rs:11387`:
  - doc: ``/// Reject a pending incoming friend request (`/api/friend/reject`, cmd `11428`).``
  - body: `obj(&[("fid", json!(fid)), ("imei", json!(s.imei))])`
  - URL: `{friend_host}/api/friend/reject?{COMMON_PARAMS}`, POST form `params={enc}`
  - response: decrypted JSON returned as-is.
- Send (used by the stranger banner), `src/chat.rs:11298`: `/api/friend/sendreq` (cmd `11424`).
- Status, `src/chat.rs:11205` `get_friend_request_status`: `/api/friend/reqstatus?{COMMON_PARAMS}&params={enc}`
  (cmd `11430`), body `{fid, imei}`; parser `parse_friendship_status_response` (`src/chat.rs:11091`)
  reads `is_friend`, `is_requested` (I requested you), `is_requesting` (you requested me) and cites
  `compact-app-pc.js:8351970`.
- Daemon-side handlers already exist in `src/gui/worker.rs`: `CheckFriendStatus` (7507), `AcceptFriend`
  (7531), `RejectFriend` (7558), `UndoFriend` (7581), `AddFriend` (7601). The relationship banner in
  `src/gui/workspace.rs:6866+` renders them from `friend_status_map`.

## 3. Items (a)-(d) — NO EVIDENCE

- (a)/(b): no endpoint, param or response shape for an incoming/outgoing request list exists. The
  per-user `reqstatus` answers status for one `fid`; it does not list anyone.
- (c)/(d): no group/community invite list, accept or decline call exists; `src/gui/modals.rs:14368-14387`
  renders both tabs as a hard-coded "Chưa có lời mời mới nào đang chờ xử lý." with no fetch at all.
  Community is only a label on this base.

## 4. Capture plan (per item, to unblock)

Capture with Zalo PC + an HTTP proxy, decode the params with the session key, and append each capture to
this file (endpoint path, full query, decoded params object, decoded response JSON **keys** with sample
values redacted). Never paste `zpw_sek`, `zpw_enk`, cookies, IMEI or live tokens into this note.

- (a) Incoming list: open Danh bạ → Lời mời kết bạn → tab incoming ("Đã nhận"), and trigger one new
  request from a second account. Record the list request and response (array field name, per-entry
  uid/name/avatar/message/time/type keys).
- (b) Outgoing list: same page, tab "Đã gửi"; also send one request to see the entry appear.
- (c) Group invite: invite this account into a group from another account, open the "Lời mời vào nhóm"
  tab, then accept and decline one invite each. Record list + accept + decline requests/responses.
- (d) Community invite: same as (c) for a community invite, and record any discriminator field that
  separates group from community entries.
- (e) Already evidenced; optional: record the accept/reject/undo response bodies to enrich the existing
  functions (they currently parse nothing beyond `error_code`/`error_message`).

After capture, the list parsers and accept/decline calls can be implemented from the recorded shapes,
persisted in an inbox table, and delivered to the GUI over IPC.

## 5. This round's implementation gate

- Implemented from evidence: (e) only. The existing `chat.rs` calls stay unchanged (no new endpoint,
  param or key). The worker handlers for accept/reject/undo gain Vietnamese error toasts and a
  friendship resync through the existing `CheckFriendStatus` path.
- Not implemented (blocked): (a)-(d) list sync, inbox persistence, inbox IPC events, and the real inbox
  tabs. `src/gui/modals.rs` stops claiming there are no pending invites and states in Vietnamese that
  the lists are unavailable until the protocol is captured; the phone lookup button stays because it is
  a real existing feature.
- Known limitation (not a regression): the two-process IPC allowlist in `src/ipc.rs` does not carry the
  friend commands yet (M1 subset per ADR 0005), so in Remote mode the GUI drops them with a toast.
