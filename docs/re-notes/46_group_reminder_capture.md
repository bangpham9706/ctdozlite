# Group server reminders: capture plan

Status: **plan only, nothing captured**. No request, endpoint, command id, param name or
field name in this note is verified. Every `<...>` is filled from a capture. The parser
sketch at the end is DO-NOT-WIRE.

## Goal

Learn the request(s) and events behind a server-side reminder in a group (create, list,
edit, delete, fire), so a later implementation can be written from evidence. This is not
the local message reminder that already exists in this tree: `src/store.rs`
(`message_reminders`, WaveA1) and `src/gui/workspace.rs` keep those in SQLite on this
machine and never talk to the server. The group reminder captured here is the one that is
visible to other members and on the phone.

## Preconditions

- Zalo PC build `<record exactly>` (Help/About or the installer; an earlier note targeted
  26.10.11, do not assume the same build).
- Clone account from `capture.md`, signed in on Zalo PC and on a phone with the same
  account.
- A test group where the capture account is allowed to create a reminder (record the
  role: owner / deputy / member) with at least two other members, one of them reachable
  with a second account or phone for the "what another member sees" capture.
- System clock and timezone checked and recorded (a reminder capture needs the chosen
  wall-clock time and the timezone to derive the stored time unit).
- HTTPS capture tooling per `capture.md` (mitmproxy recommended, Fiddler Classic as the
  GUI alternative), one flow file per action, e.g. `reminder-create-plus-menu.flow`.
- Redaction: this note keeps key names and value types only. Replace real uids, group
  ids and reminder ids with `<uid>`, `<gid>`, `<reminder-id>`. Never paste `zpw_sek`,
  `zpw_enk`, `signkey`, cookies or full headers, and never commit a flow file.

## Entry points to capture (one flow per action)

The feature may be reachable from more than one place, and each entry may send a
different request. Capture each one separately and label it.

### A. Create from the composer `+` menu

1. Open the test group in Zalo PC.
2. Click the `+` (attach) button at the left of the message box. Record every menu item
   label you see, in order; the reminder entry may be labelled "Nhắc hẹn", "Lời nhắc" or
   something else - record the exact label, do not trust this note.
3. Choose the reminder entry. Note whether a dialog opens immediately or after a second
   click.
4. Fill the form with sentinels: title `CAPTURE-REMINDER-<n>`, description (if any)
   `CAPTURE-REMINDER-DESC-<n>`, time = a wall-clock time a few minutes ahead. Record the
   exact local time and timezone you picked.
5. Submit. Wait until the reminder appears in the thread, the reminder list and on the
   phone, then stop.

### B. Create from group info

1. Click the group name/avatar at the top of the thread to open the group info panel.
2. Walk every section of the panel and record its labels. If a reminder list or a
   create-reminder entry exists, open it and repeat A.4-A.5 with a fresh `<n>`.
3. If there is a reminder list, record whether it shows reminders created elsewhere
   (from the phone or by another member).

### C. Create from a message context menu

1. Right-click a message in the group. Record the menu items.
2. If a reminder entry exists, create one with a fresh `<n>` and capture.
3. If it only pins/bookmarks locally, record that and stop - it is not the server feature.

### D. List / edit / delete

For every reminder created in A-C, capture in isolation: open the list, then edit the
time once, then delete it. Note whether editing re-posts a message.

### E. The reminder firing

Set one reminder 2-5 minutes ahead and let it fire while capturing. Record the push frame
and the notification, and whether a message is inserted into the thread.

### F. What another member sees

With the second account/phone in the same group: record what appears when the reminder is
created, edited, fired and deleted (a message row, a banner, a notification, or nothing).

## What to record (names of things, never guessed values)

For every request fired by the action:

- HTTP method; host verbatim; path verbatim; query parameter names in order.
- The numeric command id, if the URL or body carries one.
- The decrypted `params` JSON: every key, its value type
  (string/number/bool/array/object), and which sentinel value it carries. Keep names
  exactly as captured.
- Common params present (`zpw_ver`, `zpw_type`, ...): names and values.
- `signkey`: presence only - never its value. Cookie names only - never their values.
- Reminder-specific values, by name: reminder id, title, description, the stored remind
  time (compare it with the wall-clock time you chose to derive the unit), repeat /
  recurrence field if any, creator id, group id, member/target ids, and any status field.
- Response: HTTP status; envelope keys; `error_code`; `error_message`; inner `data` keys
  and value types.
- Push/WebSocket event: frame command id, payload keys, and the same reminder-specific
  fields. Record how the event is routed to the thread (thread id key).
- The chat message row, if one is posted: `msgType` verbatim, `content` keys, and any
  `params` keys.
- Error codes you can provoke safely (e.g. a past time, an empty title), with the exact
  message.
- Client differences: if the phone can do something the PC cannot (or vice versa),
  capture the phone flow too if it is proxyable; otherwise record the gap as an open
  question.

## Parser skeleton

```text
# DO-NOT-WIRE / SKELETON ONLY - NOT VERIFIED
# Fill every <...> from the capture; delete what the capture does not contain.
parse_reminder(data):
  return {
    reminder_id: data.<recorded id key>,
    title:       data.<recorded title key>,
    remind_at:   data.<recorded time key>,      # record the unit
    repeat:      data.<recorded repeat key>,    # record the type and the "none" value
    creator:     data.<recorded creator key>,
    group_id:    data.<recorded group key>,
  }

on_reminder_push(frame):
  # record the frame command id first; do not dispatch on a guessed id
  if frame.cmd != <recorded frame cmd>: return ignore
  ...
```

## DO NOT WIRE

- No Rust change, endpoint, param constant, command id or `msgType` string until the
  flows above are captured and the placeholders are filled in.
- Do not treat the local `message_reminders` table as the server model: it is local-only.
- If a new Zalo host appears in the capture, it must go through `src/endpoints.rs` and
  the standard request path in a later implementation slice, not from this note.
