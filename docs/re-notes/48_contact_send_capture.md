# Contact card send: capture plan

Status: **plan only, nothing captured**. No request, endpoint, command id, param name or
field name in this note is verified. Every `<...>` is filled from a capture. The parser
sketch at the end is DO-NOT-WIRE.

## Goal

Learn how Zalo PC sends a contact card (send request and echoed message), so a send path
can be written from evidence. The receive side already exists in this tree; the send side
does not.

## What the tree already knows (receive side only)

- `src/sync_proto.rs`, `Sync2MsgType::Contact` (sync-v2 type `12`, commented "Contact
  card, link preview, or call bubble"): an incoming card attach carries `action`,
  `description`, `thumb`, `title`, `href`, `params` (a string), `type`.
- Action values seen on received cards include `recommened.user` and `recommened.vip`
  (the wire spelling with one `d`); their `params` string is remapped through
  `noise_map.resolve_to_local`.
- There is no contact sender: `grep 'fn send_' src/chat.rs` lists no contact function.

These are names seen on the **receive** side. Do not assume the send request uses the
same names; the capture decides.

## Preconditions

- Zalo PC build `<record exactly>` (an earlier note targeted 26.10.11; do not assume the
  same build) and the clone account from `capture.md`.
- A test group and a 1-1 conversation with a second account, phone logged into the same
  account to cross-check what arrives.
- At least three targets to try in the picker: your own account, a normal friend, and an
  OA/VIP account if the picker offers one.
- HTTPS capture tooling per `capture.md`, one flow file per action,
  e.g. `contact-card-friend-1to1.flow`.
- Redaction: key names and value types only. Replace real uids, group ids and message ids
  with `<uid>`, `<gid>`, `<msg-id>`. Never paste `zpw_sek`, `zpw_enk`, `signkey`, cookies
  or full headers, and never commit a flow file.

## Flow (one action per capture)

### A. Send your own card

1. Open the 1-1 conversation in Zalo PC.
2. Click the `+` (attach) button at the left of the message box. Record every menu item
   label, in order; the contact-card entry may be labelled differently per language
   build - record the exact label.
3. Choose the contact-card entry. Record what opens (picker, search, address book).
4. Pick your own account (or the "my card" entry if one exists; record the exact label)
   and send/confirm.
5. Wait until the card appears and the phone receives it, then stop.

### B. Send a friend's card

Repeat A, picking a normal friend from the picker (search by name, record whether the
search itself fires a request).

### C. Send an OA/VIP card, if the picker offers one

Repeat A with an OA or VIP account. If the picker cannot pick one, record that and skip.

### D. Variants

Do one capture per row and record the exact label of the control you changed.

| # | Variant | Purpose |
| :-- | :--- | :--- |
| 1 | own card, 1-1 | baseline |
| 2 | friend card, 1-1 | user card |
| 3 | friend card, group | group-specific fields |
| 4 | OA/VIP card, if available | second action value |
| 5 | target has no avatar, if reachable | thumb presence |

## What to record (names of things, never guessed values)

Every request fired between opening the picker and the card appearing, in order:

- HTTP method; host verbatim; path verbatim; query parameter names in order.
- The numeric command id, if the URL or body carries one.
- The decrypted `params` JSON (for Zalo API calls): every key, its value type
  (string/number/bool/array/object), and whether it carries a sentinel value.
- Common params present (`zpw_ver`, `zpw_type`, ...): names and values.
- `signkey`: presence only - never its value. Cookie names only - never their values.
- The attach object of the send request: every key, its value type, and whether `params`
  is a JSON string or an object. If `params` is a string, record its inner keys and
  whether the value is raw or obfuscated (compare with what the receive side remaps).
  Record the `action` value verbatim and compare it with the receive-side values above.
- `title`, `description`, `href`, `thumb`, `type`: presence and value type (a URL's host
  is worth recording, but redact query ids).
- Any picker/search request before the send: host/path, param names, response keys.
- Response: HTTP status; envelope keys; `error_code`; `error_message`; inner `data` keys
  and value types; the message id key (write `<msg-id>`).
- The echoed message / push event: `msgType`, `content` keys, attach keys.
- What the phone shows (name, avatar, tap target) to confirm the card is server-side.

## Parser skeleton

```text
# DO-NOT-WIRE / SKELETON ONLY - NOT VERIFIED
# Fill every <...> from the capture; delete what the capture does not contain.
parse_contact_attach(attach):
  params = attach.<recorded params key>          # record string vs object
  return {
    action: attach.<recorded action key>,        # record the verbatim value
    title:  attach.<recorded title key>,
    desc:   attach.<recorded description key>,
    href:   attach.<recorded href key>,
    thumb:  attach.<recorded thumb key>,
    params: params,                              # record inner keys before remapping
  }
```

## DO NOT WIRE

- No Rust change, endpoint, param constant or command id until the flows above are
  captured and the placeholders are filled in.
- Do not assume the send request reuses the receive-side action values or param names.
- Any new host seen in the capture goes to `src/endpoints.rs` through the standard
  request path in a later implementation slice, not from this note.
