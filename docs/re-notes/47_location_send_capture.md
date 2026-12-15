# Location send: capture plan

Status: **plan only, nothing captured**. No request, endpoint, command id, param name or
field name in this note is verified. Every `<...>` is filled from a capture. The parser
sketch at the end is DO-NOT-WIRE.

## Goal

Learn how Zalo PC sends a location message (send request, map/picker requests, echoed
message), so a send path can be written from evidence. The receive side already exists in
this tree; the send side does not.

## What the tree already knows (receive side only)

- `src/sync_proto.rs`, `Sync2MsgType::Location` (sync-v2 type `18`): an incoming location
  attach carries a `params` JSON string from which this client reads `latitude`,
  `longitude`, `placeId`, `isUserLocation` and `srcId`, plus attach `action`,
  `description`, `href`, `thumb`, `title`, `type`. It exposes them as `lat`, `lo`,
  `placeId`, `isUserLocation`, `sourceID`.
- `src/location.rs` and `src/chat.rs` (`resolved_location`, `extract_location_from_text`)
  render received locations and map links.
- There is no location sender: `grep 'fn send_' src/chat.rs` lists no location function.

These are names seen on the **receive** side. Do not assume the send request uses the
same names; the capture decides.

## Preconditions

- Zalo PC build `<record exactly>` (an earlier note targeted 26.10.11; do not assume the
  same build) and the clone account from `capture.md`.
- A test group and a 1-1 conversation with a second account, phone logged into the same
  account to cross-check what arrives.
- If the PC build has no location entry in the composer menu, record that and capture
  from Zalo Web (`chat.zalo.me`) or the phone client instead; name the client and version
  in the note. Zalo PC may route through a map picker of its own.
- HTTPS capture tooling per `capture.md`, one flow file per action,
  e.g. `location-current-1to1.flow`.
- Redaction: key names and value types only. Replace real uids, group ids and message ids
  with `<uid>`, `<gid>`, `<msg-id>`. Replace the exact coordinates with `<lat>`/`<lon>`
  unless you need them to correlate requests. Never paste `zpw_sek`, `zpw_enk`,
  `signkey`, cookies or full headers, and never commit a flow file.

## Flow (one action per capture)

### A. Send the current location

1. Open the 1-1 conversation in Zalo PC.
2. Click the `+` (attach) button at the left of the message box. Record every menu item
   label, in order; the location entry may be labelled differently per language build -
   record the exact label.
3. Choose the location entry. Record what opens: a map, a search box, a permission
   prompt, a confirmation button.
4. Choose "current location" (or the equivalent control), record the exact label, then
   send/confirm.
5. Wait until the bubble appears and the phone receives it, then stop.

### B. Send a picked place

Repeat A but search for a place with a unique sentinel-ish name (e.g. a small named
park), pick it from the results list, then send. If the picker offers a free map click,
do one capture for that too.

### C. Variants

Do one capture per row and record the exact label of the control you changed.

| # | Variant | Purpose |
| :-- | :--- | :--- |
| 1 | current location, 1-1 | baseline |
| 2 | current location, group | group-specific fields |
| 3 | searched place | place id / name / address fields |
| 4 | map point, if offered | coordinate-only shape |
| 5 | description typed, if the UI has one | description field |
| 6 | permission denied (if a prompt exists) | what is sent instead, or nothing |

## What to record (names of things, never guessed values)

Every request fired between opening the picker and the bubble appearing, in order,
including map/search requests:

- HTTP method; host verbatim; path verbatim; query parameter names in order. The map
  host matters: any new host must later be added to `src/endpoints.rs`, so record it
  exactly.
- The numeric command id, if the URL or body carries one.
- The decrypted `params` JSON (for Zalo API calls): every key, its value type
  (string/number/bool/array/object), and whether it carries a sentinel value.
- Common params present (`zpw_ver`, `zpw_type`, ...): names and values.
- `signkey`: presence only - never its value. Cookie names only - never their values.
- The attach object of the send request: every key, its value type, and whether `params`
  is a JSON string or an object. Compare its keys with the receive-side names above and
  note matches/differences (do not force them to match).
- Any upload request before the send (static map thumbnail, image): host/path, param
  names, response keys.
- Response: HTTP status; envelope keys; `error_code`; `error_message`; inner `data` keys
  and value types; the message id key (write `<msg-id>`).
- The echoed message / push event: `msgType`, `content` keys, attach keys.
- What the phone shows (pin position, label, address) to confirm the server received
  the right place.

## Parser skeleton

```text
# DO-NOT-WIRE / SKELETON ONLY - NOT VERIFIED
# Fill every <...> from the capture; delete what the capture does not contain.
parse_location_attach(attach):
  params = parse_json(attach.<recorded params key>)   # record string vs object
  return {
    action:  attach.<recorded action key>,
    title:   attach.<recorded title key>,
    desc:    attach.<recorded description key>,
    lat:     params.<recorded latitude key>,
    lon:     params.<recorded longitude key>,
    place_id: params.<recorded place id key>,
    is_user_location: params.<recorded flag key>,
    source_id: params.<recorded source key>,
  }
```

## DO NOT WIRE

- No Rust change, endpoint, param constant or command id until the flows above are
  captured and the placeholders are filled in.
- Do not assume the send request reuses the receive-side param names.
- Any new host seen in the capture goes to `src/endpoints.rs` through the standard
  request path in a later implementation slice, not from this note.
