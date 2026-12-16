# Group polls: detail, vote, create and lifecycle

## Goal

Show a group poll as a card (question, options, counts, voters) and let the user vote or
change their vote. Before this change a poll was only a one-line notice
(`re-notes/43_group_poll_vote_notice.md`).

## Source

The poll API is not in the old `web-bundle/` snapshot (that only has the IndexedDB `poll`
table schema, `web-bundle/default-embed-render.js` @ 591000..592200). It is in the current
Zalo Web lazy chunk, downloaded 2026-11-20 from `zalo-chat-static.zadn.vn/v1/lazy/`
(the chunk list comes from `render.081738ba2350940a6b28.js`, linked from `chat.zalo.me`):

| File | Byte offset | What |
| :--- | ---: | :--- |
| `1.c72c0957b455ab70b73c.js` | 2521356 | command table: `M=s.a.GROUP_POLL`, `12080 /api/poll/create`, `12081 /api/poll/detail`, `12083 /api/poll/option/add`, `12084 /api/poll/vote`, `12085 /api/poll/share`, `12089 /api/poll/end` |
| same | 13657113 | domain enum: `GROUP_POLL:"group_poll"` (the `zpw_service_map_v3` key) |
| same | 13661565 | `getGroupPollDomain(){return this.getDomainByType(o.GROUP_POLL)}` |
| same | 11658837 | `static getPollDetail(e,t)` |
| same | 11659340 | `static vote(e,t,n)` |
| same | 11659823 | `static lockPoll(e)` (`/api/poll/end`) |
| same | 11284318 | `_preParsePollData`: response handling |
| same | 2431580 | vote modal: `u.default.vote(t,n,e)`, then `Object.assign(data,{options:e.options})` |
| same | 2431730 | vote error `166` → `STR_BLOCKED_POLL` |
| `lang-vi.81401760339cc690532c.js` | — | Vietnamese labels (`STR_GROUP_POLL_*`, `STR_POLL_*`, `STR_VOTE`) |

The chunk is not committed (23 MB of third-party code); the hashes in the file names pin the
version.

## Requests

Both are `GET` on the `group_poll` host, with the usual common query (`zpw_ver`, `zpw_type`)
and `params=<encodeAES(JSON)>`:

```js
static getPollDetail(e,t){let n={poll_id:t,imei:…getZaloClientID()},
  a=p.b.getGroupPollDomain()+"/api/poll/detail?"+this._getCommonParams()+"&params="+encodeURIComponent(o.default.encodeAES(JSON.stringify(n)));
  return this._get(a,null,12081)}
static vote(e,t,n){let a={poll_id:t,option_ids:n,imei:…getZaloClientID()},
  s=p.b.getGroupPollDomain()+"/api/poll/vote?"+…;return this._get(s,null,12084)}
```

- `poll_id` is the number from the event's `content.params.pollId`.
- `option_ids` is an array of option ids (`getCheckedIdsList()`), not a JSON string. The group
  id argument `e` is not sent.
- Adding a new option goes through `/api/poll/option/add` (`new_options` as a JSON string,
  `voted_option_ids`); see the lifecycle section below.

## Response

`_preParsePollData` checks `error_code` of the envelope, decrypts `data` with the session
key, reads ids in `creator` and `voters` as strings (`preParse(a,["creator","voters"])`),
then rejects when the inner `error_code` is non-zero and returns the inner `data`. The fields
match the IndexedDB `poll` table:

```json
{
  "poll_id": 1001, "creator": "user-1", "question": "…", "group_id": "…",
  "options": [{ "option_id": 1, "content": "…", "votes": 2, "voted": false, "voters": ["user-2", "user-3"] }],
  "joined": true, "closed": false, "allow_multi_choices": false, "allow_add_new_option": true,
  "is_anonymous": false, "is_hide_vote_preview": false, "poll_type": 0,
  "created_time": 0, "updated_time": 0, "expired_time": 0, "num_vote": 2
}
```

- `expired_time` is in ms; `0` means no deadline.
- `num_vote` is the number of distinct voters; when absent the web client counts the union of
  `voters`.
- The vote reply has the same shape; the client only takes `options` from it.
- Error `166`: poll closed or locked (`STR_POLL_ERR` when `closed`, otherwise
  `STR_BLOCKED_POLL`).

## Card behaviour (Zalo Web)

- The card sits under the latest poll message of that poll in the conversation
  (`isShowPollCard`, `getLastMessagePoll`, `web-startup.a00a02c532982ab4915a.js` @ 1115591).
- `is_anonymous`: voters are hidden.
- `is_hide_vote_preview` and not `joined`: results are hidden until the user votes, and a vote
  cannot be changed (`STR_GROUP_POLL_CONFIRM_PREVIEW`).
- `closed` or an expired `expired_time`: no voting (`STR_GROUP_POLL_REASON_CLOSED`).

## Host

`group_poll` is now read from `zpw_service_map_v3` like the other service keys. If the session
has no such entry, the request falls back to the `group` host.

## Verification

- Unit tests: `src/poll.rs` (wire ref, params, detail/vote parsing, error `166`, vote
  rules), `src/gui/poll_card.rs` (refetch rules, draft selection, voter line) and
  `src/session.rs` (`group_poll_candidates_*`). Fixtures use made-up ids.
- Manual, debug build, 2026-11-20, a real group with an active poll: the card loads with
  the options and counts, and voting and changing the vote update the counts.
- No `session::failover::group_poll` line was logged, so the first host candidate answered
  both calls. The run did not record whether that was the service-map entry or the
  `group` fallback.

## Poll creation and lifecycle (renderer evidence)

The create/share/add-option/close flows below come from the same official renderer chunk
as detail and vote (reverse-engineered; the JS command numbers are internal to that
client and are not sent by this app):

| Evidence | What |
| :--- | --- |
| E1 command table, `1.c72c0957b455ab70b73c.js` @ 2521356 | `12080 /api/poll/create`, `12083 /api/poll/option/add`, `12085 /api/poll/share`, `12089 /api/poll/end` |
| E2 statics near `getPollDetail` @ 11658837 | `createPoll` (POST form), `addOption` (GET), `sharePoll` (POST), `lockPoll` (POST); all params via `encodeAES(JSON)` on the `group_poll` domain |
| E4 manager mapping @ 13661565 | `getGroupPollDomain()` resolves the `group_poll` service key, as for detail/vote |
| E6/E7 defaults/config | `allow_multi_choices` and `allow_add_new_option` default on, `is_anonymous`/`is_hide_vote_preview` default off |

Requests (common query `zpw_ver`/`zpw_type`, `params=<encodeAES(JSON)>`):

- Create, `POST /api/poll/create`: `{group_id, question, options, allow_multi_choices,
  allow_add_new_option, is_anonymous, is_hide_vote_preview, poll_type: 0, expired_time,
  pinAct, src: 1, imei}`. `group_id` is the cleaned grid (no `g`/`group_` prefix);
  `options` is a trimmed, deduped string array of 2..30 entries; `question` is at most
  200 chars; `expired_time` is ms epoch with `0` = none and future-only otherwise;
  `allow_add_new_option` is forced off when `is_hide_vote_preview` is set; `src: 1` is
  `CHAT_BAR`. This client always sends `pinAct: 0` (no pin checkbox yet), so no board
  pin happens at create time.
- Add option, `GET /api/poll/option/add`: `{poll_id, new_options, voted_option_ids}`.
  `new_options` is a JSON *string* (`[{content, voted}]`), `poll_id` is numeric, and
  deliberately neither `imei` nor `group_id` is sent. We write new options with
  `voted: false`.
- Share, `POST /api/poll/share`: `{poll_id, imei}`; any viewer may share to the board.
- Close, `POST /api/poll/end`: `{poll_id, imei}`; the server allows the creator only,
  and the client gates the button the same way (`detail.creator` == current user).

Responses: create answers with the detail shape, so it goes through the same
`_preParsePollData` handling (`parse_poll_detail`, including `allow_add_new_option`,
`group_id` and `poll_type`). Add-option and close are followed by a detail re-read.
Errors: `161` invalid group, `166` poll closed or locked.

Not implemented:

- `extendPoll`: no evidence for an extend request exists anywhere in the renderer;
  it stays blocked and must not be invented.
- Pin-after-create (`pinAct` board pin) and the admin `lockCreatePoll` creation gate:
  deferred; the pin field is sent as `0` and server rejections surface as toasts.
