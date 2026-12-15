# community-oa capture note

Slice: `community-oa` (Community + OA: getmg-v2 discriminator, is_community gating, sections, OA follow pair).
Branch: `feat/wt-contacts-cap-community`, base `4db7afb` (`feat/ipc-integration`).
Status: **BLOCKED - no in-tree evidence** for the getmg-v2 community discriminator, for the OA follow/unfollow
pair, or for community typing/seen/@all/member-fetch semantics. Nothing gated was implemented; this note is the
only file changed. The discriminator is the gate for the whole slice: sections and gating built on a guessed
flag are forbidden.

## What was searched

- `re-notes/**` and `docs/re-notes/**` (all files; grep for `getmg`, `community`, `Cộng đồng`, `follow`,
  `isCommunity`, `communityId`, `groupType`, `is_community`): no capture of a `getmg-v2` community payload, no
  OA follow request, no community typing/seen/@all/member-fetch capture.
- `src/` parsers (quoted below), `src/endpoints.rs` (no OA/community host), `src/bin/sync_probe.rs`.
- `tests/` (including `tests/oa_ui_regressions.rs` - OA *identification* only), `scripts/`, `native/`,
  `vendor/`, `crates/`, `packaging/`, `docs/GIAO_THUC_ZALO.md`.
- Git history: `git log --all -S "is_community"`, `-S "communityId"`, `-S "followOA"` → empty;
  `-S "gridInfoMap"` → only the existing getmg parser commits; `-S "Community"` → README/docs contributor
  tables only, no protocol code.

## (a) getmg-v2 community discriminator - NO EVIDENCE

Pre-existing getmg-v2 parser (`src/chat.rs`, `fetch_group_profiles`, line ~7467):

> Fetch group metadata (`name`, `avt`/`fullAvt`, `totalMember`, `removedsGroup`) from
> `POST /api/group/getmg-v2` by sending `gridVerMap: {"<grid>": 0}` ...

It reads only `data.gridInfoMap` (object) and `data.removedsGroup` (array). `extract_group_member_ids`
(line ~7530) reads `memVerList`, `creatorId`, `adminIds`, `totalMember`. `get_groups` (`getlg/v4`, line ~7652)
reads only `gridVerMap`. `SidebarPresentation` (`src/chat.rs` line ~1002) has `is_oa` and `is_friend` but no
`is_community`. No parser branch anywhere in the tree marks a thread as a community, so there is no
pre-existing discriminator to trace.

Capture plan (must be done before any `is_community` field or gating):

1. Official Zalo PC/Web client, same account, open one **community** (Cộng đồng) thread and one **plain group**
   as control. For each: capture the full request and the *decrypted* response of
   `POST /api/group/getmg-v2` (params `gridVerMap`, `imei`; response `data.gridInfoMap[<grid>]`,
   `data.removedsGroup`, `data.unchangedsGroup`).
2. Capture the full decrypted `GET /api/group/getlg/v4` response on the same account (it lists every group;
   a community marker may live in `data.gridVerMap[<grid>]` as an object rather than a version number).
3. Write the captured payloads to this note (grid ids truncated, no cookies/session/imei values). Record the
   complete `gridInfoMap[<grid>]` object for community vs plain group and diff field by field; the exact
   field/value that appears only for the community is the discriminator, quoted verbatim.
4. Only with that quote may `is_community: Option<bool>` be added to `SidebarPresentation` (populated solely
   from the discriminator), the Danh bạ "Nhóm" / "Cộng đồng" sections split, and any gating be written.

## (b) OA follow + OA unfollow as a pair - NO EVIDENCE

Existing OA evidence is identification only, not follow (`src/chat.rs`, `profile_is_oa`, line ~2441):

> Detect Official Account / System account status from Zalo wire profile (`type >= 1` or object `oaInfo`).

`tests/oa_ui_regressions.rs` covers the same identification (`type: 5`, `type: "7"`, `oaInfo` object).
There is no follow/unfollow function, endpoint, IPC event or UI anywhere in the tree, and `src/endpoints.rs`
has no OA host. Grep for `followOA`, `follow_oa`, `oa_follow`, `unfollow`, `/api/oa` → nothing.

Capture plan (both directions required or neither implemented):

1. Official client → open an OA page → tap **Quan tâm** (Follow): capture host, path, query and the full
   decrypted `params` body (record which field carries the OA id and its type), the response body, and the
   WS `cmd` id if the action goes over the socket. Redact cookies/imei/session values.
2. Same OA → tap **Bỏ quan tâm** (Unfollow): capture the second request the same way.
3. Write both to this note verbatim (endpoint + every param key + response keys). Only then implement the pair
   through the standard path (params → ParamCipher v2 → signkey → cookie), with the OA host added to
   `src/endpoints.rs` from the capture and daemon-owned worker/IPC wiring.

## (c) Community typing / seen / @all / member-fetch semantics - NO EVIDENCE

Existing behaviour is generic group/1-1 only:

- `send_typing` (`src/chat.rs` ~12408): `/api/group/typing` with `grid` when `is_group`, else
  `/api/message/typing` with `toid`.
- `send_typing_indicator` (~12445): `cmd 11144` 1-1 / `cmd 11196` group.
- `send_seen_v2` (~12490): `cmd 12118` `/api/message/seenv2` or `cmd 12124` `/api/group/seenv2`.
- member fetch: `getmg-v2` plus `/api/social/group/members` (`get_mini_profiles`, ~7759).

No capture states what a community does for these. Capture plan: inside a community thread on the official
client, (1) type text → capture the typing request, (2) read a message → capture the seen request,
(3) send an `@all` mention → capture the message payload mention fields (`mentionInfo`/tags),
(4) open the member list → capture the member-fetch request. Repeat in a plain group as control and record,
per behaviour, whether the community uses the same payload, a different one, or none. Each gate is then
implemented exactly as recorded; an unrecorded gate stays `blocked_on`.

## Blocked on

- getmg-v2 community discriminator (field/value) - item (a) capture plan.
- OA follow/unfollow endpoint pair - item (b) capture plan.
- Community typing/seen/@all/member-fetch semantics - item (c) capture plan.

## Coordination assumptions (no-protocol contacts wave, same base 4db7afb)

- `feat/contacts-port` adds `is_oa: Option<bool>` to `SidebarPresentation` (same fields as base) and an OA
  section built on `profile_is_oa`; it has no `is_community`. If this slice ever unblocks, `is_community`
  sits beside `is_oa` in the same struct and the Danh bạ split replaces the combined
  "Nhóm và cộng đồng" list (`src/gui/modals.rs` "Danh sách nhóm và cộng đồng" / "Nhóm và cộng đồng (N)").
  Expect a `src/chat.rs` + `src/gui/modals.rs` overlap for the integrator; no shape mismatch today because
  this slice adds nothing.
- `SidebarPresentation` is defined in `src/chat.rs`, inside this slice's exclusive files, so no
  outside-file blocked_on entry is needed for it.
