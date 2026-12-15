# Group management capture note (create / add / remove / rename / avatar, appoint admin, disband)

Slice: `group-management` · Worktree branch `feat/wt-contacts-cap-groupmgmt` · Base `4db7afb`.
Date: 2026-12-15.

Result: **no evidence found for any of the seven gated sub-steps**. No endpoint,
parameter, response key, parser symbol or capture file could be traced in this
repository, so no gated operation was implemented. No parameter was guessed.
Phase A and Phase B are both empty of evidence; Phase B is gated on its own evidence
and stays blocked even if Phase A is captured later.

## Per sub-step

| Sub-step | Phase | Endpoint | Params | Response keys | Parser symbol | Capture file |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| create group | A | none traced | none | none | none | none |
| add member | A | none traced | none | none | none | none |
| remove member | A | none traced | none | none | none | none |
| rename group | A | none traced | none | none | none | none |
| change group avatar | A | none traced | none | none | none | none |
| appoint admin | B | none traced | none | none | none | none |
| disband group | B | none traced | none | none | none | none |

The only rename affordance in the tree is a **local-only alias rename** (see Stopgap):
it writes the thread name to the local store and calls no server API.

## What exists for groups today (read / send / leave only, not management)

All of these already existed on the base and are not evidence for the seven sub-steps:

- `get_groups` (`src/chat.rs:7653`): GET `/api/group/getlg/v4` (list my groups).
- `fetch_group_profiles` (`src/chat.rs:7470`): POST `/api/group/getmg-v2` (group info).
- `apply_group_sidebar_metadata` (`src/chat.rs:1163`): reads `creatorId`, `adminIds`,
  `memVerList`, member count from `getmg-v2` into the sidebar presentation. Read-only.
- `get_mini_profiles` (`src/chat.rs:7759`): POST `/api/social/group/members`
  (member display names/avatars). Read-only.
- `leave_group` (`src/chat.rs:14155`): POST `/api/group/leave` (cmd 11189) with
  `grids`, `imei`, `silent`, `language`; GUI confirm dialog at
  `src/gui/workspace.rs:10313`, worker at `src/gui/worker.rs:4026`. This is an existing
  server-backed leave, not one of the seven sub-steps (and not a disband).
- Group messages/media: `/api/group/sendmsg`, `/api/group/history`,
  `/api/group/photo_original/*`, `/api/group/sticker`, `/api/group/quote`, etc.
- Member list drawer (`src/gui/workspace.rs:4180` onward, fetched through
  `WorkerCmd::FetchGroupMembers` at `src/gui/worker.rs:7918`): shows creator/admin/member
  roles with a refresh and a search field. It has **no** add-member, remove-member,
  appoint-admin or disband button; the "Thêm thành viên" circle action
  (`src/gui/workspace.rs:3973`) only opens and refetches this list.
- Call-invite picker (`src/gui/modals.rs:9246`–`9400`, title
  "Mời thêm thành viên nhóm", sends `WorkerCmd::InviteGroupCallMembers` at
  `src/gui/modals.rs:9393`; worker `src/gui/worker.rs:7495` →
  `call_bridge.invite_group_members`): this invites users into an **ongoing group
  call** through VoIP signalling, it does not add anyone to the group. It is the
  picker pattern to reuse for a future evidenced add-member flow, not evidence itself.
- `src/endpoints.rs:15`: the `group` service host (`https://tt-group-wpa.chat.zalo.me`)
  from the observed service map. No host constant exists for a management API.

## What was searched (in-repo artifacts only)

1. **`re-notes/**` at the repository root, all history**: 21 distinct files were ever
   added there (`01_login.md` … `45_phone_sync_v2_protocol.md`, `capture.md`,
   `privacy-setting-capture.md`, plus the sibling `contact-safety-capture.md` and
   `community-oa-capture.md` notes from this loop). The same family lives under
   `docs/re-notes/` in the current tree. Grepped for `tạo nhóm`, `thêm thành viên`,
   `xóa thành viên`, `đổi tên nhóm`, `ảnh nhóm`, `phó nhóm`, `giải tán`,
   `createGroup`, `addUser`, `removeUser`, `disband`, `appoint`, `adminIds`:
   - `02_chat_data.md` documents only the group message-history endpoint and the
     `group` service-map host.
   - `37_group_posting_restriction.md` quotes `lockSendMsg` next to `creatorId` and
     `adminIds` in `getmg` settings — read-only metadata, no mutation.
   - `43`/`44` are group poll read/vote notes, `38` is the photo-album layout.
   - No note contains a group create/add/remove/rename/avatar/admin/disband endpoint.
2. **`src/chat.rs` existing group APIs/parsers**, including the call-invite path:
   listed above. Every group request present is read, send, media or leave. Nothing
   mutates the group roster, name, avatar or admin set.
3. **Git history / PR diffs already in the tree**: `git log --all -S` for
   `api/group/create`, `api/group/add`, `api/group/update`, `api/group/rem`,
   `api/group/kick`, `api/group/admin`, `createGroup`, `addUser`, `removeUser`,
   `disband`, `appointAdmin`, `renameGroup`, `groupAvatar`, `kickMember`,
   `group/name`, `group/avatar`, `group/invite` returns no commit with such a call.
   The only matches are read-only/adjacent: `/api/social/group/members` (profile fetch)
   and `/api/group/photo_original/*` (media upload), plus unrelated substrings in
   landing-page assets and obfuscated login bundles. `leave_group` is the only
   roster-changing call ever present.
4. **Official-client artifacts already present**: the historical `web-bundle/` from
   the initial commit `34ac1c2` (8 JS files: `default-embed-render.js`,
   `render.*.js`, `vendors-embed-render*`, `zlogin-main.js`, …) is the embed
   renderer/login bundle, not the chat app bundle. `default-embed-render.js`
   (944 870 bytes) contains zero hits for `createGroup`, `addUser`, `removeUser`,
   `disband`, `appointAdmin`, `renameGroup`, `kickMember`, `api/group/*`; its only
   endpoints are `api/emoticon/sticker/webpc` and `api/qos/uploadpc`, and `adminIds`
   appears once as a protobuf schema field name. No Zalo PC/Web chat bundle exists in
   the tree or its history.
5. **Landing-page PR bodies already in the tree**
   (`ctdozlite_landing/assets/github_issues.js`): the only "quản lý nhóm" mention
   describes displaying real member names/avatars/roles and fixing group avatar
   geometry. No group mutation endpoint or payload is quoted.

## Capture plan (needed before implementation)

For each sub-step: perform the action in the official Zalo PC or Web client with a
clone account (creator/admin where the action needs it), and record: full URL path,
host, HTTP method, every query and body parameter (names and value shapes, encrypted
`params` before/after), `signkey`-signed request headers, decrypted response keys for
success and error (including the permission-denied error code/message), and any
follow-up sync/push event. Redact `zpw_sek`, `zpw_enk`, cookies, `imei` and account
identifiers before committing the exchange here. Capture method: mitmproxy/Fiddler
against Zalo PC, or the DevTools fetch hook described in `docs/re-notes/capture.md`.

- **create group (A)**: Nhóm mới → choose ≥2 members, name the group → capture the
  create request (member ids, group name, imei, client id fields) and its response
  (new grid id and keys).
- **add member (A)**: open the group → Thêm thành viên → pick a contact → capture the
  request and the roster push/response.
- **remove member (A)**: as leader/co-leader, member sheet → Xóa khỏi nhóm → capture
  the request and the permission-denied response when a plain member tries it.
- **rename group (A)**: group settings → rename → capture the request; record whether
  it also updates the local alias or a separate field.
- **change group avatar (A)**: group settings → change avatar → capture upload +
  update requests.
- **appoint admin (B)**: member sheet → Chỉ định phó nhóm (and revoke) → capture the
  request, response and roster push. Needs its own evidence even if Phase A is captured.
- **disband group (B)**: group settings as creator → Giải tán nhóm → capture the
  request and response. Needs its own evidence even if Phase A is captured.

Until each capture lands here, the corresponding affordance stays absent or honestly
labelled in Vietnamese, and no parameter is invented.

## Stopgap (this slice, no protocol)

The info-drawer alias rename in `src/gui/workspace.rs` (hover text and success toast
around lines 3670 and 3719) renames the thread and persists it to the local store only,
while its old wording sounded server-synced. It is now labelled as local-only in Vietnamese
("chỉ lưu trên máy", "không đồng bộ lên Zalo"). No endpoint, parameter or signing was
introduced. There is no conversation/group rename site in `src/gui/modals.rs` on this
base (its only rename is the Chat Folders settings name, which is not a thread rename).
