//! Phase 2 VoIP media: Opus encode/decode + RTP over UDP.
//!
//! v1: captures mic, encodes Opus, sends RTP to `rtp_addr`; receives RTP
//! through a timestamp-paced jitter buffer (Opus FEC/PLC), plays to speaker.
//! Simple blocking loop with 20 ms frames. The capture path runs a
//! WebRTC-style APM (AEC3, NS, AGC2, HPF) per slot.

use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ctdozlite_native_video_ingress::fanout::{
    VideoAu as FanoutVideoAu, VideoFanout, VideoFanoutRx,
};
use opus::{Channels as OpusChannels, Decoder, Encoder};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::{
    atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering},
    Arc, Condvar, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use crate::call::CallCodecs;
use crate::gui::{CallParticipant, CallVideoAu, GuiEvent, GuiTx};

pub const SAMPLE_RATE: u32 = 16000;
pub const FRAME_SAMPLES: usize = 320; // 20 ms @ 16 kHz
pub const PLAYBACK_MAX_SAMPLES: usize = FRAME_SAMPLES * 8;
pub const PLAYBACK_TARGET_SAMPLES: usize = FRAME_SAMPLES * 3;
pub const CAPTURE_MAX_SAMPLES: usize = FRAME_SAMPLES * 6;
pub const CAPTURE_TARGET_SAMPLES: usize = FRAME_SAMPLES * 2;

static SELECTED_MIC_DEVICE: Mutex<String> = Mutex::new(String::new());
static SELECTED_CAMERA_DEVICE: Mutex<String> = Mutex::new(String::new());
static SELECTED_SPEAKER_DEVICE: Mutex<String> = Mutex::new(String::new());
static CACHED_DEVICES: Mutex<Option<(Vec<String>, Vec<String>)>> = Mutex::new(None);
static CACHED_SPEAKER_DEVICES: Mutex<Option<Vec<String>>> = Mutex::new(None);
static DEVICES_SCANNING: AtomicBool = AtomicBool::new(false);
static SPEAKER_DEVICES_SCANNING: AtomicBool = AtomicBool::new(false);
/// Latest device selection pushed over IPC plus its generation number.
/// Every media loop applies a generation once, so one request reaches all call legs.
static CALL_DEVICE_REQUEST: Mutex<(u64, CallDeviceSelection)> = Mutex::new((
    0,
    CallDeviceSelection {
        mic: String::new(),
        camera: String::new(),
        speaker: String::new(),
        gain: 100,
    },
));
/// Latest captured camera frames shared with the media loops that do not own
/// capture, as `(seq, latest, latest_idr, generation)`.
///
/// `seq` increments on every publish and on every clear, so a reader can tell
/// a fresh frame from one it already consumed. `generation` names the capture
/// thread that published the frames; readers accept frames only from the
/// generation that currently owns capture, so a frame from a previous call or
/// from before a cam-off period is never sent as live video by another leg.
/// Generation `0` is the empty sentinel no live capture owns.
type SharedCamState = (u64, Vec<u8>, Vec<u8>, u64);

static SHARED_CAM_H264: Mutex<SharedCamState> = Mutex::new((0, Vec::new(), Vec::new(), 0));

/// Publish one captured access unit, tagging it with its capture generation.
fn shared_cam_publish(state: &mut SharedCamState, generation: u64, au: Vec<u8>) {
    state.0 = state.0.wrapping_add(1);
    if au_has_idr(&au) {
        state.2 = au.clone();
    }
    state.1 = au;
    state.3 = generation;
}

/// Empty the shared slot and advance `seq` into a fresh epoch, so the emptied
/// slot can never be mistaken for a frame by sequence comparison alone.
fn shared_cam_clear(state: &mut SharedCamState) {
    state.0 = state.0.wrapping_add(1);
    state.1.clear();
    state.2.clear();
    state.3 = 0;
}

/// Clear the shared slot only while it still holds `generation` frames, so a
/// retiring capture cannot wipe a newer call's first frames. Returns whether
/// the slot was cleared.
fn shared_cam_clear_if_generation(state: &mut SharedCamState, generation: u64) -> bool {
    if generation != 0 && state.3 == generation {
        shared_cam_clear(state);
        true
    } else {
        false
    }
}

/// The frame a reader of `expected_generation` may pull: the slot must hold a
/// frame from exactly that generation that this reader has not consumed yet.
/// An emptied slot yields nothing even when its `seq` moved, so a cleared
/// (cam-off or previous-call) frame is never resurrected.
fn shared_cam_pull(
    state: &SharedCamState,
    expected_generation: Option<u64>,
    last_seq: u64,
) -> Option<Vec<u8>> {
    let generation = expected_generation?;
    if generation == 0 || state.3 != generation || state.0 == last_seq || state.1.is_empty() {
        return None;
    }
    Some(state.1.clone())
}

/// The shared IDR of `expected_generation`, if the slot currently holds one.
fn shared_cam_current_idr(
    state: &SharedCamState,
    expected_generation: Option<u64>,
) -> Option<Vec<u8>> {
    let generation = expected_generation?;
    if generation == 0 || state.3 != generation || state.2.is_empty() {
        return None;
    }
    Some(state.2.clone())
}

/// Whether `candidate` is still the shared IDR of `expected_generation`.
/// Adaptation re-enable re-pushes only a still-current IDR; a frame retained
/// from a previous call or a cam-off period never matches.
fn shared_cam_idr_is_current(
    state: &SharedCamState,
    expected_generation: Option<u64>,
    candidate: &[u8],
) -> bool {
    !candidate.is_empty()
        && shared_cam_current_idr(state, expected_generation).is_some_and(|idr| idr == candidate)
}

/// Publish `au` into the shared slot under the capture lease of `generation`,
/// so a capture thread of a released generation cannot write after its lease
/// retired (its frame would tag a stale generation into a slot a newer call
/// already cleared). Returns whether the frame was published.
fn publish_shared_cam(generation: u64, au: Vec<u8>) -> bool {
    with_camera_capture_lease(generation, || {
        if let Ok(mut sh) = SHARED_CAM_H264.lock() {
            shared_cam_publish(&mut sh, generation, au);
        }
    })
}

/// Empty the shared slot; the next frame a reader can pull must be published
/// by a live capture generation after this point.
fn clear_shared_cam() {
    if let Ok(mut sh) = SHARED_CAM_H264.lock() {
        shared_cam_clear(&mut sh);
    }
}

/// Empty the shared slot only while it still holds `generation` frames.
fn clear_shared_cam_if_generation(generation: u64) {
    if let Ok(mut sh) = SHARED_CAM_H264.lock() {
        let _ = shared_cam_clear_if_generation(&mut sh, generation);
    }
}

/// Current shared sequence, for a media loop to snapshot at start so frames
/// published before it started are never pulled as its first live frame.
fn shared_cam_seq_snapshot() -> u64 {
    SHARED_CAM_H264.lock().map(|sh| sh.0).unwrap_or(0)
}

/// Generation currently allowed to capture, if any: the identity an extra
/// leg (which owns no capture) validates shared frames against.
fn current_camera_owner_generation() -> Option<u64> {
    CAMERA_OWNERSHIP.lock().ok().and_then(|state| {
        if state.releasing {
            None
        } else {
            state.owner
        }
    })
}
static CACHED_NATIVE_CAMERAS: Mutex<Option<Vec<ctdozlite_native_video_capture::CameraDevice>>> =
    Mutex::new(None);
static NATIVE_CAMERA_CAPTURE_OVERRIDE: Mutex<Option<bool>> = Mutex::new(None);
static MIC_GAIN_PERCENT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(100);
static MIC_LEVEL_PERMILLE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static REMOTE_AUDIO_ACTIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static CALL_ADAPT_LADDER_ENABLED: AtomicBool = AtomicBool::new(false);
static CALL_NOISE_SUPPRESSION_ENABLED: AtomicBool = AtomicBool::new(false);
static CALL_AEC_ENABLED: AtomicBool = AtomicBool::new(true);
static CALL_AGC_ENABLED: AtomicBool = AtomicBool::new(true);
static CALL_APM_CONFIG_GENERATION: AtomicU64 = AtomicU64::new(1);
static VIDEO_TARGET_BPS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(750_000);
static VIDEO_TARGET_FPS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(24);

/// Enable or disable the sender adaptation ladder (default off pending live-call validation).
pub fn set_call_adaptation_enabled(enabled: bool) {
    CALL_ADAPT_LADDER_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Whether the sender adaptation ladder is active.
pub fn call_adaptation_enabled() -> bool {
    CALL_ADAPT_LADDER_ENABLED.load(Ordering::Relaxed)
}

/// Enable or disable RNNoise-style noise suppression on the capture path.
pub fn set_noise_suppression_enabled(enabled: bool) {
    if CALL_NOISE_SUPPRESSION_ENABLED.swap(enabled, Ordering::Relaxed) != enabled {
        CALL_APM_CONFIG_GENERATION.fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether noise suppression runs before Opus encode.
pub fn noise_suppression_enabled() -> bool {
    CALL_NOISE_SUPPRESSION_ENABLED.load(Ordering::Relaxed)
}

/// Enable or disable acoustic echo cancellation on the call capture path (default on).
pub fn set_call_aec_enabled(enabled: bool) {
    if CALL_AEC_ENABLED.swap(enabled, Ordering::Relaxed) != enabled {
        CALL_APM_CONFIG_GENERATION.fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether acoustic echo cancellation runs on the call capture path.
pub fn call_aec_enabled() -> bool {
    CALL_AEC_ENABLED.load(Ordering::Relaxed)
}

/// Enable or disable automatic gain control on the call capture path (default on).
pub fn set_call_agc_enabled(enabled: bool) {
    if CALL_AGC_ENABLED.swap(enabled, Ordering::Relaxed) != enabled {
        CALL_APM_CONFIG_GENERATION.fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether automatic gain control runs on the call capture path.
pub fn call_agc_enabled() -> bool {
    CALL_AGC_ENABLED.load(Ordering::Relaxed)
}

fn apm_config_generation() -> u64 {
    CALL_APM_CONFIG_GENERATION.load(Ordering::Relaxed)
}

/// Current outbound video bitrate target in bits/s (set by the adaptation ladder).
pub fn video_target_bps() -> u32 {
    VIDEO_TARGET_BPS.load(Ordering::Relaxed)
}

/// Current outbound video frame rate target (set by the adaptation ladder).
pub fn video_target_fps() -> u32 {
    VIDEO_TARGET_FPS.load(Ordering::Relaxed)
}

fn set_video_target_bps(bps: u32) {
    VIDEO_TARGET_BPS.store(bps.max(100_000), Ordering::Relaxed);
}

fn set_video_target_fps(fps: u32) {
    VIDEO_TARGET_FPS.store(fps.clamp(1, 30), Ordering::Relaxed);
}

/// Reset outbound video targets to the level-0 profile values at media-loop start.
///
/// A previous call on the ladder-on path may have stepped the process-wide
/// atomics down (for example 300 kbit/s at 12 fps) while `applied_profile`
/// for the new loop is freshly level 0; without this reset the encoder
/// would keep the stale targets and the in-loop ladder-off branch, which is
/// guarded on `applied_profile.level != 0`, would never correct them. In a
/// fresh process the atomics already hold these level-0 values, so the
/// reset is a no-op there and the ladder-off path stays unchanged.
fn reset_video_targets_to_level0() {
    let profile = SenderProfile::for_level(0);
    set_video_target_fps(profile.video_fps);
    set_video_target_bps(profile.video_bps);
}

/// Set real-time microphone input gain (`0..=200` percent, `100` = unity gain).
pub fn set_mic_gain_percent(pct: u32) {
    MIC_GAIN_PERCENT.store(pct.min(200), Ordering::Relaxed);
}

/// Get current microphone input gain (`0..=200` percent).
pub fn mic_gain_percent() -> u32 {
    MIC_GAIN_PERCENT.load(Ordering::Relaxed)
}

/// Get instantaneous microphone peak level (`0..=1000` permille) for the live Call UI meter.
pub fn mic_level_permille() -> u32 {
    MIC_LEVEL_PERMILLE.load(Ordering::Relaxed)
}
/// Đặt mức mic tức thời từ peak tuyến tính (`0.0..=1.0`) — dùng cho meter khi thu voice.
pub fn set_mic_level_from_peak(peak: f32) {
    MIC_LEVEL_PERMILLE.store((peak.clamp(0.0, 1.0) * 1000.0) as u32, Ordering::Relaxed);
}


/// Whether remote peer audio is currently above the speaking threshold.
pub fn is_remote_speaking() -> bool {
    REMOTE_AUDIO_ACTIVE.load(Ordering::Relaxed)
}

/// Per-SSRC media activity of one remote group-call participant.
#[derive(Default, Clone)]
struct ParticipantActivity {
    level_permille: u16,
    last_audio: Option<std::time::Instant>,
    last_video: Option<std::time::Instant>,
}

/// Group-call member identity by SSRC (the low 32 bits of the member uid):
/// `(uid, display name)`. Filled by the call engine, read when reporting.
///
/// The media loop cannot refresh this map from a room update: the
/// `CMD_ZAVI_ROOM_UPDATED` payload parsed in the media loop is only a sequence
/// of 4-byte LE ids (also truncated to the same 32 bits the SSRC key uses),
/// with no display names and no wider uid string. Partners who join after
/// call setup therefore stay unmapped here instead of receiving a fabricated
/// uid derived from the truncated id. Resolving the SSRC-as-uid placeholder
/// emitted by `participant_snapshot` to a full uid/name is left to the
/// GUI/bridge side, which owns the profile and roster data media lacks.
static PARTICIPANT_NAMES: Mutex<BTreeMap<u32, (String, String)>> = Mutex::new(BTreeMap::new());
/// Live per-SSRC media activity observed on the RTP streams.
static PARTICIPANTS: Mutex<BTreeMap<u32, ParticipantActivity>> = Mutex::new(BTreeMap::new());
/// Whether participant reporting is on: armed per group call, off otherwise,
/// so one-to-one calls never populate the roster.
static PARTICIPANTS_ARMED: AtomicBool = AtomicBool::new(false);

/// A participant with no audio or video for this long is considered gone.
const PARTICIPANT_ACTIVE_WINDOW: Duration = Duration::from_secs(15);
/// Decoded audio newer than this counts as speaking.
const PARTICIPANT_SPEAKING_WINDOW: Duration = Duration::from_millis(400);
/// Peak level (permille) above which decoded audio counts as speaking.
const PARTICIPANT_SPEAKING_PERMILLE: u16 = 20;
/// Video packets newer than this mark the participant as sending video,
/// matching the frozen-texture timeout used by the video path.
const PARTICIPANT_VIDEO_WINDOW: Duration = Duration::from_millis(1800);

/// Replace the group-call member roster (`(uid, display name)` pairs) and
/// arm participant reporting for the call that just started.
pub fn set_group_participants(members: &[(String, String)]) {
    {
        let Ok(mut names) = PARTICIPANT_NAMES.lock() else {
            return;
        };
        names.clear();
        for (uid, name) in members {
            let ssrc = crate::call::uid_str_to_u32(uid);
            if ssrc == 0 || uid.trim().is_empty() {
                continue;
            }
            names.insert(ssrc, (uid.trim().to_string(), name.trim().to_string()));
        }
    }
    if let Ok(mut activity) = PARTICIPANTS.lock() {
        activity.clear();
    }
    PARTICIPANTS_ARMED.store(true, Ordering::Relaxed);
}

/// Drop the group-call roster and stop participant reporting (call ended).
pub fn clear_group_participants() {
    PARTICIPANTS_ARMED.store(false, Ordering::Relaxed);
    if let Ok(mut names) = PARTICIPANT_NAMES.lock() {
        names.clear();
    }
    if let Ok(mut activity) = PARTICIPANTS.lock() {
        activity.clear();
    }
}

fn note_participant_audio(ssrc: u32, peak: f32) {
    if ssrc == 0 || !PARTICIPANTS_ARMED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(mut map) = PARTICIPANTS.lock() {
        let entry = map.entry(ssrc).or_default();
        entry.level_permille = (peak.clamp(0.0, 1.0) * 1000.0) as u16;
        entry.last_audio = Some(std::time::Instant::now());
    }
}

fn note_participant_video(ssrc: u32) {
    if ssrc == 0 || !PARTICIPANTS_ARMED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(mut map) = PARTICIPANTS.lock() {
        map.entry(ssrc).or_default().last_video = Some(std::time::Instant::now());
    }
}

/// Snapshot of the live group-call roster for the GUI, keyed by uid.
///
/// A participant absent from `PARTICIPANT_NAMES` is reported with its SSRC
/// decimal string as `uid` and an empty name placeholder; see the
/// `PARTICIPANT_NAMES` contract for why the media loop cannot resolve that
/// placeholder itself and which side owns the resolution.
fn participant_snapshot() -> Vec<CallParticipant> {
    let mut observed: Vec<(u32, CallParticipant)> = Vec::new();
    match PARTICIPANTS.lock() {
        Ok(map) => {
            for (ssrc, a) in map.iter() {
                let latest = a.last_audio.into_iter().chain(a.last_video).max();
                if latest
                    .map(|t| t.elapsed() >= PARTICIPANT_ACTIVE_WINDOW)
                    .unwrap_or(true)
                {
                    continue;
                }
                observed.push((
                    *ssrc,
                    CallParticipant {
                        uid: String::new(),
                        name: String::new(),
                        speaking: a
                            .last_audio
                            .map(|t| {
                                t.elapsed() < PARTICIPANT_SPEAKING_WINDOW
                                    && a.level_permille >= PARTICIPANT_SPEAKING_PERMILLE
                            })
                            .unwrap_or(false),
                        has_video: a
                            .last_video
                            .map(|t| t.elapsed() < PARTICIPANT_VIDEO_WINDOW)
                            .unwrap_or(false),
                    },
                ));
            }
        }
        Err(_) => return Vec::new(),
    }
    let names: BTreeMap<u32, (String, String)> = PARTICIPANT_NAMES
        .lock()
        .map(|n| n.clone())
        .unwrap_or_default();
    observed
        .into_iter()
        .map(|(ssrc, mut participant)| {
            if let Some((uid, name)) = names.get(&ssrc) {
                participant.uid = uid.clone();
                participant.name = name.clone();
            } else {
                participant.uid = ssrc.to_string();
            }
            participant
        })
        .collect()
}

/// Filter out infrared/Windows Hello depth cameras and virtual audio monitor loopbacks.
pub fn is_ignored_virtual_or_ir_device(name: &str) -> bool {
    let low = name.trim().to_lowercase();
    low.contains("ir camera")
        || low.contains("infrared")
        || low.contains("windows hello")
        || low.contains("depth camera")
        || low.starts_with("monitor of ")
}
pub fn set_selected_mic_device(name: &str) {
    if let Ok(mut g) = SELECTED_MIC_DEVICE.lock() {
        *g = name.trim().to_string();
    }
}

pub fn set_selected_camera_device(name: &str) {
    if let Ok(mut g) = SELECTED_CAMERA_DEVICE.lock() {
        *g = name.trim().to_string();
    }
}

pub fn selected_mic_device() -> String {
    SELECTED_MIC_DEVICE
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

pub fn selected_camera_device() -> String {
    SELECTED_CAMERA_DEVICE
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

/// Select the speaker (audio output) device used for call playback (`""` = system default).
pub fn set_selected_speaker_device(name: &str) {
    if let Ok(mut g) = SELECTED_SPEAKER_DEVICE.lock() {
        *g = name.trim().to_string();
    }
}

/// Currently selected speaker (audio output) device (`""` = system default).
pub fn selected_speaker_device() -> String {
    SELECTED_SPEAKER_DEVICE
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

/// Device selection pushed from the GUI to the daemon: mic/camera/speaker names
/// (`""` = system default) and microphone gain in percent (`0..=200`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallDeviceSelection {
    pub mic: String,
    pub camera: String,
    pub speaker: String,
    pub gain: u32,
}

/// Apply a GUI device selection: update the shared device globals and publish a new
/// request generation that every running media loop picks up exactly once.
pub fn apply_call_devices(mut sel: CallDeviceSelection) {
    sel.gain = sel.gain.min(200);
    set_mic_gain_percent(sel.gain);
    set_selected_mic_device(&sel.mic);
    set_selected_camera_device(&sel.camera);
    set_selected_speaker_device(&sel.speaker);
    if let Ok(mut g) = CALL_DEVICE_REQUEST.lock() {
        g.0 = g.0.wrapping_add(1);
        g.1 = sel;
    }
}

/// Generation of the latest published device request.
pub fn call_device_generation() -> u64 {
    CALL_DEVICE_REQUEST.lock().map(|g| g.0).unwrap_or(0)
}

/// Return the pending device request when it is newer than `applied`.
pub fn take_call_device_request(applied: u64) -> Option<(u64, CallDeviceSelection)> {
    let g = CALL_DEVICE_REQUEST.lock().ok()?;
    if g.0 > applied {
        Some((g.0, g.1.clone()))
    } else {
        None
    }
}

fn probe_speaker_devices_sync() -> Vec<String> {
    let mut speakers = Vec::new();
    let host = cpal::default_host();
    if let Ok(devs) = host.output_devices() {
        for d in devs {
            if let Ok(name) = d.name() {
                let trimmed = name.trim().to_string();
                if !trimmed.is_empty() && !speakers.contains(&trimmed) {
                    speakers.push(trimmed);
                }
            }
        }
    }
    speakers
}

/// Return cached speaker (audio output) device names, scanning in the background when
/// the cache is cold or `refresh` is set. Never blocks the UI thread.
pub fn list_speaker_devices_nonblocking(refresh: bool) -> (Vec<String>, bool) {
    let cached = CACHED_SPEAKER_DEVICES.lock().ok().and_then(|g| g.clone());
    if let (false, Some(list)) = (refresh, cached.clone()) {
        return (list, SPEAKER_DEVICES_SCANNING.load(Ordering::Acquire));
    }
    let list = cached.unwrap_or_default();
    if SPEAKER_DEVICES_SCANNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        let spawned = thread::Builder::new()
            .name("speaker-device-scan".into())
            .spawn(|| {
                struct ScanResetGuard;
                impl Drop for ScanResetGuard {
                    fn drop(&mut self) {
                        SPEAKER_DEVICES_SCANNING.store(false, Ordering::SeqCst);
                    }
                }
                let _guard = ScanResetGuard;
                let list = probe_speaker_devices_sync();
                if let Ok(mut g) = CACHED_SPEAKER_DEVICES.lock() {
                    *g = Some(list);
                }
            });
        if spawned.is_err() {
            SPEAKER_DEVICES_SCANNING.store(false, Ordering::SeqCst);
        }
    }
    (list, SPEAKER_DEVICES_SCANNING.load(Ordering::Acquire))
}

/// Parse the `CTDOZLITE_NATIVE_CAMERA` fallback flag.
///
/// Only `1`, `true`, and `native` (case-insensitive) select the native
/// capture path. Every other value, including unset, empty, `0`, `false`,
/// and `ffmpeg`, keeps the existing FFmpeg capture path for this release.
pub fn parse_native_camera_capture_setting(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "native")
    )
}

/// Whether outbound video uses native camera capture plus `VideoEncoder`
/// instead of the FFmpeg `spawn_camera_capture_thread` path.
///
/// An explicit [`set_native_camera_capture_enabled`] override wins; otherwise
/// `CTDOZLITE_NATIVE_CAMERA` is read. The default is the FFmpeg path, so the
/// native path stays opt-in for this release.
pub fn native_camera_capture_enabled() -> bool {
    if let Ok(guard) = NATIVE_CAMERA_CAPTURE_OVERRIDE.lock() {
        if let Some(enabled) = *guard {
            return enabled;
        }
    }
    parse_native_camera_capture_setting(
        std::env::var("CTDOZLITE_NATIVE_CAMERA").ok().as_deref(),
    )
}

/// Override the native-capture fallback flag in-process; `None` clears the
/// override and returns selection to `CTDOZLITE_NATIVE_CAMERA`.
pub fn set_native_camera_capture_enabled(enabled: Option<bool>) {
    if let Ok(mut guard) = NATIVE_CAMERA_CAPTURE_OVERRIDE.lock() {
        *guard = enabled;
    }
}

/// Dispatch the native-camera helper entrypoint before normal application startup.
///
/// `args` is the full process argument list, including `argv[0]`. A `true`
/// return means helper work finished and the caller must exit successfully
/// instead of starting the GUI or daemon.
///
/// # Errors
/// Returns an error when a helper invocation fails; the caller must exit with
/// a failure status and report it.
pub fn run_camera_helper_if_requested(args: &[String]) -> anyhow::Result<bool> {
    ctdozlite_native_video_capture::run_helper_if_requested(args)
}

/// Snapshot of the last successful native camera discovery, if any.
pub fn cached_native_cameras() -> Vec<ctdozlite_native_video_capture::CameraDevice> {
    CACHED_NATIVE_CAMERAS
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_default()
}

fn cache_native_cameras(devices: &[ctdozlite_native_video_capture::CameraDevice]) {
    if let Ok(mut guard) = CACHED_NATIVE_CAMERAS.lock() {
        *guard = Some(devices.to_vec());
    }
}

/// Resolve a stored camera selection to a native device id.
///
/// Accepts an exact native id, a combined `"<label> [<id>]"` display string
/// as shown in the device list, or an unambiguous legacy display name.
fn resolve_native_camera_id(
    devices: &[ctdozlite_native_video_capture::CameraDevice],
    selection: &str,
) -> anyhow::Result<String> {
    if let Some(device) = devices
        .iter()
        .find(|device| format!("{} [{}]", device.label, device.id) == selection)
    {
        return Ok(device.id.clone());
    }
    ctdozlite_native_video_capture::resolve_device(devices, selection)
}

static VERIFIED_FFMPEG_EXE: Mutex<Option<std::path::PathBuf>> = Mutex::new(None);

/// Last result of [`is_ffmpeg_available`], readable without any subprocess or filesystem scan.
static FFMPEG_AVAILABLE_CACHE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "windows")]
const FFMPEG_BIN_NAME: &str = "ffmpeg.exe";
#[cfg(not(target_os = "windows"))]
const FFMPEG_BIN_NAME: &str = "ffmpeg";

fn is_usable_ffmpeg_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o111) == 0 {
            return false;
        }
    }
    true
}

fn scan_winget_gyan_ffmpeg(local_app_data: &std::path::Path) -> Option<std::path::PathBuf> {
    let pkgs = local_app_data.join("Microsoft").join("WinGet").join("Packages");
    let entries = std::fs::read_dir(&pkgs).ok()?;
    for entry in entries.take(64).flatten() {
        let name = entry.file_name();
        let name_lossy = name.to_string_lossy();
        if !name_lossy.to_ascii_lowercase().starts_with("gyan.ffmpeg") {
            continue;
        }
        let pkg_dir = entry.path();
        let direct = pkg_dir.join("bin").join("ffmpeg.exe");
        if is_usable_ffmpeg_file(&direct) {
            return Some(direct);
        }
        if let Ok(sub_entries) = std::fs::read_dir(&pkg_dir) {
            for sub in sub_entries.take(16).flatten() {
                let candidate = sub.path().join("bin").join("ffmpeg.exe");
                if is_usable_ffmpeg_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn resolve_ffmpeg_exe_with(
    env_overrides: &[Option<std::ffi::OsString>],
    exe_dir: Option<&std::path::Path>,
    path_env: Option<&std::ffi::OsStr>,
    win_userprofile: Option<&std::path::Path>,
    win_localappdata: Option<&std::path::Path>,
    win_programdata: Option<&std::path::Path>,
    win_programfiles: Option<&std::path::Path>,
    win_programfiles_x86: Option<&std::path::Path>,
    include_system_fallbacks: bool,
) -> Option<std::path::PathBuf> {
    for raw_opt in env_overrides {
        if let Some(raw) = raw_opt {
            let trimmed = raw.to_string_lossy().trim().trim_matches('"').to_string();
            if !trimmed.is_empty() {
                let p = std::path::PathBuf::from(trimmed);
                if is_usable_ffmpeg_file(&p) {
                    return Some(p);
                }
            }
        }
    }

    if let Some(dir) = exe_dir {
        for cand in [dir.join(FFMPEG_BIN_NAME), dir.join("bin").join(FFMPEG_BIN_NAME)] {
            if is_usable_ffmpeg_file(&cand) {
                return Some(cand);
            }
        }
    }

    if let Some(pv) = path_env {
        for dir in std::env::split_paths(pv) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let cand = dir.join(FFMPEG_BIN_NAME);
            if is_usable_ffmpeg_file(&cand) {
                return Some(cand);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if let Some(up) = win_userprofile {
            for cand in [
                up.join("scoop").join("apps").join("ffmpeg").join("current").join("bin").join("ffmpeg.exe"),
                up.join("scoop").join("shims").join("ffmpeg.exe"),
            ] {
                if is_usable_ffmpeg_file(&cand) {
                    return Some(cand);
                }
            }
        }
        if let Some(la) = win_localappdata {
            let link = la.join("Microsoft").join("WinGet").join("Links").join("ffmpeg.exe");
            if is_usable_ffmpeg_file(&link) {
                return Some(link);
            }
            if let Some(found) = scan_winget_gyan_ffmpeg(la) {
                return Some(found);
            }
        }
        if let Some(pd) = win_programdata {
            let choco = pd.join("chocolatey").join("bin").join("ffmpeg.exe");
            if is_usable_ffmpeg_file(&choco) {
                return Some(choco);
            }
        }
        if let Some(pf) = win_programfiles {
            let cand = pf.join("ffmpeg").join("bin").join("ffmpeg.exe");
            if is_usable_ffmpeg_file(&cand) {
                return Some(cand);
            }
        }
        if let Some(pf86) = win_programfiles_x86 {
            let cand = pf86.join("ffmpeg").join("bin").join("ffmpeg.exe");
            if is_usable_ffmpeg_file(&cand) {
                return Some(cand);
            }
        }
        if include_system_fallbacks {
            let root_cand = std::path::Path::new(r"C:\ffmpeg\bin\ffmpeg.exe");
            if is_usable_ffmpeg_file(root_cand) {
                return Some(root_cand.to_path_buf());
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (
            win_userprofile,
            win_localappdata,
            win_programdata,
            win_programfiles,
            win_programfiles_x86,
        );
        if include_system_fallbacks {
            for cand in [
                "/opt/homebrew/bin/ffmpeg",
                "/usr/local/bin/ffmpeg",
                "/usr/bin/ffmpeg",
            ] {
                let p = std::path::Path::new(cand);
                if is_usable_ffmpeg_file(p) {
                    return Some(p.to_path_buf());
                }
            }
        }
    }

    None
}

/// Resolve the `ffmpeg` executable path from env overrides, sibling binaries, `PATH`, and OS fallbacks.
pub fn resolve_ffmpeg_exe() -> Option<std::path::PathBuf> {
    let env_overrides = [
        std::env::var_os("FFMPEG_PATH"),
        std::env::var_os("CTDOZLITE_FFMPEG"),
    ];
    let current_exe = std::env::current_exe().ok();
    let exe_dir = current_exe.as_deref().and_then(|p| p.parent());
    let path_env = std::env::var_os("PATH");
    let win_userprofile = std::env::var_os("USERPROFILE").map(std::path::PathBuf::from);
    let win_localappdata = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from);
    let win_programdata = std::env::var_os("ProgramData").map(std::path::PathBuf::from);
    let win_programfiles = std::env::var_os("ProgramFiles").map(std::path::PathBuf::from);
    let win_programfiles_x86 = std::env::var_os("ProgramFiles(x86)").map(std::path::PathBuf::from);
    resolve_ffmpeg_exe_with(
        &env_overrides,
        exe_dir,
        path_env.as_deref(),
        win_userprofile.as_deref(),
        win_localappdata.as_deref(),
        win_programdata.as_deref(),
        win_programfiles.as_deref(),
        win_programfiles_x86.as_deref(),
        true,
    )
}

/// Build a `Command` targeting the resolved `ffmpeg` binary (suppressing console flash on Windows).
pub fn ffmpeg_command() -> std::process::Command {
    let mut cmd = match resolve_ffmpeg_exe() {
        Some(path) => std::process::Command::new(path),
        None => std::process::Command::new("ffmpeg"),
    };
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// Execute a subprocess with concurrent bounded `stdin` writer, bounded `stdout` reader, and hard timeout kill.
pub fn run_bounded_pipe_command(
    cmd: &mut std::process::Command,
    stdin_bytes: Option<&[u8]>,
    timeout: std::time::Duration,
    max_output_bytes: usize,
) -> Option<Vec<u8>> {
    use std::io::{Read, Write};
    cmd.stdin(if stdin_bytes.is_some() {
        std::process::Stdio::piped()
    } else {
        std::process::Stdio::null()
    })
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let stdin_thread = stdin_bytes.and_then(|bytes| {
        child.stdin.take().map(|mut stdin| {
            let payload = bytes.to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&payload);
                drop(stdin);
            })
        })
    });
    let stdout_thread = child.stdout.take().map(|stdout| {
        std::thread::spawn(move || {
            let cap = max_output_bytes.saturating_add(1) as u64;
            let mut buf = Vec::new();
            let _ = stdout.take(cap).read_to_end(&mut buf);
            buf
        })
    });
    let start = std::time::Instant::now();
    let mut killed = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    killed = true;
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                killed = true;
                break None;
            }
        }
    };
    let output = stdout_thread
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    if let Some(h) = stdin_thread {
        let _ = h.join();
    }
    if killed || !status.is_some_and(|s| s.success()) {
        return None;
    }
    if output.is_empty() || output.len() > max_output_bytes {
        return None;
    }
    Some(output)
}

/// Check whether `ffmpeg` is available and passes `-version` (caches only verified path, never poisons missing).
pub fn is_ffmpeg_available() -> bool {
    let Some(exe) = resolve_ffmpeg_exe() else {
        FFMPEG_AVAILABLE_CACHE.store(false, std::sync::atomic::Ordering::Relaxed);
        return false;
    };
    if let Ok(g) = VERIFIED_FFMPEG_EXE.lock() {
        if g.as_ref() == Some(&exe) {
            FFMPEG_AVAILABLE_CACHE.store(true, std::sync::atomic::Ordering::Relaxed);
            return true;
        }
    }
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("-version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let ok = cmd.status().map(|s| s.success()).unwrap_or(false);
    if ok {
        if let Ok(mut g) = VERIFIED_FFMPEG_EXE.lock() {
            *g = Some(exe);
        }
    }
    FFMPEG_AVAILABLE_CACHE.store(ok, std::sync::atomic::Ordering::Relaxed);
    ok
}

/// Last known [`is_ffmpeg_available`] result without a subprocess or filesystem scan.
///
/// The UI thread reads this for cosmetic camera defaults; the probing callers
/// refresh it from worker threads.
pub fn is_ffmpeg_available_cached() -> bool {
    FFMPEG_AVAILABLE_CACHE.load(std::sync::atomic::Ordering::Relaxed)
}
fn probe_media_devices_sync() -> (Vec<String>, Vec<String>) {
    let mut mics = Vec::new();
    let host = cpal::default_host();
    if let Ok(devs) = host.input_devices() {
        for d in devs {
            if let Ok(name) = d.name() {
                let trimmed = name.trim().to_string();
                if !trimmed.is_empty()
                    && !is_ignored_virtual_or_ir_device(&trimmed)
                    && !mics.contains(&trimmed)
                {
                    mics.push(trimmed);
                }
            }
        }
    }
    let cams = if native_camera_capture_enabled() {
        match ctdozlite_native_video_capture::list_devices() {
            Ok(devices) => {
                cache_native_cameras(&devices);
                devices
                    .iter()
                    .filter(|device| !is_ignored_virtual_or_ir_device(&device.label))
                    .map(|device| format!("{} [{}]", device.label, device.id))
                    .collect()
            }
            Err(error) => {
                crate::voip_log::line(
                    "VCAM",
                    format!("native camera discovery failed, falling back to ffmpeg enumeration: {error}"),
                );
                enumerate_ffmpeg_cameras()
            }
        }
    } else {
        enumerate_ffmpeg_cameras()
    };
    (mics, cams)
}
/// Return cached `(mic_devices, camera_devices)` or enumerate once (with `refresh=true` to rescan).
pub fn list_media_devices(refresh: bool) -> (Vec<String>, Vec<String>) {
    if !refresh {
        if let Ok(g) = CACHED_DEVICES.lock() {
            if let Some(ref cached) = *g {
                return cached.clone();
            }
        }
    }
    let pair = probe_media_devices_sync();
    if let Ok(mut g) = CACHED_DEVICES.lock() {
        *g = Some(pair.clone());
    }
    pair
}

/// Return cached `(mics, cams, is_scanning)` immediately without blocking the UI thread.
/// Spawns a background scan on cold cache or when `refresh` is true.
pub fn list_media_devices_nonblocking(refresh: bool) -> (Vec<String>, Vec<String>, bool) {
    let cached = CACHED_DEVICES
        .lock()
        .ok()
        .and_then(|g| g.clone());
    if !refresh {
        if let Some(pair) = cached {
            return (pair.0, pair.1, DEVICES_SCANNING.load(Ordering::Acquire));
        }
    }
    let (mics, cams) = cached.unwrap_or_default();
    if DEVICES_SCANNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
    {
        let spawned = std::thread::Builder::new()
            .name("media-device-scan".into())
            .spawn(|| {
                struct ScanResetGuard;
                impl Drop for ScanResetGuard {
                    fn drop(&mut self) {
                        DEVICES_SCANNING.store(false, Ordering::SeqCst);
                    }
                }
                let _guard = ScanResetGuard;
                let pair = probe_media_devices_sync();
                if let Ok(mut g) = CACHED_DEVICES.lock() {
                    *g = Some(pair);
                }
            });
        if spawned.is_err() {
            DEVICES_SCANNING.store(false, Ordering::SeqCst);
        }
    }
    (mics, cams, DEVICES_SCANNING.load(Ordering::Acquire))
}

fn enumerate_ffmpeg_cameras() -> Vec<String> {
    #[cfg(target_os = "windows")]
    {
        let mut cmd = ffmpeg_command();
        cmd.args([
            "-hide_banner",
            "-list_devices",
            "true",
            "-f",
            "dshow",
            "-i",
            "dummy",
        ]);
        if let Ok(out) = cmd.output() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let mut cams = Vec::new();
            for line in stderr.lines() {
                if line.contains("Alternative name") {
                    continue;
                }
                if line.contains("(video)") && line.contains('"') {
                    let parts: Vec<&str> = line.split('"').collect();
                    if parts.len() >= 2 {
                        let name = parts[1].trim().to_string();
                        if !name.is_empty()
                            && !is_ignored_virtual_or_ir_device(&name)
                            && !cams.contains(&name)
                        {
                            cams.push(name);
                        }
                    }
                }
            }
            if cams.is_empty() {
                for line in stderr.lines() {
                    if line.contains("Alternative name") {
                        continue;
                    }
                    if line.contains("(none)") && line.contains('"') {
                        let parts: Vec<&str> = line.split('"').collect();
                        if parts.len() >= 2 {
                            let name = parts[1].trim().to_string();
                            if !name.is_empty()
                                && !is_ignored_virtual_or_ir_device(&name)
                                && !cams.contains(&name)
                            {
                                cams.push(name);
                            }
                        }
                    }
                }
            }
            cams
        } else {
            Vec::new()
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = ffmpeg_command();
        cmd.args([
            "-hide_banner",
            "-f",
            "avfoundation",
            "-list_devices",
            "true",
            "-i",
            "",
        ]);
        if let Ok(out) = cmd.output() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let mut cams = Vec::new();
            let mut in_video_section = false;
            for line in stderr.lines() {
                if line.contains("AVFoundation video devices:") {
                    in_video_section = true;
                    continue;
                }
                if line.contains("AVFoundation audio devices:") {
                    break;
                }
                if in_video_section {
                    if let Some((_, right)) = line.rsplit_once(']') {
                        let name = right.trim().to_string();
                        if !name.is_empty() && !cams.contains(&name) {
                            cams.push(name);
                        }
                    }
                }
            }
            if !cams.is_empty() {
                return cams;
            }
        }
        vec!["0".to_string()]
    }
    #[cfg(target_os = "linux")]
    {
        let mut cams = Vec::new();
        for idx in 0..8 {
            let dev = format!("/dev/video{idx}");
            if std::path::Path::new(&dev).exists() {
                cams.push(dev);
            }
        }
        cams
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Vec::new()
    }
}

/// Latest media generation per slot; a starting slot supersedes only its own previous loop,
/// never another participant's.
static SLOT_GENERATIONS: Mutex<Vec<(u16, u64)>> = Mutex::new(Vec::new());

/// Upper bound of tracked slots; the oldest entry is forgotten beyond it.
const SLOT_GENERATIONS_MAX: usize = 64;

/// Register a starting media loop for `slot` and return its generation.
fn begin_media_generation(slot: u16) -> u64 {
    let Ok(mut gens) = SLOT_GENERATIONS.lock() else {
        return 0;
    };
    if let Some(entry) = gens.iter_mut().find(|(s, _)| *s == slot) {
        entry.1 = entry.1.wrapping_add(1);
        return entry.1;
    }
    if gens.len() >= SLOT_GENERATIONS_MAX {
        gens.remove(0);
    }
    gens.push((slot, 1));
    1
}

/// Whether the loop of `slot` with `generation` is still the newest one for that slot.
fn media_generation_is_current(slot: u16, generation: u64) -> bool {
    if generation == 0 {
        return true;
    }
    SLOT_GENERATIONS
        .lock()
        .ok()
        .and_then(|gens| {
            gens.iter()
                .find(|(s, _)| *s == slot)
                .map(|(_, latest)| slot_generation_is_current(*latest, generation))
        })
        .unwrap_or(true)
}

/// A loop is current while no newer loop started for the same slot.
fn slot_generation_is_current(latest: u64, mine: u64) -> bool {
    latest <= mine
}

/// Bound for one media thread to open its devices and initialise the Opus
/// encoder and decoder before [`MediaHandle::start_with_sockets`] reports
/// success. Cold PipeWire/ALSA opens plus codec init are normally far under
/// a second; five seconds leaves headroom for a busy audio server while
/// staying well inside the call-connect watchdog, and the wait only ever
/// expires on the failure path.
pub const MEDIA_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Startup state reported by the media thread once the encoder and decoder
/// are ready. A missing microphone or speaker degrades the call (silent
/// capture, discarded playback) instead of failing it, matching the
/// `receiveCallWhileNoMicrophoneDetected` and
/// `receiveCallWhileNoSpeakerDetected` capabilities advertised to the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MediaStartup {
    /// No usable microphone was opened; outbound frames are silence.
    pub no_microphone: bool,
    /// No usable speaker was opened; decoded playback is discarded.
    pub no_speaker: bool,
}

/// Effective microphone and camera state a media leg must boot with.
///
/// The leg atomics are initialised from this state before the media thread
/// spawns, so the first encoded frames already honour the caller's mute and
/// camera choices instead of going live until a post-start setter lands.
/// The default is a live microphone with the camera off, matching the
/// historical [`MediaHandle::start`] behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MediaStartState {
    /// Whether the microphone starts muted.
    pub mic_muted: bool,
    /// Whether the camera starts enabled.
    pub cam_enabled: bool,
}

/// Map the media thread's startup acknowledgement onto the result callers
/// see: an explicit failure and a missing acknowledgement (timeout or a
/// thread that ended first) are both startup failures, never success. A
/// degraded device set is still success and carries its flags in
/// [`MediaStartup`]; only encoder and decoder failures stay failures.
fn media_startup_outcome(
    ack: std::result::Result<Result<MediaStartup, String>, std::sync::mpsc::RecvTimeoutError>,
) -> std::result::Result<MediaStartup, String> {
    match ack {
        Ok(inner) => inner,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err("media startup timed out".into())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err("media thread ended before startup completed".into())
        }
    }
}

pub struct MediaHandle {
    stop: Arc<AtomicBool>,
    mic_muted: Arc<AtomicBool>,
    cam_enabled: Arc<AtomicBool>,
    is_video: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}
impl MediaHandle {
    pub fn start(rtp_addr: String, local_port: u16) -> Result<Self> {
        Self::start_with_sockets(
            rtp_addr,
            String::new(),
            0,
            0,
            true,
            0,
            None,
            None,
            local_port,
            None,
            false,
            None,
            None,
            CallCodecs::default(),
            None,
            MediaStartState::default(),
        )
    }

    /// Start one media slot.
    ///
    /// `codecs` is the inbound codec map negotiated with the peer for this
    /// leg; its payload types drive RTP dispatch, and announced codecs this
    /// client cannot decode are logged once and dropped.
    ///
    /// `slot_cell`, when given, names the leg's live slot: while it holds the renumber
    /// sentinel the loop starts unassigned instead of registering a generation for a
    /// bogus slot.
    ///
    /// `start_state` seeds the microphone and camera atomics before the
    /// media thread spawns, so a leg never transmits a live microphone or
    /// camera frame the caller meant to start muted or off.
    #[allow(clippy::too_many_arguments)]
    pub fn start_with_sockets(
        rtp_addr: String,
        rtcp_addr: String,
        from_uid_u32: u32,
        partner_uid_u32: u32,
        is_caller: bool,
        relay_token: u32,
        udp_rtp_sock: Option<Arc<tokio::net::UdpSocket>>,
        udp_rtcp_sock: Option<Arc<tokio::net::UdpSocket>>,
        local_port: u16,
        slot_cell: Option<Arc<AtomicU16>>,
        is_video: bool,
        gui_tx: Option<GuiTx>,
        egui_ctx: Option<eframe::egui::Context>,
        codecs: CallCodecs,
        relay_token_cell: Option<Arc<AtomicU32>>,
        start_state: MediaStartState,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let mic_muted = Arc::new(AtomicBool::new(start_state.mic_muted));
        let cam_enabled = Arc::new(AtomicBool::new(start_state.cam_enabled));
        let is_video = Arc::new(AtomicBool::new(is_video));
        let relay_token = match relay_token_cell {
            Some(cell) => {
                if cell.load(Ordering::Relaxed) == 0 && relay_token != 0 {
                    cell.store(relay_token, Ordering::Relaxed);
                }
                cell
            }
            None => Arc::new(AtomicU32::new(relay_token)),
        };
        let mut threads = Vec::new();
        let startup_slot = slot_cell.as_ref().and_then(live_slot);
        let slot_assigned = slot_cell.is_none() || startup_slot.is_some();
        let slot_idx = match startup_slot {
            Some(slot) => slot,
            None if slot_cell.is_none() && udp_rtp_sock.is_some() => local_port,
            None => 0,
        };
        let slot_generation = if slot_assigned {
            begin_media_generation(slot_idx)
        } else {
            0
        };
        let fallback_sock = if udp_rtp_sock.is_none() {
            let s = UdpSocket::bind(format!("0.0.0.0:{local_port}"))?;
            let _ = s.set_read_timeout(Some(Duration::from_millis(10)));
            Some(Arc::new(s))
        } else {
            None
        };

        let stop_t = stop.clone();
        let mute_t = mic_muted.clone();
        let cam_t = cam_enabled.clone();
        let video_t = is_video.clone();
        let token_t = relay_token.clone();
        let (startup_tx, startup_rx) =
            std::sync::mpsc::channel::<Result<MediaStartup, String>>();
        let t = thread::spawn(move || {
            run_media_loop(
                stop_t,
                mute_t,
                cam_t,
                udp_rtp_sock,
                udp_rtcp_sock,
                fallback_sock,
                rtp_addr,
                rtcp_addr,
                from_uid_u32,
                partner_uid_u32,
                is_caller,
                token_t,
                slot_idx,
                slot_assigned,
                slot_cell,
                slot_generation,
                video_t,
                gui_tx,
                egui_ctx,
                codecs,
                Some(startup_tx),
            );
        });
        threads.push(t);

        match media_startup_outcome(startup_rx.recv_timeout(MEDIA_STARTUP_TIMEOUT)) {
            Ok(startup) => {
                if startup.no_microphone || startup.no_speaker {
                    crate::voip_log::line(
                        "CALL",
                        format!(
                            "media startup degraded no_mic={} no_speaker={}",
                            startup.no_microphone, startup.no_speaker
                        ),
                    );
                }
            }
            Err(e) => {
                stop.store(true, Ordering::Relaxed);
                anyhow::bail!("{e}");
            }
        }
        if threads.iter().all(|t| t.is_finished()) {
            stop.store(true, Ordering::Relaxed);
            anyhow::bail!("media thread ended before startup completed");
        }

        Ok(Self {
            stop,
            mic_muted,
            cam_enabled,
            is_video,
            threads,
        })
    }

    pub fn set_mic_muted(&self, muted: bool) {
        self.mic_muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_cam_enabled(&self, enabled: bool) {
        self.cam_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Mark this leg as carrying video (or not) while its loop keeps running,
    /// so a voice-to-video upgrade engages video RTCP, PLI and negotiation
    /// without restarting the media threads.
    pub fn set_video(&self, is_video: bool) {
        self.is_video.store(is_video, Ordering::Relaxed);
    }
}

/// Stops the media threads without waiting for them.
///
/// The caller only flips the stop flag and hands the thread handles to a
/// detached reaper, so dropping a handle from the call engine (which may hold
/// the active-call lock) never waits on cpal/ALSA stream teardown. The reaper
/// joins in the background and exits once the threads observe the flag. When
/// no thread handle is left the drop is a no-op beyond setting the flag.
impl Drop for MediaHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let threads = std::mem::take(&mut self.threads);
        if threads.is_empty() {
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("media-handle-reaper".into())
            .spawn(move || {
                for t in threads {
                    let _ = t.join();
                }
            });
        if let Err(e) = spawned {
            crate::voip_log::line(
                "VAUD",
                format!("media reaper spawn failed, threads detached: {e}"),
            );
        }
    }
}

/// Unwrap a Zalo UDP relay packet (`0x00893524..0x008936D1` in `ZaloCall.exe`) into its inner RTP slice.
pub fn unwrap_zalo_relay_rtp(pkt: &[u8]) -> Option<&[u8]> {
    if pkt.len() < 12 {
        return None;
    }
    let inner = match pkt[0] {
        // 1-byte relay media header (`0x04` = incoming audio RTP, `0x07` = P2P RTP, `0x0E` = incoming video RTP)
        0x04 | 0x07 | 0x0E => pkt.get(1..)?,
        // 5-byte relay media header (`0x03` / `0x05` / `0x0D` / `0x0F` + `token: u32 LE`)
        0x03 | 0x05 | 0x0D | 0x0F => pkt.get(5..)?,
        // 9-byte `0x7F` relay media header (`0x7F, 0x00, role, call_id: u32 LE, cmd: u16 LE`)
        0x7F if pkt.len() > 9 => {
            let cmd = u16::from_le_bytes([pkt[7], pkt[8]]);
            if (6..=10).contains(&cmd) {
                pkt.get(9..)?
            } else {
                return None;
            }
        }
        // 25-byte `0x02` relay media header (`cmd == 0x0032` at `0x008937C8`)
        0x02 if pkt.len() > 25 && u16::from_le_bytes([pkt[18], pkt[19]]) == 0x0032 => {
            pkt.get(25..)?
        }
        // Standard raw RTP v2 (`V=2` in top 2 bits)
        b if (b & 0xC0) == 0x80 => pkt,
        _ => return None,
    };
    if inner.len() >= 12 && (inner[0] & 0xC0) == 0x80 {
        Some(inner)
    } else {
        None
    }
}

/// Bounded PCM ring buffer that trims excess backlog down to `target_samples` with a short crossfade.
pub struct BoundedAudioBuffer {
    samples: VecDeque<f32>,
    max_samples: usize,
    target_samples: usize,
    dropped_samples: u64,
}

impl BoundedAudioBuffer {
    /// Construct a bounded PCM buffer calibrated to `FRAME_SAMPLES`.
    pub fn new(max_samples: usize, target_samples: usize) -> Self {
        let max_s = max_samples.max(FRAME_SAMPLES);
        let target_s = target_samples.min(max_s);
        Self {
            samples: VecDeque::with_capacity(max_s),
            max_samples: max_s,
            target_samples: target_s,
            dropped_samples: 0,
        }
    }

    /// Push PCM samples and drop the oldest backlog if capacity exceeds `max_samples`.
    pub fn push_samples(&mut self, pcm: &[f32]) -> usize {
        self.samples.extend(pcm.iter().copied());
        if self.samples.len() > self.max_samples {
            let drop_n = self.samples.len().saturating_sub(self.target_samples);
            let remaining = self.samples.len().saturating_sub(drop_n);
            let fade_len = drop_n.min(16).min(remaining);
            let mut tail_buf = [0.0_f32; 16];
            for (k, slot) in tail_buf.iter_mut().take(fade_len).enumerate() {
                *slot = self.samples[drop_n - fade_len + k];
            }
            self.samples.drain(..drop_n);
            for (k, &tail) in tail_buf.iter().take(fade_len).enumerate() {
                let alpha = (k + 1) as f32 / (fade_len + 1) as f32;
                let kept = self.samples[k];
                self.samples[k] = tail * (1.0 - alpha) + kept * alpha;
            }
            self.dropped_samples = self.dropped_samples.saturating_add(drop_n as u64);
            drop_n
        } else {
            0
        }
    }

    /// Pop one complete frame of length `frame_len` if available.
    pub fn pop_frame(&mut self, frame_len: usize) -> Option<Vec<f32>> {
        if self.samples.len() >= frame_len {
            Some(self.samples.drain(..frame_len).collect())
        } else {
            None
        }
    }

    /// Pop the next single PCM sample.
    pub fn pop_front(&mut self) -> Option<f32> {
        self.samples.pop_front()
    }

    /// Peek at the next PCM sample without removing it.
    pub fn front(&self) -> Option<f32> {
        self.samples.front().copied()
    }

    /// Return the number of buffered samples.
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Return true when the buffer contains no samples.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Discard all currently queued samples.
    pub fn clear(&mut self) {
        self.samples.clear();
    }

    /// Total number of overflow samples dropped over the buffer's lifetime.
    pub fn dropped_samples(&self) -> u64 {
        self.dropped_samples
    }

    /// Current queued audio duration in milliseconds at `SAMPLE_RATE`.
    pub fn buffered_ms(&self) -> u32 {
        ((self.samples.len() as u64 * 1000) / SAMPLE_RATE as u64) as u32
    }

    /// Cumulative overflow dropped audio duration in milliseconds at `SAMPLE_RATE`.
    pub fn dropped_ms(&self) -> u64 {
        (self.dropped_samples * 1000) / SAMPLE_RATE as u64
    }
}

/// Minimum adaptive target delay of the inbound audio jitter buffer.
pub const AUDIO_JB_MIN_TARGET_MS: u32 = 40;
/// Startup target delay of the inbound audio jitter buffer.
pub const AUDIO_JB_INITIAL_TARGET_MS: u32 = 60;
/// Maximum adaptive target delay of the inbound audio jitter buffer.
pub const AUDIO_JB_MAX_TARGET_MS: u32 = 200;
/// Maximum number of packets retained per inbound audio stream.
pub const AUDIO_JB_MAX_PACKETS: usize = 200;
/// Maximum number of concurrent inbound audio streams per media slot.
pub const AUDIO_JB_MAX_STREAMS: usize = 8;
/// Idle time after which an inbound audio stream is evicted.
pub const AUDIO_JB_STREAM_TIMEOUT_MS: u64 = 5000;
/// Maximum age of a packet accepted behind the playout cursor.
pub const AUDIO_JB_MAX_LATE_MS: u32 = 200;
/// Maximum playout actions drained per stream and media-loop tick.
pub const AUDIO_JB_MAX_ACTIONS_PER_TICK: usize = 5;
/// Scratch PCM capacity for one decoded Opus frame (120 ms at 16 kHz).
pub const MAX_DECODE_SAMPLES: usize = 1920;
/// Default RTP timestamp clock rate of the inbound buffer (Opus at 48 kHz).
pub const AUDIO_JB_DEFAULT_RTP_CLOCK_RATE: u32 = 48000;
/// Maximum consecutive concealment frames before a stream goes silent and re-anchors.
pub const AUDIO_JB_MAX_CONSECUTIVE_CONCEAL_FRAMES: usize = 10;
/// Maximum buffered payload bytes retained per inbound audio stream.
pub const AUDIO_JB_MAX_BUFFERED_BYTES: usize = 128 * 1024;

/// Tuning of one [`AudioJitterBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioJitterConfig {
    /// Lower bound of the adaptive target delay.
    pub min_target_ms: u32,
    /// Target delay before the first adaptation.
    pub initial_target_ms: u32,
    /// Upper bound of the adaptive target delay.
    pub max_target_ms: u32,
    /// Upper bound of buffered packets.
    pub max_packets: usize,
    /// RTP timestamp clock rate; every timestamp delta is paced on this clock.
    pub rtp_clock_rate: u32,
    /// Upper bound of consecutive concealment frames emitted per loss burst.
    pub max_consecutive_conceal_frames: usize,
    /// Upper bound of buffered payload bytes, in addition to `max_packets`.
    pub max_buffered_bytes: usize,
}

impl Default for AudioJitterConfig {
    fn default() -> Self {
        Self {
            min_target_ms: AUDIO_JB_MIN_TARGET_MS,
            initial_target_ms: AUDIO_JB_INITIAL_TARGET_MS,
            max_target_ms: AUDIO_JB_MAX_TARGET_MS,
            max_packets: AUDIO_JB_MAX_PACKETS,
            rtp_clock_rate: AUDIO_JB_DEFAULT_RTP_CLOCK_RATE,
            max_consecutive_conceal_frames: AUDIO_JB_MAX_CONSECUTIVE_CONCEAL_FRAMES,
            max_buffered_bytes: AUDIO_JB_MAX_BUFFERED_BYTES,
        }
    }
}

/// One playout decision of the inbound audio jitter buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioPlayoutAction {
    /// Decode this packet normally.
    Play {
        /// Extended RTP sequence number.
        seq: u64,
        /// Opus payload.
        payload: Vec<u8>,
    },
    /// Conceal one missing frame at its expected duration.
    Conceal {
        /// Extended RTP sequence number of the missing packet.
        seq: u64,
        /// Expected duration of the missing frame in milliseconds.
        frame_ms: u32,
    },
}

/// Outcome of [`AudioJitterBuffer::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioJitterPush {
    /// Stored in order.
    Inserted {
        /// Extended RTP sequence number.
        seq_ext: u64,
    },
    /// Stored after an out-of-order arrival.
    Reordered {
        /// Extended RTP sequence number.
        seq_ext: u64,
    },
    /// Already buffered or already played.
    Duplicate,
    /// Older than the playout cursor.
    TooLate,
    /// The stream anchor was reset and the packet started a fresh prebuffer.
    Flushed,
}

/// Counters and delays of one [`AudioJitterBuffer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioJitterStats {
    /// Current adaptive target delay in milliseconds.
    pub target_ms: u32,
    /// Approximate duration of buffered audio in milliseconds.
    pub buffered_ms: u32,
    /// Frames played normally.
    pub played: u64,
    /// Frames concealed by packet-loss concealment.
    pub plc_frames: u64,
    /// Payload bytes currently buffered (snapshot filled by `stats`).
    pub buffered_bytes: usize,
    /// Packets rejected as too late.
    pub late: u64,
    /// Packets rejected as duplicates.
    pub duplicates: u64,
    /// Packets dropped by capacity trimming or stream resets.
    pub flushed: u64,
    /// Deepest packet backlog observed.
    pub max_depth: usize,
}

#[derive(Debug, Clone)]
struct JbPacket {
    payload: Vec<u8>,
    ts_ext: u64,
}

#[derive(Debug, Clone, Copy)]
struct JbAnchor {
    wall: Instant,
    ts_ext: u64,
}

const JB_TS_BIAS: u64 = 1 << 32;

/// Per-SSRC inbound audio jitter buffer: ordered, RTP-timestamp paced, adaptive target delay.
pub struct AudioJitterBuffer {
    config: AudioJitterConfig,
    target_ms: u32,
    anchor: Option<JbAnchor>,
    next_seq: u64,
    next_due: Instant,
    last_frame_ms: u32,
    packets: BTreeMap<u64, JbPacket>,
    seq_high_raw: u16,
    seq_high_ext: u64,
    ts_high_raw: u32,
    ts_high_ext: u64,
    last_arrival: Instant,
    last_transit: Option<i64>,
    jitter: f64,
    last_target_step: Instant,
    highest_inserted: u64,
    recent_played: VecDeque<u64>,
    consecutive_conceal: usize,
    stats: AudioJitterStats,
}

impl AudioJitterBuffer {
    /// Allocate an empty buffer for one stream.
    pub fn new(config: AudioJitterConfig) -> Self {
        let min_target_ms = config.min_target_ms;
        let max_target_ms = config.max_target_ms.max(min_target_ms);
        let initial_target_ms = config.initial_target_ms.clamp(min_target_ms, max_target_ms);
        let now = Instant::now();
        Self {
            config: AudioJitterConfig {
                min_target_ms,
                initial_target_ms,
                max_target_ms,
                max_packets: config.max_packets.max(1),
                rtp_clock_rate: if config.rtp_clock_rate == 0 {
                    AUDIO_JB_DEFAULT_RTP_CLOCK_RATE
                } else {
                    config.rtp_clock_rate
                },
                max_consecutive_conceal_frames: config.max_consecutive_conceal_frames.max(1),
                max_buffered_bytes: config.max_buffered_bytes.max(1),
            },
            target_ms: initial_target_ms,
            anchor: None,
            next_seq: 0,
            next_due: now,
            last_frame_ms: 20,
            packets: BTreeMap::new(),
            seq_high_raw: 0,
            seq_high_ext: 0,
            ts_high_raw: 0,
            ts_high_ext: 0,
            last_arrival: now,
            last_transit: None,
            jitter: 0.0,
            last_target_step: now,
            highest_inserted: 0,
            recent_played: VecDeque::new(),
            consecutive_conceal: 0,
            stats: AudioJitterStats::default(),
        }
    }

    /// Override the target delay, clamped to the configured bounds.
    pub fn set_target_delay_ms(&mut self, ms: u32) {
        self.target_ms = ms.clamp(self.config.min_target_ms, self.config.max_target_ms);
    }

    /// RTP timestamp clock rate this buffer paces on.
    pub fn rtp_clock_rate(&self) -> u32 {
        self.config.rtp_clock_rate
    }

    /// Current counters and delays.
    pub fn stats(&self) -> AudioJitterStats {
        AudioJitterStats {
            target_ms: self.target_ms,
            buffered_ms: (self.packets.len() as u64 * self.last_frame_ms as u64) as u32,
            buffered_bytes: self.buffered_bytes(),
            ..self.stats
        }
    }

    fn buffered_bytes(&self) -> usize {
        self.packets.values().map(|pkt| pkt.payload.len()).sum()
    }

    fn ts_to_ms(&self, delta: i64) -> i64 {
        delta * 1000 / self.config.rtp_clock_rate as i64
    }

    /// Store one received Opus packet.
    pub fn push(
        &mut self,
        seq: u16,
        rtp_ts: u32,
        payload: Vec<u8>,
        now: Instant,
    ) -> AudioJitterPush {
        if self.anchor.is_none() {
            self.anchor_stream(seq, rtp_ts, now);
            return self.accept(seq as u64, self.ts_high_ext, payload, now);
        }
        if now.saturating_duration_since(self.last_arrival) > Duration::from_secs(2) {
            self.anchor_stream(seq, rtp_ts, now);
            self.accept(seq as u64, self.ts_high_ext, payload, now);
            return AudioJitterPush::Flushed;
        }
        let ts_delta = rtp_ts.wrapping_sub(self.ts_high_raw) as i32;
        let ts_cand = self.ts_high_ext as i64 + ts_delta as i64;
        let ts_jump_ms = self
            .ts_to_ms(ts_cand - self.ts_high_ext as i64)
            .unsigned_abs();
        if ts_jump_ms > 5000 {
            self.anchor_stream(seq, rtp_ts, now);
            self.accept(seq as u64, self.ts_high_ext, payload, now);
            return AudioJitterPush::Flushed;
        }
        if ts_cand > self.ts_high_ext as i64 {
            self.ts_high_raw = rtp_ts;
            self.ts_high_ext = ts_cand as u64;
        }
        let seq_delta = seq.wrapping_sub(self.seq_high_raw) as i16;
        let seq_cand = self.seq_high_ext as i64 + seq_delta as i64;
        if seq_cand < 0 {
            self.stats.late += 1;
            return AudioJitterPush::TooLate;
        }
        let seq_ext = seq_cand as u64;
        if seq_ext > self.seq_high_ext {
            self.seq_high_raw = seq;
            self.seq_high_ext = seq_ext;
        }
        self.accept(seq_ext, ts_cand as u64, payload, now)
    }

    /// Produce the next due playout action, or `None` while waiting for the next deadline.
    pub fn poll(&mut self, now: Instant) -> Option<AudioPlayoutAction> {
        self.anchor?;
        if now < self.next_due {
            return None;
        }
        let due = match self.packets.get(&self.next_seq) {
            Some(pkt) => {
                let due = self.packet_due(pkt.ts_ext);
                if due > now {
                    return None;
                }
                due
            }
            None => {
                if self.consecutive_conceal >= self.config.max_consecutive_conceal_frames {
                    self.stop_concealing(now);
                    return None;
                }
                let seq = self.next_seq;
                let frame_ms = self.last_frame_ms;
                self.next_seq += 1;
                self.next_due += Duration::from_millis(frame_ms as u64);
                self.consecutive_conceal += 1;
                self.stats.plc_frames += 1;
                self.target_ms = (self.target_ms + 20).min(self.config.max_target_ms);
                return Some(AudioPlayoutAction::Conceal { seq, frame_ms });
            }
        };
        let pkt = self.packets.remove(&self.next_seq)?;
        let duration_ms = match self.packets.get(&(self.next_seq + 1)) {
            Some(next) if next.ts_ext > pkt.ts_ext => self
                .ts_to_ms(next.ts_ext as i64 - pkt.ts_ext as i64)
                .clamp(10, 120) as u32,
            _ => self.last_frame_ms,
        };
        self.last_frame_ms = duration_ms;
        let seq = self.next_seq;
        self.next_seq += 1;
        self.next_due = due + Duration::from_millis(duration_ms as u64);
        self.consecutive_conceal = 0;
        self.stats.played += 1;
        self.recent_played.push_back(seq);
        if self.recent_played.len() > 64 {
            self.recent_played.pop_front();
        }
        Some(AudioPlayoutAction::Play {
            seq,
            payload: pkt.payload,
        })
    }

    /// Stop emitting PLC at the consecutive cap and re-anchor without a burst.
    fn stop_concealing(&mut self, now: Instant) {
        self.consecutive_conceal = 0;
        match self.packets.iter().next() {
            Some((&earliest, pkt)) => {
                let ts_ext = pkt.ts_ext;
                self.stats.flushed = self
                    .stats
                    .flushed
                    .saturating_add(earliest.saturating_sub(self.next_seq));
                self.anchor = Some(JbAnchor { wall: now, ts_ext });
                self.next_seq = earliest;
                self.next_due = now + Duration::from_millis(self.target_ms as u64);
            }
            None => {
                self.anchor = None;
                self.packets.clear();
            }
        }
    }

    fn anchor_stream(&mut self, seq: u16, rtp_ts: u32, now: Instant) {
        self.ts_high_raw = rtp_ts;
        self.ts_high_ext = rtp_ts as u64 + JB_TS_BIAS;
        self.seq_high_raw = seq;
        self.seq_high_ext = seq as u64;
        self.anchor = Some(JbAnchor {
            wall: now,
            ts_ext: self.ts_high_ext,
        });
        self.next_seq = seq as u64;
        self.next_due = now + Duration::from_millis(self.target_ms as u64);
        self.last_frame_ms = 20;
        self.packets.clear();
        self.highest_inserted = seq as u64;
        self.recent_played.clear();
        self.consecutive_conceal = 0;
        self.last_arrival = now;
        self.last_transit = None;
        self.jitter = 0.0;
        self.last_target_step = now;
    }

    fn accept(
        &mut self,
        seq_ext: u64,
        ts_ext: u64,
        payload: Vec<u8>,
        now: Instant,
    ) -> AudioJitterPush {
        if self.packets.contains_key(&seq_ext) || self.recent_played.contains(&seq_ext) {
            self.stats.duplicates += 1;
            return AudioJitterPush::Duplicate;
        }
        if seq_ext < self.next_seq {
            self.stats.late += 1;
            return AudioJitterPush::TooLate;
        }
        let reordered = seq_ext < self.highest_inserted;
        self.highest_inserted = self.highest_inserted.max(seq_ext);
        self.packets.insert(seq_ext, JbPacket { payload, ts_ext });
        self.last_arrival = now;
        self.observe_arrival(ts_ext, now);
        self.trim_capacity();
        self.stats.max_depth = self.stats.max_depth.max(self.packets.len());
        if reordered {
            AudioJitterPush::Reordered { seq_ext }
        } else {
            AudioJitterPush::Inserted { seq_ext }
        }
    }

    fn packet_due(&self, ts_ext: u64) -> Instant {
        let Some(anchor) = self.anchor else {
            return self.next_due;
        };
        let offset_ms = self.ts_to_ms(ts_ext as i64 - anchor.ts_ext as i64).max(0) as u64;
        anchor.wall + Duration::from_millis(offset_ms + self.target_ms as u64)
    }

    fn observe_arrival(&mut self, ts_ext: u64, now: Instant) {
        let Some(anchor) = self.anchor else {
            return;
        };
        let elapsed_ms = now.saturating_duration_since(anchor.wall).as_millis() as i64;
        let media_ms = self.ts_to_ms(ts_ext as i64 - anchor.ts_ext as i64);
        let transit = elapsed_ms - media_ms;
        if let Some(prev) = self.last_transit {
            let d = (transit - prev).unsigned_abs() as f64;
            self.jitter += (d - self.jitter) / 16.0;
            let desired = ((2.0 * self.jitter).ceil() as u32 + 20)
                .clamp(self.config.min_target_ms, self.config.max_target_ms);
            if desired > self.target_ms {
                self.target_ms = desired;
            } else if desired < self.target_ms
                && now.saturating_duration_since(self.last_target_step) >= Duration::from_secs(2)
            {
                self.last_target_step = now;
                self.target_ms = self
                    .target_ms
                    .saturating_sub(5)
                    .max(self.config.min_target_ms);
            }
        }
        self.last_transit = Some(transit);
    }

    fn trim_capacity(&mut self) {
        while self.packets.len() > self.config.max_packets
            || self.buffered_bytes() > self.config.max_buffered_bytes
        {
            let Some((&oldest, _)) = self.packets.iter().next() else {
                break;
            };
            self.packets.remove(&oldest);
            self.stats.flushed += 1;
            if let Some((&kept, _)) = self.packets.iter().next() {
                self.next_seq = self.next_seq.max(kept);
            }
        }
    }
}

/// Decode one inbound audio action into PCM at the output sample rate.
///
/// An empty `payload` requests packet-loss concealment sized to exactly
/// `conceal_samples`: libopus fills the whole `frame_size` it is given, and
/// PLC/FEC `frame_size` must be exactly the missing duration for the decoder
/// state to stay optimal for the next packet. A non-empty `payload` decodes
/// normally and keeps the packet's real sample count. No in-band FEC decode
/// is attempted: peer FEC is never negotiated in this tree, and FEC-decoding
/// a packet that carries no redundancy corrupts the follow-up normal decode
/// of that same packet on this decoder state.
pub fn decode_audio_frame(
    decoder: &mut Decoder,
    payload: &[u8],
    conceal_samples: usize,
) -> Result<Vec<f32>, opus::Error> {
    if payload.is_empty() {
        let mut pcm = vec![0f32; conceal_samples.max(1)];
        let n = decoder.decode_float(payload, &mut pcm, false)?;
        pcm.truncate(n);
        Ok(pcm)
    } else {
        let mut pcm = vec![0f32; MAX_DECODE_SAMPLES];
        let n = decoder.decode_float(payload, &mut pcm, false)?;
        pcm.truncate(n);
        Ok(pcm)
    }
}

/// Continuous linear resampler and multi-channel downmixer for microphone capture.
pub struct CaptureResampler {
    in_rate: u32,
    out_rate: u32,
    in_channels: usize,
    frac_pos: f64,
    prev_sample: f32,
    has_prev: bool,
}

impl CaptureResampler {
    /// Construct a capture resampler converting `in_rate`/`in_channels` to mono `out_rate`.
    pub fn new(in_rate: u32, out_rate: u32, in_channels: usize) -> Self {
        Self {
            in_rate: in_rate.max(1),
            out_rate: out_rate.max(1),
            in_channels: in_channels.max(1),
            frac_pos: 0.0,
            prev_sample: 0.0,
            has_prev: false,
        }
    }

    /// Downmix interleaved input frames and append resampled mono frames to `out`.
    pub fn process(&mut self, interleaved: &[f32], out: &mut Vec<f32>) {
        let total_frames = interleaved.len() / self.in_channels;
        if total_frames == 0 {
            return;
        }
        let mono = |idx: usize| -> f32 {
            let base = idx * self.in_channels;
            let mut sum = 0.0_f32;
            for ch in 0..self.in_channels {
                sum += interleaved[base + ch];
            }
            sum / self.in_channels as f32
        };
        if !self.has_prev {
            self.prev_sample = mono(0);
            self.has_prev = true;
            self.frac_pos = 0.0;
        }
        let step = self.in_rate as f64 / self.out_rate as f64;
        let total_f = total_frames as f64;
        let mut pos = self.frac_pos;
        while pos < total_f {
            let i0 = pos.floor() as usize;
            let t = (pos - i0 as f64) as f32;
            let s0 = if i0 == 0 { self.prev_sample } else { mono(i0 - 1) };
            let s1 = mono(i0);
            out.push(s0 + (s1 - s0) * t);
            pos += step;
        }
        self.prev_sample = mono(total_frames - 1);
        self.frac_pos = pos - total_f;
    }
}

/// Continuous linear resampler and channel expander for speaker playback.
pub struct PlaybackResampler {
    in_rate: u32,
    out_rate: u32,
    out_channels: usize,
    frac_pos: f64,
    cur_sample: f32,
}

impl PlaybackResampler {
    /// Construct a playback resampler converting mono `in_rate` to `out_rate`/`out_channels`.
    pub fn new(in_rate: u32, out_rate: u32, out_channels: usize) -> Self {
        Self {
            in_rate: in_rate.max(1),
            out_rate: out_rate.max(1),
            out_channels: out_channels.max(1),
            frac_pos: 1.0,
            cur_sample: 0.0,
        }
    }

    /// Fill `out_interleaved` with linearly resampled audio from `queue` (zeroing on underrun).
    pub fn fill_output(&mut self, queue: &mut BoundedAudioBuffer, out_interleaved: &mut [f32]) {
        let out_frames = out_interleaved.len() / self.out_channels;
        let step = self.in_rate as f64 / self.out_rate as f64;
        for i in 0..out_frames {
            let mut underrun = false;
            while self.frac_pos >= 1.0 {
                if let Some(s) = queue.pop_front() {
                    self.cur_sample = s;
                    self.frac_pos -= 1.0;
                } else {
                    self.cur_sample = 0.0;
                    self.frac_pos = 1.0;
                    underrun = true;
                    break;
                }
            }
            let sample = if underrun {
                0.0
            } else {
                let next = queue.front().unwrap_or(self.cur_sample);
                let v = self.cur_sample + (next - self.cur_sample) * (self.frac_pos as f32);
                self.frac_pos += step;
                v
            };
            let base = i * self.out_channels;
            for ch in 0..self.out_channels {
                out_interleaved[base + ch] = sample;
            }
        }
        let written = out_frames * self.out_channels;
        if written < out_interleaved.len() {
            out_interleaved[written..].fill(0.0);
        }
    }
}

/// Return true if a raw relay datagram carries pre-start media RTP (audio or video) rather than RTCP/ZRTP control.
pub fn is_stale_media_datagram(raw_pkt: &[u8]) -> bool {
    let Some(inner) = unwrap_zalo_relay_rtp(raw_pkt) else {
        return false;
    };
    !matches!(inner.get(1), Some(b) if (200..=207).contains(b))
}

fn drain_stale_udp_packets(
    sock: Option<&tokio::net::UdpSocket>,
    expected_peer_addrs: &[SocketAddr],
) -> (usize, Vec<(String, Vec<u8>)>) {
    let Some(s) = sock else {
        return (0, Vec::new());
    };
    let mut buf = [0u8; 4000];
    let mut dropped = 0usize;
    let mut preserved: VecDeque<(String, Vec<u8>)> = VecDeque::with_capacity(32);
    for _ in 0..4096 {
        match s.try_recv_from(&mut buf) {
            Ok((n, peer)) => {
                if !relay_peer_matches(expected_peer_addrs, peer) {
                    continue;
                }
                let pkt = &buf[..n];
                if is_stale_media_datagram(pkt) {
                    dropped += 1;
                } else {
                    if preserved.len() >= 32 {
                        preserved.pop_front();
                    }
                    preserved.push_back((peer.to_string(), pkt.to_vec()));
                }
            }
            Err(_) => break,
        }
    }
    (dropped, preserved.into_iter().collect())
}

/// Inbox for datagrams received on the RTCP or RTP sockets by the ZRTP keepalive task in
/// `call.rs`, which is their permanent reader while it runs; it forwards everything that is not a
/// ZRTP init reply here so `run_media_loop` never loses inbound media to that task.
/// Entries keep their arrival instant so a restarted slot discards only a finished session's
/// leftovers, and carry the media slot that owns the socket they arrived on.
struct InboxEntry {
    at: std::time::Instant,
    /// Cell naming the media slot that owns the source socket; `None` when the producer
    /// cannot name it. A group leg learns its slot only after the successful dials are
    /// ranked, so the owner is resolved when the entry is drained, not when it arrives.
    owner: Option<Arc<AtomicU16>>,
    /// Source address the keepalive task read this datagram from; `None` when the
    /// producer cannot name it. The media loop re-checks tagged entries against its
    /// own expected relay peers before consuming them, so a datagram accepted by a
    /// wider intake set cannot enter a leg whose relay it does not belong to.
    peer: Option<SocketAddr>,
    pkt: Vec<u8>,
}

static RTCP_INBOX: Mutex<VecDeque<InboxEntry>> = Mutex::new(VecDeque::new());
const RTCP_INBOX_MAX: usize = 512;

/// Datagrams this old when a media loop starts are leftovers of a finished session and are
/// discarded; younger ones were queued during the restart window and are kept.
const RTCP_INBOX_STALE_AFTER: Duration = Duration::from_millis(200);

/// While a call runs, entries this old are stranded: their owner loop is gone (failed
/// candidate, aborted keepalive, retired extra leg) or stalled far past media usefulness.
/// Cutting them periodically keeps them from crowding live media out of the bounded inbox.
const RTCP_INBOX_LIVE_STALE_AFTER: Duration = Duration::from_secs(2);

/// How often a running media loop applies the live stale cut.
const RTCP_INBOX_CUT_INTERVAL: Duration = Duration::from_secs(1);

/// Queue a raw (still relay-framed) datagram read from the RTCP or RTP socket. Bounded; oldest is dropped.
pub fn push_rtcp_inbox(pkt: &[u8]) {
    push_rtcp_inbox_entry(None, None, pkt);
}

/// Queue a datagram read from `slot`'s sockets. Prefer this over [`push_rtcp_inbox`] so group
/// legs never drain each other's media.
pub fn push_rtcp_inbox_for_slot(slot: u16, pkt: &[u8]) {
    push_rtcp_inbox_entry(Some(Arc::new(AtomicU16::new(slot))), None, pkt);
}

/// Queue a datagram read from a socket whose media slot is assigned later. The entry is
/// routed by the cell's value at drain time, so a leg promoted to another slot (or ranked
/// after a failed earlier dial) still reaches its own media loop.
pub fn push_rtcp_inbox_for_slot_cell(cell: &Arc<AtomicU16>, pkt: &[u8]) {
    push_rtcp_inbox_entry(Some(cell.clone()), None, pkt);
}

/// Queue a datagram read from `peer`, tagged with its source address so the media
/// loop can re-check it against the relay peers that leg expects.
pub fn push_rtcp_inbox_peer(peer: SocketAddr, pkt: &[u8]) {
    push_rtcp_inbox_entry(None, Some(peer), pkt);
}

/// Queue a datagram read from `peer` on a socket whose media slot is assigned
/// later, tagged with both the slot cell and the source address.
pub fn push_rtcp_inbox_for_slot_cell_peer(
    cell: &Arc<AtomicU16>,
    peer: SocketAddr,
    pkt: &[u8],
) {
    push_rtcp_inbox_entry(Some(cell.clone()), Some(peer), pkt);
}

fn push_rtcp_inbox_entry(owner: Option<Arc<AtomicU16>>, peer: Option<SocketAddr>, pkt: &[u8]) {
    if let Ok(mut q) = RTCP_INBOX.lock() {
        if q.len() >= RTCP_INBOX_MAX {
            q.pop_front();
        }
        q.push_back(InboxEntry {
            at: std::time::Instant::now(),
            owner,
            peer,
            pkt: pkt.to_vec(),
        });
    }
}

/// Relay token carried by a 5-byte relay media header (`0x03`/`0x05`/`0x0D`/`0x0F` + `token: u32 LE`).
/// One-byte media headers (`0x04`/`0x07`/`0x0E`), control packets and raw RTP carry none.
fn relay_header_token(pkt: &[u8]) -> Option<u32> {
    if pkt.len() < 5 {
        return None;
    }
    match pkt[0] {
        0x03 | 0x05 | 0x0D | 0x0F => Some(u32::from_le_bytes([pkt[1], pkt[2], pkt[3], pkt[4]])),
        _ => None,
    }
}

/// What the media loop learns from the relay token of one inbound datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RelayTokenAction {
    /// No relay token on the wire, or it matches ours.
    Keep,
    /// We have no token yet: only log the observed one. The inbound header may carry
    /// the peer's token, so it is never adopted as ours.
    Observe(u32),
    /// The inbound token differs from ours: log it once, keep the packet.
    Mismatch(u32),
}

/// Decide the relay-token action for one inbound datagram. A zero own token means the
/// ZRTP registration reply had not arrived when media started; a mismatch is never a
/// reason to drop a packet.
fn relay_token_decision(own: u32, inbound: Option<u32>) -> RelayTokenAction {
    match inbound {
        Some(token) if own == 0 => RelayTokenAction::Observe(token),
        Some(token) if token != own => RelayTokenAction::Mismatch(token),
        _ => RelayTokenAction::Keep,
    }
}

/// Whether `peer` is one of the expected relay socket addresses for this leg.
///
/// Every relay socket in this client is unconnected (`send_to`/`recv_from`
/// only, never `connect`), so the kernel performs no source filtering and
/// this check is the only barrier against forged UDP datagrams.
pub fn relay_peer_matches(expected: &[SocketAddr], peer: SocketAddr) -> bool {
    expected.contains(&peer)
}

/// Resolve the `"ip:port"` relay strings of one leg to the deduplicated set
/// of socket addresses a legitimate datagram for this leg may come from.
pub fn resolve_relay_peer_addrs(rtp_addr: &str, rtcp_addr: &str) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = Vec::new();
    for addr in [rtp_addr, rtcp_addr] {
        if addr.is_empty() {
            continue;
        }
        if let Ok(iter) = addr.to_socket_addrs() {
            for resolved in iter {
                if !out.contains(&resolved) {
                    out.push(resolved);
                }
            }
        }
    }
    out
}

/// Maximum number of partner ids tracked from relay room updates per leg.
///
/// The bound mirrors `SLOT_GENERATIONS_MAX` and `PEER_BRIDGE_MAX_SLOTS`
/// (64): a participant past that bound owns no media slot or audio bridge
/// queue, so tracking it further can only grow the subscribe list.
pub const ROOM_PARTNERS_MAX: usize = 64;

/// Parse the trailing `u32 LE` partner ids of a `CMD_ZAVI_ROOM_UPDATED`
/// datagram (`cmd == 0x0032`, result code at `21..25`).
///
/// The framing carries no declared partner count: the payload after the
/// 25-byte header is only a sequence of 4-byte ids, so a trailing partial
/// word is ignored and the caller bounds the result with
/// [`admit_room_partner`]. Returns `None` for any datagram that is not a
/// successful room update.
pub fn parse_room_update_partners(pkt: &[u8]) -> Option<Vec<u32>> {
    if pkt.len() < 29
        || !matches!(pkt[0], 0x01 | 0x02)
        || !matches!(pkt[1], 0x00 | 0x7E)
        || u16::from_le_bytes([pkt[18], pkt[19]]) != 0x0032
    {
        return None;
    }
    let res_code = i32::from_le_bytes([pkt[21], pkt[22], pkt[23], pkt[24]]);
    if res_code != 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut idx = 25usize;
    while idx + 4 <= pkt.len() {
        out.push(u32::from_le_bytes([
            pkt[idx],
            pkt[idx + 1],
            pkt[idx + 2],
            pkt[idx + 3],
        ]));
        idx += 4;
    }
    Some(out)
}

/// Admit one partner id to the tracked room list, enforcing the zero/self,
/// duplicate and [`ROOM_PARTNERS_MAX`] bounds. Returns `true` when admitted.
pub fn admit_room_partner(partners: &mut Vec<u32>, uid: u32, from_uid_u32: u32) -> bool {
    if uid == 0
        || uid == from_uid_u32
        || partners.contains(&uid)
        || partners.len() >= ROOM_PARTNERS_MAX
    {
        return false;
    }
    partners.push(uid);
    true
}

/// Whether an RTCP Sender Report may set the video SSRC used for reports.
///
/// Once a video SSRC is established, a later report from the relay must not
/// rewrite it; the first report wins until real video RTP replaces it.
pub fn should_adopt_sr_video_ssrc(current_video_ssrc: u32, candidate: u32) -> bool {
    current_video_ssrc == 0 && candidate != 0
}

/// Minimum interval between network-triggered keyframe restarts.
///
/// The bound is the encoder minimum GOP: `build_camera_ffmpeg_output_args`
/// emits `fps=24` with `keyint=24:min-keyint=12`, so periodic IDRs land
/// every second and never closer than 500 ms; the outbound PLI throttle in
/// the media loop uses the same 500 ms cadence.
pub const KEYFRAME_RESTART_MIN_INTERVAL: Duration = Duration::from_millis(500);

/// Whether a keyframe restart may fire at `now` given the last granted one.
pub fn keyframe_restart_allowed(last_request: Option<Instant>, now: Instant) -> bool {
    match last_request {
        None => true,
        Some(last) => now.saturating_duration_since(last) >= KEYFRAME_RESTART_MIN_INTERVAL,
    }
}

/// Request a keyframe restart unless the previous grant is still inside
/// [`KEYFRAME_RESTART_MIN_INTERVAL`]. Suppressed requests do not move the
/// window. Returns `true` when the request was granted.
pub fn request_keyframe_restart(
    want_keyframe: &AtomicBool,
    last_request: &mut Option<Instant>,
    now: Instant,
) -> bool {
    if !keyframe_restart_allowed(*last_request, now) {
        return false;
    }
    *last_request = Some(now);
    want_keyframe.store(true, Ordering::Relaxed);
    true
}

/// Drop inbox leftovers older than `max_age` so a restarted slot does not replay a finished
/// session's audio; packets queued during the restart window survive.
fn discard_rtcp_inbox_older_than(max_age: Duration) {
    if let Ok(mut q) = RTCP_INBOX.lock() {
        q.retain(|entry| entry.at.elapsed() <= max_age);
    }
}

/// Take the queued datagrams owned by `slot`.
///
/// Untagged entries stay with slot 0, the primary leg, which was the only consumer before
/// slots existed; producers that know their leg call [`push_rtcp_inbox_for_slot`].
/// Cross-slot ownership is best effort for one iteration after a restart: an entry queued just
/// before the restart may still be claimed by the restarted slot. The 200 ms age cut is a
/// heuristic, not a session boundary.
///
/// The sentinel is not a slot: while a renumber is in flight a paused loop must not drain
/// entries that will belong to whoever the cells name once it completes.
#[cfg(test)]
fn drain_rtcp_inbox(slot: u16) -> Vec<Vec<u8>> {
    drain_rtcp_inbox_inner(slot, None)
}

/// Take the queued datagrams owned by `slot` whose tagged source is one of
/// `expected` relay peers. Entries owned by this slot but tagged with a source
/// outside `expected` are dropped instead of consumed, mirroring the peer
/// check the loop applies to datagrams it reads from its own sockets;
/// untagged entries keep the legacy behaviour and are consumed.
fn drain_rtcp_inbox_for_peers(slot: u16, expected: &[SocketAddr]) -> Vec<Vec<u8>> {
    drain_rtcp_inbox_inner(slot, Some(expected))
}

/// Shared drain behind [`drain_rtcp_inbox`] and [`drain_rtcp_inbox_for_peers`];
/// `expected` of `None` disables the source re-check.
fn drain_rtcp_inbox_inner(slot: u16, expected: Option<&[SocketAddr]>) -> Vec<Vec<u8>> {
    let Ok(mut q) = RTCP_INBOX.lock() else {
        return Vec::new();
    };
    if slot == u16::MAX {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut kept = VecDeque::with_capacity(q.len());
    while let Some(entry) = q.pop_front() {
        let owned = entry
            .owner
            .as_ref()
            .map_or(slot == 0, |owner| owner.load(Ordering::Relaxed) == slot);
        if !owned {
            kept.push_back(entry);
        } else if let (Some(expected), Some(peer)) = (expected, entry.peer) {
            if relay_peer_matches(expected, peer) {
                out.push(entry.pkt);
            }
        } else {
            out.push(entry.pkt);
        }
    }
    *q = kept;
    out
}

/// Cross-leg audio conference bridge for multi-member group calls, one queue per media
/// slot. Decoded PCM from slot `s` is pushed into every other slot's queue and mixed into
/// each slot's outbound Opus stream so all group call participants hear one another.
///
/// Grown on demand: group calls can hold more legs than the old fixed four-slot array
/// assumed (`GROUP_CALL_MAX_USERS_FALLBACK` is only the pre-server cap), and a slot past
/// its end used to lose conference audio silently.
static PEER_AUDIO_BRIDGE: Mutex<Vec<Mutex<VecDeque<f32>>>> = Mutex::new(Vec::new());
/// Same bound as `SLOT_GENERATIONS_MAX`: a slot id beyond it is not a real leg.
const PEER_BRIDGE_MAX_SLOTS: usize = 64;
const PEER_BRIDGE_MAX_SAMPLES: usize = FRAME_SAMPLES * 8;

/// Lock the bridge and make sure slot `idx` has a queue, returning the guard.
fn peer_bridge_with_slot<T>(
    idx: usize,
    f: impl FnOnce(&Mutex<VecDeque<f32>>) -> T,
) -> Option<T> {
    if idx >= PEER_BRIDGE_MAX_SLOTS {
        return None;
    }
    let mut bridge = PEER_AUDIO_BRIDGE.lock().ok()?;
    while bridge.len() <= idx {
        bridge.push(Mutex::new(VecDeque::new()));
    }
    bridge.get(idx).map(f)
}

fn push_peer_bridge_audio(from_slot: u16, pcm: &[f32]) {
    let idx = from_slot as usize;
    if idx >= PEER_BRIDGE_MAX_SLOTS {
        return;
    }
    let Ok(mut bridge) = PEER_AUDIO_BRIDGE.lock() else {
        return;
    };
    while bridge.len() <= idx {
        bridge.push(Mutex::new(VecDeque::new()));
    }
    for (other, q_mtx) in bridge.iter().enumerate() {
        if other == idx {
            continue;
        }
        if let Ok(mut q) = q_mtx.lock() {
            let q_len = q.len();
            if q_len + pcm.len() > PEER_BRIDGE_MAX_SAMPLES {
                let drop_n = ((q_len + pcm.len()) - PEER_BRIDGE_MAX_SAMPLES).min(q_len);
                q.drain(..drop_n);
            }
            q.extend(pcm.iter().copied());
        }
    }
}

#[cfg(test)]
fn mix_peer_bridge_audio(for_slot: u16, frame: &mut [f32]) {
    let _ = peer_bridge_with_slot(for_slot as usize, |q_mtx| {
        if let Ok(mut q) = q_mtx.lock() {
            if q.len() >= frame.len() {
                for s in frame.iter_mut() {
                    if let Some(p) = q.pop_front() {
                        *s = (*s + p).clamp(-1.0, 1.0);
                    }
                }
            }
        }
    });
}

/// Whether sibling bridge PCM may be mixed into this leg's uplink.
///
/// A muted mic is a privacy gate: other participants' audio relayed under
/// this leg's SSRC must not reach the uplink while muted, whatever the mic
/// gain. The gain deliberately does not gate the bridge: it scales only the
/// leg's own captured frame (the loop applies it after the APM, never to
/// `bridge_frame`), so a gain near zero with the mic unmuted keeps relaying
/// conference audio exactly as before.
fn bridge_mix_allowed(muted: bool, _gain: f32, slot_assigned: bool, has_bridge: bool) -> bool {
    slot_assigned && has_bridge && !muted
}

/// Pop one bridge frame from sibling slots into `out`; false when not enough is queued.
fn take_peer_bridge_audio(for_slot: u16, out: &mut [f32]) -> bool {
    peer_bridge_with_slot(for_slot as usize, |q_mtx| {
        if let Ok(mut q) = q_mtx.lock() {
            if q.len() >= out.len() {
                for slot in out.iter_mut() {
                    *slot = q.pop_front().unwrap_or(0.0);
                }
                return true;
            }
        }
        false
    })
    .unwrap_or(false)
}

/// Drop a slot's queued bridge PCM so a restarted call never mixes a finished call's audio.
fn clear_peer_bridge_audio(slot: u16) {
    let _ = peer_bridge_with_slot(slot as usize, |q_mtx| {
        if let Ok(mut q) = q_mtx.lock() {
            q.clear();
        }
    });
}

const NS_FFT_SIZE: usize = 512;
const NS_HOP: usize = NS_FFT_SIZE / 2;
const NS_GAIN_FLOOR: f32 = 0.10;

#[derive(Clone, Copy, Default)]
struct NsComplex {
    re: f32,
    im: f32,
}

fn ns_fft(buf: &mut [NsComplex], inverse: bool) {
    let n = buf.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            buf.swap(i, j);
        }
    }
    let sign = if inverse { 1.0f64 } else { -1.0f64 };
    let mut len = 2usize;
    while len <= n {
        let ang = sign * std::f64::consts::TAU / len as f64;
        let (wr, wi) = (ang.cos() as f32, ang.sin() as f32);
        let mut i = 0;
        while i < n {
            let (mut cr, mut ci) = (1.0f32, 0.0f32);
            for k in 0..len / 2 {
                let a = buf[i + k];
                let b = buf[i + k + len / 2];
                let tr = b.re * cr - b.im * ci;
                let ti = b.re * ci + b.im * cr;
                buf[i + k] = NsComplex {
                    re: a.re + tr,
                    im: a.im + ti,
                };
                buf[i + k + len / 2] = NsComplex {
                    re: a.re - tr,
                    im: a.im - ti,
                };
                let next_cr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = next_cr;
            }
            i += len;
        }
        len <<= 1;
    }
    if inverse {
        for c in buf.iter_mut() {
            c.re /= n as f32;
            c.im /= n as f32;
        }
    }
}

/// RNNoise-style spectral noise suppressor for the capture path: per-bin minimum-tracked
/// noise floor plus an oversubtracted Wiener gain, 50% overlap-add on 512-point FFT hops.
pub struct NoiseSuppressor {
    window: Vec<f32>,
    input_queue: VecDeque<f32>,
    output_queue: VecDeque<f32>,
    smooth_power: Vec<f32>,
    noise_psd: Vec<f32>,
    gains: Vec<f32>,
    overlap: Vec<f32>,
    primed: bool,
}

impl Default for NoiseSuppressor {
    fn default() -> Self {
        Self::new()
    }
}

impl NoiseSuppressor {
    pub fn new() -> Self {
        let window = (0..NS_FFT_SIZE)
            .map(|i| {
                let hann = 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / NS_FFT_SIZE as f32).cos();
                hann.max(0.0).sqrt()
            })
            .collect();
        Self {
            window,
            input_queue: VecDeque::with_capacity(NS_FFT_SIZE * 2),
            output_queue: VecDeque::with_capacity(NS_FFT_SIZE * 2),
            smooth_power: vec![0.0; NS_FFT_SIZE / 2 + 1],
            noise_psd: vec![0.0; NS_FFT_SIZE / 2 + 1],
            gains: vec![1.0; NS_FFT_SIZE / 2 + 1],
            overlap: vec![0.0; NS_HOP],
            primed: false,
        }
    }

    /// Suppress background noise in `samples` in place (16 kHz mono, any length).
    pub fn process(&mut self, samples: &mut [f32]) {
        for s in samples.iter() {
            self.input_queue.push_back(*s);
        }
        let mut buf = vec![NsComplex::default(); NS_FFT_SIZE];
        while self.input_queue.len() >= NS_HOP {
            for (i, slot) in buf.iter_mut().enumerate() {
                let x = self.input_queue.get(i).copied().unwrap_or(0.0);
                *slot = NsComplex {
                    re: x * self.window[i],
                    im: 0.0,
                };
            }
            ns_fft(&mut buf, false);
            for (k, slot) in buf.iter().take(NS_FFT_SIZE / 2 + 1).enumerate() {
                let power = slot.re * slot.re + slot.im * slot.im;
                if !self.primed {
                    self.smooth_power[k] = power;
                    self.noise_psd[k] = power;
                } else {
                    self.smooth_power[k] = 0.8 * self.smooth_power[k] + 0.2 * power;
                    if self.smooth_power[k] < self.noise_psd[k] {
                        self.noise_psd[k] = self.smooth_power[k];
                    } else {
                        self.noise_psd[k] = (self.noise_psd[k] * 1.0002).min(self.smooth_power[k]);
                    }
                }
                let snr = power / (self.noise_psd[k] + 1e-20);
                let target = (1.0 - 1.8 / snr.max(1.0)).clamp(NS_GAIN_FLOOR, 1.0);
                self.gains[k] = 0.5 * self.gains[k] + 0.5 * target;
            }
            self.primed = true;
            for (k, slot) in buf.iter_mut().enumerate() {
                let mirror = if k <= NS_FFT_SIZE / 2 {
                    k
                } else {
                    NS_FFT_SIZE - k
                };
                slot.re *= self.gains[mirror];
                slot.im *= self.gains[mirror];
            }
            ns_fft(&mut buf, true);
            for i in 0..NS_HOP {
                self.output_queue
                    .push_back(self.overlap[i] + buf[i].re * self.window[i]);
                self.overlap[i] = buf[NS_HOP + i].re * self.window[NS_HOP + i];
            }
            for _ in 0..NS_HOP {
                self.input_queue.pop_front();
            }
        }
        for s in samples.iter_mut() {
            *s = self.output_queue.pop_front().unwrap_or(0.0);
        }
    }
}

/// Samples per 10 ms audio-processing frame at [`SAMPLE_RATE`].
const APM_FRAME_SAMPLES: usize = SAMPLE_RATE as usize / 100;
/// Render-reference backlog kept for the echo canceller (8 x 10 ms).
const APM_RENDER_CAP_FRAMES: usize = 8;

/// Which APM stages a [`CallApm`] instance runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ApmOptions {
    aec: bool,
    ns: bool,
    agc: bool,
}

impl ApmOptions {
    fn from_toggles() -> Self {
        Self {
            aec: call_aec_enabled(),
            ns: noise_suppression_enabled(),
            agc: call_agc_enabled(),
        }
    }

    fn config(self) -> sonora::Config {
        sonora::Config {
            echo_canceller: self.aec.then(sonora::config::EchoCanceller::default),
            noise_suppression: self
                .ns
                .then(sonora::config::NoiseSuppression::default),
            high_pass_filter: Some(sonora::config::HighPassFilter::default()),
            gain_controller2: self.agc.then(|| sonora::config::GainController2 {
                adaptive_digital: Some(sonora::config::AdaptiveDigital::default()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
}

/// Bounded far-end render reference feeding the APM echo canceller.
#[derive(Debug)]
struct ApmRenderQueue {
    samples: VecDeque<f32>,
    cap_samples: usize,
}

impl ApmRenderQueue {
    fn new(cap_frames: usize) -> Self {
        let cap_samples = cap_frames.max(1) * APM_FRAME_SAMPLES;
        Self {
            samples: VecDeque::with_capacity(cap_samples),
            cap_samples,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.samples.len()
    }

    /// Append PCM, keeping at most the newest `cap_samples` samples.
    fn push_samples(&mut self, pcm: &[f32]) {
        let keep = pcm.len().min(self.cap_samples);
        self.samples
            .extend(pcm[pcm.len() - keep..].iter().copied());
        let overflow = self.samples.len().saturating_sub(self.cap_samples);
        self.samples.drain(..overflow);
    }

    /// Drop the oldest `samples` samples.
    fn trim(&mut self, samples: usize) {
        let drop_n = samples.min(self.samples.len());
        self.samples.drain(..drop_n);
    }

    /// Fill `out` with queued samples, zero-padding an underrun.
    fn pop_into(&mut self, out: &mut [f32]) {
        for slot in out.iter_mut() {
            *slot = self.samples.pop_front().unwrap_or(0.0);
        }
    }
}

/// WebRTC-style audio processing (AEC3, NS, AGC2, HPF) for one call media slot.
pub struct CallApm {
    apm: sonora::AudioProcessing,
    render: ApmRenderQueue,
    bridge_render: ApmRenderQueue,
    fixed: Option<ApmOptions>,
    applied_generation: u64,
    applied_configs: u64,
}

impl Default for CallApm {
    fn default() -> Self {
        Self::new()
    }
}

impl CallApm {
    /// Build an APM driven by the live call-setting toggles.
    pub fn new() -> Self {
        Self::build(None)
    }

    #[cfg(test)]
    fn with_options(options: ApmOptions) -> Self {
        Self::build(Some(options))
    }

    fn build(fixed: Option<ApmOptions>) -> Self {
        let options = fixed.unwrap_or_else(ApmOptions::from_toggles);
        let apm = sonora::AudioProcessing::builder()
            .config(options.config())
            .capture_config(sonora::StreamConfig::new(SAMPLE_RATE, 1))
            .render_config(sonora::StreamConfig::new(SAMPLE_RATE, 1))
            .build();
        Self {
            apm,
            render: ApmRenderQueue::new(APM_RENDER_CAP_FRAMES),
            bridge_render: ApmRenderQueue::new(APM_RENDER_CAP_FRAMES),
            fixed,
            applied_generation: apm_config_generation(),
            applied_configs: 1,
        }
    }

    /// Hint the echo canceller about the render-to-capture delay.
    fn set_stream_delay_ms(&mut self, delay_ms: i32) {
        if let Err(e) = self.apm.set_stream_delay_ms(delay_ms.clamp(0, 500)) {
            crate::voip_log::line("CALL", format!("APM stream delay rejected: {e}"));
        }
    }

    /// Queue decoded far-end PCM as the echo-canceller render reference.
    pub fn push_render(&mut self, pcm: &[f32]) {
        self.render.push_samples(pcm);
    }

    /// Queue sibling-leg PCM played on the local speaker as a second render reference.
    ///
    /// Bridge playback reaches the microphone through the sibling slot's own
    /// speaker stream, so it is part of the local acoustic echo alongside this
    /// slot's inbound audio. Keeping the sources on separate queues lets each
    /// advance at its own production rate while the APM consumes the summed
    /// references, instead of serializing both sources into one queue whose
    /// combined push rate exceeds the capture consumption rate.
    pub fn push_bridge_render(&mut self, pcm: &[f32]) {
        self.bridge_render.push_samples(pcm);
    }

    /// Queue decoded far-end PCM after trimming samples dropped from playback.
    ///
    /// The trim runs before the append so a playback drop larger than the
    /// queued render backlog drains only the oldest queued segments and can
    /// never discard the newest segment, which playback still holds.
    pub(crate) fn push_render_trimmed(&mut self, dropped: usize, pcm: &[f32]) {
        self.trim_render(dropped);
        self.push_render(pcm);
    }

    /// Keep the render reference aligned when playback backlog is trimmed.
    fn trim_render(&mut self, samples: usize) {
        self.render.trim(samples);
    }

    /// Pop one summed render chunk from the inbound and bridge queues.
    ///
    /// Each queue advances by the same number of samples, pairing the oldest
    /// queued segment of each source, and an empty source contributes the
    /// zero padding of its underrun pop. The sum is clamped the same way the
    /// post-APM bridge mix clamps the uplink sum.
    fn pop_render_into(&mut self, out: &mut [f32]) {
        debug_assert_eq!(out.len(), APM_FRAME_SAMPLES);
        let mut inbound = [0.0f32; APM_FRAME_SAMPLES];
        self.render.pop_into(&mut inbound);
        let mut bridge = [0.0f32; APM_FRAME_SAMPLES];
        self.bridge_render.pop_into(&mut bridge);
        for (slot, (a, b)) in out.iter_mut().zip(inbound.iter().zip(bridge.iter())) {
            *slot = (*a + *b).clamp(-1.0, 1.0);
        }
    }

    /// Process one capture frame in place, as consecutive 10 ms APM frames.
    pub fn process_frame(&mut self, frame: &mut [f32]) {
        self.apply_pending_config();
        for chunk in frame.chunks_mut(APM_FRAME_SAMPLES) {
            self.process_chunk(chunk);
        }
    }

    fn process_chunk(&mut self, chunk: &mut [f32]) {
        let mut render = [0.0f32; APM_FRAME_SAMPLES];
        self.pop_render_into(&mut render);
        let mut render_out = [0.0f32; APM_FRAME_SAMPLES];
        {
            let src: &[&[f32]] = &[&render];
            let dst: &mut [&mut [f32]] = &mut [&mut render_out];
            if let Err(e) = self.apm.process_render_f32(src, dst) {
                crate::voip_log::line("CALL", format!("APM render error: {e}"));
            }
        }
        let n = chunk.len().min(APM_FRAME_SAMPLES);
        let mut capture = [0.0f32; APM_FRAME_SAMPLES];
        capture[..n].copy_from_slice(&chunk[..n]);
        let mut processed = [0.0f32; APM_FRAME_SAMPLES];
        {
            let src: &[&[f32]] = &[&capture];
            let dst: &mut [&mut [f32]] = &mut [&mut processed];
            match self.apm.process_capture_f32(src, dst) {
                Ok(()) => chunk.copy_from_slice(&processed[..n]),
                Err(e) => {
                    crate::voip_log::line("CALL", format!("APM capture error: {e}"));
                }
            }
        }
    }

    fn apply_pending_config(&mut self) {
        if self.fixed.is_some() {
            return;
        }
        let generation = apm_config_generation();
        if generation != self.applied_generation {
            self.apm.apply_config(ApmOptions::from_toggles().config());
            self.applied_generation = generation;
            self.applied_configs = self.applied_configs.saturating_add(1);
            crate::voip_log::line(
                "CALL",
                format!(
                    "APM config applied gen={generation} total={}",
                    self.applied_configs
                ),
            );
        }
    }
}

/// One RTCP interval of sender-side link quality, in the units the adaptation ladder consumes.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SenderQualitySample {
    pub loss_fraction: f32,
    pub jitter_ms: f32,
    pub remb_bps: Option<u32>,
}

/// Effective sender parameters chosen by the adaptation ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SenderProfile {
    pub level: u8,
    pub opus_bps: u32,
    pub video_fps: u32,
    pub video_bps: u32,
    pub video_tx: bool,
}

/// The three Opus rates the ladder steps through: 24k -> 16k -> 8k.
pub const ADAPT_OPUS_STEPS_BPS: [u32; 3] = [24_000, 16_000, 8_000];

impl SenderProfile {
    /// Profile for ladder level 0 (full quality) through 3 (video TX stopped, audio keeps flowing).
    pub fn for_level(level: u8) -> Self {
        match level.min(3) {
            0 => Self {
                level: 0,
                opus_bps: ADAPT_OPUS_STEPS_BPS[0],
                video_fps: 24,
                video_bps: 750_000,
                video_tx: true,
            },
            1 => Self {
                level: 1,
                opus_bps: ADAPT_OPUS_STEPS_BPS[1],
                video_fps: 18,
                video_bps: 500_000,
                video_tx: true,
            },
            2 => Self {
                level: 2,
                opus_bps: ADAPT_OPUS_STEPS_BPS[2],
                video_fps: 12,
                video_bps: 300_000,
                video_tx: true,
            },
            _ => Self {
                level: 3,
                opus_bps: ADAPT_OPUS_STEPS_BPS[2],
                video_fps: 12,
                video_bps: 300_000,
                video_tx: false,
            },
        }
    }
}

const ADAPT_DOWN_LOSS: f32 = 0.08;
const ADAPT_DOWN_JITTER_MS: f32 = 80.0;
const ADAPT_DOWN_HOLD: Duration = Duration::from_secs(2);
const ADAPT_VIDEO_CUT_LOSS: f32 = 0.40;
const ADAPT_VIDEO_CUT_HOLD: Duration = Duration::from_secs(3);
const ADAPT_UP_LOSS: f32 = 0.02;
const ADAPT_UP_JITTER_MS: f32 = 30.0;
const ADAPT_UP_HOLD: Duration = Duration::from_secs(12);
const ADAPT_MIN_DWELL: Duration = Duration::from_secs(5);

/// Hysteretic sender adaptation ladder: sustained loss/jitter steps quality down,
/// sustained clean intervals step it back up one level at a time.
#[derive(Debug, Clone)]
pub struct SenderAdaptation {
    profile: SenderProfile,
    since_step: Duration,
    pressure_since: Option<Duration>,
    high_loss_since: Option<Duration>,
    clean_since: Option<Duration>,
}

impl Default for SenderAdaptation {
    fn default() -> Self {
        Self::new()
    }
}

impl SenderAdaptation {
    pub fn new() -> Self {
        Self {
            profile: SenderProfile::for_level(0),
            since_step: Duration::ZERO,
            pressure_since: None,
            high_loss_since: None,
            clean_since: None,
        }
    }

    /// Current sender profile (level 0 until a sustained-pressure sample steps it down).
    pub fn profile(&self) -> SenderProfile {
        self.profile
    }

    /// Feed one RTCP-interval sample taken at `now` (time since call start) and return the new profile.
    pub fn observe(&mut self, sample: &SenderQualitySample, now: Duration) -> SenderProfile {
        let loss = sample.loss_fraction.clamp(0.0, 1.0);
        let jitter = sample.jitter_ms.max(0.0);
        let low_remb = sample.remb_bps.map(|b| b < 200_000).unwrap_or(false);
        let comfortable_remb = sample.remb_bps.map(|b| b >= 400_000).unwrap_or(true);
        let pressured = loss >= ADAPT_DOWN_LOSS || jitter >= ADAPT_DOWN_JITTER_MS || low_remb;
        let high_loss = loss >= ADAPT_VIDEO_CUT_LOSS;
        if pressured {
            self.pressure_since.get_or_insert(now);
            self.clean_since = None;
        } else {
            self.pressure_since = None;
        }
        if high_loss {
            self.high_loss_since.get_or_insert(now);
        } else {
            self.high_loss_since = None;
        }
        let dwell_ok = now.saturating_sub(self.since_step) >= ADAPT_MIN_DWELL;
        if self.profile.level < 3 && dwell_ok {
            if let Some(hs) = self.high_loss_since {
                if now.saturating_sub(hs) >= ADAPT_VIDEO_CUT_HOLD {
                    self.step_to(3, now);
                    return self.profile;
                }
            }
        }
        if dwell_ok && self.profile.level < 3 {
            if let Some(ps) = self.pressure_since {
                if now.saturating_sub(ps) >= ADAPT_DOWN_HOLD {
                    self.step_to(self.profile.level + 1, now);
                    return self.profile;
                }
            }
        }
        if self.profile.level > 0
            && !pressured
            && loss < ADAPT_UP_LOSS
            && jitter < ADAPT_UP_JITTER_MS
            && comfortable_remb
        {
            let cs = *self.clean_since.get_or_insert(now);
            if now.saturating_sub(cs) >= ADAPT_UP_HOLD && dwell_ok {
                self.step_to(self.profile.level - 1, now);
            }
        }
        self.profile
    }

    fn step_to(&mut self, level: u8, now: Duration) {
        self.profile = SenderProfile::for_level(level);
        self.since_step = now;
        self.pressure_since = None;
        self.clean_since = None;
    }
}

/// True if a raw relay-framed datagram is RTCP (PT 200..=207) containing a PLI or FIR.

const VIDEO_PT: u8 = 97;

/// Zalo video wire format, observed in two live calls (`voip.log` 2026-10-30, peer -> us), NOT RFC 6184:
/// * Whole access unit as Annex-B (`00 00 00 01 <NAL>...`) in one RTP packet, marker = 1.
/// * Larger access units: `0x1C, flags, <chunk of the Annex-B AU>` with flags `0x80` = first, `0x40` = last,
///   `0x00` = middle (low 5 bits 0); marker only on the last fragment. The AU is split **evenly** into
///   `ceil(len / ~1200)` parts (captured: 2x1083, 3x1062 in one call, 853/853/851 in another; the largest
///   unfragmented payload was 1212 bytes).
/// * Payload type: `PT 98` was seen only on the fragments of the first keyframe (SPS/PPS/SEI/IDR); fragmented
///   P frames used `PT 97`. So "PT 98 = keyframe" is an inference from two samples; receive ignores the PT.
const VIDEO_PT_FRAG: u8 = 98;
const ZALO_FRAG_INDICATOR: u8 = 0x1C;

/// One inbound RTP payload class for a call leg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InboundCodec {
    /// Opus audio we can play.
    Audio,
    /// H.264 video we can feed to the decoder.
    H264,
    /// A codec this client cannot decode; the caller logs it once and drops it.
    Unsupported,
    /// Not announced for this call; dropped, and logged once per PT by the
    /// media loop when Opus was negotiated.
    Other,
}

/// Classify one inbound RTP payload type against the negotiated codec map.
///
/// `outer` is the relay header byte. With no peer codec list (`negotiated ==
/// false`) the legacy set 96/97/98 plus relay-marked video keeps working, but
/// H.265 payload types 121/122 are always unsupported: `libzrtc` maps them to
/// HEVC and the H.264 decoder must never see them. PT 112 stays accepted for
/// audio because the answer always advertises our Opus at 112, whichever
/// payload type the peer offered for its own inbound stream. Every retained
/// announced Opus payload type is accepted the same way, so a peer sending
/// on a non-preferred announced Opus PT is not dropped as `Other`.
fn classify_inbound_codec(codecs: &CallCodecs, pt: u8, outer: u8) -> InboundCodec {
    if pt == codecs.audio_pt
        || codecs
            .audio_pts
            .iter()
            .any(|(announced, _)| *announced == pt)
        || (pt == 112 && codecs.has_opus())
    {
        return if codecs.has_opus() {
            InboundCodec::Audio
        } else {
            InboundCodec::Unsupported
        };
    }
    if codecs.video_pts.contains(&pt) || (codecs.has_h264() && pt == VIDEO_PT_FRAG) {
        return InboundCodec::H264;
    }
    if codecs.unsupported_video_pts.contains(&pt) || matches!(pt, 121 | 122) {
        return InboundCodec::Unsupported;
    }
    if !codecs.negotiated && matches!(pt, 96 | 97 | 98) {
        return InboundCodec::H264;
    }
    if !codecs.negotiated && outer == 0x0E {
        return InboundCodec::H264;
    }
    InboundCodec::Other
}

/// SSRC a Picture Loss Indication should target: the SSRC feeding the primary
/// video queue once known, otherwise the last-seen video SSRC, otherwise the
/// last peer SSRC (legacy behavior). Zero means nothing to ask for a keyframe
/// yet. The primary SSRC wins even while it is silent: packets from another
/// publisher arriving later must not redirect the request away from the queue
/// that is actually waiting for an IDR.
fn pli_target_ssrc(primary_video_ssrc: u32, video_ssrc: u32, peer_ssrc: u32) -> u32 {
    if primary_video_ssrc != 0 {
        primary_video_ssrc
    } else if video_ssrc != 0 {
        video_ssrc
    } else {
        peer_ssrc
    }
}

/// SSRC a video RTCP report block and REMB may target: the primary video SSRC
/// once known, otherwise the last-seen video SSRC (a Sender Report hint before
/// any video RTP). Only a real inbound video SSRC: the PLI fallback to the peer
/// SSRC is deliberately not reused here, so an audio-only SSRC never receives a
/// video report.
fn video_report_target(primary_video_ssrc: u32, video_ssrc: u32) -> Option<u32> {
    let target = if primary_video_ssrc != 0 {
        primary_video_ssrc
    } else {
        video_ssrc
    };
    (target != 0).then_some(target)
}

/// SSRC an audio RTCP report block may target: the leg's primary audio SSRC,
/// the first audio SSRC seen on the leg, mirroring video primacy in the same
/// loop. `None` while no audio arrived, so an audio report is never named
/// after a video (or other later) SSRC.
fn audio_report_target(primary_audio_ssrc: u32) -> Option<u32> {
    (primary_audio_ssrc != 0).then_some(primary_audio_ssrc)
}

/// Originator SSRC of an RTCP SR/RR header, used as a video SSRC hint when the
/// peer's RTCP arrives before any of its video RTP.
fn rtcp_sender_ssrc(rtcp: &[u8]) -> Option<u32> {
    if rtcp.len() < 8 || !matches!(rtcp[1], 200 | 201) {
        return None;
    }
    Some(u32::from_be_bytes([rtcp[4], rtcp[5], rtcp[6], rtcp[7]]))
}
/// Max RTP payload per packet (2-byte fragment header included). Peer packets reached 1212; 1200 is the
/// threshold that reproduces its split sizes. Whether the relay/peer accepts it from us is unverified.
const RTP_MAX_PAYLOAD: usize = 1140;

/// How often the media loop sends an RTCP Sender Report for each stream. RFC 3550 bounds
/// the RTCP bandwidth and the captured Zalo peer reports about once per second.
const RTCP_SR_INTERVAL: Duration = Duration::from_secs(1);

/// Video Sender Reports between two `VSR` observability lines.
const VIDEO_SR_LOG_EVERY: u32 = 10;
/// Target outbound video frame interval (~24 fps) in milliseconds.
pub const VIDEO_TX_INTERVAL_MS: u64 = 41;

/// Outbound video TX pacing interval in milliseconds for the given ladder state.
///
/// With adaptation on, the interval follows the ladder frame rate (never
/// faster than [`VIDEO_TX_INTERVAL_MS`]); with adaptation off it is always
/// the base interval, matching the nominal 24 fps capture rate. Pacing is
/// applied in both modes so a queued backlog drains at capture cadence with
/// accurate RTP timestamp steps instead of bursting one frame per loop
/// iteration.
pub fn video_tx_interval_ms(adapt_on: bool, fps: u32) -> u64 {
    if adapt_on {
        (1000 / fps.max(1) as u64).max(VIDEO_TX_INTERVAL_MS)
    } else {
        VIDEO_TX_INTERVAL_MS
    }
}
/// Receiver-estimated max video bitrate advertised via RTCP REMB.
pub const VIDEO_REMB_BITRATE_BPS: u32 = 2_500_000;

/// Build a 12-byte-header RTP v2 packet with RFC 5285 1-byte header extension ID 5 (TWCC).
pub fn build_rtp_packet_with_twcc(
    pt: u8,
    marker: bool,
    seq: u16,
    ts: u32,
    ssrc: u32,
    twcc_seq: u16,
    payload: &[u8],
) -> Vec<u8> {
    let mut p = Vec::with_capacity(20 + payload.len());
    p.push(0x90);
    p.push(if marker { 0x80 | pt } else { pt });
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&ts.to_be_bytes());
    p.extend_from_slice(&ssrc.to_be_bytes());
    let twcc_be = twcc_seq.to_be_bytes();
    p.extend_from_slice(&[0xBE, 0xDE, 0x00, 0x01, 0x51, twcc_be[0], twcc_be[1], 0x00]);
    p.extend_from_slice(payload);
    p
}

/// Extract the 16-bit TWCC transport-wide sequence number from RFC 5285 extension ID 5.
pub fn extract_rtp_twcc_seq(rtp: &[u8]) -> Option<u16> {
    if rtp.len() < 12 || (rtp[0] & 0xC0) != 0x80 || (rtp[0] & 0x10) == 0 {
        return None;
    }
    let cc = (rtp[0] & 0x0F) as usize;
    let off = 12 + cc * 4;
    if rtp.len() < off + 4 || rtp[off] != 0xBE || rtp[off + 1] != 0xDE {
        return None;
    }
    let ext_len = u16::from_be_bytes([rtp[off + 2], rtp[off + 3]]) as usize * 4;
    let ext_start = off + 4;
    let ext_end = ext_start.saturating_add(ext_len);
    if ext_end > rtp.len() {
        return None;
    }
    let mut idx = ext_start;
    while idx < ext_end {
        let hdr = rtp[idx];
        if hdr == 0x00 {
            idx += 1;
            continue;
        }
        let id = hdr >> 4;
        if id == 15 {
            break;
        }
        let len = ((hdr & 0x0F) as usize) + 1;
        let data_start = idx + 1;
        let data_end = data_start + len;
        if data_end > ext_end {
            break;
        }
        if id == 5 && len == 2 {
            return Some(u16::from_be_bytes([rtp[data_start], rtp[data_start + 1]]));
        }
        idx = data_end;
    }
    None
}

/// Build an RTP v2 audio packet with RFC 5285 one-byte header extensions (`0xBEDE`, 3 words = 12 bytes)
/// matching `ZaloCall.exe` group audio packets (`0x20` audio level + `0xD6` 64-bit NTP timestamp).
fn build_group_audio_rtp_packet(
    pt: u8,
    seq: u16,
    ts: u32,
    ssrc: u32,
    ntp: (u32, u32),
    payload: &[u8],
) -> Vec<u8> {
    let mut p = Vec::with_capacity(28 + payload.len());
    p.push(0x90); // V=2, P=0, X=1, CC=0
    p.push(pt);
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&ts.to_be_bytes());
    p.extend_from_slice(&ssrc.to_be_bytes());
    p.extend_from_slice(&[0xBE, 0xDE, 0x00, 0x03]);
    p.extend_from_slice(&[0x20, 0x4A]); // ID=2 (audio level), len=1
    p.push(0xD6); // ID=13 (Zalo NTP timestamp), len=7 (24-bitntp_sec + 32-bitntp_frac)
    let (ntp_sec, ntp_frac) = ntp;
    let sec_be = ntp_sec.to_be_bytes();
    p.extend_from_slice(&[sec_be[1], sec_be[2], sec_be[3]]);
    p.extend_from_slice(&ntp_frac.to_be_bytes());
    p.extend_from_slice(&[0x00, 0x00]); // 2 padding bytes -> 12 bytes (3 words)
    p.extend_from_slice(payload);
    p
}

/// Build an RTP v2 video packet with RFC 5285 one-byte header extensions (`0xBEDE`, 5 words = 20 bytes)
/// required by Zalo's Group Call SFU (`RtpHeaderExtensionMap` at `0x00A77943..0x00A77ED1` in `ZaloCall.exe`):
/// - Extension ID 3 (`abs-send-time`, len=3): `0x32, t2, t1, t0`
/// - Extension ID 5 (`transport-wide-cc-02`, len=2): `0x51, twcc_hi, twcc_lo`
/// - Extension ID 12 (`Zalo simulcast layer info`, len=3): `0xC2, layer_byte, pic_hi, pic_lo`
/// - Extension ID 13 (`Zalo 56-bit NTP timestamp`, len=7): `0xD6, sec24_be[0..3], frac32_be[0..4], 0x00`
fn build_group_video_rtp_packet(
    pt: u8,
    marker: bool,
    seq: u16,
    ts: u32,
    ssrc: u32,
    pic_id: u16,
    layer_byte: u8,
    ntp: (u32, u32),
    payload: &[u8],
) -> Vec<u8> {
    let mut p = Vec::with_capacity(36 + payload.len());
    p.push(0x90); // V=2, P=0, X=1 (header extension present), CC=0
    p.push(if marker { 0x80 | pt } else { pt });
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&ts.to_be_bytes());
    p.extend_from_slice(&ssrc.to_be_bytes());
    // RFC 5285 1-byte header extension profile 0xBEDE, length = 5 (20 bytes)
    p.extend_from_slice(&[0xBE, 0xDE, 0x00, 0x05]);
    let abs_send_24 = ((ts / 3) & 0x00FF_FFFF).to_be_bytes();
    p.extend_from_slice(&[0x32, abs_send_24[1], abs_send_24[2], abs_send_24[3]]);
    let twcc = seq.wrapping_add(1).to_be_bytes();
    p.extend_from_slice(&[0x51, twcc[0], twcc[1]]);
    let pic = pic_id.to_be_bytes();
    p.extend_from_slice(&[0xC2, layer_byte, pic[0], pic[1]]);
    p.push(0xD6);
    let (ntp_sec, ntp_frac) = ntp;
    let sec_be = ntp_sec.to_be_bytes();
    p.extend_from_slice(&[sec_be[1], sec_be[2], sec_be[3]]);
    p.extend_from_slice(&ntp_frac.to_be_bytes());
    p.push(0x00); // 1 padding byte -> 20 bytes (5 words)
    p.extend_from_slice(payload);
    p
}

/// True if the Annex-B access unit contains a NAL unit whose type is in `types`.
fn au_has_nal_type(au: &[u8], types: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 3 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            if types.contains(&(au[i + 3] & 0x1F)) {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// True if the Annex-B access unit contains an IDR slice (NAL type 5).
fn au_has_idr(au: &[u8]) -> bool {
    au_has_nal_type(au, &[5])
}

/// Gate outbound video to live capture access units.
///
/// Nothing passes until the first live IDR of a camera-enabled period; after
/// that, delta units pass too. A stalled camera therefore sends no video, and
/// no synthetic access unit is ever produced here.
fn next_outbound_video_au(
    live_au: Option<Vec<u8>>,
    sent_first_live_idr: &mut bool,
) -> Option<Vec<u8>> {
    match live_au {
        Some(au) if au_has_idr(&au) => {
            *sent_first_live_idr = true;
            Some(au)
        }
        Some(au) if *sent_first_live_idr => Some(au),
        _ => None,
    }
}

/// Maximum outbound frames allowed to sit queued before the live-edge
/// policy discards the stale backlog instead of sending it late.
///
/// At 24 fps this is about 170 ms of queueing; a deeper queue means the
/// sender has fallen behind live capture and every queued frame is stale.
/// Sending the backlog in order would keep that latency for the rest of
/// the call because capture and TX run at the same nominal rate, so the
/// backlog can never drain on its own.
pub const OUTBOUND_VIDEO_LIVE_EDGE_MAX: usize = 4;

/// Bounded FIFO queue for outbound H.264 Annex-B access units with a
/// live-edge latency policy: a backlog deeper than
/// [`OUTBOUND_VIDEO_LIVE_EDGE_MAX`] is dropped back to the newest queued
/// IDR when one exists, or dropped entirely (and held until the next IDR)
/// when none exists, because later P-frames reference the dropped ones
/// and cannot be decoded until a fresh keyframe arrives.
pub struct OutboundVideoQueue {
    queue: std::collections::VecDeque<Vec<u8>>,
    max_len: usize,
    awaiting_idr: bool,
    dropped_stale: u64,
    keyframe_requested: bool,
}

impl OutboundVideoQueue {
    /// Construct a bounded queue with at least 2 slots.
    pub fn new(max_len: usize) -> Self {
        let cap = max_len.max(2);
        Self {
            queue: std::collections::VecDeque::with_capacity(cap),
            max_len: cap,
            awaiting_idr: false,
            dropped_stale: 0,
            keyframe_requested: false,
        }
    }

    /// Enqueue one Annex-B access unit, replacing any stale backlog when a fresh IDR arrives.
    ///
    /// While awaiting an IDR after a stale-backlog drop, non-IDR units are
    /// discarded on arrival: they reference frames the peer never received.
    pub fn push(&mut self, au: Vec<u8>) {
        if au.is_empty() {
            return;
        }
        let is_idr = au_has_idr(&au);
        if self.queue.len() >= self.max_len {
            match self
                .queue
                .iter()
                .rposition(|item| au_has_idr(item))
                .filter(|&idx| idx > 0)
            {
                Some(idx) => {
                    self.dropped_stale = self.dropped_stale.saturating_add(idx as u64);
                    self.queue.drain(..idx);
                }
                None => {
                    self.dropped_stale = self
                        .dropped_stale
                        .saturating_add(self.queue.len() as u64);
                    self.queue.clear();
                    self.awaiting_idr = true;
                    self.keyframe_requested = true;
                }
            }
        }
        if self.awaiting_idr {
            if is_idr {
                self.awaiting_idr = false;
                self.queue.clear();
            } else {
                self.dropped_stale = self.dropped_stale.saturating_add(1);
                return;
            }
        }
        if is_idr && !self.queue.is_empty() {
            self.queue.clear();
        }
        self.queue.push_back(au);
    }

    /// Pop the next access unit in FIFO order, fast-forwarding directly to a newer queued IDR if present.
    ///
    /// When the backlog exceeds [`OUTBOUND_VIDEO_LIVE_EDGE_MAX`], frames
    /// before the newest queued IDR are dropped as stale; when the queued
    /// backlog holds no IDR beyond the head, the whole backlog is dropped,
    /// the queue enters the awaiting-IDR state, and a keyframe request is
    /// raised for the caller to consume. A head IDR in an over-deep queue
    /// is still sent: it is decodable and current.
    pub fn pop_next(&mut self) -> Option<Vec<u8>> {
        if self.awaiting_idr {
            return None;
        }
        if self.queue.len() > OUTBOUND_VIDEO_LIVE_EDGE_MAX {
            match self
                .queue
                .iter()
                .rposition(|au| au_has_idr(au))
            {
                Some(idx) if idx > 0 => {
                    self.dropped_stale = self.dropped_stale.saturating_add(idx as u64);
                    self.queue.drain(..idx);
                }
                Some(_) => {
                    return self.queue.pop_front();
                }
                None => {
                    self.dropped_stale = self
                        .dropped_stale
                        .saturating_add(self.queue.len() as u64);
                    self.queue.clear();
                    self.awaiting_idr = true;
                    self.keyframe_requested = true;
                    return None;
                }
            }
        }
        if let Some(idx) = self.queue.iter().rposition(|au| au_has_idr(au)) {
            if idx > 0 {
                self.queue.drain(..idx);
            }
        }
        self.queue.pop_front()
    }

    /// Drop all queued access units.
    ///
    /// An awaiting-IDR state survives the clear, so delta units captured
    /// after the clear are not sent undecodable before the next IDR.
    pub fn clear(&mut self) {
        self.queue.clear();
    }

    /// Number of frames discarded by the live-edge and capacity policies.
    pub fn dropped_stale(&self) -> u64 {
        self.dropped_stale
    }

    /// Whether the queue is holding for the next IDR after a stale drop.
    pub fn awaiting_idr(&self) -> bool {
        self.awaiting_idr
    }

    /// Take the pending keyframe-request flag raised by a stale drop.
    pub fn take_keyframe_request(&mut self) -> bool {
        let requested = self.keyframe_requested;
        self.keyframe_requested = false;
        requested
    }

    /// Number of queued access units waiting for transmission.
    pub fn len(&self) -> usize {
        self.queue.len()
    }

    /// Return `true` when no access units are queued.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

/// Split one Annex-B access unit into Zalo video payloads: `(pt, payload)` per RTP packet.
/// Fits in one packet -> `(pt, au)`. Otherwise it is split evenly into `ceil(len / (max_payload - 2))` fragments;
/// keyframes (`au_has_idr`) always use `PT 98` (`0x62`) and delta frames use `PT 97` (`0x61`), matching
/// `RTPSender::SendOutgoingData` (`0x727948`) and `RTPReceiverVideo::ParseRtpPacket` (`0x7185c0`) in `libzrtc.so`.
fn packetize_zalo_au(au: &[u8], max_payload: usize) -> Vec<(u8, Vec<u8>)> {
    if au.is_empty() {
        return Vec::new();
    }
    let pt = if au_has_idr(au) {
        VIDEO_PT_FRAG
    } else {
        VIDEO_PT
    };
    if au.len() <= max_payload || max_payload < 3 {
        return vec![(pt, au.to_vec())];
    }
    let parts = au.len().div_ceil(max_payload - 2);
    let chunk = au.len().div_ceil(parts);
    let n = au.len().div_ceil(chunk);
    au.chunks(chunk)
        .enumerate()
        .map(|(i, c)| {
            let mut flags = 0u8;
            if i == 0 {
                flags |= 0x80;
            }
            if i + 1 == n {
                flags |= 0x40;
            }
            let mut v = Vec::with_capacity(2 + c.len());
            v.push(ZALO_FRAG_INDICATOR);
            v.push(flags);
            v.extend_from_slice(c);
            (pt, v)
        })
        .collect()
}

/// Assemble an incoming video RTP payload into a bounded `DecodeQueue`, returning `true` when
/// loss, overflow, or reassembly error invalidates decoder state and warrants a PLI request.
pub fn push_video_rtp_to_ingress(
    ingress: &mut ctdozlite_native_video_ingress::ingress::VideoIngress,
    queue: &ctdozlite_native_video_ingress::decode_queue::DecodeQueue,
    seq: u16,
    ts: u32,
    marker: bool,
    payload: &[u8],
) -> bool {
    push_video_rtp_to_ingress_tapped(ingress, queue, None, seq, ts, marker, payload)
}

/// Tap destination for assembled peer video: fanout, stream key and the
/// per-stream access-unit counter carried to the remote viewer.
type VideoAuTap<'a> = Option<(&'a VideoFanout, &'a str, &'a mut u32)>;

/// As [`push_video_rtp_to_ingress`], also publishing every assembled unit
/// (including a post-loss recovery unit) to the encoded-AU fanout.
pub fn push_video_rtp_to_ingress_tapped(
    ingress: &mut ctdozlite_native_video_ingress::ingress::VideoIngress,
    queue: &ctdozlite_native_video_ingress::decode_queue::DecodeQueue,
    mut tap: VideoAuTap<'_>,
    seq: u16,
    ts: u32,
    marker: bool,
    payload: &[u8],
) -> bool {
    fn publish(tap: &mut VideoAuTap<'_>, au: &[u8], ts: u32) {
        if let Some((fanout, stream_key, au_seq)) = tap {
            let keyframe = au_has_idr(au);
            fanout.publish(FanoutVideoAu {
                stream_key: (*stream_key).to_string(),
                data: Arc::new(au.to_vec()),
                keyframe,
                seq: **au_seq,
                ts,
            });
            **au_seq = (**au_seq).wrapping_add(1);
        }
    }
    match ingress.push(seq, ts, marker, payload) {
        Ok(Some(au)) => {
            publish(&mut tap, &au, ts);
            !queue.push(au)
        }
        Ok(None) => false,
        Err(_) => {
            queue.reset();
            ingress.reset();
            if let Ok(Some(recovery_au)) = ingress.push(seq, ts, marker, payload) {
                publish(&mut tap, &recovery_au, ts);
                let _ = queue.push(recovery_au);
            }
            true
        }
    }
}

/// Maximum number of extra-SSRC remote video streams decoded beside the primary stream.
/// Derived from the fallback group size: `GROUP_CALL_MAX_USERS_FALLBACK` counts the local
/// participant, one remote publisher is the primary stream, and every remaining remote
/// publisher gets an extra slot, so the fallback call never runs out of decoders.
pub const EXTRA_VIDEO_STREAM_MAX: usize =
    (crate::call::GROUP_CALL_MAX_USERS_FALLBACK as usize).saturating_sub(2);

/// Idle time after which a remote video stream counts as stopped: its frozen texture is
/// cleared, an extra stream is evicted, and a silent primary yields to an active extra.
pub const REMOTE_VIDEO_IDLE_TIMEOUT: Duration = Duration::from_millis(1800);

/// Whether `pkt_ssrc` feeds the primary queue: no primary yet, an unparsed packet, or the
/// current primary SSRC. A demoted former primary fails this test and becomes an extra.
fn video_ssrc_is_primary(primary_ssrc: u32, pkt_ssrc: u32) -> bool {
    primary_ssrc == 0 || pkt_ssrc == 0 || pkt_ssrc == primary_ssrc
}

/// Lightweight view of one extra-SSRC stream for slot admission, eviction and promotion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ExtraVideoSlotInfo {
    /// Remote publisher SSRC owning the slot.
    ssrc: u32,
    /// Texture number: the stream publishes under `call_remote_video_{tex_num}`.
    tex_num: u16,
    /// Last packet arrival, or `None` before the first packet of a fresh slot.
    last_rx: Option<Instant>,
}

/// Admission verdict for one inbound extra-SSRC packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtraVideoAdmission {
    /// The SSRC already owns this slot index.
    Existing(usize),
    /// Admit into a free slot publishing under the given texture number.
    Admit(u16),
    /// Every slot is busy with an active stream; drop the packet.
    RejectFull,
}

/// Lowest texture number in `1..=cap` not in `used_tex_nums`, or `None` when full.
fn extra_video_next_tex_num(used_tex_nums: &[u16], cap: usize) -> Option<u16> {
    (1..=cap)
        .filter_map(|n| u16::try_from(n).ok())
        .find(|n| !used_tex_nums.contains(n))
}

/// Admission for a packet whose SSRC sits at `existing` when it already owns a slot.
fn extra_video_admission(
    existing: Option<usize>,
    used_tex_nums: &[u16],
    cap: usize,
) -> ExtraVideoAdmission {
    match existing {
        Some(pos) => ExtraVideoAdmission::Existing(pos),
        None => match extra_video_next_tex_num(used_tex_nums, cap) {
            Some(tex_num) => ExtraVideoAdmission::Admit(tex_num),
            None => ExtraVideoAdmission::RejectFull,
        },
    }
}

/// Whether a stream last seen at `last_rx` has been idle for at least the idle timeout.
fn extra_video_rx_expired(last_rx: Option<Instant>, now: Instant) -> bool {
    last_rx.is_some_and(|t| now.saturating_duration_since(t) >= REMOTE_VIDEO_IDLE_TIMEOUT)
}

/// Index of the most recently active non-expired extra slot, for promotion to primary.
fn extra_video_promotion_candidate(infos: &[ExtraVideoSlotInfo], now: Instant) -> Option<usize> {
    infos
        .iter()
        .enumerate()
        .filter(|(_, info)| info.last_rx.is_some() && !extra_video_rx_expired(info.last_rx, now))
        .max_by_key(|(_, info)| info.last_rx)
        .map(|(idx, _)| idx)
}

struct ExtraVideoStream {
    ssrc: u32,
    /// Texture number allocated from the free pool at admission (`call_remote_video_N`).
    tex_num: u16,
    tex_key: String,
    ingress: ctdozlite_native_video_ingress::ingress::VideoIngress,
    queue: Arc<ctdozlite_native_video_ingress::decode_queue::DecodeQueue>,
    last_rx: Option<std::time::Instant>,
    /// Per-stream access-unit counter carried to the remote viewer.
    au_seq: u32,
    /// Stops only this stream's decoder thread; set on `Drop` so eviction, promotion and
    /// media-loop exit all terminate the thread instead of leaking one per recycled slot.
    stop: Arc<AtomicBool>,
}

impl Drop for ExtraVideoStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Middle 32 bits of the NTP timestamp of the first Sender Report in a (compound) RTCP packet (the `LSR`
/// value a receiver echoes back in its report block), or `None` if there is no SR.
fn sr_middle_ntp(rtcp: &[u8]) -> Option<u32> {
    let mut i = 0usize;
    while i + 4 <= rtcp.len() {
        if (rtcp[i] & 0xC0) != 0x80 {
            return None;
        }
        let words = u16::from_be_bytes([rtcp[i + 2], rtcp[i + 3]]) as usize;
        if rtcp[i + 1] == 200 {
            let b = rtcp.get(i + 10..i + 14)?;
            return Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
        }
        i += (words + 1) * 4;
    }
    None
}

/// Reception statistics of one incoming RTP stream (RFC 3550 A.1 + interarrival jitter).
pub struct RxStats {
    started: bool,
    base_seq: u16,
    max_seq: u16,
    cycles: u32,
    received: u32,
    expected_prior: u32,
    received_prior: u32,
    clock_rate: u32,
    last_transit: Option<i64>,
    jitter: f64,
}

impl Default for RxStats {
    fn default() -> Self {
        Self::new(SAMPLE_RATE)
    }
}

impl RxStats {
    /// Construct reception statistics tracker for the given RTP clock rate in Hz.
    pub fn new(clock_rate: u32) -> Self {
        Self {
            started: false,
            base_seq: 0,
            max_seq: 0,
            cycles: 0,
            received: 0,
            expected_prior: 0,
            received_prior: 0,
            clock_rate: if clock_rate == 0 {
                SAMPLE_RATE
            } else {
                clock_rate
            },
            last_transit: None,
            jitter: 0.0,
        }
    }

    /// Return true after at least one RTP packet has been recorded.
    pub fn started(&self) -> bool {
        self.started
    }

    /// Count one received packet without arrival timing (legacy wrapper).
    pub fn update(&mut self, seq: u16) -> bool {
        self.update_at(seq, 0, 0)
    }

    /// Count one received packet and update RFC 3550 interarrival jitter from arrival_ms and RTP timestamp.
    pub fn update_at(&mut self, seq: u16, rtp_ts: u32, arrival_ms: u64) -> bool {
        let mut gap = false;
        if !self.started {
            self.started = true;
            self.base_seq = seq;
            self.max_seq = seq;
        } else {
            let d = seq.wrapping_sub(self.max_seq);
            if d != 0 && d < 0x8000 {
                gap = d > 1;
                if seq < self.max_seq {
                    self.cycles = self.cycles.wrapping_add(1 << 16);
                }
                self.max_seq = seq;
            }
        }
        self.received = self.received.wrapping_add(1);
        let arrival_units = ((arrival_ms.saturating_mul(self.clock_rate as u64)) / 1000) as u32;
        let transit = arrival_units.wrapping_sub(rtp_ts) as i32 as i64;
        if let Some(prev) = self.last_transit {
            let d = (transit - prev).abs() as f64;
            self.jitter += (d - self.jitter) / 16.0;
        }
        self.last_transit = Some(transit);
        gap
    }

    /// Build a 24-byte RTCP report block for `ssrc` (None until the first packet arrived).
    pub fn block(&mut self, ssrc: u32, lsr: u32, dlsr: u32) -> Option<[u8; 24]> {
        if !self.started {
            return None;
        }
        let ext_max = self.cycles | self.max_seq as u32;
        let expected = ext_max.wrapping_sub(self.base_seq as u32).wrapping_add(1);
        let lost_total = expected.saturating_sub(self.received).min(0x7F_FFFF);
        let exp_int = expected.wrapping_sub(self.expected_prior);
        let rcv_int = self.received.wrapping_sub(self.received_prior);
        self.expected_prior = expected;
        self.received_prior = self.received;
        let lost_int = exp_int.saturating_sub(rcv_int);
        let fraction = if exp_int == 0 {
            0
        } else {
            ((lost_int as u64 * 256) / exp_int as u64).min(255) as u8
        };
        let mut b = [0u8; 24];
        b[0..4].copy_from_slice(&ssrc.to_be_bytes());
        b[4] = fraction;
        b[5..8].copy_from_slice(&lost_total.to_be_bytes()[1..]);
        b[8..12].copy_from_slice(&ext_max.to_be_bytes());
        let jit_u32 = self.jitter.round().max(0.0) as u32;
        b[12..16].copy_from_slice(&jit_u32.to_be_bytes());
        b[16..20].copy_from_slice(&lsr.to_be_bytes());
        b[20..24].copy_from_slice(&dlsr.to_be_bytes());
        Some(b)
    }
}

/// One SSRC's reception statistics inside [`PerSsrcRxStats`], with the tick of its last update for eviction.
struct SsrcRxEntry {
    stats: RxStats,
    last_tick: u64,
}

/// Reception statistics keyed by inbound SSRC.
///
/// One leg can carry several publishers at once (the primary video SSRC plus
/// extra SSRCs, several audio SSRCs); their sequence spaces are unrelated, so
/// a single shared tracker would mix fraction-lost, extended sequence and
/// jitter across streams into garbage report blocks. Each SSRC gets its own
/// [`RxStats`]; reports read only the primary SSRC's entry, and a later
/// promotion of another SSRC to primary simply reads that SSRC's own entry.
/// The map is bounded: inserting a new SSRC at capacity evicts the least
/// recently updated entry.
struct PerSsrcRxStats {
    clock_rate: u32,
    max_streams: usize,
    tick: u64,
    streams: HashMap<u32, SsrcRxEntry>,
}

impl PerSsrcRxStats {
    /// Create an empty tracker for `clock_rate` holding at most `max_streams` SSRCs.
    fn new(clock_rate: u32, max_streams: usize) -> Self {
        Self {
            clock_rate,
            max_streams: max_streams.max(1),
            tick: 0,
            streams: HashMap::new(),
        }
    }

    /// Count one packet for `ssrc`, returning whether its sequence space shows a gap.
    ///
    /// SSRC 0 cannot be attributed to a stream and is ignored.
    fn update(&mut self, ssrc: u32, seq: u16, rtp_ts: u32, arrival_ms: u64) -> bool {
        if ssrc == 0 {
            return false;
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let clock_rate = self.clock_rate;
        if !self.streams.contains_key(&ssrc) && self.streams.len() >= self.max_streams {
            let oldest = self
                .streams
                .iter()
                .min_by_key(|(_, entry)| entry.last_tick)
                .map(|(k, _)| *k);
            if let Some(oldest) = oldest {
                self.streams.remove(&oldest);
            }
        }
        let entry = self.streams.entry(ssrc).or_insert_with(|| SsrcRxEntry {
            stats: RxStats::new(clock_rate),
            last_tick: tick,
        });
        entry.last_tick = tick;
        entry.stats.update_at(seq, rtp_ts, arrival_ms)
    }

    /// Whether any packet arrived for `ssrc`.
    fn started_for(&self, ssrc: u32) -> bool {
        self.streams
            .get(&ssrc)
            .is_some_and(|entry| entry.stats.started())
    }

    /// Real report block for `ssrc` (`None` until its first packet arrived), advancing only that entry's interval priors.
    fn block(&mut self, ssrc: u32, lsr: u32, dlsr: u32) -> Option<[u8; 24]> {
        self.streams
            .get_mut(&ssrc)
            .and_then(|entry| entry.stats.block(ssrc, lsr, dlsr))
    }

    /// Report block for `ssrc`, falling back to a zero block while nothing arrived for it. `None` only for SSRC 0.
    fn report_block(&mut self, ssrc: u32, lsr: u32, dlsr: u32) -> Option<[u8; 24]> {
        if ssrc == 0 {
            return None;
        }
        match self.streams.get_mut(&ssrc) {
            Some(entry) => video_report_block(&mut entry.stats, ssrc, lsr, dlsr),
            None => Some(zero_report_block(ssrc, lsr, dlsr)),
        }
    }

    /// Drop `ssrc`'s statistics (its stream left the demux bounds).
    fn remove(&mut self, ssrc: u32) {
        self.streams.remove(&ssrc);
    }

    /// Number of SSRCs currently tracked.
    fn len(&self) -> usize {
        self.streams.len()
    }

    /// Whether no SSRC is tracked.
    fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }
}

/// NTP timestamp (seconds since 1900, 2^-32 s fraction) for "now".
fn ntp_now() -> (u32, u32) {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = d.as_secs().wrapping_add(2_208_988_800) as u32;
    let frac = ((d.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (secs, frac as u32)
}

/// RTCP Sender Report (PT 200) with an optional report block. Layout as captured from the peer
/// (`len=52` = 28 + one 24-byte block).
fn build_sender_report(
    ssrc: u32,
    ntp: (u32, u32),
    rtp_ts: u32,
    packets: u32,
    octets: u32,
    block: Option<[u8; 24]>,
) -> Vec<u8> {
    let rc = block.is_some() as u8;
    let words = 6 + 6 * rc as u16; // length field = total 32-bit words - 1
    let mut p = Vec::with_capacity(28 + 24);
    p.push(0x80 | rc);
    p.push(200);
    p.extend_from_slice(&words.to_be_bytes());
    p.extend_from_slice(&ssrc.to_be_bytes());
    p.extend_from_slice(&ntp.0.to_be_bytes());
    p.extend_from_slice(&ntp.1.to_be_bytes());
    p.extend_from_slice(&rtp_ts.to_be_bytes());
    p.extend_from_slice(&packets.to_be_bytes());
    p.extend_from_slice(&octets.to_be_bytes());
    if let Some(b) = block {
        p.extend_from_slice(&b);
    }
    p
}

/// Empty SDES chunk (12 bytes, as sent by the peer): one source, no items.
fn build_sdes_empty(ssrc: u32) -> Vec<u8> {
    let mut p = vec![0x81, 202, 0, 2];
    p.extend_from_slice(&ssrc.to_be_bytes());
    p.extend_from_slice(&[0, 0, 0, 0]);
    p
}

/// RTCP Picture Loss Indication (PSFB, fmt 1, 12 bytes): ask `media_ssrc` for a keyframe.
fn build_pli(sender_ssrc: u32, media_ssrc: u32) -> Vec<u8> {
    let mut p = vec![0x81, 206, 0, 2];
    p.extend_from_slice(&sender_ssrc.to_be_bytes());
    p.extend_from_slice(&media_ssrc.to_be_bytes());
    p
}
/// RTCP REMB (Payload-Specific Feedback fmt=15, PT=206, 24 bytes): advertise receiver max bitrate (`bitrate_bps`)
/// for `media_ssrc` (`RTCPSender::BuildREMB @ 0x706fb4` in `libzrtc.so`).
fn build_remb(sender_ssrc: u32, media_ssrc: u32, bitrate_bps: u32) -> Vec<u8> {
    let mut exp: u8 = 0;
    let mut mantissa: u32 = bitrate_bps;
    while mantissa > 0x3FFFF && exp < 63 {
        mantissa >>= 1;
        exp += 1;
    }
    let mut p = Vec::with_capacity(24);
    p.extend_from_slice(&[0x8F, 206, 0, 5]);
    p.extend_from_slice(&sender_ssrc.to_be_bytes());
    p.extend_from_slice(&0u32.to_be_bytes());
    p.extend_from_slice(b"REMB");
    p.push(1); // num_ssrc = 1
    p.push((exp << 2) | ((mantissa >> 16) as u8 & 0x03));
    p.extend_from_slice(&(mantissa as u16).to_be_bytes());
    p.extend_from_slice(&media_ssrc.to_be_bytes());
    p
}

/// Build an RFC 3550 compound audio RTCP Sender Report (`PT=200`) + empty SDES (`PT=202`).
pub fn build_audio_rtcp_sr_sdes(
    ssrc: u32,
    ntp: (u32, u32),
    rtp_ts: u32,
    packets: u32,
    octets: u32,
    block: Option<[u8; 24]>,
) -> Vec<u8> {
    let mut pkt = build_sender_report(ssrc, ntp, rtp_ts, packets, octets, block);
    pkt.extend_from_slice(&build_sdes_empty(ssrc));
    pkt
}

/// All-zero RTCP report block naming `ssrc`.
///
/// Sent while no packet of that stream has arrived yet (or when only the peer's
/// SSRC is known) so the peer still sees our feedback associated with its
/// stream; the captured video SR carried no report block at all.
fn zero_report_block(ssrc: u32, lsr: u32, dlsr: u32) -> [u8; 24] {
    let mut b = [0u8; 24];
    b[0..4].copy_from_slice(&ssrc.to_be_bytes());
    b[16..20].copy_from_slice(&lsr.to_be_bytes());
    b[20..24].copy_from_slice(&dlsr.to_be_bytes());
    b
}

/// Report block for the peer video stream.
///
/// Real RFC 3550 reception statistics once any video RTP arrived, otherwise a
/// zero block for the known SSRC. `None` only while the SSRC is unknown.
fn video_report_block(rx: &mut RxStats, ssrc: u32, lsr: u32, dlsr: u32) -> Option<[u8; 24]> {
    if ssrc == 0 {
        return None;
    }
    rx.block(ssrc, lsr, dlsr)
        .or_else(|| Some(zero_report_block(ssrc, lsr, dlsr)))
}

/// Compound video RTCP packet: SR + empty SDES built by [`build_audio_rtcp_sr_sdes`]
/// (the same sender-report builder as audio), plus a REMB for the peer when its
/// SSRC is known.
fn build_video_rtcp_report(
    vid_ssrc: u32,
    ntp: (u32, u32),
    rtp_ts: u32,
    packets: u32,
    octets: u32,
    block: Option<[u8; 24]>,
    remb: Option<(u32, u32)>,
) -> Vec<u8> {
    let mut pkt = build_audio_rtcp_sr_sdes(vid_ssrc, ntp, rtp_ts, packets, octets, block);
    if let Some((remb_target, remb_bps)) = remb {
        pkt.extend_from_slice(&build_remb(vid_ssrc, remb_target, remb_bps));
    }
    pkt
}

/// Parse RFC 4585 generic NACK (`PT=205, FMT=1`) sequence numbers from a compound RTCP datagram.
pub fn parse_rtcp_nack_seqs(rtcp: &[u8], expected_media_ssrc: u32) -> Vec<u16> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 4 <= rtcp.len() {
        if (rtcp[i] & 0xC0) != 0x80 {
            break;
        }
        let fmt = rtcp[i] & 0x1F;
        let pt = rtcp[i + 1];
        let words = u16::from_be_bytes([rtcp[i + 2], rtcp[i + 3]]) as usize;
        let end = (i + (words + 1) * 4).min(rtcp.len());
        if pt == 205 && fmt == 1 && end >= i + 12 {
            let media_ssrc =
                u32::from_be_bytes([rtcp[i + 8], rtcp[i + 9], rtcp[i + 10], rtcp[i + 11]]);
            if expected_media_ssrc == 0 || media_ssrc == expected_media_ssrc {
                let mut off = i + 12;
                while off + 4 <= end {
                    let pid = u16::from_be_bytes([rtcp[off], rtcp[off + 1]]);
                    let blp = u16::from_be_bytes([rtcp[off + 2], rtcp[off + 3]]);
                    if !out.contains(&pid) && out.len() < 64 {
                        out.push(pid);
                    }
                    for bit in 0u16..16 {
                        if (blp & (1u16 << bit)) != 0 {
                            let s = pid.wrapping_add(1 + bit);
                            if !out.contains(&s) && out.len() < 64 {
                                out.push(s);
                            }
                        }
                    }
                    off += 4;
                }
            }
        }
        i = (i + (words + 1) * 4).max(i + 4);
    }
    out
}

/// Capacity of the outgoing audio wire-packet ring cache used for NACK retransmission.
pub const AUDIO_NACK_CACHE_SIZE: usize = 128;
/// Minimum interval in milliseconds before resending the same audio sequence number on NACK.
pub const AUDIO_NACK_RESEND_COOLDOWN_MS: u64 = 30;
/// Maximum audio NACK retransmissions emitted from a single incoming RTCP feedback packet.
pub const AUDIO_NACK_MAX_RESEND_PER_PKT: usize = 16;
/// Capacity of the outgoing video wire-packet ring cache used for NACK retransmission.
pub const VIDEO_NACK_CACHE_SIZE: usize = 256;
/// Minimum interval in milliseconds before resending the same video sequence number on NACK.
pub const VIDEO_NACK_RESEND_COOLDOWN_MS: u64 = 30;
/// Maximum video NACK retransmissions emitted from a single incoming RTCP feedback packet.
pub const VIDEO_NACK_MAX_RESEND_PER_PKT: usize = 16;

type AudioNackSlot = Option<(u16, Vec<u8>, Option<u64>)>;

/// Bounded ring cache storing recently transmitted wire datagrams for fast NACK recovery.
pub struct AudioNackCache {
    slots: Vec<AudioNackSlot>,
}

impl Default for AudioNackCache {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioNackCache {
    /// Allocate a fixed-size cache of `AUDIO_NACK_CACHE_SIZE` slots.
    pub fn new() -> Self {
        Self::with_capacity(AUDIO_NACK_CACHE_SIZE)
    }

    /// Allocate a power-of-two ring cache with at least `cap.max(16)` slots.
    pub fn with_capacity(cap: usize) -> Self {
        let size = cap.max(16).next_power_of_two();
        Self {
            slots: vec![None; size],
        }
    }

    /// Total number of slots in this ring cache.
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// Store the latest wire datagram indexed by RTP sequence number.
    pub fn insert(&mut self, seq: u16, wire: Vec<u8>) {
        let idx = (seq as usize) & (self.slots.len() - 1);
        self.slots[idx] = Some((seq, wire, None));
    }

    /// Borrow a cached datagram for retransmission if `seq` matches and cooldown has elapsed.
    pub fn take_for_resend(
        &mut self,
        seq: u16,
        now_ms: u64,
        min_interval_ms: u64,
    ) -> Option<&[u8]> {
        let idx = (seq as usize) & (self.slots.len() - 1);
        let slot = self.slots[idx].as_mut()?;
        if slot.0 != seq {
            return None;
        }
        if let Some(last_ms) = slot.2 {
            if now_ms.saturating_sub(last_ms) < min_interval_ms {
                return None;
            }
        }
        slot.2 = Some(now_ms);
        Some(slot.1.as_slice())
    }
}

/// Tracker that records incoming RTP TWCC sequence numbers and emits RTCP feedback (`PT=205, FMT=15`).
pub struct TwccFeedbackTracker {
    last_unwrapped: Option<i64>,
    pending: BTreeMap<i64, u64>,
    fb_pkt_count: u8,
}

impl Default for TwccFeedbackTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl TwccFeedbackTracker {
    /// Construct an empty TWCC feedback tracker.
    pub fn new() -> Self {
        Self {
            last_unwrapped: None,
            pending: BTreeMap::new(),
            fb_pkt_count: 0,
        }
    }

    /// Record arrival timestamp in microseconds for an incoming 16-bit TWCC sequence number.
    pub fn record(&mut self, twcc_seq: u16, arrival_us: u64) {
        let unwrapped = match self.last_unwrapped {
            None => {
                let u = twcc_seq as i64;
                self.last_unwrapped = Some(u);
                u
            }
            Some(prev) => {
                let diff = twcc_seq.wrapping_sub(prev as u16) as i16 as i64;
                let u = prev + diff;
                if u > prev {
                    self.last_unwrapped = Some(u);
                }
                u
            }
        };
        self.pending.insert(unwrapped, arrival_us);
        while self.pending.len() > 256 {
            let _ = self.pending.pop_first();
        }
    }

    /// Return true when at least one unacknowledged TWCC packet has been recorded.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Build a transport-wide congestion control RTCP feedback packet (`PT=205, FMT=15`).
    pub fn build_feedback(&mut self, sender_ssrc: u32, media_ssrc: u32) -> Option<Vec<u8>> {
        let (&first_seq, &first_recv_us) = self.pending.iter().next()?;
        let max_span_end = first_seq + 63;
        let last_seq = *self.pending.range(..=max_span_end).next_back()?.0;
        let count = (last_seq - first_seq + 1) as u16;
        let ref_64ms_full = first_recv_us / 64_000;
        let ref_time_24 = (ref_64ms_full & 0x00FF_FFFF) as u32;
        let ref_be = ref_time_24.to_be_bytes();
        let mut prev_ticks = (ref_64ms_full * 256) as i64;

        let mut symbols: Vec<u16> = Vec::with_capacity(count as usize);
        let mut deltas: Vec<u8> = Vec::with_capacity(count as usize * 2);
        for s in first_seq..=last_seq {
            if let Some(&recv_us) = self.pending.get(&s) {
                let pkt_ticks = (recv_us / 250) as i64;
                let delta = pkt_ticks - prev_ticks;
                if (0..=255).contains(&delta) {
                    symbols.push(1);
                    deltas.push(delta as u8);
                    prev_ticks += delta;
                } else {
                    let clamped = delta.clamp(-32_768, 32_767);
                    symbols.push(2);
                    deltas.extend_from_slice(&(clamped as i16).to_be_bytes());
                    prev_ticks += clamped;
                }
            } else {
                symbols.push(0);
            }
        }

        let mut pkt = Vec::with_capacity(24 + (symbols.len().div_ceil(7)) * 2 + deltas.len() + 4);
        pkt.extend_from_slice(&[0x8F, 205, 0, 0]);
        pkt.extend_from_slice(&sender_ssrc.to_be_bytes());
        pkt.extend_from_slice(&media_ssrc.to_be_bytes());
        pkt.extend_from_slice(&(first_seq as u16).to_be_bytes());
        pkt.extend_from_slice(&count.to_be_bytes());
        pkt.extend_from_slice(&[ref_be[1], ref_be[2], ref_be[3], self.fb_pkt_count]);

        for chunk in symbols.chunks(7) {
            let mut word: u16 = 0xC000;
            for (pos, &sym) in chunk.iter().enumerate() {
                word |= (sym & 0x03) << (12 - 2 * pos);
            }
            pkt.extend_from_slice(&word.to_be_bytes());
        }
        pkt.extend_from_slice(&deltas);

        let rem = pkt.len() % 4;
        if rem != 0 {
            let pad = 4 - rem;
            pkt[0] |= 0x20;
            for _ in 0..(pad - 1) {
                pkt.push(0);
            }
            pkt.push(pad as u8);
        }
        let words_minus_1 = ((pkt.len() / 4) - 1) as u16;
        pkt[2..4].copy_from_slice(&words_minus_1.to_be_bytes());

        self.fb_pkt_count = self.fb_pkt_count.wrapping_add(1);
        self.pending = self.pending.split_off(&(last_seq + 1));
        Some(pkt)
    }
}

/// Build `ZRTPPacket::initZRTPPacketIncallNegotiateInfo` (`0x4ad5a0` / `0x48c9e0` in `libzrtc.so`):
/// `cmd = 0x0020`, `sub_cmd = 0x14`, payload = `[seq: u32 BE, count=2: u8, H264DecCapacityInfo(720p,30fps), NegoNetworkInfo(1)]`.
fn build_zrtp_incall_negotiate_packet(call_id: u32, relay_token: u32, nego_seq: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(11);
    body.extend_from_slice(&nego_seq.to_be_bytes());
    body.push(2);
    body.extend_from_slice(&[0x0B, 0x02, 0xD0, 0x1E]);
    body.extend_from_slice(&[0x29, 0x01]);

    let mut pkt = Vec::with_capacity(25 + body.len());
    pkt.push(0x01); // magic
    pkt.push(0x01); // version
    pkt.extend_from_slice(&nego_seq.to_le_bytes()); // seq
    pkt.extend_from_slice(&0u32.to_le_bytes()); // sub_seq
    pkt.extend_from_slice(&call_id.to_le_bytes()); // [0x10] callId
    pkt.extend_from_slice(&relay_token.to_le_bytes()); // [0x14] token
    pkt.extend_from_slice(&0x0020u16.to_le_bytes()); // [0x18] cmd = 0x0020
    pkt.push(0x14); // [0x1A] sub_cmd = 0x14 (IncallNegotiateInfo)
    pkt.extend_from_slice(&(body.len() as u32).to_le_bytes());
    pkt.extend_from_slice(&body);
    pkt
}

/// Choose the active capture camera device, falling back to the first non-failed enumerated camera
/// when `selected` is empty or refers to a disconnected device.
pub fn resolve_capture_camera_device(
    selected: &str,
    cams: &[String],
    failed: &[String],
) -> Option<String> {
    let sel = selected.trim();
    if !sel.is_empty()
        && !failed.iter().any(|f| f == sel)
        && (cams.is_empty() || cams.iter().any(|c| c == sel))
    {
        return Some(sel.to_string());
    }
    cams.iter().find(|c| !failed.iter().any(|f| f == *c)).cloned()
}

fn spawn_ffmpeg_stderr_logger(tag: &'static str, stderr: Option<std::process::ChildStderr>) {
    let Some(mut err) = stderr else {
        return;
    };
    thread::spawn(move || {
        use std::io::Read;
        let mut buf = [0u8; 512];
        let mut chunks = 0u32;
        while let Ok(n) = err.read(&mut buf) {
            if n == 0 {
                break;
            }
            chunks += 1;
            if chunks <= 20 {
                let text = String::from_utf8_lossy(&buf[..n]).trim().to_string();
                if !text.is_empty() {
                    crate::voip_log::line(tag, format!("ffmpeg: {text}"));
                }
            }
        }
    });
}

/// Output encoder and low-latency muxer flags shared by webcam H.264 capture and regression checks.
pub fn build_camera_ffmpeg_output_args() -> &'static [&'static str] {
    &[
        "-vf",
        "fps=24,scale='min(640,iw)':'min(480,ih)':force_original_aspect_ratio=decrease:flags=lanczos,scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-tune",
        "zerolatency",
        "-profile:v",
        "baseline",
        "-level",
        "3.1",
        "-b:v",
        "750k",
        "-maxrate",
        "950k",
        "-bufsize",
        "380k",
        "-x264-params",
        "keyint=24:min-keyint=12:bframes=0:ref=1:cabac=0:sliced-threads=0:scenecut=0:aud=1:repeat-headers=1",
        "-flush_packets",
        "1",
        "-f",
        "h264",
        "pipe:1",
    ]
}

/// Camera encoder args for a ladder-selected bitrate; `750_000` keeps the base defaults.
pub fn build_camera_ffmpeg_output_args_for_bitrate(bps: u32) -> Vec<String> {
    let mut args: Vec<String> = build_camera_ffmpeg_output_args()
        .iter()
        .map(|s| s.to_string())
        .collect();
    if bps == 750_000 {
        return args;
    }
    let bps = bps.clamp(100_000, 2_000_000);
    let kbps = bps / 1000;
    let maxrate = kbps + kbps / 4;
    let bufsize = (kbps / 2).max(100);
    for i in 0..args.len().saturating_sub(1) {
        match args[i].as_str() {
            "-b:v" => args[i + 1] = format!("{kbps}k"),
            "-maxrate" => args[i + 1] = format!("{maxrate}k"),
            "-bufsize" => args[i + 1] = format!("{bufsize}k"),
            _ => {}
        }
    }
    args
}

/// Camera encoder args for a ladder-selected bitrate and frame rate.
///
/// The `750_000` bps / 24 fps combination keeps the base defaults exactly.
/// Any other ladder frame rate rewrites the `fps=` filter and scales the
/// GOP (`keyint` with `min-keyint` at half the rate) so periodic IDRs stay
/// about one second apart at every ladder level. Production must follow
/// the TX pacing rate: capturing at 24 fps while TX is paced at 12 fps
/// would grow the outbound queue without bound.
pub fn build_camera_ffmpeg_output_args_for_bitrate_fps(bps: u32, fps: u32) -> Vec<String> {
    let mut args = build_camera_ffmpeg_output_args_for_bitrate(bps);
    let fps = fps.clamp(1, 30);
    if fps == 24 {
        return args;
    }
    for arg in &mut args {
        if let Some(rest) = arg.strip_prefix("fps=24,") {
            *arg = format!("fps={fps},{rest}");
        } else if let Some(rest) = arg.strip_prefix("keyint=24:min-keyint=12:") {
            let min_keyint = (fps / 2).max(1);
            *arg = format!("keyint={fps}:min-keyint={min_keyint}:{rest}");
        }
    }
    args
}

/// Depth of the capture-to-media-loop access-unit queue.
const CAM_AU_QUEUE_DEPTH: usize = 32;

/// Producer side of the bounded camera access-unit queue shared with the media loop.
///
/// The capture thread must never block on the bridge: when the media loop is
/// stalled, [`CamAuSender::offer`] drops the unit and counts it instead of
/// back-pressuring capture.
#[derive(Clone)]
struct CamAuSender {
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    dropped: Arc<std::sync::atomic::AtomicU64>,
}

impl CamAuSender {
    /// Offer one access unit without blocking; returns false when the queue was full.
    fn offer(&self, au: Vec<u8>) -> bool {
        match self.tx.try_send(au) {
            Ok(()) => true,
            Err(_) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }
}

/// One media loop's camera capture lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CameraLane {
    /// This loop may run its capture thread of the given generation.
    Mine(u64),
    /// Another loop's capture thread is still exiting; retry next iteration.
    Handover,
    /// This loop does not own slot 0.
    Idle,
}

/// Outcome of asking a capture child to terminate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureKillOutcome {
    /// The child was running and the termination request succeeded.
    Killed,
    /// A child was present but no termination was delivered: the operating
    /// system refused the request, or the child had already exited.
    Failed,
    /// No child was eligible to kill: none was installed, or the ownership
    /// guards refused because the owner is still live or the generation is stale.
    NoChild,
}

/// Shared handle to the FFmpeg capture child of the current owner. The capture
/// thread keeps its stdout reader and stores the child here, so the handover path
/// can kill it while that thread is blocked in `stdout.read` (the kill closes the
/// pipe and the read returns). When the last handle drops, any child still
/// installed is killed and reaped, so a panicking capture thread cannot leave
/// an orphaned FFmpeg holding the camera; see the `Drop` impl below.
#[derive(Debug, Clone, Default)]
struct CameraCaptureProcess {
    child: Arc<Mutex<Option<std::process::Child>>>,
}

impl CameraCaptureProcess {
    /// Store a freshly spawned child, killing and reaping any previous one.
    fn install(&self, child: std::process::Child) {
        let previous = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .replace(child);
        if let Some(mut old) = previous {
            let _ = old.kill();
            let _ = old.wait();
        }
    }

    /// Kill the child without reaping it: its owner thread still calls `wait`.
    /// An already-exited child reports [`CaptureKillOutcome::Failed`], not a
    /// successful kill; `try_wait` caches its exit status, so the owner's later
    /// `wait` still returns that status.
    fn kill(&self) -> CaptureKillOutcome {
        let mut guard = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(child) = guard.as_mut() else {
            return CaptureKillOutcome::NoChild;
        };
        match child.try_wait() {
            Ok(Some(_)) => CaptureKillOutcome::Failed,
            Ok(None) => match child.kill() {
                Ok(()) => CaptureKillOutcome::Killed,
                Err(_) => CaptureKillOutcome::Failed,
            },
            Err(_) => CaptureKillOutcome::Failed,
        }
    }

    /// Take the child out for a restart or teardown, killing and reaping it.
    /// Returns its exit status when it was still running under this handle.
    fn take_and_reap(&self) -> Option<std::process::ExitStatus> {
        let taken = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        taken.and_then(|mut child| {
            let _ = child.kill();
            child.wait().ok()
        })
    }
}

/// Kill and reap the child when the last handle drops. Dropping a std `Child`
/// alone does not terminate it, so a capture thread that panics after
/// installing its child would otherwise leave FFmpeg running while ownership
/// retires and a second capture spawns. The `take` below is the ownership
/// point: whichever path takes the child out (here, `take_and_reap`, or
/// `install` replacing it) is the only one that waits on it, so normal exits
/// that already reaped leave `None` and this is a no-op, and the handover
/// path, which only signals via `kill`, never races this reap. Only the last
/// handle acts: while the capture thread or the ownership registry still
/// holds a clone, dropping another handle leaves the child running. When the
/// last drop is the registry clone inside `CameraOwnership::retire`, the
/// ownership lock is already held and the child mutex is taken after it,
/// matching the lock order `force_handover` already uses; the child mutex is
/// released before `wait`, so no lock is held across the reap itself beyond
/// the caller's ownership lock, and `wait` on a killed child returns promptly.
impl Drop for CameraCaptureProcess {
    fn drop(&mut self) {
        if Arc::strong_count(&self.child) != 1 {
            return;
        }
        let taken = self
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(mut child) = taken {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Camera capture ownership shared by every media loop: only the loop that owns
/// slot 0 runs a capture thread. A generation names one owner; a leaving owner is
/// marked releasing and the next owner waits until that thread records its exit,
/// so two capture/encode threads never run at once.
#[derive(Debug, Default)]
struct CameraOwnership {
    /// Generation of the loop allowed to capture, if any.
    owner: Option<u64>,
    /// The owner was asked to stop; its thread has not retired yet.
    releasing: bool,
    /// Last generation handed out.
    next: u64,
    /// Capture child of `owner` (with its generation), reachable from the
    /// handover path so a blocked capture read can be unblocked.
    capture: Option<(u64, CameraCaptureProcess)>,
}

impl CameraOwnership {
    /// Advance one loop's lane. `held` is the generation this loop owns, kept across
    /// iterations; it is cleared when the loop loses camera capture. A demoted
    /// owner also has its capture child killed at once: it is already
    /// releasing, and killing the child is what lets a capture thread blocked
    /// in `stdout.read` observe the release instead of holding the camera
    /// until a later owner's handover timeout.
    fn step(&mut self, held: &mut Option<u64>, owns_slot0: bool) -> CameraLane {
        if !owns_slot0 {
            if let Some(generation) = held.take() {
                self.release(generation);
                let _ = self.force_handover();
            }
            return CameraLane::Idle;
        }
        if let Some(generation) = *held {
            if self.owner == Some(generation) && !self.releasing {
                return CameraLane::Mine(generation);
            }
            *held = None;
        }
        match self.owner {
            None => {
                self.next = self.next.wrapping_add(1).max(1);
                self.owner = Some(self.next);
                self.releasing = false;
                *held = Some(self.next);
                CameraLane::Mine(self.next)
            }
            Some(_) => {
                self.releasing = true;
                CameraLane::Handover
            }
        }
    }

    /// Stop the capture thread of `generation` if it still owns the camera.
    fn release(&mut self, generation: u64) {
        if self.owner == Some(generation) {
            self.releasing = true;
        }
    }

    /// Record that the capture thread of `generation` exited; the next owner may start.
    fn retire(&mut self, generation: u64) {
        if self.owner == Some(generation) {
            self.owner = None;
            self.releasing = false;
            if self.capture.as_ref().is_some_and(|(g, _)| *g == generation) {
                self.capture = None;
            }
        }
    }

    /// Make the capture child of `generation` reachable from the handover path.
    fn register_capture(&mut self, generation: u64, process: CameraCaptureProcess) {
        if self.owner == Some(generation) {
            self.capture = Some((generation, process));
        }
    }

    /// Kill the capture child of a stalled handover, reporting the outcome
    /// faithfully. Only a released owner is killed: a still-live owner keeps
    /// its camera, and a stale generation never matches the registered child.
    fn force_handover(&mut self) -> CaptureKillOutcome {
        if !self.releasing {
            return CaptureKillOutcome::NoChild;
        }
        let Some((generation, process)) = self.capture.as_ref() else {
            return CaptureKillOutcome::NoChild;
        };
        if self.owner != Some(*generation) {
            return CaptureKillOutcome::NoChild;
        }
        process.kill()
    }

    /// Release `generation` and immediately kill its capture child, so a
    /// capture thread blocked in `stdout.read` wakes and retires instead of
    /// holding the camera after its loop has ended. The guards in
    /// [`Self::force_handover`] still apply: only this generation's child,
    /// and only while it is the releasing owner, can be killed.
    fn release_and_force_handover(&mut self, generation: u64) -> CaptureKillOutcome {
        self.release(generation);
        self.force_handover()
    }
}

/// Process-wide camera capture ownership; see [`CameraOwnership`].
static CAMERA_OWNERSHIP: Mutex<CameraOwnership> = Mutex::new(CameraOwnership {
    owner: None,
    releasing: false,
    next: 0,
    capture: None,
});

/// One loop's camera lane for this iteration, locking the shared ownership.
fn camera_lane_step(held: &mut Option<u64>, owns_slot0: bool) -> CameraLane {
    CAMERA_OWNERSHIP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .step(held, owns_slot0)
}

/// Publish the capture child of `generation` for the handover path.
fn camera_register_capture(generation: u64, process: CameraCaptureProcess) {
    CAMERA_OWNERSHIP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .register_capture(generation, process);
}

/// Kill the capture child of a stalled handover, reporting the outcome.
fn camera_force_handover() -> CaptureKillOutcome {
    CAMERA_OWNERSHIP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .force_handover()
}

/// How long a waiting loop tolerates a handover before it kills the previous
/// capture child: the old thread may be blocked in `stdout.read` with no timeout.
const CAMERA_HANDOVER_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether the capture thread of `generation` still owns the camera.
fn camera_capture_allowed(generation: u64) -> bool {
    CAMERA_OWNERSHIP
        .lock()
        .map(|state| state.owner == Some(generation) && !state.releasing)
        .unwrap_or(false)
}

/// Run `write` only while `generation` still owns capture, holding the ownership
/// lock so a lease retire cannot slip between the check and the write. Returns
/// false when the generation is stale and nothing was written.
fn with_camera_capture_lease(generation: u64, write: impl FnOnce()) -> bool {
    let state = CAMERA_OWNERSHIP
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.owner == Some(generation) && !state.releasing {
        write();
        true
    } else {
        false
    }
}

/// Retires camera capture ownership when a capture thread exits, even on panic,
/// and invalidates that capture's shared frames so no later leg can send the
/// last frame of this capture as live video.
struct CameraCaptureLease {
    generation: u64,
}

impl Drop for CameraCaptureLease {
    fn drop(&mut self) {
        CAMERA_OWNERSHIP
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retire(self.generation);
        clear_shared_cam_if_generation(self.generation);
    }
}

/// Loop-side camera ownership. Releases the lane when the media loop ends, on a
/// normal return and on panic alike, so a dead loop never leaves the camera owned
/// with no thread left to retire it. A generation whose capture thread was never
/// spawned is retired outright. A spawned generation is released and its
/// capture child is killed at once, so a thread stalled in `stdout.read`
/// wakes, reaps its child, and retires between calls instead of holding the
/// camera until the next call's handover timeout.
struct CameraLoopGuard {
    /// Generation this loop owns, kept across iterations.
    held: Option<u64>,
    /// Generation whose capture thread this loop actually spawned.
    spawned: Option<u64>,
}

impl CameraLoopGuard {
    fn new() -> Self {
        Self {
            held: None,
            spawned: None,
        }
    }

    /// Advance this loop's camera lane.
    fn step(&mut self, owns_slot0: bool) -> CameraLane {
        camera_lane_step(&mut self.held, owns_slot0)
    }

    /// Record that the capture thread of `generation` started.
    fn mark_spawned(&mut self, generation: u64) {
        self.spawned = Some(generation);
    }

    /// No capture thread exists for `generation` (spawn failed): free it at once.
    fn abandon(&mut self, generation: u64) {
        self.held = None;
        CAMERA_OWNERSHIP
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retire(generation);
    }
}

impl Drop for CameraLoopGuard {
    fn drop(&mut self) {
        let Some(generation) = self.held.take() else {
            return;
        };
        let mut state = CAMERA_OWNERSHIP
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.spawned == Some(generation) {
            let _ = state.release_and_force_handover(generation);
        } else {
            state.retire(generation);
        }
    }
}

/// Spawn a background webcam capture thread via `ffmpeg -f dshow` (on Windows) that encodes live 320x240 15fps
/// Constrained Baseline H.264 access units for RTP transmission AND decodes a local PIP preview for the call window.
///
/// The last device that produced an access unit is remembered per thread: when
/// a newly selected device cannot be resolved, fails to spawn, or produces
/// zero bytes, capture falls back to that proven device instead of the first
/// enumerated camera. A pending `want_keyframe` observed between reads
/// restarts the child so the next access unit is an IDR; the blocking read
/// means the restart takes effect at the next read return, not mid-stall.
fn spawn_camera_capture_thread(
    stop: Arc<AtomicBool>,
    cam_enabled: Arc<AtomicBool>,
    want_keyframe: Arc<AtomicBool>,
    cam_au_tx: CamAuSender,
    gui_tx: Option<GuiTx>,
    egui_ctx: Option<eframe::egui::Context>,
    generation: u64,
) -> std::io::Result<()> {
    let capture_worker = move || {
        use std::io::Read;
        use std::process::Stdio;

        let _lease = CameraCaptureLease { generation };
        let capture = CameraCaptureProcess::default();
        camera_register_capture(generation, capture.clone());

        let mut current_dev = String::new();
        let mut current_bps = 0u32;
        let mut current_fps = 0u32;
        let mut child_stdout: Option<std::process::ChildStdout> = None;
        let mut failed_devs: Vec<String> = Vec::new();
        let mut last_good_dev = String::new();
        let mut read_buf = [0u8; 8192];
        let mut stream_acc: Vec<u8> = Vec::with_capacity(65536);
        let mut warned_missing = false;
        let mut refreshed_empty_cams = false;

        // Optional local preview decoder (`ffmpeg` H.264 -> 240x180 RGBA)
        let (prev_tx, prev_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(15);
        if let (Some(gtx), Some(ctx)) = (gui_tx.clone(), egui_ctx.clone()) {
            let stop_p = stop.clone();
            thread::spawn(move || {
                run_local_preview_decoder(stop_p, prev_rx, gtx, ctx, generation);
            });
        }

        while !stop.load(Ordering::Relaxed) && camera_capture_allowed(generation) {
            if !cam_enabled.load(Ordering::Relaxed) {
                capture.take_and_reap();
                child_stdout = None;
                clear_shared_cam_if_generation(generation);
                thread::sleep(Duration::from_millis(80));
                continue;
            }

            if child_stdout.is_some() && want_keyframe.swap(false, Ordering::Relaxed) {
                capture.take_and_reap();
                child_stdout = None;
                stream_acc.clear();
                crate::voip_log::line(
                    "VCAM",
                    format!("webcam restart for keyframe request: {current_dev}"),
                );
            }

            if !is_ffmpeg_available() {
                if !warned_missing {
                    warned_missing = true;
                    crate::voip_log::line(
                        "VCAM",
                        "ffmpeg not found in PATH or standard install dirs; camera capture unavailable",
                    );
                    if let Some(ref gtx) = gui_tx {
                        let _ = gtx.send(GuiEvent::StatusUpdate(
                            "⚠️ Không tìm thấy ffmpeg trong PATH để bật Camera (cài bằng: winget install Gyan.FFmpeg)".into(),
                        ));
                    }
                    if let Some(ref ctx) = egui_ctx {
                        ctx.request_repaint();
                    }
                }
                thread::sleep(Duration::from_millis(500));
                continue;
            }

            let desired = {
                let sel = selected_camera_device();
                let (_, mut cams) = list_media_devices(false);
                if cams.is_empty() && !refreshed_empty_cams {
                    refreshed_empty_cams = true;
                    cams = list_media_devices(true).1;
                }
                let resolved =
                    resolve_capture_camera_device(&sel, &cams, &failed_devs).unwrap_or_default();
                let sel_trimmed = sel.trim();
                if !last_good_dev.is_empty()
                    && !sel_trimmed.is_empty()
                    && sel_trimmed != last_good_dev
                    && !failed_devs.contains(&last_good_dev)
                    && (failed_devs.iter().any(|f| f == sel_trimmed)
                        || (!cams.is_empty() && !cams.iter().any(|c| c == sel_trimmed)))
                    && (cams.is_empty() || cams.iter().any(|c| c == &last_good_dev))
                {
                    last_good_dev.clone()
                } else {
                    resolved
                }
            };
            if desired.is_empty() {
                if !warned_missing {
                    warned_missing = true;
                    crate::voip_log::line("VCAM", "no available camera device found");
                    if let Some(ref gtx) = gui_tx {
                        let _ = gtx.send(GuiEvent::StatusUpdate(
                            "⚠️ Không tìm thấy thiết bị Camera khả dụng trên máy".into(),
                        ));
                    }
                    if let Some(ref ctx) = egui_ctx {
                        ctx.request_repaint();
                    }
                }
                thread::sleep(Duration::from_millis(250));
                continue;
            }

            let target_bps = video_target_bps();
            let target_fps = if call_adaptation_enabled() {
                video_target_fps()
            } else {
                24
            };
            if child_stdout.is_none()
                || current_dev != desired
                || current_bps != target_bps
                || current_fps != target_fps
            {
                capture.take_and_reap();
                child_stdout = None;
                current_dev = desired.clone();
                current_bps = target_bps;
                current_fps = target_fps;
                stream_acc.clear();

                let mut cmd = ffmpeg_command();
                cmd.args(["-hide_banner", "-loglevel", "error", "-fflags", "nobuffer", "-flags", "low_delay"]);
                #[cfg(target_os = "windows")]
                cmd.args([
                    "-f",
                    "dshow",
                    "-rtbufsize",
                    "8M",
                    "-i",
                    &format!("video={current_dev}"),
                ]);
                #[cfg(target_os = "macos")]
                cmd.args([
                    "-f",
                    "avfoundation",
                    "-framerate",
                    "30",
                    "-i",
                    &format!("{current_dev}:none"),
                ]);
                #[cfg(target_os = "linux")]
                cmd.args(["-f", "v4l2", "-i", &current_dev]);
                cmd.args(build_camera_ffmpeg_output_args_for_bitrate_fps(
                    current_bps,
                    current_fps,
                ))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

                match cmd.spawn() {
                    Ok(mut c) => {
                        warned_missing = false;
                        spawn_ffmpeg_stderr_logger("VCAM", c.stderr.take());
                        crate::voip_log::line(
                            "VCAM",
                            format!("started webcam capture: {current_dev}"),
                        );
                        let _ = want_keyframe.swap(false, Ordering::Relaxed);
                        child_stdout = c.stdout.take();
                        capture.install(c);
                    }
                    Err(e) => {
                        crate::voip_log::line(
                            "VCAM",
                            format!("webcam spawn failed ({current_dev}): {e}"),
                        );
                        if let Some(ref gtx) = gui_tx {
                            let _ = gtx.send(GuiEvent::StatusUpdate(
                                "⚠️ Camera không hoạt động; hãy kiểm tra quyền truy cập và kết nối.".into(),
                            ));
                        }
                        if let Some(ref ctx) = egui_ctx {
                            ctx.request_repaint();
                        }
                        if !current_dev.is_empty() && !failed_devs.contains(&current_dev) {
                            failed_devs.push(current_dev.clone());
                        }
                        thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                }
            }

            let Some(stdout) = child_stdout.as_mut() else {
                continue;
            };
            let read_result = stdout.read(&mut read_buf);
            match read_result {
                Ok(0) | Err(_) => {
                    let status = capture.take_and_reap();
                    child_stdout = None;
                    if stream_acc.is_empty()
                        && !current_dev.is_empty()
                        && !failed_devs.contains(&current_dev)
                        && camera_capture_allowed(generation)
                    {
                        crate::voip_log::line(
                            "VCAM",
                            format!(
                                "webcam device produced 0 bytes (exit={status:?}), marking failed: {current_dev}"
                            ),
                        );
                        if let Some(ref gtx) = gui_tx {
                            let _ = gtx.send(GuiEvent::StatusUpdate(
                                "⚠️ Camera không hoạt động; hãy kiểm tra quyền truy cập và kết nối.".into(),
                            ));
                        }
                        if let Some(ref ctx) = egui_ctx {
                            ctx.request_repaint();
                        }
                        if last_good_dev == current_dev {
                            last_good_dev.clear();
                        }
                        failed_devs.push(current_dev.clone());
                    } else if !stop.load(Ordering::Relaxed)
                        && cam_enabled.load(Ordering::Relaxed)
                        && camera_capture_allowed(generation)
                    {
                        crate::voip_log::line(
                            "VCAM",
                            format!("webcam ffmpeg stream closed unexpectedly (dev={current_dev}, exit={status:?})"),
                        );
                    }
                    if camera_capture_allowed(generation) {
                        thread::sleep(Duration::from_millis(250));
                    }
                }
                Ok(n) => {
                    stream_acc.extend_from_slice(&read_buf[..n]);
                    while let Some(pos) = find_aud_delimiter(&stream_acc, 6) {
                        let chunk = stream_acc[..pos].to_vec();
                        stream_acc.drain(..pos);
                        let clean = strip_leading_aud(&chunk);
                        if !clean.is_empty() {
                            if !current_dev.is_empty() {
                                last_good_dev = current_dev.clone();
                            }
                            publish_shared_cam(generation, clean.clone());
                            let _ = prev_tx.try_send(clean.clone());
                            let _ = cam_au_tx.offer(clean);
                        }
                    }
                    if stream_acc.len() > 524_288 {
                        stream_acc.clear();
                    }
                }
            }
        }
        capture.take_and_reap();
    };
    thread::Builder::new()
        .name("camera-capture".to_string())
        .spawn(capture_worker)
        .map(|_| ())
}

/// Best-effort teardown of the native capture helper: the capture thread has
/// no caller to report a stop error to.
fn stop_native_camera(camera: &mut Option<ctdozlite_native_video_capture::CameraProcess>) {
    if let Some(mut process) = camera.take() {
        let _ = process.stop();
    }
}

/// Spawn native webcam capture on this media thread (never the UI thread,
/// INV-3): the capture helper streams packed RGB frames, `VideoEncoder`
/// encodes them daemon-side, and encoded access units enter the same
/// outbound queue, shared latest-AU slot, and local preview decoder as the
/// FFmpeg path. Nothing is queued until the encoder emits a live access
/// unit; the first encoded frame is forced to IDR. The last device that
/// produced a unit is remembered per thread and restored when a newly
/// selected device fails to resolve or spawn, and likewise when a
/// non-last-good device fails polling or encoding before its first unit,
/// instead of disabling the camera; a failure of the last-good device
/// itself still disables the camera. The encoder stays at its
/// `VideoEncoder::new()` 260 kbit/s rate while the adaptation ladder is off
/// (bit-identical to the unadapted path); with the ladder on it is recreated
/// at the ladder bitrate target whenever that target changes. The ladder
/// frame rate is likewise applied, capped at the native 15 fps design
/// point, so production never outruns the paced TX rate.
fn spawn_native_camera_capture_thread(
    stop: Arc<AtomicBool>,
    cam_enabled: Arc<AtomicBool>,
    want_keyframe: Arc<AtomicBool>,
    cam_au_tx: CamAuSender,
    gui_tx: Option<GuiTx>,
    egui_ctx: Option<eframe::egui::Context>,
    generation: u64,
) -> std::io::Result<()> {
    let capture_worker = move || {
        use std::time::Instant;

        let _lease = CameraCaptureLease { generation };

        let (prev_tx, prev_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(15);
        if let (Some(gtx), Some(ctx)) = (gui_tx.clone(), egui_ctx.clone()) {
            let stop_p = stop.clone();
            thread::spawn(move || {
                run_local_preview_decoder(stop_p, prev_rx, gtx, ctx, generation);
            });
        }

        let mut camera: Option<ctdozlite_native_video_capture::CameraProcess> = None;
        let mut encoder: Option<ctdozlite_native_video_codec::VideoEncoder> = None;
        let mut encoder_bps: u32 = 260_000;
        let mut encoder_fps: f32 = 15.0;
        let mut selected = String::new();
        let mut current_device_id = String::new();
        let mut current_requested = String::new();
        let mut last_good_id = String::new();
        let mut last_good_requested = String::new();
        let mut failed_ids: Vec<String> = Vec::new();
        let mut needs_first_idr = true;
        let mut last_frame_at = Instant::now();
        let mut received_frame = false;
        let mut warned_missing = false;

        while !stop.load(Ordering::Relaxed) && camera_capture_allowed(generation) {
            if !cam_enabled.load(Ordering::Relaxed) {
                clear_shared_cam_if_generation(generation);
                stop_native_camera(&mut camera);
                encoder = None;
                encoder_bps = 260_000;
                selected.clear();
                current_device_id.clear();
                current_requested.clear();
                needs_first_idr = true;
                received_frame = false;
                thread::sleep(Duration::from_millis(80));
                continue;
            }

            let requested = selected_camera_device();
            if camera.is_none() || requested != selected {
                stop_native_camera(&mut camera);
                encoder = None;
                encoder_bps = 260_000;
                current_device_id.clear();
                current_requested.clear();
                needs_first_idr = true;
                received_frame = false;

                let mut devices = cached_native_cameras();
                if devices.is_empty() {
                    match ctdozlite_native_video_capture::list_devices() {
                        Ok(found) => {
                            cache_native_cameras(&found);
                            devices = found;
                        }
                        Err(error) => {
                            if !warned_missing {
                                warned_missing = true;
                                crate::voip_log::line(
                                    "VCAM",
                                    format!("native camera discovery failed: {error}"),
                                );
                                if let Some(ref gtx) = gui_tx {
                                    let _ = gtx.send(GuiEvent::StatusUpdate(
                                        "⚠️ Không tìm thấy thiết bị Camera khả dụng trên máy".into(),
                                    ));
                                }
                                if let Some(ref ctx) = egui_ctx {
                                    ctx.request_repaint();
                                }
                            }
                            thread::sleep(Duration::from_millis(500));
                            continue;
                        }
                    }
                }

                let last_good_available = !last_good_id.is_empty()
                    && !failed_ids.contains(&last_good_id)
                    && devices.iter().any(|device| device.id == last_good_id);
                let (device_id, effective_requested) =
                    match resolve_native_camera_id(&devices, &requested) {
                        Ok(id)
                            if failed_ids.contains(&id)
                                && last_good_available
                                && id != last_good_id =>
                        {
                            (last_good_id.clone(), last_good_requested.clone())
                        }
                        Ok(id) => (id, requested.clone()),
                        Err(error) => {
                            if last_good_available {
                                crate::voip_log::line(
                                    "VCAM",
                                    format!(
                                        "native camera selection failed ({error}); restoring last good camera {last_good_id}"
                                    ),
                                );
                                if let Some(ref gtx) = gui_tx {
                                    let _ = gtx.send(GuiEvent::StatusUpdate(
                                        "⚠️ Không tìm thấy thiết bị Camera khả dụng trên máy".into(),
                                    ));
                                }
                                if let Some(ref ctx) = egui_ctx {
                                    ctx.request_repaint();
                                }
                                (last_good_id.clone(), last_good_requested.clone())
                            } else {
                                if let Ok(mut guard) = CACHED_NATIVE_CAMERAS.lock() {
                                    *guard = None;
                                }
                                if !warned_missing {
                                    warned_missing = true;
                                    crate::voip_log::line(
                                        "VCAM",
                                        format!("native camera selection failed: {error}"),
                                    );
                                    if let Some(ref gtx) = gui_tx {
                                        let _ = gtx.send(GuiEvent::StatusUpdate(
                                            "⚠️ Không tìm thấy thiết bị Camera khả dụng trên máy".into(),
                                        ));
                                    }
                                    if let Some(ref ctx) = egui_ctx {
                                        ctx.request_repaint();
                                    }
                                }
                                thread::sleep(Duration::from_millis(250));
                                continue;
                            }
                        }
                    };

                let started = (|| -> anyhow::Result<(
                    ctdozlite_native_video_capture::CameraProcess,
                    ctdozlite_native_video_codec::VideoEncoder,
                )> {
                    Ok((
                        ctdozlite_native_video_capture::CameraProcess::spawn(&device_id)?,
                        ctdozlite_native_video_codec::VideoEncoder::new()?,
                    ))
                })();
                match started {
                    Ok((process, codec)) => {
                        warned_missing = false;
                        crate::voip_log::line(
                            "VCAM",
                            format!("started native webcam capture: {device_id}"),
                        );
                        camera = Some(process);
                        encoder = Some(codec);
                        encoder_bps = 260_000;
                        encoder_fps = 15.0;
                        current_device_id = device_id.clone();
                        current_requested = effective_requested;
                        selected = requested;
                        last_frame_at = Instant::now();
                    }
                    Err(error) => {
                        crate::voip_log::line(
                            "VCAM",
                            format!("native webcam spawn failed ({device_id}): {error}"),
                        );
                        if !failed_ids.contains(&device_id) {
                            failed_ids.push(device_id.clone());
                        }
                        if let Some(ref gtx) = gui_tx {
                            let _ = gtx.send(GuiEvent::StatusUpdate(
                                "⚠️ Camera không hoạt động; hãy kiểm tra quyền truy cập và kết nối.".into(),
                            ));
                        }
                        if let Some(ref ctx) = egui_ctx {
                            ctx.request_repaint();
                        }
                        let restored = if last_good_available && last_good_id != device_id {
                            let restore_started = (|| -> anyhow::Result<(
                                ctdozlite_native_video_capture::CameraProcess,
                                ctdozlite_native_video_codec::VideoEncoder,
                            )> {
                                Ok((
                                    ctdozlite_native_video_capture::CameraProcess::spawn(
                                        &last_good_id,
                                    )?,
                                    ctdozlite_native_video_codec::VideoEncoder::new()?,
                                ))
                            })();
                            match restore_started {
                                Ok(pair) => Some(pair),
                                Err(restore_error) => {
                                    crate::voip_log::line(
                                        "VCAM",
                                        format!(
                                            "native webcam restore failed ({last_good_id}): {restore_error}"
                                        ),
                                    );
                                    if !failed_ids.contains(&last_good_id) {
                                        failed_ids.push(last_good_id.clone());
                                    }
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        if let Some((process, codec)) = restored {
                            crate::voip_log::line(
                                "VCAM",
                                format!("restored last good native webcam capture: {last_good_id}"),
                            );
                            camera = Some(process);
                            encoder = Some(codec);
                            encoder_bps = 260_000;
                            encoder_fps = 15.0;
                            current_device_id = last_good_id.clone();
                            current_requested = last_good_requested.clone();
                            selected = requested;
                            last_frame_at = Instant::now();
                        } else {
                            cam_enabled.store(false, Ordering::Relaxed);
                        }
                        thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                }
            }

            let poll = camera
                .as_mut()
                .map(|process| process.poll_frame(Duration::from_millis(20)));
            let mut failure: Option<String> = None;
            let frame_opt = match poll {
                Some(Ok(Some(frame))) => {
                    last_frame_at = Instant::now();
                    received_frame = true;
                    Some(frame)
                }
                Some(Ok(None)) => {
                    let stall_limit = if received_frame {
                        Duration::from_secs(5)
                    } else {
                        Duration::from_secs(120)
                    };
                    if last_frame_at.elapsed() >= stall_limit {
                        failure = Some(
                            "Camera không trả về hình ảnh; hãy kiểm tra quyền truy cập và kết nối."
                                .to_string(),
                        );
                    }
                    None
                }
                Some(Err(error)) => {
                    failure = Some(error.to_string());
                    None
                }
                None => None,
            };
            if let Some(error_text) = failure {
                crate::voip_log::line("VCAM", format!("native camera failed: {error_text}"));
                if let Some(ref gtx) = gui_tx {
                    let _ = gtx.send(GuiEvent::StatusUpdate(
                        "⚠️ Camera không hoạt động; hãy kiểm tra quyền truy cập và kết nối.".into(),
                    ));
                }
                if let Some(ref ctx) = egui_ctx {
                    ctx.request_repaint();
                }
                stop_native_camera(&mut camera);
                encoder = None;
                encoder_bps = 260_000;
                let restored = if !last_good_id.is_empty() && last_good_id != current_device_id {
                    let restore_started = (|| -> anyhow::Result<(
                        ctdozlite_native_video_capture::CameraProcess,
                        ctdozlite_native_video_codec::VideoEncoder,
                    )> {
                        Ok((
                            ctdozlite_native_video_capture::CameraProcess::spawn(
                                &last_good_id,
                            )?,
                            ctdozlite_native_video_codec::VideoEncoder::new()?,
                        ))
                    })();
                    match restore_started {
                        Ok(pair) => Some(pair),
                        Err(restore_error) => {
                            crate::voip_log::line(
                                "VCAM",
                                format!(
                                    "native webcam restore failed ({last_good_id}): {restore_error}"
                                ),
                            );
                            if !failed_ids.contains(&last_good_id) {
                                failed_ids.push(last_good_id.clone());
                            }
                            None
                        }
                    }
                } else {
                    None
                };
                if let Some((process, codec)) = restored {
                    crate::voip_log::line(
                        "VCAM",
                        format!("restored last good native webcam capture: {last_good_id}"),
                    );
                    camera = Some(process);
                    encoder = Some(codec);
                    encoder_bps = 260_000;
                    encoder_fps = 15.0;
                    current_device_id = last_good_id.clone();
                    current_requested = last_good_requested.clone();
                    selected = selected_camera_device();
                    needs_first_idr = true;
                    received_frame = false;
                    last_frame_at = Instant::now();
                } else {
                    selected.clear();
                    if current_device_id == last_good_id {
                        last_good_id.clear();
                        last_good_requested.clear();
                    }
                    current_device_id.clear();
                    current_requested.clear();
                    needs_first_idr = true;
                    received_frame = false;
                    cam_enabled.store(false, Ordering::Relaxed);
                }
                thread::sleep(Duration::from_millis(250));
                continue;
            }
            let Some(frame) = frame_opt else {
                continue;
            };

            let effective_bps = if call_adaptation_enabled() {
                video_target_bps().clamp(100_000, 2_000_000)
            } else {
                260_000
            };
            let effective_fps = if call_adaptation_enabled() {
                video_target_fps().clamp(1, 15) as f32
            } else {
                15.0
            };
            if encoder.is_some() && (effective_bps != encoder_bps || effective_fps != encoder_fps)
            {
                match ctdozlite_native_video_codec::VideoEncoder::with_config(
                    320,
                    240,
                    effective_fps,
                    effective_bps,
                ) {
                    Ok(codec) => {
                        encoder = Some(codec);
                        encoder_bps = effective_bps;
                        encoder_fps = effective_fps;
                        needs_first_idr = true;
                        crate::voip_log::line(
                            "VCAM",
                            format!(
                                "native webcam encoder recreated at {effective_bps} bps fps={effective_fps}"
                            ),
                        );
                    }
                    Err(error) => {
                        encoder_bps = effective_bps;
                        encoder_fps = effective_fps;
                        crate::voip_log::line(
                            "VCAM",
                            format!(
                                "native webcam encoder recreate failed ({effective_bps} bps): {error}"
                            ),
                        );
                    }
                }
            }

            let keyframe_requested = want_keyframe.swap(false, Ordering::Relaxed);
            let force_idr = needs_first_idr || keyframe_requested;
            let encoded = encoder.as_mut().map(|codec| {
                codec.encode_rgb(&frame.rgb, frame.width, frame.height, force_idr)
            });
            match encoded {
                Some(Ok(au)) if !au.is_empty() => {
                    if !current_device_id.is_empty() {
                        last_good_id = current_device_id.clone();
                        last_good_requested = current_requested.clone();
                        if let Some(pos) =
                            failed_ids.iter().position(|id| id == &current_device_id)
                        {
                            failed_ids.remove(pos);
                        }
                    }
                    let is_idr = au_has_idr(&au);
                    if is_idr {
                        needs_first_idr = false;
                    }
                    publish_shared_cam(generation, au.clone());
                    let _ = prev_tx.try_send(au.clone());
                    let _ = cam_au_tx.offer(au);
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => {
                    crate::voip_log::line(
                        "VCAM",
                        format!("native video encode failed: {error}"),
                    );
                    stop_native_camera(&mut camera);
                    encoder = None;
                    encoder_bps = 260_000;
                    let restored = if !last_good_id.is_empty() && last_good_id != current_device_id
                    {
                        let restore_started = (|| -> anyhow::Result<(
                            ctdozlite_native_video_capture::CameraProcess,
                            ctdozlite_native_video_codec::VideoEncoder,
                        )> {
                            Ok((
                                ctdozlite_native_video_capture::CameraProcess::spawn(
                                    &last_good_id,
                                )?,
                                ctdozlite_native_video_codec::VideoEncoder::new()?,
                            ))
                        })();
                        match restore_started {
                            Ok(pair) => Some(pair),
                            Err(restore_error) => {
                                crate::voip_log::line(
                                    "VCAM",
                                    format!(
                                        "native webcam restore failed ({last_good_id}): {restore_error}"
                                    ),
                                );
                                if !failed_ids.contains(&last_good_id) {
                                    failed_ids.push(last_good_id.clone());
                                }
                                None
                            }
                        }
                    } else {
                        None
                    };
                    if let Some((process, codec)) = restored {
                        crate::voip_log::line(
                            "VCAM",
                            format!("restored last good native webcam capture: {last_good_id}"),
                        );
                        camera = Some(process);
                        encoder = Some(codec);
                        encoder_bps = 260_000;
                        encoder_fps = 15.0;
                        current_device_id = last_good_id.clone();
                        current_requested = last_good_requested.clone();
                        selected = selected_camera_device();
                        needs_first_idr = true;
                        received_frame = false;
                        last_frame_at = Instant::now();
                    } else {
                        selected.clear();
                        if current_device_id == last_good_id {
                            last_good_id.clear();
                            last_good_requested.clear();
                        }
                        current_device_id.clear();
                        current_requested.clear();
                        needs_first_idr = true;
                        received_frame = false;
                        cam_enabled.store(false, Ordering::Relaxed);
                    }
                }
                None => {}
            }
        }
        stop_native_camera(&mut camera);
    };
    thread::Builder::new()
        .name("camera-capture-native".to_string())
        .spawn(capture_worker)
        .map(|_| ())
}

fn find_aud_delimiter(buf: &[u8], start_from: usize) -> Option<usize> {
    if buf.len() < start_from + 6 {
        return None;
    }
    for i in start_from..=buf.len() - 6 {
        if buf[i] == 0
            && buf[i + 1] == 0
            && buf[i + 2] == 0
            && buf[i + 3] == 1
            && (buf[i + 4] & 0x1F) == 9
        {
            return Some(i);
        }
    }
    None
}

fn strip_leading_aud(au: &[u8]) -> Vec<u8> {
    if au.len() >= 6 && au[0..4] == [0, 0, 0, 1] && (au[4] & 0x1F) == 9 {
        normalize_annexb_au_4byte(&au[6..])
    } else {
        normalize_annexb_au_4byte(au)
    }
}

/// Normalize an H.264 Annex-B Access Unit so that:
/// 1) Both 3-byte (`00 00 01`) and 4-byte (`00 00 00 01`) start codes are parsed.
/// 2) AUD (`nal_type == 9`) and SEI (`nal_type == 6`) NAL units are stripped.
/// 3) Every remaining NAL unit (`SPS=7`, `PPS=8`, `IDR=5`, `Slice=1`) is prefixed with a 4-byte `00 00 00 01` start code.
fn normalize_annexb_au_4byte(au: &[u8]) -> Vec<u8> {
    let mut nal_ranges: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    let mut cur_start: Option<usize> = None;
    while i + 3 <= au.len() {
        let sc_len = if i + 4 <= au.len() && au[i..i + 4] == [0, 0, 0, 1] {
            4
        } else if au[i..i + 3] == [0, 0, 1] {
            3
        } else {
            0
        };
        if sc_len > 0 {
            if let Some(s) = cur_start {
                if i > s {
                    nal_ranges.push((s, i));
                }
            }
            cur_start = Some(i + sc_len);
            i += sc_len;
        } else {
            i += 1;
        }
    }
    if let Some(s) = cur_start {
        if au.len() > s {
            nal_ranges.push((s, au.len()));
        }
    }
    if nal_ranges.is_empty() {
        return au.to_vec();
    }
    let mut out = Vec::with_capacity(au.len() + nal_ranges.len() * 2);
    for (s, e) in nal_ranges {
        let nal = &au[s..e];
        if nal.is_empty() {
            continue;
        }
        let nal_type = nal[0] & 0x1F;
        if nal_type == 6 || nal_type == 9 {
            continue;
        }
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
        out.extend_from_slice(nal);
    }
    out
}

static GROUP_SRTP_KEY: Mutex<Option<(String, bool)>> = Mutex::new(None);

/// Set or clear the active Zavi SFU group call SRTP key (`AES_CM_128_NULL_AUTH` + `srtpNoSeq`).
pub fn set_group_srtp_key(key: Option<String>, no_seq: bool) {
    if let Ok(mut g) = GROUP_SRTP_KEY.lock() {
        *g = key.filter(|s| s.len() >= 30).map(|s| (s, no_seq));
    }
}

/// RFC 3711 AES-128-ICM SRTP context (`AES_CM_128_NULL_AUTH`) with Zalo's `srtpNoSeq` mode
/// (reverse-engineered from `ZaloCall.exe` `0x9474af` & `0x94764a`).
#[derive(Clone, Debug)]
pub struct SrtpContext {
    session_key: [u8; 16],
    session_salt: [u8; 14],
    no_seq: bool,
}

impl SrtpContext {
    /// Derive `session_key` (label `0x00`) and `session_salt` (label `0x02`) from a 30-byte ASCII `srtpKey`
    /// (`master_key = raw[0..16]`, `master_salt = raw[16..30]`).
    pub fn from_ascii_key(key_str: &str, no_seq: bool) -> Option<Self> {
        use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
        let raw = key_str.as_bytes();
        if raw.len() < 30 {
            return None;
        }
        let master_key = GenericArray::from_slice(&raw[0..16]);
        let master_salt = &raw[16..30];
        let cipher = aes::Aes128::new(master_key);

        let mut iv0 = [0u8; 16];
        iv0[0..14].copy_from_slice(master_salt);
        iv0[7] ^= 0x00;
        let mut blk0 = GenericArray::clone_from_slice(&iv0);
        cipher.encrypt_block(&mut blk0);
        let mut session_key = [0u8; 16];
        session_key.copy_from_slice(blk0.as_slice());

        let mut iv2 = [0u8; 16];
        iv2[0..14].copy_from_slice(master_salt);
        iv2[7] ^= 0x02;
        let mut blk2 = GenericArray::clone_from_slice(&iv2);
        cipher.encrypt_block(&mut blk2);
        let mut session_salt = [0u8; 14];
        session_salt.copy_from_slice(&blk2.as_slice()[0..14]);

        Some(Self {
            session_key,
            session_salt,
            no_seq,
        })
    }

    /// Return the byte offset where the RTP payload begins (after 12-byte header, CSRCs, and RFC 5285 extension).
    pub fn rtp_payload_offset(rtp: &[u8]) -> Option<usize> {
        if rtp.len() < 12 || (rtp[0] & 0xC0) != 0x80 {
            return None;
        }
        let cc = (rtp[0] & 0x0F) as usize;
        let has_ext = (rtp[0] & 0x10) != 0;
        let mut offset = 12 + cc * 4;
        if has_ext {
            if rtp.len() < offset + 4 {
                return None;
            }
            let ext_words = u16::from_be_bytes([rtp[offset + 2], rtp[offset + 3]]) as usize;
            offset += 4 + ext_words * 4;
        }
        if offset <= rtp.len() {
            Some(offset)
        } else {
            None
        }
    }

    /// XOR the RTP payload in-place with the RFC 3711 AES-128-ICM keystream.
    pub fn crypt_rtp_packet(&self, rtp: &mut [u8]) {
        use aes::cipher::{generic_array::GenericArray, BlockEncrypt, KeyInit};
        let Some(offset) = Self::rtp_payload_offset(rtp) else {
            return;
        };
        if offset >= rtp.len() {
            return;
        }
        let mut base_iv = [0u8; 16];
        base_iv[0..14].copy_from_slice(&self.session_salt);
        base_iv[4] ^= rtp[8];
        base_iv[5] ^= rtp[9];
        base_iv[6] ^= rtp[10];
        base_iv[7] ^= rtp[11];
        if !self.no_seq {
            base_iv[12] ^= rtp[2];
            base_iv[13] ^= rtp[3];
        }
        let cipher = aes::Aes128::new(GenericArray::from_slice(&self.session_key));
        let payload = &mut rtp[offset..];
        for (blk_idx, chunk) in payload.chunks_mut(16).enumerate() {
            let mut iv = base_iv;
            let ctr = (blk_idx as u16).to_be_bytes();
            iv[14] = ctr[0];
            iv[15] = ctr[1];
            let mut ks = GenericArray::clone_from_slice(&iv);
            cipher.encrypt_block(&mut ks);
            for (b, k) in chunk.iter_mut().zip(ks.as_slice().iter()) {
                *b ^= *k;
            }
        }
    }

    /// Decrypt the payload of an incoming RTP packet (leaving already-plaintext Annex-B packets untouched).
    pub fn decrypt_rtp_payload(&self, rtp: &[u8]) -> Option<Vec<u8>> {
        let raw_payload = extract_rtp_opus_payload(rtp)?;
        // If a peer sent unencrypted Annex-B video (`00 00 00 01` or `1c 80 00 00 00 01`), keep as-is
        if (raw_payload.len() >= 4 && raw_payload[0..4] == [0x00, 0x00, 0x00, 0x01])
            || (raw_payload.len() >= 6 && raw_payload[0..6] == [0x1C, 0x80, 0x00, 0x00, 0x00, 0x01])
        {
            return Some(raw_payload.to_vec());
        }
        let offset = Self::rtp_payload_offset(rtp)?;
        let mut copy = rtp[..offset + raw_payload.len()].to_vec();
        self.crypt_rtp_packet(&mut copy);
        Some(copy[offset..].to_vec())
    }
}

pub(crate) type VideoFrameTx = GuiTx;

fn emit_sticker_image_ready(
    gui_tx: &VideoFrameTx,
    egui_ctx: &eframe::egui::Context,
    key: String,
    image: eframe::egui::ColorImage,
) {
    let _ = gui_tx.send(GuiEvent::StickerImageReady { key, image });
    egui_ctx.request_repaint();
}

fn emit_sticker_image_failed(gui_tx: &Option<VideoFrameTx>, key: String) {
    if let Some(tx) = gui_tx {
        let _ = tx.send(GuiEvent::StickerImageFailed {
            key,
            permanent: false,
        });
    }
}

fn run_local_preview_decoder(
    stop: Arc<AtomicBool>,
    rx: std::sync::mpsc::Receiver<Vec<u8>>,
    gui_tx: VideoFrameTx,
    egui_ctx: eframe::egui::Context,
    generation: u64,
) {
    let Ok(mut decoder) = ctdozlite_native_video_codec::VideoDecoder::new() else {
        crate::voip_log::line("LPDEC", "native OpenH264 local preview init failed");
        return;
    };
    let mut logged_start = false;
    while !stop.load(Ordering::Relaxed) && camera_capture_allowed(generation) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(au) => {
                if !camera_capture_allowed(generation) {
                    break;
                }
                match decoder.decode(&au) {
                    Ok(Some(frame)) => {
                        let img = eframe::egui::ColorImage::from_rgba_unmultiplied(
                            [frame.width, frame.height],
                            &frame.rgba,
                        );
                        let written = with_camera_capture_lease(generation, || {
                            emit_sticker_image_ready(
                                &gui_tx,
                                &egui_ctx,
                                "call_local_video".to_string(),
                                img,
                            );
                        });
                        if !written {
                            break;
                        }
                        if !logged_start {
                            logged_start = true;
                            crate::voip_log::line(
                                "LPDEC",
                                format!(
                                    "native OpenH264 local preview decoder started ({}x{})",
                                    frame.width, frame.height
                                ),
                            );
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {
                        let _ = decoder.reset();
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// Result counters of every UDP send. They used to be dropped silently (`let _ = try_send_to`) while the
/// RTP sequence number still advanced. The peer's RTCP reported ~78% loss of our audio and video, in
/// bursts that hit both streams at once; whether any of that is a failed local send is **unknown** until
/// the `TXST` log line of the next call shows these counters.
#[derive(Default)]
struct TxStats {
    ok: u32,
    /// tokio answered `WouldBlock` (not necessarily a full OS buffer): the datagram was NOT sent.
    would_block: u32,
    short: u32,
    err: u32,
    last_err: Option<String>,
}

/// Send one datagram and record the outcome.
fn send_dgram(
    sock: &tokio::net::UdpSocket,
    data: &[u8],
    target: std::net::SocketAddr,
    st: &mut TxStats,
) {
    match sock.try_send_to(data, target) {
        Ok(n) if n == data.len() => st.ok += 1,
        Ok(_) => st.short += 1,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => st.would_block += 1,
        Err(e) => {
            st.err += 1;
            st.last_err = Some(e.to_string());
        }
    }
}

/// True if a (compound) RTCP packet contains a PLI (PSFB fmt 1) or FIR (PSFB fmt 4).

/// Extract the Opus payload slice from a standard RFC 3550 RTP v2 packet (handling CSRC & header extensions).
pub fn extract_rtp_opus_payload(rtp: &[u8]) -> Option<&[u8]> {
    if rtp.len() < 12 || (rtp[0] & 0xC0) != 0x80 {
        return None;
    }
    let cc = (rtp[0] & 0x0F) as usize;
    let has_ext = (rtp[0] & 0x10) != 0;
    let has_pad = (rtp[0] & 0x20) != 0;
    let mut offset = 12 + cc * 4;
    if has_ext {
        if rtp.len() < offset + 4 {
            return None;
        }
        let ext_words = u16::from_be_bytes([rtp[offset + 2], rtp[offset + 3]]) as usize;
        offset += 4 + ext_words * 4;
    }
    let mut end = rtp.len();
    if has_pad && end > offset {
        let pad_len = rtp[end - 1] as usize;
        if pad_len > 0 && pad_len <= end - offset {
            end -= pad_len;
        }
    }
    if offset < end {
        Some(&rtp[offset..end])
    } else {
        None
    }
}

/// Bounded encoded-AU fanout depth per consumer; the IPC mailbox coalesces downstream.
const CALL_VIDEO_FANOUT_CAPACITY: usize = 8;

/// Forwards encoded call AUs to the GUI/IPC path, never blocking the media loop.
///
/// The fanout drop counter is logged via `voip_log` only when it changes, so
/// slow-consumer loss is visible in diagnostics without per-frame spam.
fn forward_call_video_aus(
    stop: Arc<AtomicBool>,
    rx: VideoFanoutRx,
    fanout: VideoFanout,
    gui_tx: GuiTx,
) {
    let mut last_logged_dropped = fanout.dropped();
    while !stop.load(Ordering::Relaxed) {
        let dropped = fanout.dropped();
        if dropped != last_logged_dropped {
            crate::voip_log::line(
                "VCAM",
                format!(
                    "video fanout dropped={dropped} (+{})",
                    dropped.saturating_sub(last_logged_dropped)
                ),
            );
            last_logged_dropped = dropped;
        }
        let Some(au) = rx.recv_timeout(Duration::from_millis(100)) else {
            continue;
        };
        let event = GuiEvent::CallVideoAu(CallVideoAu {
            stream_key: au.stream_key,
            au: (*au.data).clone(),
            keyframe: au.keyframe,
            seq: au.seq,
            ts: au.ts,
        });
        if gui_tx.send(event).is_err() {
            break;
        }
    }
}

/// Resolve an input (microphone) device by exact name, if it is currently present.
fn find_input_device(host: &cpal::Host, preferred: &str) -> Option<cpal::Device> {
    let name = preferred.trim();
    if name.is_empty() {
        return None;
    }
    host.input_devices()
        .ok()?
        .find(|d| d.name().map(|n| n.trim() == name).unwrap_or(false))
}

/// Resolve an output (speaker) device by exact name, if it is currently present.
fn find_output_device(host: &cpal::Host, preferred: &str) -> Option<cpal::Device> {
    let name = preferred.trim();
    if name.is_empty() {
        return None;
    }
    host.output_devices()
        .ok()?
        .find(|d| d.name().map(|n| n.trim() == name).unwrap_or(false))
}

/// Whether a device sample format has a matching typed callback below.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AudioConfigCandidate {
    /// Sample format offered by the device for this range.
    format: cpal::SampleFormat,
    /// Channel count offered by the device for this range.
    channels: usize,
    /// Lowest sample rate offered by the device for this range.
    min_rate: u32,
    /// Highest sample rate offered by the device for this range.
    max_rate: u32,
}

/// Whether `format` can be served by the typed stream callbacks in this module.
fn audio_format_is_supported(format: cpal::SampleFormat) -> bool {
    matches!(
        format,
        cpal::SampleFormat::F32 | cpal::SampleFormat::I16 | cpal::SampleFormat::U16
    )
}

/// Preference rank of a supported format, used only to break ties between
/// configurations at the same rate and channel distance: float first, then
/// signed, then unsigned integer samples.
fn audio_format_rank(format: cpal::SampleFormat) -> u32 {
    match format {
        cpal::SampleFormat::F32 => 0,
        cpal::SampleFormat::I16 => 1,
        cpal::SampleFormat::U16 => 2,
        _ => 3,
    }
}

/// Clamp `rate` into the inclusive range `min_rate..=max_rate` without
/// panicking when a device reports an inverted range.
fn clamp_sample_rate_to_range(rate: u32, min_rate: u32, max_rate: u32) -> u32 {
    let lo = min_rate.min(max_rate);
    let hi = min_rate.max(max_rate);
    if rate < lo {
        lo
    } else if rate > hi {
        hi
    } else {
        rate
    }
}

/// Pick the supported range closest to the desired rate and channel count.
///
/// Preference order is rate distance, then channel distance, then format
/// rank; the earliest range wins an exact tie. Ranges whose format has no
/// typed callback here are ignored. Returns the range index and the concrete
/// rate to request, clamped into that range.
fn pick_audio_config_candidate(
    candidates: &[AudioConfigCandidate],
    desired_rate: u32,
    desired_channels: usize,
) -> Option<(usize, u32)> {
    let rate_want = desired_rate.max(1);
    let channels_want = desired_channels.max(1);
    let mut best: Option<(usize, u32, (u32, usize, u32))> = None;
    for (idx, candidate) in candidates.iter().enumerate() {
        if !audio_format_is_supported(candidate.format) {
            continue;
        }
        let rate = clamp_sample_rate_to_range(rate_want, candidate.min_rate, candidate.max_rate);
        let score = (
            rate.abs_diff(rate_want),
            candidate.channels.abs_diff(channels_want),
            audio_format_rank(candidate.format),
        );
        let replace = match &best {
            None => true,
            Some((_, _, best_score)) => score < *best_score,
        };
        if replace {
            best = Some((idx, rate, score));
        }
    }
    best.map(|(idx, rate, _score)| (idx, rate))
}

/// Whether two concrete configurations describe the same stream shape.
fn same_audio_config(
    a: &cpal::SupportedStreamConfig,
    b: &cpal::SupportedStreamConfig,
) -> bool {
    a.sample_format() == b.sample_format()
        && a.sample_rate() == b.sample_rate()
        && a.channels() == b.channels()
}

/// Order the concrete configurations to try for one device: the device
/// default first when its format is supported, then the supported range
/// closest to the default rate and channels (or to the fallback shape when
/// the device reports no default). Duplicates of the default are skipped.
fn ordered_audio_configs(
    default: Option<cpal::SupportedStreamConfig>,
    ranges: &[cpal::SupportedStreamConfigRange],
    fallback_rate: u32,
    fallback_channels: usize,
) -> Vec<cpal::SupportedStreamConfig> {
    let (desired_rate, desired_channels) = match &default {
        Some(cfg) => (cfg.sample_rate().0, cfg.channels() as usize),
        None => (fallback_rate, fallback_channels),
    };
    let candidates: Vec<AudioConfigCandidate> = ranges
        .iter()
        .map(|range| AudioConfigCandidate {
            format: range.sample_format(),
            channels: range.channels() as usize,
            min_rate: range.min_sample_rate().0,
            max_rate: range.max_sample_rate().0,
        })
        .collect();
    let mut ordered = Vec::new();
    if let Some(cfg) = &default {
        if audio_format_is_supported(cfg.sample_format()) {
            ordered.push(cfg.clone());
        }
    }
    if let Some((idx, rate)) = pick_audio_config_candidate(&candidates, desired_rate, desired_channels)
    {
        if let Some(cfg) = ranges[idx].try_with_sample_rate(cpal::SampleRate(rate)) {
            if !ordered.iter().any(|existing| same_audio_config(existing, &cfg)) {
                ordered.push(cfg);
            }
        }
    }
    ordered
}

/// Concrete input configurations to try on `device`, in preference order.
fn input_audio_configs(device: &cpal::Device) -> Vec<cpal::SupportedStreamConfig> {
    let ranges: Vec<cpal::SupportedStreamConfigRange> = device
        .supported_input_configs()
        .map(|configs| configs.collect())
        .unwrap_or_default();
    ordered_audio_configs(
        device.default_input_config().ok(),
        &ranges,
        48_000,
        1,
    )
}

/// Concrete output configurations to try on `device`, in preference order.
fn output_audio_configs(device: &cpal::Device) -> Vec<cpal::SupportedStreamConfig> {
    let ranges: Vec<cpal::SupportedStreamConfigRange> = device
        .supported_output_configs()
        .map(|configs| configs.collect())
        .unwrap_or_default();
    ordered_audio_configs(
        device.default_output_config().ok(),
        &ranges,
        48_000,
        2,
    )
}

/// Convert one signed 16-bit sample to `f32`, matching the voice-recording ingest in `audio.rs`.
fn i16_sample_to_f32(sample: i16) -> f32 {
    sample as f32 / 32768.0
}

/// Convert one unsigned 16-bit sample to `f32`, matching the voice-recording ingest in `audio.rs`.
fn u16_sample_to_f32(sample: u16) -> f32 {
    (sample as f32 - 32768.0) / 32768.0
}

/// Convert one `f32` sample to signed 16-bit, saturating at the rails and
/// mapping non-finite input to silence so a hot decoded frame cannot wrap.
fn f32_sample_to_i16(sample: f32) -> i16 {
    if sample.is_nan() {
        0
    } else {
        (sample.clamp(-1.0, 1.0) * 32768.0) as i16
    }
}

/// Convert one `f32` sample to unsigned 16-bit through the signed form, so
/// silence lands on the unsigned midpoint and both rails saturate.
fn f32_sample_to_u16(sample: f32) -> u16 {
    (f32_sample_to_i16(sample) as i32 + 32768) as u16
}

/// Discard queued playback while no speaker stream exists, so decoded audio
/// from a degraded call cannot sit buffered until it is stale; the bounded
/// buffer cap alone would also contain it, this keeps the backlog at zero.
fn discard_queued_playback_without_speaker(
    output_buf: &Arc<Mutex<BoundedAudioBuffer>>,
    has_speaker: bool,
) {
    if has_speaker {
        return;
    }
    if let Ok(mut b) = output_buf.lock() {
        b.clear();
    }
}

/// Build and start one capture attempt for `supported_cfg`, converting
/// integer samples to `f32` inside the callback before the shared resampler.
fn build_mic_stream_with_config(
    device: &cpal::Device,
    supported_cfg: &cpal::SupportedStreamConfig,
    input_buf: &Arc<Mutex<BoundedAudioBuffer>>,
    opened_at: &std::time::Instant,
) -> std::result::Result<(cpal::Stream, u32, usize), String> {
    let rate = supported_cfg.sample_rate().0.max(8000);
    let channels = (supported_cfg.channels() as usize).max(1);
    let format = supported_cfg.sample_format();
    let stream_cfg = supported_cfg.config();
    let ib = input_buf.clone();
    let mut cap_resampler = CaptureResampler::new(rate, SAMPLE_RATE, channels);
    let mut conv_scratch: Vec<f32> = Vec::with_capacity(FRAME_SAMPLES * 4);
    let mut cap_scratch: Vec<f32> = Vec::with_capacity(FRAME_SAMPLES * 4);
    let stream = match format {
        cpal::SampleFormat::F32 => {
            let ib = ib.clone();
            device.build_input_stream(
                &stream_cfg,
                move |data: &[f32], _| {
                    cap_scratch.clear();
                    cap_resampler.process(data, &mut cap_scratch);
                    if !cap_scratch.is_empty() {
                        if let Ok(mut b) = ib.lock() {
                            b.push_samples(&cap_scratch);
                        }
                    }
                },
                |e| eprintln!("input stream err {e}"),
                None,
            )
        }
        cpal::SampleFormat::I16 => {
            let ib = ib.clone();
            device.build_input_stream(
                &stream_cfg,
                move |data: &[i16], _| {
                    conv_scratch.clear();
                    conv_scratch.extend(data.iter().map(|&v| i16_sample_to_f32(v)));
                    cap_scratch.clear();
                    cap_resampler.process(&conv_scratch, &mut cap_scratch);
                    if !cap_scratch.is_empty() {
                        if let Ok(mut b) = ib.lock() {
                            b.push_samples(&cap_scratch);
                        }
                    }
                },
                |e| eprintln!("input stream err {e}"),
                None,
            )
        }
        cpal::SampleFormat::U16 => {
            let ib = ib.clone();
            device.build_input_stream(
                &stream_cfg,
                move |data: &[u16], _| {
                    conv_scratch.clear();
                    conv_scratch.extend(data.iter().map(|&v| u16_sample_to_f32(v)));
                    cap_scratch.clear();
                    cap_resampler.process(&conv_scratch, &mut cap_scratch);
                    if !cap_scratch.is_empty() {
                        if let Ok(mut b) = ib.lock() {
                            b.push_samples(&cap_scratch);
                        }
                    }
                },
                |e| eprintln!("input stream err {e}"),
                None,
            )
        }
        fmt => {
            return Err(format!(
                "không mở được micro: định dạng mẫu không hỗ trợ ({fmt:?})"
            ));
        }
    }
    .map_err(|e| format!("không mở được micro: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("không chạy được micro: {e}"))?;
    crate::voip_log::line(
        "VAUD",
        format!(
            "mic stream open {} ms (rate={rate} ch={channels} fmt={format:?})",
            opened_at.elapsed().as_millis()
        ),
    );
    Ok((stream, rate, channels))
}

/// Build and start a capture stream feeding `input_buf` (downmixed to mono 16 kHz).
///
/// Configurations are tried in the order from [`input_audio_configs`]: the
/// device default when its sample format has a typed callback here, then the
/// supported range closest to the device default shape. The last failure is
/// returned only when every candidate failed to build or start.
fn open_mic_stream(
    device: &cpal::Device,
    input_buf: &Arc<Mutex<BoundedAudioBuffer>>,
) -> std::result::Result<(cpal::Stream, u32, usize), String> {
    let opened_at = std::time::Instant::now();
    let candidates = input_audio_configs(device);
    if candidates.is_empty() {
        return Err("không đọc được cấu hình micro".into());
    }
    let mut last_err = String::new();
    for cfg in &candidates {
        match build_mic_stream_with_config(device, cfg, input_buf, &opened_at) {
            Ok(opened) => return Ok(opened),
            Err(e) => {
                crate::voip_log::line("VAUD", format!("mic config rejected fmt={:?}: {e}", cfg.sample_format()));
                last_err = e;
            }
        }
    }
    Err(last_err)
}

/// Build and start one playback attempt for `supported_cfg`, converting the
/// resampled `f32` frames back to the device sample type inside the callback.
fn build_speaker_stream_with_config(
    device: &cpal::Device,
    supported_cfg: &cpal::SupportedStreamConfig,
    output_buf: &Arc<Mutex<BoundedAudioBuffer>>,
    opened_at: &std::time::Instant,
) -> std::result::Result<(cpal::Stream, u32, usize), String> {
    let rate = supported_cfg.sample_rate().0.max(8000);
    let channels = (supported_cfg.channels() as usize).max(1);
    let format = supported_cfg.sample_format();
    let stream_cfg = supported_cfg.config();
    let ob = output_buf.clone();
    let mut pb_resampler = PlaybackResampler::new(SAMPLE_RATE, rate, channels);
    let mut fill_scratch: Vec<f32> = Vec::new();
    let stream = match format {
        cpal::SampleFormat::F32 => {
            let ob = ob.clone();
            device.build_output_stream(
                &stream_cfg,
                move |data: &mut [f32], _| {
                    if let Ok(mut b) = ob.lock() {
                        pb_resampler.fill_output(&mut b, data);
                    } else {
                        data.fill(0.0);
                    }
                },
                |e| eprintln!("output stream err {e}"),
                None,
            )
        }
        cpal::SampleFormat::I16 => {
            let ob = ob.clone();
            device.build_output_stream(
                &stream_cfg,
                move |data: &mut [i16], _| {
                    fill_scratch.resize(data.len(), 0.0);
                    if let Ok(mut b) = ob.lock() {
                        pb_resampler.fill_output(&mut b, &mut fill_scratch);
                    } else {
                        fill_scratch.fill(0.0);
                    }
                    for (dst, src) in data.iter_mut().zip(fill_scratch.iter()) {
                        *dst = f32_sample_to_i16(*src);
                    }
                },
                |e| eprintln!("output stream err {e}"),
                None,
            )
        }
        cpal::SampleFormat::U16 => {
            let ob = ob.clone();
            device.build_output_stream(
                &stream_cfg,
                move |data: &mut [u16], _| {
                    fill_scratch.resize(data.len(), 0.0);
                    if let Ok(mut b) = ob.lock() {
                        pb_resampler.fill_output(&mut b, &mut fill_scratch);
                    } else {
                        fill_scratch.fill(0.0);
                    }
                    for (dst, src) in data.iter_mut().zip(fill_scratch.iter()) {
                        *dst = f32_sample_to_u16(*src);
                    }
                },
                |e| eprintln!("output stream err {e}"),
                None,
            )
        }
        fmt => {
            return Err(format!(
                "không mở được loa: định dạng mẫu không hỗ trợ ({fmt:?})"
            ));
        }
    }
    .map_err(|e| format!("không mở được loa: {e}"))?;
    stream
        .play()
        .map_err(|e| format!("không chạy được loa: {e}"))?;
    crate::voip_log::line(
        "VAUD",
        format!(
            "speaker stream open {} ms (rate={rate} ch={channels} fmt={format:?})",
            opened_at.elapsed().as_millis()
        ),
    );
    Ok((stream, rate, channels))
}

/// Build and start a playback stream draining `output_buf` (upsampled to the device rate).
///
/// Configurations are tried in the order from [`output_audio_configs`]: the
/// device default when its sample format has a typed callback here, then the
/// supported range closest to the device default shape. The last failure is
/// returned only when every candidate failed to build or start.
fn open_speaker_stream(
    device: &cpal::Device,
    output_buf: &Arc<Mutex<BoundedAudioBuffer>>,
) -> std::result::Result<(cpal::Stream, u32, usize), String> {
    let opened_at = std::time::Instant::now();
    let candidates = output_audio_configs(device);
    if candidates.is_empty() {
        return Err("không đọc được cấu hình loa".into());
    }
    let mut last_err = String::new();
    for cfg in &candidates {
        match build_speaker_stream_with_config(device, cfg, output_buf, &opened_at) {
            Ok(opened) => return Ok(opened),
            Err(e) => {
                crate::voip_log::line("VAUD", format!("speaker config rejected fmt={:?}: {e}", cfg.sample_format()));
                last_err = e;
            }
        }
    }
    Err(last_err)
}

/// Surface a Vietnamese call status/toast from the media thread without blocking it.
fn notify_call_status(
    gui_tx: &Option<GuiTx>,
    egui_ctx: &Option<eframe::egui::Context>,
    message: String,
) {
    if let Some(tx) = gui_tx {
        let _ = tx.send(GuiEvent::StatusUpdate(message));
    }
    if let Some(ctx) = egui_ctx {
        ctx.request_repaint();
    }
}

/// Where a native decoder gets the texture key it emits frames under.
enum RemoteVideoKey {
    /// A fixed stream key, used by extra-SSRC streams (`call_remote_video_N`).
    Fixed(String),
    /// The leg's primary stream: the key follows the live slot through promotions.
    Primary {
        slot_cell: Option<Arc<AtomicU16>>,
        initial_slot: u16,
    },
}

impl RemoteVideoKey {
    /// Texture key for this frame, or `None` while a renumber leaves the slot unknown.
    fn resolve(&self) -> Option<String> {
        match self {
            RemoteVideoKey::Fixed(key) => Some(key.clone()),
            RemoteVideoKey::Primary {
                slot_cell,
                initial_slot,
            } => match slot_cell {
                Some(cell) => live_slot(cell).map(remote_video_texture_key),
                None => Some(remote_video_texture_key(*initial_slot)),
            },
        }
    }
}

/// Texture key for a leg's primary remote-video stream, also used as its fanout stream
/// key so extra legs never collide with the primary. The in-call view reads
/// `call_remote_video` for the primary leg, so the key follows the leg's live slot
/// (a promoted leg is renumbered to 0) instead of the slot it started on. Non-zero
/// slots use a reserved `leg_` namespace: `call_remote_video_N` belongs to the
/// extra-SSRC decoders of the primary loop, and two decoders must never share a key.
fn remote_video_texture_key(slot: u16) -> String {
    if slot == 0 {
        "call_remote_video".to_string()
    } else {
        format!("call_remote_video_leg_{slot}")
    }
}

/// Texture key for one tile of the group call grid. Tile 0 is the local preview and
/// tile 1 the primary leg; later tiles are legs whose primary video is decoded under
/// the reserved `call_remote_video_leg_N` key, falling back to the extra-SSRC
/// `call_remote_video_N` decoder when no leg texture has been published.
pub(crate) fn group_call_tile_texture_key(
    global_idx: usize,
    has_texture: impl Fn(&str) -> bool,
) -> String {
    if global_idx == 0 {
        return "call_local_video".to_string();
    }
    if global_idx == 1 {
        return "call_remote_video".to_string();
    }
    let leg = global_idx - 1;
    let leg_key = format!("call_remote_video_leg_{leg}");
    if has_texture(&leg_key) {
        leg_key
    } else {
        format!("call_remote_video_{leg}")
    }
}

/// Whether a media slot owns the resources that are per call rather than per leg:
/// camera capture, the primary remote-video texture, extra-SSRC tracking and the
/// participant snapshot. The primary leg is kept on slot 0, so exactly one loop owns them.
fn slot_owns_primary_resources(slot: u16) -> bool {
    slot == 0
}

/// Latest real slot from a shared cell; `None` while a renumber holds the
/// unassigned sentinel, so callers wait instead of acting on a stale slot.
fn live_slot(slot_cell: &Arc<AtomicU16>) -> Option<u16> {
    match slot_cell.load(Ordering::Relaxed) {
        u16::MAX => None,
        slot => Some(slot),
    }
}

/// Initial echo-canceller delay hint: playback backlog plus device buffering.
fn apm_stream_delay_estimate(output_buf: &Arc<Mutex<BoundedAudioBuffer>>) -> i32 {
    let queued_ms = output_buf
        .lock()
        .map(|b| b.buffered_ms())
        .unwrap_or(0) as i32;
    (queued_ms + 20).clamp(0, 500)
}

/// Decode state of one inbound audio SSRC.
struct AudioStreamState {
    jb: AudioJitterBuffer,
    decoder: Decoder,
    last_rx: Instant,
    logged_err: bool,
}

/// Borrow (creating on demand) the decode state of `ssrc`, evicting the least recently used stream.
fn audio_stream_for(
    streams: &mut HashMap<u32, AudioStreamState>,
    ssrc: u32,
    rtp_clock_rate: u32,
) -> Option<&mut AudioStreamState> {
    if !streams.contains_key(&ssrc) {
        if streams.len() >= AUDIO_JB_MAX_STREAMS {
            let oldest = streams
                .iter()
                .min_by_key(|(_, s)| s.last_rx)
                .map(|(k, _)| *k);
            if let Some(oldest) = oldest {
                streams.remove(&oldest);
            }
        }
        match Decoder::new(SAMPLE_RATE, OpusChannels::Mono) {
            Ok(decoder) => {
                streams.insert(
                    ssrc,
                    AudioStreamState {
                        jb: AudioJitterBuffer::new(AudioJitterConfig {
                            rtp_clock_rate,
                            ..AudioJitterConfig::default()
                        }),
                        decoder,
                        last_rx: Instant::now(),
                        logged_err: false,
                    },
                );
            }
            Err(e) => {
                eprintln!("media: decoder err {e}");
                return None;
            }
        }
    }
    streams.get_mut(&ssrc)
}

/// Whether a loop may touch ingress this iteration: it must have adopted a real slot
/// and its cell must still name that slot. A renumber writes the sentinel first, so a
/// stale loop pauses instead of draining the next occupant's media for one iteration.
fn ingress_slot_ready(slot_cell: Option<&Arc<AtomicU16>>, slot: u16, assigned: bool) -> bool {
    assigned && slot_cell.is_none_or(|cell| live_slot(cell) == Some(slot))
}

/// Whether the video media path (RTCP SR/REMB, in-call negotiate, PLI) must
/// run for this loop turn: a video call keeps it on even while the local
/// camera is off, so remote video is still reported and keyframe-requested.
fn video_path_active(is_video: bool, cam_on: bool) -> bool {
    is_video || cam_on
}

/// Run one media slot's audio/video loop.
///
/// `slot_cell`, when given, is the leg's live slot: a promotion or removal renumbers it,
/// and the loop follows so the per-call resources above stay with the primary leg.
/// `slot_assigned` is false while the cell holds the renumber sentinel: the loop then
/// keeps its previous slot for outbound media only, pauses ingress and owns no per-call
/// resources until a real slot appears. The cell is re-read before ingress so a stale
/// loop cannot drain the next occupant's media for even one iteration.
///
/// Outbound video forwards only live capture access units: nothing is sent
/// until the first live IDR of a camera-enabled period, so a stalled camera
/// sends no video at all. Keyframe requests stay set for the capture side,
/// which consumes `want_keyframe` when it encodes (or restarts) its next
/// frame; the FFmpeg path also relies on its periodic keyframes.
///
/// `startup_tx` receives exactly one acknowledgement: `Ok` with the degraded
/// device flags once the encoder and decoder are ready, or the failure text
/// from the first codec step that failed, after which the loop returns. A
/// microphone or speaker that is missing or cannot be opened degrades the
/// call instead of failing it: capture stays silent and playback is
/// discarded, while a later device switch can still open either device.
#[allow(clippy::too_many_arguments)]
fn run_media_loop(
    stop: Arc<AtomicBool>,
    mic_muted: Arc<AtomicBool>,
    cam_enabled: Arc<AtomicBool>,
    udp_rtp_sock: Option<Arc<tokio::net::UdpSocket>>,
    udp_rtcp_sock: Option<Arc<tokio::net::UdpSocket>>,
    fallback_sock: Option<Arc<UdpSocket>>,
    rtp_addr: String,
    rtcp_addr: String,
    from_uid_u32: u32,
    partner_uid_u32: u32,
    is_caller: bool,
    relay_token: Arc<AtomicU32>,
    mut slot_idx: u16,
    mut slot_assigned: bool,
    slot_cell: Option<Arc<AtomicU16>>,
    mut slot_generation: u64,
    is_video: Arc<AtomicBool>,
    gui_tx: Option<GuiTx>,
    egui_ctx: Option<eframe::egui::Context>,
    codecs: CallCodecs,
    mut startup_tx: Option<std::sync::mpsc::Sender<Result<MediaStartup, String>>>,
) {
    let primary_video_queue = Arc::new(ctdozlite_native_video_ingress::decode_queue::DecodeQueue::default());
    let video_synced = primary_video_queue.synced.clone();
    let video_fanout = VideoFanout::new(CALL_VIDEO_FANOUT_CAPACITY);
    if let Some(tx) = gui_tx.clone() {
        let rx = video_fanout.subscribe();
        let fanout_f = video_fanout.clone();
        let stop_f = stop.clone();
        thread::spawn(move || forward_call_video_aus(stop_f, rx, fanout_f, tx));
    }
    let mut primary_au_seq: u32 = 0;
    let mut cam_au_seq: u32 = 0;
    let (cam_au_raw_tx, cam_au_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(CAM_AU_QUEUE_DEPTH);
    let cam_au_dropped = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let cam_au_tx = CamAuSender {
        tx: cam_au_raw_tx,
        dropped: cam_au_dropped.clone(),
    };
    let want_keyframe = Arc::new(AtomicBool::new(false));
    let mut decoder_active = false;
    if let (Some(tx), Some(ctx)) = (gui_tx.clone(), egui_ctx.clone()) {
        let stop_v = stop.clone();
        let queue_v = primary_video_queue.clone();
        let slot_cell_v = slot_cell.clone();
        let initial_slot = slot_idx;
        decoder_active = true;
        thread::spawn(move || {
            run_h264_native_decoder(
                stop_v,
                queue_v,
                tx,
                ctx,
                RemoteVideoKey::Primary {
                    slot_cell: slot_cell_v,
                    initial_slot,
                },
            );
        });
    }
    let gui_tx_extra = gui_tx.clone();
    let egui_ctx_extra = egui_ctx.clone();
    let mut camera_guard = CameraLoopGuard::new();
    let mut camera_handover_since: Option<std::time::Instant> = None;
    let mut primary_video_ingress = ctdozlite_native_video_ingress::ingress::VideoIngress::new();
    let host = cpal::default_host();
    let mut applied_device_gen = call_device_generation();
    let mut current_mic = selected_mic_device();
    let mut current_speaker = selected_speaker_device();

    let input_buf: Arc<Mutex<BoundedAudioBuffer>> = Arc::new(Mutex::new(
        BoundedAudioBuffer::new(CAPTURE_MAX_SAMPLES, CAPTURE_TARGET_SAMPLES),
    ));
    let output_buf: Arc<Mutex<BoundedAudioBuffer>> = Arc::new(Mutex::new(
        BoundedAudioBuffer::new(PLAYBACK_MAX_SAMPLES, PLAYBACK_TARGET_SAMPLES),
    ));

    let mut degraded_no_mic = false;
    let mut degraded_no_speaker = false;
    let (mut input_stream, in_rate, in_channels) = match find_input_device(&host, &current_mic)
        .or_else(|| host.default_input_device())
    {
        Some(dev) => {
            let actual_mic = dev.name().map(|n| n.trim().to_string()).unwrap_or_default();
            match open_mic_stream(&dev, &input_buf) {
                Ok((stream, rate, channels)) => {
                    current_mic = actual_mic;
                    (Some(stream), rate, channels)
                }
                Err(e) => {
                    degraded_no_mic = true;
                    current_mic = String::new();
                    eprintln!("media: microphone unavailable, continuing silent: {e}");
                    crate::voip_log::line(
                        "CALL",
                        format!("media degraded: microphone unavailable ({e})"),
                    );
                    (None, SAMPLE_RATE, 1)
                }
            }
        }
        None => {
            degraded_no_mic = true;
            current_mic = String::new();
            eprintln!("media: no input device, continuing silent");
            crate::voip_log::line("CALL", "media degraded: no input device");
            (None, SAMPLE_RATE, 1)
        }
    };
    let (mut output_stream, out_rate, out_channels) =
        match find_output_device(&host, &current_speaker).or_else(|| host.default_output_device())
        {
            Some(dev) => {
                let actual_speaker = dev.name().map(|n| n.trim().to_string()).unwrap_or_default();
                match open_speaker_stream(&dev, &output_buf) {
                    Ok((stream, rate, channels)) => {
                        current_speaker = actual_speaker;
                        (Some(stream), rate, channels)
                    }
                    Err(e) => {
                        degraded_no_speaker = true;
                        current_speaker = String::new();
                        eprintln!("media: speaker unavailable, continuing muted: {e}");
                        crate::voip_log::line(
                            "CALL",
                            format!("media degraded: speaker unavailable ({e})"),
                        );
                        (None, SAMPLE_RATE, 1)
                    }
                }
            }
            None => {
                degraded_no_speaker = true;
                current_speaker = String::new();
                eprintln!("media: no output device, continuing muted");
                crate::voip_log::line("CALL", "media degraded: no output device");
                (None, SAMPLE_RATE, 1)
            }
        };

    let mut encoder = match Encoder::new(SAMPLE_RATE, OpusChannels::Mono, opus::Application::Voip) {
        Ok(mut e) => {
            let _ = e.set_bitrate(opus::Bitrate::Bits(24_000));
            let _ = e.set_complexity(5);
            let _ = e.set_inband_fec(true);
            let _ = e.set_packet_loss_perc(10);
            e
        }
        Err(e) => {
            eprintln!("media: encoder err {e}");
            if let Some(tx) = startup_tx.take() {
                let _ = tx.send(Err(format!("encoder err {e}")));
            }
            return;
        }
    };
    if let Err(e) = Decoder::new(SAMPLE_RATE, OpusChannels::Mono) {
        eprintln!("media: decoder err {e}");
        if let Some(tx) = startup_tx.take() {
            let _ = tx.send(Err(format!("decoder err {e}")));
        }
        return;
    }
    if let Some(tx) = startup_tx.take() {
        let _ = tx.send(Ok(MediaStartup {
            no_microphone: degraded_no_mic,
            no_speaker: degraded_no_speaker,
        }));
    }
    let audio_clock_rate = codecs.audio_clock_rate();
    let mut audio_streams: HashMap<u32, AudioStreamState> = HashMap::new();

    let mut seq: u16 = 0;
    let mut ts: u32 = 0;
    let ssrc = if from_uid_u32 != 0 {
        from_uid_u32
    } else {
        0x5A41_4C4F
    };
    let rtp_sock_addr = rtp_addr.parse::<std::net::SocketAddr>().ok();
    let rtcp_sock_addr = rtcp_addr.parse::<std::net::SocketAddr>().ok();
    let expected_peer_addrs = resolve_relay_peer_addrs(&rtp_addr, &rtcp_addr);
    let call_started_at = std::time::Instant::now();
    let mut last_rtcp = call_started_at - Duration::from_secs(1);
    let mut last_nego = call_started_at - Duration::from_secs(2);
    let mut last_twcc_fb = call_started_at;
    let mut last_inbox_cut = call_started_at;
    let mut last_rtp_tx = std::time::Instant::now();
    let mut last_video_tx = std::time::Instant::now();
    let mut vid_seq: u16 = 0;
    let mut vid_ts: u32 = 0;
    let mut vid_frame_no: u32 = 0;
    discard_rtcp_inbox_older_than(RTCP_INBOX_STALE_AFTER);
    if slot_assigned {
        clear_peer_bridge_audio(slot_idx);
    }
    if let Ok(mut b) = input_buf.lock() {
        b.clear();
    }
    if let Ok(mut b) = output_buf.lock() {
        b.clear();
    }
    let (flushed_stale_pkts, mut startup_ctrl) =
        drain_stale_udp_packets(udp_rtp_sock.as_deref(), &expected_peer_addrs);
    let mut rx_audio = PerSsrcRxStats::new(SAMPLE_RATE, AUDIO_JB_MAX_STREAMS);
    let mut rx_video = PerSsrcRxStats::new(90_000, EXTRA_VIDEO_STREAM_MAX + 1);
    let mut peer_ssrc: u32 = 0;
    let mut video_ssrc: u32 = 0;
    let mut logged_pli_target: u32 = 0;
    let mut logged_unsupported_pts: std::collections::BTreeSet<u8> = std::collections::BTreeSet::new();
    let mut last_peer_audio_sr: Option<(u32, std::time::Instant)> = None;
    let mut last_peer_video_sr: Option<(u32, std::time::Instant)> = None;
    let mut audio_pkts_tx: u32 = 0;
    let mut audio_octets_tx: u32 = 0;
    let mut twcc_tx_seq: u16 = 1;
    let mut audio_nack_cache = AudioNackCache::new();
    let mut video_nack_cache = AudioNackCache::with_capacity(VIDEO_NACK_CACHE_SIZE);
    let mut twcc_rx = TwccFeedbackTracker::new();
    let mut nack_rx: u32 = 0;
    let mut nack_rtx: u32 = 0;
    let mut video_nack_rx: u32 = 0;
    let mut video_nack_rtx: u32 = 0;
    let mut twcc_fb_sent: u32 = 0;
    let mut vid_pkts_tx: u32 = 0;
    let mut vid_octets_tx: u32 = 0;
    let mut wl = crate::voip_log::WireLog::new();
    // Send outcome counters + longest main-loop stall, reported as `TXST` every 5 s.
    let mut txs = TxStats::default();
    let mut last_txst = std::time::Instant::now();
    let mut last_participant_snapshot: Vec<CallParticipant> = Vec::new();
    let mut last_participant_emit = std::time::Instant::now();
    let mut last_iter = std::time::Instant::now();
    let mut max_loop_gap = Duration::ZERO;
    // Peer video that cannot be decoded yet (no SPS/IDR seen) or has a hole -> we ask for a keyframe (PLI).
    // `video_synced` is set by the decoder feeder when the first SPS/IDR access unit arrives.
    let mut pli_gap = false;
    let mut pli_sent: u32 = 0;
    let mut vsr_sent: u32 = 0;
    let mut vsr_real_blocks: u32 = 0;
    let mut vsr_zero_blocks: u32 = 0;
    let mut last_logged_vsr_target: Option<u32> = None;
    let mut last_pli = std::time::Instant::now() - Duration::from_secs(10);
    let mut last_keyframe_request: Option<std::time::Instant> = None;
    let mut logged_relay_token_mismatches: std::collections::BTreeSet<u32> =
        std::collections::BTreeSet::new();
    crate::voip_log::line(
        "CALL",
        format!(
            "media start rtp={rtp_addr} rtcp={rtcp_addr} video={} caller={is_caller} relay_token={} tx_video_pt={VIDEO_PT} tx_frag_pt={VIDEO_PT_FRAG} video_format=annexb-au tx_audio_pt=112 rx_audio_pt={} rx_audio_pts={:?} rx_video_pts={:?} negotiated={} max_payload={RTP_MAX_PAYLOAD} in_rate={in_rate} in_ch={in_channels} out_rate={out_rate} out_ch={out_channels} flushed_stale={flushed_stale_pkts} degraded_no_mic={degraded_no_mic} degraded_no_speaker={degraded_no_speaker}",
                is_video.load(Ordering::Relaxed),
            relay_token.load(Ordering::Relaxed) != 0,
            codecs.audio_pt,
            codecs.audio_pts,
            codecs.video_pts,
            codecs.negotiated
        ),
    );
    let vid_ssrc = ssrc;
    let srtp_ctx: Option<SrtpContext> = GROUP_SRTP_KEY
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .and_then(|(k, no_seq)| SrtpContext::from_ascii_key(&k, no_seq));
    let mut recent_vid_seqs: std::collections::VecDeque<(u32, u16)> =
        std::collections::VecDeque::with_capacity(64);
    let mut nego_seq: u32 = 1;
    let mut last_cam_idr: Option<Vec<u8>> = None;
    let mut outbound_cam_queue = OutboundVideoQueue::new(32);
    let mut sent_first_live_idr = false;
    let mut logged_first_cam_tx = false;
    let mut last_shared_cam_seq: u64 = shared_cam_seq_snapshot();
    let mut primary_video_ssrc: u32 = 0;
    let mut primary_audio_ssrc: u32 = 0;
    let mut last_primary_vid_rx: Option<(std::time::Instant, String)> = None;
    let mut extra_vid_streams: Vec<ExtraVideoStream> = Vec::new();
    let mut extra_exhausted_logged: std::collections::HashSet<u32> =
        std::collections::HashSet::new();
    let mut room_partners: Vec<u32> = Vec::new();
    let mut tx_layer_byte: u8 = 0x00;
    let mut adaptation = SenderAdaptation::new();
    let mut applied_profile = adaptation.profile();
    reset_video_targets_to_level0();
    let mut call_apm = CallApm::new();
    call_apm.set_stream_delay_ms(apm_stream_delay_estimate(&output_buf));
    let mut last_adapt_sample = std::time::Instant::now();
    let mut adapt_have_rr = false;
    let mut adapt_rr_loss_max: f32 = 0.0;
    let mut adapt_rr_jitter_max: f32 = 0.0;
    let mut adapt_twcc_lost: u32 = 0;
    let mut adapt_twcc_total: u32 = 0;
    let mut adapt_remb_bps: Option<u32> = None;
    if partner_uid_u32 != 0 && partner_uid_u32 != from_uid_u32 {
        room_partners.push(partner_uid_u32);
    }
    let mut primary_tap_key = remote_video_texture_key(slot_idx);

    while !stop.load(Ordering::Relaxed) {
        let relay_token = relay_token.load(Ordering::Relaxed);
        let cell_slot = slot_cell
            .as_ref()
            .map(|cell| cell.load(Ordering::Relaxed))
            .unwrap_or(slot_idx);
        if cell_slot == u16::MAX {
            if slot_assigned {
                crate::voip_log::line(
                    "CALL",
                    format!("media slot {slot_idx} paused while the renumber sentinel is set"),
                );
                slot_assigned = false;
            }
        } else if !slot_assigned || cell_slot != slot_idx {
            crate::voip_log::line(
                "CALL",
                format!("media slot renumbered {slot_idx} -> {cell_slot}"),
            );
            slot_idx = cell_slot;
            slot_assigned = true;
            slot_generation = begin_media_generation(cell_slot);
            clear_peer_bridge_audio(cell_slot);
            primary_tap_key = remote_video_texture_key(cell_slot);
        }
        let owns_primary = slot_assigned && slot_owns_primary_resources(slot_idx);
        match camera_guard.step(owns_primary) {
            CameraLane::Mine(generation) => {
                camera_handover_since = None;
                if camera_guard.spawned != Some(generation) {
                    clear_shared_cam();
                    let spawned = if native_camera_capture_enabled() {
                        spawn_native_camera_capture_thread(
                            stop.clone(),
                            cam_enabled.clone(),
                            want_keyframe.clone(),
                            cam_au_tx.clone(),
                            gui_tx.clone(),
                            egui_ctx.clone(),
                            generation,
                        )
                    } else {
                        spawn_camera_capture_thread(
                            stop.clone(),
                            cam_enabled.clone(),
                            want_keyframe.clone(),
                            cam_au_tx.clone(),
                            gui_tx.clone(),
                            egui_ctx.clone(),
                            generation,
                        )
                    };
                    match spawned {
                        Ok(()) => camera_guard.mark_spawned(generation),
                        Err(error) => {
                            crate::voip_log::line(
                                "VCAM",
                                format!("camera capture thread spawn failed: {error}"),
                            );
                            camera_guard.abandon(generation);
                        }
                    }
                }
            }
            CameraLane::Handover => {
                let since = *camera_handover_since.get_or_insert_with(|| {
                    crate::voip_log::line(
                        "VCAM",
                        format!(
                            "camera handover: slot {slot_idx} waits for the previous capture thread"
                        ),
                    );
                    std::time::Instant::now()
                });
                if since.elapsed() >= CAMERA_HANDOVER_TIMEOUT {
                    camera_handover_since = Some(std::time::Instant::now());
                    let outcome = camera_force_handover();
                    crate::voip_log::line(
                        "VCAM",
                        format!(
                            "camera handover stalled {} ms; {}",
                            since.elapsed().as_millis(),
                            match outcome {
                                CaptureKillOutcome::Killed =>
                                    "killed the previous capture child",
                                CaptureKillOutcome::Failed =>
                                    "failed to kill the previous capture child",
                                CaptureKillOutcome::NoChild => "no capture child to kill",
                            }
                        ),
                    );
                }
            }
            CameraLane::Idle => camera_handover_since = None,
        }
        let mut apm_device_changed = false;
        if let Some((gen, req)) = take_call_device_request(applied_device_gen) {
            applied_device_gen = gen;
            if req.mic != current_mic {
                let dev = find_input_device(&host, &req.mic).or_else(|| {
                    if req.mic.trim().is_empty() {
                        host.default_input_device()
                    } else {
                        None
                    }
                });
                match dev {
                    Some(dev) => {
                        let actual_mic =
                            dev.name().map(|n| n.trim().to_string()).unwrap_or_default();
                        match open_mic_stream(&dev, &input_buf) {
                            Ok((stream, rate, channels)) => {
                                input_stream = Some(stream);
                                degraded_no_mic = false;
                                current_mic = if actual_mic.is_empty() {
                                    req.mic.clone()
                                } else {
                                    actual_mic
                                };
                                apm_device_changed = true;
                                crate::voip_log::line(
                                    "CALL",
                                    format!("mic switched dev={} rate={rate} ch={channels}", req.mic),
                                );
                            }
                            Err(e) => {
                                set_selected_mic_device(&current_mic);
                                notify_call_status(
                                    &gui_tx_extra,
                                    &egui_ctx_extra,
                                    format!("⚠️ Không chuyển được Micro: {e}"),
                                );
                            }
                        }
                    }
                    None => {
                        set_selected_mic_device(&current_mic);
                        notify_call_status(
                            &gui_tx_extra,
                            &egui_ctx_extra,
                            format!("⚠️ Không tìm thấy Micro '{}'", req.mic),
                        );
                    }
                }
            }
            if req.speaker != current_speaker {
                let dev = find_output_device(&host, &req.speaker).or_else(|| {
                    if req.speaker.trim().is_empty() {
                        host.default_output_device()
                    } else {
                        None
                    }
                });
                match dev {
                    Some(dev) => {
                        let actual_speaker =
                            dev.name().map(|n| n.trim().to_string()).unwrap_or_default();
                        match open_speaker_stream(&dev, &output_buf) {
                            Ok((stream, rate, channels)) => {
                                output_stream = Some(stream);
                                degraded_no_speaker = false;
                                current_speaker = if actual_speaker.is_empty() {
                                    req.speaker.clone()
                                } else {
                                    actual_speaker
                                };
                                apm_device_changed = true;
                                crate::voip_log::line(
                                    "CALL",
                                    format!(
                                        "speaker switched dev={} rate={rate} ch={channels}",
                                        req.speaker
                                    ),
                                );
                            }
                            Err(e) => {
                                set_selected_speaker_device(&current_speaker);
                                notify_call_status(
                                    &gui_tx_extra,
                                    &egui_ctx_extra,
                                    format!("⚠️ Không chuyển được Loa: {e}"),
                                );
                            }
                        }
                    }
                    None => {
                        set_selected_speaker_device(&current_speaker);
                        notify_call_status(
                            &gui_tx_extra,
                            &egui_ctx_extra,
                            format!("⚠️ Không tìm thấy Loa '{}'", req.speaker),
                        );
                    }
                }
            }
        }
        if apm_device_changed {
            call_apm = CallApm::new();
            call_apm.set_stream_delay_ms(apm_stream_delay_estimate(&output_buf));
        }
        discard_queued_playback_without_speaker(&output_buf, output_stream.is_some());
        let mut frame: Vec<f32> = input_buf
            .lock()
            .ok()
            .and_then(|mut b| b.pop_frame(FRAME_SAMPLES))
            .unwrap_or_default();
        if frame.is_empty() && last_rtp_tx.elapsed() >= Duration::from_millis(30) {
            frame = vec![0.0_f32; FRAME_SAMPLES];
        }
        if frame.len() == FRAME_SAMPLES {
            last_rtp_tx = std::time::Instant::now();
            let muted = mic_muted.load(Ordering::Relaxed);
            let gain = (MIC_GAIN_PERCENT.load(Ordering::Relaxed) as f32 / 100.0).clamp(0.0, 2.0);
            let mut bridge_frame = [0.0f32; FRAME_SAMPLES];
            let has_bridge =
                slot_assigned && take_peer_bridge_audio(slot_idx, &mut bridge_frame);
            let mix_bridge = bridge_mix_allowed(muted, gain, slot_assigned, has_bridge);
            if mix_bridge {
                call_apm.push_bridge_render(&bridge_frame);
            }
            call_apm.process_frame(&mut frame);
            let mut peak = 0.0_f32;
            if muted || gain <= 0.001 {
                frame.fill(0.0);
            } else {
                for s in &mut frame {
                    *s = (*s * gain).clamp(-1.0, 1.0);
                    peak = peak.max(s.abs());
                }
            }
            MIC_LEVEL_PERMILLE.store((peak * 1000.0).clamp(0.0, 1000.0) as u32, Ordering::Relaxed);
            if mix_bridge {
                for (s, b) in frame.iter_mut().zip(bridge_frame.iter()) {
                    *s = (*s + *b).clamp(-1.0, 1.0);
                }
            }
            let mut out = vec![0u8; 4000];
            match encoder.encode_float(&frame, &mut out) {
                Ok(n) => {
                    let is_group_sfu = rtp_addr.ends_with(":3000") || rtcp_addr.ends_with(":3500");
                    let mut rtp_pkt = if is_group_sfu {
                        build_group_audio_rtp_packet(112, seq, ts, ssrc, ntp_now(), &out[..n])
                    } else {
                        let pkt = build_rtp_packet_with_twcc(
                            112,
                            seq == 0,
                            seq,
                            ts,
                            ssrc,
                            twcc_tx_seq,
                            &out[..n],
                        );
                        twcc_tx_seq = twcc_tx_seq.wrapping_add(1);
                        pkt
                    };
                    if is_group_sfu {
                        if let Some(ref srtp) = srtp_ctx {
                            srtp.crypt_rtp_packet(&mut rtp_pkt);
                        }
                    }
                    audio_pkts_tx = audio_pkts_tx.wrapping_add(1);
                    audio_octets_tx = audio_octets_tx.wrapping_add(n as u32);

                    if let (Some(tsock), Some(target)) = (&udp_rtp_sock, rtp_sock_addr) {
                        if relay_token != 0 {
                            let type_byte: u8 = 0x03;
                            let mut wire = Vec::with_capacity(5 + rtp_pkt.len());
                            wire.push(type_byte);
                            wire.extend_from_slice(&relay_token.to_le_bytes());
                            wire.extend_from_slice(&rtp_pkt);
                            send_dgram(tsock, &wire, target, &mut txs);
                            wl.rtp(">", type_byte, wire.len(), &rtp_addr, &rtp_pkt);
                            audio_nack_cache.insert(seq, wire);
                        } else {
                            send_dgram(tsock, &rtp_pkt, target, &mut txs);
                            wl.rtp(">", rtp_pkt[0], rtp_pkt.len(), &rtp_addr, &rtp_pkt);
                            audio_nack_cache.insert(seq, rtp_pkt);
                        }
                    } else if let Some(fsock) = &fallback_sock {
                        let _ = fsock.send_to(&rtp_pkt, &rtp_addr);
                        audio_nack_cache.insert(seq, rtp_pkt);
                    }
                    seq = seq.wrapping_add(1);
                    ts = ts.wrapping_add(FRAME_SAMPLES as u32);
                }
                Err(e) => eprintln!("media: encode err {e}"),
            }
        }

        let cam_on = cam_enabled.load(Ordering::Relaxed);
        if !cam_on {
            while cam_au_rx.try_recv().is_ok() {}
            outbound_cam_queue.clear();
            last_cam_idr = None;
            sent_first_live_idr = false;
            logged_first_cam_tx = false;
        }
        if video_path_active(is_video.load(Ordering::Relaxed), cam_on) {
            if cam_on {
                while let Ok(au) = cam_au_rx.try_recv() {
                    let keyframe = au_has_idr(&au);
                    if keyframe {
                        last_cam_idr = Some(au.clone());
                    }
                    video_fanout.publish(FanoutVideoAu {
                        stream_key: "call_local_video".to_string(),
                        data: Arc::new(au.clone()),
                        keyframe,
                        seq: cam_au_seq,
                        ts: vid_ts,
                    });
                    cam_au_seq = cam_au_seq.wrapping_add(1);
                    outbound_cam_queue.push(au);
                }
                if !owns_primary && outbound_cam_queue.is_empty() {
                    let mut shared_au: Option<Vec<u8>> = None;
                    let expected_generation = current_camera_owner_generation();
                    if let Ok(sh) = SHARED_CAM_H264.lock() {
                        if let Some(idr) = shared_cam_current_idr(&sh, expected_generation) {
                            last_cam_idr = Some(idr);
                        }
                        if let Some(au) =
                            shared_cam_pull(&sh, expected_generation, last_shared_cam_seq)
                        {
                            last_shared_cam_seq = sh.0;
                            shared_au = Some(au);
                        }
                    }
                    if let Some(au) = shared_au {
                        let keyframe = au_has_idr(&au);
                        if keyframe {
                            last_cam_idr = Some(au.clone());
                        }
                        video_fanout.publish(FanoutVideoAu {
                            stream_key: "call_local_video".to_string(),
                            data: Arc::new(au.clone()),
                            keyframe,
                            seq: cam_au_seq,
                            ts: vid_ts,
                        });
                        cam_au_seq = cam_au_seq.wrapping_add(1);
                        outbound_cam_queue.push(au);
                    }
                }
            }
            let adapt_on = call_adaptation_enabled();
            let video_tx_allowed = !adapt_on || applied_profile.video_tx;
            let video_interval = Duration::from_millis(video_tx_interval_ms(
                adapt_on,
                applied_profile.video_fps,
            ));
            let vid_elapsed = last_video_tx.elapsed();
            let live_au = if !video_tx_allowed {
                while let Ok(au) = cam_au_rx.try_recv() {
                    if au_has_idr(&au) {
                        last_cam_idr = Some(au);
                    }
                }
                outbound_cam_queue.clear();
                None
            } else if cam_on && vid_elapsed >= video_interval {
                outbound_cam_queue.pop_next()
            } else {
                None
            };
            if outbound_cam_queue.take_keyframe_request() {
                let granted = request_keyframe_restart(
                    &want_keyframe,
                    &mut last_keyframe_request,
                    std::time::Instant::now(),
                );
                crate::voip_log::line(
                    "VCAM",
                    format!(
                        "outbound video queue dropped stale frames dropped_stale={} awaiting_idr={} keyframe_granted={}",
                        outbound_cam_queue.dropped_stale(),
                        outbound_cam_queue.awaiting_idr(),
                        granted as u8
                    ),
                );
            }
            let au_opt = next_outbound_video_au(live_au, &mut sent_first_live_idr);

            if let Some(au_bytes) = au_opt {
                last_video_tx = std::time::Instant::now();
                let is_group_sfu = rtp_addr.ends_with(":3000") || rtcp_addr.ends_with(":3500");
                let payloads = packetize_zalo_au(&au_bytes, RTP_MAX_PAYLOAD);
                let last = payloads.len().saturating_sub(1);
                let pic_id = (vid_frame_no as u16).wrapping_add(1);
                let cur_ntp = ntp_now();
                let would_block_before = txs.would_block;
                let mut sent_frags = 0usize;
                for (i, (vpt, payload)) in payloads.iter().enumerate() {
                    let mut vpkt = if is_group_sfu {
                        build_group_video_rtp_packet(
                            *vpt,
                            i == last,
                            vid_seq,
                            vid_ts,
                            vid_ssrc,
                            pic_id,
                            tx_layer_byte,
                            cur_ntp,
                            payload,
                        )
                    } else {
                        let pkt = build_rtp_packet_with_twcc(
                            *vpt,
                            i == last,
                            vid_seq,
                            vid_ts,
                            vid_ssrc,
                            twcc_tx_seq,
                            payload,
                        );
                        twcc_tx_seq = twcc_tx_seq.wrapping_add(1);
                        pkt
                    };
                    if is_group_sfu {
                        if let Some(ref srtp) = srtp_ctx {
                            srtp.crypt_rtp_packet(&mut vpkt);
                        }
                    }
                    let pkt_seq = vid_seq;
                    vid_seq = vid_seq.wrapping_add(1);
                    vid_pkts_tx = vid_pkts_tx.wrapping_add(1);
                    vid_octets_tx = vid_octets_tx.wrapping_add(payload.len() as u32);
                    if let (Some(tsock), Some(target)) = (&udp_rtp_sock, rtp_sock_addr) {
                        if relay_token != 0 {
                            let type_byte: u8 = 0x0D;
                            let mut wire = Vec::with_capacity(5 + vpkt.len());
                            wire.push(type_byte);
                            wire.extend_from_slice(&relay_token.to_le_bytes());
                            wire.extend_from_slice(&vpkt);
                            send_dgram(tsock, &wire, target, &mut txs);
                            wl.rtp(">", type_byte, wire.len(), &rtp_addr, &vpkt);
                            video_nack_cache.insert(pkt_seq, wire);
                        } else {
                            send_dgram(tsock, &vpkt, target, &mut txs);
                            wl.rtp(">", vpkt[0], vpkt.len(), &rtp_addr, &vpkt);
                            video_nack_cache.insert(pkt_seq, vpkt);
                        }
                    }
                    sent_frags += 1;
                    if txs.would_block > would_block_before {
                        break;
                    }
                }
                if txs.would_block > would_block_before {
                    let granted = request_keyframe_restart(
                        &want_keyframe,
                        &mut last_keyframe_request,
                        std::time::Instant::now(),
                    );
                    crate::voip_log::line(
                        "VCAM",
                        format!(
                            "outbound video AU aborted after send WouldBlock sent_frags={} frags={} bytes={} would_block={} keyframe_granted={}",
                            sent_frags,
                            payloads.len(),
                            au_bytes.len(),
                            txs.would_block,
                            granted as u8
                        ),
                    );
                }
                if cam_on && last_cam_idr.is_some() && !logged_first_cam_tx {
                    logged_first_cam_tx = true;
                    crate::voip_log::line(
                        "VCAM",
                        format!(
                            "first live video AU sent seq={} bytes={} frags={} idr={}",
                            vid_seq.wrapping_sub(payloads.len() as u16),
                            au_bytes.len(),
                            payloads.len(),
                            au_has_idr(&au_bytes)
                        ),
                    );
                }
                vid_frame_no = vid_frame_no.wrapping_add(1);
                let ts_step = ((vid_elapsed.as_millis() as u64).clamp(15, 200) as u32).saturating_mul(90);
                vid_ts = vid_ts.wrapping_add(ts_step);
            }
        }
        if last_rtcp.elapsed() >= RTCP_SR_INTERVAL {
            last_rtcp = std::time::Instant::now();
            if let (Some(ref rtcp_s), Some(target)) = (&udp_rtcp_sock, rtcp_sock_addr) {
                let (aud_lsr, aud_dlsr) = match last_peer_audio_sr {
                    Some((m, at)) => (m, (at.elapsed().as_secs_f64() * 65536.0) as u32),
                    None => (0, 0),
                };
                let (vid_lsr, vid_dlsr) = match last_peer_video_sr {
                    Some((m, at)) => (m, (at.elapsed().as_secs_f64() * 65536.0) as u32),
                    None => (0, 0),
                };
                let mut pkts: Vec<(u8, Vec<u8>)> = Vec::new();
                let aud_rtcp = build_audio_rtcp_sr_sdes(
                    ssrc,
                    ntp_now(),
                    ts,
                    audio_pkts_tx,
                    audio_octets_tx,
                    audio_report_target(primary_audio_ssrc)
                        .and_then(|ssrc| rx_audio.block(ssrc, aud_lsr, aud_dlsr)),
                );
                pkts.push((0x05, aud_rtcp));
                if video_path_active(
                    is_video.load(Ordering::Relaxed),
                    cam_enabled.load(Ordering::Relaxed),
                ) {
                    let video_report_ssrc = video_report_target(primary_video_ssrc, video_ssrc);
                    let had_video_stats =
                        video_report_ssrc.is_some_and(|ssrc| rx_video.started_for(ssrc));
                    let block = video_report_ssrc
                        .and_then(|ssrc| rx_video.report_block(ssrc, vid_lsr, vid_dlsr));
                    let pkt = build_video_rtcp_report(
                        vid_ssrc,
                        ntp_now(),
                        vid_ts,
                        vid_pkts_tx,
                        vid_octets_tx,
                        block,
                        video_report_ssrc.map(|ssrc| (ssrc, VIDEO_REMB_BITRATE_BPS)),
                    );
                    vsr_sent = vsr_sent.wrapping_add(1);
                    if block.is_some() {
                        if had_video_stats {
                            vsr_real_blocks = vsr_real_blocks.wrapping_add(1);
                        } else {
                            vsr_zero_blocks = vsr_zero_blocks.wrapping_add(1);
                        }
                    }
                    if vsr_sent == 1
                        || vsr_sent.is_multiple_of(VIDEO_SR_LOG_EVERY)
                        || video_report_ssrc != last_logged_vsr_target
                    {
                        last_logged_vsr_target = video_report_ssrc;
                        crate::voip_log::line(
                            "VSR",
                            format!(
                                "sr={vsr_sent} interval_ms={} target={:#010x} real_blocks={vsr_real_blocks} zero_blocks={vsr_zero_blocks} video_ssrc={video_ssrc:#010x} primary_video_ssrc={primary_video_ssrc:#010x} peer_ssrc={peer_ssrc:#010x}",
                                RTCP_SR_INTERVAL.as_millis(),
                                video_report_ssrc.unwrap_or(0)
                            ),
                        );
                    }
                    pkts.push((0x0F, pkt));
                }
                if video_path_active(
                    is_video.load(Ordering::Relaxed),
                    cam_enabled.load(Ordering::Relaxed),
                ) && relay_token != 0
                    && last_nego.elapsed() >= Duration::from_secs(2)
                {
                    last_nego = std::time::Instant::now();
                    if let (Some(tsock), Some(rtarget)) = (&udp_rtp_sock, rtp_sock_addr) {
                        let nego_pkt = build_zrtp_incall_negotiate_packet(
                            partner_uid_u32,
                            relay_token,
                            nego_seq,
                        );
                        nego_seq = nego_seq.wrapping_add(1);
                        send_dgram(tsock, &nego_pkt, rtarget, &mut txs);
                        if rtp_addr.ends_with(":3000") || rtcp_addr.ends_with(":3500") {
                            let lay_pkt = crate::call::build_zrtp_group_video_layers_packet(
                                from_uid_u32,
                                relay_token,
                                nego_seq,
                            );
                            nego_seq = nego_seq.wrapping_add(1);
                            send_dgram(tsock, &lay_pkt, rtarget, &mut txs);
                            if !room_partners.is_empty() {
                                let sub_pkt = crate::call::build_zrtp_group_subscribe_video_packet(
                                    from_uid_u32,
                                    relay_token,
                                    nego_seq,
                                    &room_partners,
                                );
                                nego_seq = nego_seq.wrapping_add(1);
                                send_dgram(tsock, &sub_pkt, rtarget, &mut txs);
                            }
                        }
                    }
                }
                let rtcp_sender = udp_rtp_sock.as_ref().unwrap_or(rtcp_s);
                for (rtcp_type, rtcp_pkt) in pkts {
                    if relay_token != 0 {
                        let mut wire = Vec::with_capacity(5 + rtcp_pkt.len());
                        wire.push(rtcp_type);
                        wire.extend_from_slice(&relay_token.to_le_bytes());
                        wire.extend_from_slice(&rtcp_pkt);
                        send_dgram(rtcp_sender, &wire, target, &mut txs);
                        if let Some(rtarget) = rtp_sock_addr {
                            if rtarget != target {
                                send_dgram(rtcp_sender, &wire, rtarget, &mut txs);
                            }
                        }
                        wl.rtcp(
                            ">",
                            crate::voip_log::Via::RtcpSock,
                            rtcp_type,
                            wire.len(),
                            &rtcp_addr,
                            &rtcp_pkt,
                        );
                    } else {
                        send_dgram(rtcp_sender, &rtcp_pkt, target, &mut txs);
                        wl.rtcp(
                            ">",
                            crate::voip_log::Via::RtcpSock,
                            rtcp_pkt[0],
                            rtcp_pkt.len(),
                            &rtcp_addr,
                            &rtcp_pkt,
                        );
                    }
                }
            }
        }
        let is_group_sfu_now = rtp_addr.ends_with(":3000") || rtcp_addr.ends_with(":3500");
        if !is_group_sfu_now
            && last_twcc_fb.elapsed() >= Duration::from_millis(200)
            && twcc_rx.has_pending()
            && peer_ssrc != 0
        {
            last_twcc_fb = std::time::Instant::now();
            if let Some(fb_pkt) = twcc_rx.build_feedback(ssrc, peer_ssrc) {
                if let (Some(ref rtcp_s), Some(target)) = (&udp_rtcp_sock, rtcp_sock_addr) {
                    let rtcp_sender = udp_rtp_sock.as_ref().unwrap_or(rtcp_s);
                    if relay_token != 0 {
                        let mut wire = Vec::with_capacity(5 + fb_pkt.len());
                        wire.push(0x05);
                        wire.extend_from_slice(&relay_token.to_le_bytes());
                        wire.extend_from_slice(&fb_pkt);
                        send_dgram(rtcp_sender, &wire, target, &mut txs);
                        if let Some(rtarget) = rtp_sock_addr {
                            if rtarget != target {
                                send_dgram(rtcp_sender, &wire, rtarget, &mut txs);
                            }
                        }
                        wl.rtcp(
                            ">",
                            crate::voip_log::Via::RtcpSock,
                            0x05,
                            wire.len(),
                            &rtcp_addr,
                            &fb_pkt,
                        );
                    } else {
                        send_dgram(rtcp_sender, &fb_pkt, target, &mut txs);
                        wl.rtcp(
                            ">",
                            crate::voip_log::Via::RtcpSock,
                            fb_pkt[0],
                            fb_pkt.len(),
                            &rtcp_addr,
                            &fb_pkt,
                        );
                    }
                    twcc_fb_sent = twcc_fb_sent.wrapping_add(1);
                }
            }
        }

        if last_inbox_cut.elapsed() >= RTCP_INBOX_CUT_INTERVAL {
            last_inbox_cut = std::time::Instant::now();
            discard_rtcp_inbox_older_than(RTCP_INBOX_LIVE_STALE_AFTER);
        }
        let ingress_owner = ingress_slot_ready(slot_cell.as_ref(), slot_idx, slot_assigned)
            && media_generation_is_current(slot_idx, slot_generation);
        let mut incoming_dgrams: Vec<(crate::voip_log::Via, String, Vec<u8>)> = Vec::new();
        if ingress_owner {
            incoming_dgrams.extend(
                startup_ctrl
                    .drain(..)
                    .map(|(peer_s, w)| (crate::voip_log::Via::RtpSock, peer_s, w)),
            );
            incoming_dgrams.extend(
                drain_rtcp_inbox_for_peers(slot_idx, &expected_peer_addrs)
                    .into_iter()
                    .map(|w| (crate::voip_log::Via::RtcpSock, rtcp_addr.clone(), w)),
            );
        }
        let mut buf = [0u8; 4000];
        for _ in 0..128 {
            if !ingress_owner {
                break;
            }
            let recv_info = if let Some(tsock) = &udp_rtp_sock {
                tsock.try_recv_from(&mut buf).ok()
            } else if let Some(fsock) = &fallback_sock {
                fsock.recv_from(&mut buf).ok()
            } else {
                None
            };
            let Some((n, peer)) = recv_info else {
                break;
            };
            if !relay_peer_matches(&expected_peer_addrs, peer) {
                continue;
            }
            incoming_dgrams.push((
                crate::voip_log::Via::RtpSock,
                peer.to_string(),
                buf[..n].to_vec(),
            ));
        }
        for (via, peer_s, raw_pkt) in incoming_dgrams {
            let n = raw_pkt.len();
            match relay_token_decision(relay_token, relay_header_token(&raw_pkt)) {
                RelayTokenAction::Keep => {}
                RelayTokenAction::Observe(token) => {
                    if logged_relay_token_mismatches.insert(token) {
                        crate::voip_log::line(
                            "CALL",
                            format!(
                                "inbound relay token observed while ours is unknown: rid={token} (packet kept)"
                            ),
                        );
                    }
                }
                RelayTokenAction::Mismatch(token) => {
                    if logged_relay_token_mismatches.insert(token) {
                        crate::voip_log::line(
                            "CALL",
                            format!(
                                "relay token mismatch own={relay_token} inbound={token} (packet kept)"
                            ),
                        );
                    }
                }
            }
            // Parse `CMD_ZAVI_ROOM_UPDATED` (`0x02 0x7E ... cmd=0x0032` at `0x0092B922` in `ZaloCall.exe`)
            if n >= 29
                && matches!(raw_pkt[0], 0x01 | 0x02)
                && matches!(raw_pkt[1], 0x00 | 0x7E)
                && u16::from_le_bytes([raw_pkt[18], raw_pkt[19]]) == 0x0032
            {
                if let Some(new_partners) = parse_room_update_partners(&raw_pkt) {
                    let mut added = false;
                    for p_uid in new_partners {
                        if admit_room_partner(&mut room_partners, p_uid, from_uid_u32) {
                            added = true;
                        }
                    }
                    crate::call::trace_line(
                        "ZRTP",
                        format!("CMD_ZAVI_ROOM_UPDATED partners={room_partners:?}"),
                    );
                    if (added || !room_partners.is_empty()) && relay_token != 0 {
                        if let (Some(tsock), Some(rtarget)) = (&udp_rtp_sock, rtp_sock_addr) {
                            let sub_pkt = crate::call::build_zrtp_group_subscribe_video_packet(
                                from_uid_u32,
                                relay_token,
                                nego_seq,
                                &room_partners,
                            );
                            nego_seq = nego_seq.wrapping_add(1);
                            send_dgram(tsock, &sub_pkt, rtarget, &mut txs);
                        }
                        request_keyframe_restart(
                            &want_keyframe,
                            &mut last_keyframe_request,
                            Instant::now(),
                        );
                    }
                }
                continue;
            }
            // Parse group SFU `cmd = 0x0020` control packets (`0x00924325` in `ZaloCall.exe`):
            // - `sub_cmd = 0x0C` (spatial layers announcement from a partner or our own echo)
            // - `sub_cmd = 0x0D` (video subscription request from a partner or our own echo)
            if n >= 21
                && matches!(raw_pkt[0], 0x01 | 0x02)
                && raw_pkt[1] == 0x01
                && u16::from_le_bytes([raw_pkt[18], raw_pkt[19]]) == 0x0020
            {
                let sub_cmd_20 = raw_pkt[20];
                let sender_uid =
                    u32::from_le_bytes([raw_pkt[10], raw_pkt[11], raw_pkt[12], raw_pkt[13]]);
                admit_room_partner(&mut room_partners, sender_uid, from_uid_u32);
                if sub_cmd_20 == 0x0C
                    && sender_uid != 0
                    && sender_uid != from_uid_u32
                    && relay_token != 0
                {
                    // Partner just announced video spatial layers: immediately subscribe to their video!
                    if let (Some(tsock), Some(rtarget)) = (&udp_rtp_sock, rtp_sock_addr) {
                        let sub_pkt = crate::call::build_zrtp_group_subscribe_video_packet(
                            from_uid_u32,
                            relay_token,
                            nego_seq,
                            &room_partners,
                        );
                        nego_seq = nego_seq.wrapping_add(1);
                        send_dgram(tsock, &sub_pkt, rtarget, &mut txs);
                    }
                } else if sub_cmd_20 == 0x0D && sender_uid != from_uid_u32 {
                    // Parse requested quality_id for our UID (`0x009246DD` in `ZaloCall.exe`):
                    // payload @ 21: `[u16_len][count: u8]([uid: u32 LE][quality_id: u8])*`
                    if n >= 24 {
                        let cnt = raw_pkt[23] as usize;
                        let mut off = 24usize;
                        for _ in 0..cnt {
                            if off + 5 <= n {
                                let req_uid = u32::from_le_bytes([
                                    raw_pkt[off],
                                    raw_pkt[off + 1],
                                    raw_pkt[off + 2],
                                    raw_pkt[off + 3],
                                ]);
                                let req_q = raw_pkt[off + 4];
                                off += 5;
                                if (req_uid == from_uid_u32 || cnt == 1) && req_q != 0xFF {
                                    tx_layer_byte = (req_q << 4) | (req_q & 0x0F);
                                }
                            }
                        }
                    }
                    request_keyframe_restart(
                        &want_keyframe,
                        &mut last_keyframe_request,
                        Instant::now(),
                    );
                }
                continue;
            }
            if unwrap_zalo_relay_rtp(&raw_pkt).is_none() {
                wl.unknown(via, n, &peer_s, &raw_pkt);
            }
            if let Some(inner_rtp) = unwrap_zalo_relay_rtp(&raw_pkt) {
                if matches!(inner_rtp.get(1), Some(b) if (200..=207).contains(b)) {
                    for block in crate::call::parse_rtcp_report_blocks(inner_rtp) {
                        adapt_have_rr = true;
                        adapt_rr_loss_max =
                            adapt_rr_loss_max.max(block.fraction_lost as f32 / 256.0);
                        let jitter_ms = block.jitter as f32 / (SAMPLE_RATE as f32 / 1000.0);
                        adapt_rr_jitter_max = adapt_rr_jitter_max.max(jitter_ms);
                    }
                    if let Some(tw) = crate::call::parse_rtcp_twcc_feedback(inner_rtp) {
                        adapt_twcc_lost = adapt_twcc_lost.saturating_add(tw.lost);
                        adapt_twcc_total = adapt_twcc_total.saturating_add(tw.total);
                    }
                    if let Some(bps) = crate::call::parse_rtcp_remb_bps(inner_rtp) {
                        adapt_remb_bps = Some(bps);
                    }
                    if let Some(m) = sr_middle_ntp(inner_rtp) {
                        let now_sr = std::time::Instant::now();
                        match raw_pkt[0] {
                            0x0F => last_peer_video_sr = Some((m, now_sr)),
                            0x05 => last_peer_audio_sr = Some((m, now_sr)),
                            _ => {
                                last_peer_audio_sr = Some((m, now_sr));
                                last_peer_video_sr = Some((m, now_sr));
                            }
                        }
                    }
                    if raw_pkt[0] == 0x0F {
                        if let Some(remote_video_ssrc) = rtcp_sender_ssrc(inner_rtp) {
                            if should_adopt_sr_video_ssrc(video_ssrc, remote_video_ssrc) {
                                video_ssrc = remote_video_ssrc;
                            }
                        }
                    }
                    let (expected_nack_ssrc, is_video_rtcp) = if raw_pkt[0] == 0x0F {
                        (vid_ssrc, true)
                    } else {
                        (ssrc, false)
                    };
                    let nacks = parse_rtcp_nack_seqs(inner_rtp, expected_nack_ssrc);
                    if !nacks.is_empty() {
                        let now_ms = call_started_at.elapsed().as_millis() as u64;
                        let mut resent = 0usize;
                        let (cache, rx_counter, rtx_counter, max_resend, cooldown_ms) =
                            if is_video_rtcp {
                                (
                                    &mut video_nack_cache,
                                    &mut video_nack_rx,
                                    &mut video_nack_rtx,
                                    VIDEO_NACK_MAX_RESEND_PER_PKT,
                                    VIDEO_NACK_RESEND_COOLDOWN_MS,
                                )
                            } else {
                                (
                                    &mut audio_nack_cache,
                                    &mut nack_rx,
                                    &mut nack_rtx,
                                    AUDIO_NACK_MAX_RESEND_PER_PKT,
                                    AUDIO_NACK_RESEND_COOLDOWN_MS,
                                )
                            };
                        *rx_counter = rx_counter.saturating_add(nacks.len() as u32);
                        for nseq in nacks {
                            if resent >= max_resend {
                                break;
                            }
                            if let Some(wire) = cache.take_for_resend(nseq, now_ms, cooldown_ms) {
                                if let (Some(tsock), Some(target)) =
                                    (&udp_rtp_sock, rtp_sock_addr)
                                {
                                    send_dgram(tsock, wire, target, &mut txs);
                                    *rtx_counter = rtx_counter.saturating_add(1);
                                    resent += 1;
                                } else if let Some(fsock) = &fallback_sock {
                                    let _ = fsock.send_to(wire, &rtp_addr);
                                    *rtx_counter = rtx_counter.saturating_add(1);
                                    resent += 1;
                                }
                            }
                        }
                    }
                    if wl.rtcp("<", via, raw_pkt[0], n, &peer_s, inner_rtp)
                        && request_keyframe_restart(
                            &want_keyframe,
                            &mut last_keyframe_request,
                            Instant::now(),
                        )
                    {
                        crate::call::trace_line(
                            "RTCP<",
                            format!("from={peer_s} PLI/FIR -> force IDR"),
                        );
                    }
                    continue;
                }
                let pt = inner_rtp.get(1).map(|b| b & 0x7F).unwrap_or(0);
                wl.rtp("<", raw_pkt[0], n, &peer_s, inner_rtp);
                let parsed_h = crate::voip_log::parse_rtp(inner_rtp);
                let inbound = classify_inbound_codec(&codecs, pt, raw_pkt[0]);
                if inbound == InboundCodec::Unsupported && logged_unsupported_pts.insert(pt) {
                    crate::voip_log::line(
                        "CODEC",
                        format!(
                            "codec chưa hỗ trợ: pt={pt} announced={:?} - dropping (no decoder)",
                            codecs.video_codecs
                        ),
                    );
                }
                if inbound == InboundCodec::Other
                    && codecs.negotiated
                    && codecs.has_opus()
                    && logged_unsupported_pts.insert(pt)
                {
                    crate::voip_log::line(
                        "CODEC",
                        format!(
                            "pt chưa thỏa thuận: pt={pt} audio_pts={:?} video_pts={:?} - dropping",
                            codecs.audio_pts, codecs.video_pts
                        ),
                    );
                }
                if inbound == InboundCodec::H264 {
                    if let Some(ref h) = parsed_h {
                        let key = (h.ssrc, h.seq);
                        if recent_vid_seqs.contains(&key) {
                            continue;
                        }
                        if recent_vid_seqs.len() >= 64 {
                            recent_vid_seqs.pop_front();
                        }
                        recent_vid_seqs.push_back(key);
                    }
                }
                let is_group_sfu = rtp_addr.ends_with(":3000") || rtcp_addr.ends_with(":3500");
                let rx_elapsed = call_started_at.elapsed();
                let rx_now_ms = rx_elapsed.as_millis() as u64;
                let rx_now_us = rx_elapsed.as_micros() as u64;
                if !is_group_sfu {
                    if let Some(twcc_seq) = extract_rtp_twcc_seq(inner_rtp) {
                        twcc_rx.record(twcc_seq, rx_now_us);
                    }
                }
                if let Some(ref h) = parsed_h {
                    match inbound {
                        InboundCodec::Audio => {
                            rx_audio.update(h.ssrc, h.seq, h.ts, rx_now_ms);
                            if primary_audio_ssrc == 0 {
                                primary_audio_ssrc = h.ssrc;
                            }
                            peer_ssrc = h.ssrc;
                        }
                        InboundCodec::H264 => {
                            let gap = rx_video.update(h.ssrc, h.seq, h.ts, rx_now_ms);
                            if gap && (primary_video_ssrc == 0 || h.ssrc == primary_video_ssrc) {
                                pli_gap = true;
                            }
                            peer_ssrc = h.ssrc;
                            video_ssrc = h.ssrc;
                        }
                        InboundCodec::Unsupported | InboundCodec::Other => {}
                    }
                }
                static LOGGED_RX: std::sync::atomic::AtomicUsize =
                    std::sync::atomic::AtomicUsize::new(0);
                let cnt = LOGGED_RX.fetch_add(1, Ordering::Relaxed);
                if cnt < 16 || cnt % 100 == 0 {
                    crate::call::trace_line(
                        "RTP<",
                        format!("from={peer_s} len={n} outer=0x{:02x} pt={pt}", raw_pkt[0]),
                    );
                }
                if inbound == InboundCodec::Audio {
                    let dec_payload: Option<Vec<u8>> = if is_group_sfu {
                        if let Some(ref srtp) = srtp_ctx {
                            srtp.decrypt_rtp_payload(inner_rtp)
                        } else {
                            extract_rtp_opus_payload(inner_rtp).map(|s| s.to_vec())
                        }
                    } else {
                        extract_rtp_opus_payload(inner_rtp).map(|s| s.to_vec())
                    };
                    if let (Some(payload), Some(h)) = (dec_payload.as_deref(), parsed_h.as_ref()) {
                        if let Some(st) = audio_stream_for(
                            &mut audio_streams,
                            h.ssrc,
                            codecs.audio_clock_rate_for(pt).unwrap_or(audio_clock_rate),
                        )
                        {
                            let now = Instant::now();
                            let pushed = st.jb.push(h.seq, h.ts, payload.to_vec(), now);
                            if matches!(
                                pushed,
                                AudioJitterPush::Inserted { .. }
                                    | AudioJitterPush::Reordered { .. }
                                    | AudioJitterPush::Flushed
                            ) {
                                st.last_rx = now;
                            }
                        }
                    }
                } else if inbound == InboundCodec::H264 {
                    let pkt_ssrc = parsed_h.as_ref().map(|h| h.ssrc).unwrap_or(0);
                    note_participant_video(pkt_ssrc);
                    let dec_vid_payload: Option<Vec<u8>> = if is_group_sfu {
                        if let Some(ref srtp) = srtp_ctx {
                            srtp.decrypt_rtp_payload(inner_rtp)
                        } else {
                            extract_rtp_opus_payload(inner_rtp).map(|s| s.to_vec())
                        }
                    } else {
                        extract_rtp_opus_payload(inner_rtp).map(|s| s.to_vec())
                    };
                    if video_ssrc_is_primary(primary_video_ssrc, pkt_ssrc) {
                        if pkt_ssrc != 0 {
                            primary_video_ssrc = pkt_ssrc;
                        }
                        last_primary_vid_rx =
                            Some((std::time::Instant::now(), primary_tap_key.clone()));
                        if let (Some(payload), Some(ref h)) =
                            (dec_vid_payload.as_deref(), parsed_h.as_ref())
                        {
                            if push_video_rtp_to_ingress_tapped(
                                &mut primary_video_ingress,
                                &primary_video_queue,
                                Some((&video_fanout, &primary_tap_key, &mut primary_au_seq)),
                                h.seq,
                                h.ts,
                                h.marker,
                                payload,
                            ) {
                                pli_gap = true;
                            }
                        }
                    } else if owns_primary {
                        let stream_pos = extra_vid_streams
                            .iter()
                            .position(|s| s.ssrc == pkt_ssrc);
                        let used_tex_nums: Vec<u16> =
                            extra_vid_streams.iter().map(|s| s.tex_num).collect();
                        let idx = match extra_video_admission(
                            stream_pos,
                            &used_tex_nums,
                            EXTRA_VIDEO_STREAM_MAX,
                        ) {
                            ExtraVideoAdmission::Existing(pos) => {
                                extra_exhausted_logged.remove(&pkt_ssrc);
                                Some(pos)
                            }
                            ExtraVideoAdmission::Admit(tex_num) => {
                                if let (Some(tx), Some(ctx)) =
                                    (gui_tx_extra.clone(), egui_ctx_extra.clone())
                                {
                                    let tex_key = format!("call_remote_video_{tex_num}");
                                    let tex_key_cl = tex_key.clone();
                                    let queue_n = Arc::new(
                                        ctdozlite_native_video_ingress::decode_queue::DecodeQueue::default(),
                                    );
                                    let queue_n_bg = queue_n.clone();
                                    let stop_n = Arc::new(AtomicBool::new(false));
                                    let stop_n_bg = stop_n.clone();
                                    thread::spawn(move || {
                                        run_h264_native_decoder(
                                            stop_n_bg,
                                            queue_n_bg,
                                            tx,
                                            ctx,
                                            RemoteVideoKey::Fixed(tex_key_cl),
                                        );
                                    });
                                    extra_vid_streams.push(ExtraVideoStream {
                                        ssrc: pkt_ssrc,
                                        tex_num,
                                        tex_key,
                                        ingress: ctdozlite_native_video_ingress::ingress::VideoIngress::new(),
                                        queue: queue_n,
                                        last_rx: Some(std::time::Instant::now()),
                                        au_seq: 0,
                                        stop: stop_n,
                                    });
                                    Some(extra_vid_streams.len() - 1)
                                } else {
                                    None
                                }
                            }
                            ExtraVideoAdmission::RejectFull => {
                                if extra_exhausted_logged.insert(pkt_ssrc) {
                                    crate::voip_log::line(
                                        "CALL",
                                        format!(
                                            "remote video extra stream rejected, all {} slots busy: ssrc={pkt_ssrc:#010x}",
                                            EXTRA_VIDEO_STREAM_MAX
                                        ),
                                    );
                                }
                                None
                            }
                        };
                        if let Some(i) = idx {
                            if let (Some(payload), Some(ref h)) =
                                (dec_vid_payload.as_deref(), parsed_h.as_ref())
                            {
                                let stream = &mut extra_vid_streams[i];
                                stream.last_rx = Some(std::time::Instant::now());
                                push_video_rtp_to_ingress_tapped(
                                    &mut stream.ingress,
                                    &stream.queue,
                                    Some((&video_fanout, &stream.tex_key, &mut stream.au_seq)),
                                    h.seq,
                                    h.ts,
                                    h.marker,
                                    payload,
                                );
                            }
                        }
                    }
                }
            }
        }
        if let Some((t, key)) = last_primary_vid_rx.take() {
            if t.elapsed() >= REMOTE_VIDEO_IDLE_TIMEOUT {
                emit_sticker_image_failed(&gui_tx_extra, key);
                let silent_primary_ssrc = primary_video_ssrc;
                primary_video_ssrc = 0;
                primary_video_ingress.reset();
                primary_video_queue.reset();
                pli_gap = true;
                if owns_primary {
                    let infos: Vec<ExtraVideoSlotInfo> = extra_vid_streams
                        .iter()
                        .map(|s| ExtraVideoSlotInfo {
                            ssrc: s.ssrc,
                            tex_num: s.tex_num,
                            last_rx: s.last_rx,
                        })
                        .collect();
                    match extra_video_promotion_candidate(&infos, Instant::now()) {
                        Some(pos) => {
                            let promoted = extra_vid_streams.remove(pos);
                            let promoted_ssrc = promoted.ssrc;
                            let promoted_tex_key = promoted.tex_key.clone();
                            let promoted_last_rx = promoted.last_rx;
                            promoted.queue.reset();
                            drop(promoted);
                            extra_exhausted_logged.remove(&promoted_ssrc);
                            emit_sticker_image_failed(
                                &gui_tx_extra,
                                promoted_tex_key.clone(),
                            );
                            primary_video_ssrc = promoted_ssrc;
                            last_primary_vid_rx =
                                promoted_last_rx.map(|t| (t, primary_tap_key.clone()));
                            crate::voip_log::line(
                                "CALL",
                                format!(
                                    "remote video primary reassigned after silence: silent ssrc={silent_primary_ssrc:#010x} promoted ssrc={promoted_ssrc:#010x} tex={promoted_tex_key}"
                                ),
                            );
                        }
                        None => {
                            crate::voip_log::line(
                                "CALL",
                                format!(
                                    "remote video primary silent, next publisher becomes primary: ssrc={silent_primary_ssrc:#010x}"
                                ),
                            );
                        }
                    }
                }
            } else {
                last_primary_vid_rx = Some((t, key));
            }
        }
        let evict_now = Instant::now();
        let mut evict_idx = 0;
        while evict_idx < extra_vid_streams.len() {
            if extra_video_rx_expired(extra_vid_streams[evict_idx].last_rx, evict_now) {
                let evicted = extra_vid_streams.remove(evict_idx);
                let evicted_ssrc = evicted.ssrc;
                let evicted_tex_key = evicted.tex_key.clone();
                evicted.queue.reset();
                drop(evicted);
                extra_exhausted_logged.remove(&evicted_ssrc);
                emit_sticker_image_failed(&gui_tx_extra, evicted_tex_key.clone());
                crate::voip_log::line(
                    "CALL",
                    format!(
                        "remote video extra stream evicted after idle timeout: ssrc={evicted_ssrc:#010x} tex={evicted_tex_key}"
                    ),
                );
            } else {
                evict_idx += 1;
            }
        }
        let drain_now = Instant::now();
        let tracked_audio_before: Vec<u32> = audio_streams.keys().copied().collect();
        audio_streams.retain(|_, s| {
            drain_now.saturating_duration_since(s.last_rx).as_millis()
                < AUDIO_JB_STREAM_TIMEOUT_MS as u128
        });
        for evicted_ssrc in tracked_audio_before {
            if !audio_streams.contains_key(&evicted_ssrc) {
                rx_audio.remove(evicted_ssrc);
                if primary_audio_ssrc == evicted_ssrc {
                    primary_audio_ssrc = 0;
                }
            }
        }
        if ingress_owner && !audio_streams.is_empty() {
            for (ssrc, st) in audio_streams.iter_mut() {
                let ssrc = *ssrc;
                for _ in 0..AUDIO_JB_MAX_ACTIONS_PER_TICK {
                    let Some(action) = st.jb.poll(drain_now) else {
                        break;
                    };
                    let (payload, conceal_samples, is_play) = match action {
                        AudioPlayoutAction::Play { payload, .. } => (payload, 0, true),
                        AudioPlayoutAction::Conceal { frame_ms, .. } => (
                            Vec::new(),
                            frame_ms as usize * SAMPLE_RATE as usize / 1000,
                            false,
                        ),
                    };
                    match decode_audio_frame(&mut st.decoder, &payload, conceal_samples) {
                        Ok(frame) => {
                            if is_play {
                                let r_peak = frame.iter().fold(0.0_f32, |m, v| m.max(v.abs()));
                                REMOTE_AUDIO_ACTIVE.store(r_peak > 0.025, Ordering::Relaxed);
                                note_participant_audio(ssrc, r_peak);
                                push_peer_bridge_audio(slot_idx, &frame);
                            }
                            let dropped = output_buf
                                .lock()
                                .map(|mut b| b.push_samples(&frame))
                                .unwrap_or(0);
                            call_apm.push_render_trimmed(dropped, &frame);
                        }
                        Err(e) => {
                            if !st.logged_err {
                                st.logged_err = true;
                                crate::voip_log::line(
                                    "AJB",
                                    format!("decode_err ssrc={ssrc:#010x} {e}"),
                                );
                            }
                            let _ = st.decoder.reset_state();
                        }
                    }
                }
            }
        }
        wl.tick();
        let pli_target = pli_target_ssrc(primary_video_ssrc, video_ssrc, peer_ssrc);
        if pli_target != 0 && pli_target != logged_pli_target {
            logged_pli_target = pli_target;
            crate::voip_log::line(
                "PLI",
                format!(
                    "target ssrc={pli_target:#010x} primary_video_ssrc={primary_video_ssrc:#010x} video_ssrc={video_ssrc:#010x} peer_ssrc={peer_ssrc:#010x}"
                ),
            );
        }
        // Live log (call at 18:28 UTC): the peer sent only P frames, no SPS/IDR ever arrived, ffmpeg printed
        // "non-existing PPS 0 referenced" for all of them and decoded 0 frames; we never sent a PLI back.
        if video_path_active(
            is_video.load(Ordering::Relaxed),
            cam_enabled.load(Ordering::Relaxed),
        ) && decoder_active
            && (primary_video_ssrc != 0 || video_ssrc != 0)
            && pli_target != 0
            && (!video_synced.load(Ordering::Relaxed) || pli_gap)
            && last_pli.elapsed() >= Duration::from_millis(500)
        {
            last_pli = std::time::Instant::now();
            pli_gap = false;
            if let (Some(ref rtcp_s), Some(target)) = (&udp_rtcp_sock, rtcp_sock_addr) {
                let rtcp_sender = udp_rtp_sock.as_ref().unwrap_or(rtcp_s);
                // Compound packet: empty RR first (RFC 3550 6.1), then the PLI.
                let mut pkt = vec![0x80u8, 201, 0, 1];
                pkt.extend_from_slice(&ssrc.to_be_bytes());
                pkt.extend_from_slice(&build_pli(ssrc, pli_target));
                if relay_token != 0 {
                    let rtcp_type: u8 = 0x0F; // `ZRTPPacket::initZRTPPacketVideo` (`isRtcp=true`)
                    let mut wire = Vec::with_capacity(5 + pkt.len());
                    wire.push(rtcp_type);
                    wire.extend_from_slice(&relay_token.to_le_bytes());
                    wire.extend_from_slice(&pkt);
                    send_dgram(rtcp_sender, &wire, target, &mut txs);
                    if let Some(rtarget) = rtp_sock_addr {
                        if rtarget != target {
                            send_dgram(rtcp_sender, &wire, rtarget, &mut txs);
                        }
                    }
                    wl.rtcp(
                        ">",
                        crate::voip_log::Via::RtcpSock,
                        rtcp_type,
                        wire.len(),
                        &rtcp_addr,
                        &pkt,
                    );
                } else {
                    send_dgram(rtcp_sender, &pkt, target, &mut txs);
                    wl.rtcp(
                        ">",
                        crate::voip_log::Via::RtcpSock,
                        pkt[0],
                        pkt.len(),
                        &rtcp_addr,
                        &pkt,
                    );
                }
                pli_sent += 1;
            }
        }
        if !call_adaptation_enabled() {
            if applied_profile.level != 0 {
                let _ = encoder.set_bitrate(opus::Bitrate::Bits(
                    SenderProfile::for_level(0).opus_bps as i32,
                ));
                set_video_target_fps(SenderProfile::for_level(0).video_fps);
                set_video_target_bps(SenderProfile::for_level(0).video_bps);
                applied_profile = SenderProfile::for_level(0);
                adaptation = SenderAdaptation::new();
            }
        } else if last_adapt_sample.elapsed() >= Duration::from_secs(1) {
            last_adapt_sample = std::time::Instant::now();
            let rr_loss = if adapt_have_rr { adapt_rr_loss_max } else { 0.0 };
            let twcc_loss = if adapt_twcc_total > 0 {
                adapt_twcc_lost as f32 / adapt_twcc_total as f32
            } else {
                0.0
            };
            let sample = SenderQualitySample {
                loss_fraction: rr_loss.max(twcc_loss),
                jitter_ms: adapt_rr_jitter_max,
                remb_bps: adapt_remb_bps,
            };
            let profile = adaptation.observe(&sample, call_started_at.elapsed());
            if profile != applied_profile {
                if profile.opus_bps != applied_profile.opus_bps {
                    let _ = encoder.set_bitrate(opus::Bitrate::Bits(profile.opus_bps as i32));
                }
                if profile.video_fps != applied_profile.video_fps {
                    set_video_target_fps(profile.video_fps);
                }
                if profile.video_bps != applied_profile.video_bps {
                    set_video_target_bps(profile.video_bps);
                }
                if profile.video_tx && !applied_profile.video_tx {
                    want_keyframe.store(true, Ordering::Relaxed);
                    if let Some(idr) = last_cam_idr.clone() {
                        let expected_generation = current_camera_owner_generation();
                        let still_current = SHARED_CAM_H264
                            .lock()
                            .map(|sh| shared_cam_idr_is_current(&sh, expected_generation, &idr))
                            .unwrap_or(false);
                        if still_current {
                            outbound_cam_queue.push(idr);
                        }
                    }
                }
                crate::voip_log::line(
                    "ADAPT",
                    format!(
                        "level={} opus_bps={} video_fps={} video_bps={} video_tx={} loss={:.3} jitter_ms={:.1} remb={:?}",
                        profile.level,
                        profile.opus_bps,
                        profile.video_fps,
                        profile.video_bps,
                        profile.video_tx,
                        sample.loss_fraction,
                        sample.jitter_ms,
                        sample.remb_bps
                    ),
                );
                applied_profile = profile;
            }
            adapt_have_rr = false;
            adapt_rr_loss_max = 0.0;
            adapt_rr_jitter_max = 0.0;
            adapt_twcc_lost = 0;
            adapt_twcc_total = 0;
            adapt_remb_bps = None;
        }
        let gap = last_iter.elapsed();
        last_iter = std::time::Instant::now();
        if gap > max_loop_gap {
            max_loop_gap = gap;
        }
        if owns_primary
            && last_participant_emit.elapsed() >= Duration::from_millis(500)
        {
            last_participant_emit = std::time::Instant::now();
            if let Some(tx) = &gui_tx_extra {
                let snapshot = participant_snapshot();
                if snapshot != last_participant_snapshot {
                    last_participant_snapshot = snapshot.clone();
                    let _ = tx.send(GuiEvent::CallParticipants(snapshot));
                    if let Some(ctx) = &egui_ctx_extra {
                        ctx.request_repaint();
                    }
                }
            }
        }
        if last_txst.elapsed() >= Duration::from_secs(5) {
            last_txst = std::time::Instant::now();
            let (rx_buf_ms, rx_drop_ms) = output_buf
                .lock()
                .map(|b| (b.buffered_ms(), b.dropped_ms()))
                .unwrap_or((0, 0));
            let (tx_buf_ms, tx_drop_ms) = input_buf
                .lock()
                .map(|b| (b.buffered_ms(), b.dropped_ms()))
                .unwrap_or((0, 0));
            crate::voip_log::line(
                "TXST",
                format!(
                    "sent_ok={} would_block={} short={} err={} last_err={} max_loop_gap_ms={} pli_sent={} video_synced={} rx_buf_ms={rx_buf_ms} rx_drop_ms={rx_drop_ms} tx_buf_ms={tx_buf_ms} tx_drop_ms={tx_drop_ms} nack_rx={nack_rx} nack_rtx={nack_rtx} vnack_rx={video_nack_rx} vnack_rtx={video_nack_rtx} twcc_fb={twcc_fb_sent} vsr_sent={vsr_sent} vsr_real_blocks={vsr_real_blocks} vsr_zero_blocks={vsr_zero_blocks} cam_au_dropped={}",
                    txs.ok,
                    txs.would_block,
                    txs.short,
                    txs.err,
                    txs.last_err.as_deref().unwrap_or("-"),
                    max_loop_gap.as_millis(),
                    pli_sent,
                    video_synced.load(Ordering::Relaxed),
                    cam_au_dropped.load(Ordering::Relaxed)
                ),
            );
            let mut ajb_streams = 0usize;
            let mut ajb_target = 0u32;
            let mut ajb_buffered = 0u32;
            let mut ajb_played = 0u64;
            let mut ajb_plc = 0u64;
            let mut ajb_late = 0u64;
            let mut ajb_dup = 0u64;
            let mut ajb_flush = 0u64;
            let mut ajb_depth = 0usize;
            for s in audio_streams.values() {
                let st = s.jb.stats();
                ajb_streams += 1;
                ajb_target = ajb_target.max(st.target_ms);
                ajb_buffered = ajb_buffered.saturating_add(st.buffered_ms);
                ajb_played += st.played;
                ajb_plc += st.plc_frames;
                ajb_late += st.late;
                ajb_dup += st.duplicates;
                ajb_flush += st.flushed;
                ajb_depth = ajb_depth.max(st.max_depth);
            }
            crate::voip_log::line(
                "AJB",
                format!(
                    "streams={ajb_streams} target_ms={ajb_target} buffered_ms={ajb_buffered} played={ajb_played} plc={ajb_plc} late={ajb_late} dup={ajb_dup} flush={ajb_flush} max_depth={ajb_depth}"
                ),
            );
            max_loop_gap = Duration::ZERO;
        }
        thread::sleep(Duration::from_millis(5));
    }
    crate::voip_log::line("CALL", "media stop");

    drop(input_stream);
    drop(output_stream);
}

fn run_h264_native_decoder(
    stop: Arc<AtomicBool>,
    queue: Arc<ctdozlite_native_video_ingress::decode_queue::DecodeQueue>,
    gui_tx: VideoFrameTx,
    egui_ctx: eframe::egui::Context,
    tex_key: RemoteVideoKey,
) {
    let Ok(mut decoder) = ctdozlite_native_video_codec::VideoDecoder::new() else {
        crate::voip_log::line("VDEC", "native OpenH264 decoder init failed");
        return;
    };
    crate::voip_log::line("VDEC", "native OpenH264 decoder started");
    let mut decoded_count = 0u64;
    let mut err_count = 0u64;
    while !stop.load(Ordering::Relaxed) {
        let (reset, unit) = queue.pop(Duration::from_millis(100));
        if reset {
            let _ = decoder.reset();
        }
        let Some(au) = unit else {
            continue;
        };
        match decoder.decode(&au) {
            Ok(Some(frame)) => {
                if queue.finish_frame() {
                    decoded_count += 1;
                    if decoded_count == 1 || decoded_count % 100 == 0 {
                        crate::voip_log::line(
                            "VDEC",
                            format!(
                                "decoded native frame #{decoded_count} ({}x{})",
                                frame.width, frame.height
                            ),
                        );
                    }
                    let color_img = eframe::egui::ColorImage::from_rgba_unmultiplied(
                        [frame.width, frame.height],
                        &frame.rgba,
                    );
                    if let Some(key) = tex_key.resolve() {
                        emit_sticker_image_ready(&gui_tx, &egui_ctx, key, color_img);
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                err_count += 1;
                if err_count <= 5 || err_count % 50 == 0 {
                    crate::voip_log::line("VDEC", format!("native decode error #{err_count}: {e}"));
                }
                let _ = decoder.reset();
                queue.reset();
            }
        }
    }
    crate::voip_log::line(
        "VDEC",
        format!("native decoder stop, {decoded_count} frames decoded"),
    );
}

/// Play a pleasant, zero-latency Zalo-style two-tone notification chime (`E5` -> `B5`) via a warm background thread.
pub fn play_notification_chime() {
    static CHIME_TX: std::sync::OnceLock<std::sync::mpsc::SyncSender<()>> =
        std::sync::OnceLock::new();
    let tx = CHIME_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        thread::spawn(move || {
            let host = cpal::default_host();
            while rx.recv().is_ok() {
                let Some(out_dev) = host.default_output_device() else {
                    continue;
                };
                let Ok(cfg) = out_dev.default_output_config() else {
                    continue;
                };
                let sr = cfg.sample_rate().0 as f32;
                let ch = cfg.channels() as usize;
                let stream_cfg: cpal::StreamConfig = cfg.into();
                let sample_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                let idx_cl = sample_idx.clone();
                let total_samples = (sr * 0.21) as usize;
                let split_sample = (sr * 0.075) as usize;

                if let Ok(stream) = out_dev.build_output_stream(
                    &stream_cfg,
                    move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                        for frame in data.chunks_mut(ch) {
                            let i = idx_cl.fetch_add(1, Ordering::Relaxed);
                            let val = if i < total_samples {
                                let t = i as f32 / sr;
                                let (freq, local_t, dur) = if i < split_sample {
                                    (659.25_f32, t, 0.075_f32)
                                } else {
                                    (987.77_f32, (i - split_sample) as f32 / sr, 0.135_f32)
                                };
                                let env = ((local_t / 0.005).min(1.0))
                                    * (1.0 - (local_t / dur).clamp(0.0, 1.0)).powi(2);
                                let fundamental = (2.0 * std::f32::consts::PI * freq * t).sin();
                                let harmonic =
                                    (2.0 * std::f32::consts::PI * (freq * 2.0) * t).sin() * 0.25;
                                (fundamental + harmonic) * 0.20 * env
                            } else {
                                0.0
                            };
                            for s in frame.iter_mut() {
                                *s = val;
                            }
                        }
                    },
                    |_| {},
                    None,
                ) {
                    if stream.play().is_ok() {
                        thread::sleep(Duration::from_millis(220));
                    }
                }
            }
        });
        tx
    });
    let _ = tx.try_send(());
}

/// Synthesized call tone kinds played by [`play_call_sound`].
///
/// Every tone is synthesized in-process from sine partials; no recorded
/// audio asset is embedded or played. The patterns are original simple
/// cadences per call phase, so behavioral parity does not depend on any
/// proprietary sound asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallSound {
    /// Outgoing call being set up (soft periodic blip).
    Connecting,
    /// Outgoing call ringing at the peer (dual-tone cadence).
    Ringback,
    /// Incoming call ringing locally (double-burst cadence).
    Ringtone,
    /// Peer busy or the call was rejected.
    Busy,
    /// A connected call ended.
    EndCall,
}

impl CallSound {
    /// Whether the tone loops until superseded or stopped.
    fn is_loop(self) -> bool {
        matches!(self, Self::Connecting | Self::Ringback | Self::Ringtone)
    }

    /// Code stored in the player current-loop atomic (`0` means none).
    fn code(self) -> u32 {
        match self {
            Self::Connecting => 1,
            Self::Ringback => 2,
            Self::Ringtone => 3,
            Self::Busy => 4,
            Self::EndCall => 5,
        }
    }
}

/// One call-lifecycle trigger the sound decision consumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallSoundTrigger {
    /// A fresh incoming-call invite (replays must not re-ring).
    IncomingCall,
    /// Outgoing dial started.
    Calling,
    /// Outgoing call is ringing at the peer.
    Ringing,
    /// The call connected (`connected` or `incall`).
    Connected,
    /// The call ended without a rejection (`free`, `ended` and peers).
    Ended,
    /// The call was rejected or the peer is busy.
    Rejected,
    /// The call timed out before anyone answered.
    Timeout,
}

/// What a [`CallSoundTrigger`] asks the player to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallSoundAction {
    /// Play nothing.
    None,
    /// Stop any looping tone.
    StopLoops,
    /// Play one tone; a loop supersedes the previous loop and a one-shot
    /// supersedes any loop (the player bumps its generation first).
    Play(CallSound),
}

/// Map an engine call-state string to its sound trigger.
///
/// States with no sound row (`connecting`, `incoming_ringing`, unknown
/// strings) return `None` and leave any sounding loop untouched.
pub fn call_sound_trigger_for_state(state: &str) -> Option<CallSoundTrigger> {
    match state {
        "calling" => Some(CallSoundTrigger::Calling),
        "ringing" => Some(CallSoundTrigger::Ringing),
        "connected" | "incall" => Some(CallSoundTrigger::Connected),
        "ended" | "free" | "failed" | "cancelled" | "canceled" => Some(CallSoundTrigger::Ended),
        "busy" | "rejected" | "no_answer" | "unresponsive" => Some(CallSoundTrigger::Rejected),
        "timeout" => Some(CallSoundTrigger::Timeout),
        _ => None,
    }
}

/// Per-call sound decision state.
///
/// Remembers the call direction, whether the call ever connected, which
/// loop is sounding and whether a terminal tone already played, so
/// replays and late duplicate terminal events stay silent. One tracker
/// per trigger owner: the daemon notifier in IPC mode, the GUI app in
/// single-process mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CallSoundTracker {
    /// A call lifecycle is in progress (started, not yet terminated).
    active: bool,
    /// The active call came in rather than going out.
    incoming: bool,
    /// The active call reached a connected state.
    was_connected: bool,
    /// Loop the tracker believes is sounding.
    loop_playing: Option<CallSound>,
    /// A terminal one-shot (busy or end) already sounded for this call.
    terminal_sounded: bool,
}

impl CallSoundTracker {
    /// A fresh tracker with no call in progress.
    pub fn new() -> Self {
        Self {
            active: false,
            incoming: false,
            was_connected: false,
            loop_playing: None,
            terminal_sounded: false,
        }
    }

    /// Forget any sounding loop without ending the call lifecycle.
    ///
    /// Used when sound or notification prefs turn off mid-ring; the
    /// caller stops the player itself.
    pub fn silence_loops(&mut self) {
        self.loop_playing = None;
    }

    /// Feed one trigger and decide the player action.
    ///
    /// `sound_on` folds the owner sound and notification prefs, `dnd`
    /// is the do-not-disturb gate, and `caller_muted` gates only the
    /// incoming ringtone (mirroring the daemon banner mute precedent).
    /// While gated, no tone starts; a sounding loop is asked to stop.
    pub fn on_event(
        &mut self,
        trigger: CallSoundTrigger,
        sound_on: bool,
        dnd: bool,
        caller_muted: bool,
    ) -> CallSoundAction {
        let gated = !sound_on || dnd;
        let loop_was = self.loop_playing;
        let action = match trigger {
            CallSoundTrigger::IncomingCall => {
                if self.active {
                    CallSoundAction::None
                } else {
                    self.active = true;
                    self.incoming = true;
                    self.was_connected = false;
                    self.terminal_sounded = false;
                    if caller_muted {
                        self.loop_playing = None;
                        CallSoundAction::None
                    } else {
                        self.loop_playing = Some(CallSound::Ringtone);
                        CallSoundAction::Play(CallSound::Ringtone)
                    }
                }
            }
            CallSoundTrigger::Calling => {
                if self.active && self.incoming {
                    CallSoundAction::None
                } else {
                    if !self.active {
                        self.active = true;
                        self.incoming = false;
                        self.was_connected = false;
                        self.terminal_sounded = false;
                    }
                    if self.loop_playing == Some(CallSound::Connecting) {
                        CallSoundAction::None
                    } else {
                        self.loop_playing = Some(CallSound::Connecting);
                        CallSoundAction::Play(CallSound::Connecting)
                    }
                }
            }
            CallSoundTrigger::Ringing => {
                if (self.active && self.incoming) || self.was_connected {
                    CallSoundAction::None
                } else {
                    if !self.active {
                        self.active = true;
                        self.incoming = false;
                        self.was_connected = false;
                        self.terminal_sounded = false;
                    }
                    if self.loop_playing == Some(CallSound::Ringback) {
                        CallSoundAction::None
                    } else {
                        self.loop_playing = Some(CallSound::Ringback);
                        CallSoundAction::Play(CallSound::Ringback)
                    }
                }
            }
            CallSoundTrigger::Connected => {
                self.active = true;
                self.was_connected = true;
                self.loop_playing = None;
                if loop_was.is_some() {
                    CallSoundAction::StopLoops
                } else {
                    CallSoundAction::None
                }
            }
            CallSoundTrigger::Ended => {
                let was_connected = self.was_connected;
                let sounded = self.terminal_sounded;
                self.active = false;
                self.incoming = false;
                self.was_connected = false;
                self.loop_playing = None;
                if was_connected && !sounded {
                    self.terminal_sounded = true;
                    CallSoundAction::Play(CallSound::EndCall)
                } else if loop_was.is_some() {
                    CallSoundAction::StopLoops
                } else {
                    CallSoundAction::None
                }
            }
            CallSoundTrigger::Rejected => {
                if !self.active && self.terminal_sounded {
                    CallSoundAction::None
                } else {
                    self.active = false;
                    self.incoming = false;
                    self.was_connected = false;
                    self.loop_playing = None;
                    self.terminal_sounded = true;
                    CallSoundAction::Play(CallSound::Busy)
                }
            }
            CallSoundTrigger::Timeout => {
                if self.was_connected && !self.terminal_sounded {
                    self.active = false;
                    self.incoming = false;
                    self.was_connected = false;
                    self.loop_playing = None;
                    self.terminal_sounded = true;
                    CallSoundAction::Play(CallSound::EndCall)
                } else if !self.active && self.terminal_sounded {
                    CallSoundAction::None
                } else {
                    self.active = false;
                    self.incoming = false;
                    self.was_connected = false;
                    self.loop_playing = None;
                    self.terminal_sounded = true;
                    CallSoundAction::Play(CallSound::Busy)
                }
            }
        };
        if gated {
            self.loop_playing = None;
            return match action {
                CallSoundAction::Play(_) if loop_was.is_some() => CallSoundAction::StopLoops,
                CallSoundAction::Play(_) => CallSoundAction::None,
                other => other,
            };
        }
        action
    }
}

/// One synthesized tone segment: sine partials over `[start, start + dur)`.
struct CallToneSegment {
    /// Segment start in seconds from the buffer start.
    start: f32,
    /// Segment length in seconds.
    dur: f32,
    /// Sine partial frequencies in Hz.
    freqs: &'static [f32],
    /// Per-partial gain; summed partials stay within the 0.20 ceiling.
    gain: f32,
    /// Whether the segment decays linearly instead of holding level.
    decay: bool,
}

/// Total buffer length and segments for one tone kind.
fn call_tone_segments(kind: CallSound) -> (f32, &'static [CallToneSegment]) {
    match kind {
        CallSound::Connecting => (
            2.0,
            &[
                CallToneSegment {
                    start: 0.0,
                    dur: 0.25,
                    freqs: &[660.0],
                    gain: 0.16,
                    decay: false,
                },
                CallToneSegment {
                    start: 1.0,
                    dur: 0.25,
                    freqs: &[660.0],
                    gain: 0.16,
                    decay: false,
                },
            ],
        ),
        CallSound::Ringback => (
            4.0,
            &[CallToneSegment {
                start: 0.0,
                dur: 2.0,
                freqs: &[440.0, 480.0],
                gain: 0.10,
                decay: false,
            }],
        ),
        CallSound::Ringtone => (
            4.0,
            &[
                CallToneSegment {
                    start: 0.0,
                    dur: 1.0,
                    freqs: &[784.0, 988.0],
                    gain: 0.10,
                    decay: false,
                },
                CallToneSegment {
                    start: 2.0,
                    dur: 1.0,
                    freqs: &[784.0, 988.0],
                    gain: 0.10,
                    decay: false,
                },
            ],
        ),
        CallSound::Busy => (
            2.5,
            &[
                CallToneSegment {
                    start: 0.0,
                    dur: 0.25,
                    freqs: &[480.0, 620.0],
                    gain: 0.10,
                    decay: false,
                },
                CallToneSegment {
                    start: 0.5,
                    dur: 0.25,
                    freqs: &[480.0, 620.0],
                    gain: 0.10,
                    decay: false,
                },
                CallToneSegment {
                    start: 1.0,
                    dur: 0.25,
                    freqs: &[480.0, 620.0],
                    gain: 0.10,
                    decay: false,
                },
                CallToneSegment {
                    start: 1.5,
                    dur: 0.25,
                    freqs: &[480.0, 620.0],
                    gain: 0.10,
                    decay: false,
                },
                CallToneSegment {
                    start: 2.0,
                    dur: 0.25,
                    freqs: &[480.0, 620.0],
                    gain: 0.10,
                    decay: false,
                },
            ],
        ),
        CallSound::EndCall => (
            0.7,
            &[
                CallToneSegment {
                    start: 0.0,
                    dur: 0.15,
                    freqs: &[880.0],
                    gain: 0.16,
                    decay: false,
                },
                CallToneSegment {
                    start: 0.15,
                    dur: 0.4,
                    freqs: &[587.0],
                    gain: 0.16,
                    decay: true,
                },
            ],
        ),
    }
}

/// Render one original synthesized tone buffer at `sample_rate`.
///
/// Loop kinds return a seamless cycle: every segment ends before the
/// buffer end and all partials complete integer cycles per buffer, so
/// wrapping never clicks. One-shots return a single gesture. Peak stays
/// within the notification-chime amplitude precedent (0.20).
fn synthesize_call_tone(kind: CallSound, sample_rate: u32) -> Vec<f32> {
    let sr = sample_rate.max(1) as f32;
    let (total_secs, segments) = call_tone_segments(kind);
    let mut buffer = vec![0.0f32; (total_secs * sr) as usize];
    for seg in segments {
        let start = (seg.start * sr) as usize;
        let len = (seg.dur * sr) as usize;
        for (i, out) in buffer.iter_mut().skip(start).take(len).enumerate() {
            let t = i as f32 / sr;
            let fade_in = (t / 0.005).min(1.0);
            let envelope = if seg.decay {
                fade_in * (1.0 - t / seg.dur)
            } else {
                fade_in * ((seg.dur - t) / 0.005).min(1.0)
            };
            let mut sample = 0.0f32;
            for &freq in seg.freqs {
                sample += (2.0 * std::f32::consts::PI * freq * t).sin();
            }
            *out += sample * seg.gain * envelope;
        }
    }
    buffer
}

/// Shared call-sound player state.
///
/// The pending slot coalesces to the newest request, so a superseding
/// play always replaces a still-queued older one instead of being
/// dropped behind it. The generation counter invalidates queued and
/// sounding requests; checking it per callback block silences a stale
/// stream within one block.
struct CallSoundState {
    /// Newest requested tone and its generation, if not yet taken.
    pending: Mutex<Option<(CallSound, u64)>>,
    /// Signalled whenever the pending slot changes.
    ready: Condvar,
    /// Request generation; a new ring invalidates the previous one.
    generation: Arc<AtomicU64>,
    /// Code of the loop currently sounding (`0` when none).
    current_loop: AtomicU32,
}

static CALL_SOUND_STATE: std::sync::OnceLock<Arc<CallSoundState>> = std::sync::OnceLock::new();

/// The shared player state, spawning the player thread on first use.
///
/// The player thread owns the cpal stream because it is not `Send`; the
/// caller threads only share the atomics above.
fn call_sound_state() -> Arc<CallSoundState> {
    CALL_SOUND_STATE
        .get_or_init(|| {
            let state = Arc::new(CallSoundState {
                pending: Mutex::new(None),
                ready: Condvar::new(),
                generation: Arc::new(AtomicU64::new(0)),
                current_loop: AtomicU32::new(0),
            });
            let player = state.clone();
            thread::spawn(move || run_call_sound_player(player));
            state
        })
        .clone()
}

/// Play `kind` on the default output device without blocking the caller.
///
/// Starting a tone supersedes any sounding or queued tone. Re-starting
/// the loop that is already sounding is a no-op. With no output device
/// the request is a silent no-op, mirroring the notification chime.
pub fn play_call_sound(kind: CallSound) {
    let state = call_sound_state();
    if kind.is_loop() && state.current_loop.load(Ordering::Acquire) == kind.code() {
        return;
    }
    let generation = state.generation.fetch_add(1, Ordering::AcqRel) + 1;
    if kind.is_loop() {
        state.current_loop.store(kind.code(), Ordering::Release);
    } else {
        state.current_loop.store(0, Ordering::Release);
    }
    {
        let mut pending = state
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pending = Some((kind, generation));
    }
    state.ready.notify_one();
}

/// Stop any sounding or queued call tone without blocking the caller.
pub fn stop_call_sounds() {
    let Some(state) = CALL_SOUND_STATE.get() else {
        return;
    };
    state.generation.fetch_add(1, Ordering::AcqRel);
    state.current_loop.store(0, Ordering::Release);
    {
        let mut pending = state
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *pending = None;
    }
    state.ready.notify_one();
}

/// Apply one decision action to the shared player.
pub fn apply_call_sound_action(action: CallSoundAction) {
    match action {
        CallSoundAction::None => {}
        CallSoundAction::StopLoops => stop_call_sounds(),
        CallSoundAction::Play(kind) => play_call_sound(kind),
    }
}

/// Player thread loop: take the newest request and sound it to completion
/// or supersession before taking the next one.
fn run_call_sound_player(state: Arc<CallSoundState>) {
    loop {
        let (kind, generation) = {
            let mut pending = state
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while pending.is_none() {
                pending = state
                    .ready
                    .wait(pending)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            match pending.take() {
                Some(request) => request,
                None => continue,
            }
        };
        if state.generation.load(Ordering::Acquire) != generation {
            continue;
        }
        play_call_tone_blocking(&state, kind, generation);
    }
}

/// Sound one tone on a fresh stream until it ends or its generation is
/// superseded. A missing device or non-f32 output format stays silent.
fn play_call_tone_blocking(state: &Arc<CallSoundState>, kind: CallSound, generation: u64) {
    let host = cpal::default_host();
    let Some(out_dev) = host.default_output_device() else {
        return;
    };
    let Ok(cfg) = out_dev.default_output_config() else {
        return;
    };
    if cfg.sample_format() != cpal::SampleFormat::F32 {
        return;
    }
    let sample_rate = cfg.sample_rate().0;
    let channels = cfg.channels() as usize;
    let stream_cfg: cpal::StreamConfig = cfg.into();
    let buffer = Arc::new(synthesize_call_tone(kind, sample_rate));
    let position = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let pos_cl = position.clone();
    let buf_cl = buffer.clone();
    let generation_counter = state.generation.clone();
    let looping = kind.is_loop();
    let Ok(stream) = out_dev.build_output_stream(
        &stream_cfg,
        move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
            let stale = generation_counter.load(Ordering::Acquire) != generation;
            for frame in data.chunks_mut(channels.max(1)) {
                let idx = pos_cl.fetch_add(1, Ordering::Relaxed);
                let val = if stale || buf_cl.is_empty() {
                    0.0
                } else if looping {
                    buf_cl[idx % buf_cl.len()]
                } else if idx < buf_cl.len() {
                    buf_cl[idx]
                } else {
                    0.0
                };
                for s in frame.iter_mut() {
                    *s = val;
                }
            }
        },
        |_| {},
        None,
    ) else {
        return;
    };
    if stream.play().is_err() {
        return;
    }
    let total_ms = (buffer.len() as u64 * 1000) / sample_rate.max(1) as u64;
    let mut waited_ms = 0u64;
    loop {
        if state.generation.load(Ordering::Acquire) != generation {
            break;
        }
        if !looping && waited_ms >= total_ms {
            break;
        }
        thread::sleep(Duration::from_millis(10));
        waited_ms += 10;
    }
}

#[cfg(test)]
mod call_sound_tests {
    use super::CallSound::*;
    use super::CallSoundAction::{Play, StopLoops};
    use super::CallSoundTrigger::*;
    use super::*;

    /// Feed one trigger with sound on, no DND and no mute.
    fn on(tracker: &mut CallSoundTracker, trigger: CallSoundTrigger) -> CallSoundAction {
        tracker.on_event(trigger, true, false, false)
    }

    #[test]
    fn fresh_incoming_starts_ringtone() {
        let mut tracker = CallSoundTracker::new();
        assert_eq!(on(&mut tracker, IncomingCall), Play(Ringtone));
    }

    #[test]
    fn replayed_incoming_does_not_restart_ringtone() {
        let mut tracker = CallSoundTracker::new();
        assert_eq!(on(&mut tracker, IncomingCall), Play(Ringtone));
        assert_eq!(on(&mut tracker, IncomingCall), CallSoundAction::None);
        assert_eq!(on(&mut tracker, IncomingCall), CallSoundAction::None);
    }

    #[test]
    fn muted_caller_never_rings_but_marks_the_call_active() {
        let mut tracker = CallSoundTracker::new();
        assert_eq!(
            tracker.on_event(IncomingCall, true, false, true),
            CallSoundAction::None
        );
        assert_eq!(on(&mut tracker, IncomingCall), CallSoundAction::None);
    }

    #[test]
    fn mute_does_not_gate_outgoing_tones() {
        let mut tracker = CallSoundTracker::new();
        assert_eq!(
            tracker.on_event(Calling, true, false, true),
            Play(Connecting)
        );
        assert_eq!(tracker.on_event(Ringing, true, false, true), Play(Ringback));
    }

    #[test]
    fn sound_off_and_dnd_start_no_tone() {
        let mut off = CallSoundTracker::new();
        assert_eq!(
            off.on_event(IncomingCall, false, false, false),
            CallSoundAction::None
        );
        assert_eq!(
            off.on_event(Calling, false, false, false),
            CallSoundAction::None
        );
        let mut dnd = CallSoundTracker::new();
        assert_eq!(
            dnd.on_event(IncomingCall, true, true, false),
            CallSoundAction::None
        );
        assert_eq!(
            dnd.on_event(Calling, true, true, false),
            CallSoundAction::None
        );
        assert_eq!(
            dnd.on_event(Ringing, true, true, false),
            CallSoundAction::None
        );
    }

    #[test]
    fn calling_ringing_connected_sequence_ends_with_endcall() {
        let mut tracker = CallSoundTracker::new();
        assert_eq!(on(&mut tracker, Calling), Play(Connecting));
        assert_eq!(on(&mut tracker, Calling), CallSoundAction::None);
        assert_eq!(on(&mut tracker, Ringing), Play(Ringback));
        assert_eq!(on(&mut tracker, Ringing), CallSoundAction::None);
        assert_eq!(on(&mut tracker, Connected), StopLoops);
        assert_eq!(on(&mut tracker, Ended), Play(EndCall));
        assert_eq!(on(&mut tracker, Ended), CallSoundAction::None);
    }

    #[test]
    fn ended_after_connected_sounds_endcall_once() {
        let mut tracker = CallSoundTracker::new();
        assert_eq!(on(&mut tracker, Connected), CallSoundAction::None);
        assert_eq!(on(&mut tracker, Ended), Play(EndCall));
        assert_eq!(on(&mut tracker, Ended), CallSoundAction::None);
    }

    #[test]
    fn free_while_ringback_or_ringtone_sounds_no_oneshot() {
        let mut outgoing = CallSoundTracker::new();
        assert_eq!(on(&mut outgoing, Calling), Play(Connecting));
        assert_eq!(on(&mut outgoing, Ringing), Play(Ringback));
        assert_eq!(on(&mut outgoing, Ended), StopLoops);
        let mut incoming = CallSoundTracker::new();
        assert_eq!(on(&mut incoming, IncomingCall), Play(Ringtone));
        assert_eq!(on(&mut incoming, Ended), StopLoops);
    }

    #[test]
    fn rejected_sounds_busy_once_and_suppresses_following_end() {
        let mut tracker = CallSoundTracker::new();
        assert_eq!(on(&mut tracker, Calling), Play(Connecting));
        assert_eq!(on(&mut tracker, Ringing), Play(Ringback));
        assert_eq!(on(&mut tracker, Rejected), Play(Busy));
        assert_eq!(on(&mut tracker, Ended), CallSoundAction::None);
        assert_eq!(on(&mut tracker, Rejected), CallSoundAction::None);
    }

    #[test]
    fn rejected_with_sound_off_stops_loop_without_oneshot() {
        let mut tracker = CallSoundTracker::new();
        assert_eq!(on(&mut tracker, Calling), Play(Connecting));
        assert_eq!(tracker.on_event(Rejected, false, false, false), StopLoops);
        assert_eq!(on(&mut tracker, Ended), CallSoundAction::None);
    }

    #[test]
    fn timeout_before_connect_sounds_busy_after_connect_sounds_end() {
        let mut early = CallSoundTracker::new();
        assert_eq!(on(&mut early, Calling), Play(Connecting));
        assert_eq!(on(&mut early, Timeout), Play(Busy));
        assert_eq!(on(&mut early, Ended), CallSoundAction::None);
        let mut late = CallSoundTracker::new();
        assert_eq!(on(&mut late, Calling), Play(Connecting));
        assert_eq!(on(&mut late, Connected), StopLoops);
        assert_eq!(on(&mut late, Timeout), Play(EndCall));
        assert_eq!(on(&mut late, Ended), CallSoundAction::None);
    }

    #[test]
    fn gates_turned_off_mid_ring_stop_the_loop() {
        let mut tracker = CallSoundTracker::new();
        assert_eq!(on(&mut tracker, Calling), Play(Connecting));
        assert_eq!(tracker.on_event(Ringing, false, false, false), StopLoops);
        let mut dnd_ring = CallSoundTracker::new();
        assert_eq!(on(&mut dnd_ring, IncomingCall), Play(Ringtone));
        assert_eq!(dnd_ring.on_event(Connected, true, true, false), StopLoops);
    }

    #[test]
    fn a_new_call_after_a_terminal_tone_rings_again() {
        let mut tracker = CallSoundTracker::new();
        assert_eq!(on(&mut tracker, Calling), Play(Connecting));
        assert_eq!(on(&mut tracker, Rejected), Play(Busy));
        assert_eq!(on(&mut tracker, IncomingCall), Play(Ringtone));
        assert_eq!(on(&mut tracker, Connected), StopLoops);
        assert_eq!(on(&mut tracker, Ended), Play(EndCall));
    }

    #[test]
    fn ringing_state_does_not_clobber_an_incoming_ringtone() {
        let mut tracker = CallSoundTracker::new();
        assert_eq!(on(&mut tracker, IncomingCall), Play(Ringtone));
        assert_eq!(on(&mut tracker, Ringing), CallSoundAction::None);
        assert_eq!(on(&mut tracker, Connected), StopLoops);
    }

    #[test]
    fn state_strings_map_to_their_trigger_row() {
        use super::CallSoundTrigger as T;
        assert_eq!(call_sound_trigger_for_state("calling"), Some(T::Calling));
        assert_eq!(call_sound_trigger_for_state("ringing"), Some(T::Ringing));
        assert_eq!(
            call_sound_trigger_for_state("connected"),
            Some(T::Connected)
        );
        assert_eq!(call_sound_trigger_for_state("incall"), Some(T::Connected));
        assert_eq!(call_sound_trigger_for_state("free"), Some(T::Ended));
        assert_eq!(call_sound_trigger_for_state("ended"), Some(T::Ended));
        assert_eq!(call_sound_trigger_for_state("failed"), Some(T::Ended));
        assert_eq!(call_sound_trigger_for_state("cancelled"), Some(T::Ended));
        assert_eq!(call_sound_trigger_for_state("canceled"), Some(T::Ended));
        assert_eq!(call_sound_trigger_for_state("busy"), Some(T::Rejected));
        assert_eq!(call_sound_trigger_for_state("rejected"), Some(T::Rejected));
        assert_eq!(call_sound_trigger_for_state("no_answer"), Some(T::Rejected));
        assert_eq!(
            call_sound_trigger_for_state("unresponsive"),
            Some(T::Rejected)
        );
        assert_eq!(call_sound_trigger_for_state("timeout"), Some(T::Timeout));
        assert_eq!(call_sound_trigger_for_state("connecting"), None);
        assert_eq!(call_sound_trigger_for_state("incoming_ringing"), None);
        assert_eq!(call_sound_trigger_for_state("disconnect"), None);
        assert_eq!(call_sound_trigger_for_state(""), None);
    }

    #[test]
    fn synthesized_tones_are_bounded_and_sized_per_kind() {
        let rate = 8000u32;
        let expected_secs = [
            (Connecting, 2.0f32),
            (Ringback, 4.0),
            (Ringtone, 4.0),
            (Busy, 2.5),
            (EndCall, 0.7),
        ];
        for (kind, secs) in expected_secs {
            let buffer = synthesize_call_tone(kind, rate);
            assert_eq!(
                buffer.len(),
                (secs * rate as f32) as usize,
                "{kind:?} length"
            );
            assert!(
                buffer.iter().all(|s| s.is_finite() && s.abs() <= 0.2001),
                "{kind:?} stays within the chime amplitude ceiling"
            );
            assert!(
                buffer.iter().any(|s| s.abs() > 0.01),
                "{kind:?} is not silent"
            );
        }
    }

    #[test]
    fn synthesized_cadences_match_their_patterns() {
        let rate = 8000usize;
        let window_peak = |buffer: &[f32], start: f32, end: f32| {
            let lo = (start * rate as f32) as usize;
            let hi = ((end * rate as f32) as usize).min(buffer.len());
            buffer[lo..hi]
                .iter()
                .fold(0.0f32, |peak, s| peak.max(s.abs()))
        };
        let ringback = synthesize_call_tone(Ringback, rate as u32);
        assert!(
            window_peak(&ringback, 0.2, 0.8) > 0.01,
            "ringback sounds in its first half"
        );
        assert!(
            window_peak(&ringback, 2.2, 2.8) < 0.001,
            "ringback rests in its second half"
        );
        let ringtone = synthesize_call_tone(Ringtone, rate as u32);
        assert!(
            window_peak(&ringtone, 0.2, 0.8) > 0.01,
            "ringtone first burst sounds"
        );
        assert!(
            window_peak(&ringtone, 1.2, 1.8) < 0.001,
            "ringtone rests between bursts"
        );
        assert!(
            window_peak(&ringtone, 2.2, 2.8) > 0.01,
            "ringtone second burst sounds"
        );
        let busy = synthesize_call_tone(Busy, rate as u32);
        assert!(
            window_peak(&busy, 0.05, 0.2) > 0.01,
            "busy first pulse sounds"
        );
        assert!(
            window_peak(&busy, 0.3, 0.45) < 0.001,
            "busy rests between pulses"
        );
        let connecting = synthesize_call_tone(Connecting, rate as u32);
        assert!(
            window_peak(&connecting, 0.05, 0.2) > 0.01,
            "connecting first blip sounds"
        );
        assert!(
            window_peak(&connecting, 0.3, 0.9) < 0.001,
            "connecting rests between blips"
        );
    }
}

#[cfg(test)]
mod device_switch_tests {
    use super::*;

    #[test]
    fn call_device_requests_advance_generation_and_apply_once() {
        let before = call_device_generation();
        apply_call_devices(CallDeviceSelection {
            mic: "mic-a".into(),
            camera: "cam-a".into(),
            speaker: "spk-a".into(),
            gain: 150,
        });
        let after = call_device_generation();
        assert_eq!(after, before.wrapping_add(1));
        assert_eq!(mic_gain_percent(), 150);
        assert_eq!(selected_mic_device(), "mic-a");
        assert_eq!(selected_camera_device(), "cam-a");
        assert_eq!(selected_speaker_device(), "spk-a");
        let taken = take_call_device_request(before).expect("pending request");
        assert_eq!(taken.0, after);
        assert_eq!(taken.1.mic, "mic-a");
        assert_eq!(taken.1.speaker, "spk-a");
        assert_eq!(taken.1.gain, 150);
        assert!(
            take_call_device_request(after).is_none(),
            "a generation applies exactly once"
        );

        apply_call_devices(CallDeviceSelection {
            mic: String::new(),
            camera: String::new(),
            speaker: String::new(),
            gain: 250,
        });
        assert_eq!(mic_gain_percent(), 200, "gain clamps to 200%");
        assert_eq!(selected_speaker_device(), "");
        assert_eq!(
            take_call_device_request(after).map(|(_, sel)| sel.gain),
            Some(200)
        );

        set_mic_gain_percent(100);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        classify_inbound_codec, next_outbound_video_au, parse_native_camera_capture_setting,
        pli_target_ssrc, rtcp_sender_ssrc, InboundCodec,
    };
    use crate::call::CallCodecs;

    const IDR_AU: [u8; 4] = [0, 0, 1, 0x65];
    const DELTA_AU: [u8; 4] = [0, 0, 1, 0x41];

    #[test]
    fn native_camera_flag_is_opt_in() {
        for raw in [None, Some(""), Some("0"), Some("false"), Some("ffmpeg")] {
            assert!(!parse_native_camera_capture_setting(raw), "{raw:?}");
        }
        for raw in [Some("1"), Some("true"), Some("native"), Some(" NATIVE ")] {
            assert!(parse_native_camera_capture_setting(raw), "{raw:?}");
        }
    }

    #[test]
    fn outbound_video_waits_for_a_live_idr() {
        let mut sent_first_live_idr = false;
        assert_eq!(
            next_outbound_video_au(Some(DELTA_AU.to_vec()), &mut sent_first_live_idr),
            None
        );
        assert_eq!(
            next_outbound_video_au(Some(IDR_AU.to_vec()), &mut sent_first_live_idr),
            Some(IDR_AU.to_vec())
        );
        assert!(sent_first_live_idr);
        assert_eq!(
            next_outbound_video_au(Some(DELTA_AU.to_vec()), &mut sent_first_live_idr),
            Some(DELTA_AU.to_vec())
        );
        assert_eq!(next_outbound_video_au(None, &mut sent_first_live_idr), None);
    }

    #[test]
    fn pli_target_prefers_primary_video_ssrc() {
        assert_eq!(
            pli_target_ssrc(0xAAAA_0001, 0xBBBB_0002, 0xCCCC_0003),
            0xAAAA_0001,
            "primary wins even when another publisher was seen last"
        );
        assert_eq!(pli_target_ssrc(0, 0x1234_5678, 0x9ABC_DEF0), 0x1234_5678);
        assert_eq!(pli_target_ssrc(0, 0, 0x9ABC_DEF0), 0x9ABC_DEF0);
        assert_eq!(pli_target_ssrc(0, 0, 0), 0);
    }

    #[test]
    fn inbound_codec_dispatch_uses_negotiated_pts() {
        let codecs = CallCodecs {
            audio_pt: 114,
            audio_pts: vec![(113, 48000), (114, 16000)],
            video_pts: vec![99],
            unsupported_video_pts: vec![121],
            audio_codec: "opus/16000/1".into(),
            video_codecs: vec!["h264".into(), "hevc".into()],
            negotiated: true,
        };
        assert_eq!(classify_inbound_codec(&codecs, 114, 0x03), InboundCodec::Audio);
        assert_eq!(
            classify_inbound_codec(&codecs, 113, 0x03),
            InboundCodec::Audio,
            "non-preferred announced Opus PT stays accepted"
        );
        assert_eq!(
            classify_inbound_codec(&codecs, 115, 0x03),
            InboundCodec::Other,
            "unannounced PT is not accepted"
        );
        assert_eq!(codecs.audio_clock_rate_for(113), Some(48000));
        assert_eq!(
            classify_inbound_codec(&codecs, 112, 0x03),
            InboundCodec::Audio,
            "the answer always advertises our Opus at 112"
        );
        assert_eq!(classify_inbound_codec(&codecs, 99, 0x0E), InboundCodec::H264);
        assert_eq!(
            classify_inbound_codec(&codecs, 98, 0x0E),
            InboundCodec::H264,
            "Zalo fragment PT stays accepted"
        );
        assert_eq!(
            classify_inbound_codec(&codecs, 121, 0x0E),
            InboundCodec::Unsupported,
            "HEVC is never fed to the H.264 decoder"
        );
        assert_eq!(classify_inbound_codec(&codecs, 97, 0x0E), InboundCodec::Other);

        let legacy = CallCodecs::default();
        assert_eq!(classify_inbound_codec(&legacy, 112, 0x04), InboundCodec::Audio);
        assert_eq!(classify_inbound_codec(&legacy, 113, 0x04), InboundCodec::Other);
        assert_eq!(classify_inbound_codec(&legacy, 97, 0x0E), InboundCodec::H264);
        assert_eq!(classify_inbound_codec(&legacy, 121, 0x0E), InboundCodec::Unsupported);

        let pcmu_only = CallCodecs {
            audio_pt: 0,
            audio_pts: Vec::new(),
            video_pts: vec![99],
            unsupported_video_pts: Vec::new(),
            audio_codec: "PCMU".into(),
            video_codecs: vec!["h264".into()],
            negotiated: true,
        };
        assert!(!pcmu_only.has_opus());
        assert_eq!(
            classify_inbound_codec(&pcmu_only, 0, 0x03),
            InboundCodec::Unsupported
        );
        assert_eq!(
            classify_inbound_codec(&pcmu_only, 112, 0x03),
            InboundCodec::Other
        );
    }

    #[test]
    fn extra_leg_negotiated_pts_classify_while_primary_defaults_do_not() {
        let primary = CallCodecs::default();
        let leg = CallCodecs {
            audio_pt: 113,
            audio_pts: vec![(113, 16000)],
            video_pts: vec![99],
            negotiated: true,
            ..CallCodecs::default()
        };
        assert_eq!(
            classify_inbound_codec(&leg, 113, 0x03),
            InboundCodec::Audio,
            "member2 opus at its own negotiated PT 113 is accepted on its leg"
        );
        assert_eq!(classify_inbound_codec(&leg, 99, 0x0E), InboundCodec::H264);
        assert_eq!(
            classify_inbound_codec(&primary, 113, 0x03),
            InboundCodec::Other,
            "PT 113 under the primary defaults would be dropped as Other"
        );
    }

    #[test]
    fn rtcp_sender_ssrc_reads_sr_and_rr_only() {
        let mut sr = vec![0x80u8, 200, 0, 6];
        sr.extend_from_slice(&0x0102_0304u32.to_be_bytes());
        assert_eq!(rtcp_sender_ssrc(&sr), Some(0x0102_0304));
        let mut rr = vec![0x80u8, 201, 0, 1];
        rr.extend_from_slice(&0x0A0B_0C0Du32.to_be_bytes());
        assert_eq!(rtcp_sender_ssrc(&rr), Some(0x0A0B_0C0D));
        let pli = vec![0x81u8, 206, 0, 2, 0, 0, 0, 1];
        assert_eq!(rtcp_sender_ssrc(&pli), None);
        assert_eq!(rtcp_sender_ssrc(&[]), None);
    }
}

#[cfg(test)]
mod capture_enhancement_tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt()
    }

    fn lcg_noise(state: &mut u64, amp: f32) -> Vec<f32> {
        (0..FRAME_SAMPLES)
            .map(|_| {
                *state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let unit = ((*state >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0;
                unit * amp
            })
            .collect()
    }

    #[test]
    fn noise_suppressor_reduces_steady_noise() {
        let mut ns = NoiseSuppressor::new();
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        let mut last_in = Vec::new();
        let mut last_out = Vec::new();
        for _ in 0..120 {
            let mut frame = lcg_noise(&mut state, 0.05);
            last_in = frame.clone();
            ns.process(&mut frame);
            last_out = frame;
        }
        assert!(
            rms(&last_in) > 0.02,
            "input noise should have energy: {}",
            rms(&last_in)
        );
        assert!(
            rms(&last_out) < 0.7 * rms(&last_in),
            "steady noise must be attenuated: in={} out={}",
            rms(&last_in),
            rms(&last_out)
        );
    }

    #[test]
    fn noise_suppressor_keeps_a_speech_band_tone() {
        let mut ns = NoiseSuppressor::new();
        let mut state = 0x0BAD_F00D_DEAD_BEEFu64;
        for _ in 0..120 {
            let mut frame = lcg_noise(&mut state, 0.02);
            ns.process(&mut frame);
        }
        let mut last_in = Vec::new();
        let mut last_out = Vec::new();
        for i in 0..8 {
            let mut frame: Vec<f32> = (0..FRAME_SAMPLES)
                .map(|n| {
                    let t = (i * FRAME_SAMPLES + n) as f32 / SAMPLE_RATE as f32;
                    0.3 * (std::f32::consts::TAU * 440.0 * t).sin()
                })
                .collect();
            last_in = frame.clone();
            ns.process(&mut frame);
            last_out = frame;
        }
        assert!(
            rms(&last_out) > 0.5 * rms(&last_in),
            "speech-band tone must survive: in={} out={}",
            rms(&last_in),
            rms(&last_out)
        );
    }

    #[test]
    fn bitrate_args_scale_encoder_targets() {
        let base = build_camera_ffmpeg_output_args_for_bitrate(750_000);
        let default_args: Vec<String> = build_camera_ffmpeg_output_args()
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(base, default_args);
        let low = build_camera_ffmpeg_output_args_for_bitrate(300_000);
        let pair = |args: &[String], flag: &str| {
            args.windows(2)
                .find(|w| w[0] == flag)
                .map(|w| w[1].clone())
                .unwrap_or_default()
        };
        assert_eq!(pair(&low, "-b:v"), "300k");
        assert_eq!(pair(&low, "-maxrate"), "375k");
        assert_eq!(pair(&low, "-bufsize"), "150k");
        assert!(low.iter().any(|a| a.contains("keyint=24")));
    }

    static APM_TOGGLE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_apm_toggles() -> std::sync::MutexGuard<'static, ()> {
        APM_TOGGLE_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn adaptation_and_noise_toggles_default_off() {
        let _guard = lock_apm_toggles();
        assert!(!call_adaptation_enabled());
        assert!(!noise_suppression_enabled());
        set_call_adaptation_enabled(true);
        set_noise_suppression_enabled(true);
        assert!(call_adaptation_enabled());
        assert!(noise_suppression_enabled());
        set_call_adaptation_enabled(false);
        set_noise_suppression_enabled(false);
    }

    #[test]
    fn call_apm_toggles_default_on() {
        let _guard = lock_apm_toggles();
        assert!(call_aec_enabled());
        assert!(call_agc_enabled());
        assert!(!noise_suppression_enabled());
    }

    #[test]
    fn apm_toggle_apply_config() {
        let _guard = lock_apm_toggles();
        set_noise_suppression_enabled(false);
        set_call_aec_enabled(true);
        set_call_agc_enabled(true);
        let mut apm = CallApm::new();
        let mut frame = vec![0.1f32; FRAME_SAMPLES];
        apm.process_frame(&mut frame);
        let applied_before = apm.applied_configs;
        set_call_aec_enabled(false);
        set_call_agc_enabled(false);
        set_noise_suppression_enabled(true);
        for _ in 0..3 {
            apm.push_render(&[0.0; APM_FRAME_SAMPLES]);
            let mut frame = vec![0.05f32; FRAME_SAMPLES];
            apm.process_frame(&mut frame);
            assert!(frame.iter().all(|s| s.is_finite()));
        }
        assert_eq!(
            apm.applied_configs,
            applied_before + 1,
            "one apply per config generation"
        );
        assert_eq!(apm.applied_generation, apm_config_generation());
        set_noise_suppression_enabled(false);
        set_call_aec_enabled(true);
        set_call_agc_enabled(true);
    }

    fn test_apm(aec: bool, ns: bool, agc: bool) -> CallApm {
        CallApm::with_options(ApmOptions { aec, ns, agc })
    }

    fn energy(samples: &[f32]) -> f32 {
        samples.iter().map(|s| s * s).sum()
    }

    #[test]
    fn apm_cancels_delayed_attenuated_echo() {
        let mut apm = test_apm(true, false, false);
        apm.set_stream_delay_ms(60);
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        let mut history: Vec<Vec<f32>> = Vec::new();
        let mut echo_in = Vec::new();
        let mut echo_out = Vec::new();
        for i in 0..400 {
            let render: Vec<f32> = (0..APM_FRAME_SAMPLES)
                .map(|_| {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let unit = ((state >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0;
                    unit * 0.2
                })
                .collect();
            history.push(render.clone());
            let delayed = if i >= 6 {
                history[i - 6].clone()
            } else {
                vec![0.0; APM_FRAME_SAMPLES]
            };
            let capture: Vec<f32> = delayed.iter().map(|s| s * 0.4).collect();
            apm.push_render(&render);
            let mut frame = capture.clone();
            apm.process_frame(&mut frame);
            if i >= 300 {
                echo_in.extend_from_slice(&capture);
                echo_out.extend_from_slice(&frame);
            }
        }
        let erle_db = 10.0 * (energy(&echo_in) / energy(&echo_out).max(1e-12)).log10();
        assert!(erle_db >= 15.0, "ERLE {erle_db:.1} dB below 15 dB");
    }

    #[test]
    fn apm_keeps_near_end_during_double_talk() {
        let mut apm = test_apm(true, false, false);
        apm.set_stream_delay_ms(60);
        let mut state = 0x0BAD_F00D_DEAD_BEEFu64;
        let mut history: Vec<Vec<f32>> = Vec::new();
        let mut near_in = Vec::new();
        let mut near_out = Vec::new();
        let mut tone_idx = 0usize;
        for i in 0..400 {
            let render: Vec<f32> = (0..APM_FRAME_SAMPLES)
                .map(|_| {
                    state = state
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let unit = ((state >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0;
                    unit * 0.2
                })
                .collect();
            history.push(render.clone());
            let delayed = if i >= 6 {
                history[i - 6].clone()
            } else {
                vec![0.0; APM_FRAME_SAMPLES]
            };
            let near: Vec<f32> = (0..APM_FRAME_SAMPLES)
                .map(|n| {
                    let t = (tone_idx + n) as f32 / SAMPLE_RATE as f32;
                    0.3 * (std::f32::consts::TAU * 440.0 * t).sin()
                })
                .collect();
            let mut capture: Vec<f32> = delayed.iter().map(|s| s * 0.4).collect();
            for (c, n) in capture.iter_mut().zip(near.iter()) {
                *c += *n;
            }
            tone_idx += APM_FRAME_SAMPLES;
            apm.push_render(&render);
            let mut frame = capture;
            apm.process_frame(&mut frame);
            if i >= 300 {
                near_in.extend_from_slice(&near);
                near_out.extend_from_slice(&frame);
            }
        }
        let retention = energy(&near_out) / energy(&near_in).max(1e-12);
        assert!(
            retention >= 0.4,
            "near-end retention {retention:.3} below 0.4"
        );
    }

    #[test]
    fn apm_render_reference_is_bounded() {
        let mut queue = ApmRenderQueue::new(8);
        for i in 0..100 {
            let frame = [i as f32; APM_FRAME_SAMPLES];
            queue.push_samples(&frame);
            assert!(queue.len() <= 8 * APM_FRAME_SAMPLES);
        }
        let mut out = [0.0f32; APM_FRAME_SAMPLES];
        queue.pop_into(&mut out);
        assert!(
            out.iter().all(|&s| s == 92.0),
            "queue must keep the newest 8 frames"
        );
    }

    #[test]
    fn apm_render_trim_keeps_alignment() {
        let mut queue = ApmRenderQueue::new(8);
        queue.push_samples(&[1.0, 2.0, 3.0, 4.0]);
        queue.trim(2);
        let mut out = [0.0f32; APM_FRAME_SAMPLES];
        queue.pop_into(&mut out);
        assert_eq!(&out[..4], &[3.0, 4.0, 0.0, 0.0]);
    }

    #[test]
    fn apm_bridge_and_inbound_render_pair_by_segment() {
        let mut apm = test_apm(true, false, false);
        for i in 0..4u32 {
            apm.push_bridge_render(&[0.03 * (i + 1) as f32; APM_FRAME_SAMPLES]);
        }
        for i in 0..4u32 {
            apm.push_render(&[0.02 * (i + 1) as f32; APM_FRAME_SAMPLES]);
            let mut out = [0.0f32; APM_FRAME_SAMPLES];
            apm.pop_render_into(&mut out);
            let expected = 0.05 * (i + 1) as f32;
            assert!(
                out.iter().all(|&s| (s - expected).abs() < 1e-6),
                "segment {i} must pair inbound and bridge segments with the sum {expected}"
            );
            assert_eq!(apm.render.len(), 0, "inbound segment {i} not consumed once");
            assert_eq!(
                apm.bridge_render.len(),
                (3 - i as usize) * APM_FRAME_SAMPLES,
                "bridge segment {i} not consumed once"
            );
        }
        apm.push_render(&[0.25; APM_FRAME_SAMPLES]);
        let mut out = [0.0f32; APM_FRAME_SAMPLES];
        apm.pop_render_into(&mut out);
        assert!(
            out.iter().all(|&s| s == 0.25),
            "an empty bridge queue must leave the inbound render unchanged"
        );
    }

    #[test]
    fn apm_cancels_delayed_summed_inbound_and_bridge_echo() {
        let mut apm = test_apm(true, false, false);
        apm.set_stream_delay_ms(60);
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut draw = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((state >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
        };
        let mut inbound_history: Vec<Vec<f32>> = Vec::new();
        let mut bridge_history: Vec<Vec<f32>> = Vec::new();
        let mut echo_in = Vec::new();
        let mut echo_out = Vec::new();
        let mut max_render_len = 0usize;
        let mut max_bridge_len = 0usize;
        for i in 0..400 {
            let inbound: Vec<f32> = (0..FRAME_SAMPLES).map(|_| draw() * 0.2).collect();
            let bridge: Vec<f32> = (0..FRAME_SAMPLES).map(|_| draw() * 0.2).collect();
            inbound_history.push(inbound.clone());
            bridge_history.push(bridge.clone());
            let delayed: Vec<f32> = if i >= 3 {
                inbound_history[i - 3]
                    .iter()
                    .zip(bridge_history[i - 3].iter())
                    .map(|(a, b)| a + b)
                    .collect()
            } else {
                vec![0.0; FRAME_SAMPLES]
            };
            let capture: Vec<f32> = delayed.iter().map(|s| s * 0.4).collect();
            apm.push_bridge_render(&bridge);
            max_bridge_len = max_bridge_len.max(apm.bridge_render.len());
            max_render_len = max_render_len.max(apm.render.len());
            assert_eq!(apm.bridge_render.len(), FRAME_SAMPLES, "iteration {i}");
            let mut frame = capture.clone();
            apm.process_frame(&mut frame);
            assert_eq!(apm.render.len(), 0, "iteration {i} inbound render not consumed");
            assert_eq!(
                apm.bridge_render.len(),
                0,
                "iteration {i} bridge render not consumed"
            );
            apm.push_render(&inbound);
            max_render_len = max_render_len.max(apm.render.len());
            assert_eq!(apm.render.len(), FRAME_SAMPLES, "iteration {i}");
            if i >= 300 {
                echo_in.extend_from_slice(&capture);
                echo_out.extend_from_slice(&frame);
            }
        }
        assert!(
            max_render_len <= FRAME_SAMPLES,
            "inbound render depth grew to {max_render_len} samples"
        );
        assert!(
            max_bridge_len <= FRAME_SAMPLES,
            "bridge render depth grew to {max_bridge_len} samples"
        );
        let erle_db = 10.0 * (energy(&echo_in) / energy(&echo_out).max(1e-12)).log10();
        assert!(erle_db >= 15.0, "ERLE {erle_db:.1} dB below 15 dB");
    }

    #[test]
    fn apm_playback_trim_drops_oldest_render_not_newest() {
        let mut apm = test_apm(true, false, false);
        apm.push_render(&[1.0; FRAME_SAMPLES]);
        apm.push_render_trimmed(2 * FRAME_SAMPLES, &[3.0; FRAME_SAMPLES]);
        assert_eq!(apm.render.len(), FRAME_SAMPLES);
        let mut out = [0.0f32; APM_FRAME_SAMPLES];
        apm.render.pop_into(&mut out);
        assert!(
            out.iter().all(|&s| s == 3.0),
            "the newest segment must survive a playback trim larger than the queue"
        );
        apm.push_render_trimmed(APM_FRAME_SAMPLES, &[4.0; APM_FRAME_SAMPLES]);
        apm.render.pop_into(&mut out);
        assert!(
            out.iter().all(|&s| s == 4.0),
            "the oldest segment must be trimmed before the newest is appended"
        );
        assert_eq!(apm.render.len(), 0);
    }

    #[test]
    fn agc_lifts_quiet_input() {
        let mut apm = test_apm(false, false, true);
        let mut input_all = Vec::new();
        let mut output_all = Vec::new();
        for i in 0..200 {
            let t0 = i * APM_FRAME_SAMPLES;
            let input: Vec<f32> = (0..APM_FRAME_SAMPLES)
                .map(|n| {
                    0.01 * (std::f32::consts::TAU * 1000.0 * (t0 + n) as f32 / SAMPLE_RATE as f32)
                        .sin()
                })
                .collect();
            apm.push_render(&[0.0; APM_FRAME_SAMPLES]);
            let mut frame = input.clone();
            apm.process_frame(&mut frame);
            input_all.extend_from_slice(&input);
            output_all.extend_from_slice(&frame);
        }
        let lift_db = 20.0 * (rms(&output_all) / rms(&input_all)).log10();
        assert!(lift_db >= 6.0, "AGC lifted only {lift_db:.2} dB");
        assert!(output_all.iter().all(|s| s.abs() < 1.0));
    }

    #[test]
    fn agc_limiter_prevents_clipping() {
        let mut apm = test_apm(false, false, true);
        let mut peak = 0.0f32;
        for i in 0..200 {
            let t0 = i * APM_FRAME_SAMPLES;
            let input: Vec<f32> = (0..APM_FRAME_SAMPLES)
                .map(|n| {
                    (std::f32::consts::TAU * 1000.0 * (t0 + n) as f32 / SAMPLE_RATE as f32).sin()
                })
                .collect();
            apm.push_render(&[0.0; APM_FRAME_SAMPLES]);
            let mut frame = input;
            apm.process_frame(&mut frame);
            if i >= 100 {
                peak = frame.iter().fold(peak, |m, s| m.max(s.abs()));
            }
        }
        assert!(peak < 0.99, "AGC limiter let peak {peak:.4} through");
    }

    #[test]
    fn hpf_removes_dc_offset() {
        let mut apm = test_apm(false, false, false);
        let mut abs_sum = 0.0f64;
        let mut count = 0usize;
        for i in 0..100 {
            let mut frame = [0.3f32; APM_FRAME_SAMPLES];
            apm.push_render(&[0.0; APM_FRAME_SAMPLES]);
            apm.process_frame(&mut frame);
            if i >= 50 {
                abs_sum += frame.iter().map(|s| s.abs() as f64).sum::<f64>();
                count += frame.len();
            }
        }
        let mean_abs = abs_sum / count as f64;
        assert!(mean_abs < 0.02, "HPF left DC {mean_abs:.4}");
    }

    #[test]
    fn apm_frame_contract() {
        let mut apm = test_apm(true, false, true);
        apm.push_render(&[0.5; APM_FRAME_SAMPLES]);
        let mut frame: Vec<f32> = (0..FRAME_SAMPLES)
            .map(|i| ((i as f32) * 0.05).sin() * 0.2)
            .collect();
        apm.process_frame(&mut frame);
        assert_eq!(frame.len(), FRAME_SAMPLES);
        assert!(frame.iter().all(|s| s.is_finite()));
        assert_eq!(apm.render.len(), 0, "320 samples consume two render chunks");

        let mut short = vec![0.1f32; APM_FRAME_SAMPLES / 2];
        apm.process_frame(&mut short);
        assert_eq!(short.len(), APM_FRAME_SAMPLES / 2);
        assert!(short.iter().all(|s| s.is_finite()));
    }
    #[test]
    fn ladder_steps_opus_down_under_sustained_loss_and_back_up_with_hysteresis() {
        let mut ladder = SenderAdaptation::new();
        assert_eq!(ladder.profile().level, 0);
        assert_eq!(ladder.profile().opus_bps, 24_000);
        assert!(ladder.profile().video_tx);

        let lossy = SenderQualitySample {
            loss_fraction: 0.12,
            jitter_ms: 10.0,
            remb_bps: None,
        };
        for sec in 0..8 {
            ladder.observe(&lossy, Duration::from_secs(sec));
        }
        assert!(ladder.profile().level >= 1, "sustained loss must step down");
        assert_eq!(ladder.profile().opus_bps, 16_000);

        let clean = SenderQualitySample {
            loss_fraction: 0.0,
            jitter_ms: 5.0,
            remb_bps: Some(2_500_000),
        };
        let after_down = ladder.profile().level;
        ladder.observe(&clean, Duration::from_secs(9));
        ladder.observe(&clean, Duration::from_secs(12));
        assert_eq!(
            ladder.profile().level,
            after_down,
            "short clean spell must not step back up"
        );
        for sec in 13..40 {
            ladder.observe(&clean, Duration::from_secs(sec));
        }
        assert!(
            ladder.profile().level < after_down,
            "long clean spell steps one level up"
        );
    }

    #[test]
    fn ladder_cuts_video_only_after_sustained_high_loss() {
        let mut ladder = SenderAdaptation::new();
        let heavy = SenderQualitySample {
            loss_fraction: 0.55,
            jitter_ms: 20.0,
            remb_bps: None,
        };
        ladder.observe(&heavy, Duration::from_secs(6));
        assert!(ladder.profile().video_tx);
        ladder.observe(&heavy, Duration::from_secs(8));
        assert!(ladder.profile().video_tx, "video cut needs about 3 s of high loss");
        for sec in 9..16 {
            ladder.observe(&heavy, Duration::from_secs(sec));
        }
        assert!(!ladder.profile().video_tx);
        assert_eq!(ladder.profile().level, 3);
        assert!(ladder.profile().opus_bps <= 16_000);
    }

    #[test]
    fn ladder_does_not_oscillate_on_alternating_samples() {
        let mut ladder = SenderAdaptation::new();
        let mut level_changes = 0usize;
        let mut prev = ladder.profile().level;
        for sec in 0..60 {
            let lossy = sec % 2 == 0;
            let sample = SenderQualitySample {
                loss_fraction: if lossy { 0.12 } else { 0.0 },
                jitter_ms: 5.0,
                remb_bps: None,
            };
            ladder.observe(&sample, Duration::from_secs(sec));
            if ladder.profile().level != prev {
                level_changes += 1;
                prev = ladder.profile().level;
            }
        }
        assert!(level_changes <= 2, "alternating samples caused {level_changes} steps");
    }

    #[test]
    fn opus_steps_are_exactly_24k_16k_8k() {
        assert_eq!(SenderProfile::for_level(0).opus_bps, 24_000);
        assert_eq!(SenderProfile::for_level(1).opus_bps, 16_000);
        assert_eq!(SenderProfile::for_level(2).opus_bps, 8_000);
        assert_eq!(SenderProfile::for_level(3).opus_bps, 8_000);
        assert!(!SenderProfile::for_level(3).video_tx);
    }

    /// A stepped-down ladder target from a previous call must not leak into
    /// the next media loop: resetting restores the level-0 fps and bitrate.
    #[test]
    fn video_targets_reset_to_level0() {
        set_video_target_bps(SenderProfile::for_level(2).video_bps);
        set_video_target_fps(SenderProfile::for_level(2).video_fps);
        reset_video_targets_to_level0();
        assert_eq!(video_target_bps(), SenderProfile::for_level(0).video_bps);
        assert_eq!(video_target_fps(), SenderProfile::for_level(0).video_fps);
    }
}
/// Lifecycle of one file inside the active upload batch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadFileState {
    #[default]
    Pending,
    Uploading,
    Sent,
    Failed,
    Cancelled,
}

impl UploadFileState {
    /// Vietnamese label for the per-file bar.
    pub fn label_vi(self) -> &'static str {
        match self {
            UploadFileState::Pending => "Chờ gửi",
            UploadFileState::Uploading => "Đang tải lên",
            UploadFileState::Sent => "Đã gửi",
            UploadFileState::Failed => "Lỗi",
            UploadFileState::Cancelled => "Đã hủy",
        }
    }

    /// Whether no further update will arrive for this file.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            UploadFileState::Sent | UploadFileState::Failed | UploadFileState::Cancelled
        )
    }
}

/// Per-file upload progress rendered by the composer surface.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct UploadFileProgress {
    pub path: std::path::PathBuf,
    pub index: usize,
    pub total_files: usize,
    pub done_chunks: u64,
    pub total_chunks: u64,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub state: UploadFileState,
}

impl UploadFileProgress {
    /// File name shown on its bar.
    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }

    /// Uploaded fraction in `0.0..=1.0` for the per-file bar.
    pub fn fraction(&self) -> f32 {
        match self.state {
            UploadFileState::Sent => 1.0,
            UploadFileState::Pending => 0.0,
            _ if self.total_chunks > 0 => {
                (self.done_chunks as f32 / self.total_chunks as f32).clamp(0.0, 1.0)
            }
            _ if self.total_bytes > 0 => {
                (self.done_bytes as f32 / self.total_bytes as f32).clamp(0.0, 1.0)
            }
            _ => 0.0,
        }
    }
}

/// Snapshot of the active (or just finished) upload batch.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct UploadBatchProgress {
    pub files: Vec<UploadFileProgress>,
    pub active: bool,
}

impl UploadBatchProgress {
    pub fn total_files(&self) -> usize {
        self.files.len()
    }

    pub fn done_files(&self) -> usize {
        self.files.iter().filter(|f| f.state.is_terminal()).count()
    }

    pub fn done_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.done_bytes).sum()
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.total_bytes).sum()
    }

    /// Overall fraction in `0.0..=1.0` for the batch bar.
    pub fn fraction(&self) -> f32 {
        let total = self.total_bytes();
        if total > 0 {
            (self.done_bytes() as f32 / total as f32).clamp(0.0, 1.0)
        } else if self.total_files() > 0 {
            self.done_files() as f32 / self.total_files() as f32
        } else {
            0.0
        }
    }

    /// Vietnamese summary line for the composer panel.
    pub fn summary_vi(&self) -> String {
        let total = self.total_files();
        if self.active {
            format!(
                "Đang gửi tệp {}/{} ({}%)",
                self.done_files(),
                total,
                (self.fraction() * 100.0).round() as u32
            )
        } else {
            let count = |state: UploadFileState| self.files.iter().filter(|f| f.state == state).count();
            format!(
                "Đã kết thúc gửi tệp: {} thành công, {} lỗi, {} đã hủy",
                count(UploadFileState::Sent),
                count(UploadFileState::Failed),
                count(UploadFileState::Cancelled)
            )
        }
    }
}

#[cfg(test)]
mod ingress_routing_tests {
    use super::{
        audio_format_is_supported, AUDIO_JB_MAX_STREAMS, audio_report_target, AudioConfigCandidate,
        BoundedAudioBuffer, bridge_mix_allowed, build_video_rtcp_report, CAM_AU_QUEUE_DEPTH,
        CamAuSender, CAMERA_OWNERSHIP, CameraCaptureProcess, CameraLane, CameraLoopGuard,
        CameraOwnership, CaptureKillOutcome, clamp_sample_rate_to_range, clear_peer_bridge_audio,
        discard_queued_playback_without_speaker, discard_rtcp_inbox_older_than, drain_rtcp_inbox,
        drain_rtcp_inbox_for_peers, extra_video_admission, extra_video_next_tex_num,
        extra_video_promotion_candidate, extra_video_rx_expired, EXTRA_VIDEO_STREAM_MAX,
        ExtraVideoAdmission, ExtraVideoSlotInfo, f32_sample_to_i16, f32_sample_to_u16,
        FRAME_SAMPLES, group_call_tile_texture_key, i16_sample_to_f32, ingress_slot_ready,
        live_slot, media_startup_outcome, MediaStartup, mix_peer_bridge_audio, PEER_AUDIO_BRIDGE,
        PerSsrcRxStats, pick_audio_config_candidate, pli_target_ssrc, push_peer_bridge_audio,
        push_rtcp_inbox, push_rtcp_inbox_for_slot, push_rtcp_inbox_for_slot_cell,
        push_rtcp_inbox_for_slot_cell_peer, push_rtcp_inbox_peer, relay_header_token,
        relay_token_decision, RelayTokenAction, REMOTE_VIDEO_IDLE_TIMEOUT,
        remote_video_texture_key, RemoteVideoKey, RTCP_INBOX, RxStats, shared_cam_clear,
        shared_cam_clear_if_generation, shared_cam_current_idr, shared_cam_idr_is_current,
        shared_cam_publish, shared_cam_pull, SharedCamState, slot_generation_is_current,
        slot_owns_primary_resources, u16_sample_to_f32, video_path_active, video_report_block,
        video_report_target, video_ssrc_is_primary, with_camera_capture_lease,
    };
    use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    static INBOX_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static BRIDGE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static CAMERA_OWNERSHIP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn locked_inbox() -> std::sync::MutexGuard<'static, ()> {
        let guard = INBOX_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(mut q) = RTCP_INBOX.lock() {
            q.clear();
        }
        guard
    }

    fn locked_bridge() -> std::sync::MutexGuard<'static, ()> {
        let guard = BRIDGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(bridge) = PEER_AUDIO_BRIDGE.lock() {
            for q in bridge.iter() {
                if let Ok(mut q) = q.lock() {
                    q.clear();
                }
            }
        }
        guard
    }

    /// One relay-framed media datagram with a 5-byte header carrying `token`.
    fn relay_packet(token: u32) -> Vec<u8> {
        let mut pkt = vec![0x0F];
        pkt.extend_from_slice(&token.to_le_bytes());
        pkt.extend_from_slice(&[0x80, 112, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0]);
        pkt
    }

    #[test]
    fn relay_header_token_reads_only_five_byte_headers() {
        assert_eq!(
            relay_header_token(&relay_packet(0x1234_5678)),
            Some(0x1234_5678)
        );
        let one_byte = [0x04u8, 0x80, 112, 0, 1];
        assert_eq!(relay_header_token(&one_byte), None);
        assert_eq!(relay_header_token(&[]), None);
    }

    #[test]
    fn inbound_token_is_observed_when_missing_and_never_drops_on_mismatch() {
        assert_eq!(relay_token_decision(0, Some(9)), RelayTokenAction::Observe(9));
        assert_eq!(relay_token_decision(9, Some(9)), RelayTokenAction::Keep);
        assert_eq!(
            relay_token_decision(9, Some(11)),
            RelayTokenAction::Mismatch(11)
        );
        assert_eq!(relay_token_decision(9, None), RelayTokenAction::Keep);
        assert_eq!(relay_token_decision(0, None), RelayTokenAction::Keep);
    }

    #[test]
    fn inbox_entries_are_never_split_by_token() {
        let pkt = relay_packet(5);
        assert_eq!(relay_header_token(&pkt), Some(5));
        assert_eq!(relay_token_decision(7, relay_header_token(&pkt)), RelayTokenAction::Mismatch(5));
    }

    #[test]
    fn only_the_newest_loop_of_a_slot_is_current() {
        assert!(slot_generation_is_current(3, 3));
        assert!(slot_generation_is_current(3, 4));
        assert!(!slot_generation_is_current(4, 3));
    }

    #[test]
    fn inbox_entries_are_drained_only_by_their_owning_slot() {
        let _guard = locked_inbox();
        push_rtcp_inbox_for_slot(0, b"primary");
        push_rtcp_inbox_for_slot(1, b"leg-1");
        push_rtcp_inbox_for_slot(2, b"leg-2");
        assert_eq!(drain_rtcp_inbox(1), vec![b"leg-1".to_vec()]);
        assert_eq!(drain_rtcp_inbox(2), vec![b"leg-2".to_vec()]);
        assert_eq!(drain_rtcp_inbox(0), vec![b"primary".to_vec()]);
        assert!(drain_rtcp_inbox(1).is_empty());
    }

    #[test]
    fn inbox_tag_resolves_to_the_slot_assigned_after_the_probe() {
        let _guard = locked_inbox();
        let leg = Arc::new(AtomicU16::new(u16::MAX));
        push_rtcp_inbox_for_slot_cell(&leg, b"candidate-1");
        leg.store(0, Ordering::Relaxed);
        assert!(drain_rtcp_inbox(1).is_empty());
        assert_eq!(drain_rtcp_inbox(0), vec![b"candidate-1".to_vec()]);
    }

    #[test]
    fn untagged_inbox_entries_stay_with_the_primary_slot() {
        let _guard = locked_inbox();
        push_rtcp_inbox(b"legacy");
        assert!(drain_rtcp_inbox(1).is_empty());
        assert!(drain_rtcp_inbox(2).is_empty());
        assert_eq!(drain_rtcp_inbox(0), vec![b"legacy".to_vec()]);
    }

    #[test]
    fn inbox_age_cut_discards_finished_session_leftovers() {
        let _guard = locked_inbox();
        push_rtcp_inbox_for_slot(1, b"stale");
        std::thread::sleep(std::time::Duration::from_millis(5));
        discard_rtcp_inbox_older_than(std::time::Duration::from_millis(1));
        assert!(drain_rtcp_inbox(1).is_empty());
    }

    #[test]
    fn video_rtcp_reports_only_a_known_video_ssrc() {
        assert_eq!(video_report_target(0, 0), None);
        assert_eq!(video_report_target(0, 0x0A18_0C31), Some(0x0A18_0C31));
        assert_eq!(
            video_report_target(0x1111_1111, 0x0A18_0C31),
            Some(0x1111_1111),
            "primary wins over the last-seen video SSRC"
        );
        assert_eq!(
            pli_target_ssrc(0, 0, 0x9ABC_DEF0),
            0x9ABC_DEF0,
            "PLI keeps the peer-SSRC fallback"
        );
        assert_eq!(
            pli_target_ssrc(0x1111_1111, 0x2222_2222, 0x3333_3333),
            0x1111_1111,
            "PLI targets the primary even when another publisher was seen last"
        );
    }

    #[test]
    fn video_path_stays_active_on_an_upgraded_call_with_camera_off() {
        assert!(!video_path_active(false, false), "audio-only loop stays quiet");
        assert!(
            video_path_active(true, false),
            "voice-to-video upgrade keeps RTCP/PLI/negotiate on with the camera off"
        );
        assert!(video_path_active(false, true), "local camera engages the path");
        assert!(video_path_active(true, true));
    }

    #[test]
    fn per_ssrc_rx_stats_isolate_interleaved_publishers() {
        const A: u32 = 0x1111_1111;
        const B: u32 = 0x2222_2222;
        let mut rx = PerSsrcRxStats::new(90_000, 6);
        for i in 0..10u16 {
            let a_seq = 100 + i;
            assert!(!rx.update(A, a_seq, a_seq as u32 * 3000, a_seq as u64 * 33));
            match i {
                0 => assert!(!rx.update(B, 5000, 5000 * 3000, 5000 * 33)),
                1 => assert!(rx.update(B, 5003, 5003 * 3000, 5003 * 33)),
                2 => assert!(!rx.update(B, 5004, 5004 * 3000, 5004 * 33)),
                _ => {}
            }
        }
        let block_a = rx.block(A, 0, 0).expect("A block");
        assert_eq!(&block_a[0..4], &A.to_be_bytes());
        assert_eq!(&block_a[8..12], &109u32.to_be_bytes(), "A extended seq");
        assert_eq!(&block_a[5..8], &[0, 0, 0], "A lost total stays zero");
        assert_eq!(block_a[4], 0, "A fraction lost stays zero");
        let block_b = rx.block(B, 0, 0).expect("B block");
        assert_eq!(&block_b[8..12], &5004u32.to_be_bytes(), "B extended seq");
        assert_eq!(&block_b[5..8], &[0, 0, 2], "B lost total counts only B");
        assert_eq!(block_b[4], 102, "B fraction lost is 2 of 5");
        rx.update(B, 5005, 5005 * 3000, 5005 * 33);
        rx.update(B, 5006, 5006 * 3000, 5006 * 33);
        let block_a2 = rx.block(A, 0, 0).expect("A second block");
        assert_eq!(&block_a2[8..12], &109u32.to_be_bytes(), "B must not advance A");
        assert_eq!(block_a2[4], 0, "B must not enter A's interval");
    }

    #[test]
    fn per_ssrc_rx_stats_report_follows_promoted_primary() {
        const A: u32 = 0x1111_1111;
        const B: u32 = 0x2222_2222;
        let mut rx = PerSsrcRxStats::new(90_000, 6);
        for seq in [10u16, 11, 12] {
            rx.update(A, seq, seq as u32 * 3000, seq as u64 * 33);
        }
        assert!(!rx.update(B, 900, 900 * 3000, 900 * 33));
        assert!(rx.update(B, 903, 903 * 3000, 903 * 33));
        assert!(!rx.update(B, 904, 904 * 3000, 904 * 33));
        let primary_a = video_report_target(A, B).expect("primary A target");
        let block_a = rx.report_block(primary_a, 0, 0).expect("A block");
        assert_eq!(&block_a[8..12], &12u32.to_be_bytes());
        assert_eq!(&block_a[5..8], &[0, 0, 0]);
        let primary_b = video_report_target(B, A).expect("promoted B target");
        assert_eq!(primary_b, B);
        let block_b = rx.report_block(primary_b, 0, 0).expect("B block");
        assert_eq!(&block_b[0..4], &B.to_be_bytes());
        assert_eq!(&block_b[8..12], &904u32.to_be_bytes());
        assert_eq!(&block_b[5..8], &[0, 0, 2], "promoted report uses B-only stats");
    }

    #[test]
    fn per_ssrc_rx_stats_evicts_least_recently_updated_beyond_cap() {
        const A: u32 = 0x1111_1111;
        const B: u32 = 0x2222_2222;
        const C: u32 = 0x3333_3333;
        let mut rx = PerSsrcRxStats::new(90_000, 2);
        assert!(rx.is_empty());
        assert!(!rx.update(0, 1, 0, 0), "SSRC 0 is unattributable");
        assert!(!rx.started_for(0));
        assert_eq!(rx.block(0, 0, 0), None);
        assert_eq!(rx.report_block(0, 0, 0), None);
        rx.update(A, 1, 0, 0);
        rx.update(B, 1, 0, 0);
        rx.update(A, 2, 0, 0);
        rx.update(C, 1, 0, 0);
        assert_eq!(rx.len(), 2);
        assert!(rx.started_for(A));
        assert!(!rx.started_for(B), "least recently updated entry evicted");
        assert!(rx.started_for(C));
        rx.remove(C);
        assert!(!rx.started_for(C));
        assert_eq!(rx.len(), 1);
    }

    #[test]
    fn audio_report_block_uses_primary_audio_ssrc_only() {
        const A: u32 = 0x3333_3333;
        const B: u32 = 0x4444_4444;
        let mut rx = PerSsrcRxStats::new(16_000, AUDIO_JB_MAX_STREAMS);
        for seq in 1..=4u16 {
            rx.update(A, seq, seq as u32 * 320, seq as u64 * 20);
        }
        rx.update(B, 100, 100 * 320, 100 * 20);
        rx.update(B, 101, 101 * 320, 101 * 20);
        assert!(rx.update(B, 104, 104 * 320, 104 * 20));
        assert_eq!(audio_report_target(0), None);
        assert_eq!(audio_report_target(A), Some(A));
        let block = audio_report_target(A)
            .and_then(|ssrc| rx.block(ssrc, 0, 0))
            .expect("primary audio block");
        assert_eq!(&block[0..4], &A.to_be_bytes(), "never named after B");
        assert_eq!(&block[8..12], &4u32.to_be_bytes());
        assert_eq!(&block[5..8], &[0, 0, 0], "A lost total stays zero");
        let block_b = rx.block(B, 0, 0).expect("B block");
        assert_eq!(&block_b[5..8], &[0, 0, 2], "B lost total counted separately");
    }

    #[test]
    fn video_report_block_falls_back_to_a_zero_block_before_any_video() {
        let mut rx = RxStats::new(90_000);
        assert_eq!(video_report_block(&mut rx, 0, 0, 0), None);
        let zero = video_report_block(&mut rx, 0x0A18_0C31, 7, 8).expect("zero block");
        assert_eq!(&zero[0..4], &0x0A18_0C31u32.to_be_bytes());
        assert_eq!(&zero[4..16], &[0u8; 12]);
        assert_eq!(&zero[16..20], &7u32.to_be_bytes());
        assert_eq!(&zero[20..24], &8u32.to_be_bytes());
        rx.update_at(100, 0, 0);
        let real = video_report_block(&mut rx, 0x0A18_0C31, 0, 0).expect("stats block");
        assert_eq!(&real[8..12], &100u32.to_be_bytes(), "highest extended seq");
    }

    #[test]
    fn video_rtcp_keeps_the_audio_builder_and_appends_remb() {
        let block = video_report_block(&mut RxStats::new(90_000), 0x0102_0304, 0, 0);
        let pkt = build_video_rtcp_report(
            0xAA,
            (1, 2),
            3,
            4,
            5,
            block,
            Some((0x0102_0304, 750_000)),
        );
        assert_eq!(pkt[1], 200, "sender report first");
        assert_eq!(&pkt[4..8], &0xAAu32.to_be_bytes());
        let sdes = 28 + 24;
        assert_eq!(pkt[sdes + 1], 202, "empty SDES follows the SR");
        let remb = sdes + 12;
        assert_eq!(pkt[remb + 1], 206);
        assert_eq!(&pkt[remb + 12..remb + 16], b"REMB");
    }

    #[test]
    fn camera_queue_drops_instead_of_blocking_when_full() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let sender = CamAuSender {
            tx,
            dropped: dropped.clone(),
        };
        assert!(sender.offer(vec![1]));
        assert!(!sender.offer(vec![2]), "a full queue must drop, never block");
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        assert_eq!(rx.try_recv(), Ok(vec![1]));
        assert!(sender.offer(vec![3]), "room reappears once the loop drains");
        const { assert!(CAM_AU_QUEUE_DEPTH >= 2) };
    }

    #[test]
    fn inbox_follows_cells_renumbered_by_a_swap() {
        let _guard = locked_inbox();
        let promoted = Arc::new(AtomicU16::new(1));
        let demoted = Arc::new(AtomicU16::new(0));
        push_rtcp_inbox_for_slot_cell(&promoted, b"promoted");
        push_rtcp_inbox_for_slot_cell(&demoted, b"demoted");
        promoted.store(0, Ordering::Relaxed);
        demoted.store(1, Ordering::Relaxed);
        assert_eq!(drain_rtcp_inbox(0), vec![b"promoted".to_vec()]);
        assert_eq!(drain_rtcp_inbox(1), vec![b"demoted".to_vec()]);
    }

    #[test]
    fn stranded_inbox_entries_are_age_cut_but_fresh_media_survives() {
        let _guard = locked_inbox();
        let failed = Arc::new(AtomicU16::new(u16::MAX));
        let retired = Arc::new(AtomicU16::new(7));
        push_rtcp_inbox_for_slot_cell(&failed, b"failed-candidate");
        push_rtcp_inbox_for_slot_cell(&retired, b"retired-leg");
        assert!(
            drain_rtcp_inbox(0).is_empty(),
            "slot 0 must not claim an unassigned owner's entry"
        );
        assert!(
            drain_rtcp_inbox(1).is_empty(),
            "a live slot must not claim another owner's entry"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
        discard_rtcp_inbox_older_than(std::time::Duration::from_millis(1));
        assert!(
            drain_rtcp_inbox(0).is_empty(),
            "the age cut must discard the unassigned owner's entry"
        );
        assert!(
            drain_rtcp_inbox(7).is_empty(),
            "the age cut must discard the retired owner's entry"
        );
        let live = Arc::new(AtomicU16::new(3));
        push_rtcp_inbox_for_slot_cell(&live, b"live");
        assert!(drain_rtcp_inbox(0).is_empty());
        assert_eq!(drain_rtcp_inbox(3), vec![b"live".to_vec()]);
    }

    #[test]
    fn sentinel_owned_inbox_entries_wait_for_a_real_slot() {
        let _guard = locked_inbox();
        let pending = Arc::new(AtomicU16::new(u16::MAX));
        push_rtcp_inbox_for_slot_cell(&pending, b"pending");
        assert!(drain_rtcp_inbox(0).is_empty());
        assert!(
            drain_rtcp_inbox(u16::MAX).is_empty(),
            "the sentinel is not a slot a loop may drain"
        );
        pending.store(4, Ordering::Relaxed);
        assert_eq!(drain_rtcp_inbox(4), vec![b"pending".to_vec()]);
    }

    #[test]
    fn conference_bridge_carries_audio_past_four_slots() {
        let _guard = locked_bridge();
        for slot in 0..5u16 {
            clear_peer_bridge_audio(slot);
        }
        for slot in 0..5u16 {
            push_peer_bridge_audio(slot, &[0.1; FRAME_SAMPLES]);
        }
        for slot in 0..5u16 {
            let mut frame = vec![0.0_f32; FRAME_SAMPLES];
            mix_peer_bridge_audio(slot, &mut frame);
            assert!(
                frame.iter().any(|s| *s != 0.0),
                "slot {slot} lost conference audio"
            );
        }
        clear_peer_bridge_audio(4);
        let mut frame = vec![0.0_f32; FRAME_SAMPLES];
        mix_peer_bridge_audio(4, &mut frame);
        assert!(
            frame.iter().all(|s| *s == 0.0),
            "a cleared slot must not mix a finished call's PCM"
        );
    }

    #[test]
    fn muted_mic_gates_conference_bridge_uplink() {
        for gain in [0.0_f32, 0.0005, 1.0, 2.0] {
            assert!(
                !bridge_mix_allowed(true, gain, true, true),
                "muted must discard bridge PCM at gain {gain}"
            );
            assert!(
                bridge_mix_allowed(false, gain, true, true),
                "unmuted mixes bridge PCM at gain {gain} (gain scales own mic only)"
            );
        }
        assert!(
            !bridge_mix_allowed(false, 1.0, false, true),
            "an unassigned slot never mixes"
        );
        assert!(
            !bridge_mix_allowed(false, 1.0, true, false),
            "no queued bridge frame, nothing to mix"
        );
    }

    #[test]
    fn media_startup_ack_maps_every_failure_to_err() {
        assert_eq!(
            media_startup_outcome(Ok(Ok(MediaStartup::default()))),
            Ok(MediaStartup::default())
        );
        assert_eq!(
            media_startup_outcome(Ok(Err("no input device".into()))),
            Err("no input device".into())
        );
        assert_eq!(
            media_startup_outcome(Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
            Err("media startup timed out".into())
        );
        assert_eq!(
            media_startup_outcome(Err(std::sync::mpsc::RecvTimeoutError::Disconnected)),
            Err("media thread ended before startup completed".into())
        );
    }

    #[test]
    fn media_startup_ack_degrades_missing_devices_but_not_codec_failure() {
        let no_mic = MediaStartup {
            no_microphone: true,
            no_speaker: false,
        };
        assert_eq!(media_startup_outcome(Ok(Ok(no_mic))), Ok(no_mic));
        let no_speaker = MediaStartup {
            no_microphone: false,
            no_speaker: true,
        };
        assert_eq!(media_startup_outcome(Ok(Ok(no_speaker))), Ok(no_speaker));
        let neither = MediaStartup {
            no_microphone: true,
            no_speaker: true,
        };
        assert_eq!(media_startup_outcome(Ok(Ok(neither))), Ok(neither));
        assert_eq!(
            media_startup_outcome(Ok(Err("encoder err opus".into()))),
            Err("encoder err opus".into())
        );
        assert_eq!(
            media_startup_outcome(Ok(Err("decoder err opus".into()))),
            Err("decoder err opus".into())
        );
    }

    #[test]
    fn integer_samples_convert_to_f32_at_exact_rails_and_midpoint() {
        assert_eq!(i16_sample_to_f32(0), 0.0);
        assert_eq!(i16_sample_to_f32(16_384), 0.5);
        assert_eq!(i16_sample_to_f32(-16_384), -0.5);
        assert_eq!(i16_sample_to_f32(i16::MAX), 32_767.0 / 32_768.0);
        assert_eq!(i16_sample_to_f32(i16::MIN), -1.0);
        assert_eq!(u16_sample_to_f32(32_768), 0.0);
        assert_eq!(u16_sample_to_f32(49_152), 0.5);
        assert_eq!(u16_sample_to_f32(16_384), -0.5);
        assert_eq!(u16_sample_to_f32(u16::MAX), 32_767.0 / 32_768.0);
        assert_eq!(u16_sample_to_f32(u16::MIN), -1.0);
    }

    #[test]
    fn f32_samples_saturate_to_integer_rails_without_wrapping() {
        assert_eq!(f32_sample_to_i16(0.0), 0);
        assert_eq!(f32_sample_to_i16(0.5), 16_384);
        assert_eq!(f32_sample_to_i16(-0.5), -16_384);
        assert_eq!(f32_sample_to_i16(1.0), i16::MAX);
        assert_eq!(f32_sample_to_i16(-1.0), i16::MIN);
        assert_eq!(f32_sample_to_i16(4.0), i16::MAX);
        assert_eq!(f32_sample_to_i16(-4.0), i16::MIN);
        assert_eq!(f32_sample_to_i16(f32::INFINITY), i16::MAX);
        assert_eq!(f32_sample_to_i16(f32::NEG_INFINITY), i16::MIN);
        assert_eq!(f32_sample_to_i16(f32::NAN), 0);
        assert_eq!(f32_sample_to_u16(0.0), 32_768);
        assert_eq!(f32_sample_to_u16(0.5), 49_152);
        assert_eq!(f32_sample_to_u16(-0.5), 16_384);
        assert_eq!(f32_sample_to_u16(1.0), u16::MAX);
        assert_eq!(f32_sample_to_u16(-1.0), u16::MIN);
        assert_eq!(f32_sample_to_u16(4.0), u16::MAX);
        assert_eq!(f32_sample_to_u16(-4.0), u16::MIN);
        assert_eq!(f32_sample_to_u16(f32::NAN), 32_768);
    }

    #[test]
    fn audio_config_selection_prefers_closest_rate_then_channels_then_format() {
        assert!(audio_format_is_supported(cpal::SampleFormat::F32));
        assert!(audio_format_is_supported(cpal::SampleFormat::I16));
        assert!(audio_format_is_supported(cpal::SampleFormat::U16));
        assert!(!audio_format_is_supported(cpal::SampleFormat::I32));
        assert!(!audio_format_is_supported(cpal::SampleFormat::U8));
        let candidates = [
            AudioConfigCandidate {
                format: cpal::SampleFormat::I32,
                channels: 1,
                min_rate: 48_000,
                max_rate: 48_000,
            },
            AudioConfigCandidate {
                format: cpal::SampleFormat::U16,
                channels: 2,
                min_rate: 44_100,
                max_rate: 48_000,
            },
            AudioConfigCandidate {
                format: cpal::SampleFormat::I16,
                channels: 1,
                min_rate: 44_100,
                max_rate: 48_000,
            },
            AudioConfigCandidate {
                format: cpal::SampleFormat::F32,
                channels: 1,
                min_rate: 8_000,
                max_rate: 16_000,
            },
        ];
        assert_eq!(pick_audio_config_candidate(&candidates, 48_000, 1), Some((2, 48_000)));
        assert_eq!(pick_audio_config_candidate(&candidates, 16_000, 1), Some((3, 16_000)));
        assert_eq!(pick_audio_config_candidate(&candidates, 96_000, 2), Some((1, 48_000)));
        assert_eq!(pick_audio_config_candidate(&candidates[..1], 48_000, 1), None);
        assert_eq!(pick_audio_config_candidate(&[], 48_000, 1), None);
        let tied = [
            AudioConfigCandidate {
                format: cpal::SampleFormat::U16,
                channels: 1,
                min_rate: 48_000,
                max_rate: 48_000,
            },
            AudioConfigCandidate {
                format: cpal::SampleFormat::F32,
                channels: 1,
                min_rate: 48_000,
                max_rate: 48_000,
            },
        ];
        assert_eq!(pick_audio_config_candidate(&tied, 48_000, 1), Some((1, 48_000)));
    }

    #[test]
    fn sample_rate_clamp_handles_inverted_ranges_without_panicking() {
        assert_eq!(clamp_sample_rate_to_range(48_000, 8_000, 16_000), 16_000);
        assert_eq!(clamp_sample_rate_to_range(4_000, 8_000, 16_000), 8_000);
        assert_eq!(clamp_sample_rate_to_range(12_000, 8_000, 16_000), 12_000);
        assert_eq!(clamp_sample_rate_to_range(12_000, 16_000, 8_000), 12_000);
        assert_eq!(clamp_sample_rate_to_range(48_000, 16_000, 8_000), 16_000);
    }

    #[test]
    fn playback_queue_is_discarded_only_while_no_speaker_exists() {
        let buf = Arc::new(std::sync::Mutex::new(BoundedAudioBuffer::new(
            FRAME_SAMPLES * 8,
            FRAME_SAMPLES * 3,
        )));
        if let Ok(mut b) = buf.lock() {
            b.push_samples(&vec![0.25_f32; FRAME_SAMPLES]);
        }
        discard_queued_playback_without_speaker(&buf, true);
        assert_eq!(
            buf.lock().map(|b| b.len()).unwrap_or(usize::MAX),
            FRAME_SAMPLES
        );
        discard_queued_playback_without_speaker(&buf, false);
        assert_eq!(buf.lock().map(|b| b.len()).unwrap_or(usize::MAX), 0);
    }

    #[test]
    fn inbox_peer_tagged_entries_are_rechecked_against_expected_peers() {
        let _guard = locked_inbox();
        let expected: std::net::SocketAddr =
            "192.0.2.10:3000".parse().expect("relay addr");
        let forged: std::net::SocketAddr =
            "203.0.113.9:9999".parse().expect("forged addr");
        let cell = Arc::new(AtomicU16::new(1));
        push_rtcp_inbox_for_slot_cell_peer(&cell, expected, b"from-relay");
        push_rtcp_inbox_for_slot_cell_peer(&cell, forged, b"forged");
        push_rtcp_inbox_for_slot_cell(&cell, b"untagged");
        assert_eq!(
            drain_rtcp_inbox_for_peers(1, &[expected]),
            vec![b"from-relay".to_vec(), b"untagged".to_vec()]
        );
        assert!(drain_rtcp_inbox_for_peers(1, &[expected]).is_empty());
        push_rtcp_inbox_peer(forged, b"primary-forged");
        push_rtcp_inbox_peer(expected, b"primary-relay");
        assert_eq!(
            drain_rtcp_inbox_for_peers(0, &[expected]),
            vec![b"primary-relay".to_vec()]
        );
    }

    #[test]
    fn promoted_leg_gains_the_primary_slot_resources() {
        let cell = Arc::new(AtomicU16::new(1));
        assert!(!slot_owns_primary_resources(cell.load(Ordering::Relaxed)));
        assert_eq!(
            remote_video_texture_key(cell.load(Ordering::Relaxed)),
            "call_remote_video_leg_1"
        );
        let extra_ssrc_stream = 1u16;
        assert_ne!(
            remote_video_texture_key(1),
            format!("call_remote_video_{extra_ssrc_stream}"),
            "a leg's primary stream must not share a texture with an extra-SSRC decoder"
        );
        let key = RemoteVideoKey::Primary {
            slot_cell: Some(cell.clone()),
            initial_slot: 0,
        };
        assert_eq!(key.resolve(), Some("call_remote_video_leg_1".to_string()));
        cell.store(0, Ordering::Relaxed);
        assert!(slot_owns_primary_resources(cell.load(Ordering::Relaxed)));
        assert_eq!(key.resolve(), Some("call_remote_video".to_string()));
        cell.store(u16::MAX, Ordering::Relaxed);
        assert_eq!(live_slot(&cell), None);
        assert_eq!(
            key.resolve(),
            None,
            "a renumbering slot must not publish under a stale texture key"
        );
    }

    #[test]
    fn camera_capture_hands_over_without_two_owners() {
        let mut state = CameraOwnership::default();
        let mut primary = None;
        let mut promoted = None;
        assert_eq!(state.step(&mut primary, true), CameraLane::Mine(1));
        assert_eq!(
            state.step(&mut primary, true),
            CameraLane::Mine(1),
            "the owner keeps its lane"
        );
        assert_eq!(state.step(&mut promoted, true), CameraLane::Handover);
        assert_eq!(state.step(&mut primary, false), CameraLane::Idle);
        assert_eq!(
            state.step(&mut promoted, true),
            CameraLane::Handover,
            "no second capture thread before the first exits"
        );
        state.retire(1);
        assert_eq!(state.step(&mut promoted, true), CameraLane::Mine(2));
        state.retire(1);
        assert_eq!(
            state.step(&mut promoted, true),
            CameraLane::Mine(2),
            "a stale retire must not free the new owner"
        );
        assert_eq!(
            state.step(&mut primary, true),
            CameraLane::Handover,
            "a demoted loop re-entering slot 0 waits for the owner"
        );
        assert_eq!(state.step(&mut primary, false), CameraLane::Idle);
        let mut unassigned = None;
        assert_eq!(
            state.step(&mut unassigned, false),
            CameraLane::Idle,
            "the renumber sentinel never owns camera capture"
        );
        assert_eq!(unassigned, None);
    }

    #[test]
    fn sentinel_pauses_ingress_until_the_loop_adopts_the_real_slot() {
        let cell = Arc::new(AtomicU16::new(0));
        assert!(ingress_slot_ready(Some(&cell), 0, true));
        cell.store(u16::MAX, Ordering::Relaxed);
        assert!(
            !ingress_slot_ready(Some(&cell), 0, true),
            "a renumbering loop must not keep draining its old slot"
        );
        cell.store(1, Ordering::Relaxed);
        assert!(
            !ingress_slot_ready(Some(&cell), 0, true),
            "the loop has not adopted slot 1 yet"
        );
        assert!(ingress_slot_ready(Some(&cell), 1, true));
        assert!(
            !ingress_slot_ready(Some(&cell), 1, false),
            "an unassigned loop never drains"
        );
        assert!(ingress_slot_ready(None, 3, true));
        assert!(!ingress_slot_ready(None, 3, false));
    }

    #[test]
    fn group_tile_prefers_the_leg_texture() {
        let has = |key: &str| key == "call_remote_video_leg_2";
        assert_eq!(group_call_tile_texture_key(0, has), "call_local_video");
        assert_eq!(group_call_tile_texture_key(1, has), "call_remote_video");
        assert_eq!(
            group_call_tile_texture_key(2, has),
            "call_remote_video_1",
            "no leg texture for tile 2 keeps the extra-SSRC decoder key"
        );
        assert_eq!(
            group_call_tile_texture_key(3, has),
            "call_remote_video_leg_2",
            "a leg's own primary video wins over the extra-SSRC duplicate"
        );
        assert_eq!(
            group_call_tile_texture_key(3, |_| false),
            "call_remote_video_2"
        );
    }

    #[test]
    fn extra_video_cap_derives_from_the_group_fallback() {
        assert_eq!(
            EXTRA_VIDEO_STREAM_MAX + 2,
            crate::call::GROUP_CALL_MAX_USERS_FALLBACK as usize,
            "local participant plus primary plus extras must cover the fallback group size"
        );
        let extra_keys: Vec<String> = (1..=EXTRA_VIDEO_STREAM_MAX as u16)
            .map(|n| format!("call_remote_video_{n}"))
            .collect();
        for slot in 0..=EXTRA_VIDEO_STREAM_MAX as u16 {
            let primary_key = remote_video_texture_key(slot);
            assert!(
                !extra_keys.contains(&primary_key),
                "extra key {primary_key} must not collide with a primary or leg key"
            );
        }
    }

    #[test]
    fn extra_video_rx_expired_at_the_idle_timeout() {
        let now = Instant::now();
        assert!(!extra_video_rx_expired(None, now));
        assert!(!extra_video_rx_expired(Some(now), now));
        assert!(!extra_video_rx_expired(
            Some(now - Duration::from_millis(1799)),
            now
        ));
        assert!(extra_video_rx_expired(
            Some(now - Duration::from_millis(1800)),
            now
        ));
        assert_eq!(REMOTE_VIDEO_IDLE_TIMEOUT, Duration::from_millis(1800));
    }

    #[test]
    fn extra_video_full_with_expired_entry_frees_a_slot() {
        let now = Instant::now();
        let mut infos = vec![
            ExtraVideoSlotInfo {
                ssrc: 10,
                tex_num: 1,
                last_rx: Some(now),
            },
            ExtraVideoSlotInfo {
                ssrc: 11,
                tex_num: 2,
                last_rx: Some(now - Duration::from_millis(5000)),
            },
        ];
        assert_eq!(
            extra_video_admission(None, &[1, 2], infos.len()),
            ExtraVideoAdmission::RejectFull
        );
        infos.retain(|info| !extra_video_rx_expired(info.last_rx, now));
        let used: Vec<u16> = infos.iter().map(|i| i.tex_num).collect();
        assert_eq!(
            extra_video_admission(None, &used, 2),
            ExtraVideoAdmission::Admit(2),
            "the evicted slot's texture number is reused, not skipped"
        );
    }

    #[test]
    fn extra_video_full_all_active_rejects_new_ssrc() {
        let used: Vec<u16> = (1..=EXTRA_VIDEO_STREAM_MAX as u16).collect();
        assert_eq!(
            extra_video_admission(None, &used, EXTRA_VIDEO_STREAM_MAX),
            ExtraVideoAdmission::RejectFull
        );
        assert_eq!(
            extra_video_admission(Some(0), &used, EXTRA_VIDEO_STREAM_MAX),
            ExtraVideoAdmission::Existing(0),
            "an incumbent stream is never rejected by a full table"
        );
    }

    #[test]
    fn extra_video_admission_reuses_lowest_free_texture_number() {
        assert_eq!(extra_video_next_tex_num(&[], 6), Some(1));
        assert_eq!(extra_video_next_tex_num(&[1, 3], 6), Some(2));
        assert_eq!(extra_video_next_tex_num(&[1, 2, 3], 6), Some(4));
        assert_eq!(extra_video_next_tex_num(&[1, 2], 2), None);
    }

    #[test]
    fn extra_video_promotion_candidate_picks_most_recent_active() {
        let now = Instant::now();
        let infos = vec![
            ExtraVideoSlotInfo {
                ssrc: 10,
                tex_num: 1,
                last_rx: Some(now - Duration::from_millis(900)),
            },
            ExtraVideoSlotInfo {
                ssrc: 11,
                tex_num: 2,
                last_rx: Some(now - Duration::from_millis(100)),
            },
            ExtraVideoSlotInfo {
                ssrc: 12,
                tex_num: 3,
                last_rx: Some(now - Duration::from_secs(30)),
            },
            ExtraVideoSlotInfo {
                ssrc: 13,
                tex_num: 4,
                last_rx: None,
            },
        ];
        assert_eq!(extra_video_promotion_candidate(&infos, now), Some(1));
        let all_stale: Vec<ExtraVideoSlotInfo> = infos
            .iter()
            .map(|i| ExtraVideoSlotInfo {
                last_rx: i.last_rx.map(|_| now - Duration::from_secs(60)),
                ..*i
            })
            .collect();
        assert_eq!(
            extra_video_promotion_candidate(&all_stale, now),
            None,
            "no active extra means the primary resets for the next publisher"
        );
        assert_eq!(extra_video_promotion_candidate(&[], now), None);
    }

    #[test]
    fn video_ssrc_is_primary_demotes_returning_old_primary() {
        assert!(video_ssrc_is_primary(0, 42));
        assert!(video_ssrc_is_primary(42, 42));
        assert!(video_ssrc_is_primary(42, 0));
        assert!(
            !video_ssrc_is_primary(99, 42),
            "after promotion to 99 the returning former primary 42 is an extra, not primary again"
        );
        assert_eq!(
            extra_video_admission(None, &[1], EXTRA_VIDEO_STREAM_MAX),
            ExtraVideoAdmission::Admit(2),
            "the demoted SSRC re-enters through a free extra slot"
        );
    }

    #[test]
    fn extra_video_texture_keys_stay_unique_under_churn() {
        let now = Instant::now();
        let mut infos: Vec<ExtraVideoSlotInfo> = Vec::new();
        let mut next_ssrc = 100u32;
        for round in 0..40 {
            if round % 3 == 2 {
                if let Some(first) = infos.first_mut() {
                    first.last_rx = Some(now - Duration::from_secs(60));
                }
                infos.retain(|info| !extra_video_rx_expired(info.last_rx, now));
            }
            let used: Vec<u16> = infos.iter().map(|i| i.tex_num).collect();
            if let ExtraVideoAdmission::Admit(tex_num) =
                extra_video_admission(None, &used, EXTRA_VIDEO_STREAM_MAX)
            {
                next_ssrc += 1;
                infos.push(ExtraVideoSlotInfo {
                    ssrc: next_ssrc,
                    tex_num,
                    last_rx: Some(now),
                });
            }
            let mut keys: Vec<String> = infos
                .iter()
                .map(|i| format!("call_remote_video_{}", i.tex_num))
                .collect();
            keys.sort();
            keys.dedup();
            assert_eq!(
                keys.len(),
                infos.len(),
                "texture keys must stay unique in round {round}"
            );
            assert!(infos.len() <= EXTRA_VIDEO_STREAM_MAX);
        }
        assert_eq!(infos.len(), EXTRA_VIDEO_STREAM_MAX);
    }

    #[cfg(unix)]
    fn spawn_sleeping_capture() -> (CameraCaptureProcess, std::process::ChildStdout) {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn sleep");
        let stdout = child.stdout.take().expect("stdout");
        let process = CameraCaptureProcess::default();
        process.install(child);
        (process, stdout)
    }

    #[cfg(unix)]
    fn capture_child_exited(process: &CameraCaptureProcess) -> bool {
        let mut guard = process
            .child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        matches!(
            guard.as_mut().map(|child| child.try_wait()),
            Some(Ok(Some(_)))
        )
    }

    #[test]
    fn retired_owner_drops_its_capture_handle() {
        let mut state = CameraOwnership::default();
        let mut held = None;
        assert_eq!(state.step(&mut held, true), CameraLane::Mine(1));
        state.register_capture(1, CameraCaptureProcess::default());
        assert!(state.capture.is_some());
        state.retire(1);
        assert!(state.capture.is_none());
        assert_eq!(state.force_handover(), CaptureKillOutcome::NoChild);
    }

    #[cfg(unix)]
    #[test]
    fn stalled_handover_kills_the_blocked_capture_child() {
        use std::io::Read;
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn sleep");
        let mut stdout = child.stdout.take().expect("stdout");
        let process = CameraCaptureProcess::default();
        process.install(child);
        let mut state = CameraOwnership::default();
        let mut held = None;
        assert_eq!(state.step(&mut held, true), CameraLane::Mine(1));
        state.register_capture(1, process.clone());
        assert_eq!(
            state.force_handover(),
            CaptureKillOutcome::NoChild,
            "a live owner keeps its capture child"
        );
        state.release(1);
        assert_eq!(
            state.force_handover(),
            CaptureKillOutcome::Killed,
            "a stalled handover kills the child"
        );
        let mut buf = [0u8; 16];
        assert_eq!(
            stdout.read(&mut buf).expect("read after kill"),
            0,
            "the killed child closes the pipe the capture thread is blocked on"
        );
        process.take_and_reap();
    }

    #[cfg(unix)]
    #[test]
    fn dropping_the_last_capture_handle_kills_the_child() {
        use std::io::Read;
        let (process, mut stdout) = spawn_sleeping_capture();
        drop(process);
        let mut buf = [0u8; 16];
        assert_eq!(
            stdout.read(&mut buf).expect("read after drop"),
            0,
            "dropping the last handle kills the child and closes its pipe"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn dropping_the_last_capture_handle_reaps_the_child() {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        let process = CameraCaptureProcess::default();
        process.install(child);
        drop(process);
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "dropping the last handle reaps the killed child"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dropping_a_clone_does_not_kill_the_child_while_a_handle_lives() {
        use std::io::Read;
        let (process, mut stdout) = spawn_sleeping_capture();
        let survivor = process.clone();
        drop(process);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            assert!(
                !capture_child_exited(&survivor),
                "dropping a non-last clone must not kill the child"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            survivor.kill(),
            CaptureKillOutcome::Killed,
            "the child was still running under the surviving handle"
        );
        let mut buf = [0u8; 16];
        assert_eq!(
            stdout.read(&mut buf).expect("read after kill"),
            0,
            "the killed child closes the pipe the capture thread is blocked on"
        );
        survivor.take_and_reap();
    }

    #[cfg(unix)]
    #[test]
    fn capture_kill_outcome_reports_no_child_killed_and_failed() {
        let process = CameraCaptureProcess::default();
        assert_eq!(process.kill(), CaptureKillOutcome::NoChild);
        let (process, _stdout) = spawn_sleeping_capture();
        assert_eq!(process.kill(), CaptureKillOutcome::Killed);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !capture_child_exited(&process) {
            assert!(
                std::time::Instant::now() < deadline,
                "the killed child did not exit"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            process.kill(),
            CaptureKillOutcome::Failed,
            "an already-exited child is not a successful kill"
        );
        process.take_and_reap();
    }

    #[cfg(unix)]
    #[test]
    fn releasing_the_owner_force_kills_its_stalled_child() {
        use std::io::Read;
        let (process, mut stdout) = spawn_sleeping_capture();
        let mut state = CameraOwnership::default();
        let mut held = None;
        assert_eq!(state.step(&mut held, true), CameraLane::Mine(1));
        state.register_capture(1, process.clone());
        assert_eq!(
            state.force_handover(),
            CaptureKillOutcome::NoChild,
            "a still-live owner keeps its capture child"
        );
        assert_eq!(
            state.release_and_force_handover(1),
            CaptureKillOutcome::Killed,
            "releasing the owner kills its stalled child"
        );
        let mut buf = [0u8; 16];
        assert_eq!(
            stdout.read(&mut buf).expect("read after release"),
            0,
            "the killed child closes the pipe the capture thread is blocked on"
        );
        process.take_and_reap();
    }

    #[cfg(unix)]
    #[test]
    fn demoting_the_owner_kills_its_stalled_child() {
        use std::io::Read;
        let (process, mut stdout) = spawn_sleeping_capture();
        let mut state = CameraOwnership::default();
        let mut held = None;
        assert_eq!(state.step(&mut held, true), CameraLane::Mine(1));
        state.register_capture(1, process.clone());
        assert_eq!(state.step(&mut held, false), CameraLane::Idle);
        let mut buf = [0u8; 16];
        assert_eq!(
            stdout.read(&mut buf).expect("read after demote"),
            0,
            "demoting a releasing owner kills its stalled child"
        );
        process.take_and_reap();
    }

    #[cfg(unix)]
    #[test]
    fn loop_guard_drop_force_kills_the_released_capture_child() {
        use std::io::Read;
        let _ownership_lock = CAMERA_OWNERSHIP_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (process, mut stdout) = spawn_sleeping_capture();
        let mut guard = CameraLoopGuard::new();
        let generation = match guard.step(true) {
            CameraLane::Mine(generation) => generation,
            lane => panic!("expected the camera lane, got {lane:?}"),
        };
        guard.mark_spawned(generation);
        super::camera_register_capture(generation, process.clone());
        drop(guard);
        let mut buf = [0u8; 16];
        assert_eq!(
            stdout.read(&mut buf).expect("read after guard drop"),
            0,
            "guard drop kills the released owner's stalled child between calls"
        );
        process.take_and_reap();
        let mut state = CAMERA_OWNERSHIP
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(state.owner, Some(generation));
        assert!(state.releasing);
        state.retire(generation);
        assert_eq!(state.owner, None);
    }

    #[test]
    fn loop_guard_frees_the_camera_when_the_loop_unwinds() {
        let _ownership_lock = CAMERA_OWNERSHIP_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut guard = CameraLoopGuard::new();
        let generation = match guard.step(true) {
            CameraLane::Mine(generation) => generation,
            lane => panic!("expected the camera lane, got {lane:?}"),
        };
        let mut wrote = false;
        assert!(with_camera_capture_lease(generation, || wrote = true));
        assert!(wrote);
        drop(guard);
        let state = CAMERA_OWNERSHIP
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(state.owner, None, "a dropped loop never keeps the camera");
        assert!(!state.releasing);
        drop(state);
        assert!(
            !with_camera_capture_lease(generation, || panic!("a stale decoder wrote")),
            "a retired generation no longer writes"
        );
    }

    const SHARED_IDR_AU: [u8; 4] = [0, 0, 1, 0x65];
    const SHARED_DELTA_AU: [u8; 4] = [0, 0, 1, 0x41];

    fn shared_state_with(generation: u64, au: &[u8]) -> SharedCamState {
        let mut state: SharedCamState = (0, Vec::new(), Vec::new(), 0);
        shared_cam_publish(&mut state, generation, au.to_vec());
        state
    }

    #[test]
    fn shared_cam_pull_accepts_fresh_frame_of_current_generation() {
        let state = shared_state_with(7, &SHARED_IDR_AU);
        assert_eq!(
            shared_cam_pull(&state, Some(7), 0),
            Some(SHARED_IDR_AU.to_vec())
        );
    }

    #[test]
    fn shared_cam_pull_rejects_previous_call_generation() {
        let state = shared_state_with(7, &SHARED_IDR_AU);
        assert_eq!(shared_cam_pull(&state, Some(8), 0), None);
        assert_eq!(shared_cam_pull(&state, None, 0), None);
        assert_eq!(shared_cam_pull(&state, Some(0), 0), None);
    }

    #[test]
    fn shared_cam_pull_rejects_frame_consumed_before_loop_start_snapshot() {
        let mut state = shared_state_with(7, &SHARED_IDR_AU);
        let snapshot = state.0;
        assert_eq!(shared_cam_pull(&state, Some(7), snapshot), None);
        shared_cam_publish(&mut state, 7, SHARED_DELTA_AU.to_vec());
        assert_eq!(
            shared_cam_pull(&state, Some(7), snapshot),
            Some(SHARED_DELTA_AU.to_vec())
        );
    }

    #[test]
    fn shared_cam_pull_rejects_cleared_slot_even_when_seq_moved() {
        let mut state = shared_state_with(7, &SHARED_IDR_AU);
        let consumed_seq = state.0;
        shared_cam_clear(&mut state);
        assert_ne!(state.0, consumed_seq);
        assert_eq!(shared_cam_pull(&state, Some(7), consumed_seq), None);
    }

    #[test]
    fn shared_cam_clear_resets_generation_and_bumps_seq() {
        let mut state = shared_state_with(7, &SHARED_IDR_AU);
        let seq_before = state.0;
        assert!(!shared_cam_clear_if_generation(&mut state, 8));
        assert_eq!(state.3, 7);
        assert_eq!(state.0, seq_before);
        assert!(shared_cam_clear_if_generation(&mut state, 7));
        assert_eq!(state.0, seq_before.wrapping_add(1));
        assert_eq!(state.3, 0);
        assert!(state.1.is_empty() && state.2.is_empty());
        assert!(!shared_cam_clear_if_generation(&mut state, 0));
    }

    #[test]
    fn shared_cam_publish_keeps_idr_until_next_idr() {
        let mut state = shared_state_with(7, &SHARED_IDR_AU);
        shared_cam_publish(&mut state, 7, SHARED_DELTA_AU.to_vec());
        assert_eq!(
            shared_cam_current_idr(&state, Some(7)),
            Some(SHARED_IDR_AU.to_vec())
        );
        assert_eq!(
            shared_cam_pull(&state, Some(7), 0),
            Some(SHARED_DELTA_AU.to_vec())
        );
        shared_cam_publish(&mut state, 7, [0, 0, 1, 0x65, 0xAA].to_vec());
        assert_eq!(
            shared_cam_current_idr(&state, Some(7)),
            Some(vec![0, 0, 1, 0x65, 0xAA])
        );
    }

    #[test]
    fn shared_cam_current_idr_requires_current_generation() {
        let state = shared_state_with(7, &SHARED_IDR_AU);
        assert_eq!(
            shared_cam_current_idr(&state, Some(7)),
            Some(SHARED_IDR_AU.to_vec())
        );
        assert_eq!(shared_cam_current_idr(&state, Some(8)), None);
        assert_eq!(shared_cam_current_idr(&state, None), None);
        assert_eq!(shared_cam_current_idr(&state, Some(0)), None);
    }

    #[test]
    fn shared_cam_idr_is_current_only_for_current_generation_bytes() {
        let mut state = shared_state_with(7, &SHARED_IDR_AU);
        assert!(shared_cam_idr_is_current(&state, Some(7), &SHARED_IDR_AU));
        assert!(!shared_cam_idr_is_current(&state, Some(8), &SHARED_IDR_AU));
        assert!(!shared_cam_idr_is_current(&state, None, &SHARED_IDR_AU));
        assert!(!shared_cam_idr_is_current(&state, Some(0), &SHARED_IDR_AU));
        assert!(!shared_cam_idr_is_current(&state, Some(7), &SHARED_DELTA_AU));
        assert!(!shared_cam_idr_is_current(&state, Some(7), &[]));
        shared_cam_clear(&mut state);
        assert!(!shared_cam_idr_is_current(&state, Some(7), &SHARED_IDR_AU));
        shared_cam_publish(&mut state, 8, [0, 0, 1, 0x65, 9].to_vec());
        assert!(!shared_cam_idr_is_current(&state, Some(7), &SHARED_IDR_AU));
        assert!(shared_cam_idr_is_current(
            &state,
            Some(8),
            &[0, 0, 1, 0x65, 9]
        ));
    }
}
