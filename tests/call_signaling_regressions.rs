use serde_json::json;
use zalo_rust::call::{
    answer_media_start_state, build_hold_body, build_requestcall_401_body, extra_leg_media_start_state,
    format_call_init_error, hold_signal_command, primary_leg_media_start_state,
    upgrade_media_start_state, HoldMicGate,
};
use zalo_rust::media::MediaStartState;
use zalo_rust::endpoints;
use zalo_rust::session::{redact_urls_in_text, Domains};

#[test]
fn requestcall_401_preserves_video_type_request() {
    let body = build_requestcall_401_body(
        &json!({
            "calleeId": "123456",
            "callId": 42,
            "codec": "[]",
            "typeRequest": 3
        }),
        "test-imei",
    );
    assert_eq!(body["typeRequest"], json!(3));
    assert_eq!(body["calleeId"], json!("123456"));
    assert_eq!(body["imei"], json!("test-imei"));
}

#[test]
fn requestcall_401_supports_legacy_type_key_and_default_voice() {
    let legacy = build_requestcall_401_body(&json!({ "calleeId": "123", "type": 3 }), "imei-a");
    assert_eq!(legacy["typeRequest"], json!(3));

    let fallback = build_requestcall_401_body(&json!({ "calleeId": "123" }), "imei-b");
    assert_eq!(fallback["typeRequest"], json!(1));
}

#[test]
fn requestcall_401_media_path_keeps_exact_seven_keys() {
    let body = build_requestcall_401_body(
        &json!({
            "callId": 99,
            "calleeId": "123",
            "codec": "[]",
            "extendData": "{\"callType\":1}",
            "rtpAddress": "1.2.3.4:4200",
            "rtcpAddress": "1.2.3.4:4200",
            "session": "sess",
            "typeRequest": 3
        }),
        "ignored-imei",
    );
    let obj = body.as_object().expect("401 body must be object");
    assert_eq!(obj.len(), 7);
    assert!(obj.get("typeRequest").is_none());
    assert!(obj.get("imei").is_none());
}

#[test]
fn voice_call_candidates_include_primary_and_fallback_trusted_hosts() {
    let domains = Domains::default();
    let list = domains.candidates("voice_call");
    assert_eq!(
        list.first().map(String::as_str),
        Some(endpoints::VOICE_CALL)
    );
    assert!(
        list.iter().any(|h| h == endpoints::VOICE_CALL_FALLBACK),
        "voice_call candidates missing fallback host: {list:?}"
    );
    assert!(list
        .iter()
        .all(|h| endpoints::is_trusted_zalo_cookie_host(h)));
}

#[test]
fn format_call_init_error_redacts_encrypted_params_and_summarizes_transport() {
    let raw_err = anyhow::anyhow!(
        "error sending request for url (https://voicecall-wpa.chat.zalo.me/api/voicecall/requestcall?zpw_ver=697&zpw_type=30&params=SECRET_ENCRYPTED_BLOB%3D)"
    );
    let msg = format_call_init_error(&raw_err);
    assert!(
        !msg.contains("SECRET_ENCRYPTED_BLOB"),
        "params leaked: {msg}"
    );
    assert!(
        msg.contains("params=<redacted>"),
        "missing redaction marker: {msg}"
    );
    assert!(
        msg.contains("Không thể kết nối máy chủ cuộc gọi"),
        "expected user-friendly Vietnamese summary: {msg}"
    );

    let redacted = redact_urls_in_text(
        "upstream failed at https://voicecall-wpa.chat.zalo.me/api/voicecall/requestcall?zpw_ver=697&params=ABC123&zpw_sek=ZZZ next step",
    );
    assert!(!redacted.contains("ABC123"));
    assert!(!redacted.contains("ZZZ"));
    assert!(redacted.contains("params=<redacted>"));
    assert!(redacted.contains("zpw_sek=<redacted>"));
}

#[test]
fn hold_bodies_411_413_carry_exactly_to_id() {
    let body = build_hold_body(&json!({
        "toId": "123456",
        "callId": 42,
        "status": 3,
        "imei": "test-imei",
    }));
    let obj = body.as_object().expect("hold body must be object");
    assert_eq!(obj.len(), 1);
    assert_eq!(body["toId"], json!("123456"));
    assert!(obj.get("callId").is_none());
    assert!(obj.get("status").is_none());
    assert!(obj.get("imei").is_none());

    let fallback = build_hold_body(&json!({}));
    assert_eq!(fallback, json!({ "toId": "" }));
}

#[test]
fn hold_signal_commands_are_411_then_413() {
    assert_eq!(hold_signal_command(true), 411);
    assert_eq!(hold_signal_command(false), 413);

    let mut gate = HoldMicGate::default();
    assert!(!gate.on_hold);
    assert!(gate.effective_mic_on());
    assert_eq!(gate.apply_hold(true), Some(411));
    assert!(gate.on_hold);
    assert!(!gate.effective_mic_on());
    assert_eq!(gate.apply_hold(true), None);
    assert_eq!(gate.apply_hold(false), Some(413));
    assert!(!gate.on_hold);
    assert_eq!(gate.apply_hold(false), None);
}

#[test]
fn hold_gates_mic_and_resume_restores_requested_state() {
    let mut gate = HoldMicGate::default();
    assert_eq!(gate.apply_hold(true), Some(411));
    assert!(!gate.effective_mic_on());

    assert!(!gate.set_mic_on(true));
    assert!(!gate.effective_mic_on());
    assert_eq!(gate.apply_hold(false), Some(413));
    assert!(gate.effective_mic_on());

    let mut muted = HoldMicGate::default();
    assert!(!muted.set_mic_on(false));
    assert_eq!(muted.apply_hold(true), Some(411));
    assert!(!muted.effective_mic_on());
    assert_eq!(muted.apply_hold(false), Some(413));
    assert!(!muted.mic_on);
    assert!(!muted.effective_mic_on());
}

#[test]
fn media_start_effective_mic_matrix() {
    let cases = [
        (true, false, true),
        (true, true, false),
        (false, false, false),
        (false, true, false),
    ];
    for (mic_on, on_hold, expected_live) in cases {
        let mut gate = HoldMicGate::default();
        if !mic_on {
            gate.set_mic_on(false);
        }
        if on_hold {
            gate.apply_hold(true);
        }
        assert_eq!(
            gate.effective_mic_on(),
            expected_live,
            "mic_on={mic_on} on_hold={on_hold}"
        );
        assert_eq!(!gate.effective_mic_on(), !expected_live);
    }
    assert!(HoldMicGate::default().effective_mic_on());
}

#[test]
fn hold_preserves_mic_intent_and_resume_corrects_peer() {
    let mut gate = HoldMicGate::default();
    assert_eq!(gate.apply_hold(true), Some(411));

    assert!(
        !gate.set_mic_on(false),
        "a media push during hold cannot overwrite the mic intent"
    );
    assert!(gate.mic_on, "pre-hold mic intent is preserved");
    gate.note_mic_announced(false);
    assert_eq!(gate.apply_hold(false), Some(413));
    assert!(gate.effective_mic_on(), "resume restores the pre-hold intent");
    assert!(
        gate.take_resume_unmute_announcement(),
        "resume re-announces the mic after the peer was told mute"
    );
    assert!(!gate.take_resume_unmute_announcement());

    let mut quiet = HoldMicGate::default();
    assert_eq!(quiet.apply_hold(true), Some(411));
    assert_eq!(quiet.apply_hold(false), Some(413));
    assert!(
        !quiet.take_resume_unmute_announcement(),
        "no correction when the peer was never told mute"
    );

    let mut muted = HoldMicGate::default();
    assert!(!muted.set_mic_on(false));
    assert_eq!(muted.apply_hold(true), Some(411));
    assert!(!muted.set_mic_on(true));
    assert!(!muted.mic_on, "requests during hold do not become intent");
    muted.note_mic_announced(false);
    assert_eq!(muted.apply_hold(false), Some(413));
    assert!(!muted.effective_mic_on());
    assert!(
        !muted.take_resume_unmute_announcement(),
        "nothing to correct when the resumed state is still muted"
    );
}

#[test]
/// Answering muted with the camera off boots silent and camera-less, so the
/// first frames are never a live leak until a post-start setter lands.
fn answer_start_state_boots_mic_and_cam_from_effective_state() {
    let st = answer_media_start_state(false, true, true, false);
    assert_eq!(
        st,
        MediaStartState {
            mic_muted: true,
            cam_enabled: false
        }
    );

    let st = answer_media_start_state(true, false, false, false);
    assert!(!st.mic_muted);
    assert!(!st.cam_enabled);

    let st = answer_media_start_state(true, true, false, false);
    assert!(st.cam_enabled);
    assert!(!st.mic_muted);

    let st = answer_media_start_state(true, true, true, false);
    assert!(!st.cam_enabled);

    let st = answer_media_start_state(true, true, false, true);
    assert!(!st.cam_enabled);
}

/// A group leg restart while self screen-sharing boots with the camera off
/// even though the call state still records `cam_enabled = true`; a plain
/// video restart boots live, and a held call boots with the mic gated.
#[test]
fn primary_leg_start_state_never_boots_cam_while_self_sharing() {
    let st = primary_leg_media_start_state(true, true, true, true);
    assert!(!st.cam_enabled);
    assert!(!st.mic_muted);

    let st = primary_leg_media_start_state(true, true, true, false);
    assert!(st.cam_enabled);

    let st = primary_leg_media_start_state(false, false, false, false);
    assert!(st.mic_muted);
    assert!(!st.cam_enabled);
}

/// An extra group leg boots with the primary camera and hold state, and
/// never with the camera on during a self screen share.
#[test]
fn extra_leg_start_state_mirrors_cam_and_hold_state() {
    let st = extra_leg_media_start_state(false, true, true);
    assert_eq!(
        st,
        MediaStartState {
            mic_muted: true,
            cam_enabled: false
        }
    );

    let st = extra_leg_media_start_state(true, true, false);
    assert!(st.cam_enabled);
    assert!(!st.mic_muted);

    let st = extra_leg_media_start_state(true, false, false);
    assert!(!st.cam_enabled);
}

/// A `SetMediaState(cam on)` upgrade starts the leg with the camera live and
/// the requested mic state from the first frame, and a self screen share
/// keeps the boot camera off even when the camera was requested on.
#[test]
fn upgrade_start_state_applies_requested_states_from_first_frame() {
    let st = upgrade_media_start_state(false, true, false);
    assert_eq!(
        st,
        MediaStartState {
            mic_muted: true,
            cam_enabled: true
        }
    );

    let st = upgrade_media_start_state(true, true, true);
    assert!(!st.cam_enabled);
    assert!(!st.mic_muted);

    let st = upgrade_media_start_state(true, false, false);
    assert!(!st.cam_enabled);
}
