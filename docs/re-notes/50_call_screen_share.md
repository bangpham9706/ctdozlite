# 50 — Call screen share: signalling evidence (Phase A)

Phase A implements signalling, state, and the overlay button only. The
share media path (desktop capture, separate screen RTP session) is not
implemented and stays blocked on the capture checklist at the end.

## Proven by artifacts

- Renderer (`/home/bang/.cache/zalo-client/asar/pc-dist/compact-app-pc.0cd2e653e67efaa4bf4b.js`)
  is a passthrough shim: line 4 forwards native `sendSignal` payloads
  `12064 {uidTo, callId, status}` and
  `12044 {userId, callId, hostCall, status, audioState, videoState, data}`
  untransformed; line 7 REST helpers execute
  `GET /api/voicecall/requestsharescreen` (12064, params `{uidTo, callId, status}`)
  and `GET /api/voicecall/group/sharescreen` (12044, params
  `{userId, callId, hostCall, status, audiostate, videostate, data}` —
  native `audioState`/`videoState` become wire `audiostate`/`videostate`).
  The existing endpoint table in `src/endpoints.rs` / `src/call.rs`
  dispatch agrees; there is no `requestsharescreencommon` path in either.
- Status values, `shareScreenId` generation, `showShareScreenBtn` origin,
  and `callSetting` handling are not in renderer JS (exhaustive literal
  scan by the deep-RE lane).
- `showShareScreenBtn` is a server invite JSON field, default `1` when
  absent, stored by `ZaloCall.exe` as `(value == 1)`
  (parse at `0x71fa10-0x71fa2c`). Implemented with exactly that semantics.
- A separate group `ShareScreenPeer` with its own socket/queues/ZRTP
  session exists in the native binary (own network object, explicit port
  fields, no `+1` port derivation in that function). PT, SSRC, ports,
  relay byte, and header extensions for the screen stream are unknown.
- Inbound group `data.params` may carry
  `{id, hostCall, shareScreenId, status, callSetting?: {session, zrtcConfig}}`.
  Phase A extracts `shareScreenId`/`status` and ignores `callSetting`
  (never consumed as a session).

## Assumed, not proven

- Outbound status transitions are UNPROVEN. Native
  `sendOnOffSharescreen` (`0x734b70`) and `PW::shareScreen` (`0x7ce2a0`)
  forward their arguments but are reachable only via virtual dispatch
  (zero direct callers found); the byte/int → status mapping was not
  resolved. Candidates by symmetry are 1 = start, 0 = stop, possibly
  2 = deny/cancel. Phase A isolates the guess in
  `SCREEN_SHARE_STATUS_START` / `SCREEN_SHARE_STATUS_STOP` in
  `src/call.rs` with an explicit assumption doc comment. Do not present
  1/0 as proven anywhere.
- Group outbound `data` is JSON text `{"shareScreenId": <value>}`. The
  engine sends the local uid while starting and `0` while stopping;
  both are inferred from the inbound gate semantics, not captured.
- Inbound one-to-one `share_screen` semantics (`status == 1` on) were
  carried from the prior spec, not re-disassembled by the deep-RE lane
  (parser entry xref `0x71e2d7` in `ZaloCall.exe` if first-party
  verification is needed). Malformed/missing params are ignored without
  clearing state; events for a different call id are ignored.

## Behaviour implemented

- Outbound dispatch already existed for 12064/12044; builders are now
  pure functions with exact-key tests.
- Starting a local share sets `cam_enabled = false` (engine and media
  handle); stopping restores the camera state captured at start.
- Only one sharer at a time: the dock button is disabled with the
  Vietnamese reason “Chỉ một người có thể chia sẻ màn hình tại một thời
  điểm” while another participant's share is active. The button is
  hidden on voice calls and when `showShareScreenBtn != 1`. The status
  pill names the sharer; no texture key is invented for share video.
- State survives the daemon/GUI split via additive `WorkerCmd` /
  `WireCmd::SetCallScreenShare` and `GuiEvent` /
  `WireEvent::CallScreenShareChanged`; `PROTOCOL_V` stays 1 and the new
  `IncomingCall.show_share_screen_btn` wire field is serde-defaulted to
  shown. The daemon snapshot cache replays the latest share state.
- `api_mcp/runtime.rs` is unchanged: `zalo_call_state` there is a
  fail-closed stub (the bridge exposes only command senders), so there
  is no call-state surface to extend with share state yet.

## Blocked media capture checklist

Do not implement capture/RTP until every item is captured:

1. `voip.log` (call trace) from both ends for 1-1 start/stop, recording
   the actual outbound `status` values on 12064 and the inbound
   `share_screen` params.
2. Relay-socket RTP for the screen stream: payload type, SSRC, header
   extensions, and addressing (answers the `ShareScreenPeer` unknowns).
3. `lp_control` events in both directions for group share start/stop,
   including exact `shareScreenId` values sent by the native client and
   the role of `callSetting{session, zrtcConfig}`.
4. A second-sharer group scenario: what the server/native client does
   when another participant tries to start while a share is active, and
   the exact status/`shareScreenId` on the rejected or pre-empting path.
5. Whether stopping sends `status=0` (assumed) or another value such as
   a deny/cancel code, per direction (1-1 vs group).
