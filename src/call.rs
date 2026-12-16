//! Zalo Call & Video Call (`zcall-v2`) native bridge and signaling protocol.
//!
//! Reverse-engineered from `Zalo-26.10.11`:
//! - Main process bridge (`main-dist/main.js` modules `"3Zc2"`, `"vqv6"`, `"5NUA"`, `"bhjE"`, `"ZQzv"`):
//!   - Verifies `plugins/capture/ZaloCall.exe` MD5 (`a2b920c00115ba11a7fcdcb642147e9c`).
//!   - Creates Windows Named Pipes `\\.\pipe\PipeZCallRecv` and `\\.\pipe\PipeZCallSend`.
//!   - Encrypts/decrypts JSON frames with AES-128-CBC (`key = base64("yjAF9oqMWl6XfXYJn9mA7w==")`,
//!     `iv = [0u8; 16]`), hex-encoded and delimited by `'$'`.
//! - Renderer `[zcall-v2] call-helper` (`default-login-main-startup-shared-worker-znotification.*.js`):
//!   - Dispatches `sendSignal` (`401`–`416`, `12006`–`12447`) over `/api/voicecall/*` and `/api/voicecall/group/*`,
//!     returning decrypted `data` payloads via `recvSignal`.
//!   - Forwards incoming VoIP control events (`act_type == "voip"`) from `lp_control` (`queueIds: [4, 5]`)
//!     to `ZaloCall.exe` via `{ "type": "control", "data": event }`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Arc;

use aes::Aes128;
use anyhow::{anyhow, bail, Result};
use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};

use crate::chat::QueueCursor;
use crate::gui::GuiEvent;
use crate::session::Session;

/// Expected MD5 digest of `Zalo-26.10.11/plugins/capture/ZaloCall.exe` (`CALL_NATIVE_HASH` in module `"ZQzv"`).
pub const CALL_NATIVE_HASH: &str = "a2b920c00115ba11a7fcdcb642147e9c";

/// Named Pipe where `ctdozlite` receives frames from `ZaloCall.exe`.
pub const PIPE_ZCALL_RECV: &str = r"\\.\pipe\PipeZCallRecv";

/// Named Pipe where `ctdozlite` sends frames to `ZaloCall.exe`.
pub const PIPE_ZCALL_SEND: &str = r"\\.\pipe\PipeZCallSend";

/// `callV2TransportAesKey = "yjAF9oqMWl6XfXYJn9mA7w=="` decoded to 16 raw bytes.
pub const CALL_V2_AES_KEY: [u8; 16] = [
    0xca, 0x30, 0x05, 0xf6, 0x8a, 0x8c, 0x5a, 0x5e, 0x97, 0x7d, 0x76, 0x09, 0x9f, 0xd9, 0x80, 0xef,
];

const ZERO_IV: [u8; 16] = [0u8; 16];

/// Cap sent only in the first group-call create request, before the server
/// reports its own `maxUsers`; every later group request uses the server value.
pub(crate) const GROUP_CALL_MAX_USERS_FALLBACK: u64 = 8;

/// Seconds an outgoing call may ring unanswered before it is cancelled.
///
/// Mirrors the 60 s unanswered timeout of the direct and mesh group dial
/// paths; the SFU group dial arms the same timer.
pub const UNANSWERED_CALL_TIMEOUT_SECS: u64 = 60;

/// Whether an outgoing call whose timer fired is still unanswered.
///
/// `call_matches` pins the timer to the call it was armed for, so a late
/// timer never cancels a successor call.
pub fn unanswered_caller_expired(
    call_matches: bool,
    is_caller: bool,
    is_connected: bool,
) -> bool {
    call_matches && is_caller && !is_connected
}

/// Whether media should start at the first connect transition of a leg.
///
/// A leg that was not connected before and has no media handle yet starts
/// media exactly once, at the connect signal; a leg already publishing
/// keeps its running handle.
pub fn should_start_media_on_first_connect(was_connected: bool, media_present: bool) -> bool {
    !was_connected && !media_present
}

/// Call type constants matching `[zcall-v2] call-helper::makeCall` (`r = n ? (t ? 6 : 5) : (t ? 3 : 1)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CallType {
    DirectAudio = 1,
    DirectVideo = 3,
    GroupAudio = 5,
    GroupVideo = 6,
}

impl CallType {
    pub fn from_flags(is_video: bool, is_group: bool) -> Self {
        match (is_group, is_video) {
            (false, false) => Self::DirectAudio,
            (false, true) => Self::DirectVideo,
            (true, false) => Self::GroupAudio,
            (true, true) => Self::GroupVideo,
        }
    }

    pub fn label_vi(self) -> &'static str {
        match self {
            Self::DirectAudio => "Gọi thoại",
            Self::DirectVideo => "Gọi video",
            Self::GroupAudio => "Gọi nhóm thoại",
            Self::GroupVideo => "Gọi nhóm video",
        }
    }
}

/// Gate for an outbound call: unlocked for all valid 1-1 and group targets.
pub fn call_target_allowed(partner_id: &str, partner_name: &str, _is_group: bool) -> bool {
    !partner_id.trim().is_empty() || !partner_name.trim().is_empty()
}

/// Validate that the outbound call target is non-empty.
pub fn ensure_call_target_allowed(
    partner_id: &str,
    partner_name: &str,
    is_group: bool,
) -> Result<()> {
    if call_target_allowed(partner_id, partner_name, is_group) {
        return Ok(());
    }
    bail!("Không xác định được người nhận hoặc nhóm để gọi")
}

/// Encrypt a JSON string into a `$`-terminated hex AES-128-CBC frame (`encrypt` in module `"vqv6"`).
pub fn encrypt_pipe_frame(plain_json: &str) -> Result<String> {
    let bytes = plain_json.as_bytes();
    let mut buf = vec![0u8; bytes.len() + 16];
    buf[..bytes.len()].copy_from_slice(bytes);
    let enc = cbc::Encryptor::<Aes128>::new_from_slices(&CALL_V2_AES_KEY, &ZERO_IV)?;
    let ct = enc
        .encrypt_padded_mut::<Pkcs7>(&mut buf, bytes.len())
        .map_err(|_| anyhow!("AES-128-CBC pipe encryption padding failed"))?;

    let mut out = String::with_capacity(ct.len() * 2 + 1);
    for b in ct {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out.push('$');
    Ok(out)
}

/// Decrypt a single hex-encoded AES-128-CBC frame (without the trailing `$`) into UTF-8 JSON (`decrypt` in `"vqv6"`).
pub fn decrypt_pipe_frame(hex_cipher: &str) -> Result<String> {
    let trimmed = hex_cipher.trim().trim_end_matches('$');
    if trimmed.is_empty() {
        bail!("empty pipe frame");
    }
    if trimmed.len() % 2 != 0 {
        bail!("odd hex length in pipe frame: {}", trimmed.len());
    }
    let mut raw = Vec::with_capacity(trimmed.len() / 2);
    let bytes = trimmed.as_bytes();
    for chunk in bytes.chunks_exact(2) {
        let s = std::str::from_utf8(chunk)?;
        let b = u8::from_str_radix(s, 16)?;
        raw.push(b);
    }
    let dec = cbc::Decryptor::<Aes128>::new_from_slices(&CALL_V2_AES_KEY, &ZERO_IV)?;
    let pt = dec
        .decrypt_padded_mut::<Pkcs7>(&mut raw)
        .map_err(|_| anyhow!("AES-128-CBC pipe unpad failed"))?;
    Ok(String::from_utf8(pt.to_vec())?)
}

/// Extract complete `$`-delimited frames from an accumulation buffer, leaving any partial tail in `accum`.
pub fn drain_pipe_frames(accum: &mut String) -> Vec<String> {
    let mut frames = Vec::new();
    while let Some(pos) = accum.find('$') {
        let token: String = accum.drain(..=pos).collect();
        let hex_part = token.trim_end_matches('$').trim();
        if !hex_part.is_empty() {
            frames.push(hex_part.to_string());
        }
    }
    frames
}

/// Compute lowercase hex MD5 of a file on disk (`verifyMd5` in module `"vqv6"`).
pub fn compute_file_md5(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path)?;
    let mut h = Md5::new();
    h.update(&bytes);
    let out = h.finalize();
    Ok(out.iter().fold(String::with_capacity(32), |mut acc, b| {
        use std::fmt::Write;
        let _ = write!(acc, "{b:02x}");
        acc
    }))
}

/// Locate `ZaloCall.exe` across workspace and standard Zalo PC install directories.
pub fn find_zalocall_exe() -> Option<PathBuf> {
    let mut candidates = vec![
        PathBuf::from(r"..\Zalo-26.10.11\plugins\capture\ZaloCall.exe"),
        PathBuf::from(r"Zalo-26.10.11\plugins\capture\ZaloCall.exe"),
        PathBuf::from(r"plugins\capture\ZaloCall.exe"),
        PathBuf::from(
            r"F:\CODE\Reverse-engineer\DATA\4_zalo\Zalo-26.10.11\plugins\capture\ZaloCall.exe",
        ),
    ];

    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let zalo_root = Path::new(&local_app).join("Programs").join("Zalo");
        if let Ok(entries) = std::fs::read_dir(&zalo_root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    let candidate = p.join("plugins").join("capture").join("ZaloCall.exe");
                    candidates.push(candidate);
                }
            }
        }
    }

    candidates.into_iter().find(|p| p.is_file())
}

/// Build the `init` / `updateLocal` payload expected by `ZaloCall.exe` (`getInitialData` in `[zcall-v2] call-helper`).
pub fn build_init_payload(s: &Session, command: &str, should_start_native: bool) -> Value {
    let (uid, dname) = s
        .login
        .as_ref()
        .map(|l| {
            // `ZaloCall.exe` converts `local.id` to a 64-bit integer via `std::stoull`.
            // Prefer the user's decimal `userId` (`l.uin`); fall back to `send2me_id` only if `uin` is a hex `dkey`.
            let numeric_uid = if !l.uin.is_empty() && l.uin.chars().all(|c| c.is_ascii_digit()) {
                l.uin.clone()
            } else if !l.send2me_id.is_empty() && l.send2me_id.chars().all(|c| c.is_ascii_digit()) {
                l.send2me_id.clone()
            } else if !l.uin.is_empty() {
                l.uin.clone()
            } else {
                l.send2me_id.clone()
            };
            (numeric_uid, l.display_name.clone())
        })
        .unwrap_or_else(|| ("0".into(), "Zalo User".into()));

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let log_dir = cwd.join("dump");
    let _ = std::fs::create_dir_all(&log_dir);

    let call_log = log_dir.join("call.log").to_string_lossy().to_string();
    let zrtc_log = log_dir.join("zrtc.log").to_string_lossy().to_string();
    let crash_dmp = log_dir.join("crash.dmp").to_string_lossy().to_string();

    let os_info = format!(
        "Windows_NT_10.0_win32_x64;{} ({})",
        s.computer_name,
        std::env::consts::ARCH
    );

    json!({
        "type": "update",
        "command": command,
        "data": {
            "local": {
                "id": uid,
                "avatar": "",
                "name": if dname.is_empty() { "Zalo User" } else { &dname }
            },
            "osInfo": os_info,
            "mainWindowId": uid,
            "logPath": call_log,
            "zrtcLogPath": zrtc_log,
            "dumpPath": crash_dmp,
            "clientVersion": 694,
            "language": "vi",
            "timeoutMakeCall2ZRtp": 15000,
            "enablePreviewDeviceOutgoing": true,
            "enablePreviewDeviceIncall": true,
            "enableUnstableConnecting": true,
            "receiveCallWhileNoMicrophoneDetected": true,
            "receiveCallWhileNoSpeakerDetected": true,
            "autoAudioInput": true,
            "autoAudioOutput": true,
            "defaultAudInputDevice": null,
            "defaultAudOutputDevice": null,
            "defaultVidDevice": null
        },
        "_optional": !should_start_native
    })
}

/// Build the `makeCall` request frame (`makeCall` in `[zcall-v2] call-helper`).
pub fn build_make_call_payload(
    partner_id: &str,
    partner_name: &str,
    partner_avatar: Option<&str>,
    is_video: bool,
    is_group: bool,
) -> Value {
    let call_type = CallType::from_flags(is_video, is_group) as u8;
    let avatar_url = partner_avatar.unwrap_or("");
    let group_info = if is_group {
        let clean_gid = partner_id
            .trim_start_matches("group_")
            .trim_start_matches('g')
            .trim_start_matches('G');
        json!({
            "id": format!("group_{clean_gid}"),
            "name": partner_name,
            "avatar": avatar_url
        })
    } else {
        Value::Null
    };

    json!({
        "type": "request",
        "command": "makeCall",
        "data": {
            "partner": [
                {
                    "id": partner_id,
                    "avatar": avatar_url,
                    "name": partner_name
                }
            ],
            "type": call_type,
            "groupInfo": group_info,
            "isFirstCall": false
        }
    })
}

// Outbound Native-to-Server Signaling (`/api/voicecall/*` & `/api/voicecall/group/*`)

fn voice_call_domain(s: &Session) -> &str {
    if s.domains.voice_call.is_empty() {
        crate::endpoints::VOICE_CALL
    } else {
        &s.domains.voice_call
    }
}

/// Normalize a `/api/voicecall/*` response `data` field so `ZaloCall.exe` (`zmessagedeseralizer.cpp`)
/// always receives a non-null JSON object (`Json::Value::isObject() == true`).
pub fn normalize_voicecall_data(raw: Value) -> Value {
    match raw {
        Value::Object(_) => raw,
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                json!({})
            } else if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                match parsed {
                    Value::Object(_) => parsed,
                    other => json!({ "value": other }),
                }
            } else {
                json!({ "value": s })
            }
        }
        Value::Null => json!({}),
        other => json!({ "value": other }),
    }
}

async fn voicecall_get(s: &Session, endpoint_path: &str, payload: &Value) -> Result<Value> {
    if s.login.is_none() {
        bail!("chưa đăng nhập");
    }
    let encoded = s.encoded_params(payload)?;
    let host = voice_call_domain(s).trim_end_matches('/').to_string();
    trace_line("VCALL", format!("{host}{endpoint_path}"));
    // `ZCALL_ZPW=ver:type` overrides `zpw_ver`/`zpw_type` **for voicecall only**. The captured
    // official desktop sends `693&24` on these endpoints while the rest of its API surface uses
    // `694&30`, so this knob tests whether the backend keys the invite/media decision on the pair.
    let zpw = std::env::var("ZCALL_ZPW")
        .ok()
        .filter(|v| v.contains(':'))
        .map(|v| {
            let (ver, ty) = v.split_once(':').unwrap();
            format!("zpw_ver={}&zpw_type={}", ver.trim(), ty.trim())
        })
        .unwrap_or_else(|| s.common_params());
    let path_and_query = format!("{endpoint_path}?{zpw}&params={encoded}");
    let resp = s.get_endpoint("voice_call", &path_and_query).await?;
    let decrypted = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    if let Some(code) = decrypted.get("error_code").and_then(Value::as_i64) {
        if code != 0 {
            let msg = decrypted
                .get("error_message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            bail!("voicecall error {code}: {msg}");
        }
    }
    let raw_data = decrypted.get("data").cloned().unwrap_or(Value::Null);
    Ok(normalize_voicecall_data(raw_data))
}

/// Upgrade the active Zalo session on the backend to PC desktop (`type=24`, `client_version=665`)
/// so `/api/voicecall/group/requestcall` (`12433`) is enabled even after a Web (`type=30`) QR login.
pub async fn upgrade_session_for_group_call(s: &Session) -> Result<()> {
    let client_time = crate::login::unix_now();
    let payload = json!({
        "imei": s.imei,
        "computer_name": s.computer_name,
        "language": "vi",
        "ts": client_time,
    });
    let cipher = crate::param_cipher::ParamCipher::new("24", &s.imei, client_time)?;
    let body = cipher.build_body("24", "665", &payload, "getlogininfo")?;
    let query = body
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let s = v
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string());
                    format!("{k}={}", crate::session::urlencode(&s))
                })
                .collect::<Vec<_>>()
                .join("&")
        })
        .unwrap_or_default();
    for host in [&s.domains.auth, &s.domains.wpa_chat] {
        let url = format!("{host}/api/login/getLoginInfo?{query}&nretry=0");
        if s.get(&url).await.is_ok() {
            break;
        }
    }
    Ok(())
}

/// Return `true` when verbose call tracing (`call_trace.log` and `[call]` stderr output) is enabled.
pub fn call_trace_enabled() -> bool {
    crate::logger::is_dev_mode()
        || std::env::var("ZALO_CALL_TRACE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
}

/// Append a diagnostic line to `call_trace.log` (current directory) and mirror it to stderr.
///
/// The trace contains decrypted signaling payloads (call ids, session ids, RTP addresses),
/// so treat `call_trace.log` like `session.json`: never commit it.
pub fn trace_line(tag: &str, body: impl AsRef<str>) {
    if !call_trace_enabled() {
        return;
    }
    use std::io::Write;
    let body = body.as_ref();
    let ts = crate::login::unix_now();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("call_trace.log")
    {
        let _ = writeln!(f, "[{ts}] {tag} {body}");
    }
    eprintln!("[call] {tag} {body}");
}

/// One reception report block from a peer RTCP Sender/Receiver Report (RFC 3550 §6.4.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RtcpReportBlock {
    pub ssrc: u32,
    pub fraction_lost: u8,
    pub cumulative_lost: u32,
    pub jitter: u32,
}

/// Parse the report blocks of every SR (PT 200) and RR (PT 201) packet in a compound RTCP datagram.
pub fn parse_rtcp_report_blocks(rtcp: &[u8]) -> Vec<RtcpReportBlock> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 4 <= rtcp.len() {
        if (rtcp[i] & 0xC0) != 0x80 {
            break;
        }
        let count = (rtcp[i] & 0x1F) as usize;
        let pt = rtcp[i + 1];
        let words = u16::from_be_bytes([rtcp[i + 2], rtcp[i + 3]]) as usize;
        let end = (i + (words + 1) * 4).min(rtcp.len());
        if (pt == 200 || pt == 201) && count > 0 {
            let base = if pt == 200 { i + 28 } else { i + 8 };
            for b in 0..count {
                let off = base + b * 24;
                if off + 24 > end {
                    break;
                }
                out.push(RtcpReportBlock {
                    ssrc: u32::from_be_bytes([rtcp[off], rtcp[off + 1], rtcp[off + 2], rtcp[off + 3]]),
                    fraction_lost: rtcp[off + 4],
                    cumulative_lost: ((rtcp[off + 5] as u32) << 16)
                        | ((rtcp[off + 6] as u32) << 8)
                        | rtcp[off + 7] as u32,
                    jitter: u32::from_be_bytes([
                        rtcp[off + 12],
                        rtcp[off + 13],
                        rtcp[off + 14],
                        rtcp[off + 15],
                    ]),
                });
            }
        }
        i = (i + (words + 1) * 4).max(i + 4);
    }
    out
}

/// Loss summary of one peer RTCP transport-wide congestion control feedback (PT 205, FMT 15).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TwccFeedbackSummary {
    pub base_seq: u16,
    pub total: u32,
    pub lost: u32,
}

/// Parse a peer transport-wide congestion control feedback packet (`PT=205, FMT=15`, draft-holmer-rmcat-transport-wide-cc-extensions-01 §3.1) and count how many of our sent packets were lost.
///
/// Chunk layout (§3.1.2-§3.1.4): bit 15 clear is a run-length chunk whose bits 14-13 hold the status symbol and whose bits 12-0 hold the raw run length; bit 15 set with bit 14 clear is a one-bit status vector of 14 symbols in bits 13-0; bits 15-14 set (`11`) is a two-bit status vector of 7 symbols in bits 13-0, first symbol most significant. Symbols (§3.1.1) are `0` not received, `1` received with a small delta, and `2` received with a large delta; the reserved symbol `3` carries no delta and is counted as not received, matching WebRTC `DecodeSymbol` handling of peer input.
///
/// All status chunks precede the receive-delta section (§3.1.5), so delta bytes are never interleaved between chunks. This summary consumes only the lost and total counts, so the trailing delta section needs no walking; it also means a multi-chunk packet is not desynchronised by delta bytes. Vector symbols past the packet status count are tail padding and are ignored by taking at most the remaining count from each chunk.
pub fn parse_rtcp_twcc_feedback(rtcp: &[u8]) -> Option<TwccFeedbackSummary> {
    let mut i = 0usize;
    while i + 20 <= rtcp.len() {
        if (rtcp[i] & 0xC0) != 0x80 {
            break;
        }
        let fmt = rtcp[i] & 0x1F;
        let pt = rtcp[i + 1];
        let words = u16::from_be_bytes([rtcp[i + 2], rtcp[i + 3]]) as usize;
        let end = (i + (words + 1) * 4).min(rtcp.len());
        if pt == 205 && fmt == 15 && end >= i + 20 {
            let base_seq = u16::from_be_bytes([rtcp[i + 12], rtcp[i + 13]]);
            let mut remaining = u16::from_be_bytes([rtcp[i + 14], rtcp[i + 15]]) as u32;
            let mut off = i + 20;
            let mut total = 0u32;
            let mut lost = 0u32;
            while remaining > 0 && off + 2 <= end {
                let chunk = u16::from_be_bytes([rtcp[off], rtcp[off + 1]]);
                off += 2;
                if chunk & 0x8000 == 0 {
                    let status = ((chunk >> 13) & 0x03) as u8;
                    let run_raw = (chunk & 0x1FFF) as u32;
                    if run_raw == 0 {
                        break;
                    }
                    let run = run_raw.min(remaining);
                    total += run;
                    if status == 0 || status == 3 {
                        lost += run;
                    }
                    remaining -= run;
                } else if chunk & 0x4000 == 0 {
                    let take = 14u32.min(remaining);
                    for pos in 0..take {
                        let symbol = (chunk >> (13 - pos)) & 0x01;
                        total += 1;
                        if symbol == 0 {
                            lost += 1;
                        }
                    }
                    remaining -= take;
                } else {
                    let take = 7u32.min(remaining);
                    for pos in 0..take {
                        let symbol = (chunk >> (12 - 2 * pos)) & 0x03;
                        total += 1;
                        if symbol == 0 || symbol == 3 {
                            lost += 1;
                        }
                    }
                    remaining -= take;
                }
            }
            return Some(TwccFeedbackSummary {
                base_seq,
                total,
                lost,
            });
        }
        i = (i + (words + 1) * 4).max(i + 4);
    }
    None
}

/// Parse the peer receiver-estimated max bitrate from an RTCP REMB packet (PT 206, FMT 15).
pub fn parse_rtcp_remb_bps(rtcp: &[u8]) -> Option<u32> {
    let mut i = 0usize;
    while i + 4 <= rtcp.len() {
        if (rtcp[i] & 0xC0) != 0x80 {
            break;
        }
        let fmt = rtcp[i] & 0x1F;
        let pt = rtcp[i + 1];
        let words = u16::from_be_bytes([rtcp[i + 2], rtcp[i + 3]]) as usize;
        let end = (i + (words + 1) * 4).min(rtcp.len());
        if pt == 206 && fmt == 15 && end >= i + 20 && &rtcp[i + 12..i + 16] == b"REMB" {
            let exp = (rtcp[i + 17] >> 2) as u32;
            let mantissa = (((rtcp[i + 17] & 0x03) as u32) << 16)
                | ((rtcp[i + 18] as u32) << 8)
                | rtcp[i + 19] as u32;
            return Some(mantissa << exp.min(31));
        }
        i = (i + (words + 1) * 4).max(i + 4);
    }
    None
}

/// Execute the exact Zalo signaling HTTP endpoint for a native `sendSignal` command (`handleSendSignal`).
/// Every request/response pair is mirrored into `call_trace.log`.
pub async fn dispatch_send_signal(s: &Session, command: i64, n: &Value) -> Result<Value> {
    trace_line("SIG>", format!("cmd={command} {}", n));
    let result = dispatch_send_signal_inner(s, command, n).await;
    match &result {
        Ok(v) => trace_line("SIG<", format!("cmd={command} {v}")),
        Err(e) => trace_line("SIG!", format!("cmd={command} err={e}")),
    }
    result
}

/// Build the request JSON payload for `/api/voicecall/requestcall` (`401`).
pub fn build_requestcall_401_body(n: &Value, imei: &str) -> Value {
    let has_media = n
        .get("extendData")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .is_some();
    if has_media {
        json!({
            "callId": n.get("callId").cloned().unwrap_or(json!(0)),
            "calleeId": n.get("calleeId").cloned().unwrap_or(json!("")),
            "codec": n.get("codec").cloned().unwrap_or(json!("[]")),
            "extendData": n.get("extendData").cloned().unwrap_or(json!("")),
            "rtcpAddress": n.get("rtcpAddress").cloned().unwrap_or(json!("")),
            "rtpAddress": n.get("rtpAddress").cloned().unwrap_or(json!("")),
            "session": n.get("session").cloned().unwrap_or(json!("")),
        })
    } else {
        json!({
            "calleeId": n.get("calleeId").cloned().unwrap_or(json!("")),
            "callId": n.get("callId").cloned().unwrap_or(json!(0)),
            "codec": n.get("codec").cloned().unwrap_or(json!("[]")),
            "typeRequest": n
                .get("typeRequest")
                .or_else(|| n.get("type"))
                .cloned()
                .unwrap_or(json!(1)),
            "imei": imei,
        })
    }
}

/// Build the request JSON payload for the outbound hold signals (`411`/`413`).
///
/// The server contract for both endpoints is exactly `{toId}`: no `callId`,
/// `status` or `imei` keys are sent, and any extras on `n` are dropped.
pub fn build_hold_body(n: &Value) -> Value {
    json!({ "toId": n.get("toId").cloned().unwrap_or(json!("")) })
}

/// Return the outbound signaling command for a hold toggle: `411` to hold the
/// direct call, `413` to resume it.
pub fn hold_signal_command(hold: bool) -> i64 {
    if hold {
        411
    } else {
        413
    }
}

/// Pure hold/mic gate for one call leg.
///
/// Tracks the user's requested microphone state separately from the hold
/// state so a held call keeps the local microphone gated through the same
/// `set_mic_muted` path as the mic toggle, and resuming restores the
/// requested state without inventing a second mute system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldMicGate {
    /// Whether the outbound hold signal is currently in effect.
    pub on_hold: bool,
    /// Microphone state requested by the user, independent of the hold gate.
    pub mic_on: bool,
    /// Whether a `12006` push during hold told the peer the microphone was
    /// off; resuming then owes the peer the corrected effective state.
    peer_told_mic_off: bool,
}

impl Default for HoldMicGate {
    /// A fresh call starts unheld with the microphone on, matching the media
    /// handle's initial unmuted state.
    fn default() -> Self {
        Self {
            on_hold: false,
            mic_on: true,
            peer_told_mic_off: false,
        }
    }
}

impl HoldMicGate {
    /// Microphone state the media loop must actually use right now.
    pub fn effective_mic_on(&self) -> bool {
        self.mic_on && !self.on_hold
    }

    /// Record a new requested microphone state and return the effective
    /// state to push to the media loop (`12006` compat included).
    ///
    /// While held the requested intent is preserved: a media-state push (for
    /// example a camera toggle, which carries the forced muted display state)
    /// must not overwrite what the user asked for before the hold.
    pub fn set_mic_on(&mut self, mic_on: bool) -> bool {
        if !self.on_hold {
            self.mic_on = mic_on;
        }
        self.effective_mic_on()
    }

    /// Note the `isOnMic` value of a `12006` media-state push just sent, so a
    /// resume can correct the peer when it was told the microphone was off.
    pub fn note_mic_announced(&mut self, is_on_mic: bool) {
        if self.on_hold && !is_on_mic {
            self.peer_told_mic_off = true;
        }
    }

    /// Whether a resume must re-announce the microphone as on (`12006`) to
    /// correct a mute the peer was told during hold. Consumes the pending
    /// correction, and only reports it when the effective state is on.
    pub fn take_resume_unmute_announcement(&mut self) -> bool {
        if self.on_hold || !self.peer_told_mic_off {
            return false;
        }
        self.peer_told_mic_off = false;
        self.effective_mic_on()
    }

    /// Apply a hold toggle, returning the signaling command to send (`411`
    /// or `413`) only when the hold state actually changes.
    pub fn apply_hold(&mut self, hold: bool) -> Option<i64> {
        if self.on_hold == hold {
            return None;
        }
        self.on_hold = hold;
        Some(hold_signal_command(hold))
    }
}

/// Initial media state for a leg started by answering a call.
///
/// The microphone boots muted unless effectively on, and the camera boots
/// on only for a video call the user did not ask to start camera-off; a
/// local screen share in progress also forces the camera off.
pub fn answer_media_start_state(
    effective_mic_on: bool,
    is_video: bool,
    cam_start_off: bool,
    screen_sharing_self: bool,
) -> crate::media::MediaStartState {
    crate::media::MediaStartState {
        mic_muted: !effective_mic_on,
        cam_enabled: is_video && !cam_start_off && !screen_sharing_self,
    }
}

/// Initial media state for a primary leg (re)started at connect time.
///
/// The camera boots on only when the call is video and the camera state
/// recorded on the call is on, and never while the local user is sharing
/// their screen.
pub fn primary_leg_media_start_state(
    effective_mic_on: bool,
    is_video: bool,
    cam_enabled: bool,
    screen_sharing_self: bool,
) -> crate::media::MediaStartState {
    crate::media::MediaStartState {
        mic_muted: !effective_mic_on,
        cam_enabled: is_video && cam_enabled && !screen_sharing_self,
    }
}

/// Initial media state for an additional group member leg started at
/// connect time.
///
/// The leg mirrors the primary call's recorded camera state from its first
/// frame, and never starts the camera while the local user is sharing
/// their screen.
pub fn extra_leg_media_start_state(
    effective_mic_on: bool,
    cam_enabled: bool,
    screen_sharing_self: bool,
) -> crate::media::MediaStartState {
    crate::media::MediaStartState {
        mic_muted: !effective_mic_on,
        cam_enabled: cam_enabled && !screen_sharing_self,
    }
}

/// Initial media state for a leg started by a media-state upgrade.
///
/// The requested microphone and camera states apply from the first frame,
/// except that a local screen share keeps the camera off at boot.
pub fn upgrade_media_start_state(
    effective_mic_on: bool,
    is_on_cam: bool,
    screen_sharing_self: bool,
) -> crate::media::MediaStartState {
    crate::media::MediaStartState {
        mic_muted: !effective_mic_on,
        cam_enabled: is_on_cam && !screen_sharing_self,
    }
}

/// Format a call initialization (`401`) error cleanly for UI banners and chat history
/// with any URL query tokens (`params=...`) redacted and transient transport errors summarized.
pub fn format_call_init_error(err: &anyhow::Error) -> String {
    let summary = crate::session::format_transport_error(err);
    let is_transport = err
        .chain()
        .any(|c| c.downcast_ref::<reqwest::Error>().is_some())
        || summary.contains("error sending request");
    if is_transport {
        let concise = if summary.chars().count() > 140 {
            let cut: String = summary.chars().take(140).collect();
            format!("{cut}…")
        } else {
            summary
        };
        format!("Không thể kết nối máy chủ cuộc gọi ({concise})")
    } else {
        summary
    }
}

async fn dispatch_send_signal_inner(s: &Session, command: i64, n: &Value) -> Result<Value> {
    // Outbound-dial lock: `401`/`416` are the only commands that create a call record server-side,
    // so refusing them here covers the GUI, `call_probe` and any future caller in one place.
    if matches!(command, 401 | 416) {
        let callee = n
            .get("calleeId")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        ensure_call_target_allowed(&callee, "", false)?;
    }

    match command {
        // 401 -> cmd 11300: `/api/voicecall/requestcall`
        401 => {
            let body = build_requestcall_401_body(n, &s.imei);
            voicecall_get(s, "/api/voicecall/requestcall", &body).await
        }
        // 416 -> cmd 11301: `/api/voicecall/request`
        416 => {
            let mut body = json!({
                "calleeId": n.get("calleeId").cloned().unwrap_or(json!("")),
                "rtcpAddress": n.get("rtcpAddress").cloned().unwrap_or(json!("")),
                "rtpAddress": n.get("rtpAddress").cloned().unwrap_or(json!("")),
                "codec": n.get("codec").cloned().unwrap_or(json!("[]")),
                "session": n.get("session").cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "imei": s.imei,
            });
            if let Some(ext) = n.get("extendData").filter(|v| !v.is_null()) {
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("extendData".into(), ext.clone());
                    obj.insert("subCommand".into(), json!(3));
                }
            }
            voicecall_get(s, "/api/voicecall/request", &body).await
        }
        // 407 -> cmd 11302: `/api/voicecall/ringring`
        407 => {
            let body = json!({
                "callerId": n.get("callerId").cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "status": 0,
                "imei": s.imei,
            });
            voicecall_get(s, "/api/voicecall/ringring", &body).await
        }
        // 402 -> cmd 11303: `/api/voicecall/answer`
        402 => {
            // Mirror the official `sendAnswerCall(callerId, callId, status, codec, extendData,
            // rtcpAddress, rtpAddress, session_id)`: keys with empty values are omitted the same
            // way `JSON.stringify` drops `undefined`, because the server answers `114` for an
            // empty `rtpAddress`/`session_id`.
            let mut body = json!({});
            let obj = body.as_object_mut().expect("json object");
            for key in [
                "callerId",
                "callId",
                "status",
                "codec",
                "rtcpAddress",
                "rtpAddress",
            ] {
                if let Some(v) = n.get(key) {
                    if !v.is_null() {
                        obj.insert(key.to_string(), v.clone());
                    }
                }
            }
            let sess = n
                .get("session_id")
                .or_else(|| n.get("session"))
                .filter(|v| v.as_str().map(|x| !x.is_empty()).unwrap_or(true));
            if let Some(v) = sess {
                obj.insert("session_id".to_string(), v.clone());
            }
            if let Some(v) = n.get("imei").filter(|v| !v.is_null()) {
                obj.insert("imei".to_string(), v.clone());
            }
            if let Some(ext) = n.get("extendData").filter(|v| !v.is_null()) {
                obj.insert("extendData".to_string(), ext.clone());
                obj.insert("subCommand".to_string(), json!(3));
            }
            voicecall_get(s, "/api/voicecall/answer", &body).await
        }
        // 408 -> cmd 11304: `/api/voicecall/answerack`
        408 => {
            let body = json!({
                "calleeId": n.get("calleeId").cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "status": 0,
                "imei": s.imei,
            });
            voicecall_get(s, "/api/voicecall/answerack", &body).await
        }
        // 405 -> cmd 11305: `/api/voicecall/cancel`
        405 => {
            let body = json!({
                "callerId": n.get("toId").or_else(|| n.get("callerId")).cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "callType": n.get("callType").cloned().unwrap_or(json!(1)),
                "status": 0,
                "imei": s.imei,
            });
            voicecall_get(s, "/api/voicecall/cancel", &body).await
        }
        // 409 -> cmd 11306: `/api/voicecall/endcall`
        409 => {
            let body = json!({
                "uidTo": n.get("toId").or_else(|| n.get("uidTo")).cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "status": 3,
                "imei": s.imei,
            });
            voicecall_get(s, "/api/voicecall/endcall", &body).await
        }
        // 411 -> cmd 11307: `/api/voicecall/holdreq`
        411 => {
            let body = build_hold_body(n);
            voicecall_get(s, "/api/voicecall/holdreq", &body).await
        }
        // 412 -> cmd 11308: `/api/voicecall/holdresp`
        412 => {
            let body = json!({ "toId": n.get("toId").cloned().unwrap_or(json!("")) });
            voicecall_get(s, "/api/voicecall/holdresp", &body).await
        }
        // 413 -> cmd 11309: `/api/voicecall/unholdreq`
        413 => {
            let body = build_hold_body(n);
            voicecall_get(s, "/api/voicecall/unholdreq", &body).await
        }
        // 414 -> cmd 11310: `/api/voicecall/unholdresp`
        414 => {
            let body = json!({ "toId": n.get("toId").cloned().unwrap_or(json!("")) });
            voicecall_get(s, "/api/voicecall/unholdresp", &body).await
        }
        // 406 -> cmd 11311: `/api/voicecall/logendcall`
        406 => {
            let body = json!({
                "call_id": n.get("callId").cloned().unwrap_or(json!(0)),
                "partner_id": n.get("partnerId").cloned().unwrap_or(json!("")),
                "status": n.get("status").cloned().unwrap_or(json!(0)),
                "logdata": n.get("data").cloned().unwrap_or(json!("")),
                "duration": n.get("duration").cloned().unwrap_or(json!(0)),
                "role": n.get("role").cloned().unwrap_or(json!(0)),
                "imei": s.imei,
            });
            voicecall_get(s, "/api/voicecall/logendcall", &body).await
        }
        // 12006 -> `/api/voicecall/conf` (cam/mic toggle & audio-to-video upgrade)
        12006 => {
            let body = json!({
                "calleeId": n.get("calleeId").cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "isOnCam": n.get("isOnCam").cloned().unwrap_or(json!(0)),
                "isOnMic": n.get("isOnMic").cloned().unwrap_or(json!(1)),
                "data": n.get("data").cloned().unwrap_or(json!("")),
            });
            voicecall_get(s, "/api/voicecall/conf", &body).await
        }
        // 12064 -> `/api/voicecall/requestsharescreen`
        12064 => {
            let body = build_share_screen_12064_body(n);
            voicecall_get(s, "/api/voicecall/requestsharescreen", &body).await
        }
        // 12433 -> `/api/voicecall/group/requestcall`
        12433 => {
            let body = json!({
                "groupId": n.get("groupId").cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "typeRequest": n.get("typeRequest").cloned().unwrap_or(json!(5)),
                "data": n.get("data").cloned().unwrap_or(json!("")),
                "partners": n.get("partners").cloned().unwrap_or(json!([])),
            });
            voicecall_get(s, "/api/voicecall/group/requestcall", &body).await
        }
        // 12434 -> `/api/voicecall/group/request`
        12434 => {
            let body = json!({
                "calleeId": n.get("calleeId").cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "callType": n.get("callType").cloned().unwrap_or(json!(5)),
                "data": n.get("data").cloned().unwrap_or(json!("")),
                "session": n.get("session").cloned().unwrap_or(json!("")),
                "partners": n.get("partners").cloned().unwrap_or(json!([])),
                "groupId": n.get("groupId").cloned().unwrap_or(json!("")),
            });
            voicecall_get(s, "/api/voicecall/group/request", &body).await
        }
        // 12435 -> `/api/voicecall/group/adduser` (`groupId` also accepted)
        12435 => {
            let body = json!({
                "calleeId": n.get("calleeId").cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "callType": n.get("callType").cloned().unwrap_or(json!(5)),
                "hostCall": n.get("hostCall").cloned().unwrap_or(json!("")),
                "data": n.get("data").cloned().unwrap_or(json!("")),
                "session": n.get("session").cloned().unwrap_or(json!("")),
                "partners": n.get("partners").cloned().unwrap_or(json!([])),
                "groupId": n.get("groupId").cloned().unwrap_or(json!("")),
            });
            voicecall_get(s, "/api/voicecall/group/adduser", &body).await
        }
        // 12436 -> `/api/voicecall/group/answer`
        12436 => {
            let body = json!({
                "calleeId": n.get("calleeId").cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "callType": n.get("callType").cloned().unwrap_or(json!(5)),
                "hostCall": n.get("hostCall").cloned().unwrap_or(json!("")),
                "data": n.get("data").cloned().unwrap_or(json!("")),
                "partners": n.get("partners").cloned().unwrap_or(json!([])),
                "groupId": n.get("groupId").cloned().unwrap_or(json!("")),
            });
            voicecall_get(s, "/api/voicecall/group/answer", &body).await
        }
        // 12437 -> `/api/voicecall/group/cancel`
        12437 => {
            let body = json!({
                "calleeId": n.get("calleeId").cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "callType": n.get("callType").cloned().unwrap_or(json!(5)),
                "hostCall": n.get("hostCall").cloned().unwrap_or(json!("")),
                "data": n.get("data").cloned().unwrap_or(json!("")),
                "partners": n.get("partners").cloned().unwrap_or(json!([])),
                "groupId": n.get("groupId").cloned().unwrap_or(json!("")),
            });
            voicecall_get(s, "/api/voicecall/group/cancel", &body).await
        }
        // 12438 -> `/api/voicecall/group/endcall`
        12438 => {
            let body = json!({
                "calleeId": n.get("calleeId").cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "callType": n.get("callType").cloned().unwrap_or(json!(5)),
                "hostCall": n.get("hostCall").cloned().unwrap_or(json!("")),
                "data": n.get("data").cloned().unwrap_or(json!("")),
                "partners": n.get("partners").cloned().unwrap_or(json!([])),
                "groupId": n.get("groupId").cloned().unwrap_or(json!("")),
            });
            voicecall_get(s, "/api/voicecall/group/endcall", &body).await
        }
        // 12439 -> `/api/voicecall/group/ringring`
        12439 => {
            let body = json!({
                "calleeId": n.get("calleeId").cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "callType": n.get("callType").cloned().unwrap_or(json!(5)),
                "hostCall": n.get("hostCall").cloned().unwrap_or(json!("")),
                "data": n.get("data").cloned().unwrap_or(json!("")),
                "partners": n.get("partners").cloned().unwrap_or(json!([])),
            });
            voicecall_get(s, "/api/voicecall/group/ringring", &body).await
        }
        // 12445 -> `/api/voicecall/group/state`
        12445 => {
            let body = json!({
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "hostCall": n.get("hostCall").cloned().unwrap_or(json!("")),
                "callType": n.get("callType").cloned().unwrap_or(json!(5)),
            });
            voicecall_get(s, "/api/voicecall/group/state", &body).await
        }
        // 12446 -> `/api/voicecall/group/finish`
        12446 => {
            let body = json!({
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "callType": n.get("callType").cloned().unwrap_or(json!(5)),
                "data": n.get("data").cloned().unwrap_or(json!("")),
                "duration": n.get("duration").cloned().unwrap_or(json!(0)),
                "hostCall": n.get("hostCall").cloned().unwrap_or(json!("")),
                "partners": n.get("partners").cloned().unwrap_or(json!([])),
                "status": n.get("status").cloned().unwrap_or(json!(0)),
                "joinTime": n.get("joinTime").cloned().unwrap_or(json!(0)),
            });
            voicecall_get(s, "/api/voicecall/group/finish", &body).await
        }
        // 12447 -> `/api/voicecall/group/notify`
        12447 => {
            let body = json!({
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "hostCall": n.get("hostCall").cloned().unwrap_or(json!("")),
                "callType": n.get("callType").cloned().unwrap_or(json!(5)),
                "status": n.get("status").cloned().unwrap_or(json!(0)),
                "data": n.get("data").cloned().unwrap_or(json!("")),
            });
            voicecall_get(s, "/api/voicecall/group/notify", &body).await
        }
        // 12097 -> `/api/voicecall/group/ping`
        12097 => {
            let body = json!({
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "hostCall": n.get("hostCall").cloned().unwrap_or(json!("")),
                "userId": n.get("userId").cloned().unwrap_or(json!("")),
                "callstate": n.get("callState").cloned().unwrap_or(json!(0)),
                "audiostate": n.get("audioState").cloned().unwrap_or(json!(0)),
                "videostate": n.get("videoState").cloned().unwrap_or(json!(0)),
                "params": n.get("params").cloned().unwrap_or(json!("")),
            });
            voicecall_get(s, "/api/voicecall/group/ping", &body).await
        }
        // 12098 -> `/api/voicecall/group/broadcast`
        12098 => {
            let call_st = n
                .get("callState")
                .or_else(|| n.get("callstate"))
                .cloned()
                .unwrap_or(json!(3));
            let aud_st = n
                .get("audioState")
                .or_else(|| n.get("audiostate"))
                .or_else(|| n.get("isOnMic"))
                .cloned()
                .unwrap_or(json!(1));
            let vid_st = n
                .get("videoState")
                .or_else(|| n.get("videostate"))
                .or_else(|| n.get("isOnCam"))
                .cloned()
                .unwrap_or(json!(0));
            let host_val = n
                .get("hostCall")
                .or_else(|| n.get("groupId"))
                .cloned()
                .unwrap_or(json!(""));
            let self_uid_val = n.get("userId").cloned().unwrap_or_else(|| {
                s.zpw_sek
                    .as_deref()
                    .and_then(|sek| sek.split('.').nth(1))
                    .and_then(|u| u.parse::<u64>().ok())
                    .map(|u| json!(u))
                    .unwrap_or_else(|| json!(""))
            });
            let body = json!({
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "hostCall": host_val,
                "userId": self_uid_val,
                "callstate": call_st,
                "audiostate": aud_st,
                "videostate": vid_st,
                "params": n.get("params").cloned().unwrap_or(json!("")),
            });
            voicecall_get(s, "/api/voicecall/group/broadcast", &body).await
        }
        // 12043 -> `/api/voicecall/group/join`
        12043 => {
            let body = json!({
                "userId": n.get("userId").cloned().unwrap_or(json!("")),
                "callId": n.get("callId").cloned().unwrap_or(json!(0)),
                "hostCall": n.get("hostCall").cloned().unwrap_or(json!("")),
                "status": n.get("status").cloned().unwrap_or(json!(0)),
                "srcJoinCall": n.get("srcJoinCall").cloned().unwrap_or(json!(0)),
                "audiostate": n.get("audioState").cloned().unwrap_or(json!(0)),
                "videostate": n.get("videoState").cloned().unwrap_or(json!(0)),
                "data": n.get("data").cloned().unwrap_or(json!("")),
            });
            voicecall_get(s, "/api/voicecall/group/join", &body).await
        }
        // 12044 -> `/api/voicecall/group/sharescreen`
        12044 => {
            let body = build_share_screen_12044_body(n);
            voicecall_get(s, "/api/voicecall/group/sharescreen", &body).await
        }
        other => bail!("unsupported call sendSignal command: {other}"),
    }
}

// Incoming VoIP Control Polling (`getControllFromPolling`, cmd `99101`)

/// State machine for `lp_control` (`p4-ctl-chat.zaloapp.com`, `queueIds: ["4", "5"]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CtrlPollState {
    pub last_action_id: String,
    pub last_action_id_other: String,
    pub queues: BTreeMap<String, QueueCursor>,
}

impl Default for CtrlPollState {
    fn default() -> Self {
        let mut queues = BTreeMap::new();
        // Queue ids the official PC client tracks for `lp_ctrl` (`evict_broadcast_queues.lp_ctrl`).
        // `ZCALL_QUEUES=a,b,c` replaces the set (dev knob). Captured ground truth: the official
        // desktop subscribes to `603_1`, `603_0`, `604_0`, and the full media-carrying
        // `act:"request"` invite only arrives on those; the generic set below yields only the
        // ~716-byte `act:"answer"` stub.
        let ids: Vec<String> = std::env::var("ZCALL_QUEUES")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_else(|| {
                ["4", "5", "14", "17", "18", "19", "20"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            });
        for qid in ids {
            queues.insert(
                qid,
                QueueCursor {
                    last_id: "1".into(),
                    ids: Vec::new(),
                },
            );
        }
        Self {
            last_action_id: "1".into(),
            last_action_id_other: "1".into(),
            queues,
        }
    }
}

impl CtrlPollState {
    pub fn encode_params(&self) -> String {
        use base64::Engine;
        let q_json = serde_json::to_string(&self.queues).unwrap_or_else(|_| "{}".into());
        let b64 = base64::engine::general_purpose::STANDARD.encode(q_json.as_bytes());
        let tail = crate::session::urlencode(&format!("{b64},1"));
        format!(
            "{},{},{}",
            self.last_action_id, self.last_action_id_other, tail
        )
    }

    pub fn update_from_response(&mut self, data_node: &Value) {
        if let Some(reset_id) = data_node.get("resetLastActionId").and_then(Value::as_str) {
            if reset_id != "0" && reset_id.parse::<u128>().unwrap_or(0) > 0 {
                self.last_action_id = reset_id.to_string();
                self.last_action_id_other = "1".into();
                for q in self.queues.values_mut() {
                    q.last_id = reset_id.to_string();
                    q.ids.clear();
                }
                return;
            }
        }
        if let Some(lai) = data_node.get("lastActionId").and_then(Value::as_str) {
            if lai != "0"
                && lai.parse::<u128>().unwrap_or(0)
                    > self.last_action_id.parse::<u128>().unwrap_or(0)
            {
                self.last_action_id = lai.to_string();
            }
        }
        if let Some(qs) = data_node.get("queueStatus").and_then(Value::as_object) {
            for (qid, qval) in qs {
                let entry = self
                    .queues
                    .entry(qid.clone())
                    .or_insert_with(|| QueueCursor {
                        last_id: "1".into(),
                        ids: Vec::new(),
                    });
                if let Some(lid) = qval.get("lastId").and_then(Value::as_str) {
                    if lid != "0"
                        && lid.parse::<u128>().unwrap_or(0)
                            > entry.last_id.parse::<u128>().unwrap_or(0)
                    {
                        entry.last_id = lid.to_string();
                    }
                }
                // The server keeps re-delivering a queue entry until the client echoes its
                // action id back in `ids`. `getIdsForParam()` does exactly this upstream.
                if let Some(ids_arr) = qval.get("ids").and_then(Value::as_array) {
                    let max_lid = entry.last_id.parse::<u128>().unwrap_or(u128::MAX);
                    let mut new_ids: Vec<String> = ids_arr
                        .iter()
                        .filter_map(|v| match v {
                            Value::String(s) if !s.is_empty() => Some(s.clone()),
                            Value::Number(n) => Some(n.to_string()),
                            _ => None,
                        })
                        .filter(|s| s.parse::<u128>().map(|n| n <= max_lid).unwrap_or(true))
                        .collect();
                    if !new_ids.is_empty() {
                        new_ids.sort_by_key(|s| std::cmp::Reverse(s.parse::<u128>().unwrap_or(0)));
                        new_ids.dedup();
                        new_ids.truncate(10);
                        new_ids.reverse();
                        entry.ids = new_ids;
                    } else {
                        entry.ids.clear();
                    }
                }
            }
        }
    }
}

/// Control events carry their media handshake as a JSON **string** inside `data.params`
/// (`sessId`, `rtpIP`, `codec`, `extendData`, ...). Return it parsed for callers that need
/// to answer an invite.
pub fn event_media_params(data: &Value) -> Value {
    let Some(raw) = data.get("params").and_then(Value::as_str) else {
        return Value::Null;
    };
    let trimmed = raw.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return Value::Null;
    }
    serde_json::from_str::<Value>(trimmed).unwrap_or(Value::Null)
}

/// Payload types and codec names the peer announced for one call leg.
///
/// Parsed from the signaling `codec` list (a JSON array, or the same array
/// JSON-encoded as a string) and from `extendData.video.codec`. The default
/// keeps the pre-negotiation behavior: Opus at PT 112 and H.264 at PT 97.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallCodecs {
    /// Preferred inbound audio payload type announced by the peer.
    pub audio_pt: u8,
    /// Every retained Opus payload type announced by the peer, in announcement
    /// order, paired with the RTP clock rate its codec name declares
    /// (`opus/<rate>/<channels>`). Non-Opus audio entries are excluded.
    pub audio_pts: Vec<(u8, u32)>,
    /// Inbound H.264 payload types we can decode. Zalo's fragment PT 98 is
    /// handled by the media loop and is not listed here.
    pub video_pts: Vec<u8>,
    /// Announced video payload types for codecs this client cannot decode
    /// (HEVC, VP8, ...), so the media loop can log and drop them by name.
    pub unsupported_video_pts: Vec<u8>,
    /// Preferred peer audio codec name as announced (`opus/16000/1`, ...).
    pub audio_codec: String,
    /// Every peer video codec name as announced (`h264`, `hevc`, ...).
    pub video_codecs: Vec<String>,
    /// True once the peer announced a codec list; false keeps the legacy
    /// media-loop payload-type dispatch.
    pub negotiated: bool,
}

impl Default for CallCodecs {
    fn default() -> Self {
        Self {
            audio_pt: 112,
            audio_pts: vec![(112, 16000)],
            video_pts: vec![97],
            unsupported_video_pts: Vec::new(),
            audio_codec: "opus/16000/1".to_string(),
            video_codecs: vec!["h264".to_string()],
            negotiated: false,
        }
    }
}

impl CallCodecs {
    /// Payload type to advertise for H.264 in an answer or `extendData`.
    pub fn primary_video_pt(&self) -> u8 {
        self.video_pts.first().copied().unwrap_or(97)
    }

    /// True when the peer announced at least one H.264 payload type.
    pub fn has_h264(&self) -> bool {
        !self.video_pts.is_empty()
    }

    /// True when the peer announced at least one Opus payload type, or the
    /// legacy default codec (Opus) still applies.
    pub fn has_opus(&self) -> bool {
        !self.audio_pts.is_empty()
            || self.audio_codec.to_ascii_lowercase().contains("opus")
    }

    /// RTP timestamp clock rate declared by [`Self::audio_codec`] (`opus/<rate>/<channels>`).
    ///
    /// Any positive declared rate wins; a name without a rate falls back to
    /// the 48000 Hz Opus RTP clock.
    pub fn audio_clock_rate(&self) -> u32 {
        declared_opus_clock_rate(&self.audio_codec)
    }

    /// RTP clock rate declared for one retained Opus payload type.
    ///
    /// The preferred [`Self::audio_pt`] falls back to
    /// [`Self::audio_clock_rate`] for hand-built values whose retained list
    /// omits it; any other unannounced payload type returns `None`.
    pub fn audio_clock_rate_for(&self, pt: u8) -> Option<u32> {
        if let Some((_, rate)) = self.audio_pts.iter().find(|(announced, _)| *announced == pt) {
            return Some(*rate);
        }
        (pt == self.audio_pt).then(|| self.audio_clock_rate())
    }
}

/// RTP clock rate declared by an audio codec name (`opus/<rate>/<channels>`).
///
/// Any positive declared rate wins; a name without a rate falls back to
/// the 48000 Hz Opus RTP clock.
fn declared_opus_clock_rate(name: &str) -> u32 {
    name.split('/')
        .nth(1)
        .and_then(|rate| rate.trim().parse::<u32>().ok())
        .filter(|rate| *rate > 0)
        .unwrap_or(48000)
}

/// Codec family of one signaling codec entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodecFamily {
    Audio,
    H264,
    OtherVideo,
    Unknown,
}

/// Classify a codec name from a signaling `codec` entry.
fn codec_family(name: &str) -> CodecFamily {
    let n = name.to_ascii_lowercase();
    if n.contains("opus")
        || n.contains("pcm")
        || n.starts_with("g7")
        || n.contains("aac")
        || n.contains("amr")
        || n.contains("isac")
        || n.contains("ilbc")
        || n.contains("speex")
        || n.contains("audio")
    {
        CodecFamily::Audio
    } else if n.starts_with("h264") || n.starts_with("avc") {
        CodecFamily::H264
    } else if n.starts_with("h265")
        || n.starts_with("hevc")
        || n.starts_with("vp8")
        || n.starts_with("vp9")
        || n.starts_with("av1")
        || n.contains("video")
    {
        CodecFamily::OtherVideo
    } else {
        CodecFamily::Unknown
    }
}

/// Decode a signaling field that carries JSON either directly or as a string.
fn json_value_or_string(v: &Value) -> Value {
    match v {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                serde_json::from_str(trimmed).unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        }
        other => other.clone(),
    }
}

/// Entry list of a `codec` field: an array, one entry object, or a JSON-encoded array.
fn codec_entry_list(v: &Value) -> Vec<Value> {
    match json_value_or_string(v) {
        Value::Array(items) => items,
        Value::Object(_) => vec![json_value_or_string(v)],
        _ => Vec::new(),
    }
}

/// `(name, payload)` of one codec entry, tolerating a numeric string payload.
fn codec_entry_name_pt(entry: &Value) -> Option<(String, u8)> {
    let name = entry
        .get("name")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if name.is_empty() {
        return None;
    }
    let pt = entry.get("payload").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    })?;
    Some((name, u8::try_from(pt).ok()?))
}

/// Parse the codec list a peer announced in an invite (416/`request`) or answer (402/`answer`).
///
/// `media` is usually [`event_media_params`] and `extend` the parsed
/// `extendData`; both may be `Value::Null`. Entries look like
/// `{name, payload, frmPtime, dynamicFptime}`. Every announced Opus payload
/// type is retained in `audio_pts` with its declared clock rate, mirroring
/// how every H.264 payload type is retained. The preferred Opus entry — the
/// first Opus entry whose name carries `16000`, because this client encodes
/// 16 kHz mono Opus, otherwise the first Opus entry — still drives
/// `audio_pt`, `audio_codec`, and `audio_clock_rate`; with no Opus entry the
/// first audio entry stays preferred so a non-Opus announcement keeps its
/// legacy unsupported dispatch. H.264 payload types become decodable video,
/// while every other announced video codec is kept as unsupported so the media
/// loop can log it once and drop it instead of feeding it to the H.264
/// decoder. Without any recognized entry the defaults (112/97) are returned
/// with `negotiated == false`.
pub fn parse_peer_codecs(media: &Value, extend: &Value) -> CallCodecs {
    let mut codecs = CallCodecs::default();
    let mut audio: Vec<(String, u8)> = Vec::new();
    let mut h264_pts: Vec<u8> = Vec::new();
    let mut video_names: Vec<String> = Vec::new();
    let mut unsupported_pts: Vec<u8> = Vec::new();
    let mut announced = false;

    {
        let mut ingest = |entry: &Value| {
            let Some((name, pt)) = codec_entry_name_pt(entry) else {
                return;
            };
            announced = true;
            match codec_family(&name) {
                CodecFamily::Audio => audio.push((name, pt)),
                CodecFamily::H264 => {
                    video_names.push(name);
                    if !h264_pts.contains(&pt) {
                        h264_pts.push(pt);
                    }
                }
                CodecFamily::OtherVideo => {
                    video_names.push(name);
                    if !unsupported_pts.contains(&pt) {
                        unsupported_pts.push(pt);
                    }
                }
                CodecFamily::Unknown => {}
            }
        };

        for src in [media, extend] {
            if let Some(list) = src.get("codec") {
                for entry in codec_entry_list(list) {
                    ingest(&entry);
                }
            }
            let ext = src
                .get("extendData")
                .map(json_value_or_string)
                .unwrap_or(Value::Null);
            if let Some(list) = ext.pointer("/video/codec") {
                for entry in codec_entry_list(list) {
                    ingest(&entry);
                }
            }
            if let Some(list) = src.pointer("/video/codec") {
                for entry in codec_entry_list(list) {
                    ingest(&entry);
                }
            }
        }
    }

    let is_opus = |name: &str| name.to_ascii_lowercase().contains("opus");
    if !audio.is_empty() {
        let mut retained: Vec<(u8, u32)> = Vec::new();
        for (name, pt) in &audio {
            if is_opus(name) && !retained.iter().any(|(existing, _)| existing == pt) {
                retained.push((*pt, declared_opus_clock_rate(name)));
            }
        }
        codecs.audio_pts = retained;
    }
    if let Some((name, pt)) = audio
        .iter()
        .find(|(n, _)| is_opus(n) && n.to_ascii_lowercase().contains("16000"))
        .or_else(|| audio.iter().find(|(n, _)| is_opus(n)))
        .or_else(|| audio.first())
    {
        codecs.audio_pt = *pt;
        codecs.audio_codec = name.clone();
    }
    if !video_names.is_empty() {
        codecs.video_codecs = video_names;
        codecs.video_pts = h264_pts;
        codecs.unsupported_video_pts = unsupported_pts;
    }
    codecs.negotiated = announced;
    codecs
}

/// Codec map for an extra group leg answered in `ans_media` (`event_media_params(data)`).
///
/// Mirrors the primary answer path, which assigns
/// `parse_peer_codecs(&ans_media, &Value::Null)`: an answer that announced any
/// codec entry (`negotiated == true`) wins verbatim, even when it differs from
/// the primary leg's map. Only an answer carrying no recognized codec entry
/// falls back to `primary_codecs`, which the caller logs. Returns the resolved
/// map and whether that primary fallback was used.
fn extra_leg_codecs_from_answer(
    ans_media: &Value,
    primary_codecs: &CallCodecs,
) -> (CallCodecs, bool) {
    let parsed = parse_peer_codecs(ans_media, &Value::Null);
    if parsed.negotiated {
        (parsed, false)
    } else {
        (primary_codecs.clone(), true)
    }
}

/// Extract `voip` control events from a decrypted `getControllFromPolling` payload (`_processCtrlMessages`).
pub fn extract_voip_controls(data_node: &Value) -> Vec<Value> {
    let mut voip_events = Vec::new();
    let Some(controls) = data_node.get("controls").and_then(Value::as_array) else {
        return voip_events;
    };
    for item in controls {
        let Some(mut content) = item.get("content").cloned() else {
            continue;
        };
        let act_type = content
            .get("act_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        if act_type != "voip" {
            continue;
        }
        if let Some(data_str) = content.get("data").and_then(Value::as_str) {
            let trimmed = data_str.trim();
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    if let Some(obj) = content.as_object_mut() {
                        obj.insert("data".into(), parsed);
                    }
                }
            }
        }
        voip_events.push(content);
    }
    voip_events
}

/// Freshness window for replayed VoIP invites, in milliseconds.
///
/// Mirrors the `lp_control` initial-cursor rule: events older than this are
/// historical replay and must not ring or answer a call again.
pub const VOIP_INVITE_FRESH_MS: i64 = 45_000;

/// True when a VoIP control event is fresh enough to act on.
///
/// Only `request`/`group_request` invites are age-checked (other controls are
/// matched against the active call id by the engine). A missing or zero `ts`
/// counts as stale, seconds are widened to milliseconds, and the window is
/// [`VOIP_INVITE_FRESH_MS`].
pub fn voip_invite_is_fresh(ev: &Value, now_ms: i64) -> bool {
    let act = ev.get("act").and_then(Value::as_str).unwrap_or("");
    if !matches!(act, "request" | "group_request") {
        return true;
    }
    let ev_ts = ev
        .get("data")
        .and_then(|d| d.get("ts"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0);
    let ev_ms = if ev_ts > 0 && ev_ts < 10_000_000_000 {
        ev_ts * 1000
    } else {
        ev_ts
    };
    ev_ms > 0 && now_ms.saturating_sub(ev_ms) <= VOIP_INVITE_FRESH_MS
}

/// Outcome of filtering a WebSocket VoIP control event for replay freshness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsVoipFreshness {
    /// Invite has a present timestamp inside the freshness window.
    Fresh,
    /// Invite has no timestamp; passed through so the engine stays tolerant.
    MissingTs,
    /// Invite has a present timestamp older than the window; drop it.
    Stale,
}

/// Classify a WS VoIP control event for replay freshness.
///
/// Unlike the `lp_control` initial-cursor filter, an invite without a `ts` is
/// passed through to the engine; only a present, stale timestamp is dropped.
pub fn classify_ws_voip_control(ev: &Value, now_ms: i64) -> WsVoipFreshness {
    let act = ev.get("act").and_then(Value::as_str).unwrap_or("");
    if !matches!(act, "request" | "group_request") {
        return WsVoipFreshness::Fresh;
    }
    let ev_ts = ev
        .get("data")
        .and_then(|d| d.get("ts"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .unwrap_or(0);
    if ev_ts <= 0 {
        return WsVoipFreshness::MissingTs;
    }
    if voip_invite_is_fresh(ev, now_ms) {
        WsVoipFreshness::Fresh
    } else {
        WsVoipFreshness::Stale
    }
}

/// Decoded control events returned by a single `lp_control` long-poll cycle.
#[derive(Debug, Default)]
pub struct PolledControlEvents {
    pub voip: Vec<Value>,
    pub mute: Vec<crate::chat::MuteControlEvent>,
    pub typing: Vec<crate::chat::TypingEvent>,
    pub seen: Vec<crate::chat::SeenEvent>,
    pub sync: Vec<crate::chat::SyncControlEventV2>,
    pub archived_chat: Vec<crate::chat::ArchivedChatControlEvent>,
    pub archived_chat_status: Vec<crate::chat::ArchivedChatStatusEvent>,
    /// True on an initial-cursor poll when historical `my_settings` events contained
    /// `archived_chat_status`, signalling the worker to run an authoritative GET instead of
    /// applying historical replay values directly.
    pub archived_status_needs_resync: bool,
    /// True on an initial-cursor poll when historical `mute` events were present, signalling the
    /// worker to fetch the authoritative `/api/social/profile/getmute` snapshot instead of
    /// applying stale replay events directly.
    pub mute_needs_resync: bool,
}

/// Decode a single `lp_control` response payload into structured control events.
///
/// On an initial-cursor poll (`"1"` or `"0"`), historical `archived_chat` events are preserved
/// only to drive version-guarded authoritative list reconciliation, while `archived_chat_status`
/// updates are converted into [`PolledControlEvents::archived_status_needs_resync`] so stale
/// cursor-`1` replay values cannot overwrite current account settings.
pub fn decode_polled_control_events(
    data_node: &Value,
    is_initial_cursor: bool,
    now_sec: i64,
) -> PolledControlEvents {
    let mute = crate::chat::extract_mute_controls(data_node, now_sec);
    let (typing, seen) = crate::chat::extract_typing_and_seen_controls(data_node);
    let archived_chat = crate::chat::extract_archived_chat_controls(data_node);
    let archived_chat_status = crate::chat::extract_archived_chat_status_controls(data_node);
    if is_initial_cursor {
        let now_ms = now_sec.saturating_mul(1000);
        let fresh_invites: Vec<Value> = extract_voip_controls(data_node)
            .into_iter()
            .filter(|ev| {
                let act = ev.get("act").and_then(Value::as_str).unwrap_or("");
                matches!(act, "request" | "group_request")
                    && voip_invite_is_fresh(ev, now_ms)
            })
            .collect();
        return PolledControlEvents {
            voip: fresh_invites,
            mute: Vec::new(),
            typing,
            seen,
            sync: Vec::new(),
            archived_chat,
            archived_chat_status: Vec::new(),
            archived_status_needs_resync: !archived_chat_status.is_empty(),
            mute_needs_resync: crate::chat::has_mute_control_items(data_node),
        };
    }
    let sync = crate::chat::extract_sync_control_events_v2(data_node);
    let voip = extract_voip_controls(data_node);
    PolledControlEvents {
        voip,
        mute,
        typing,
        seen,
        sync,
        archived_chat,
        archived_chat_status,
        archived_status_needs_resync: false,
        mute_needs_resync: false,
    }
}

/// Poll `lp_control` (`getControllFromPolling`, cmd `99101`) once and return all decoded
/// control events including `archived_chat` and `my_settings` updates.
///
/// # Errors
/// Returns an error when not signed in or when the HTTP request fails.
pub async fn poll_control_events_full(
    s: &Session,
    state: &mut CtrlPollState,
) -> Result<PolledControlEvents> {
    if s.login.is_none() {
        bail!("chưa đăng nhập");
    }
    let is_initial_cursor = state.last_action_id == "1" || state.last_action_id == "0";
    let host = if s.domains.lp_control.is_empty() {
        "https://p4-ctl-chat.zaloapp.com"
    } else {
        &s.domains.lp_control
    };
    let ts = crate::login::unix_now();
    let url = format!(
        "{}/?{}&params={}&ts={ts}",
        host.trim_end_matches('/'),
        s.common_params(),
        state.encode_params()
    );
    let resp = s.get(&url).await?;
    let decrypted = s.maybe_decrypt(resp, s.session_key_bytes()).await;
    let mut data_node = decrypted.get("data").unwrap_or(&decrypted);
    if let Some(inner) = data_node.get("data").filter(|v| v.is_object()) {
        data_node = inner;
    }
    state.update_from_response(data_node);
    crate::chat::dispatch_file_done_controls(data_node);
    let decode_now = crate::login::unix_now();
    let events = decode_polled_control_events(data_node, is_initial_cursor, decode_now);
    if !is_initial_cursor && !events.voip.is_empty() {
        trace_line(
            "CTRL",
            format!(
                "n={} lastActionId={} raw={}",
                events.voip.len(),
                state.last_action_id,
                data_node
            ),
        );
    }
    Ok(events)
}

/// Poll `lp_control` (`getControllFromPolling`, cmd `99101`) once and return incoming VoIP
/// control events, real-time conversation mute/unmute events, typing indicators, seen events,
/// and mobile sync control events (`transfer_msg` / `syncmsgmb` / `transfer_sync2`).
pub async fn poll_control_events(
    s: &Session,
    state: &mut CtrlPollState,
) -> Result<(
    Vec<Value>,
    Vec<crate::chat::MuteControlEvent>,
    Vec<crate::chat::TypingEvent>,
    Vec<crate::chat::SeenEvent>,
    Vec<crate::chat::MobileSyncControlEvent>,
)> {
    let batch = poll_control_events_full(s, state).await?;
    Ok((
        batch.voip,
        batch.mute,
        batch.typing,
        batch.seen,
        batch
            .sync
            .into_iter()
            .filter_map(crate::chat::SyncControlEventV2::into_legacy)
            .collect(),
    ))
}

/// Poll `lp_control` (`getControllFromPolling`, cmd `99101`) once and return any incoming VoIP control events.
pub async fn poll_voip_controls(s: &Session, state: &mut CtrlPollState) -> Result<Vec<Value>> {
    let (voip, _, _, _, _) = poll_control_events(s, state).await?;
    Ok(voip)
}

// Pure-Rust In-App VoIP Signaling & ZRTP Relay Engine (Zero external `ZaloCall.exe` process)

struct GroupMemberLeg {
    call_id: i64,
    partner_id: String,
    is_connected: bool,
    from_uid_u32: u32,
    partner_uid_u32: u32,
    sess_id: String,
    rtp_ip: String,
    rtcp_ip: String,
    extend_data: String,
    /// Inbound codec map this leg's peer announced in its own answer; the
    /// default map stands in until that answer has been parsed.
    codecs: CallCodecs,
    relay_token: u32,
    relay_token_cell: Arc<std::sync::atomic::AtomicU32>,
    server_tokens: BTreeMap<String, u32>,
    udp_rtp_sock: Option<Arc<tokio::net::UdpSocket>>,
    udp_rtcp_sock: Option<Arc<tokio::net::UdpSocket>>,
    keepalive_abort: Option<tokio::sync::watch::Sender<bool>>,
    media: Option<crate::media::MediaHandle>,
    /// Media slot this leg runs as, shared with its keepalive task so inbox tags
    /// follow the leg when the successful dials are ranked or a leg is promoted.
    slot_cell: Arc<AtomicU16>,
}

impl Drop for GroupMemberLeg {
    fn drop(&mut self) {
        if let Some(tx) = self.keepalive_abort.take() {
            let _ = tx.send(true);
        }
    }
}

struct PureRustCallState {
    call_id: i64,
    thread_id: String,
    partner_id: String,
    partner_name: String,
    is_video: bool,
    cam_enabled: bool,
    is_group: bool,
    is_caller: bool,
    is_connected: bool,
    started_at: std::time::Instant,
    sess_id: String,
    rtp_ip: String,
    rtcp_ip: String,
    extend_data: String,
    /// Inbound codec map announced by the peer for this leg.
    codecs: CallCodecs,
    from_uid_u32: u32,
    partner_uid_u32: u32,
    relay_token: u32,
    /// Shared with the media slot; updated when ZRTP returns a token after media start.
    relay_token_cell: Arc<std::sync::atomic::AtomicU32>,
    /// Media slot this primary leg runs as, shared with its keepalive task.
    slot_cell: Arc<AtomicU16>,
    group_id_u32: u32,
    group_host_call: String,
    group_partners_str: String,
    /// Server-reported member cap for this group call (0 = not reported yet).
    group_max_users: u64,
    group_pending_uids: Vec<u32>,
    group_active_uids: Vec<u32>,
    server_tokens: BTreeMap<String, u32>,
    udp_rtp_sock: Option<Arc<tokio::net::UdpSocket>>,
    udp_rtcp_sock: Option<Arc<tokio::net::UdpSocket>>,
    keepalive_abort: Option<tokio::sync::watch::Sender<bool>>,
    /// Legacy loopback slot, never populated: a media-start failure tears
    /// the call down instead of falling back to a network-less pass-through.
    audio: Option<crate::audio::AudioHandle>,
    /// Phase 2 media session (Opus/RTP over UDP). None until connected.
    media: Option<crate::media::MediaHandle>,
    /// Additional concurrent member legs for multi-member group calls.
    extra_legs: Vec<GroupMemberLeg>,
    /// Invite gốc (media/data) để probe UDP + answer SAU khi user bấm Nghe.
    /// Passive ringing: invite tới chỉ hiện chuông, không gửi 407/probe,
    /// tránh chiếm relay khiến mobile không vào được call.
    invite_payload: Value,
    /// Đã gửi 407 ringing lên server chưa (chỉ gửi khi user bấm Nghe).
    ringing_sent: bool,
    /// Peer camera state learned from `onoff_camera` / `group_broadcast`.
    peer_cam_enabled: bool,
    /// An upgrade-to-video prompt for this call is outstanding.
    video_upgrade_pending: bool,
    /// Outbound hold state plus the requested microphone state it gates.
    hold_gate: HoldMicGate,
    /// Someone is sharing their screen in this call (local or peer).
    screen_sharing: bool,
    /// The local user is the active screen sharer.
    screen_sharing_self: bool,
    /// Sharer identity from the wire (`shareScreenId`); empty when idle.
    screen_sharer_uid: String,
    /// Camera state captured when the local share started, restored on stop.
    cam_before_screen_share: Option<bool>,
    /// Whether the call request offered the share button (`showShareScreenBtn`).
    show_share_screen_btn: bool,
}

impl PureRustCallState {
    fn swap_with_extra_leg(&mut self, idx: usize) {
        if idx >= self.extra_legs.len() {
            return;
        }
        let leg = &mut self.extra_legs[idx];
        std::mem::swap(&mut self.call_id, &mut leg.call_id);
        std::mem::swap(&mut self.partner_id, &mut leg.partner_id);
        std::mem::swap(&mut self.is_connected, &mut leg.is_connected);
        std::mem::swap(&mut self.from_uid_u32, &mut leg.from_uid_u32);
        std::mem::swap(&mut self.partner_uid_u32, &mut leg.partner_uid_u32);
        std::mem::swap(&mut self.sess_id, &mut leg.sess_id);
        std::mem::swap(&mut self.rtp_ip, &mut leg.rtp_ip);
        std::mem::swap(&mut self.rtcp_ip, &mut leg.rtcp_ip);
        std::mem::swap(&mut self.extend_data, &mut leg.extend_data);
        std::mem::swap(&mut self.codecs, &mut leg.codecs);
        std::mem::swap(&mut self.relay_token, &mut leg.relay_token);
        std::mem::swap(&mut self.relay_token_cell, &mut leg.relay_token_cell);
        std::mem::swap(&mut self.slot_cell, &mut leg.slot_cell);
        std::mem::swap(&mut self.server_tokens, &mut leg.server_tokens);
        std::mem::swap(&mut self.udp_rtp_sock, &mut leg.udp_rtp_sock);
        std::mem::swap(&mut self.udp_rtcp_sock, &mut leg.udp_rtcp_sock);
        std::mem::swap(&mut self.keepalive_abort, &mut leg.keepalive_abort);
        std::mem::swap(&mut self.media, &mut leg.media);
    }
}

impl Drop for PureRustCallState {
    fn drop(&mut self) {
        if let Some(tx) = self.keepalive_abort.take() {
            let _ = tx.send(true);
        }
    }
}

/// Owns one outgoing-dial reservation until the dial task that took it ends.
///
/// Dropping the guard releases the reservation, so every dial exit path
/// (installed, refused before install, or unwound by a panic) frees it.
struct DialReservationGuard {
    reserved: Arc<AtomicBool>,
}

impl DialReservationGuard {
    fn new(reserved: Arc<AtomicBool>) -> Self {
        Self { reserved }
    }
}

impl Drop for DialReservationGuard {
    fn drop(&mut self) {
        self.reserved.store(false, Ordering::Release);
    }
}

/// Return true only when an active call already has a connected relay endpoint and RTP socket,
/// preventing `SetMediaState` from spawning `MediaHandle` with empty addresses and `None` sockets.
fn can_upgrade_call_media(st: &PureRustCallState) -> bool {
    st.is_connected && !st.rtp_ip.trim().is_empty() && st.udp_rtp_sock.is_some()
}

/// Convert a decimal 64-bit Zalo user ID string to the lower 32-bit `u32` ID used in ZRTP UDP headers (`std::stoull` cast to `uint32_t`).
pub fn uid_str_to_u32(uid: &str) -> u32 {
    uid.trim().parse::<u64>().unwrap_or(0) as u32
}

/// Find a numeric field by key in a signaling payload whose JSON objects are
/// nested inside JSON-encoded strings (`data`, `extendData`), up to `depth`
/// levels deep. Returns the first match.
fn find_json_u64(value: &Value, key: &str, depth: u8) -> Option<u64> {
    if depth > 4 {
        return None;
    }
    match value {
        Value::Object(map) => map
            .get(key)
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            })
            .or_else(|| map.values().find_map(|v| find_json_u64(v, key, depth + 1))),
        Value::Array(items) => items.iter().find_map(|v| find_json_u64(v, key, depth + 1)),
        Value::String(text) => {
            let trimmed = text.trim_start();
            if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
                return None;
            }
            serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|v| find_json_u64(&v, key, depth + 1))
        }
        _ => None,
    }
}

/// Build the binary 21-byte common ZRTP UDP request header (`0x00892F43` in `ZaloCall.exe`).
fn write_zrtp_common_header(
    buf: &mut Vec<u8>,
    payload_type: u8,
    seq_or_ts: u32,
    ssrc_or_seq: u32,
    from_id: u32,
    call_or_magic: u32,
    cmd: u16,
    sub_cmd: u8,
) {
    buf.push(0x01); // [esi+0x04] magic = 1
    buf.push(payload_type); // [esi+0x05] 0x7E for InitZRTP, 0x01 for Ping/Echo/End
    buf.extend_from_slice(&seq_or_ts.to_le_bytes()); // [esi+0x08]
    buf.extend_from_slice(&ssrc_or_seq.to_le_bytes()); // [esi+0x0C]
    buf.extend_from_slice(&from_id.to_le_bytes()); // [esi+0x10]
    buf.extend_from_slice(&call_or_magic.to_le_bytes()); // [esi+0x14]
    buf.extend_from_slice(&cmd.to_le_bytes()); // [esi+0x18]
    buf.push(sub_cmd); // [esi+0x1A]
}

/// Build `_sendRequestInitZRTPToServer` UDP packet (`0x0089419C` -> `0x008931D9` in `ZaloCall.exe`).
/// - `is_caller == true`  -> `cmd = 11 = 0x000B` (`0x008941BB: xor al, 1; add ax, 0x0B`)
/// - `is_caller == false` -> `cmd = 12 = 0x000C`
/// - `sub_cmd`: `2` for `protocol = 3` (requests `"public_ip|public_port"` in reply), `1` otherwise.
/// - Body order (`0x008931D9..0x008931EF`): `[esi+0x34] = call_id` FIRST, `[esi+0x38] = partner_uid` SECOND,
///   followed by `u16 LE` length + `sess_id`.
pub fn build_zrtp_init_packet(
    is_caller: bool,
    from_uid: u32,
    partner_uid: u32,
    call_id: u32,
    sub_cmd: u8,
    sess_id: &str,
) -> Vec<u8> {
    let cmd: u16 = if is_caller { 0x000B } else { 0x000C };
    let sess_bytes = sess_id.as_bytes();
    let mut buf = Vec::with_capacity(21 + 10 + sess_bytes.len());
    write_zrtp_common_header(&mut buf, 0x7E, 0, 0, from_uid, 0, cmd, sub_cmd);
    buf.extend_from_slice(&call_id.to_le_bytes()); // [esi+0x34] = callId
    buf.extend_from_slice(&partner_uid.to_le_bytes()); // [esi+0x38] = partnerId
    buf.extend_from_slice(&(sess_bytes.len() as u16).to_le_bytes()); // write_str_u16_le (0x00892D42)
    buf.extend_from_slice(sess_bytes);
    buf
}

/// Build `GroupCallController::_sendRequestInitZRTPToServer` UDP packet (`0x008940FF` -> `0x008931D9` in `ZaloCall.exe`).
/// - `cmd = 0x000B`, `sub_cmd = 4`
/// - `payload = [callId: u32 LE][groupId: u32 LE][u16_len][sessId][0x0004: u16 LE][0x00, 0x03, 0x01, 0x01]`
pub fn build_zrtp_group_init_packet(
    from_uid: u32,
    call_id: u32,
    group_id: u32,
    _sub_cmd: u8,
    sess_id: &str,
) -> Vec<u8> {
    let sess_bytes = sess_id.as_bytes();
    let extra = [0x00u8, 0x03, 0x01, 0x01];
    let mut buf = Vec::with_capacity(21 + 10 + sess_bytes.len() + 6);
    write_zrtp_common_header(&mut buf, 0x7E, 0, 0, from_uid, 0, 0x000B, 4);
    buf.extend_from_slice(&call_id.to_le_bytes());
    buf.extend_from_slice(&group_id.to_le_bytes());
    buf.extend_from_slice(&(sess_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(sess_bytes);
    buf.extend_from_slice(&(extra.len() as u16).to_le_bytes());
    buf.extend_from_slice(&extra);
    buf
}

/// Alternate Group InitZRTP variant (`0x00893142`: `cmd = 0x000C, sub_cmd = 6`, `[callId: u32 LE][0, 3, 0][sessId][extra]`).
pub fn build_zrtp_group_init_packet_v6(from_uid: u32, call_id: u32, sess_id: &str) -> Vec<u8> {
    let sess_bytes = sess_id.as_bytes();
    let extra = [0x00u8, 0x03, 0x01, 0x01];
    let mut buf = Vec::with_capacity(21 + 9 + sess_bytes.len() + 6);
    write_zrtp_common_header(&mut buf, 0x7E, 0, 0, from_uid, 0, 0x000C, 6);
    buf.extend_from_slice(&call_id.to_le_bytes());
    buf.extend_from_slice(&[0x00, 0x03, 0x00]);
    buf.extend_from_slice(&(sess_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(sess_bytes);
    buf.extend_from_slice(&(extra.len() as u16).to_le_bytes());
    buf.extend_from_slice(&extra);
    buf
}

/// Build `GroupCallController::_handlePingTimer` UDP packet (`0x0092647D` -> `0x008942B1` -> `0x008931D9` in `ZaloCall.exe`).
/// - `cmd = 0x0033`, `sub_cmd = 1`, `token` at header `[0x14]` (`[esi+0x14]`)
/// - `payload = [callId: u32 LE][groupId: u32 LE][u16_len][sessId][0x0003: u16 LE][0x00, 0x03, 0x01]`
pub fn build_zrtp_group_ping_packet(
    from_uid: u32,
    token: u32,
    call_id: u32,
    group_id: u32,
    sess_id: &str,
) -> Vec<u8> {
    let sess_bytes = sess_id.as_bytes();
    let extra = [0x00u8, 0x03, 0x01];
    let mut buf = Vec::with_capacity(21 + 10 + sess_bytes.len() + 5);
    write_zrtp_common_header(&mut buf, 0x7E, 0, 0, from_uid, token, 0x0033, 0x01);
    buf.extend_from_slice(&call_id.to_le_bytes());
    buf.extend_from_slice(&group_id.to_le_bytes());
    buf.extend_from_slice(&(sess_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(sess_bytes);
    buf.extend_from_slice(&(extra.len() as u16).to_le_bytes());
    buf.extend_from_slice(&extra);
    buf
}

/// Build `GroupCallController::requestStartReceiveVideo` UDP packet (`0x0092EB2E` -> `0x00893F37` in `ZaloCall.exe`).
/// - `cmd = 0x0020`, `sub_cmd = 0x0D`, `pkt_type = 0x01`
/// - `payload = [u16_len][count: u8]([partner_uid: u32 LE][quality_id: u8 = 0])*`
///   (`quality_id = 0` is base spatial layer `S=0`, which every mobile/PC sender encodes;
///   requesting `quality_id = 2` gets dropped by the SFU when the sender only transmits `S=0`.)
pub fn build_zrtp_group_subscribe_video_packet(
    from_uid: u32,
    token: u32,
    seq: u32,
    partner_uids: &[u32],
) -> Vec<u8> {
    let count = partner_uids.len().min(32);
    let body_len = 1 + count * 5;
    let mut buf = Vec::with_capacity(21 + 2 + body_len);
    write_zrtp_common_header(&mut buf, 0x01, 0, seq, from_uid, token, 0x0020, 0x0D);
    buf.extend_from_slice(&(body_len as u16).to_le_bytes());
    buf.push(count as u8);
    for &uid in partner_uids.iter().take(count) {
        buf.extend_from_slice(&uid.to_le_bytes());
        buf.push(0); // quality_id = 0 (base spatial layer S=0, guaranteed present on all senders)
    }
    buf
}

/// Build `GroupCallController` video encoder spatial-layer announcement (`0x0092E8FB` -> `0x00893ED5` in `ZaloCall.exe`).
/// - `cmd = 0x0020`, `sub_cmd = 0x0C`, `pkt_type = 0x01`
pub fn build_zrtp_group_video_layers_packet(from_uid: u32, token: u32, seq: u32) -> Vec<u8> {
    // Announce 3 spatial layers (`quality_id = 3 * s + 0` -> `0, 3, 6`, matching `0x0092B62A` and
    // `0x00A91735` in `ZaloCall.exe`) so remote clients' `getPreferredQualityId` (`0x0092B4D6`)
    // always resolves to a valid qualityId regardless of tile mode (1=low, 2=medium, 3=high).
    let layers: [(u8, u32, u16, u16); 3] =
        [(0, 120, 160, 120), (3, 300, 320, 240), (6, 600, 640, 480)];
    let body_len = 1 + layers.len() * 9;
    let mut buf = Vec::with_capacity(21 + 2 + body_len);
    write_zrtp_common_header(&mut buf, 0x01, 0, seq, from_uid, token, 0x0020, 0x0C);
    buf.extend_from_slice(&(body_len as u16).to_le_bytes());
    buf.push(layers.len() as u8);
    for (qid, br, w, h) in layers {
        buf.push(qid);
        buf.extend_from_slice(&br.to_le_bytes());
        buf.extend_from_slice(&w.to_le_bytes());
        buf.extend_from_slice(&h.to_le_bytes());
    }
    buf
}

/// Build `_sendRequestZRTPPing` UDP packet (`0x00894388` -> `0x00893126` in `ZaloCall.exe`).
/// - `cmd = 0x0002`, `sub_cmd = 1`
pub fn build_zrtp_ping_packet(from_uid: u32, call_id: u32, sess_id: &str) -> Vec<u8> {
    let sess_bytes = sess_id.as_bytes();
    let mut buf = Vec::with_capacity(21 + 2 + sess_bytes.len());
    write_zrtp_common_header(&mut buf, 0x01, 0, 0, from_uid, call_id, 0x0002, 0x01);
    buf.extend_from_slice(&(sess_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(sess_bytes);
    buf
}

/// Build `_sendEchoRequestToServers` UDP packet (`0x00894003` -> `0x008930C5` in `ZaloCall.exe`).
/// - `cmd = 0x0005`, `sub_cmd = 0`, magic `fromId = 0x003E9765`, `callId = 0x012F833C`.
pub fn build_zrtp_echo_packet(seq: u32, ts_str: &str) -> Vec<u8> {
    let ts_bytes = ts_str.as_bytes();
    let mut buf = Vec::with_capacity(21 + 2 + ts_bytes.len());
    write_zrtp_common_header(&mut buf, 0x01, 0, seq, 0x003E9765, 0x012F833C, 0x0005, 0x00);
    buf.extend_from_slice(&(ts_bytes.len() as u16).to_le_bytes());
    buf.extend_from_slice(ts_bytes);
    buf
}

/// Build `_sendRequestZRTPEndCall` UDP packet (`0x0089409A` -> `0x00893142` in `ZaloCall.exe`).
/// - `cmd = 0x0020`, `sub_cmd = 0x09`, `sessId` prefixed by `u32 LE` length (`write_str_u32_le`).
pub fn build_zrtp_end_packet(from_uid: u32, call_id: u32, sess_id: &str) -> Vec<u8> {
    let sess_bytes = sess_id.as_bytes();
    let mut buf = Vec::with_capacity(21 + 4 + sess_bytes.len());
    write_zrtp_common_header(&mut buf, 0x01, 0, 0, from_uid, call_id, 0x0020, 0x09);
    buf.extend_from_slice(&(sess_bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(sess_bytes);
    buf
}

/// Build `GroupCallController::_sendRequestZRTPEndCall` UDP packet (`0x009263CE` -> `0x00894063` in `ZaloCall.exe`).
/// - `cmd = 0x0003`, `sub_cmd = 1`, `pkt_type = 0x7E`, `payload = [callId: u32 LE]`
pub fn build_zrtp_group_end_packet(from_uid: u32, token: u32, call_id: u32) -> Vec<u8> {
    let mut buf = Vec::with_capacity(25);
    write_zrtp_common_header(&mut buf, 0x7E, 0, 0, from_uid, token, 0x0003, 0x01);
    buf.extend_from_slice(&call_id.to_le_bytes());
    buf
}

/// Collect all candidate `(rtp_addr, rtcp_addr)` IPv4 relay server pairs from a `401` or `request` payload.
fn collect_relay_servers(payload: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(arr) = payload
        .get("servers")
        .or_else(|| payload.pointer("/callSetting/servers"))
        .and_then(Value::as_array)
    {
        for srv in arr {
            let rtp = srv
                .get("rtpaddr")
                .or_else(|| srv.get("rtp"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let rtcp = srv
                .get("rtcpaddr")
                .or_else(|| srv.get("rtcp"))
                .and_then(Value::as_str)
                .unwrap_or(&rtp)
                .trim()
                .to_string();
            if !rtp.is_empty() && !out.iter().any(|(r, _)| r == &rtp) {
                out.push((rtp, rtcp));
            }
        }
    }
    if let Some(ext_str) = payload.get("extendData").and_then(Value::as_str) {
        if let Ok(ext_json) = serde_json::from_str::<Value>(ext_str.trim()) {
            if let Some(arr) = ext_json.get("serverAddr").and_then(Value::as_array) {
                for srv in arr {
                    let rtp = srv
                        .get("rtp")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let rtcp = srv
                        .get("rtcp")
                        .and_then(Value::as_str)
                        .unwrap_or(&rtp)
                        .trim()
                        .to_string();
                    if !rtp.is_empty() && !out.iter().any(|(r, _)| r == &rtp) {
                        out.push((rtp, rtcp));
                    }
                }
            }
        }
    }
    let top_rtp = payload
        .get("rtpIP")
        .or_else(|| payload.get("rtpAddress"))
        .or_else(|| payload.get("rtpSerIp"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let top_rtcp = payload
        .get("rtcpIP")
        .or_else(|| payload.get("rtcpAddress"))
        .and_then(Value::as_str)
        .unwrap_or(&top_rtp)
        .trim()
        .to_string();
    if !top_rtp.is_empty() && !out.iter().any(|(r, _)| r == &top_rtp) {
        out.push((top_rtp, top_rtcp));
    }
    out
}

/// Resolve relay server address strings to the deduplicated socket
/// addresses a reply for this call may legitimately arrive from.
///
/// `collect_relay_servers` returns `"ip:port"` strings (IPv4 relay pairs);
/// `send_to` resolves those same strings per packet, so resolving once at
/// probe time yields the exact source set the kernel will accept replies
/// from. RTCP replies are sourced from the RTCP addresses, everything else
/// from the RTP addresses.
async fn resolve_relay_server_addrs(
    servers: &[(String, String)],
    use_rtcp: bool,
) -> Vec<std::net::SocketAddr> {
    let mut out: Vec<std::net::SocketAddr> = Vec::new();
    for (rtp_addr, rtcp_addr) in servers {
        let addr = if use_rtcp { rtcp_addr } else { rtp_addr };
        if let Ok(iter) = tokio::net::lookup_host(addr.as_str()).await {
            for resolved in iter {
                if !out.contains(&resolved) {
                    out.push(resolved);
                }
            }
        }
    }
    out
}

/// Whether the call id echoed in a ZRTP Init reply is this call's id.
///
/// The reply framing carries the call id at bytes `25..29` (see
/// `parse_zrtp_init_response`); a reply naming any other call is not
/// evidence that this call's relay registered us.
pub fn zrtp_ret_call_matches(ret_call_id: u32, expected_call_id: u32) -> bool {
    ret_call_id == expected_call_id
}

/// Whether a ZRTP Init reply may be adopted: the sender is a relay server
/// collected for this call and the echoed call id is this call's id.
pub fn zrtp_reply_accepted(
    peer: std::net::SocketAddr,
    expected_sources: &[std::net::SocketAddr],
    ret_call_id: u32,
    expected_call_id: u32,
) -> bool {
    crate::media::relay_peer_matches(expected_sources, peer)
        && zrtp_ret_call_matches(ret_call_id, expected_call_id)
}

/// Results gathered during the pre-call UDP Echo (`cmd=5`) and ZRTP Init (`cmd=12`/`11`) handshake.
#[derive(Debug, Clone, Default)]
pub struct ZrtpProbeResult {
    pub local_port: u16,
    /// Public `(ip, port)` observed by the relay server in its `InitZRTP` (`0x7E`, `cmd=12`/`11`) reply.
    pub public_p2p: Option<(String, u16)>,
    /// Per-relay `(recv_count, avg_rtt_ms)` keyed by RTP `"ip:port"`.
    pub echo_stats: BTreeMap<String, (i64, i64)>,
    /// Relay RTP `"ip:port"` that first answered `InitZRTP` with `res == 0`.
    pub selected_rtp: Option<String>,
    /// Token returned by the relay server in `InitZRTP`.
    pub token: u32,
    /// Shared with the media slot so a token learned after media start takes effect.
    pub relay_token_cell: Arc<std::sync::atomic::AtomicU32>,
    /// Per-relay token map (`"ip:port" -> token`) so the caller can switch to `rtpSerIp` on `answer`.
    pub server_tokens: BTreeMap<String, u32>,
}

/// Parse a relay server's UDP response to `InitZRTP` (`0x008934FA` -> `0x00893810` in `ZaloCall.exe`).
///
/// Layout after the 21-byte common header when `buf[0] == 0x02` (or `0x01`), `buf[1] in [0x7E, 0x7F]`,
/// `cmd in [0x000B, 0x000C]`:
/// - `21..25`: `res: i32 LE` (`0` = success, `-106` = invalid call/role)
/// - if `res == 0` and `buf.len() >= 33`:
///   - `25..29`: `call_id: u32 LE` (`[esi+0x34]`)
///   - `29..33`: `token: u32 LE` (`[esi+0x14]`)
///   - `33..35` (when `sub_cmd == 2`): `addr_len: u16 LE`
///   - `35..35+addr_len`: UTF-8 `"public_ip|public_port"` (or `"public_ip:public_port"`)
pub fn parse_zrtp_init_response(buf: &[u8]) -> Option<(i32, u32, u32, Option<(String, u16)>)> {
    if buf.len() < 25 || !matches!(buf[0], 0x01 | 0x02) || !matches!(buf[1], 0x7E | 0x7F) {
        return None;
    }
    let cmd = u16::from_le_bytes([buf[18], buf[19]]);
    if !matches!(cmd, 0x000B | 0x000C) {
        return None;
    }
    let res = i32::from_le_bytes([buf[21], buf[22], buf[23], buf[24]]);
    if res != 0 || buf.len() < 33 {
        return Some((res, 0, 0, None));
    }
    let ret_call_id = u32::from_le_bytes([buf[25], buf[26], buf[27], buf[28]]);
    let token = u32::from_le_bytes([buf[29], buf[30], buf[31], buf[32]]);
    let public_p2p = if buf.len() >= 35 {
        let addr_len = u16::from_le_bytes([buf[33], buf[34]]) as usize;
        if addr_len > 0 && buf.len() >= 35 + addr_len {
            let raw = std::str::from_utf8(&buf[35..35 + addr_len])
                .unwrap_or("")
                .trim();
            raw.rsplit_once('|')
                .or_else(|| raw.rsplit_once(':'))
                .and_then(|(ip, p)| {
                    p.trim()
                        .parse::<u16>()
                        .ok()
                        .map(|port| (ip.trim().to_string(), port))
                })
        } else {
            None
        }
    } else {
        None
    };
    Some((res, ret_call_id, token, public_p2p))
}

/// Route a probe/keepalive datagram to the inbox owned by its media leg.
///
/// A tagged entry is drained only by the media loop of the cell's slot; `None`
/// keeps the legacy untagged inbox, which the primary slot (0) drains. The
/// source `peer` is retained on the entry so the media loop can re-check it
/// against the relay peers its leg expects before consuming the datagram.
fn push_inbox_pkt(leg_slot: Option<&Arc<AtomicU16>>, peer: std::net::SocketAddr, pkt: &[u8]) {
    match leg_slot {
        Some(cell) => crate::media::push_rtcp_inbox_for_slot_cell_peer(cell, peer, pkt),
        None => crate::media::push_rtcp_inbox_peer(peer, pkt),
    }
}

/// Rank successful dials onto media slots: the first success is the primary leg (0), the
/// rest are extra legs (`idx + 1`). Inbox tags resolve through these cells, so a failed
/// earlier candidate never leaves a leg tagged for another loop's slot.
fn assign_leg_slots(cells: &[&Arc<AtomicU16>]) {
    for (slot, cell) in cells.iter().enumerate() {
        cell.store(slot as u16, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Re-establish the slot invariant after a promotion or removal: the primary leg owns
/// slot 0 and extra legs own 1..n-1 in list order.
///
/// The unassigned sentinel is written first so no two legs are ever assigned the same
/// live slot. A media loop whose cell holds the sentinel pauses ingress and resumes
/// only after adopting the real slot, so a datagram queued before the renumber is
/// drained by the leg the cell names afterwards, never by the previous occupant.
fn renumber_slot_cells(primary: &Arc<AtomicU16>, extras: &[&Arc<AtomicU16>]) {
    primary.store(u16::MAX, std::sync::atomic::Ordering::Relaxed);
    for cell in extras {
        cell.store(u16::MAX, std::sync::atomic::Ordering::Relaxed);
    }
    for (idx, cell) in extras.iter().enumerate() {
        cell.store((idx + 1) as u16, std::sync::atomic::Ordering::Relaxed);
    }
    primary.store(0, std::sync::atomic::Ordering::Relaxed);
}

/// [`renumber_slot_cells`] over a call state's primary cell and extra legs.
fn renumber_leg_slots(primary: &Arc<AtomicU16>, extras: &[GroupMemberLeg]) {
    let cells: Vec<&Arc<AtomicU16>> = extras.iter().map(|leg| &leg.slot_cell).collect();
    renumber_slot_cells(primary, &cells);
}

/// Bind RTP & RTCP UDP sockets, run the Echo (`cmd=5`) + ZRTP Init (`cmd=12`/`11`) handshake
/// against the relay servers, collect public P2P & RTT measurements, and spawn the keepalive loop.
///
/// `leg_slot` is the cell naming the media slot that owns these sockets (0 for the
/// primary leg, `idx + 1` for extra group legs); datagrams forwarded to the media
/// inbox are tagged with its value at drain time so group legs never drain each
/// other's media. `None` is for callers with no leg context (single-leg probes).
#[allow(clippy::too_many_arguments)]
pub async fn start_zrtp_udp_relay_session_with_probe(
    payload: &Value,
    from_uid: u32,
    partner_uid: u32,
    call_id: u32,
    is_caller: bool,
    sess_id: &str,
    group_id: Option<u32>,
    leg_slot: Option<Arc<AtomicU16>>,
) -> (
    Option<Arc<tokio::net::UdpSocket>>,
    Option<Arc<tokio::net::UdpSocket>>,
    Option<tokio::sync::watch::Sender<bool>>,
    ZrtpProbeResult,
) {
    let mut probe = ZrtpProbeResult {
        local_port: 60020,
        ..Default::default()
    };
    let rtp_sock = match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => Arc::new(s),
        Err(_) => return (None, None, None, probe),
    };
    let rtcp_sock = match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => Arc::new(s),
        Err(_) => rtp_sock.clone(),
    };
    let local_port = rtp_sock.local_addr().map(|a| a.port()).unwrap_or(60020);
    probe.local_port = local_port;

    let servers = collect_relay_servers(payload);
    let expected_rtp_sources = resolve_relay_server_addrs(&servers, false).await;
    let expected_rtcp_sources = resolve_relay_server_addrs(&servers, true).await;
    // `protocol == 3` uses `sub_cmd = 2` (`0x008DAF8C`), which instructs the relay server
    // to include `"public_ip|public_port"` in its `0x02 0x7E` response.
    let sub_cmd: u8 = 2;

    let group_to_ids: Vec<u32> = payload
        .get("toId")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                        .map(|n| n as u32)
                })
                .filter(|&uid| uid != 0 && uid != from_uid)
                .collect()
        })
        .unwrap_or_default();

    let pkt_init = match group_id {
        Some(gid) => build_zrtp_group_init_packet(from_uid, call_id, gid, sub_cmd, sess_id),
        None => build_zrtp_init_packet(is_caller, from_uid, partner_uid, call_id, sub_cmd, sess_id),
    };
    let pkt_init_v6 = group_id.map(|_| build_zrtp_group_init_packet_v6(from_uid, call_id, sess_id));
    let ts_now = crate::login::unix_now().to_string();

    let t_start = std::time::Instant::now();
    let mut echo_seq: u32 = 1;
    // Send 14 echo probes per server (matching `settings.checkPkgRec = 14`) across 2 quick bursts,
    // plus the RTP InitZRTP packet.
    for _ in 0..2 {
        for (rtp_addr, _rtcp_addr) in &servers {
            let _ = rtp_sock.send_to(&pkt_init, rtp_addr.as_str()).await;
            if let Some(ref p6) = pkt_init_v6 {
                let _ = rtp_sock.send_to(p6, rtp_addr.as_str()).await;
            }
            for _ in 0..7 {
                let pkt_echo = build_zrtp_echo_packet(echo_seq, &ts_now);
                echo_seq = echo_seq.wrapping_add(1);
                let _ = rtp_sock.send_to(&pkt_echo, rtp_addr.as_str()).await;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let mut recv_buf = [0u8; 1500];
    let mut rtcp_buf = [0u8; 1500];
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(280);
    let mut server_tokens: BTreeMap<String, u32> = BTreeMap::new();
    let mut init_acked = false;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            res = rtp_sock.recv_from(&mut recv_buf) => {
                let Ok((n, peer)) = res else { continue; };
                if !crate::media::relay_peer_matches(&expected_rtp_sources, peer) {
                    continue;
                }
                let peer_str = peer.to_string();
                if n >= 21
                    && recv_buf[0] == 0x01
                    && recv_buf[1] == 0x01
                    && u16::from_le_bytes([recv_buf[18], recv_buf[19]]) == 0x0005
                {
                    let rtt_ms = (t_start.elapsed().as_millis() as i64).max(1);
                    let entry = probe.echo_stats.entry(peer_str).or_insert((0, rtt_ms));
                    entry.0 += 1;
                    entry.1 = (entry.1 + rtt_ms) / 2;
                } else if let Some((code, ret_call, token, pub_addr)) = parse_zrtp_init_response(&recv_buf[..n]) {
                    trace_line(
                        "ZRTP",
                        format!("RTP init resp from {peer_str}: res={code} call={ret_call} token={token} pub={pub_addr:?}"),
                    );
                    if code == 0
                        && zrtp_reply_accepted(peer, &expected_rtp_sources, ret_call, call_id)
                    {
                        server_tokens.insert(peer_str.clone(), token);
                        if probe.selected_rtp.is_none() {
                            probe.selected_rtp = Some(peer_str.clone());
                            probe.token = token;
                            probe
                                .relay_token_cell
                                .store(token, std::sync::atomic::Ordering::Relaxed);
                        }
                        if probe.public_p2p.is_none() && pub_addr.is_some() {
                            probe.public_p2p = pub_addr.clone();
                        }
                        init_acked = true;
                        if let Some(gid) = group_id {
                            let pkt_gp =
                                build_zrtp_group_ping_packet(from_uid, token, call_id, gid, sess_id);
                            let _ = rtp_sock.send_to(&pkt_gp, peer_str.as_str()).await;
                            let pkt_lay = build_zrtp_group_video_layers_packet(from_uid, token, 1);
                            let _ = rtp_sock.send_to(&pkt_lay, peer_str.as_str()).await;
                            if !group_to_ids.is_empty() {
                                let pkt_sub = build_zrtp_group_subscribe_video_packet(
                                    from_uid,
                                    token,
                                    2,
                                    &group_to_ids,
                                );
                                let _ = rtp_sock.send_to(&pkt_sub, peer_str.as_str()).await;
                            }
                        } else {
                            let pkt_ping = build_zrtp_ping_packet(from_uid, token, sess_id);
                            let _ = rtp_sock.send_to(&pkt_ping, peer_str.as_str()).await;
                        }
                    }
                } else {
                    push_inbox_pkt(leg_slot.as_ref(), peer, &recv_buf[..n]);
                }
            }
            res = rtcp_sock.recv_from(&mut rtcp_buf) => {
                let Ok((n, peer)) = res else { continue; };
                if !crate::media::relay_peer_matches(&expected_rtcp_sources, peer) {
                    continue;
                }
                let peer_str = peer.to_string();
                if let Some((code, ret_call, token, pub_addr)) = parse_zrtp_init_response(&rtcp_buf[..n]) {
                    trace_line(
                        "ZRTP",
                        format!("RTCP init resp from {peer_str}: res={code} call={ret_call} token={token} pub={pub_addr:?}"),
                    );
                    if code == 0
                        && zrtp_reply_accepted(peer, &expected_rtcp_sources, ret_call, call_id)
                    {
                        server_tokens.entry(peer_str.clone()).or_insert(token);
                        if probe.token == 0 {
                            probe.token = token;
                            probe
                                .relay_token_cell
                                .store(token, std::sync::atomic::Ordering::Relaxed);
                        }
                        if probe.selected_rtp.is_none() {
                            probe.selected_rtp = servers
                                .iter()
                                .find(|(_, rtcp)| rtcp == &peer_str)
                                .map(|(rtp, _)| rtp.clone());
                        }
                        if probe.public_p2p.is_none() && pub_addr.is_some() {
                            probe.public_p2p = pub_addr.clone();
                        }
                        init_acked = true;
                        // Only send ping from rtcp_sock when rtcp_addr differs from rtp_addr so a single-port
                        // relay does not overwrite the RTP socket's source port mapping with rtcp_sock's port.
                        if servers.iter().any(|(r, c)| c == &peer_str && r != c) {
                            let pkt_ping = if let Some(gid) = group_id {
                                build_zrtp_group_ping_packet(from_uid, token, call_id, gid, sess_id)
                            } else {
                                build_zrtp_ping_packet(from_uid, token, sess_id)
                            };
                            let _ = rtcp_sock.send_to(&pkt_ping, peer_str.as_str()).await;
                        }
                    }
                } else {
                    push_inbox_pkt(leg_slot.as_ref(), peer, &rtcp_buf[..n]);
                }
            }
        }
        if init_acked {
            break;
        }
    }
    probe.server_tokens = server_tokens.clone();

    let (abort_tx, mut abort_rx) = tokio::sync::watch::channel(false);
    let rtp_loop = rtp_sock.clone();
    let rtcp_loop = rtcp_sock.clone();
    let sess_owned = sess_id.to_string();
    let active_token = probe.token;
    let token_cell = probe.relay_token_cell.clone();
    let leg_slot_loop = leg_slot.clone();
    let expected_rtp_loop = expected_rtp_sources.clone();
    let expected_rtcp_loop = expected_rtcp_sources.clone();

    tokio::spawn(async move {
        let mut seq: u32 = echo_seq;
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(400));
        let mut buf_rtp = [0u8; 1500];
        let mut buf_rtcp = [0u8; 1500];
        let mut cur_token = active_token;
        let mut logged_relay_tokens: std::collections::HashSet<u32> =
            std::collections::HashSet::new();
        loop {
            tokio::select! {
                changed = abort_rx.changed() => {
                    if changed.is_err() || *abort_rx.borrow() {
                        let pkt_end = if group_id.is_some() {
                            build_zrtp_group_end_packet(from_uid, cur_token, call_id)
                        } else {
                            build_zrtp_end_packet(from_uid, call_id, &sess_owned)
                        };
                        for (rtp_addr, _rtcp_addr) in &servers {
                            let _ = rtp_loop.send_to(&pkt_end, rtp_addr.as_str()).await;
                        }
                        break;
                    }
                }
                _ = interval.tick() => {
                    let pkt_e = build_zrtp_echo_packet(seq, &crate::login::unix_now().to_string());
                    seq = seq.wrapping_add(1);
                    if cur_token == 0 {
                        let pkt_init_retry = match group_id {
                            Some(gid) => build_zrtp_group_init_packet(
                                from_uid,
                                call_id,
                                gid,
                                sub_cmd,
                                &sess_owned,
                            ),
                            None => build_zrtp_init_packet(
                                is_caller,
                                from_uid,
                                partner_uid,
                                call_id,
                                sub_cmd,
                                &sess_owned,
                            ),
                        };
                        for (rtp_addr, _rtcp_addr) in &servers {
                            let _ = rtp_loop.send_to(&pkt_init_retry, rtp_addr.as_str()).await;
                            if group_id.is_some() {
                                let p6 = build_zrtp_group_init_packet_v6(
                                    from_uid,
                                    call_id,
                                    &sess_owned,
                                );
                                let _ = rtp_loop.send_to(&p6, rtp_addr.as_str()).await;
                            }
                            let _ = rtp_loop.send_to(&pkt_e, rtp_addr.as_str()).await;
                        }
                    } else {
                        for (rtp_addr, _rtcp_addr) in &servers {
                            let tok =
                                server_tokens.get(rtp_addr).copied().unwrap_or(cur_token);
                            if let Some(gid) = group_id {
                                let pkt_gp = build_zrtp_group_ping_packet(
                                    from_uid,
                                    tok,
                                    call_id,
                                    gid,
                                    &sess_owned,
                                );
                                let _ = rtp_loop.send_to(&pkt_gp, rtp_addr.as_str()).await;
                                if !group_to_ids.is_empty() {
                                    let pkt_sub = build_zrtp_group_subscribe_video_packet(
                                        from_uid,
                                        tok,
                                        seq,
                                        &group_to_ids,
                                    );
                                    let _ = rtp_loop.send_to(&pkt_sub, rtp_addr.as_str()).await;
                                }
                            } else {
                                let pkt_p = build_zrtp_ping_packet(from_uid, tok, &sess_owned);
                                let _ = rtp_loop.send_to(&pkt_p, rtp_addr.as_str()).await;
                            }
                        }
                    }
                }
                Ok((n, peer)) = rtp_loop.recv_from(&mut buf_rtp) => {
                    if crate::media::relay_peer_matches(&expected_rtp_loop, peer) {
                        if let Some((code, ret_call, token, pub_addr)) =
                            parse_zrtp_init_response(&buf_rtp[..n])
                        {
                            if code == 0
                                && zrtp_reply_accepted(peer, &expected_rtp_loop, ret_call, call_id)
                            {
                                server_tokens.entry(peer.to_string()).or_insert(token);
                                if cur_token == 0 {
                                    cur_token = token;
                                    token_cell.store(token, std::sync::atomic::Ordering::Relaxed);
                                }
                                trace_line("ZRTP", format!("late RTP init ack from {peer}: token={token} pub={pub_addr:?}"));
                            }
                        } else {
                            note_relay_token(cur_token, &buf_rtp[..n], &mut logged_relay_tokens);
                            push_inbox_pkt(leg_slot_loop.as_ref(), peer, &buf_rtp[..n]);
                        }
                    }
                }
                Ok((n, peer)) = rtcp_loop.recv_from(&mut buf_rtcp) => {
                    if crate::media::relay_peer_matches(&expected_rtcp_loop, peer) {
                        if let Some((code, ret_call, token, pub_addr)) =
                            parse_zrtp_init_response(&buf_rtcp[..n])
                        {
                            if code == 0
                                && zrtp_reply_accepted(peer, &expected_rtcp_loop, ret_call, call_id)
                            {
                                server_tokens.entry(peer.to_string()).or_insert(token);
                                if cur_token == 0 {
                                    cur_token = token;
                                    token_cell.store(token, std::sync::atomic::Ordering::Relaxed);
                                    trace_line("ZRTP", format!("late RTCP init ack from {peer}: token={token} pub={pub_addr:?}"));
                                }
                            }
                        } else {
                            note_relay_token(cur_token, &buf_rtcp[..n], &mut logged_relay_tokens);
                            push_inbox_pkt(leg_slot_loop.as_ref(), peer, &buf_rtcp[..n]);
                        }
                    }
                }
            }
        }
    });

    (Some(rtp_sock), Some(rtcp_sock), Some(abort_tx), probe)
}

/// Bind RTP & RTCP UDP sockets, send the ZRTP Init (`cmd=12` / `cmd=11`), Echo (`cmd=5`), and Ping (`cmd=2`)
/// registration burst to all relay servers, and spawn the 400ms UDP keepalive loop.
pub async fn start_zrtp_udp_relay_session(
    payload: &Value,
    from_uid: u32,
    partner_uid: u32,
    call_id: u32,
    is_caller: bool,
    sess_id: &str,
) -> (
    Option<Arc<tokio::net::UdpSocket>>,
    Option<Arc<tokio::net::UdpSocket>>,
    Option<tokio::sync::watch::Sender<bool>>,
    u16,
) {
    let (rtp, rtcp, abort, probe) = start_zrtp_udp_relay_session_with_probe(
        payload,
        from_uid,
        partner_uid,
        call_id,
        is_caller,
        sess_id,
        None,
        None,
    )
    .await;
    (rtp, rtcp, abort, probe.local_port)
}

/// Detect local IPv4 address and allocate an ephemeral UDP port for `extendData.p2p`.
fn detect_local_p2p_endpoint(override_port: Option<u16>) -> (String, u16) {
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        let port =
            override_port.unwrap_or_else(|| sock.local_addr().map(|a| a.port()).unwrap_or(60020));
        if sock.connect("8.8.8.8:80").is_ok() {
            if let Ok(local) = sock.local_addr() {
                return (local.ip().to_string(), port);
            }
        }
        return ("127.0.0.1".to_string(), port);
    }
    ("127.0.0.1".to_string(), override_port.unwrap_or(60020))
}

/// Construct the exact `codec` and `extendData` JSON strings expected by `/api/voicecall/request` (`416`)
/// and `/api/voicecall/answer` (`402`) from a `/api/voicecall/requestcall` (`401`) server response.
pub fn build_pure_rust_invite_fields(
    resp_401: &Value,
    is_video: bool,
) -> (String, String, String, String, String) {
    build_pure_rust_invite_fields_with_port(resp_401, is_video, None)
}

/// Official PC `imei` = `uuid_v4()` + `"-"` + `md5(userAgent)` → 69 chars. The desktop sends
/// exactly that (`2820ea6b-8652-403d-b2dd-7fc95213b59f-1e181a64c8e8c99ddc7c7de8cd35931b`), and the
/// voicecall backend reacts to the shape: a 24-hex homegrown value gets a degraded invite
/// (`params.status=5`, `extendData` stripped).
pub fn official_imei() -> String {
    let hex = crate::param_cipher::random_hex(32);
    let variant = ['8', '9', 'a', 'b'][(hex.as_bytes()[16] as usize) % 4];
    let uuid = format!(
        "{}-{}-4{}-{}{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        variant,
        &hex[17..20],
        &hex[20..32]
    );
    let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
              Zalo/26.10.11 Chrome/122.0.6261.95 Electron/29.1.5 Safari/537.36";
    format!("{uuid}-{}", crate::crypto::md5_hex(ua))
}

/// `session` for a voice call: 115 random bytes rendered as 154 url-safe base64 chars, which is
/// exactly the shape the official PC client mints for itself (captured sessions are 154 chars).
/// The client owns this value — it is sent in **both** `requestcall` (401) and `request` (416),
/// and the server hands it to the callee as `params.sessId` so the callee can echo it in
/// `answer` (402).
pub fn generate_call_session() -> String {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let hex = crate::param_cipher::random_hex(230);
    let bytes = hex.as_bytes();
    let mut raw = Vec::with_capacity(114);
    let mut i = 0;
    while i + 1 < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16).unwrap_or(0) as u8;
        let lo = (bytes[i + 1] as char).to_digit(16).unwrap_or(0) as u8;
        raw.push((hi << 4) | lo);
        i += 2;
    }
    URL_SAFE_NO_PAD.encode(raw)
}

pub fn build_pure_rust_invite_fields_with_port(
    resp_401: &Value,
    is_video: bool,
    local_udp_port: Option<u16>,
) -> (String, String, String, String, String) {
    build_pure_rust_invite_fields_with_probe(resp_401, is_video, local_udp_port, None)
}

pub fn build_pure_rust_invite_fields_with_probe(
    resp_401: &Value,
    is_video: bool,
    local_udp_port: Option<u16>,
    probe: Option<&ZrtpProbeResult>,
) -> (String, String, String, String, String) {
    let first_srv = resp_401
        .get("servers")
        .or_else(|| resp_401.pointer("/callSetting/servers"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first());

    let selected_rtp = probe
        .and_then(|p| p.selected_rtp.as_deref())
        .filter(|s| !s.is_empty());
    let selected_srv = selected_rtp.and_then(|sel| {
        resp_401
            .get("servers")
            .or_else(|| resp_401.pointer("/callSetting/servers"))
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find(|s| {
                    s.get("rtpaddr")
                        .or_else(|| s.get("rtp"))
                        .and_then(Value::as_str)
                        == Some(sel)
                })
            })
    });
    let chosen_srv = selected_srv.or(first_srv);

    let rtp_ip = chosen_srv
        .and_then(|s| s.get("rtpaddr").or_else(|| s.get("rtp")))
        .and_then(Value::as_str)
        .or(selected_rtp)
        .or_else(|| {
            resp_401
                .get("rtpIP")
                .or_else(|| resp_401.get("rtpSerIp"))
                .or_else(|| resp_401.get("rtpAddress"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string();

    let rtcp_ip = chosen_srv
        .and_then(|s| s.get("rtcpaddr").or_else(|| s.get("rtcp")))
        .and_then(Value::as_str)
        .or_else(|| {
            resp_401
                .get("rtcpIP")
                .or_else(|| resp_401.get("rtcpAddress"))
                .or_else(|| resp_401.get("rtpSerIp"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(&rtp_ip)
        .to_string();

    let rtp_v6 = first_srv
        .and_then(|s| s.get("rtpIPv6"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let rtcp_v6 = first_srv
        .and_then(|s| s.get("rtcpIPv6"))
        .and_then(Value::as_str)
        .unwrap_or(rtp_v6);

    let sess_id = resp_401
        .get("sessId")
        .or_else(|| resp_401.get("session"))
        .or_else(|| resp_401.pointer("/callSetting/session"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            resp_401
                .pointer("/callSetting/session")
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_string();

    let port_hint = local_udp_port.or_else(|| probe.map(|p| p.local_port));
    let (local_ip, local_port) = detect_local_p2p_endpoint(port_hint);

    let mut p2p_entries = vec![json!({
        "ip": local_ip,
        "port": local_port,
        "type": 0
    })];
    if let Some((pub_ip, pub_port)) = probe.and_then(|p| p.public_p2p.as_ref()) {
        if !pub_ip.is_empty() && pub_ip != &local_ip {
            p2p_entries.push(json!({
                "ip": pub_ip,
                "port": *pub_port,
                "type": 1
            }));
        }
    }

    let server_result: Vec<Value> = resp_401
        .get("servers")
        .or_else(|| resp_401.pointer("/callSetting/servers"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|srv| {
                    let rtp_str = srv.get("rtpaddr").and_then(Value::as_str).unwrap_or("");
                    let (recv, rtt) = match probe {
                        Some(p) => p.echo_stats.get(rtp_str).copied().unwrap_or((14, 25)),
                        None => (0, 0),
                    };
                    json!({
                        "recv": recv,
                        "rtcp": srv.get("rtcpaddr").cloned().unwrap_or(json!("")),
                        "rtcpIPv6": srv.get("rtcpIPv6").cloned().unwrap_or(json!("")),
                        "rtp": srv.get("rtpaddr").cloned().unwrap_or(json!("")),
                        "rtpIPv6": srv.get("rtpIPv6").cloned().unwrap_or(json!("")),
                        "rtt": rtt,
                        "spTcp": 1,
                        "tpType": srv.get("tpType").cloned().unwrap_or(json!(0)),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let server_addr: Vec<Value> = resp_401
        .get("servers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|srv| {
                    json!({
                        "rtcp": srv.get("rtcpaddr").cloned().unwrap_or(json!("")),
                        "rtcpIPv6": srv.get("rtcpIPv6").cloned().unwrap_or(json!("")),
                        "rtp": srv.get("rtpaddr").cloned().unwrap_or(json!("")),
                        "rtpIPv6": srv.get("rtpIPv6").cloned().unwrap_or(json!("")),
                        "tpType": srv.get("tpType").cloned().unwrap_or(json!(0)),
                    })
                })
                .collect()
        })
        .unwrap_or_else(|| {
            vec![json!({
                "rtcp": rtcp_ip,
                "rtcpIPv6": rtcp_v6,
                "rtp": rtp_ip,
                "rtpIPv6": rtp_v6,
                "tpType": 0
            })]
        });

    let num_servers = if probe.is_some() {
        server_result.len()
    } else {
        0
    };

    let extend_obj = json!({
        "callType": if is_video { 1 } else { 0 },
        "fecTP": 0,
        "gccAudio": 1,
        "gccEarlyCall": 0,
        "gccMode": 1,
        "gccSVLR": 1,
        "maxFT": 60,
        "negoVidQual": 1,
        "newZrtc": 1,
        "numServers": num_servers,
        "p2p": p2p_entries,
        "packetMode": 2,
        "platform": 2,
        "sP2P": 0,
        "serverAddr": server_addr,
        "serverResult": server_result,
        "spTcp": 1,
        "srtcp": 0,
        "srtpMode": 0,
        "supportCallBusy": 1,
        "supportHevcDecode": 0,
        "tpType": 0,
        "video": {
            "codec": [
                {
                    "name": "h264",
                    "payload": 97
                }
            ]
        }
    });

    let codec_str =
        "[{\"dynamicFptime\":0,\"frmPtime\":20,\"name\":\"opus/16000/1\",\"payload\":112}]\n"
            .to_string();
    let extend_str = format!("{extend_obj}\n");

    (rtp_ip, rtcp_ip, sess_id, codec_str, extend_str)
}

/// Build the callee-side `extendData` JSON string for `/api/voicecall/answer` (`402`),
/// matching `CallController::getExtendData` (`0x008e1644` in `ZaloCall.exe` when `!is_caller`).
pub fn build_callee_extend_data(
    rtp_ip: &str,
    rtcp_ip: &str,
    is_video: bool,
    local_udp_port: Option<u16>,
    probe: Option<&ZrtpProbeResult>,
) -> String {
    build_callee_extend_data_with_codecs(
        rtp_ip,
        rtcp_ip,
        is_video,
        local_udp_port,
        probe,
        &CallCodecs::default(),
    )
}

/// [`build_callee_extend_data`] with the peer's negotiated codec map.
///
/// `video.codec` echoes the peer's H.264 payload type and `negoVidQual: 1`
/// matches the phone's own answer capture. `supportHevcDecode` stays 0: this
/// client has no HEVC decoder, so advertising support would invite a stream it
/// must drop.
pub fn build_callee_extend_data_with_codecs(
    rtp_ip: &str,
    rtcp_ip: &str,
    is_video: bool,
    local_udp_port: Option<u16>,
    probe: Option<&ZrtpProbeResult>,
    codecs: &CallCodecs,
) -> String {
    let port_hint = local_udp_port.or_else(|| probe.map(|p| p.local_port));
    let (local_ip, local_port) = detect_local_p2p_endpoint(port_hint);
    let mut p2p_entries = vec![json!({
        "ip": local_ip,
        "port": local_port,
        "type": 0
    })];
    if let Some((pub_ip, pub_port)) = probe.and_then(|p| p.public_p2p.as_ref()) {
        if !pub_ip.is_empty() && pub_ip != &local_ip {
            p2p_entries.push(json!({
                "ip": pub_ip,
                "port": *pub_port,
                "type": 1
            }));
        }
    }
    let rtcp_val = if rtcp_ip.is_empty() { rtp_ip } else { rtcp_ip };
    let extend_obj = json!({
        "callType": if is_video { 1 } else { 0 },
        "fecTP": 0,
        "gccAudio": 1,
        "gccEarlyCall": 0,
        "gccMode": 1,
        "gccSVLR": 1,
        "maxFT": 60,
        "negoVidQual": 1,
        "newZrtc": 1,
        "numServers": 0,
        "p2p": p2p_entries,
        "packetMode": 2,
        "platform": 2,
        "sP2P": 0,
        "select2side": 1,
        "serverAddr": [
            {
                "rtcp": rtcp_val,
                "rtcpIPv6": "",
                "rtp": rtp_ip,
                "rtpIPv6": "",
                "tpType": 0
            }
        ],
        "spTcp": 1,
        "srtcp": 0,
        "srtpMode": 0,
        "supportCallBusy": 1,
        "supportHevcDecode": 0,
        "tpType": 0,
        "video": {
            "codec": [
                {
                    "name": "h264",
                    "payload": codecs.primary_video_pt()
                }
            ]
        }
    });
    format!("{extend_obj}\n")
}

/// Build one signaling `codec` entry (`{name,payload,frmPtime,dynamicFptime}`).
fn codec_entry(name: &str, payload: u8, frm_ptime: u32) -> Value {
    json!({
        "dynamicFptime": 0,
        "frmPtime": frm_ptime,
        "name": name,
        "payload": payload,
    })
}

/// Build the `codec` JSON string for `/api/voicecall/answer` (402).
///
/// The official PC client always answers with an Opus entry and an H.264
/// entry, extended by whatever the invite announced, so the peer can map both
/// of our streams to payload types it registered. Opus stays at 112 with
/// `opus/16000/1` even when the peer offered another Opus payload type,
/// because 16 kHz mono Opus at 112 is exactly what this client encodes and
/// sends; echoing a payload type we never transmit would make the peer wait
/// for a stream that never arrives. Inbound audio is the opposite direction
/// and is dispatched from the peer's own announced PT in [`CallCodecs`].
/// H.264 echoes the peer's announced payload type so our key/delta frames use
/// the PT its receiver already knows.
pub fn build_answer_codec_list(codecs: &CallCodecs) -> String {
    let entries = vec![
        codec_entry("opus/16000/1", 112, 20),
        codec_entry("h264", codecs.primary_video_pt(), 0),
    ];
    let mut out = serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string());
    out.push('\n');
    out
}

enum CallEngineCmd {
    MakeCall {
        partner_id: String,
        partner_name: String,
        is_video: bool,
        is_group: bool,
    },
    AnswerCall {
        accept: bool,
        cam_start_off: bool,
        /// Call id the GUI overlay is answering; empty skips verification.
        call_id: String,
    },
    SetMediaState {
        is_on_mic: bool,
        is_on_cam: bool,
    },
    SetHold {
        hold: bool,
    },
    SetScreenShare {
        sharing: bool,
        is_on_mic: bool,
    },
    InviteGroupMembers {
        user_ids: Vec<String>,
    },
    EndCall,
    ControlEvent(Value),
}

/// Marks a call id as answered/ended on another device or terminated locally.
///
/// The engine reads the set before dispatching a 402 so a desktop decline after
/// the peer already handled the call stays local instead of confusing the server,
/// and so replayed invites for a locally finished call stay suppressed. A zero
/// call id is never recorded.
fn mark_call_dismissed_by_peer(
    set: &std::sync::Mutex<std::collections::HashSet<i64>>,
    call_id: i64,
) {
    if call_id == 0 {
        return;
    }
    let mut g = set
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    g.insert(call_id);
}

/// True when another device already answered or ended `call_id`.
fn call_dismissed_by_peer(
    set: &std::sync::Mutex<std::collections::HashSet<i64>>,
    call_id: i64,
) -> bool {
    if call_id == 0 {
        return false;
    }
    set.lock()
        .map(|g| g.contains(&call_id))
        .unwrap_or(false)
}

/// How an incoming invite should interact with the installed call state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InviteDecision {
    /// No state, or the same call: create or refresh it.
    Keep,
    /// A different ringing call is installed: replace it after unlocking.
    ReplaceStale,
    /// A different answered/ringing-sent call is installed: ignore the invite.
    Ignore,
}

/// Decide what a new invite means for `existing` `(call_id, connected, ringing_sent)`.
///
/// While an outgoing dial owns its reservation (`dial_reserved`), a different
/// call's invite is ignored locally instead of replacing or creating state;
/// no wire response is sent for it.
fn decide_incoming_invite(
    existing: Option<(i64, bool, bool)>,
    call_id: i64,
    dial_reserved: bool,
) -> InviteDecision {
    match existing {
        None if dial_reserved => InviteDecision::Ignore,
        None => InviteDecision::Keep,
        Some((id, _, _)) if id == call_id => InviteDecision::Keep,
        Some((_, connected, ringing_sent)) => {
            if !connected && !ringing_sent {
                if dial_reserved {
                    InviteDecision::Ignore
                } else {
                    InviteDecision::ReplaceStale
                }
            } else {
                InviteDecision::Ignore
            }
        }
    }
}

/// What a media-start attempt means for the caller-visible call outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaConnectDecision {
    /// Media is running: the call may be shown as connected.
    Connect,
    /// Media never started: run the path's failure cleanup, never "connected".
    FailCleanup,
}

/// Map a `MediaHandle` start result onto the call outcome.
///
/// There is deliberately no loopback outcome: a mic-to-speaker pass-through
/// with no network leg must never be reported as a connected call.
fn media_connect_decision(start_ok: bool) -> MediaConnectDecision {
    if start_ok {
        MediaConnectDecision::Connect
    } else {
        MediaConnectDecision::FailCleanup
    }
}

/// Whether an answer must reserve the single callee probe for its call id.
///
/// A connected call answers through the video-upgrade route instead of a
/// fresh probe, so it never needs (and must never be blocked by) a reservation.
fn answer_probe_reservation_needed(is_caller: bool, ringing_sent: bool, is_connected: bool) -> bool {
    !is_caller && !ringing_sent && !is_connected
}

/// RAII reservation of the one callee-answer probe allowed per call id.
///
/// Holding the guard across the 407 send, the relay probe and the install
/// serialises concurrent answers for the same call: the first answer wins
/// and any later one returns before it can send a second 407, probe again
/// or overwrite the installed relay session (whose keepalive sender dropping
/// would send ZRTP End for the live call). Dropping the guard — on success
/// after install, or on any failure exit — releases the reservation so a
/// legitimate retry after failure cleanup can probe again.
struct AnswerProbeGuard {
    reserved: Arc<std::sync::Mutex<std::collections::HashSet<i64>>>,
    call_id: i64,
}

impl AnswerProbeGuard {
    /// Reserve `call_id` for one probe; `None` when a probe already owns it.
    ///
    /// A zero call id is the legacy unverified shape and always proceeds
    /// unreserved, mirroring [`call_dismissed_by_peer`].
    fn try_acquire(
        reserved: &Arc<std::sync::Mutex<std::collections::HashSet<i64>>>,
        call_id: i64,
    ) -> Option<Self> {
        if call_id != 0 {
            let mut set = reserved
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !set.insert(call_id) {
                return None;
            }
        }
        Some(Self {
            reserved: Arc::clone(reserved),
            call_id,
        })
    }
}

impl Drop for AnswerProbeGuard {
    fn drop(&mut self) {
        if self.call_id != 0 {
            let mut set = self
                .reserved
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            set.remove(&self.call_id);
        }
    }
}

/// True when an `AnswerCall` carrying `requested` may act on `active_call_id`.
///
/// An empty id, or `"0"` (the GUI stringifies an overlay whose call id is
/// unknown), keeps the legacy behaviour of acting on whatever is active; a
/// non-empty id must parse and equal the active call id.
fn answer_call_id_matches(requested: &str, active_call_id: Option<i64>) -> bool {
    let requested = requested.trim();
    if requested.is_empty() || requested == "0" {
        return true;
    }
    requested.parse::<i64>().ok() == active_call_id
}

/// True when an inbound end/cancel event must be ignored for the active call.
///
/// A zero `callId` is honoured only when the active state has no id installed;
/// it must not tear down a live ringing or connected call.
fn end_call_event_ignored(ev_call_id: i64, active_call_id: i64, connected: bool) -> bool {
    match (ev_call_id, active_call_id, connected) {
        (0, 0, _) => false,
        (0, _, _) => true,
        _ => false,
    }
}

/// Read a signaling integer that may be a JSON number or a decimal string.
fn signal_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|v| i64::try_from(v).ok())),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Camera on/off carried by an `onoff_camera` control event.
///
/// `ZaloCall.exe` reads `data.callId` and parses `data.params` for `reason` and
/// `type`; a live capture logged `type=1` for camera on and `type=0` for off.
fn onoff_camera_type(data: &Value) -> Option<i64> {
    data.get("type").and_then(signal_i64).or_else(|| {
        data.get("params")
            .map(json_value_or_string)
            .and_then(|p| p.get("type").and_then(signal_i64))
    })
}

/// Outbound screen-share status for starting a share (`12064`/`12044`).
///
/// ASSUMPTION, not proven wire behaviour: the official renderer is a
/// passthrough shim for these commands and the native status mapping is
/// unresolved (no direct callers of the native share functions were
/// found), so this value is inferred only from the inbound
/// `status == 1` on-semantics. Keep it isolated here until a native
/// capture pins the outbound transitions.
pub const SCREEN_SHARE_STATUS_START: i64 = 1;

/// Outbound screen-share status for stopping a share (`12064`/`12044`).
///
/// See [`SCREEN_SHARE_STATUS_START`] for the evidence caveat.
pub const SCREEN_SHARE_STATUS_STOP: i64 = 0;

/// Availability gate for outbound screen-share media.
///
/// `false` while no desktop capture exists: the deep-RE verdict left the
/// share payload type, SSRC, ports and status transitions unproven pending
/// a live capture, so starting a share would signal `12064`/`12044` and
/// turn the camera off while sending no desktop frames — the peer would
/// see the camera vanish and the local user would believe the screen is
/// shared. Flip to `true` only together with a capture implementation
/// backed by live-capture evidence; the engine start path (signalling plus
/// camera off/restore) then re-enables unchanged. Inbound peer-share
/// parsing and state are unaffected either way.
pub const SCREEN_SHARE_MEDIA_AVAILABLE: bool = false;

/// User-facing refusal shown when an outbound share start is gated off.
///
/// Shared by the engine toast and the call dock tooltip so both surfaces
/// word the unavailable state identically.
pub const SCREEN_SHARE_UNAVAILABLE_TEXT: &str = "Chia sẻ màn hình chưa khả dụng";

/// Whether an outbound screen-share command may proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScreenShareOutboundDecision {
    /// Run the command (signalling, camera transition, state update).
    Proceed,
    /// Refuse a start while no capture media exists; stops always proceed.
    RefuseUnavailable,
}

/// Decide an outbound screen-share command against the media gate.
///
/// A start (`sharing`) requires [`SCREEN_SHARE_MEDIA_AVAILABLE`]; a stop
/// always proceeds so stale self-share state can always be cleared.
fn screen_share_outbound_decision(
    sharing: bool,
    media_available: bool,
) -> ScreenShareOutboundDecision {
    if sharing && !media_available {
        ScreenShareOutboundDecision::RefuseUnavailable
    } else {
        ScreenShareOutboundDecision::Proceed
    }
}

/// Build the exact one-to-one screen-share payload (`12064`).
pub fn build_share_screen_12064_body(n: &Value) -> Value {
    json!({
        "uidTo": n.get("uidTo").cloned().unwrap_or(json!("")),
        "callId": n.get("callId").cloned().unwrap_or(json!(0)),
        "status": n.get("status").cloned().unwrap_or(json!(0)),
    })
}

/// Build the exact group screen-share payload (`12044`), mapping the native
/// `audioState`/`videoState` event fields to wire `audiostate`/`videostate`
/// and carrying `data` unchanged.
pub fn build_share_screen_12044_body(n: &Value) -> Value {
    json!({
        "userId": n.get("userId").cloned().unwrap_or(json!("")),
        "callId": n.get("callId").cloned().unwrap_or(json!(0)),
        "hostCall": n.get("hostCall").cloned().unwrap_or(json!("")),
        "status": n.get("status").cloned().unwrap_or(json!(0)),
        "audiostate": n.get("audioState").cloned().unwrap_or(json!(0)),
        "videostate": n.get("videoState").cloned().unwrap_or(json!(0)),
        "data": n.get("data").cloned().unwrap_or(json!("")),
    })
}

/// One parsed inbound screen-share state, gated by the active call id.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedScreenShare {
    sharing: bool,
    share_screen_id: String,
}

/// Read the call id carried by a screen-share event, checking `params` too.
fn screen_share_event_call_id(data: &Value, params: &Value) -> Option<i64> {
    data.get("callId")
        .and_then(signal_i64)
        .or_else(|| data.get("id").and_then(signal_i64))
        .or_else(|| params.get("callId").and_then(signal_i64))
        .or_else(|| params.get("id").and_then(signal_i64))
}

/// True when a screen-share event belongs to `active_call_id`.
///
/// A zero on either side is the wildcard the camera controls already use;
/// a present, different id is a different call and must be ignored.
fn screen_share_call_matches(event_call_id: Option<i64>, active_call_id: i64) -> bool {
    match event_call_id {
        Some(0) | None => true,
        Some(id) => active_call_id == 0 || id == active_call_id,
    }
}

/// Stringify a wire id that may arrive as a JSON number or string.
fn screen_share_id_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Parse a one-to-one `share_screen` event (`data.params` is JSON text).
///
/// `status == 1` turns sharing on and any other present status turns it
/// off; missing or malformed params yield `None` so the caller keeps the
/// previous state instead of clearing a live share on garbage.
fn parse_share_screen_1to1(data: &Value, active_call_id: i64) -> Option<ParsedScreenShare> {
    let params = data.get("params").map(json_value_or_string)?;
    if !screen_share_call_matches(screen_share_event_call_id(data, &params), active_call_id) {
        return None;
    }
    let status = params
        .get("status")
        .and_then(signal_i64)
        .or_else(|| data.get("status").and_then(signal_i64))?;
    Some(ParsedScreenShare {
        sharing: status == 1,
        share_screen_id: screen_share_id_string(params.get("shareScreenId")),
    })
}

/// Parse a group screen-share event, extracting `shareScreenId` and `status`
/// from `data.params` (object or JSON text).
fn parse_group_share_screen(data: &Value, active_call_id: i64) -> Option<ParsedScreenShare> {
    let params = data.get("params").map(json_value_or_string)?;
    if !screen_share_call_matches(screen_share_event_call_id(data, &params), active_call_id) {
        return None;
    }
    let status = params
        .get("status")
        .and_then(signal_i64)
        .or_else(|| data.get("status").and_then(signal_i64))?;
    Some(ParsedScreenShare {
        sharing: status == 1,
        share_screen_id: screen_share_id_string(params.get("shareScreenId")),
    })
}

/// Whether a call request/answer offered the share button.
///
/// `ZaloCall.exe` parses the server invite field `showShareScreenBtn`
/// (default `1` when absent) and stores `value == 1`, so exactly `1`
/// shows the button and any other present value hides it.
fn show_share_screen_btn_enabled(candidates: &[&Value]) -> bool {
    for candidate in candidates {
        if let Some(raw) = candidate.get("showShareScreenBtn") {
            return signal_i64(raw).map(|v| v == 1).unwrap_or(false);
        }
    }
    true
}

/// Camera state transition for a local screen-share start/stop.
///
/// Starting captures the current camera state and turns the camera off;
/// stopping restores the captured state (or keeps the current one when no
/// start was recorded). Returns `(cam_enabled, cam_before_screen_share)`.
fn apply_self_screen_share_transition(
    cam_enabled: bool,
    cam_before_screen_share: Option<bool>,
    start: bool,
) -> (bool, Option<bool>) {
    if start {
        (false, Some(cam_enabled))
    } else {
        (cam_before_screen_share.unwrap_or(cam_enabled), None)
    }
}

/// Classify an invite as video from its explicit call types before falling
/// back to the `video.enable` hints.
///
/// An audio invite still carries a `video.codec` block and `video.enable: 1`
/// (captured in `call_trace.log`), so those hints alone must not turn a voice
/// call into a video call.
fn invite_declares_video(
    call_type: Option<i64>,
    ext_call_type: Option<i64>,
    media_video_enable: bool,
    data_video_enable: bool,
) -> bool {
    if matches!(call_type, Some(3 | 6)) || ext_call_type == Some(1) {
        return true;
    }
    if matches!(call_type, Some(1 | 5)) || ext_call_type == Some(0) {
        return false;
    }
    media_video_enable || data_video_enable
}

/// True when a peer camera-on event should show the in-call upgrade prompt.
fn should_offer_video_upgrade(
    is_connected: bool,
    is_video: bool,
    pending: bool,
    peer_cam_enabled: bool,
) -> bool {
    is_connected && !is_video && !pending && peer_cam_enabled
}

/// One user-facing text for a rejected, busy or unanswered outgoing call.
pub(crate) const CALL_FAILURE_TEXT: &str = "Người nhận bận hoặc đã từ chối cuộc gọi";

/// User-facing text shown when an outgoing call is refused because another
/// call is already active in this client (official `STR_CALL_IN_ANOTHER_CALL`).
pub(crate) const CALL_IN_ANOTHER_CALL_TEXT: &str = "Bạn đang ở trong một cuộc gọi khác";

/// User-facing reason for a failed outgoing call `answer` status.
pub(crate) fn call_failure_reason(status: i64) -> &'static str {
    match status {
        5 => "Kết nối thoại bị gián đoạn",
        _ => CALL_FAILURE_TEXT,
    }
}

/// Rejection events in delivery order: the dialog first, then the terminal
/// state, so the GUI keeps the rejection readable instead of clearing it.
fn call_rejected_then_terminal(status: i64) -> [GuiEvent; 2] {
    let reason = call_failure_reason(status);
    [
        GuiEvent::CallRejected {
            code: status,
            reason: reason.into(),
        },
        GuiEvent::CallStateChanged("ended".into()),
    ]
}

/// What the relay keepalive learns from the token of one inbound media datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayTokenAction {
    /// No relay token on the wire, or it matches ours.
    Keep,
    /// We have no token yet: only log the observed one; never adopt it as ours.
    Observe(u32),
    /// The inbound token differs from ours: log it, keep the packet.
    Mismatch(u32),
}

/// Relay token carried by a 5-byte relay media header (`0x03`/`0x05`/`0x0D`/`0x0F` + `token: u32 LE`).
fn relay_header_token(pkt: &[u8]) -> Option<u32> {
    if pkt.len() < 5 {
        return None;
    }
    match pkt[0] {
        0x03 | 0x05 | 0x0D | 0x0F => Some(u32::from_le_bytes([pkt[1], pkt[2], pkt[3], pkt[4]])),
        _ => None,
    }
}

/// Decide the relay-token action for one inbound datagram.
///
/// A zero own token means the ZRTP registration reply had not arrived when
/// media started. A mismatch is never a reason to drop a packet, and the
/// inbound token is never adopted as ours (that would replay a stale token).
fn relay_token_decision(own: u32, inbound: Option<u32>) -> RelayTokenAction {
    match inbound {
        Some(token) if own == 0 => RelayTokenAction::Observe(token),
        Some(token) if token != own => RelayTokenAction::Mismatch(token),
        _ => RelayTokenAction::Keep,
    }
}

/// Log one inbound relay-token observation, at most once per token.
///
/// This never changes routing or the local token: the inbound header may be
/// the peer's token, while only a local ZRTP registration reply is authoritative.
fn note_relay_token(own: u32, pkt: &[u8], logged: &mut std::collections::HashSet<u32>) {
    match relay_token_decision(own, relay_header_token(pkt)) {
        RelayTokenAction::Keep => {}
        RelayTokenAction::Observe(token) => {
            if logged.insert(token) {
                crate::voip_log::line(
                    "CALL",
                    format!(
                        "inbound relay token observed while ours is unknown: rid={token} (packet kept)"
                    ),
                );
            }
        }
        RelayTokenAction::Mismatch(token) => {
            if logged.insert(token) {
                crate::voip_log::line(
                    "CALL",
                    format!("relay token mismatch own={own} inbound={token} (packet kept)"),
                );
            }
        }
    }
}

/// Outcome of attempting to queue an outgoing call with the call engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MakeCallOutcome {
    /// The dial was queued and owns the reservation until it installs or fails.
    Queued,
    /// Another outgoing dial already owns the reservation; nothing was queued.
    Busy,
    /// The engine channel is closed; nothing was queued and the reservation was released.
    Closed,
}

pub struct CallBridge {
    cmd_tx: mpsc::UnboundedSender<CallEngineCmd>,
    /// Reservation taken synchronously by the first queued dial so a second
    /// outgoing call is refused before the engine task gets a chance to run.
    dial_reserved: Arc<AtomicBool>,
}

impl CallBridge {
    /// Spawn the 100% Pure-Rust VoIP Call Engine (no external `ZaloCall.exe` process).
    pub fn spawn(
        session: Arc<Mutex<Session>>,
        gui_tx: crate::gui::GuiTx,
        egui_ctx: eframe::egui::Context,
    ) -> Self {
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<CallEngineCmd>();
        let active_call: Arc<Mutex<Option<PureRustCallState>>> = Arc::new(Mutex::new(None));
        let dial_reserved: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
        let dial_reserved_engine = dial_reserved.clone();
        let cmd_tx_inner = cmd_tx.clone();
        // Call đã dismiss vì thiết bị khác xử lý (nghe/từ chối/kết thúc):
        // decline sau đó chỉ đóng UI local, TUYỆT ĐỐI không gửi 402 lên server
        // (server đã chuyển call cho mobile, 402 lúc này gây -101 + chập chờn).
        let dismissed_by_peer: Arc<std::sync::Mutex<std::collections::HashSet<i64>>> =
            Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let answer_probe_reserved: Arc<std::sync::Mutex<std::collections::HashSet<i64>>> =
            Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));

        tokio::spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    CallEngineCmd::MakeCall {
                        partner_id,
                        partner_name,
                        is_video,
                        is_group,
                    } => {
                        // Outbound-dial lock: refuse everything but the three test accounts before
                        // any server contact, and surface it in the call overlay.
                        if let Err(e) =
                            ensure_call_target_allowed(&partner_id, &partner_name, is_group)
                        {
                            dial_reserved_engine.store(false, Ordering::Release);
                            let _ = gui_tx.send(GuiEvent::CallRejected {
                                code: -403,
                                reason: e.to_string(),
                            });
                            egui_ctx.request_repaint();
                            continue;
                        }
                        if active_call.lock().await.is_some() {
                            dial_reserved_engine.store(false, Ordering::Release);
                            trace_line(
                                "CALL_BUSY_REFUSE",
                                format!(
                                    "partner={partner_id} video={is_video} group={is_group}"
                                ),
                            );
                            let _ = gui_tx.send(GuiEvent::Toast(
                                CALL_IN_ANOTHER_CALL_TEXT.to_string(),
                            ));
                            egui_ctx.request_repaint();
                            continue;
                        }
                        if !is_group {
                            crate::media::clear_group_participants();
                        }

                        let s_snap = {
                            let mut s_lock = session.lock().await;
                            let needs_uid = s_lock
                                .login
                                .as_ref()
                                .map(|l| {
                                    l.uin.is_empty() || !l.uin.chars().all(|c| c.is_ascii_digit())
                                })
                                .unwrap_or(false);
                            if needs_uid {
                                if s_lock.sync_profile_me().await.is_some() {
                                    let _ = s_lock.save_to_file("session.json");
                                }
                            }
                            s_lock.clone()
                        };

                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_millis() as i64)
                            .unwrap_or(1_700_000_000_000);
                        let call_id = ((now_ms % 1_800_000_000) + 100_000_000) as i64;

                        let gui_tx_clone = gui_tx.clone();
                        let ctx_clone = egui_ctx.clone();
                        let active_clone = active_call.clone();
                        let dismissed_clone = dismissed_by_peer.clone();
                        let dial_reserved_inner = dial_reserved_engine.clone();

                        tokio::spawn(async move {
                            let _dial_reservation =
                                DialReservationGuard::new(dial_reserved_inner);
                            let mut group_candidates: Vec<String> = Vec::new();
                            if is_group {
                                let clean_gid = partner_id
                                    .trim_start_matches("group_")
                                    .trim_start_matches('g')
                                    .trim_start_matches('G')
                                    .to_string();
                                let my_uid = s_snap
                                    .login
                                    .as_ref()
                                    .map(|l| l.uin.trim().to_string())
                                    .unwrap_or_default();
                                let mut partners_vec: Vec<String> = Vec::new();
                                let mut group_member_names: Vec<(String, String)> = Vec::new();
                                let mut grp_name = partner_name.clone();
                                let mut grp_avt = String::new();
                                let mut max_users: u64 = GROUP_CALL_MAX_USERS_FALLBACK;
                                if let Ok((info_map, _)) = crate::chat::fetch_group_profiles(
                                    &s_snap,
                                    std::slice::from_ref(&clean_gid),
                                )
                                .await
                                {
                                    if let Some(info) = info_map
                                        .get(&clean_gid)
                                        .or_else(|| info_map.get(&partner_id))
                                    {
                                        if let Some(n) = info.get("name").and_then(Value::as_str) {
                                            if !n.is_empty() {
                                                grp_name = n.to_string();
                                            }
                                        }
                                        if let Some(a) = info
                                            .get("fullAvt")
                                            .or_else(|| info.get("avt"))
                                            .and_then(Value::as_str)
                                        {
                                            grp_avt = a.to_string();
                                        }
                                        if let Some(arr) =
                                            info.get("topMember").and_then(Value::as_array)
                                        {
                                            for profile in arr {
                                                let id = crate::chat::pick_str(
                                                    profile,
                                                    &["id", "userId", "uid"],
                                                );
                                                let name = crate::chat::pick_str(
                                                    profile,
                                                    &["displayName", "zaloName", "name"],
                                                );
                                                if let (Some(id), Some(name)) = (id, name) {
                                                    if !name.trim().is_empty() {
                                                        group_member_names.push((id, name));
                                                    }
                                                }
                                            }
                                        }
                                        if let Some(arr) =
                                            info.get("memVerList").and_then(Value::as_array)
                                        {
                                            for item in arr {
                                                if let Some(raw) = item.as_str() {
                                                    let uid =
                                                        raw.split('_').next().unwrap_or("").trim();
                                                    if !uid.is_empty()
                                                        && uid != my_uid
                                                        && !partners_vec.iter().any(|x| x == uid)
                                                    {
                                                        partners_vec.push(uid.to_string());
                                                    }
                                                }
                                            }
                                        }
                                        if partners_vec.is_empty() {
                                            if let Some(arr) =
                                                info.get("memberIds").and_then(Value::as_array)
                                            {
                                                for item in arr {
                                                    let uid = item
                                                        .as_str()
                                                        .map(str::to_string)
                                                        .or_else(|| {
                                                            item.as_u64().map(|n| n.to_string())
                                                        })
                                                        .unwrap_or_default();
                                                    if !uid.is_empty()
                                                        && uid != my_uid
                                                        && !partners_vec.iter().any(|x| x == &uid)
                                                    {
                                                        partners_vec.push(uid);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }

                                // `ZaloCall.exe` (`0x0071712c`): Group Voice (5) -> typeRequest=0, Group Video (6) -> typeRequest=1
                                let grp_call_type_wire: u8 = if is_video { 1 } else { 0 };
                                let partners_str = serde_json::to_string(&partners_vec)
                                    .unwrap_or_else(|_| "[]".into());
                                let inner_12433 = json!({
                                    "extraData": "",
                                    "groupAvatar": grp_avt,
                                    "groupId": clean_gid,
                                    "groupName": grp_name,
                                    "maxUsers": max_users,
                                    "noiseId": partners_vec
                                });
                                let inner_12433_str =
                                    serde_json::to_string(&inner_12433).unwrap_or_default();

                                let req_12433 = json!({
                                    "groupId": clean_gid,
                                    "callId": call_id,
                                    "typeRequest": grp_call_type_wire,
                                    "data": inner_12433_str,
                                    "partners": partners_str
                                });
                                let mut resp_res =
                                    dispatch_send_signal(&s_snap, 12433, &req_12433).await;
                                if let Ok(r) = &resp_res {
                                    if r.get("status").and_then(Value::as_i64) == Some(2) {
                                        let _ = upgrade_session_for_group_call(&s_snap).await;
                                        resp_res =
                                            dispatch_send_signal(&s_snap, 12433, &req_12433).await;
                                    }
                                }
                                if let Ok(r) = &resp_res {
                                    if let Some(pids) =
                                        r.get("partnerIds").and_then(Value::as_array)
                                    {
                                        for item in pids {
                                            let uid = item
                                                .as_str()
                                                .map(str::to_string)
                                                .or_else(|| item.as_u64().map(|n| n.to_string()))
                                                .unwrap_or_default();
                                            if !uid.is_empty()
                                                && uid != my_uid
                                                && !partners_vec.iter().any(|x| x == &uid)
                                            {
                                                partners_vec.push(uid);
                                            }
                                        }
                                    }
                                }
                                let roster: Vec<(String, String)> = partners_vec
                                    .iter()
                                    .map(|uid| {
                                        let name = group_member_names
                                            .iter()
                                            .find(|(id, _)| id == uid)
                                            .map(|(_, n)| n.clone())
                                            .unwrap_or_default();
                                        (uid.clone(), name)
                                    })
                                    .collect();
                                crate::media::set_group_participants(&roster);
                                let status_12433 = resp_res
                                    .as_ref()
                                    .ok()
                                    .and_then(|r| {
                                        r.get("status")
                                            .and_then(|v| {
                                                v.as_i64().or_else(|| {
                                                    v.as_str().and_then(|s| s.parse().ok())
                                                })
                                            })
                                            .or_else(|| {
                                                if r.get("params").is_some()
                                                    || r.get("hostCall").is_some()
                                                    || r.get("callId").is_some()
                                                {
                                                    Some(0)
                                                } else {
                                                    None
                                                }
                                            })
                                    })
                                    .unwrap_or(-1);
                                if status_12433 == 0 {
                                    if let Ok(mut resp) = resp_res {
                                        if let Some(p_str) =
                                            resp.get("params").and_then(Value::as_str)
                                        {
                                            if let Ok(p_obj) =
                                                serde_json::from_str::<Value>(p_str.trim())
                                            {
                                                if let (Some(dst), Some(src)) =
                                                    (resp.as_object_mut(), p_obj.as_object())
                                                {
                                                    for (k, v) in src {
                                                        let should_replace = match dst.get(k) {
                                                            None => true,
                                                            Some(Value::Null) => true,
                                                            Some(Value::String(s)) => s.is_empty(),
                                                            _ => false,
                                                        };
                                                        if should_replace {
                                                            dst.insert(k.clone(), v.clone());
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        let real_call_id = resp
                                            .get("callId")
                                            .or_else(|| resp.get("id"))
                                            .and_then(|v| {
                                                v.as_i64().or_else(|| {
                                                    v.as_str().and_then(|s| s.parse().ok())
                                                })
                                            })
                                            .unwrap_or(call_id);
                                        if let Some(mu) = find_json_u64(&resp, "maxUsers", 0) {
                                            max_users = mu;
                                        }
                                        let host_call_u64 = resp
                                            .get("hostCall")
                                            .or_else(|| resp.get("fromId"))
                                            .and_then(|v| {
                                                v.as_u64().or_else(|| {
                                                    v.as_i64()
                                                        .and_then(|n| u64::try_from(n).ok())
                                                        .or_else(|| {
                                                            v.as_str().and_then(|s| s.parse().ok())
                                                        })
                                                })
                                            })
                                            .unwrap_or_else(|| uid_str_to_u32(&my_uid) as u64);
                                        let host_call = host_call_u64.to_string();
                                        let group_id_u64 = resp
                                            .get("groupId")
                                            .and_then(|v| {
                                                v.as_u64().or_else(|| {
                                                    v.as_str().and_then(|s| s.parse().ok())
                                                })
                                            })
                                            .or_else(|| clean_gid.parse::<u64>().ok())
                                            .unwrap_or(0);
                                        let group_id_u32 = group_id_u64 as u32;
                                        let sess_id_raw = resp
                                            .pointer("/callSetting/session")
                                            .and_then(Value::as_str)
                                            .filter(|s| !s.is_empty())
                                            .or_else(|| {
                                                resp.get("session")
                                                    .and_then(Value::as_str)
                                                    .filter(|s| !s.is_empty())
                                            })
                                            .or_else(|| {
                                                resp.get("sessId")
                                                    .and_then(Value::as_str)
                                                    .filter(|s| !s.is_empty())
                                            })
                                            .unwrap_or("")
                                            .to_string();
                                        let from_uid_u32 = s_snap
                                            .zpw_sek
                                            .as_deref()
                                            .and_then(|sek| sek.split('.').nth(1))
                                            .and_then(|x| x.parse::<u32>().ok())
                                            .unwrap_or_else(|| uid_str_to_u32(&my_uid));
                                        let partner_uid_u32 = resp
                                            .get("toId")
                                            .and_then(Value::as_array)
                                            .and_then(|arr| {
                                                arr.iter()
                                                    .filter_map(|v| {
                                                        v.as_u64()
                                                            .or_else(|| {
                                                                v.as_str()
                                                                    .and_then(|s| s.parse().ok())
                                                            })
                                                            .map(|n| n as u32)
                                                    })
                                                    .find(|&uid| uid != 0 && uid != from_uid_u32)
                                            })
                                            .unwrap_or(host_call_u64 as u32);
                                        let group_pending_uids: Vec<u32> = resp
                                            .get("toId")
                                            .and_then(Value::as_array)
                                            .map(|arr| {
                                                arr.iter()
                                                    .filter_map(|v| {
                                                        v.as_u64()
                                                            .or_else(|| {
                                                                v.as_str()
                                                                    .and_then(|s| s.parse().ok())
                                                            })
                                                            .map(|n| n as u32)
                                                    })
                                                    .filter(|&uid| uid != 0 && uid != from_uid_u32)
                                                    .collect()
                                            })
                                            .unwrap_or_default();
                                        let slot_cell = Arc::new(AtomicU16::new(0));
                                        let (
                                            udp_rtp_sock,
                                            udp_rtcp_sock,
                                            keepalive_abort,
                                            zrtp_probe,
                                        ) = start_zrtp_udp_relay_session_with_probe(
                                            &resp,
                                            from_uid_u32,
                                            partner_uid_u32,
                                            real_call_id as u32,
                                            true,
                                            &sess_id_raw,
                                            Some(group_id_u32),
                                            Some(slot_cell.clone()),
                                        )
                                        .await;
                                        let (rtp_ip, rtcp_ip, mut sess_id, codec_str, extend_str) =
                                            build_pure_rust_invite_fields_with_probe(
                                                &resp,
                                                is_video,
                                                Some(zrtp_probe.local_port),
                                                Some(&zrtp_probe),
                                            );
                                        if sess_id.is_empty() {
                                            sess_id = sess_id_raw.clone();
                                        }
                                        let partners_str_updated =
                                            serde_json::to_string(&partners_vec)
                                                .unwrap_or_else(|_| partners_str.clone());
                                        let inner_12434_meta = json!({
                                            "extraData": "",
                                            "groupAvatar": grp_avt,
                                            "groupName": grp_name,
                                            "hostCall": host_call_u64,
                                            "maxUsers": max_users,
                                            "noiseId": partners_vec
                                        });
                                        let outer_12434_data = json!({
                                            "codec": codec_str,
                                            "data": serde_json::to_string(&inner_12434_meta).unwrap_or_default(),
                                            "extendData": extend_str,
                                            "rtcpAddress": rtcp_ip,
                                            "rtcpAddressIPv6": "",
                                            "rtpAddress": rtp_ip,
                                            "rtpAddressIPv6": ""
                                        });
                                        let req_12434 = json!({
                                            "calleeId": host_call_u64,
                                            "callId": real_call_id,
                                            "callType": grp_call_type_wire,
                                            "data": serde_json::to_string(&outer_12434_data).unwrap_or_default(),
                                            "session": sess_id,
                                            "partners": partners_str_updated,
                                            "groupId": clean_gid
                                        });
                                        let _ =
                                            dispatch_send_signal(&s_snap, 12434, &req_12434).await;
                                        let req_12098_init = json!({
                                            "callId": real_call_id,
                                            "hostCall": host_call_u64,
                                            "userId": from_uid_u32 as u64,
                                            "callState": 3,
                                            "audioState": 1,
                                            "videoState": if is_video { 1 } else { 0 },
                                            "params": ""
                                        });
                                        let _ =
                                            dispatch_send_signal(&s_snap, 12098, &req_12098_init)
                                                .await;
                                        let abort_to = host_call.clone();
                                        let new_state = PureRustCallState {
                                            call_id: real_call_id,
                                            thread_id: partner_id.clone(),
                                            partner_id,
                                            partner_name: grp_name.clone(),
                                            is_video,
                                            cam_enabled: is_video,
                                            is_group: true,
                                            is_caller: true,
                                            is_connected: false,
                                            started_at: std::time::Instant::now(),
                                            sess_id,
                                            rtp_ip,
                                            rtcp_ip,
                                            extend_data: extend_str,
                                            codecs: CallCodecs::default(),
                                            from_uid_u32,
                                            partner_uid_u32,
                                            relay_token: zrtp_probe.token,
                                            relay_token_cell: zrtp_probe.relay_token_cell.clone(),
                                            slot_cell,
                                            group_id_u32,
                                            group_host_call: host_call.clone(),
                                            group_partners_str: partners_str_updated.clone(),
                                            group_max_users: max_users,
                                            group_pending_uids,
                                            group_active_uids: Vec::new(),
                                            server_tokens: zrtp_probe.server_tokens,
                                            udp_rtp_sock,
                                            udp_rtcp_sock,
                                            keepalive_abort,
                                            audio: None,
                                            media: None,
                                            extra_legs: Vec::new(),
                                            invite_payload: Value::Null,
                                            ringing_sent: true,
                                            peer_cam_enabled: false,
                                            video_upgrade_pending: false,
                                            screen_sharing: false,
                                            screen_sharing_self: false,
                                            screen_sharer_uid: String::new(),
                                            cam_before_screen_share: None,
                                            show_share_screen_btn: true,
                                            hold_gate: HoldMicGate::default(),
                                        };
                                        {
                                            let mut active_guard =
                                                active_clone.lock().await;
                                            if active_guard.is_none() {
                                                *active_guard = Some(new_state);
                                            } else {
                                                drop(active_guard);
                                                trace_line(
                                                    "CALL_INSTALL_ABORT",
                                                    format!(
                                                        "call_id={real_call_id} video={is_video} group={is_group}"
                                                    ),
                                                );
                                                drop(new_state);
                                                let s_abort = s_snap.clone();
                                                tokio::spawn(async move {
                                                    let req_405 = json!({
                                                        "toId": abort_to,
                                                        "callId": real_call_id,
                                                        "callType": if is_video { 3 } else { 1 }
                                                    });
                                                    let _ = dispatch_send_signal(
                                                        &s_abort, 405, &req_405,
                                                    )
                                                    .await;
                                                });
                                                return;
                                            }
                                        }
                                        let _ = gui_tx_clone
                                            .send(GuiEvent::CallStateChanged("calling".into()));
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                            "🔔 Đang gọi nhóm {grp_name} (ID #{real_call_id})…"
                                        )));
                                        {
                                            let active_timeout = active_clone.clone();
                                            let gui_timeout = gui_tx_clone.clone();
                                            let ctx_timeout = ctx_clone.clone();
                                            let s_timeout = s_snap.clone();
                                            let dismissed_timeout = dismissed_clone;
                                            let sfu_cid = real_call_id;
                                            let sfu_host_call = host_call.clone();
                                            let sfu_partners = partners_str_updated.clone();
                                            let sfu_clean_gid = clean_gid.clone();
                                            tokio::spawn(async move {
                                                tokio::time::sleep(std::time::Duration::from_secs(
                                                    UNANSWERED_CALL_TIMEOUT_SECS,
                                                ))
                                                .await;
                                                let mut g = active_timeout.lock().await;
                                                let expired = g.as_ref().is_some_and(|st| {
                                                    unanswered_caller_expired(
                                                        st.call_id == sfu_cid,
                                                        st.is_caller,
                                                        st.is_connected,
                                                    )
                                                });
                                                if !expired {
                                                    return;
                                                }
                                                let Some(st) = g.take() else {
                                                    return;
                                                };
                                                drop(g);
                                                mark_call_dismissed_by_peer(
                                                    &dismissed_timeout,
                                                    st.call_id,
                                                );
                                                let thread = st.thread_id.clone();
                                                let is_vid = st.is_video;
                                                let _ = gui_timeout.send(GuiEvent::MessageSent {
                                                    client_message_id: String::new(),
                                                    thread_id: thread,
                                                    text: if is_vid {
                                                        "📹 Cuộc gọi video đi (0s) — Người nhận bận hoặc không phản hồi"
                                                            .into()
                                                    } else {
                                                        "📞 Cuộc gọi đi (0s) — Người nhận bận hoặc không phản hồi"
                                                            .into()
                                                    },
                                                    msg_id: format!(
                                                        "call_{}",
                                                        crate::login::unix_now()
                                                    ),
                                                });
                                                let _ = gui_timeout.send(GuiEvent::StatusUpdate(
                                                    "Người nhận bận hoặc không phản hồi".into(),
                                                ));
                                                let _ = gui_timeout
                                                    .send(GuiEvent::CallStateChanged("timeout".into()));
                                                ctx_timeout.request_repaint();
                                                tokio::spawn(async move {
                                                    let host_val: Value = sfu_host_call
                                                        .parse::<u64>()
                                                        .map(|n| json!(n))
                                                        .unwrap_or_else(|_| {
                                                            json!(sfu_host_call)
                                                        });
                                                    let partners_val = if sfu_partners.is_empty()
                                                    {
                                                        "[]".to_string()
                                                    } else {
                                                        sfu_partners
                                                    };
                                                    let req_12437 = json!({
                                                        "calleeId": host_val,
                                                        "callId": sfu_cid,
                                                        "callType": if is_vid { 1_u8 } else { 0_u8 },
                                                        "hostCall": host_val,
                                                        "data": "",
                                                        "partners": partners_val,
                                                        "groupId": sfu_clean_gid
                                                    });
                                                    let _ = dispatch_send_signal(
                                                        &s_timeout, 12437, &req_12437,
                                                    )
                                                    .await;
                                                });
                                            });
                                        }
                                        ctx_clone.request_repaint();
                                        return;
                                    }
                                }
                                if partners_vec.is_empty() {
                                    let _ = gui_tx_clone.send(GuiEvent::CallRejected {
                                        code: status_12433,
                                        reason:
                                            "Không tìm thấy thành viên khả dụng trong nhóm để gọi"
                                                .into(),
                                    });
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                group_candidates = partners_vec;
                            }

                            // Step 1 + 1.5 + 2: Dial all candidates concurrently (`401` -> ZRTP UDP probe -> `416`)
                            // For a 1-1 call `candidates` has 1 UID; for a group call `candidates` has all group members
                            // so every member's phone/Zalo rings at the same time.
                            let candidates = if group_candidates.is_empty() {
                                vec![partner_id.clone()]
                            } else {
                                group_candidates.clone()
                            };
                            let mut dialed_legs: Vec<GroupMemberLeg> = Vec::new();
                            let mut last_err_reason =
                                "Người nhận không thể nhận cuộc gọi lúc này".to_string();
                            let mut last_err_code: i64 = -1;
                            let dial_futs: Vec<_> = candidates
                                .iter()
                                .enumerate()
                                .map(|(c_idx, cand_uid)| {
                                    let cand_uid = cand_uid.clone();
                                    let s_cl = s_snap.clone();
                                    let req_call_id = call_id + (c_idx as i64) * 10;
                                    let req_type = if is_video { 3_u8 } else { 1_u8 };
                                    let slot_cell = Arc::new(AtomicU16::new(u16::MAX));
                                    async move {
                                        let req_401 = json!({
                                            "calleeId": cand_uid,
                                            "callId": req_call_id,
                                            "codec": "[]",
                                            "typeRequest": req_type,
                                            "imei": s_cl.imei,
                                        });
                                        let resp_401 = dispatch_send_signal(&s_cl, 401, &req_401)
                                            .await
                                            .map_err(|e| {
                                                let clean = format_call_init_error(&e);
                                                (
                                                    -1_i64,
                                                    format!("Lỗi khởi tạo cuộc gọi (401): {clean}"),
                                                )
                                            })?;
                                        let status_401 = resp_401
                                            .get("status")
                                            .and_then(|v| {
                                                v.as_i64().or_else(|| {
                                                    v.as_str().and_then(|s| s.parse().ok())
                                                })
                                            })
                                            .unwrap_or(0);
                                        if status_401 != 0 {
                                            let msg = resp_401
                                                .get("msg")
                                                .and_then(Value::as_str)
                                                .filter(|m| !m.is_empty())
                                                .unwrap_or("Không thể khởi tạo cuộc gọi")
                                                .to_string();
                                            return Err((status_401, msg));
                                        }
                                        let real_call_id = resp_401
                                            .get("id")
                                            .and_then(Value::as_i64)
                                            .unwrap_or(req_call_id);
                                        let from_uid_u32 = resp_401
                                            .get("fromId")
                                            .or_else(|| resp_401.get("callerId"))
                                            .and_then(|v| {
                                                v.as_u64().or_else(|| {
                                                    v.as_str().and_then(|s| s.parse().ok())
                                                })
                                            })
                                            .map(|v| v as u32)
                                            .unwrap_or_else(|| {
                                                s_cl.zpw_sek
                                                    .as_deref()
                                                    .and_then(|sek| sek.split('.').nth(1))
                                                    .and_then(|x| x.parse::<u32>().ok())
                                                    .unwrap_or_else(|| {
                                                        s_cl.login
                                                            .as_ref()
                                                            .map(|l| uid_str_to_u32(&l.uin))
                                                            .unwrap_or(0)
                                                    })
                                            });
                                        let partner_uid_u32 = resp_401
                                            .get("toId")
                                            .or_else(|| resp_401.get("calleeId"))
                                            .and_then(|v| {
                                                v.as_u64().or_else(|| {
                                                    v.as_str().and_then(|s| s.parse().ok())
                                                })
                                            })
                                            .map(|v| v as u32)
                                            .unwrap_or_else(|| uid_str_to_u32(&cand_uid));
                                        let sess_id_raw = resp_401
                                            .get("sessId")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .to_string();
                                        let (
                                            udp_rtp_sock,
                                            udp_rtcp_sock,
                                            keepalive_abort,
                                            zrtp_probe,
                                        ) = start_zrtp_udp_relay_session_with_probe(
                                            &resp_401,
                                            from_uid_u32,
                                            partner_uid_u32,
                                            real_call_id as u32,
                                            true,
                                            &sess_id_raw,
                                            None,
                                            Some(slot_cell.clone()),
                                        )
                                        .await;
                                        let (rtp_ip, rtcp_ip, sess_id, codec_str, extend_str) =
                                            build_pure_rust_invite_fields_with_probe(
                                                &resp_401,
                                                is_video,
                                                Some(zrtp_probe.local_port),
                                                Some(&zrtp_probe),
                                            );
                                        let req_416 = json!({
                                            "callId": real_call_id,
                                            "calleeId": cand_uid,
                                            "codec": codec_str,
                                            "extendData": extend_str,
                                            "rtcpAddress": rtcp_ip,
                                            "rtpAddress": rtp_ip,
                                            "session": sess_id,
                                            "imei": s_cl.imei,
                                        });
                                        match dispatch_send_signal(&s_cl, 416, &req_416).await {
                                            Ok(resp_416) => {
                                                let st_416 = resp_416
                                                    .get("status")
                                                    .and_then(|v| {
                                                        v.as_i64().or_else(|| {
                                                            v.as_str().and_then(|s| s.parse().ok())
                                                        })
                                                    })
                                                    .unwrap_or(0);
                                                if st_416 == 0 {
                                                    Ok(GroupMemberLeg {
                                                        call_id: real_call_id,
                                                        partner_id: cand_uid,
                                                        is_connected: false,
                                                        from_uid_u32,
                                                        partner_uid_u32,
                                                        sess_id,
                                                        rtp_ip,
                                                        rtcp_ip,
                                                        extend_data: extend_str,
                                                        codecs: CallCodecs::default(),
                                                        relay_token: zrtp_probe.token,
                                                        relay_token_cell: zrtp_probe
                                                            .relay_token_cell
                                                            .clone(),
                                                        server_tokens: zrtp_probe.server_tokens,
                                                        udp_rtp_sock,
                                                        udp_rtcp_sock,
                                                        keepalive_abort,
                                                        media: None,
                                                        slot_cell,
                                                    })
                                                } else {
                                                    if let Some(tx) = keepalive_abort {
                                                        let _ = tx.send(true);
                                                    }
                                                    let msg = resp_416
                                                        .get("msg")
                                                        .and_then(Value::as_str)
                                                        .filter(|m| !m.is_empty())
                                                        .unwrap_or(
                                                            "Không thể đổ chuông tới người nhận",
                                                        )
                                                        .to_string();
                                                    Err((st_416, msg))
                                                }
                                            }
                                            Err(e) => {
                                                if let Some(tx) = keepalive_abort {
                                                    let _ = tx.send(true);
                                                }
                                                Err((
                                                    -1_i64,
                                                    format!(
                                                        "Lỗi gửi tín hiệu đổ chuông (416): {e}"
                                                    ),
                                                ))
                                            }
                                        }
                                    }
                                })
                                .collect();
                            for res in futures_util::future::join_all(dial_futs).await {
                                match res {
                                    Ok(leg) => dialed_legs.push(leg),
                                    Err((code, reason)) => {
                                        last_err_code = code;
                                        last_err_reason = reason;
                                    }
                                }
                            }

                            if dialed_legs.is_empty() {
                                let _ = gui_tx_clone.send(GuiEvent::CallRejected {
                                    code: last_err_code,
                                    reason: last_err_reason.clone(),
                                });
                                let _ = gui_tx_clone.send(GuiEvent::MessageSent {
                                    client_message_id: String::new(),
                                    thread_id: partner_id,
                                    text: if is_video {
                                        format!(
                                            "📹 Cuộc gọi video đi (0s) — {last_err_reason} (Mã {last_err_code})"
                                        )
                                    } else {
                                        format!(
                                            "📞 Cuộc gọi đi (0s) — {last_err_reason} (Mã {last_err_code})"
                                        )
                                    },
                                    msg_id: format!("call_{}", crate::login::unix_now()),
                                });
                                ctx_clone.request_repaint();
                                return;
                            }

                            let n_ringing = dialed_legs.len();
                            let mut primary = dialed_legs.remove(0);
                            assign_leg_slots(
                                &std::iter::once(&primary.slot_cell)
                                    .chain(dialed_legs.iter().map(|leg| &leg.slot_cell))
                                    .collect::<Vec<_>>(),
                            );
                            let primary_cid = primary.call_id;
                            let abort_legs: Vec<(String, i64)> = std::iter::once((
                                primary.partner_id.clone(),
                                primary.call_id,
                            ))
                            .chain(dialed_legs.iter().map(|leg| {
                                (leg.partner_id.clone(), leg.call_id)
                            }))
                            .collect();
                            let new_state = PureRustCallState {
                                call_id: primary.call_id,
                                thread_id: partner_id.clone(),
                                partner_id: primary.partner_id.clone(),
                                partner_name: partner_name.clone(),
                                is_video,
                                cam_enabled: is_video,
                                is_group,
                                is_caller: true,
                                is_connected: false,
                                started_at: std::time::Instant::now(),
                                sess_id: std::mem::take(&mut primary.sess_id),
                                rtp_ip: std::mem::take(&mut primary.rtp_ip),
                                rtcp_ip: std::mem::take(&mut primary.rtcp_ip),
                                extend_data: std::mem::take(&mut primary.extend_data),
                                codecs: std::mem::take(&mut primary.codecs),
                                from_uid_u32: primary.from_uid_u32,
                                partner_uid_u32: primary.partner_uid_u32,
                                relay_token: primary.relay_token,
                                relay_token_cell: primary.relay_token_cell.clone(),
                                slot_cell: primary.slot_cell.clone(),
                                group_id_u32: 0,
                                group_host_call: String::new(),
                                group_partners_str: String::new(),
                                group_max_users: 0,
                                group_pending_uids: Vec::new(),
                                group_active_uids: Vec::new(),
                                server_tokens: std::mem::take(&mut primary.server_tokens),
                                udp_rtp_sock: primary.udp_rtp_sock.take(),
                                udp_rtcp_sock: primary.udp_rtcp_sock.take(),
                                keepalive_abort: primary.keepalive_abort.take(),
                                audio: None,
                                media: None,
                                extra_legs: dialed_legs,
                                invite_payload: Value::Null,
                                ringing_sent: true,
                                peer_cam_enabled: false,
                                video_upgrade_pending: false,
                                screen_sharing: false,
                                screen_sharing_self: false,
                                screen_sharer_uid: String::new(),
                                cam_before_screen_share: None,
                                show_share_screen_btn: true,
                                hold_gate: HoldMicGate::default(),
                            };
                            {
                                let mut active_guard = active_clone.lock().await;
                                if active_guard.is_none() {
                                    *active_guard = Some(new_state);
                                } else {
                                    drop(active_guard);
                                    trace_line(
                                        "CALL_INSTALL_ABORT",
                                        format!(
                                            "call_id={primary_cid} video={is_video} group={is_group}"
                                        ),
                                    );
                                    drop(new_state);
                                    let s_abort = s_snap.clone();
                                    tokio::spawn(async move {
                                        let call_type = if is_video { 3 } else { 1 };
                                        for (abort_to, abort_cid) in abort_legs {
                                            let req_405 = json!({
                                                "toId": abort_to,
                                                "callId": abort_cid,
                                                "callType": call_type
                                            });
                                            let _ = dispatch_send_signal(
                                                &s_abort, 405, &req_405,
                                            )
                                            .await;
                                        }
                                    });
                                    return;
                                }
                            }
                            let _ = gui_tx_clone.send(GuiEvent::CallStateChanged("calling".into()));
                            let status_txt = if n_ringing > 1 {
                                format!(
                                    "🔔 Đang đổ chuông tới {n_ringing} thành viên trong {partner_name}…"
                                )
                            } else {
                                format!(
                                    "🔔 Đang gọi tới {partner_name} (ID cuộc gọi #{primary_cid})…"
                                )
                            };
                            let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(status_txt));
                            {
                                let active_timeout = active_clone.clone();
                                let gui_timeout = gui_tx_clone.clone();
                                let ctx_timeout = ctx_clone.clone();
                                let s_timeout = s_snap.clone();
                                let dismissed_timeout = dismissed_clone;
                                tokio::spawn(async move {
                                    tokio::time::sleep(std::time::Duration::from_secs(
                                        UNANSWERED_CALL_TIMEOUT_SECS,
                                    ))
                                    .await;
                                    let mut g = active_timeout.lock().await;
                                    let expired = g.as_ref().is_some_and(|st| {
                                        unanswered_caller_expired(
                                            st.call_id == primary_cid,
                                            st.is_caller,
                                            st.is_connected,
                                        )
                                    });
                                    if !expired {
                                        return;
                                    }
                                    let Some(st) = g.take() else {
                                        return;
                                    };
                                    drop(g);
                                    mark_call_dismissed_by_peer(&dismissed_timeout, st.call_id);
                                    let partner = st.partner_id.clone();
                                    let cid = st.call_id;
                                    let is_vid = st.is_video;
                                    let thread = st.thread_id.clone();
                                    let legs: Vec<(String, i64)> = st
                                        .extra_legs
                                        .iter()
                                        .map(|l| (l.partner_id.clone(), l.call_id))
                                        .collect();
                                    let _ = gui_timeout.send(GuiEvent::MessageSent {
                                        client_message_id: String::new(),
                                        thread_id: thread,
                                        text: if is_vid {
                                            "📹 Cuộc gọi video đi (0s) — Người nhận bận hoặc không phản hồi"
                                                .into()
                                        } else {
                                            "📞 Cuộc gọi đi (0s) — Người nhận bận hoặc không phản hồi"
                                                .into()
                                        },
                                        msg_id: format!("call_{}", crate::login::unix_now()),
                                    });
                                    let _ = gui_timeout.send(GuiEvent::StatusUpdate(
                                        "Người nhận bận hoặc không phản hồi".into(),
                                    ));
                                    let _ = gui_timeout
                                        .send(GuiEvent::CallStateChanged("timeout".into()));
                                    ctx_timeout.request_repaint();
                                    tokio::spawn(async move {
                                        let call_type = if is_vid { 3 } else { 1 };
                                        let req_405 = json!({
                                            "toId": partner,
                                            "callId": cid,
                                            "callType": call_type
                                        });
                                        let _ =
                                            dispatch_send_signal(&s_timeout, 405, &req_405).await;
                                        for (pid, leg_cid) in legs {
                                            let r = json!({
                                                "toId": pid,
                                                "callId": leg_cid,
                                                "callType": call_type
                                            });
                                            let _ = dispatch_send_signal(&s_timeout, 405, &r).await;
                                        }
                                    });
                                });
                            }
                            ctx_clone.request_repaint();
                        });
                    }

                    CallEngineCmd::AnswerCall {
                        accept,
                        cam_start_off,
                        call_id,
                    } => {
                        let s_snap = session.lock().await.clone();
                        let active_clone = active_call.clone();
                        let dismissed_set = dismissed_by_peer.clone();
                        let probe_reserved = answer_probe_reserved.clone();
                        let gui_tx_clone = gui_tx.clone();
                        let ctx_clone = egui_ctx.clone();
                        tokio::spawn(async move {
                            if !answer_call_id_matches(
                                &call_id,
                                active_clone.lock().await.as_ref().map(|s| s.call_id),
                            ) {
                                trace_line(
                                    "ANSWER_IGNORE",
                                    format!("requested={call_id} active changed"),
                                );
                                let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                    "⚠️ Cuộc gọi đã thay đổi hoặc kết thúc, bỏ qua thao tác trả lời"
                                        .into(),
                                ));
                                ctx_clone.request_repaint();
                                return;
                            }
                            let upgrade = {
                                let mut g = active_clone.lock().await;
                                match g.as_mut() {
                                    Some(st)
                                        if st.is_connected
                                            && answer_call_id_matches(
                                                &call_id,
                                                Some(st.call_id),
                                            ) =>
                                    {
                                        if accept {
                                            st.is_video = true;
                                            st.cam_enabled = !cam_start_off;
                                            st.video_upgrade_pending = false;
                                            let effective_mic_on = st.hold_gate.effective_mic_on();
                                            st.hold_gate.note_mic_announced(effective_mic_on);
                                            if let Some(media) = &st.media {
                                                media.set_cam_enabled(!cam_start_off);
                                                media.set_video(true);
                                            }
                                            for leg in &st.extra_legs {
                                                if let Some(media) = &leg.media {
                                                    media.set_cam_enabled(!cam_start_off);
                                                    media.set_video(true);
                                                }
                                            }
                                        } else {
                                            st.video_upgrade_pending = false;
                                        }
                                        Some((
                                            st.call_id,
                                            st.partner_id.clone(),
                                            st.is_group,
                                            st.group_host_call.clone(),
                                            st.from_uid_u32,
                                            st.hold_gate.effective_mic_on(),
                                        ))
                                    }
                                    _ => None,
                                }
                            };
                            if let Some((
                                cid,
                                peer_id,
                                is_group,
                                host_call,
                                self_uid,
                                effective_mic_on,
                            )) = upgrade
                            {
                                if accept {
                                    let req_12006 = json!({
                                        "calleeId": peer_id,
                                        "callId": cid,
                                        "isOnCam": if cam_start_off { 0 } else { 1 },
                                        "isOnMic": if effective_mic_on { 1 } else { 0 },
                                        "data": ""
                                    });
                                    let _ = dispatch_send_signal(&s_snap, 12006, &req_12006).await;
                                    if is_group {
                                        let host_val: Value = host_call
                                            .parse::<u64>()
                                            .map(|n| json!(n))
                                            .unwrap_or_else(|_| json!(host_call));
                                        let req_12098 = json!({
                                            "callId": cid,
                                            "hostCall": host_val,
                                            "userId": self_uid as u64,
                                            "callState": 3,
                                            "audioState": if effective_mic_on { 1 } else { 0 },
                                            "videoState": if cam_start_off { 0 } else { 1 },
                                            "params": ""
                                        });
                                        let _ =
                                            dispatch_send_signal(&s_snap, 12098, &req_12098).await;
                                    }
                                    let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                        "📹 Đã bật video trong cuộc gọi".into(),
                                    ));
                                    let _ = gui_tx_clone
                                        .send(GuiEvent::CallStateChanged("connected".into()));
                                } else {
                                    let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                        "Đã bỏ qua lời mời bật video".into(),
                                    ));
                                }
                                ctx_clone.request_repaint();
                                return;
                            }
                            if accept {
                                // Passive ringing: probe + 407 chỉ chạy KHI user bấm Nghe
                                // (invite tới không chạm gì để khỏi xung đột mobile).
                                let mut probe_changed = false;
                                let probe_target = {
                                    let g = active_clone.lock().await;
                                    match g.as_ref() {
                                        Some(s)
                                            if !answer_call_id_matches(
                                                &call_id,
                                                Some(s.call_id),
                                            ) =>
                                        {
                                            probe_changed = true;
                                            None
                                        }
                                        Some(s)
                                            if answer_probe_reservation_needed(
                                                s.is_caller,
                                                s.ringing_sent,
                                                s.is_connected,
                                            ) =>
                                        {
                                            Some((
                                             s.call_id,
                                             s.partner_id.clone(),
                                             s.is_group,
                                             s.group_id_u32,
                                             s_snap.imei.clone(),
                                            ))
                                        }
                                        _ => None,
                                    }
                                };
                                if probe_changed {
                                    trace_line(
                                        "ANSWER_IGNORE",
                                        format!(
                                            "requested={call_id} active changed before 407"
                                        ),
                                    );
                                    let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                        "⚠️ Cuộc gọi đã thay đổi hoặc kết thúc, bỏ qua thao tác trả lời"
                                            .into(),
                                    ));
                                    ctx_clone.request_repaint();
                                    return;
                                }
                                if let Some((cid, caller, grp, gid, imei)) = probe_target {
                                    let _probe_guard =
                                        match AnswerProbeGuard::try_acquire(&probe_reserved, cid) {
                                            Some(guard) => guard,
                                            None => {
                                                trace_line(
                                                    "ANSWER_IGNORE",
                                                    format!(
                                                        "call_id={cid} answer probe already in flight"
                                                    ),
                                                );
                                                return;
                                            }
                                        };
                                    if grp && gid != 0 {
                                        let g = active_clone.lock().await;
                                        let host = g
                                            .as_ref()
                                            .map(|s| s.group_host_call.clone())
                                            .unwrap_or_default();
                                        drop(g);
                                        let host_val: Value = host
                                            .parse::<u64>()
                                            .map(|n| json!(n))
                                            .unwrap_or_else(|_| json!(host));
                                        let gid_str = active_clone
                                            .lock()
                                            .await
                                            .as_ref()
                                            .map(|s| {
                                                // group_id dạng số; server nhận cả string.
                                                gid.to_string()
                                            })
                                            .unwrap_or_default();
                                        let req_12439 = json!({
                                            "calleeId": host_val,
                                            "hostCall": host_val,
                                            "callId": cid,
                                            "groupId": gid_str,
                                            "status": 0,
                                            "imei": imei,
                                        });
                                        let _ =
                                            dispatch_send_signal(&s_snap, 12439, &req_12439).await;
                                    }
                                    let req_407 = json!({
                                        "callerId": caller,
                                        "callId": cid,
                                        "status": 0,
                                        "imei": imei,
                                    });
                                    let _ = dispatch_send_signal(&s_snap, 407, &req_407).await;
                                    // Probe UDP relay + ZRTP (logic cũ chuyển từ invite sang).
                                    let (
                                        relay_src,
                                        from_u,
                                        part_u,
                                        is_vid,
                                        sess_raw,
                                        grp_u32,
                                        peer_codecs,
                                    ) = {
                                        let g = active_clone.lock().await;
                                        match g.as_ref() {
                                            Some(s) => (
                                                s.invite_payload.clone(),
                                                s.from_uid_u32,
                                                s.partner_uid_u32,
                                                s.is_video,
                                                s.sess_id.clone(),
                                                s.group_id_u32,
                                                s.codecs.clone(),
                                            ),
                                            None => return,
                                        }
                                    };
                                    let slot_cell = Arc::new(AtomicU16::new(0));
                                    let (udp_rtp_sock, udp_rtcp_sock, keepalive_abort, zrtp_probe) =
                                        start_zrtp_udp_relay_session_with_probe(
                                            &relay_src,
                                            from_u,
                                            part_u,
                                            cid as u32,
                                            false,
                                            &sess_raw,
                                            if grp && grp_u32 != 0 {
                                                Some(grp_u32)
                                            } else {
                                                None
                                            },
                                            Some(slot_cell.clone()),
                                        )
                                        .await;
                                    let (
                                        mut rtp_ip,
                                        mut rtcp_ip,
                                        sess_from_inv,
                                        _codec,
                                        _caller_ext,
                                    ) = build_pure_rust_invite_fields_with_probe(
                                        &relay_src,
                                        is_vid,
                                        Some(zrtp_probe.local_port),
                                        Some(&zrtp_probe),
                                    );
                                    if rtp_ip.is_empty() {
                                        if let Some(sel) = &zrtp_probe.selected_rtp {
                                            rtp_ip = sel.clone();
                                            rtcp_ip = sel.clone();
                                        }
                                    }
                                    let sess_id = if !sess_raw.is_empty() {
                                        sess_raw
                                    } else {
                                        sess_from_inv
                                    };
                                    let extend_str = build_callee_extend_data_with_codecs(
                                        &rtp_ip,
                                        &rtcp_ip,
                                        is_vid,
                                        Some(zrtp_probe.local_port),
                                        Some(&zrtp_probe),
                                        &peer_codecs,
                                    );
                                    let mut g = active_clone.lock().await;
                                    if let Some(st) = g.as_mut() {
                                        if st.call_id == cid && !st.ringing_sent {
                                            st.sess_id = sess_id;
                                            if !rtp_ip.is_empty() {
                                                st.rtp_ip = rtp_ip;
                                                st.rtcp_ip = rtcp_ip;
                                            }
                                            st.extend_data = extend_str;
                                            st.relay_token = zrtp_probe.token;
                                            st.relay_token_cell =
                                                zrtp_probe.relay_token_cell.clone();
                                            st.relay_token_cell.store(
                                                zrtp_probe.token,
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                            st.server_tokens = zrtp_probe.server_tokens;
                                            st.udp_rtp_sock = udp_rtp_sock;
                                            st.udp_rtcp_sock = udp_rtcp_sock;
                                            st.keepalive_abort = keepalive_abort;
                                            st.slot_cell = slot_cell;
                                            st.ringing_sent = true;
                                        }
                                    }
                                }
                            }
                            let mut guard = active_clone.lock().await;
                            if !answer_call_id_matches(&call_id, guard.as_ref().map(|s| s.call_id))
                            {
                                trace_line(
                                    "ANSWER_IGNORE",
                                    format!("requested={call_id} active changed before lock"),
                                );
                                let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                    "⚠️ Cuộc gọi đã thay đổi hoặc kết thúc, bỏ qua thao tác trả lời"
                                        .into(),
                                ));
                                ctx_clone.request_repaint();
                                return;
                            }
                            let mut decline_now = false;
                            let mut signalling_accept = accept;
                            let mut media_failed = false;
                            trace_line(
                                "ANSWER_CALL",
                                format!(
                                    "accept={} guard={}",
                                    accept,
                                    guard
                                        .as_ref()
                                        .map(|st| format!(
                                            "call_id={} connected={} ringing_sent={}",
                                            st.call_id, st.is_connected, st.ringing_sent
                                        ))
                                        .unwrap_or_else(|| "None".into())
                                ),
                            );
                            if let Some(ref mut st) = *guard {
                                let call_id = st.call_id;
                                let caller_id = st.partner_id.clone();
                                let thread_id = st.thread_id.clone();
                                let rtp_ip = st.rtp_ip.clone();
                                let rtcp_ip = st.rtcp_ip.clone();
                                let sess_id = st.sess_id.clone();
                                let ext = st.extend_data.clone();
                                let is_group = st.is_group;
                                let mut is_video = st.is_video;
                                let group_host_call = st.group_host_call.clone();
                                let group_partners_str = st.group_partners_str.clone();
                                let codec_str = build_answer_codec_list(&st.codecs);
                                let mic_on_at_answer = st.hold_gate.effective_mic_on();

                                if accept {
                                    if st.peer_cam_enabled && !st.is_video {
                                        st.is_video = true;
                                        is_video = true;
                                        if let Some(media) = &st.media {
                                            media.set_video(true);
                                        }
                                        for leg in &st.extra_legs {
                                            if let Some(media) = &leg.media {
                                                media.set_video(true);
                                            }
                                        }
                                    }
                                    let was_connected = st.is_connected;
                                    st.is_connected = true;
                                    if !was_connected {
                                        st.started_at = std::time::Instant::now();
                                    }
                                    if let (Some(rsock), Ok(target)) = (
                                        &st.udp_rtp_sock,
                                        st.rtp_ip.parse::<std::net::SocketAddr>(),
                                    ) {
                                        if st.is_group {
                                            let pkt_gp = build_zrtp_group_ping_packet(
                                                st.from_uid_u32,
                                                st.relay_token,
                                                st.call_id as u32,
                                                st.group_id_u32,
                                                &st.sess_id,
                                            );
                                            let _ = rsock.try_send_to(&pkt_gp, target);
                                            let pkt_lay = build_zrtp_group_video_layers_packet(
                                                st.from_uid_u32,
                                                st.relay_token,
                                                if cam_start_off { 0 } else { 1 },
                                            );
                                            let _ = rsock.try_send_to(&pkt_lay, target);
                                            let mut sub_uids = st.group_active_uids.clone();
                                            if st.partner_uid_u32 != 0
                                                && !sub_uids.contains(&st.partner_uid_u32)
                                            {
                                                sub_uids.push(st.partner_uid_u32);
                                            }
                                            if !sub_uids.is_empty() {
                                                let pkt_sub =
                                                    build_zrtp_group_subscribe_video_packet(
                                                        st.from_uid_u32,
                                                        st.relay_token,
                                                        1,
                                                        &sub_uids,
                                                    );
                                                let _ = rsock.try_send_to(&pkt_sub, target);
                                            }
                                        } else {
                                            let pkt_p = build_zrtp_ping_packet(
                                                st.from_uid_u32,
                                                st.relay_token,
                                                &st.sess_id,
                                            );
                                            let _ = rsock.try_send_to(&pkt_p, target);
                                        }
                                    }
                                    if st.is_group {
                                        crate::media::set_group_srtp_key(
                                            Some(st.sess_id.clone()),
                                            true,
                                        );
                                    } else {
                                        crate::media::set_group_srtp_key(None, false);
                                    }
                                    if !was_connected
                                        && st.media.is_none()
                                        && st.audio.is_none()
                                    {
                                        let start_ok =
                                            match crate::media::MediaHandle::start_with_sockets(
                                                st.rtp_ip.clone(),
                                                st.rtcp_ip.clone(),
                                                st.from_uid_u32,
                                                st.partner_uid_u32,
                                                st.is_caller,
                                                st.relay_token,
                                                st.udp_rtp_sock.clone(),
                                                st.udp_rtcp_sock.clone(),
                                                st.slot_cell
                                                    .load(std::sync::atomic::Ordering::Relaxed),
                                                Some(st.slot_cell.clone()),
                                                st.is_video,
                                                Some(gui_tx_clone.clone()),
                                                Some(ctx_clone.clone()),
                                                st.codecs.clone(),
                                                Some(st.relay_token_cell.clone()),
                                                answer_media_start_state(
                                                    st.hold_gate.effective_mic_on(),
                                                    st.is_video,
                                                    cam_start_off,
                                                    st.screen_sharing_self,
                                                ),
                                            ) {
                                                Ok(m) => {
                                                    if cam_start_off {
                                                        st.cam_enabled = false;
                                                    }
                                                    st.media = Some(m);
                                                    true
                                                }
                                                Err(e) => {
                                                    eprintln!("media start failed: {e}");
                                                    trace_line(
                                                        "MEDIA_FAIL",
                                                        format!(
                                                            "call_id={} media start failed: {e}",
                                                            st.call_id
                                                        ),
                                                    );
                                                    false
                                                }
                                            };
                                        if matches!(
                                            media_connect_decision(start_ok),
                                            MediaConnectDecision::FailCleanup
                                        ) {
                                            media_failed = true;
                                            signalling_accept = false;
                                            decline_now = true;
                                            st.is_connected = false;
                                        }
                                    }
                                    if media_failed {
                                        let _ = gui_tx_clone
                                            .send(GuiEvent::CallStateChanged("free".into()));
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(
                                            "⚠️ Không mở được thiết bị âm thanh cho cuộc gọi"
                                                .into(),
                                        ));
                                    } else {
                                        let _ = gui_tx_clone
                                            .send(GuiEvent::CallStateChanged("connected".into()));
                                        let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                            "🟢 Đang trong cuộc gọi với {}",
                                            st.partner_name
                                        )));
                                    }
                                } else {
                                    let partner_id = st.thread_id.clone();
                                    let was_video = st.is_video;
                                    decline_now = true;
                                    let _ = gui_tx_clone
                                        .send(GuiEvent::CallStateChanged("free".into()));
                                    let _ = gui_tx_clone.send(GuiEvent::MessageSent {
                                        client_message_id: String::new(),
                                        thread_id: partner_id,
                                        text: if was_video {
                                            "📹 Cuộc gọi video đến (Đã từ chối)".into()
                                        } else {
                                            "📞 Cuộc gọi đến (Đã từ chối)".into()
                                        },
                                        msg_id: format!("call_{}", crate::login::unix_now()),
                                    });
                                }
                                let taken = if decline_now { guard.take() } else { None };
                                drop(guard);
                                drop(taken);
                                ctx_clone.request_repaint();

                                if is_group {
                                    let clean_gid = thread_id
                                        .trim_start_matches("group_")
                                        .trim_start_matches('g')
                                        .trim_start_matches('G')
                                        .to_string();
                                    let host_val: Value = group_host_call
                                        .parse::<u64>()
                                        .map(|n| json!(n))
                                        .unwrap_or_else(|_| json!(caller_id));
                                    let grp_call_type_wire: u8 = if is_video { 1 } else { 0 };
                                    let partners_val = if group_partners_str.is_empty() {
                                        "[]".to_string()
                                    } else {
                                        group_partners_str.clone()
                                    };
                                    if signalling_accept {
                                        let ans_extra = json!({
                                            "codec": codec_str,
                                            "extendData": ext,
                                            "rtcpAddress": rtcp_ip,
                                            "rtpAddress": rtp_ip,
                                            "status": 0
                                        });
                                        let req_12436 = json!({
                                            "calleeId": host_val,
                                            "callId": call_id,
                                            "callType": grp_call_type_wire,
                                            "hostCall": host_val,
                                            "status": 0,
                                            "session": sess_id,
                                            "partners": partners_val,
                                            "groupId": clean_gid,
                                            "data": serde_json::to_string(&ans_extra).unwrap_or_default()
                                        });
                                        let _ =
                                            dispatch_send_signal(&s_snap, 12436, &req_12436).await;
                                        let req_12043 = json!({
                                            "callId": call_id,
                                            "groupId": clean_gid,
                                            "hostCall": host_val,
                                            "status": 0,
                                            "session": sess_id
                                        });
                                        let _ =
                                            dispatch_send_signal(&s_snap, 12043, &req_12043).await;
                                        let req_12098 = json!({
                                            "callId": call_id,
                                            "hostCall": host_val,
                                            "callState": 3,
                                            "audioState": if mic_on_at_answer { 1 } else { 0 },
                                            "videoState": if is_video && !cam_start_off { 1 } else { 0 },
                                            "params": ""
                                        });
                                        let _ =
                                            dispatch_send_signal(&s_snap, 12098, &req_12098).await;
                                    } else {
                                        let req_12437 = json!({
                                            "calleeId": host_val,
                                            "callId": call_id,
                                            "callType": grp_call_type_wire,
                                            "hostCall": host_val,
                                            "status": 3,
                                            "data": "",
                                            "partners": partners_val,
                                            "groupId": clean_gid
                                        });
                                        let _ =
                                            dispatch_send_signal(&s_snap, 12437, &req_12437).await;
                                    }
                                }

                                let mut req_402 = json!({
                                    "callerId": caller_id,
                                    "callId": call_id,
                                    "status": if signalling_accept { 0 } else { 3 },
                                    "codec": codec_str,
                                    "rtcpAddress": rtcp_ip,
                                    "rtpAddress": rtp_ip,
                                    "session_id": sess_id,
                                });
                                if signalling_accept && !ext.is_empty() {
                                    req_402["extendData"] = json!(ext);
                                    req_402["subCommand"] = json!(3);
                                }
                                if call_dismissed_by_peer(&dismissed_set, call_id) {
                                    trace_line(
                                        "402_SKIP",
                                        format!("call_id={call_id} dismissed by peer"),
                                    );
                                } else {
                                    let _ = dispatch_send_signal(&s_snap, 402, &req_402).await;
                                }
                                if decline_now {
                                    mark_call_dismissed_by_peer(&dismissed_set, call_id);
                                }
                            }
                        });
                    }

                    CallEngineCmd::SetMediaState {
                        is_on_mic,
                        is_on_cam,
                    } => {
                        let s_snap = session.lock().await.clone();
                        let mut guard = active_call.lock().await;
                        if let Some(ref mut st) = *guard {
                            st.is_video = st.is_video || is_on_cam;
                            st.cam_enabled = is_on_cam;
                            let mut media_failed = false;
                            let effective_mic_on = st.hold_gate.set_mic_on(is_on_mic);
                            st.hold_gate.note_mic_announced(effective_mic_on);
                            if st.media.is_none() && is_on_cam && can_upgrade_call_media(st) {
                                let rtcp_addr = if st.rtcp_ip.trim().is_empty() {
                                    st.rtp_ip.clone()
                                } else {
                                    st.rtcp_ip.clone()
                                };
                                let start_ok =
                                    match crate::media::MediaHandle::start_with_sockets(
                                        st.rtp_ip.clone(),
                                        rtcp_addr,
                                        st.from_uid_u32,
                                        st.partner_uid_u32,
                                        st.is_caller,
                                        st.relay_token,
                                        st.udp_rtp_sock.clone(),
                                        st.udp_rtcp_sock.clone(),
                                        st.slot_cell
                                            .load(std::sync::atomic::Ordering::Relaxed),
                                        Some(st.slot_cell.clone()),
                                        true,
                                        Some(gui_tx.clone()),
                                        Some(egui_ctx.clone()),
                                        st.codecs.clone(),
                                        Some(st.relay_token_cell.clone()),
                                        upgrade_media_start_state(
                                            effective_mic_on,
                                            is_on_cam,
                                            st.screen_sharing_self,
                                        ),
                                    ) {
                                        Ok(m) => {
                                            st.media = Some(m);
                                            true
                                        }
                                        Err(e) => {
                                            eprintln!("media start failed: {e}");
                                            trace_line(
                                                "MEDIA_FAIL",
                                                format!(
                                                    "call_id={} media start failed: {e}",
                                                    st.call_id
                                                ),
                                            );
                                            false
                                        }
                                    };
                                if matches!(
                                    media_connect_decision(start_ok),
                                    MediaConnectDecision::FailCleanup
                                ) {
                                    media_failed = true;
                                    st.cam_enabled = false;
                                    let _ = gui_tx.send(GuiEvent::StatusUpdate(
                                        "⚠️ Không mở được camera cho cuộc gọi".into(),
                                    ));
                                }
                            }
                            let eff_is_on_cam = is_on_cam && !media_failed;
                            if let Some(media) = &st.media {
                                media.set_mic_muted(!effective_mic_on);
                                media.set_cam_enabled(is_on_cam);
                                media.set_video(st.is_video);
                            }
                            for leg in &st.extra_legs {
                                if let Some(media) = &leg.media {
                                    media.set_mic_muted(!effective_mic_on);
                                    media.set_cam_enabled(is_on_cam);
                                    media.set_video(st.is_video);
                                }
                            }
                            let is_group = st.is_group;
                            let group_tid = st.thread_id.clone();
                            let group_host = st.group_host_call.clone();
                            let self_uid32 = st.from_uid_u32;
                            let group_cid = st.call_id;
                            if is_group {
                                if let (Some(rsock), Ok(target)) =
                                    (&st.udp_rtp_sock, st.rtp_ip.parse::<std::net::SocketAddr>())
                                {
                                    let pkt_lay = build_zrtp_group_video_layers_packet(
                                        st.from_uid_u32,
                                        st.relay_token,
                                        if eff_is_on_cam { 1 } else { 0 },
                                    );
                                    let _ = rsock.try_send_to(&pkt_lay, target);
                                }
                            }
                            let mut targets = vec![(st.partner_id.clone(), st.call_id)];
                            for leg in &st.extra_legs {
                                targets.push((leg.partner_id.clone(), leg.call_id));
                            }
                            tokio::spawn(async move {
                                if is_group {
                                    let clean_gid = group_tid
                                        .trim_start_matches("group_")
                                        .trim_start_matches('g')
                                        .trim_start_matches('G')
                                        .to_string();
                                    let host_val: Value = group_host
                                        .parse::<u64>()
                                        .or_else(|_| clean_gid.parse::<u64>())
                                        .map(|n| json!(n))
                                        .unwrap_or_else(|_| json!(clean_gid));
                                    let req_12098 = json!({
                                        "callId": group_cid,
                                        "hostCall": host_val,
                                        "userId": self_uid32 as u64,
                                        "callState": 3,
                                        "audioState": if is_on_mic { 1 } else { 0 },
                                        "videoState": if eff_is_on_cam { 1 } else { 0 },
                                        "params": ""
                                    });
                                    let _ = dispatch_send_signal(&s_snap, 12098, &req_12098).await;
                                }
                                for (pid, cid) in targets {
                                    let req_12006 = json!({
                                        "calleeId": pid,
                                        "callId": cid,
                                        "isOnCam": if eff_is_on_cam { 1 } else { 0 },
                                        "isOnMic": if effective_mic_on { 1 } else { 0 },
                                        "data": ""
                                    });
                                    let _ = dispatch_send_signal(&s_snap, 12006, &req_12006).await;
                                }
                            });
                        }
                    }

                    CallEngineCmd::SetHold { hold } => {
                        let s_snap = session.lock().await.clone();
                        let signal = {
                            let mut guard = active_call.lock().await;
                            match guard.as_mut() {
                                Some(st) if !st.is_group => match st.hold_gate.apply_hold(hold) {
                                    Some(cmd) => {
                                        let effective = st.hold_gate.effective_mic_on();
                                        if let Some(media) = &st.media {
                                            media.set_mic_muted(!effective);
                                        }
                                        for leg in &st.extra_legs {
                                            if let Some(media) = &leg.media {
                                                media.set_mic_muted(!effective);
                                            }
                                        }
                                        let resume_announce = st
                                            .hold_gate
                                            .take_resume_unmute_announcement()
                                            .then_some((st.call_id, st.cam_enabled));
                                        Some((cmd, st.partner_id.clone(), resume_announce))
                                    }
                                    None => None,
                                },
                                _ => None,
                            }
                        };
                        if let Some((cmd, partner_id, resume_announce)) = signal {
                            tokio::spawn(async move {
                                let _ = dispatch_send_signal(
                                    &s_snap,
                                    cmd,
                                    &build_hold_body(&json!({ "toId": partner_id.clone() })),
                                )
                                .await;
                                if let Some((call_id, cam_on)) = resume_announce {
                                    let req_12006 = json!({
                                        "calleeId": partner_id,
                                        "callId": call_id,
                                        "isOnCam": if cam_on { 1 } else { 0 },
                                        "isOnMic": 1,
                                        "data": ""
                                    });
                                    let _ =
                                        dispatch_send_signal(&s_snap, 12006, &req_12006).await;
                                }
                            });
                        }
                    }
                    CallEngineCmd::SetScreenShare { sharing, is_on_mic } => {
                        let s_snap = session.lock().await.clone();
                        let self_uin = s_snap
                            .login
                            .as_ref()
                            .map(|l| l.uin.clone())
                            .unwrap_or_default();
                        let mut guard = active_call.lock().await;
                        if let Some(ref mut st) = *guard {
                            if sharing && st.screen_sharing && !st.screen_sharing_self {
                                continue;
                            }
                            if screen_share_outbound_decision(
                                sharing,
                                SCREEN_SHARE_MEDIA_AVAILABLE,
                            ) == ScreenShareOutboundDecision::RefuseUnavailable
                            {
                                let _ = gui_tx.send(GuiEvent::Toast(
                                    SCREEN_SHARE_UNAVAILABLE_TEXT.to_string(),
                                ));
                                egui_ctx.request_repaint();
                                continue;
                            }
                            let (new_cam, new_before) = apply_self_screen_share_transition(
                                st.cam_enabled,
                                st.cam_before_screen_share,
                                sharing,
                            );
                            st.cam_enabled = new_cam;
                            st.cam_before_screen_share = new_before;
                            st.screen_sharing = sharing;
                            st.screen_sharing_self = sharing;
                            st.screen_sharer_uid = if sharing {
                                self_uin.clone()
                            } else {
                                String::new()
                            };
                            if let Some(media) = &st.media {
                                media.set_cam_enabled(new_cam);
                            }
                            for leg in &st.extra_legs {
                                if let Some(media) = &leg.media {
                                    media.set_cam_enabled(new_cam);
                                }
                            }
                            let is_group = st.is_group;
                            let partner_id = st.partner_id.clone();
                            let call_id = st.call_id;
                            let thread_id = st.thread_id.clone();
                            let group_host = st.group_host_call.clone();
                            let from_uid_u32 = st.from_uid_u32;
                            let _ = gui_tx.send(GuiEvent::CallScreenShareChanged {
                                sharing,
                                self_sharing: sharing,
                                sharer_uid: st.screen_sharer_uid.clone(),
                                sharer_name: String::new(),
                                show_share_screen_btn: st.show_share_screen_btn,
                                cam_enabled: new_cam,
                            });
                            let status = if sharing {
                                SCREEN_SHARE_STATUS_START
                            } else {
                                SCREEN_SHARE_STATUS_STOP
                            };
                            tokio::spawn(async move {
                                if is_group {
                                    let clean_gid = thread_id
                                        .trim_start_matches("group_")
                                        .trim_start_matches('g')
                                        .trim_start_matches('G')
                                        .to_string();
                                    let host_val: Value = group_host
                                        .parse::<u64>()
                                        .or_else(|_| clean_gid.parse::<u64>())
                                        .map(|n| json!(n))
                                        .unwrap_or_else(|_| json!(clean_gid));
                                    let share_id: Value = if sharing {
                                        json!(from_uid_u32 as u64)
                                    } else {
                                        json!(0)
                                    };
                                    let req_12044 = json!({
                                        "userId": from_uid_u32 as u64,
                                        "callId": call_id,
                                        "hostCall": host_val,
                                        "status": status,
                                        "audioState": if is_on_mic { 1 } else { 0 },
                                        "videoState": if new_cam { 1 } else { 0 },
                                        "data": json!({ "shareScreenId": share_id }).to_string(),
                                    });
                                    let _ = dispatch_send_signal(&s_snap, 12044, &req_12044).await;
                                } else {
                                    let req_12064 = json!({
                                        "uidTo": partner_id,
                                        "callId": call_id,
                                        "status": status,
                                    });
                                    let _ = dispatch_send_signal(&s_snap, 12064, &req_12064).await;
                                }
                            });
                        }
                    }

                    CallEngineCmd::InviteGroupMembers { user_ids } => {
                        if user_ids.is_empty() {
                            continue;
                        }
                        let s_snap = session.lock().await.clone();
                        let mut guard = active_call.lock().await;
                        if let Some(ref mut st) = *guard {
                            let call_id = st.call_id;
                            let thread_id = st.thread_id.clone();
                            let grp_name = st.partner_name.clone();
                            let is_video = st.is_video;
                            let sess_id = st.sess_id.clone();
                            let rtp_ip = st.rtp_ip.clone();
                            let rtcp_ip = st.rtcp_ip.clone();
                            let extend_str = st.extend_data.clone();
                            let host_call = st.group_host_call.clone();
                            let group_max_users = st.group_max_users;
                            let mut existing_partners: Vec<String> =
                                serde_json::from_str(&st.group_partners_str).unwrap_or_default();
                            for uid in &user_ids {
                                if !uid.is_empty() && !existing_partners.contains(uid) {
                                    existing_partners.push(uid.clone());
                                }
                                let u32_id = uid_str_to_u32(uid);
                                if u32_id != 0
                                    && u32_id != st.from_uid_u32
                                    && !st.group_pending_uids.contains(&u32_id)
                                    && !st.group_active_uids.contains(&u32_id)
                                {
                                    st.group_pending_uids.push(u32_id);
                                }
                            }
                            st.group_partners_str = serde_json::to_string(&existing_partners)
                                .unwrap_or_else(|_| "[]".into());
                            let gui_tx_clone = gui_tx.clone();
                            let ctx_clone = egui_ctx.clone();
                            drop(guard);

                            tokio::spawn(async move {
                                let clean_gid = thread_id
                                    .trim_start_matches("group_")
                                    .trim_start_matches('g')
                                    .trim_start_matches('G')
                                    .to_string();
                                let grp_call_type_wire: u8 = if is_video { 1 } else { 0 };
                                let host_u64 = host_call
                                    .parse::<u64>()
                                    .unwrap_or_else(|_| uid_str_to_u32(&host_call) as u64);
                                let codec_str = "[{\"dynamicFptime\":0,\"frmPtime\":20,\"name\":\"opus/16000/1\",\"payload\":112}]\n";
                                let max_users = if group_max_users == 0 {
                                    GROUP_CALL_MAX_USERS_FALLBACK
                                } else {
                                    group_max_users
                                };
                                let inner_meta = json!({
                                    "extraData": "",
                                    "groupAvatar": "",
                                    "groupName": grp_name,
                                    "hostCall": host_u64,
                                    "maxUsers": max_users,
                                    "noiseId": user_ids
                                });
                                let outer_data = json!({
                                    "codec": codec_str,
                                    "data": serde_json::to_string(&inner_meta).unwrap_or_default(),
                                    "extendData": extend_str,
                                    "rtcpAddress": rtcp_ip,
                                    "rtcpAddressIPv6": "",
                                    "rtpAddress": rtp_ip,
                                    "rtpAddressIPv6": ""
                                });
                                let partners_new_str = serde_json::to_string(&user_ids)
                                    .unwrap_or_else(|_| "[]".into());
                                let req_12435 = json!({
                                    "calleeId": host_u64,
                                    "callId": call_id,
                                    "callType": grp_call_type_wire,
                                    "hostCall": host_u64,
                                    "data": serde_json::to_string(&outer_data).unwrap_or_default(),
                                    "session": sess_id,
                                    "partners": partners_new_str,
                                    "groupId": clean_gid
                                });
                                let _ = dispatch_send_signal(&s_snap, 12435, &req_12435).await;
                                let _ = gui_tx_clone.send(GuiEvent::StatusUpdate(format!(
                                    "📨 Đã mời thêm {} thành viên vào cuộc gọi nhóm",
                                    user_ids.len()
                                )));
                                ctx_clone.request_repaint();
                            });
                        }
                    }

                    CallEngineCmd::EndCall => {
                        let s_snap = session.lock().await.clone();
                        let taken = active_call.lock().await.take();
                        crate::media::clear_group_participants();
                        if let Some(mut st) = taken {
                            let duration_sec = if st.is_connected {
                                st.started_at.elapsed().as_secs()
                            } else {
                                0
                            };
                            let thread_id = st.thread_id.clone();
                            let partner_id = st.partner_id.clone();
                            let call_id = st.call_id;
                            let dismissed = call_dismissed_by_peer(&dismissed_by_peer, call_id);
                            mark_call_dismissed_by_peer(&dismissed_by_peer, call_id);
                            let call_type = CallType::from_flags(st.is_video, st.is_group) as u8;
                            let leg_call_type: u8 = if st.is_video { 3 } else { 1 };
                            let rtp_ip = st.rtp_ip.clone();
                            let rtcp_ip = st.rtcp_ip.clone();
                            let sess_id = st.sess_id.clone();
                            let is_group = st.is_group;
                            let is_caller = st.is_caller;
                            let is_connected = st.is_connected;
                            let group_host_call = st.group_host_call.clone();
                            let group_partners_str = st.group_partners_str.clone();
                            let extra_hangup: Vec<(String, i64, bool)> = st
                                .extra_legs
                                .drain(..)
                                .map(|l| (l.partner_id.clone(), l.call_id, l.is_connected))
                                .collect();

                            if !thread_id.is_empty() {
                                let is_vid_call = matches!(
                                    call_type,
                                    x if x == CallType::DirectVideo as u8 || x == CallType::GroupVideo as u8
                                );
                                let label = match (is_caller, is_vid_call) {
                                    (true, true) => {
                                        format!("📹 Cuộc gọi video đi ({duration_sec}s)")
                                    }
                                    (true, false) => format!("📞 Cuộc gọi đi ({duration_sec}s)"),
                                    (false, true) => {
                                        format!("📹 Cuộc gọi video đến ({duration_sec}s)")
                                    }
                                    (false, false) => format!("📞 Cuộc gọi đến ({duration_sec}s)"),
                                };
                                let _ = gui_tx.send(GuiEvent::MessageSent {
                                    client_message_id: String::new(),
                                    thread_id: thread_id.clone(),
                                    text: label,
                                    msg_id: format!("call_{}", crate::login::unix_now()),
                                });
                            }
                            let _ = gui_tx.send(GuiEvent::CallStateChanged("free".into()));
                            egui_ctx.request_repaint();

                            tokio::spawn(async move {
                                if is_group {
                                    let clean_gid = thread_id
                                        .trim_start_matches("group_")
                                        .trim_start_matches('g')
                                        .trim_start_matches('G')
                                        .to_string();
                                    let grp_call_type_wire: u8 =
                                        if call_type == CallType::GroupVideo as u8 {
                                            1
                                        } else {
                                            0
                                        };
                                    let cmd_code = if is_connected { 12438 } else { 12437 };
                                    let host_val: Value = group_host_call
                                        .parse::<u64>()
                                        .map(|n| json!(n))
                                        .unwrap_or_else(|_| json!(group_host_call));
                                    let partners_val = if group_partners_str.is_empty() {
                                        "[]".to_string()
                                    } else {
                                        group_partners_str.clone()
                                    };
                                    let body = json!({
                                        "calleeId": host_val,
                                        "callId": call_id,
                                        "callType": grp_call_type_wire,
                                        "hostCall": host_val,
                                        "data": "",
                                        "partners": partners_val,
                                        "groupId": clean_gid
                                    });
                                    let _ = dispatch_send_signal(&s_snap, cmd_code, &body).await;
                                } else if is_caller && !is_connected {
                                    let req_405 = json!({
                                        "toId": partner_id,
                                        "callId": call_id,
                                        "callType": leg_call_type
                                    });
                                    let _ = dispatch_send_signal(&s_snap, 405, &req_405).await;
                                } else if !is_caller && !is_connected {
                                    if dismissed {
                                        trace_line(
                                            "402_SKIP",
                                            format!("call_id={call_id} dismissed by peer"),
                                        );
                                    } else {
                                        let req_402 = json!({
                                            "callerId": partner_id,
                                            "callId": call_id,
                                            "status": 3,
                                            "codec": "",
                                            "rtcpAddress": rtcp_ip,
                                            "rtpAddress": rtp_ip,
                                            "session_id": sess_id
                                        });
                                        let _ =
                                            dispatch_send_signal(&s_snap, 402, &req_402).await;
                                    }
                                } else {
                                    let req_409 = json!({
                                        "toId": partner_id,
                                        "callId": call_id
                                    });
                                    let _ = dispatch_send_signal(&s_snap, 409, &req_409).await;
                                    let req_406 = json!({
                                        "callId": call_id,
                                        "partnerId": partner_id,
                                        "status": 0,
                                        "data": "{}",
                                        "duration": duration_sec,
                                        "role": if is_caller { 1 } else { 0 }
                                    });
                                    let _ = dispatch_send_signal(&s_snap, 406, &req_406).await;
                                }
                                for (ext_pid, ext_cid, ext_conn) in extra_hangup {
                                    if ext_conn {
                                        let r409 = json!({ "toId": ext_pid, "callId": ext_cid });
                                        let _ = dispatch_send_signal(&s_snap, 409, &r409).await;
                                    } else {
                                        let r405 = json!({
                                            "toId": ext_pid,
                                            "callId": ext_cid,
                                            "callType": leg_call_type
                                        });
                                        let _ = dispatch_send_signal(&s_snap, 405, &r405).await;
                                    }
                                }
                            });
                        }
                    }

                    CallEngineCmd::ControlEvent(voip_ctrl) => {
                        let act = voip_ctrl.get("act").and_then(Value::as_str).unwrap_or("");
                        let data = voip_ctrl.get("data").cloned().unwrap_or(Value::Null);
                        trace_line(
                            "EVT",
                            format!(
                                "act={act} ts={}",
                                voip_ctrl
                                    .get("data")
                                    .and_then(|d| d.get("ts"))
                                    .cloned()
                                    .unwrap_or(Value::Null)
                            ),
                        );
                        trace_line("EVT", format!("act={act} data={data}"));
                        crate::voip_log::log_signal_media(act, &event_media_params(&data));
                        let ev_call_id = data
                            .get("callId")
                            .or_else(|| data.get("id"))
                            .and_then(|v| {
                                v.as_i64()
                                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                            })
                            .unwrap_or(0);
                        let s_snap = session.lock().await.clone();

                        match act {
                            "ring_ring" | "group_ring_ring" => {
                                let mut guard = active_call.lock().await;
                                let Some(st) = guard.as_mut() else {
                                    continue;
                                };
                                let matches_leg = ev_call_id == 0
                                    || ev_call_id == st.call_id
                                    || st.extra_legs.iter().any(|l| l.call_id == ev_call_id);
                                if !matches_leg {
                                    continue;
                                }
                                if st.is_caller && !st.is_connected {
                                    let _ =
                                        gui_tx.send(GuiEvent::CallStateChanged("ringing".into()));
                                    let _ = gui_tx.send(GuiEvent::StatusUpdate(
                                        "🔔 Thiết bị của người nhận đang đổ chuông…".into(),
                                    ));
                                    egui_ctx.request_repaint();
                                }
                            }
                            "answer" | "group_answer" => {
                                trace_line("CTRL_ANSWER", format!("{voip_ctrl}"));
                                let status = data
                                    .get("status")
                                    .and_then(|v| {
                                        v.as_i64().or_else(|| {
                                            v.as_str().and_then(|s| s.trim().parse::<i64>().ok())
                                        })
                                    })
                                    .unwrap_or(0);
                                let mut guard = active_call.lock().await;
                                trace_line(
                                    "ANSWER_EVT",
                                    format!(
                                        "ev_call_id={} status={} state={}",
                                        ev_call_id,
                                        status,
                                        guard
                                            .as_ref()
                                            .map(|st| format!(
                                                "call_id={} connected={} caller={}",
                                                st.call_id, st.is_connected, st.is_caller
                                            ))
                                            .unwrap_or_else(|| "None".into())
                                    ),
                                );
                                if guard.is_none() {
                                    let self_uin = s_snap
                                        .login
                                        .as_ref()
                                        .map(|l| l.uin.clone())
                                        .unwrap_or_default();
                                    let self_uid32 = s_snap
                                        .zpw_sek
                                        .as_deref()
                                        .and_then(|sek| sek.split('.').nth(1))
                                        .unwrap_or("");
                                    let uid_n =
                                        data.get("uidN").and_then(Value::as_str).unwrap_or("");
                                    let uid_from = data
                                        .get("uidFrom")
                                        .and_then(|v| match v {
                                            Value::String(s) => Some(s.to_string()),
                                            Value::Number(n) => Some(n.to_string()),
                                            _ => None,
                                        })
                                        .unwrap_or_default();
                                    let is_from_peer = (!uid_n.is_empty() && uid_n != self_uin)
                                        || (!uid_from.is_empty() && uid_from != self_uid32);
                                    let media_p = event_media_params(&data);
                                    let has_invite_media = !media_p
                                        .get("sessId")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .is_empty()
                                        || !media_p
                                            .get("extendData")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .is_empty();
                                    if ev_call_id != 0
                                        && is_from_peer
                                        && (status == 5
                                            || (matches!(status, 0 | 3) && has_invite_media))
                                    {
                                        drop(guard);
                                        if call_dismissed_by_peer(&dismissed_by_peer, ev_call_id) {
                                            trace_line(
                                                "ANSWER_IGNORE",
                                                format!("call_id={ev_call_id} dismissed by peer"),
                                            );
                                            continue;
                                        }
                                        let mut synth = voip_ctrl.clone();
                                        if let Some(obj) = synth.as_object_mut() {
                                            obj.insert(
                                                "act".into(),
                                                json!(if act == "group_answer" {
                                                    "group_request"
                                                } else {
                                                    "request"
                                                }),
                                            );
                                        }
                                        let _ =
                                            cmd_tx_inner.send(CallEngineCmd::ControlEvent(synth));
                                    }
                                    continue;
                                }
                                let Some(st_check) = guard.as_ref() else {
                                    continue;
                                };
                                let is_primary_leg =
                                    ev_call_id == 0 || ev_call_id == st_check.call_id;
                                let extra_leg_idx = st_check
                                    .extra_legs
                                    .iter()
                                    .position(|l| l.call_id == ev_call_id);
                                if !is_primary_leg && extra_leg_idx.is_none() {
                                    continue;
                                }
                                if is_primary_leg && st_check.is_connected {
                                    if st_check.is_group {
                                        let ans_status = data
                                            .get("extraData")
                                            .and_then(Value::as_str)
                                            .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                            .and_then(|v| v.get("status").and_then(Value::as_i64))
                                            .unwrap_or(status);
                                        if let Some(fid) = data
                                            .get("fromId")
                                            .and_then(|v| {
                                                v.as_u64().or_else(|| {
                                                    v.as_str().and_then(|s| s.parse().ok())
                                                })
                                            })
                                            .map(|v| v as u32)
                                        {
                                            if fid != 0 && fid != st_check.from_uid_u32 {
                                                if let Some(st) = guard.as_mut() {
                                                    st.group_pending_uids.retain(|&u| u != fid);
                                                    if ans_status == 0 {
                                                        if !st.group_active_uids.contains(&fid) {
                                                            st.group_active_uids.push(fid);
                                                        }
                                                        if let (Some(rsock), Ok(target)) = (
                                                            &st.udp_rtp_sock,
                                                            st.rtp_ip
                                                                .parse::<std::net::SocketAddr>(),
                                                        ) {
                                                            let pkt_sub =
                                                                build_zrtp_group_subscribe_video_packet(
                                                                    st.from_uid_u32,
                                                                    st.relay_token,
                                                                    1,
                                                                    &st.group_active_uids,
                                                                );
                                                            let _ =
                                                                rsock.try_send_to(&pkt_sub, target);
                                                        }
                                                    } else {
                                                        st.group_active_uids.retain(|&u| u != fid);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    continue;
                                }
                                if let Some(idx) = extra_leg_idx {
                                    if st_check.extra_legs[idx].is_connected {
                                        continue;
                                    }
                                }

                                let eff_status = if act == "group_answer" {
                                    data.get("extraData")
                                        .and_then(Value::as_str)
                                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                        .and_then(|v| v.get("status").and_then(Value::as_i64))
                                        .unwrap_or(status)
                                } else {
                                    status
                                };

                                if !st_check.is_caller {
                                    // Callee receiving an answer event before accepting locally:
                                    // 1) Group call: if from another member, record them in active list and keep ringing.
                                    if st_check.is_group {
                                        let fid = data
                                            .get("fromId")
                                            .and_then(|v| {
                                                v.as_u64().or_else(|| {
                                                    v.as_str().and_then(|s| s.parse().ok())
                                                })
                                            })
                                            .map(|v| v as u32)
                                            .unwrap_or(0);
                                        if fid != 0 && fid != st_check.from_uid_u32 {
                                            if let Some(st) = guard.as_mut() {
                                                st.group_pending_uids.retain(|&u| u != fid);
                                                if eff_status == 0
                                                    && !st.group_active_uids.contains(&fid)
                                                {
                                                    st.group_active_uids.push(fid);
                                                }
                                            }
                                            continue;
                                        }
                                    }

                                    // 2) Native Zalo callee benign status=5 packet ~0–1s into incoming call.
                                    if status == 5 {
                                        continue;
                                    }

                                    // 3) Call was answered on another device (e.g. mobile phone, eff_status == 0)
                                    //    or rejected/ended on another device (eff_status != 0).
                                    // Dismiss ringing on this desktop client and clean up active call resources.
                                    let is_group = st_check.is_group;
                                    trace_line(
                                        "DISMISS",
                                        format!(
                                            "mobile handled call {}, eff_status={}",
                                            ev_call_id, eff_status
                                        ),
                                    );
                                    let taken = guard.take();
                                    drop(guard);
                                    drop(taken);
                                    mark_call_dismissed_by_peer(&dismissed_by_peer, ev_call_id);
                                    let _ = gui_tx.send(GuiEvent::CallStateChanged("free".into()));
                                    let msg = if eff_status == 0 {
                                        if is_group {
                                            "Cuộc gọi nhóm đã được trả lời trên thiết bị khác"
                                        } else {
                                            "Cuộc gọi đã được trả lời trên thiết bị khác"
                                        }
                                    } else {
                                        "Cuộc gọi đã kết thúc từ thiết bị khác"
                                    };
                                    let _ = gui_tx.send(GuiEvent::StatusUpdate(msg.into()));
                                    egui_ctx.request_repaint();
                                    continue;
                                }

                                if eff_status == 0 {
                                    let mut media_failed = false;
                                    let s_cleanup = s_snap.clone();
                                    if let Some(st) = guard.as_mut() {
                                        // If an extra leg answered first before primary connected, promote it to primary!
                                        if let Some(idx) = extra_leg_idx {
                                            if !st.is_connected {
                                                st.swap_with_extra_leg(idx);
                                                renumber_leg_slots(&st.slot_cell, &st.extra_legs);
                                            } else {
                                                // Primary is already connected; connect this additional member leg in parallel!
                                                let is_vid = st.is_video;
                                                let effective_mic_on =
                                                    st.hold_gate.effective_mic_on();
                                                let cam_on = st.cam_enabled;
                                                let screen_sharing_self = st.screen_sharing_self;
                                                let leg_started = {
                                                    let ans_media = event_media_params(&data);
                                                    let (leg_codecs, used_primary_fallback) =
                                                        extra_leg_codecs_from_answer(
                                                            &ans_media,
                                                            &st.codecs,
                                                        );
                                                    if used_primary_fallback {
                                                        trace_line(
                                                            "MEDIA",
                                                            format!(
                                                                "extra leg call_id={} answer carried no codecs; using primary codecs",
                                                                st.extra_legs[idx].call_id
                                                            ),
                                                        );
                                                    }
                                                    let leg = &mut st.extra_legs[idx];
                                                    leg.codecs = leg_codecs;
                                                    if let Some(sel_srv) = ans_media
                                                        .get("rtpSerIp")
                                                        .or_else(|| ans_media.get("rtpIP"))
                                                        .and_then(Value::as_str)
                                                        .map(str::trim)
                                                        .filter(|s| !s.is_empty())
                                                    {
                                                        leg.rtp_ip = sel_srv.to_string();
                                                        leg.rtcp_ip = sel_srv.to_string();
                                                        if let Some(&tok) =
                                                            leg.server_tokens.get(sel_srv)
                                                        {
                                                            leg.relay_token = tok;
                                                            leg.relay_token_cell.store(
                                                                tok,
                                                                std::sync::atomic::Ordering::Relaxed,
                                                            );
                                                        }
                                                    }
                                                    if let (Some(rsock), Ok(target)) = (
                                                        &leg.udp_rtp_sock,
                                                        leg.rtp_ip.parse::<std::net::SocketAddr>(),
                                                    ) {
                                                        let pkt_p = build_zrtp_ping_packet(
                                                            leg.from_uid_u32,
                                                            leg.relay_token,
                                                            &leg.sess_id,
                                                        );
                                                        let _ = rsock.try_send_to(&pkt_p, target);
                                                    }
                                                    let start_result =
                                                        crate::media::MediaHandle::start_with_sockets(
                                                            leg.rtp_ip.clone(),
                                                            leg.rtcp_ip.clone(),
                                                            leg.from_uid_u32,
                                                            leg.partner_uid_u32,
                                                            true,
                                                            leg.relay_token,
                                                            leg.udp_rtp_sock.clone(),
                                                            leg.udp_rtcp_sock.clone(),
                                                            leg.slot_cell.load(
                                                                std::sync::atomic::Ordering::Relaxed,
                                                            ),
                                                            Some(leg.slot_cell.clone()),
                                                            is_vid,
                                                            Some(gui_tx.clone()),
                                                            Some(egui_ctx.clone()),
                                                            leg.codecs.clone(),
                                                            Some(leg.relay_token_cell.clone()),
                                                            extra_leg_media_start_state(
                                                                effective_mic_on,
                                                                cam_on,
                                                                screen_sharing_self,
                                                            ),
                                                        );
                                                    match media_connect_decision(
                                                        start_result.is_ok(),
                                                    ) {
                                                        MediaConnectDecision::Connect => {
                                                            let started_media =
                                                                start_result.expect("checked ok");
                                                            leg.media = Some(started_media);
                                                            leg.is_connected = true;
                                                            Some((
                                                                leg.call_id,
                                                                leg.partner_id.clone(),
                                                            ))
                                                        }
                                                        MediaConnectDecision::FailCleanup => {
                                                            if let Err(e) = start_result {
                                                                eprintln!(
                                                                    "media start failed: {e}"
                                                                );
                                                                trace_line(
                                                                    "MEDIA_FAIL",
                                                                    format!(
                                                                        "call_id={} media start failed: {e}",
                                                                        leg.call_id
                                                                    ),
                                                                );
                                                            }
                                                            None
                                                        }
                                                    }
                                                };
                                                match leg_started {
                                                    Some((l_cid, l_pid)) => {
                                                        let s_cl = s_snap.clone();
                                                        tokio::spawn(async move {
                                                            let req_408 = json!({
                                                                "calleeId": l_pid,
                                                                "callId": l_cid
                                                            });
                                                            let _ = dispatch_send_signal(
                                                                &s_cl, 408, &req_408,
                                                            )
                                                            .await;
                                                        });
                                                    }
                                                    None => {
                                                        st.extra_legs.remove(idx);
                                                        renumber_leg_slots(
                                                            &st.slot_cell,
                                                            &st.extra_legs,
                                                        );
                                                    }
                                                }
                                                egui_ctx.request_repaint();
                                                continue;
                                            }
                                        }

                                        st.is_connected = true;
                                        st.started_at = std::time::Instant::now();
                                        if act == "group_answer" {
                                            if let Some(fid) = data
                                                .get("fromId")
                                                .and_then(|v| {
                                                    v.as_u64().or_else(|| {
                                                        v.as_str().and_then(|s| s.parse().ok())
                                                    })
                                                })
                                                .map(|v| v as u32)
                                            {
                                                if fid != 0 && fid != st.from_uid_u32 {
                                                    st.partner_uid_u32 = fid;
                                                    st.group_pending_uids.retain(|&u| u != fid);
                                                    if !st.group_active_uids.contains(&fid) {
                                                        st.group_active_uids.push(fid);
                                                    }
                                                }
                                            }
                                        }
                                        let ans_media = event_media_params(&data);
                                        st.codecs = parse_peer_codecs(&ans_media, &Value::Null);
                                        if let Some(sel_srv) = ans_media
                                            .get("rtpSerIp")
                                            .or_else(|| ans_media.get("rtpIP"))
                                            .and_then(Value::as_str)
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                        {
                                            st.rtp_ip = sel_srv.to_string();
                                            st.rtcp_ip = sel_srv.to_string();
                                            if let Some(&tok) = st.server_tokens.get(sel_srv) {
                                                st.relay_token = tok;
                                                st.relay_token_cell.store(
                                                    tok,
                                                    std::sync::atomic::Ordering::Relaxed,
                                                );
                                            }
                                        }
                                        trace_line(
                                            "MEDIA",
                                            format!(
                                                "start caller=true rtp={} token={} video={}",
                                                st.rtp_ip, st.relay_token, st.is_video
                                            ),
                                        );
                                        if let (Some(rsock), Ok(target)) = (
                                            &st.udp_rtp_sock,
                                            st.rtp_ip.parse::<std::net::SocketAddr>(),
                                        ) {
                                            if st.is_group {
                                                let pkt_gp = build_zrtp_group_ping_packet(
                                                    st.from_uid_u32,
                                                    st.relay_token,
                                                    st.call_id as u32,
                                                    st.group_id_u32,
                                                    &st.sess_id,
                                                );
                                                let _ = rsock.try_send_to(&pkt_gp, target);
                                                let pkt_lay = build_zrtp_group_video_layers_packet(
                                                    st.from_uid_u32,
                                                    st.relay_token,
                                                    1,
                                                );
                                                let _ = rsock.try_send_to(&pkt_lay, target);
                                                let pkt_sub =
                                                    build_zrtp_group_subscribe_video_packet(
                                                        st.from_uid_u32,
                                                        st.relay_token,
                                                        2,
                                                        &[st.partner_uid_u32],
                                                    );
                                                let _ = rsock.try_send_to(&pkt_sub, target);
                                            } else {
                                                let pkt_p = build_zrtp_ping_packet(
                                                    st.from_uid_u32,
                                                    st.relay_token,
                                                    &st.sess_id,
                                                );
                                                let _ = rsock.try_send_to(&pkt_p, target);
                                            }
                                        }
                                        let is_group_call = st.is_group;
                                        if !(is_group_call
                                            && st.media.is_some()
                                            && st.relay_token != 0)
                                        {
                                            st.media = None;
                                            if st.is_group {
                                                crate::media::set_group_srtp_key(
                                                    Some(st.sess_id.clone()),
                                                    true,
                                                );
                                            } else {
                                                crate::media::set_group_srtp_key(None, false);
                                            }
                                            let start_ok = match crate::media::MediaHandle::start_with_sockets(
                                                st.rtp_ip.clone(),
                                                st.rtcp_ip.clone(),
                                                st.from_uid_u32,
                                                st.partner_uid_u32,
                                                st.is_caller,
                                                st.relay_token,
                                                st.udp_rtp_sock.clone(),
                                                st.udp_rtcp_sock.clone(),
                                                st.slot_cell.load(std::sync::atomic::Ordering::Relaxed),
                                                Some(st.slot_cell.clone()),
                                                st.is_video,
                                                Some(gui_tx.clone()),
                                                Some(egui_ctx.clone()),
                                                st.codecs.clone(),
                                                Some(st.relay_token_cell.clone()),
                                                primary_leg_media_start_state(
                                                    st.hold_gate.effective_mic_on(),
                                                    st.is_video,
                                                    st.cam_enabled,
                                                    st.screen_sharing_self,
                                                ),
                                            ) {
                                                Ok(m) => {
                                                    st.media = Some(m);
                                                    true
                                                }
                                                Err(e) => {
                                                    eprintln!("media start failed: {e}");
                                                    trace_line(
                                                        "MEDIA_FAIL",
                                                        format!(
                                                            "call_id={} media start failed: {e}",
                                                            st.call_id
                                                        ),
                                                    );
                                                    false
                                                }
                                            };
                                            if matches!(
                                                media_connect_decision(start_ok),
                                                MediaConnectDecision::FailCleanup
                                            ) {
                                                media_failed = true;
                                                st.is_connected = false;
                                            }
                                        }
                                        let call_id = st.call_id;
                                        let callee_id = st.partner_id.clone();
                                        let is_vid_now = st.is_video;
                                        let cam_now = st.cam_enabled;
                                        let mic_on_now = st.hold_gate.effective_mic_on();
                                        st.hold_gate.note_mic_announced(mic_on_now);
                                        let group_host_now = st.group_host_call.clone();
                                        let self_uid32_now = st.from_uid_u32;
                                        if !media_failed && is_group_call {
                                            tokio::spawn(async move {
                                                let host_val: Value = group_host_now
                                                    .parse::<u64>()
                                                    .map(|n| json!(n))
                                                    .unwrap_or_else(|_| json!(group_host_now));
                                                let req_12098 = json!({
                                                    "callId": call_id,
                                                    "hostCall": host_val,
                                                    "userId": self_uid32_now as u64,
                                                    "callState": 3,
                                                    "audioState": if mic_on_now { 1 } else { 0 },
                                                    "videoState": if is_vid_now && cam_now { 1 } else { 0 },
                                                    "params": ""
                                                });
                                                let _ = dispatch_send_signal(
                                                    &s_snap, 12098, &req_12098,
                                                )
                                                .await;
                                            });
                                        } else if !media_failed {
                                            tokio::spawn(async move {
                                                let req_408 = json!({
                                                    "calleeId": callee_id,
                                                    "callId": call_id
                                                });
                                                let _ =
                                                    dispatch_send_signal(&s_snap, 408, &req_408)
                                                        .await;
                                                if is_vid_now {
                                                    let req_12006 = json!({
                                                        "calleeId": callee_id,
                                                        "callId": call_id,
                                                        "isOnCam": if cam_now { 1 } else { 0 },
                                                        "isOnMic": if mic_on_now { 1 } else { 0 },
                                                        "data": ""
                                                    });
                                                    let _ = dispatch_send_signal(
                                                        &s_snap, 12006, &req_12006,
                                                    )
                                                    .await;
                                                }
                                            });
                                        }
                                    }
                                    if media_failed {
                                        if let Some(st) = guard.as_mut() {
                                            if !st.extra_legs.is_empty() {
                                                st.swap_with_extra_leg(0);
                                                st.extra_legs.remove(0);
                                                renumber_leg_slots(&st.slot_cell, &st.extra_legs);
                                                egui_ctx.request_repaint();
                                                continue;
                                            }
                                            if st.is_group {
                                                if let Some(fid) = data
                                                    .get("fromId")
                                                    .and_then(|v| {
                                                        v.as_u64().or_else(|| {
                                                            v.as_str().and_then(|s| s.parse().ok())
                                                        })
                                                    })
                                                    .map(|v| v as u32)
                                                {
                                                    st.group_pending_uids.retain(|&u| u != fid);
                                                    st.group_active_uids.retain(|&u| u != fid);
                                                }
                                                if !st.group_active_uids.is_empty()
                                                    || !st.group_pending_uids.is_empty()
                                                {
                                                    egui_ctx.request_repaint();
                                                    continue;
                                                }
                                            }
                                        }
                                        let taken = guard.take();
                                        let cancel_targets: Vec<(String, i64, bool)> =
                                            taken.as_ref().map(|st| {
                                                let mut v = vec![(
                                                    st.partner_id.clone(),
                                                    st.call_id,
                                                    st.is_video,
                                                )];
                                                v.extend(st.extra_legs.iter().map(|l| {
                                                    (l.partner_id.clone(), l.call_id, st.is_video)
                                                }));
                                                v
                                            }).unwrap_or_default();
                                        drop(guard);
                                        let reason = call_failure_reason(5);
                                        let _ = gui_tx
                                            .send(GuiEvent::StatusUpdate(reason.to_string()));
                                        for event in call_rejected_then_terminal(5) {
                                            let _ = gui_tx.send(event);
                                        }
                                        if let Some(st) = taken.as_ref() {
                                            let _ = gui_tx.send(GuiEvent::MessageSent {
                                                client_message_id: String::new(),
                                                thread_id: st.thread_id.clone(),
                                                text: if st.is_video {
                                                    format!(
                                                        "📹 Cuộc gọi video đi (0s) — {reason}"
                                                    )
                                                } else {
                                                    format!("📞 Cuộc gọi đi (0s) — {reason}")
                                                },
                                                msg_id: format!(
                                                    "call_{}",
                                                    crate::login::unix_now()
                                                ),
                                            });
                                        }
                                        drop(taken);
                                        tokio::spawn(async move {
                                            for (pid, cid, vid) in cancel_targets {
                                                let req_405 = json!({
                                                    "toId": pid,
                                                    "callId": cid,
                                                    "callType": if vid { 3 } else { 1 }
                                                });
                                                let _ = dispatch_send_signal(
                                                    &s_cleanup, 405, &req_405,
                                                )
                                                .await;
                                            }
                                        });
                                        egui_ctx.request_repaint();
                                        continue;
                                    }
                                    let _ =
                                        gui_tx.send(GuiEvent::CallStateChanged("connected".into()));
                                    let _ = gui_tx.send(GuiEvent::StatusUpdate(
                                        "🟢 Người nhận đã bắt máy — Đang trong cuộc gọi".into(),
                                    ));
                                } else if status == 5
                                    && st_check.started_at.elapsed()
                                        < std::time::Duration::from_secs(8)
                                    && !event_media_params(&data)
                                        .get("extendData")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .is_empty()
                                {
                                    continue;
                                } else {
                                    if let Some(idx) = extra_leg_idx {
                                        if let Some(st) = guard.as_mut() {
                                            st.extra_legs.remove(idx);
                                            renumber_leg_slots(&st.slot_cell, &st.extra_legs);
                                        }
                                        continue;
                                    }
                                    if let Some(st) = guard.as_mut() {
                                        if !st.extra_legs.is_empty() {
                                            st.swap_with_extra_leg(0);
                                            st.extra_legs.remove(0);
                                            renumber_leg_slots(&st.slot_cell, &st.extra_legs);
                                            continue;
                                        }
                                        if st.is_group {
                                            if let Some(fid) = data
                                                .get("fromId")
                                                .and_then(|v| {
                                                    v.as_u64().or_else(|| {
                                                        v.as_str().and_then(|s| s.parse().ok())
                                                    })
                                                })
                                                .map(|v| v as u32)
                                            {
                                                st.group_pending_uids.retain(|&u| u != fid);
                                                st.group_active_uids.retain(|&u| u != fid);
                                            }
                                            if !st.group_active_uids.is_empty()
                                                || !st.group_pending_uids.is_empty()
                                            {
                                                continue;
                                            }
                                        }
                                    }
                                    let taken = guard.take();
                                    drop(guard);
                                    let reason = call_failure_reason(status);
                                    let _ = gui_tx.send(GuiEvent::StatusUpdate(reason.to_string()));
                                    for event in call_rejected_then_terminal(status) {
                                        let _ = gui_tx.send(event);
                                    }
                                    if let Some(st) = taken {
                                        let _ = gui_tx.send(GuiEvent::MessageSent {
                                            client_message_id: String::new(),
                                            thread_id: st.thread_id.clone(),
                                            text: if st.is_video {
                                                format!("📹 Cuộc gọi video đi (0s) — {reason}")
                                            } else {
                                                format!("📞 Cuộc gọi đi (0s) — {reason}")
                                            },
                                            msg_id: format!("call_{}", crate::login::unix_now()),
                                        });
                                    }
                                }
                                egui_ctx.request_repaint();
                            }
                            "onoff_camera" => {
                                let mut guard = active_call.lock().await;
                                let Some(st) = guard.as_mut() else {
                                    continue;
                                };
                                if ev_call_id != 0 && ev_call_id != st.call_id {
                                    continue;
                                }
                                let Some(cam_type) = onoff_camera_type(&data) else {
                                    continue;
                                };
                                let was_enabled = st.peer_cam_enabled;
                                st.peer_cam_enabled = cam_type == 1;
                                if cam_type == 1
                                    && should_offer_video_upgrade(
                                        st.is_connected,
                                        st.is_video,
                                        st.video_upgrade_pending,
                                        st.peer_cam_enabled,
                                    )
                                {
                                    st.video_upgrade_pending = true;
                                    let _ = gui_tx.send(GuiEvent::IncomingCall {
                                        call_id: st.call_id,
                                        caller_id: st.thread_id.clone(),
                                        caller_name: st.partner_name.clone(),
                                        is_video: true,
                                        is_group: st.is_group,
                                        show_share_screen_btn: true,
                                    });
                                    egui_ctx.request_repaint();
                                } else if cam_type == 0 {
                                    st.video_upgrade_pending = false;
                                } else if cam_type == 1 && st.is_video && !was_enabled {
                                    let _ = gui_tx.send(GuiEvent::StatusUpdate(
                                        "📷 Đối phương đã bật camera".into(),
                                    ));
                                }
                            }
                            "share_screen" | "group_share_screen" => {
                                let mut guard = active_call.lock().await;
                                let Some(st) = guard.as_mut() else {
                                    continue;
                                };
                                let params_probe = data
                                    .get("params")
                                    .map(json_value_or_string)
                                    .unwrap_or(Value::Null);
                                let is_group_shape = act == "group_share_screen"
                                    || params_probe.get("shareScreenId").is_some()
                                    || params_probe.get("hostCall").is_some();
                                let parsed = if is_group_shape {
                                    parse_group_share_screen(&data, st.call_id)
                                } else {
                                    parse_share_screen_1to1(&data, st.call_id)
                                };
                                let Some(parsed) = parsed else {
                                    continue;
                                };
                                let self_uid_str = st.from_uid_u32.to_string();
                                let self_sharing = parsed.sharing
                                    && !parsed.share_screen_id.is_empty()
                                    && parsed.share_screen_id == self_uid_str;
                                let mut sharer_uid = parsed.share_screen_id.clone();
                                if parsed.sharing && sharer_uid.is_empty() && !st.is_group {
                                    sharer_uid = st.partner_id.clone();
                                }
                                st.screen_sharing = parsed.sharing;
                                st.screen_sharing_self = self_sharing;
                                st.screen_sharer_uid = if parsed.sharing {
                                    sharer_uid.clone()
                                } else {
                                    String::new()
                                };
                                let sharer_name = if !parsed.sharing || self_sharing {
                                    String::new()
                                } else if sharer_uid == st.partner_id
                                    || sharer_uid == st.partner_uid_u32.to_string()
                                {
                                    st.partner_name.clone()
                                } else {
                                    String::new()
                                };
                                let _ = gui_tx.send(GuiEvent::CallScreenShareChanged {
                                    sharing: parsed.sharing,
                                    self_sharing,
                                    sharer_uid: st.screen_sharer_uid.clone(),
                                    sharer_name,
                                    show_share_screen_btn: st.show_share_screen_btn,
                                    cam_enabled: st.cam_enabled,
                                });
                                egui_ctx.request_repaint();
                            }
                            "group_broadcast" => {
                                let mut guard = active_call.lock().await;
                                let Some(st) = guard.as_mut() else {
                                    continue;
                                };
                                if ev_call_id != 0 && ev_call_id != st.call_id {
                                    continue;
                                }
                                let call_state =
                                    data.get("callState").and_then(Value::as_i64).unwrap_or(0);
                                if let Some(uid) =
                                    data.get("userId").and_then(Value::as_u64).map(|v| v as u32)
                                {
                                    if uid != 0 && uid != st.from_uid_u32 {
                                        st.group_pending_uids.retain(|&u| u != uid);
                                        if call_state == 3 && !st.group_active_uids.contains(&uid) {
                                            st.group_active_uids.push(uid);
                                        }
                                        if st.partner_uid_u32 == 0
                                            || st.partner_uid_u32 == st.from_uid_u32
                                        {
                                            st.partner_uid_u32 = uid;
                                        }
                                        if let (Some(rsock), Ok(target)) = (
                                            &st.udp_rtp_sock,
                                            st.rtp_ip.parse::<std::net::SocketAddr>(),
                                        ) {
                                            let sub_list = if st.group_active_uids.is_empty() {
                                                vec![uid, st.partner_uid_u32]
                                            } else {
                                                st.group_active_uids.clone()
                                            };
                                            let pkt_sub = build_zrtp_group_subscribe_video_packet(
                                                st.from_uid_u32,
                                                st.relay_token,
                                                1,
                                                &sub_list,
                                            );
                                            let _ = rsock.try_send_to(&pkt_sub, target);
                                        }
                                    }
                                }
                                if call_state == 3 && st.is_caller && !st.is_connected {
                                    let was_connected = st.is_connected;
                                    if should_start_media_on_first_connect(
                                        was_connected,
                                        st.media.is_some(),
                                    ) {
                                        crate::media::set_group_srtp_key(
                                            Some(st.sess_id.clone()),
                                            true,
                                        );
                                        if let Err(e) =
                                            crate::media::MediaHandle::start_with_sockets(
                                                st.rtp_ip.clone(),
                                                st.rtcp_ip.clone(),
                                                st.from_uid_u32,
                                                st.partner_uid_u32,
                                                st.is_caller,
                                                st.relay_token,
                                                st.udp_rtp_sock.clone(),
                                                st.udp_rtcp_sock.clone(),
                                                st.slot_cell
                                                    .load(std::sync::atomic::Ordering::Relaxed),
                                                Some(st.slot_cell.clone()),
                                                st.is_video,
                                                Some(gui_tx.clone()),
                                                Some(egui_ctx.clone()),
                                                st.codecs.clone(),
                                                Some(st.relay_token_cell.clone()),
                                                primary_leg_media_start_state(
                                                    st.hold_gate.effective_mic_on(),
                                                    st.is_video,
                                                    st.cam_enabled,
                                                    st.screen_sharing_self,
                                                ),
                                            )
                                            .map(|m| {
                                                st.media = Some(m);
                                            })
                                        {
                                            eprintln!("media start failed: {e}");
                                            trace_line(
                                                "MEDIA_FAIL",
                                                format!(
                                                    "call_id={} media start failed: {e}",
                                                    st.call_id
                                                ),
                                            );
                                        }
                                    }
                                    if matches!(
                                        media_connect_decision(st.media.is_some()),
                                        MediaConnectDecision::Connect
                                    ) {
                                        st.is_connected = true;
                                        st.started_at = std::time::Instant::now();
                                        let _ = gui_tx
                                            .send(GuiEvent::CallStateChanged("connected".into()));
                                        let _ = gui_tx.send(GuiEvent::StatusUpdate(format!(
                                            "🟢 Đang trong cuộc gọi nhóm {}",
                                            st.partner_name
                                        )));
                                    } else {
                                        let _ = gui_tx.send(GuiEvent::StatusUpdate(
                                            "⚠️ Không mở được thiết bị âm thanh cho cuộc gọi nhóm"
                                                .into(),
                                        ));
                                    }
                                    egui_ctx.request_repaint();
                                }
                                if let Some(video_state) =
                                    data.get("videoState").and_then(signal_i64)
                                {
                                    let uid = data
                                        .get("userId")
                                        .and_then(|v| {
                                            v.as_u64()
                                                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                                        })
                                        .map(|v| v as u32)
                                        .unwrap_or(0);
                                    if uid == 0 || uid != st.from_uid_u32 {
                                        if video_state == 1 {
                                            st.peer_cam_enabled = true;
                                            if should_offer_video_upgrade(
                                                st.is_connected,
                                                st.is_video,
                                                st.video_upgrade_pending,
                                                st.peer_cam_enabled,
                                            ) {
                                                st.video_upgrade_pending = true;
                                                let _ = gui_tx.send(GuiEvent::IncomingCall {
                                                    call_id: st.call_id,
                                                    caller_id: st.thread_id.clone(),
                                                    caller_name: st.partner_name.clone(),
                                                    is_video: true,
                                                    is_group: st.is_group,
                                                    show_share_screen_btn: true,
                                                });
                                                egui_ctx.request_repaint();
                                            }
                                        } else if video_state == 0
                                            && (uid == 0 || uid == st.partner_uid_u32)
                                        {
                                            st.peer_cam_enabled = false;
                                            st.video_upgrade_pending = false;
                                        }
                                    }
                                }
                            }
                            "end_call" | "cancel" | "group_end_call" | "group_cancel" => {
                                let mut guard = active_call.lock().await;
                                let Some(ref st_check) = *guard else {
                                    continue;
                                };
                                if end_call_event_ignored(
                                    ev_call_id,
                                    st_check.call_id,
                                    st_check.is_connected,
                                ) {
                                    trace_line(
                                        "END_IGNORE",
                                        format!(
                                            "callId=0 while call {} is active connected={}",
                                            st_check.call_id, st_check.is_connected
                                        ),
                                    );
                                    continue;
                                }
                                let is_primary_leg =
                                    ev_call_id == 0 || ev_call_id == st_check.call_id;
                                let extra_leg_idx = st_check
                                    .extra_legs
                                    .iter()
                                    .position(|l| l.call_id == ev_call_id);
                                if !is_primary_leg && extra_leg_idx.is_none() {
                                    continue;
                                }
                                if let Some(idx) = extra_leg_idx {
                                    if let Some(st) = guard.as_mut() {
                                        st.extra_legs.remove(idx);
                                        renumber_leg_slots(&st.slot_cell, &st.extra_legs);
                                    }
                                    continue;
                                }
                                if let Some(st) = guard.as_mut() {
                                    if !st.extra_legs.is_empty() {
                                        st.swap_with_extra_leg(0);
                                        st.extra_legs.remove(0);
                                        renumber_leg_slots(&st.slot_cell, &st.extra_legs);
                                        continue;
                                    }
                                    if st.is_group && act == "group_end_call" {
                                        let leaver_uid = data
                                            .get("fromId")
                                            .and_then(|v| {
                                                v.as_u64().or_else(|| {
                                                    v.as_str().and_then(|s| s.parse().ok())
                                                })
                                            })
                                            .map(|v| v as u32)
                                            .unwrap_or(0);
                                        if leaver_uid != 0 && leaver_uid != st.from_uid_u32 {
                                            st.group_pending_uids.retain(|&u| u != leaver_uid);
                                            st.group_active_uids.retain(|&u| u != leaver_uid);
                                            // Keep the group call open while other members are active or still ringing,
                                            // or if we are the host of the group call room (`ZaloCall.exe` `0x0092BE79`).
                                            let we_are_host = st
                                                .group_host_call
                                                .parse::<u32>()
                                                .map(|h| h == st.from_uid_u32)
                                                .unwrap_or(st.is_caller);
                                            if !st.group_active_uids.is_empty()
                                                || !st.group_pending_uids.is_empty()
                                                || we_are_host
                                            {
                                                if let Some(&next_uid) =
                                                    st.group_active_uids.first()
                                                {
                                                    st.partner_uid_u32 = next_uid;
                                                }
                                                let _ = gui_tx.send(GuiEvent::StatusUpdate(format!(
                                                    "🟢 Thành viên #{leaver_uid} đã rời — Cuộc gọi nhóm vẫn tiếp tục"
                                                )));
                                                egui_ctx.request_repaint();
                                                continue;
                                            }
                                        }
                                    }
                                }
                                let taken = guard.take();
                                drop(guard);
                                if let Some(st) = taken.as_ref() {
                                    mark_call_dismissed_by_peer(&dismissed_by_peer, st.call_id);
                                }
                                if let Some(st) = taken {
                                    let duration_sec = if st.is_connected {
                                        st.started_at.elapsed().as_secs()
                                    } else {
                                        0
                                    };
                                    let label = match (st.is_caller, st.is_connected, st.is_video) {
                                        (true, _, true) => {
                                            format!("📹 Cuộc gọi video đi ({duration_sec}s)")
                                        }
                                        (true, _, false) => {
                                            format!("📞 Cuộc gọi đi ({duration_sec}s)")
                                        }
                                        (false, true, true) => {
                                            format!("📹 Cuộc gọi video đến ({duration_sec}s)")
                                        }
                                        (false, true, false) => {
                                            format!("📞 Cuộc gọi đến ({duration_sec}s)")
                                        }
                                        (false, false, true) => "📹 Cuộc gọi video nhỡ".to_string(),
                                        (false, false, false) => "📞 Cuộc gọi nhỡ".to_string(),
                                    };
                                    let _ = gui_tx.send(GuiEvent::MessageSent {
                                        client_message_id: String::new(),
                                        thread_id: st.thread_id.clone(),
                                        text: label,
                                        msg_id: format!("call_{}", crate::login::unix_now()),
                                    });
                                }
                                let _ = gui_tx.send(GuiEvent::CallStateChanged("free".into()));
                                let _ = gui_tx.send(GuiEvent::StatusUpdate(
                                    "Cuộc gọi đã kết thúc từ phía đối phương".into(),
                                ));
                                egui_ctx.request_repaint();
                            }
                            "request" | "group_request" => {
                                let media = event_media_params(&data);
                                let ext_parsed: Value = media
                                    .get("extendData")
                                    .or_else(|| data.get("extendData"))
                                    .and_then(Value::as_str)
                                    .and_then(|s| serde_json::from_str::<Value>(s.trim()).ok())
                                    .unwrap_or(Value::Null);
                                let peer_codecs = parse_peer_codecs(&media, &ext_parsed);
                                // Skip if already handling this call with a full extendData
                                {
                                    let mut g = active_call.lock().await;
                                    if let Some(st) = g.as_mut() {
                                        if st.call_id == ev_call_id {
                                            st.codecs = peer_codecs.clone();
                                            if !st.extend_data.is_empty() || st.is_connected {
                                                continue;
                                            }
                                        }
                                    }
                                }
                                // Reject historical replays (> 90 seconds old), tolerating PC/phone clock skew
                                if let Some(ev_ts) = data.get("ts").and_then(|v| {
                                    v.as_i64()
                                        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                                }) {
                                    let now_ms = (crate::login::unix_now() * 1000) as i64;
                                    let ev_ms = if ev_ts < 10_000_000_000 {
                                        ev_ts * 1000
                                    } else {
                                        ev_ts
                                    };
                                    if now_ms.saturating_sub(ev_ms) > 90_000 {
                                        continue;
                                    }
                                }
                                let call_id = ev_call_id;
                                // `callerId` in 407/402 must be the 19-digit `uidN` in our id space;
                                // the 32-bit `uidFrom` is rejected with `114`.
                                let caller_id = data
                                    .get("uidN")
                                    .or_else(|| data.get("uidFrom"))
                                    .and_then(|v| match v {
                                        Value::String(s) if !s.is_empty() => Some(s.clone()),
                                        Value::Number(n) => Some(n.to_string()),
                                        _ => None,
                                    })
                                    .unwrap_or_default();
                                trace_line(
                                    "INCOMING",
                                    format!(
                                        "call_id={} caller={} data={}",
                                        ev_call_id, caller_id, data
                                    ),
                                );
                                let caller_name = media
                                    .get("Dname")
                                    .or_else(|| data.get("Dname"))
                                    .or_else(|| data.get("groupName"))
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("Người dùng Zalo")
                                    .to_string();
                                let call_type = media
                                    .get("zrtc_config")
                                    .and_then(|z| z.get("callType"))
                                    .or_else(|| data.get("callType"))
                                    .and_then(signal_i64);
                                let ext_call_type = ext_parsed.get("callType").and_then(signal_i64);
                                let media_video_enable = media
                                    .get("zrtc_config")
                                    .and_then(|z| z.get("video"))
                                    .and_then(|v| v.get("enable"))
                                    .and_then(Value::as_i64)
                                    == Some(1);
                                let data_video_enable = data
                                    .get("video")
                                    .and_then(|v| v.get("enable"))
                                    .and_then(Value::as_i64)
                                    == Some(1);
                                let is_video = invite_declares_video(
                                    call_type,
                                    ext_call_type,
                                    media_video_enable,
                                    data_video_enable,
                                );
                                let is_group =
                                    act == "group_request" || call_type.unwrap_or(1) >= 5;
                                let show_share_screen_btn =
                                    show_share_screen_btn_enabled(&[&data, &media, &ext_parsed]);
                                let group_id_str = data
                                    .get("groupId")
                                    .or_else(|| media.get("groupId"))
                                    .and_then(|v| match v {
                                        Value::String(s) if !s.is_empty() => Some(s.clone()),
                                        Value::Number(n) => Some(n.to_string()),
                                        _ => None,
                                    })
                                    .unwrap_or_default();
                                let group_id_u32 = group_id_str
                                    .trim_start_matches("group_")
                                    .trim_start_matches('g')
                                    .trim_start_matches('G')
                                    .parse::<u64>()
                                    .map(|n| n as u32)
                                    .unwrap_or(0);
                                let group_host_call = data
                                    .get("hostCall")
                                    .or_else(|| media.get("hostCall"))
                                    .or_else(|| data.get("fromId"))
                                    .and_then(|v| match v {
                                        Value::String(s) if !s.is_empty() => Some(s.clone()),
                                        Value::Number(n) => Some(n.to_string()),
                                        _ => None,
                                    })
                                    .unwrap_or_else(|| caller_id.clone());
                                let group_partners_str = data
                                    .get("partners")
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                    .or_else(|| {
                                        media
                                            .get("noiseId")
                                            .and_then(|v| serde_json::to_string(v).ok())
                                    })
                                    .unwrap_or_default();
                                let effective_thread_id = if is_group && !group_id_str.is_empty() {
                                    group_id_str.clone()
                                } else {
                                    caller_id.clone()
                                };

                                let from_uid_u32 = data
                                    .get("uidTo")
                                    .or_else(|| data.get("toId"))
                                    .or_else(|| data.get("calleeId"))
                                    .or_else(|| media.get("reveiverId"))
                                    .or_else(|| media.get("receiverId"))
                                    .and_then(|v| {
                                        v.as_u64()
                                            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                                    })
                                    .map(|v| v as u32)
                                    .unwrap_or_else(|| {
                                        s_snap
                                            .zpw_sek
                                            .as_deref()
                                            .and_then(|sek| sek.split('.').nth(1))
                                            .and_then(|x| x.parse::<u32>().ok())
                                            .unwrap_or(0)
                                    });
                                let partner_uid_u32 = data
                                    .get("uidFrom")
                                    .or_else(|| data.get("fromId"))
                                    .or_else(|| data.get("callerId"))
                                    .and_then(|v| {
                                        v.as_u64()
                                            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
                                    })
                                    .map(|v| v as u32)
                                    .unwrap_or_else(|| uid_str_to_u32(&caller_id));
                                let sess_id_raw = media
                                    .get("sessId")
                                    .or_else(|| media.get("session"))
                                    .or_else(|| data.get("session"))
                                    .or_else(|| data.get("sessId"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_string();

                                let gui_tx_clone = gui_tx.clone();
                                let ctx_clone = egui_ctx.clone();
                                let relay_source = if media.is_object() {
                                    media.clone()
                                } else {
                                    data.clone()
                                };

                                // Passive ringing: chỉ tạo state + hiện chuông, KHÔNG gửi
                                // 407/12439, KHÔNG probe UDP — tránh chiếm relay khiến
                                // mobile không vào được call. Probe + answer chỉ chạy khi
                                // user bấm Nghe trên chính PC này.
                                let init_rtp = collect_relay_servers(&relay_source)
                                    .into_iter()
                                    .next()
                                    .map(|(r, _)| r)
                                    .unwrap_or_default();
                                if call_id != 0
                                    && call_dismissed_by_peer(&dismissed_by_peer, call_id)
                                {
                                    trace_line(
                                        "INCOMING_IGNORE",
                                        format!("call_id={call_id} already dismissed by peer"),
                                    );
                                    continue;
                                }
                                let mut stale_state: Option<PureRustCallState> = None;
                                let mut show_incoming = false;
                                {
                                    let mut g = active_call.lock().await;
                                    let existing = g
                                        .as_ref()
                                        .map(|st| (st.call_id, st.is_connected, st.ringing_sent));
                                    let install = match decide_incoming_invite(
                                        existing,
                                        call_id,
                                        dial_reserved_engine.load(Ordering::Acquire),
                                    ) {
                                        InviteDecision::ReplaceStale => {
                                            stale_state = g.take();
                                            true
                                        }
                                        InviteDecision::Ignore => false,
                                        InviteDecision::Keep => true,
                                    };
                                    if g.is_none() && install {
                                        if is_group {
                                            let mut uids: Vec<String> =
                                                serde_json::from_str(&group_partners_str)
                                                    .unwrap_or_default();
                                            if !caller_id.is_empty()
                                                && !uids.iter().any(|u| u == &caller_id)
                                            {
                                                uids.push(caller_id.clone());
                                            }
                                            let roster: Vec<(String, String)> = uids
                                                .into_iter()
                                                .map(|u| (u, String::new()))
                                                .collect();
                                            crate::media::set_group_participants(&roster);
                                        } else {
                                            crate::media::clear_group_participants();
                                        }
                                        *g = Some(PureRustCallState {
                                            call_id,
                                            thread_id: effective_thread_id.clone(),
                                            partner_id: caller_id.clone(),
                                            partner_name: caller_name.clone(),
                                            is_video,
                                            cam_enabled: is_video,
                                            is_group,
                                            is_caller: false,
                                            is_connected: false,
                                            started_at: std::time::Instant::now(),
                                            sess_id: sess_id_raw.clone(),
                                            rtp_ip: init_rtp.clone(),
                                            rtcp_ip: init_rtp,
                                            extend_data: String::new(),
                                            codecs: peer_codecs,
                                            from_uid_u32,
                                            partner_uid_u32,
                                            relay_token: 0,
                                            relay_token_cell: Default::default(),
                                            slot_cell: Arc::new(AtomicU16::new(0)),
                                            group_id_u32,
                                            group_host_call: group_host_call.clone(),
                                            group_partners_str: group_partners_str.clone(),
                                            group_max_users: find_json_u64(&relay_source, "maxUsers", 0)
                                                .or_else(|| find_json_u64(&data, "maxUsers", 0))
                                                .unwrap_or(0),
                                            group_pending_uids: Vec::new(),
                                            group_active_uids: if is_group && partner_uid_u32 != 0 {
                                                vec![partner_uid_u32]
                                            } else {
                                                Vec::new()
                                            },
                                            server_tokens: BTreeMap::new(),
                                            udp_rtp_sock: None,
                                            udp_rtcp_sock: None,
                                            keepalive_abort: None,
                                            audio: None,
                                            media: None,
                                            extra_legs: Vec::new(),
                                            invite_payload: relay_source.clone(),
                                            ringing_sent: false,
                                            peer_cam_enabled: false,
                                            video_upgrade_pending: false,
                                            hold_gate: HoldMicGate::default(),
                                            screen_sharing: false,
                                            screen_sharing_self: false,
                                            screen_sharer_uid: String::new(),
                                            cam_before_screen_share: None,
                                            show_share_screen_btn,
                                        });
                                        show_incoming = true;
                                    } else if let Some(st) = g.as_mut() {
                                        if install && st.call_id == call_id {
                                            st.invite_payload = relay_source.clone();
                                        }
                                    }
                                }
                                drop(stale_state);

                                // Show incoming call window in GUI immediately (before 280ms UDP probe)
                                if show_incoming {
                                    let _ = gui_tx_clone.send(GuiEvent::IncomingCall {
                                        call_id,
                                        caller_id: effective_thread_id.clone(),
                                        caller_name: caller_name.clone(),
                                        is_video,
                                        is_group,
                                        show_share_screen_btn,
                                    });
                                    ctx_clone.request_repaint();
                                }

                                // Tự dismiss chuông sau 60s nếu không ai bấm gì và không
                                // có event nào (tránh treo vĩnh viễn khi miss event).
                                {
                                    let active_timeout = active_call.clone();
                                    let dismissed_timeout = dismissed_by_peer.clone();
                                    let gui_tx_timeout = gui_tx.clone();
                                    let ctx_timeout = egui_ctx.clone();
                                    tokio::spawn(async move {
                                        tokio::time::sleep(std::time::Duration::from_secs(60))
                                            .await;
                                        let mut g = active_timeout.lock().await;
                                        let expired = g.as_ref().is_some_and(|st| {
                                            st.call_id == call_id
                                                && !st.is_connected
                                                && !st.is_caller
                                                && !st.ringing_sent
                                        });
                                        if expired {
                                            let taken = g.take();
                                            drop(g);
                                            drop(taken);
                                            mark_call_dismissed_by_peer(
                                                &dismissed_timeout,
                                                call_id,
                                            );
                                            let _ = gui_tx_timeout
                                                .send(GuiEvent::CallStateChanged("free".into()));
                                            let _ = gui_tx_timeout.send(GuiEvent::StatusUpdate(
                                                "Cuộc gọi đến đã kết thúc (hết chuông)".into(),
                                            ));
                                            ctx_timeout.request_repaint();
                                        }
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        Self {
            cmd_tx,
            dial_reserved: dial_reserved.clone(),
        }
    }

    /// Initiate an outgoing voice or video call (1-on-1 or Group) 100% in pure Rust.
    ///
    /// The first caller takes the dial reservation atomically; [`MakeCallOutcome::Busy`]
    /// means another dial already owns it, and [`MakeCallOutcome::Closed`] means the
    /// engine channel is closed (the reservation is released again in that case).
    pub fn make_call(
        &self,
        partner_id: &str,
        partner_name: &str,
        _partner_avatar: Option<&str>,
        is_video: bool,
        is_group: bool,
    ) -> MakeCallOutcome {
        if self
            .dial_reserved
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return MakeCallOutcome::Busy;
        }
        match self.cmd_tx.send(CallEngineCmd::MakeCall {
            partner_id: partner_id.to_string(),
            partner_name: partner_name.to_string(),
            is_video,
            is_group,
        }) {
            Ok(()) => MakeCallOutcome::Queued,
            Err(_) => {
                self.dial_reserved.store(false, Ordering::Release);
                MakeCallOutcome::Closed
            }
        }
    }

    /// Accept (`true`) or decline (`false`) an incoming VoIP call.
    ///
    /// `call_id` is the id shown by the GUI overlay; the engine ignores the
    /// command when it no longer matches the active call (`""` skips the check).
    ///
    /// Returns `true` when the command was queued to the call engine.
    pub fn answer_call(&self, accept: bool, cam_start_off: bool, call_id: &str) -> bool {
        self.cmd_tx
            .send(CallEngineCmd::AnswerCall {
                accept,
                cam_start_off,
                call_id: call_id.to_string(),
            })
            .is_ok()
    }

    /// Update microphone/camera state (`12006` `/api/voicecall/conf`) during an active call.
    ///
    /// Returns `true` when the command was queued to the call engine.
    pub fn set_media_state(&self, is_on_mic: bool, is_on_cam: bool) -> bool {
        self.cmd_tx
            .send(CallEngineCmd::SetMediaState {
                is_on_mic,
                is_on_cam,
            })
            .is_ok()
    }

    /// Hold or resume a direct call (`411` holdreq / `413` unholdreq), gating
    /// the local microphone through the media handle while held.
    ///
    /// Returns `true` when the command was queued to the call engine.
    pub fn set_hold(&self, hold: bool) -> bool {
        self.cmd_tx.send(CallEngineCmd::SetHold { hold }).is_ok()
    }
    /// Start or stop local screen-share signalling (`12064`/`12044`).
    ///
    /// Only signalling and camera state move here; desktop capture and the
    /// share media path stay gated on native capture evidence. While
    /// [`SCREEN_SHARE_MEDIA_AVAILABLE`] is `false` the engine refuses a
    /// start (no signalling, camera untouched) and surfaces
    /// [`SCREEN_SHARE_UNAVAILABLE_TEXT`]; stops always proceed.
    ///
    /// Returns `true` when the command was queued to the call engine.
    pub fn set_screen_share(&self, sharing: bool, is_on_mic: bool) -> bool {
        self.cmd_tx
            .send(CallEngineCmd::SetScreenShare { sharing, is_on_mic })
            .is_ok()
    }

    /// Invite additional group members (`12435` `/api/voicecall/group/adduser`) into an active group call.
    ///
    /// Returns `true` when the command was queued to the call engine.
    pub fn invite_group_members(&self, user_ids: Vec<String>) -> bool {
        self.cmd_tx
            .send(CallEngineCmd::InviteGroupMembers { user_ids })
            .is_ok()
    }

    /// Process an incoming VoIP control event (`act_type == "voip"`) in pure Rust.
    pub fn handle_control_event(&self, voip_ctrl: Value) {
        let _ = self.cmd_tx.send(CallEngineCmd::ControlEvent(voip_ctrl));
    }

    /// Hang up or cancel the current active call in pure Rust (`405` cancel or `409` endcall).
    ///
    /// Returns `true` when the command was queued to the call engine.
    pub fn end_call(&self) -> bool {
        self.cmd_tx.send(CallEngineCmd::EndCall).is_ok()
    }
}

#[cfg(test)]
mod rtcp_stats_tests {
    use super::*;

    fn rr_block(ssrc: u32, fraction_lost: u8, cumulative_lost: u32, jitter: u32) -> Vec<u8> {
        let mut block = Vec::with_capacity(24);
        block.extend_from_slice(&ssrc.to_be_bytes());
        block.push(fraction_lost);
        block.extend_from_slice(&cumulative_lost.to_be_bytes()[1..]);
        block.extend_from_slice(&42u32.to_be_bytes());
        block.extend_from_slice(&jitter.to_be_bytes());
        block.extend_from_slice(&7u32.to_be_bytes());
        block.extend_from_slice(&9u32.to_be_bytes());
        block
    }

    #[test]
    fn report_block_parser_reads_rr_and_sr_blocks() {
        let mut rr = vec![0x81u8, 201, 0, 7];
        rr.extend_from_slice(&0xAABBCCDDu32.to_be_bytes());
        rr.extend_from_slice(&rr_block(0x11223344, 64, 300, 4800));
        let blocks = parse_rtcp_report_blocks(&rr);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].ssrc, 0x11223344);
        assert_eq!(blocks[0].fraction_lost, 64);
        assert_eq!(blocks[0].cumulative_lost, 300);
        assert_eq!(blocks[0].jitter, 4800);

        let mut sr = vec![0x81u8, 200, 0, 12];
        sr.extend_from_slice(&0x01020304u32.to_be_bytes());
        sr.extend_from_slice(&[0u8; 20]);
        sr.extend_from_slice(&rr_block(0x55667788, 3, 1, 12));
        let blocks = parse_rtcp_report_blocks(&sr);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].ssrc, 0x55667788);
        assert_eq!(blocks[0].fraction_lost, 3);
    }

    /// Hand-built from the chunk layout: `0x0005` is a run-length chunk (`0` | symbol `00` | run 5, lost), `0x2002` is a run-length chunk (`0` | symbol `01` | run 2, received small), and `0xD2C0` is a two-bit vector chunk (`11` | `01` | `00` | `10` | `11` | padding `00` x3) whose first four symbols are received-small, lost, received-large, and reserved-counted-lost. Base `0xFFFE` with count 11 crosses the 16-bit wrap.
    #[test]
    fn twcc_feedback_parser_counts_lost_packets() {
        let mut pkt = vec![0x8Fu8, 205, 0, 7];
        pkt.extend_from_slice(&0x11111111u32.to_be_bytes());
        pkt.extend_from_slice(&0x22222222u32.to_be_bytes());
        pkt.extend_from_slice(&0xFFFEu16.to_be_bytes());
        pkt.extend_from_slice(&11u16.to_be_bytes());
        pkt.extend_from_slice(&[0, 0, 0, 1]);
        pkt.extend_from_slice(&0x0005u16.to_be_bytes());
        pkt.extend_from_slice(&0x2002u16.to_be_bytes());
        pkt.extend_from_slice(&0xD2C0u16.to_be_bytes());
        pkt.extend_from_slice(&[7, 8, 9, 0, 10]);
        pkt.push(0);
        let summary = parse_rtcp_twcc_feedback(&pkt).expect("twcc feedback");
        assert_eq!(summary.base_seq, 0xFFFE);
        assert_eq!(summary.total, 11);
        assert_eq!(summary.lost, 7);
    }

    /// Hand-built one-bit vector chunk `0xA800`: `10` marker followed by 14 one-bit symbols `1010` and zero padding, of which only the first four fall inside the packet status count.
    #[test]
    fn twcc_feedback_parser_handles_one_bit_vector_chunk() {
        let mut pkt = vec![0x8Fu8, 205, 0, 5];
        pkt.extend_from_slice(&0x11111111u32.to_be_bytes());
        pkt.extend_from_slice(&0x22222222u32.to_be_bytes());
        pkt.extend_from_slice(&600u16.to_be_bytes());
        pkt.extend_from_slice(&4u16.to_be_bytes());
        pkt.extend_from_slice(&[0, 0, 0, 1]);
        pkt.extend_from_slice(&0xA800u16.to_be_bytes());
        pkt.extend_from_slice(&[3, 4]);
        let summary = parse_rtcp_twcc_feedback(&pkt).expect("twcc feedback");
        assert_eq!(summary.base_seq, 600);
        assert_eq!(summary.total, 4);
        assert_eq!(summary.lost, 2);
    }

    #[test]
    fn remb_parser_decodes_exponent_and_mantissa() {
        let mut pkt = vec![0x8Fu8, 206, 0, 5];
        pkt.extend_from_slice(&1u32.to_be_bytes());
        pkt.extend_from_slice(&0u32.to_be_bytes());
        pkt.extend_from_slice(b"REMB");
        pkt.push(1);
        pkt.push(2 << 2);
        pkt.extend_from_slice(&123u16.to_be_bytes());
        pkt.extend_from_slice(&2u32.to_be_bytes());
        assert_eq!(parse_rtcp_remb_bps(&pkt), Some((123u32) << 2));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_list_parses_array_string_and_defaults() {
        let media = json!({
            "codec": [
                {"name": "opus/48000/2", "payload": 113, "frmPtime": 20, "dynamicFptime": 0},
                {"name": "h264", "payload": 99, "frmPtime": 0, "dynamicFptime": 0}
            ],
            "extendData": "{\"video\":{\"codec\":[{\"name\":\"h264\",\"payload\":99}]}}"
        });
        let parsed = parse_peer_codecs(&media, &Value::Null);
        assert_eq!(parsed.audio_pt, 113);
        assert_eq!(parsed.audio_pts, vec![(113, 48000)]);
        assert_eq!(parsed.audio_codec, "opus/48000/2");
        assert_eq!(parsed.video_pts, vec![99]);
        assert!(parsed.negotiated);

        let encoded = json!({
            "codec": "[{\"name\":\"opus/16000/1\",\"payload\":112},{\"name\":\"h264\",\"payload\":97}]"
        });
        let parsed = parse_peer_codecs(&encoded, &Value::Null);
        assert_eq!(parsed.audio_pt, 112);
        assert_eq!(parsed.audio_pts, vec![(112, 16000)]);
        assert_eq!(parsed.video_pts, vec![97]);
        assert!(parsed.negotiated);

        let parsed = parse_peer_codecs(&Value::Null, &Value::Null);
        assert_eq!(parsed, CallCodecs::default());
        assert!(!parsed.negotiated);
    }

    #[test]
    fn extra_leg_codecs_come_from_its_own_answer_not_primary() {
        let primary = parse_peer_codecs(
            &json!({"codec": [{"name": "opus/16000/1", "payload": 112}, {"name": "h264", "payload": 97}]}),
            &Value::Null,
        );
        assert_eq!(primary.audio_pt, 112);
        assert_eq!(primary.video_pts, vec![97]);

        let member2_ans = json!({
            "rtpSerIp": "10.0.0.2:60020",
            "codec": [
                {"name": "opus/48000/2", "payload": 113},
                {"name": "h264", "payload": 99}
            ]
        });
        let data = json!({"params": serde_json::to_string(&member2_ans).expect("params json")});
        let ans_media = event_media_params(&data);
        let (leg_codecs, used_primary_fallback) =
            extra_leg_codecs_from_answer(&ans_media, &primary);
        assert!(!used_primary_fallback);
        assert_eq!(leg_codecs.audio_pt, 113);
        assert_eq!(leg_codecs.video_pts, vec![99]);
        assert!(leg_codecs.negotiated);
        assert_eq!(leg_codecs.audio_clock_rate(), 48000);
        assert_eq!(primary.audio_pt, 112, "primary leg codecs stay untouched");
        assert_eq!(primary.video_pts, vec![97]);

        let no_codec_ans = json!({"rtpSerIp": "10.0.0.2:60020"});
        let (fallback_codecs, used_primary_fallback) =
            extra_leg_codecs_from_answer(&no_codec_ans, &primary);
        assert!(used_primary_fallback);
        assert_eq!(fallback_codecs, primary);

        let (null_codecs, used_primary_fallback) =
            extra_leg_codecs_from_answer(&Value::Null, &primary);
        assert!(used_primary_fallback);
        assert_eq!(null_codecs, primary);
    }

    #[test]
    fn audio_clock_rate_parses_declared_rate_and_defaults_to_opus_clock() {
        let mut codecs = CallCodecs::default();
        for (name, expected) in [
            ("opus/48000/2", 48000),
            ("opus/16000/1", 16000),
            ("opus/8000/1", 8000),
            ("opus", 48000),
            ("opus/0/1", 48000),
            ("", 48000),
        ] {
            codecs.audio_codec = name.to_string();
            assert_eq!(codecs.audio_clock_rate(), expected, "codec {name}");
        }
        assert_eq!(CallCodecs::default().audio_clock_rate(), 16000);
    }

    #[test]
    fn codec_list_prefers_16k_opus_and_keeps_hevc_unsupported() {
        let media = json!({
            "codec": [
                {"name": "opus/48000/2", "payload": 113},
                {"name": "opus/16000/1", "payload": 112},
                {"name": "h265", "payload": 121},
                {"name": "h264", "payload": 97}
            ]
        });
        let parsed = parse_peer_codecs(&media, &Value::Null);
        assert_eq!(parsed.audio_pt, 112);
        assert_eq!(parsed.audio_pts, vec![(113, 48000), (112, 16000)]);
        assert_eq!(parsed.audio_clock_rate(), 16000);
        assert_eq!(parsed.audio_clock_rate_for(113), Some(48000));
        assert_eq!(parsed.audio_clock_rate_for(112), Some(16000));
        assert_eq!(parsed.audio_clock_rate_for(115), None);
        assert!(parsed.has_opus());
        assert_eq!(parsed.video_pts, vec![97]);
        assert_eq!(parsed.unsupported_video_pts, vec![121]);
        assert!(parsed
            .video_codecs
            .iter()
            .any(|n| n == "hevc" || n == "h265"));
    }

    #[test]
    fn codec_list_retains_every_announced_opus_pt_with_its_clock_rate() {
        let media = json!({
            "codec": [
                {"name": "opus/48000/2", "payload": 113},
                {"name": "opus/16000/1", "payload": 114},
                {"name": "opus/48000/2", "payload": 113},
                {"name": "OPUS/8000/1", "payload": 115}
            ]
        });
        let parsed = parse_peer_codecs(&media, &Value::Null);
        assert_eq!(parsed.audio_pt, 114);
        assert_eq!(parsed.audio_codec, "opus/16000/1");
        assert_eq!(
            parsed.audio_pts,
            vec![(113, 48000), (114, 16000), (115, 8000)]
        );
        assert_eq!(parsed.audio_clock_rate(), 16000);
        assert_eq!(parsed.audio_clock_rate_for(113), Some(48000));
        assert_eq!(parsed.audio_clock_rate_for(115), Some(8000));
        assert!(parsed.has_opus());
    }

    #[test]
    fn codec_list_scans_past_non_opus_audio_for_opus() {
        let media = json!({
            "codec": [
                {"name": "PCMU", "payload": 0},
                {"name": "opus/48000/2", "payload": 113},
                {"name": "h264", "payload": 97}
            ]
        });
        let parsed = parse_peer_codecs(&media, &Value::Null);
        assert_eq!(parsed.audio_pt, 113);
        assert_eq!(parsed.audio_codec, "opus/48000/2");
        assert_eq!(parsed.audio_pts, vec![(113, 48000)]);
        assert_eq!(parsed.audio_clock_rate(), 48000);
        assert!(parsed.has_opus());

        let media = json!({
            "codec": [
                {"name": "PCMU", "payload": 0}
            ]
        });
        let parsed = parse_peer_codecs(&media, &Value::Null);
        assert_eq!(parsed.audio_pt, 0);
        assert_eq!(parsed.audio_codec, "PCMU");
        assert!(parsed.audio_pts.is_empty());
        assert!(!parsed.has_opus());
    }

    #[test]
    fn answer_codec_list_always_has_opus_112_and_h264_at_peer_pt() {
        let parsed = parse_peer_codecs(
            &json!({"codec": [{"name": "h264", "payload": 99}]}),
            &Value::Null,
        );
        let entries: Value =
            serde_json::from_str(build_answer_codec_list(&parsed).trim()).expect("codec json");
        let entries = entries.as_array().expect("array");
        assert!(entries
            .iter()
            .any(|e| e["name"] == "opus/16000/1" && e["payload"] == 112));
        assert!(entries
            .iter()
            .any(|e| e["name"] == "h264" && e["payload"] == 99));

        let parsed = parse_peer_codecs(
            &json!({"codec": [
                {"name": "opus/48000/2", "payload": 113},
                {"name": "opus/16000/1", "payload": 114},
                {"name": "h264", "payload": 99}
            ]}),
            &Value::Null,
        );
        let entries: Value =
            serde_json::from_str(build_answer_codec_list(&parsed).trim()).expect("codec json");
        let entries = entries.as_array().expect("array");
        let opus_entries: Vec<&Value> = entries
            .iter()
            .filter(|e| e["name"] == "opus/16000/1")
            .collect();
        assert_eq!(opus_entries.len(), 1);
        assert_eq!(opus_entries[0]["payload"], 112);
        assert!(entries
            .iter()
            .all(|e| e["payload"] != 113 && e["payload"] != 114));
    }

    #[test]
    fn callee_extend_data_carries_nego_vid_qual_and_peer_video_pt() {
        let parsed = parse_peer_codecs(
            &json!({"codec": [{"name": "h264", "payload": 99}]}),
            &Value::Null,
        );
        let ext = build_callee_extend_data_with_codecs(
            "1.2.3.4:5",
            "1.2.3.4:5",
            true,
            Some(60020),
            None,
            &parsed,
        );
        let ext: Value = serde_json::from_str(ext.trim()).expect("extendData json");
        assert_eq!(ext["negoVidQual"], 1);
        assert_eq!(ext["supportHevcDecode"], 0);
        assert_eq!(ext["video"]["codec"][0]["name"], "h264");
        assert_eq!(ext["video"]["codec"][0]["payload"], 99);
    }

    #[test]
    fn find_json_u64_reads_nested_encoded_payloads() {
        let payload = serde_json::json!({
            "data": serde_json::to_string(&serde_json::json!({
                "outer": "x",
                "inner": serde_json::to_string(&serde_json::json!({ "maxUsers": 12 })).unwrap()
            }))
            .unwrap(),
            "other": [ { "value": "9" } ]
        });
        assert_eq!(find_json_u64(&payload, "maxUsers", 0), Some(12));
        assert_eq!(find_json_u64(&payload, "missing", 0), None);
        assert_eq!(
            find_json_u64(&serde_json::json!({ "a": [ { "b": "c" } ] }), "b", 0),
            None
        );
    }

    #[test]
    fn voip_invite_freshness_matches_lp_control_window() {
        let now_ms = 1_760_000_000_000_i64;
        let fresh_sec = (now_ms / 1000) - 10;
        let stale_sec = (now_ms / 1000) - 120;
        assert!(voip_invite_is_fresh(
            &json!({"act": "request", "data": {"ts": fresh_sec}}),
            now_ms
        ));
        assert!(!voip_invite_is_fresh(
            &json!({"act": "request", "data": {"ts": stale_sec}}),
            now_ms
        ));
        assert!(!voip_invite_is_fresh(
            &json!({"act": "group_request", "data": {}}),
            now_ms
        ));
        assert!(voip_invite_is_fresh(
            &json!({"act": "request", "data": {"ts": now_ms - 5_000}}),
            now_ms
        ));
        assert!(voip_invite_is_fresh(
            &json!({"act": "end_call", "data": {"ts": stale_sec}}),
            now_ms
        ));
    }

    #[test]
    fn incoming_invite_for_other_call_replaces_stale_ringing_state() {
        assert_eq!(
            decide_incoming_invite(Some((1, false, false)), 2, false),
            InviteDecision::ReplaceStale
        );
    }

    #[test]
    fn incoming_invite_while_answered_call_active_is_ignored() {
        assert_eq!(
            decide_incoming_invite(Some((1, true, false)), 2, false),
            InviteDecision::Ignore
        );
        assert_eq!(
            decide_incoming_invite(Some((1, false, true)), 2, false),
            InviteDecision::Ignore
        );
    }

    #[test]
    fn incoming_invite_for_same_or_no_call_keeps_state() {
        assert_eq!(decide_incoming_invite(None, 2, false), InviteDecision::Keep);
        assert_eq!(
            decide_incoming_invite(Some((2, false, false)), 2, false),
            InviteDecision::Keep
        );
    }

    #[test]
    fn incoming_invite_is_ignored_while_an_outgoing_dial_is_reserved() {
        assert_eq!(
            decide_incoming_invite(None, 2, true),
            InviteDecision::Ignore
        );
        assert_eq!(
            decide_incoming_invite(Some((1, false, false)), 2, true),
            InviteDecision::Ignore
        );
        assert_eq!(
            decide_incoming_invite(Some((2, false, false)), 2, true),
            InviteDecision::Keep
        );
        assert_eq!(
            decide_incoming_invite(Some((1, true, false)), 2, true),
            InviteDecision::Ignore
        );
        assert_eq!(
            decide_incoming_invite(Some((1, false, true)), 2, true),
            InviteDecision::Ignore
        );
    }

    #[test]
    fn another_call_text_is_the_exact_official_string() {
        assert_eq!(
            CALL_IN_ANOTHER_CALL_TEXT,
            "Bạn đang ở trong một cuộc gọi khác"
        );
    }

    fn test_bridge() -> (CallBridge, std::sync::mpsc::Receiver<GuiEvent>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let gui_tx = crate::gui::GuiTx::new(tx, eframe::egui::Context::default());
        let session = Arc::new(Mutex::new(
            Session::new(false, false, false).expect("session"),
        ));
        (
            CallBridge::spawn(session, gui_tx, eframe::egui::Context::default()),
            rx,
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn second_make_call_is_busy_while_first_dial_is_reserved() {
        let (bridge, _rx) = test_bridge();
        assert_eq!(
            bridge.make_call("u1", "An", None, false, false),
            MakeCallOutcome::Queued
        );
        assert_eq!(
            bridge.make_call("u2", "Binh", None, false, false),
            MakeCallOutcome::Busy
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn dial_reservation_releases_after_target_rejected() {
        let (bridge, rx) = test_bridge();
        assert_eq!(
            bridge.make_call("", "", None, false, false),
            MakeCallOutcome::Queued
        );
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut saw_rejected = false;
        while tokio::time::Instant::now() < deadline {
            match rx.try_recv() {
                Ok(GuiEvent::CallRejected { code: -403, .. }) => {
                    saw_rejected = true;
                    break;
                }
                Ok(_) => {}
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
            }
        }
        assert!(saw_rejected, "expected a -403 CallRejected event");
        assert_eq!(
            bridge.make_call("", "", None, false, false),
            MakeCallOutcome::Queued
        );
    }

    #[test]
    fn answer_call_with_mismatched_call_id_is_ignored() {
        assert!(!answer_call_id_matches("42", Some(7)));
        assert!(!answer_call_id_matches("42", None));
        assert!(answer_call_id_matches("7", Some(7)));
        assert!(answer_call_id_matches("", Some(7)));
        assert!(answer_call_id_matches("", None));
        assert!(answer_call_id_matches("0", Some(7)));
        assert!(answer_call_id_matches("0", None));
    }

    #[test]
    fn media_start_ok_may_connect_failure_never_connects() {
        assert_eq!(
            media_connect_decision(true),
            MediaConnectDecision::Connect,
            "a started media thread is the only path allowed to show connected"
        );
        assert_eq!(
            media_connect_decision(false),
            MediaConnectDecision::FailCleanup,
            "a failed or timed-out media start must run failure cleanup, never connected"
        );
        assert_ne!(
            media_connect_decision(false),
            MediaConnectDecision::Connect
        );
    }

    #[test]
    fn answer_probe_reservation_admits_one_answer_per_call() {
        let reserved: Arc<std::sync::Mutex<std::collections::HashSet<i64>>> =
            Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let first = AnswerProbeGuard::try_acquire(&reserved, 42);
        assert!(first.is_some(), "first answer wins the probe");
        let second = AnswerProbeGuard::try_acquire(&reserved, 42);
        assert!(
            second.is_none(),
            "a concurrent second answer for the same call must be refused"
        );
        assert!(
            AnswerProbeGuard::try_acquire(&reserved, 43).is_some(),
            "a different call id reserves independently"
        );
    }

    #[test]
    fn answer_probe_reservation_release_allows_retry() {
        let reserved: Arc<std::sync::Mutex<std::collections::HashSet<i64>>> =
            Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        {
            let _guard = AnswerProbeGuard::try_acquire(&reserved, 42)
                .expect("first probe reserves");
            assert!(AnswerProbeGuard::try_acquire(&reserved, 42).is_none());
        }
        assert!(
            AnswerProbeGuard::try_acquire(&reserved, 42).is_some(),
            "dropping the guard on a failure exit frees the call for a retry answer"
        );
    }

    #[test]
    fn answer_probe_reservation_zero_id_stays_legacy_unreserved() {
        let reserved: Arc<std::sync::Mutex<std::collections::HashSet<i64>>> =
            Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        assert!(AnswerProbeGuard::try_acquire(&reserved, 0).is_some());
        assert!(
            AnswerProbeGuard::try_acquire(&reserved, 0).is_some(),
            "an unverified zero id never blocks the legacy answer path"
        );
    }

    #[test]
    fn answer_probe_reservation_needed_only_for_fresh_callee() {
        assert!(answer_probe_reservation_needed(false, false, false));
        assert!(
            !answer_probe_reservation_needed(false, false, true),
            "a connected call takes the video-upgrade route, never the probe"
        );
        assert!(
            !answer_probe_reservation_needed(false, true, false),
            "an already-probed call is not probed again"
        );
        assert!(
            !answer_probe_reservation_needed(true, false, false),
            "the caller never probes on answer"
        );
    }

    #[test]
    fn ws_invite_freshness_passes_missing_ts_and_drops_present_stale() {
        let now_ms = 1_760_000_000_000_i64;
        let fresh_sec = (now_ms / 1000) - 10;
        let stale_sec = (now_ms / 1000) - 120;
        assert_eq!(
            classify_ws_voip_control(&json!({"act": "request", "data": {}}), now_ms),
            WsVoipFreshness::MissingTs
        );
        assert_eq!(
            classify_ws_voip_control(
                &json!({"act": "group_request", "data": {"ts": 0}}),
                now_ms
            ),
            WsVoipFreshness::MissingTs
        );
        assert_eq!(
            classify_ws_voip_control(
                &json!({"act": "request", "data": {"ts": stale_sec}}),
                now_ms
            ),
            WsVoipFreshness::Stale
        );
        assert_eq!(
            classify_ws_voip_control(
                &json!({"act": "request", "data": {"ts": fresh_sec}}),
                now_ms
            ),
            WsVoipFreshness::Fresh
        );
        assert_eq!(
            classify_ws_voip_control(
                &json!({"act": "end_call", "data": {"ts": stale_sec}}),
                now_ms
            ),
            WsVoipFreshness::Fresh
        );
    }

    #[test]
    fn zero_id_end_ignored_while_ringing_or_connected() {
        assert!(end_call_event_ignored(0, 42, false));
        assert!(end_call_event_ignored(0, 42, true));
        assert!(!end_call_event_ignored(42, 42, false));
        assert!(!end_call_event_ignored(42, 42, true));
        assert!(!end_call_event_ignored(0, 0, false));
        assert!(!end_call_event_ignored(0, 0, true));
    }

    #[test]
    fn dismissed_peer_set_ignores_zero_ids_and_records_live_calls() {
        let set = std::sync::Mutex::new(std::collections::HashSet::new());
        mark_call_dismissed_by_peer(&set, 0);
        assert!(!call_dismissed_by_peer(&set, 0));
        assert!(set.lock().unwrap().is_empty());
        mark_call_dismissed_by_peer(&set, 77);
        assert!(call_dismissed_by_peer(&set, 77));
        assert!(!call_dismissed_by_peer(&set, 78));
        assert!(!call_dismissed_by_peer(&set, 0));
    }

    #[test]
    fn onoff_camera_reads_type_from_params_string() {
        assert_eq!(
            onoff_camera_type(&json!({"params": "{\"type\":1,\"reason\":0}"})),
            Some(1)
        );
        assert_eq!(
            onoff_camera_type(&json!({"params": "{\"type\":\"0\"}"})),
            Some(0)
        );
        assert_eq!(onoff_camera_type(&json!({"type": 1})), Some(1));
        assert_eq!(onoff_camera_type(&json!({"params": "{}"})), None);
    }

    #[test]
    fn share_screen_12064_body_has_exactly_uid_call_and_status() {
        let body = build_share_screen_12064_body(
            &json!({"uidTo": "u9", "callId": 42, "status": 7, "extra": "dropped"}),
        );
        assert_eq!(body, json!({"uidTo": "u9", "callId": 42, "status": 7}));
        assert_eq!(body.as_object().map(|o| o.len()), Some(3));
    }

    #[test]
    fn share_screen_12044_body_maps_audio_video_state_and_keeps_data() {
        let body = build_share_screen_12044_body(&json!({
            "userId": 11,
            "callId": 42,
            "hostCall": 99,
            "status": 3,
            "audioState": 1,
            "videoState": 0,
            "data": "{\"shareScreenId\":11}",
            "extra": "dropped",
        }));
        assert_eq!(
            body,
            json!({
                "userId": 11,
                "callId": 42,
                "hostCall": 99,
                "status": 3,
                "audiostate": 1,
                "videostate": 0,
                "data": "{\"shareScreenId\":11}",
            })
        );
        assert_eq!(body.as_object().map(|o| o.len()), Some(7));
    }

    #[test]
    fn share_screen_status_constants_are_isolated_assumed_values() {
        assert_eq!(SCREEN_SHARE_STATUS_START, 1);
        assert_eq!(SCREEN_SHARE_STATUS_STOP, 0);
    }

    #[test]
    fn screen_share_outbound_decision_gates_start_until_media_available() {
        assert!(!SCREEN_SHARE_MEDIA_AVAILABLE);
        assert_eq!(
            screen_share_outbound_decision(true, SCREEN_SHARE_MEDIA_AVAILABLE),
            ScreenShareOutboundDecision::RefuseUnavailable
        );
        assert_eq!(
            screen_share_outbound_decision(true, true),
            ScreenShareOutboundDecision::Proceed
        );
        assert_eq!(
            screen_share_outbound_decision(false, SCREEN_SHARE_MEDIA_AVAILABLE),
            ScreenShareOutboundDecision::Proceed
        );
        assert_eq!(
            screen_share_outbound_decision(false, true),
            ScreenShareOutboundDecision::Proceed
        );
        assert!(SCREEN_SHARE_UNAVAILABLE_TEXT.contains("chưa khả dụng"));
    }

    #[test]
    fn share_screen_1to1_parser_status_semantics() {
        let on = json!({"callId": 42, "params": "{\"status\":1}"});
        assert_eq!(
            parse_share_screen_1to1(&on, 42).map(|p| p.sharing),
            Some(true)
        );
        let off = json!({"callId": 42, "params": "{\"status\":0}"});
        assert_eq!(
            parse_share_screen_1to1(&off, 42).map(|p| p.sharing),
            Some(false)
        );
        let other = json!({"callId": 42, "params": "{\"status\":2}"});
        assert_eq!(
            parse_share_screen_1to1(&other, 42).map(|p| p.sharing),
            Some(false)
        );
        let string_status = json!({"callId": 42, "params": "{\"status\":\"1\"}"});
        assert_eq!(
            parse_share_screen_1to1(&string_status, 42).map(|p| p.sharing),
            Some(true)
        );
    }

    #[test]
    fn share_screen_1to1_parser_ignores_malformed_and_wrong_call() {
        let malformed = json!({"callId": 42, "params": "not-json"});
        assert_eq!(parse_share_screen_1to1(&malformed, 42), None);
        let missing = json!({"callId": 42});
        assert_eq!(parse_share_screen_1to1(&missing, 42), None);
        let no_status = json!({"callId": 42, "params": "{\"reason\":0}"});
        assert_eq!(parse_share_screen_1to1(&no_status, 42), None);
        let wrong_call = json!({"callId": 43, "params": "{\"status\":1}"});
        assert_eq!(parse_share_screen_1to1(&wrong_call, 42), None);
    }

    #[test]
    fn share_screen_group_parser_extracts_id_and_status() {
        let data = json!({
            "callId": 42,
            "params": {
                "id": 42,
                "hostCall": 99,
                "shareScreenId": 12345,
                "status": 1,
                "callSetting": {"session": "ignored", "zrtcConfig": {}}
            }
        });
        let parsed = parse_group_share_screen(&data, 42).expect("group share parses");
        assert!(parsed.sharing);
        assert_eq!(parsed.share_screen_id, "12345");
        let off = json!({
            "params": "{\"id\":42,\"shareScreenId\":\"12345\",\"status\":0}"
        });
        let parsed_off = parse_group_share_screen(&off, 42).expect("group share off parses");
        assert!(!parsed_off.sharing);
        assert_eq!(parsed_off.share_screen_id, "12345");
    }

    #[test]
    fn share_screen_group_parser_ignores_wrong_call_and_missing_status() {
        let wrong_call = json!({
            "callId": 43,
            "params": {"id": 43, "shareScreenId": 7, "status": 1}
        });
        assert_eq!(parse_group_share_screen(&wrong_call, 42), None);
        let missing_status = json!({
            "params": {"id": 42, "shareScreenId": 7}
        });
        assert_eq!(parse_group_share_screen(&missing_status, 42), None);
    }

    #[test]
    fn show_share_screen_btn_defaults_on_and_honors_exact_one() {
        assert!(show_share_screen_btn_enabled(&[&json!({})]));
        assert!(show_share_screen_btn_enabled(&[
            &json!({"showShareScreenBtn": 1})
        ]));
        assert!(!show_share_screen_btn_enabled(&[
            &json!({"showShareScreenBtn": 0})
        ]));
        assert!(!show_share_screen_btn_enabled(&[
            &json!({"showShareScreenBtn": 2})
        ]));
    }

    #[test]
    fn self_screen_share_start_turns_cam_off_and_stop_restores_it() {
        let (cam, before) = apply_self_screen_share_transition(true, None, true);
        assert!(!cam);
        assert_eq!(before, Some(true));
        let (restored, before_after) = apply_self_screen_share_transition(cam, before, false);
        assert!(restored);
        assert_eq!(before_after, None);
        let (cam_off, before_off) = apply_self_screen_share_transition(false, None, true);
        assert!(!cam_off);
        assert_eq!(before_off, Some(false));
        let (still_off, _) = apply_self_screen_share_transition(cam_off, before_off, false);
        assert!(!still_off);
    }

    #[test]
    fn invite_video_classification_ignores_audio_video_codec_block() {
        assert!(!invite_declares_video(Some(1), Some(0), true, true));
        assert!(!invite_declares_video(None, Some(0), true, true));
        assert!(invite_declares_video(Some(3), Some(1), true, true));
        assert!(invite_declares_video(None, Some(1), false, false));
        assert!(invite_declares_video(None, None, true, false));
        assert!(!invite_declares_video(Some(5), None, true, true));
    }

    #[test]
    fn upgrade_offer_needs_connected_voice_call_with_peer_camera() {
        assert!(should_offer_video_upgrade(true, false, false, true));
        assert!(!should_offer_video_upgrade(false, false, false, true));
        assert!(!should_offer_video_upgrade(true, true, false, true));
        assert!(!should_offer_video_upgrade(true, false, true, true));
        assert!(!should_offer_video_upgrade(true, false, false, false));
    }

    #[test]
    fn call_failure_reason_names_busy_and_unresponsive() {
        assert_eq!(call_failure_reason(1), CALL_FAILURE_TEXT);
        assert_eq!(call_failure_reason(3), CALL_FAILURE_TEXT);
        assert_eq!(call_failure_reason(4), CALL_FAILURE_TEXT);
        assert_eq!(call_failure_reason(9), CALL_FAILURE_TEXT);
        assert_eq!(call_failure_reason(5), "Kết nối thoại bị gián đoạn");
    }

    #[test]
    fn rejection_dialog_is_emitted_before_the_terminal_state() {
        let events = call_rejected_then_terminal(3);
        assert!(matches!(
            &events[0],
            GuiEvent::CallRejected { code: 3, .. }
        ));
        assert!(matches!(
            &events[1],
            GuiEvent::CallStateChanged(state) if state == "ended"
        ));
    }

    #[test]
    fn inbound_relay_token_is_observed_and_never_dropped() {
        let mut pkt = vec![0x0F];
        pkt.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        pkt.extend_from_slice(&[0x80, 112, 0, 1]);
        assert_eq!(relay_header_token(&pkt), Some(0x1234_5678));
        assert_eq!(relay_header_token(&[0x04, 0x80, 112, 0, 1]), None);
        assert_eq!(relay_header_token(&[]), None);
        assert_eq!(
            relay_token_decision(0, Some(9)),
            RelayTokenAction::Observe(9)
        );
        assert_eq!(relay_token_decision(9, Some(9)), RelayTokenAction::Keep);
        assert_eq!(
            relay_token_decision(9, Some(11)),
            RelayTokenAction::Mismatch(11)
        );
        assert_eq!(relay_token_decision(9, None), RelayTokenAction::Keep);
        assert_eq!(relay_token_decision(0, None), RelayTokenAction::Keep);
    }

    #[test]
    fn successful_dials_are_ranked_onto_contiguous_slots() {
        let legs: Vec<Arc<AtomicU16>> =
            (0..2).map(|_| Arc::new(AtomicU16::new(u16::MAX))).collect();
        assign_leg_slots(&legs.iter().collect::<Vec<_>>());
        let slots: Vec<u16> = legs
            .iter()
            .map(|cell| cell.load(std::sync::atomic::Ordering::Relaxed))
            .collect();
        assert_eq!(slots, vec![0, 1]);
    }

    #[test]
    fn failed_candidate_never_claims_a_slot_before_the_survivor() {
        let failed = Arc::new(AtomicU16::new(u16::MAX));
        let survivor = Arc::new(AtomicU16::new(u16::MAX));
        assign_leg_slots(&[&survivor]);
        assert_eq!(
            failed.load(std::sync::atomic::Ordering::Relaxed),
            u16::MAX,
            "a failed dial keeps the unassigned sentinel"
        );
        assert_eq!(
            survivor.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the first survivor ranks as primary even after a failed earlier candidate"
        );
    }

    #[test]
    fn promotion_renumbers_the_primary_back_to_slot_zero() {
        let mut primary = Arc::new(AtomicU16::new(0));
        let mut extras = vec![
            Arc::new(AtomicU16::new(1)),
            Arc::new(AtomicU16::new(2)),
        ];
        std::mem::swap(&mut primary, &mut extras[0]);
        assert_eq!(primary.load(std::sync::atomic::Ordering::Relaxed), 1);
        let cells: Vec<&Arc<AtomicU16>> = extras.iter().collect();
        renumber_slot_cells(&primary, &cells);
        assert_eq!(
            primary.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "the promoted leg owns slot 0, so it inherits the primary-only media resources"
        );
        let slots: Vec<u16> = extras
            .iter()
            .map(|cell| cell.load(std::sync::atomic::Ordering::Relaxed))
            .collect();
        assert_eq!(slots, vec![1, 2]);
    }
}
