# Group board create: text note and poll - capture check

Slice: `group-board-create` (contacts capture wave, base `4db7afb`).
Scope of this note: the two gated items (create text note on a group board, create poll).
No code was written for either item; this note records what is evidenced on the base and
what still has to be captured.

## Verdict

| Item | Evidence on the base | Result |
| :--- | :--- | :--- |
| Create text note on a group board | none | blocked |
| Create poll | endpoint path and command id only | blocked |

## Where I looked (exact paths)

- `re-notes/` at the repository root: does not exist on this base (the capture waves
  write under `docs/re-notes/` here).
- `docs/re-notes/` - grepped filenames and contents for `poll`, `board`, `note-create`,
  `note_create`, `createNote`:
  - `docs/re-notes/44_group_poll.md` (poll probe output; see item 2)
  - `docs/re-notes/43_group_poll_vote_notice.md` (receive-side vote notices only)
  - `docs/re-notes/01_login.md` lines 99-100 (host names `apiBoardDomain`,
    `apiGroupBoard` only)
  - `docs/re-notes/02_chat_data.md` line 168 (`mapNew.board` key in the login data map
    only)
  - `docs/re-notes/capture.md` (matches only the word "clipboard")
- `src/poll.rs`, `src/chat.rs`, `src/gui/worker.rs`, `src/gui/workspace.rs`, `src/ipc.rs`
  for an existing create path or affordance: none exists.
- `git log --all -S 'poll/create'` and `-S 'note/create'`: the only hits are the poll
  card/vote feature and a capture-plan docs commit (`8759a6f`) that is **not** on this
  base; it asserts no param name and records no create request.

No secrets, tokens or payload dumps are copied into this note; nothing captured here had
any.

## Item 1 - create text note on a group board

### Evidence found

No evidence file exists on the base for creating a text note on a group board.

The closest in-tree artifacts are related but do not evidence the operation:

- `src/endpoints.rs` lines 53-56: `GROUP_BOARD` host
  (`https://groupboard-wpa.chat.zalo.me`) exists, so the transport host is known.
- `src/chat.rs` lines 11545-11709: the board code that exists is for **pinned
  messages** - `MSG_TOPIC = 2`, `POST /api/board/topic/createv2` (cmd `12007`) on
  `GROUP_BOARD`, and `GET /api/friendboard/create` (cmd `12067`) on `FRIEND_BOARD`,
  plus `multi_unpin`. Its comment lists Zalo's topic enum
  (`TEXT_TOPIC=0`, `LINK_TOPIC=1`, `MSG_TOPIC=2`, `POLL_TOPIC=3`, `REMINDER_TOPIC=4`)
  but the code only builds a topic body for a pinned message.

That shows a board host and a topic-type vocabulary, not the note-create endpoint,
params, response keys or payload shape. A note-create body is not the pin body, and it
must not be guessed from it.

### blocked_on

Create-note endpoint, request params (group id, title/text fields, topic payload,
client metadata), signing/command id and response keys - none are captured.

### Capture plan

1. Use the official Zalo client (PC, or Web at `chat.zalo.me` with the same account) on a
   test group and open the group board / note area.
2. Create a text note with sentinel content, for example `CAPTURE-NOTE-<n>`.
3. With a proxy or the browser devtools, record the full request: URL path, HTTP method,
   command id, every query and body param name with its value type, and the encrypted
   `params` plaintext before encoding.
4. Record the response envelope and `data` keys (note id, timestamps, topic id if any),
   plus the pushed board/thread event that announces the new note.
5. Repeat once from Zalo Web if the PC build differs, and note the client and build.
6. Write the result as a new section in `docs/re-notes/` (or this slice note), with real
   uids/group ids replaced by `<uid>`, `<gid>`, `<note-id>` and no cookie or token values.

## Item 2 - create poll

### Evidence found

The poll probe wrote to `docs/re-notes/44_group_poll.md` (not to a root `re-notes/`
file). It evidences the poll **detail/vote** operations, not creation:

- Line 18 (command table of the Zalo Web lazy chunk
  `1.c72c0957b455ab70b73c.js` @ 2521356): `M=s.a.GROUP_POLL`, `12080 /api/poll/create`,
  `12081 /api/poll/detail`, `12083 /api/poll/option/add`, `12084 /api/poll/vote`,
  `12085 /api/poll/share`, `12089 /api/poll/end`.
- Lines 37-43 quote only `getPollDetail` (`{poll_id, imei}`) and `vote`
  (`{poll_id, option_ids, imei}`).
- Lines 51-73 quote the detail/vote response fields.
- `src/poll.rs` implements only those shapes (`detail_params`, `vote_params`,
  `parse_poll_detail`, `parse_options`); `src/chat.rs` lines 11507-11544 have only
  `get_poll_detail` and `vote_poll`.

So the base tells us the create endpoint path and command id, but not the create
request params, the question/option/duration/anonymous fields, their limits, or the
response. The slice rule is that every poll field comes verbatim from evidence, so this
is not implementable from the base.

### blocked_on

`/api/poll/create` request params and field names (question, options, multi-choice,
anonymous, hide-preview, deadline/duration), option count limits, response keys and the
`group.poll` create event shape - none are captured.

### Capture plan

1. In the official client on a test group, open the create-poll form and create a poll
   with sentinel values: question `CAPTURE-POLL-Q-<n>`, options
   `CAPTURE-POLL-OPT-A-<n>`, `CAPTURE-POLL-OPT-B-<n>`, and note every toggle shown
   (multi-choice, allow new option, anonymous, hide results, deadline).
2. Capture the `/api/poll/create` request on the `group_poll` host: full URL, method,
   common params and decrypted `params` JSON with every key and value type.
3. Capture the response envelope and `data` keys (new poll id and any echoed fields).
4. Capture the resulting `group.poll` create event in the thread (`msgType`,
   `content.action`, `content.params.*`).
5. Repeat with a deadline and with multi-choice on, so duration units and limits are
   evidenced rather than guessed.
6. Record it in `docs/re-notes/44_group_poll.md` (extend the poll note) with ids
   replaced by placeholders and no cookie/token values.

## Status

Both items are capture-blocked. No gated code was attempted, no src/ file was changed;
this note is the only change. `implementation_attempted = false`, and the slice stops
here until the captures above land.
