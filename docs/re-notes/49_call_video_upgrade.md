# Call video state and voice -> video upgrade

Engine evidence for the inbound video handling in `src/call.rs`.

## Inbound camera state

- `ZaloCall.exe` (`zmessagedeseralizer.cpp`, strings around `0xe02288`) dispatches the
  control act `onoff_camera` to `parse onoff_cam`. Its parser reads `data.callId` and
  parses `data.params` for `reason` and `type`. `type=1` means camera on and `type=0`
  camera off (`docs/re-notes/08_video_call.md:100`, live `voip.log` capture).
- The same deserializer has `mute_audio` (`parse mute`) as the microphone counterpart.
- `12098` arrives as `group_broadcast`. The native parser
  (`zmessagedeseralizercallgroup.cpp`, strings around `0xe0474c`) reads `audioState`,
  `videoState`, `userId`, `hostCall` and `callState`; the renderer sender
  `broadcastState(callId, hostCall, userId, callstate, audiostate, videostate, params)`
  is in `asar/pc-dist/compact-app-pc.0cd2e653e67efaa4bf4b.js`.

## Upgrade handshake

- `ZaloCall.exe` (`peercallzrtpimpl.cpp`) logs `Begin switchToVideoCall()`,
  `switchToVideoCallAnswer acceptStartCamera`, and `End switchToVideoCallAnswer()`.
  This is a two-sided handshake, so the peer's camera-on state must be answered.
- `12006` is sent by the renderer as
  `sendOnOffCamMic(calleeId, callId, isOnCam, isOnMic, data)` to
  `/api/voicecall/conf` (same JS bundle), matching the `onoff_camera` receiver above.
  `data` content is still not evidenced, so this client sends the same empty string
  as the existing camera/mic toggle path.
- For group calls the confirmation is `12098` `/api/voicecall/group/broadcast` with
  `videoState` (existing sender mapping in `dispatch_send_signal_inner`).

## `negoVidQual`

- The official caller request `extendData` carries `negoVidQual:1`
  (`call_trace.log:2`, `voip.log` `SIG act=request`), and the peer's answer does too
  (`docs/re-notes/08_video_call.md:94`). The callee builder already sent it; the caller
  invite builder now sends it as well.
- `maxBitratePC`/`minBitratePC` are also visible in official answer params, but their
  values are device/bitrate derived and the artifacts do not show how to compute them
  for this client, so they are not added.

## Not evidenced

- The contents of `12006 data` during an upgrade.
- Any `12056 requestaudio2video` caller: `W(12056)` is registered in the renderer
  endpoint table but the signal dispatcher has no `12056` case
  (`docs/re-notes/08_video_call.md:23,69`).
