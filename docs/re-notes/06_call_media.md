# Call Media Roadmap (Phase A)

## Status
- Signaling & ZRTP relay registration: working end-to-end (`401` → UDP `InitZRTP` `0x000B`/`0x000C` + `Echo` `0x0005` → `416` → `ring_ring status=0` → `answer status=0` → `408 answerack`), verified live 2026-10-28 (call `464564007`).
- ZRTP UDP keepalive: implemented and verified against live Zalo relay servers (`parse_zrtp_init_response` extracts `res=0`, `token`, and `"public_ip|public_port"`).
- Audio I/O: Phase 1 done — `src/audio.rs` provides `AudioHandle` (mic->speaker pass-through on a dedicated thread, Send-safe). Wired into call connect (AnswerCall accept + incoming "answer" status 0) and released on EndCall/timeout.
- Network media (`src/media.rs`, Opus/RTP over the call UDP socket): implemented and wired into `CallBridge`.
- Inbound audio jitter buffer: per-SSRC, RTP-timestamp paced, adaptive 40–200 ms target, Opus normal/FEC/PLC decode, `AJB` voip.log counters. NetEq time stretching (Accelerate/PreemptiveExpand/Merge/Expand), RED, CNG/DTMF, RTX handling and audio NACK generation (NACKAud) remain follow-ups.

## Phase 2 plan
1. Encode captured mic PCM (16 kHz mono) with Opus (`opus` crate, 20 ms frames).
2. Packetize into RTP (payload type 111, standard Opus) and send to `rtp_ip` (from 401/416 response) over the existing UDP socket (or a new one bound to the relay port).
3. Receive RTP from relay, depacketize, Opus-decode, push to speaker via a jitter buffer.
4. Handle call teardown: send RTP BYE / ZRTP end packet, stop audio thread.
5. Add device selection + mute/unmute wiring to `SetMediaState` (12006 conf).

## Build notes
- `opus` crate builds `libopus` via CMake. On this machine CMake is too new; set
  `CMAKE_POLICY_VERSION_MINIMUM=3.5` before `cargo build`.
- `cpal` works on Windows (WASAPI) with default features.

## Call APM (AEC / AGC / NS / HPF)
- Each media slot runs a pure-Rust `sonora` 0.3 WebRTC APM (`CallApm` in `src/media.rs`) on the 16 kHz mono capture path: AEC3, NS, AGC2 and the high-pass filter, processing each 20 ms mic frame as 2 x 10 ms APM frames.
- Render reference: decoded inbound Opus PCM (the same PCM queued for playback) plus peer-bridge PCM that is played on the shared speaker.
- Toggles: AEC and AGC default on, NS keeps its default off and now uses APM NS instead of the custom `NoiseSuppressor`. They travel in `SetCallDevices`; on the wire AEC/AGC absent means on, NS/adaptation absent means off (`PROTOCOL_V` stays 1).
- Numeric tuning uses WebRTC APM defaults: the official `zrtcConfig` values are built at runtime and are not recoverable from static artifacts.

## Files
- `src/audio.rs` — AudioHandle, device enumeration, pass-through.
- `src/call.rs` — PureRustCallState.audio field; audio started on connect.
- `src/media.rs` — call media loop, APM, Opus/RTP.
- `src/bin/probe_audio.rs`, `src/bin/probe_call.rs` — dev diagnostics.