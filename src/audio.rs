//! Audio I/O for VoIP calls.
//!
//! Phase 1 (this file): device enumeration + mic->speaker pass-through on a
//! dedicated thread (Send-safe handle).
//! Phase 2 (planned): Opus encode/decode + RTP packetization over the call's UDP socket.
//! Phase 3 (planned): jitter buffer, mixing. Echo cancellation runs in
//! `crate::media` through the per-slot WebRTC-style APM.

use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};

/// Send-safe handle to a running audio session. Dropping it stops the thread.
pub struct AudioHandle {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioHandle {
    /// Start mic->speaker pass-through on a dedicated thread.
    pub fn start() -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let thread = thread::spawn(move || {
            if let Err(e) = run_pass_through(stop_thread.clone()) {
                eprintln!("audio thread error: {e}");
            }
        });
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

/// Signals the pass-through thread to stop without waiting for it.
///
/// The thread handle is handed to a detached reaper, so dropping the handle
/// from the call engine (which may hold the active-call lock) never waits on
/// cpal/ALSA teardown. When the handle was already taken this is a no-op
/// beyond setting the stop flag.
impl Drop for AudioHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let Some(thread) = self.thread.take() else {
            return;
        };
        let spawned = thread::Builder::new()
            .name("audio-handle-reaper".into())
            .spawn(move || {
                let _ = thread.join();
            });
        if let Err(e) = spawned {
            eprintln!("audio reaper spawn failed, thread detached: {e}");
        }
    }
}
/// Kết quả một lần thu tin nhắn thoại: file audio đã encode + thời lượng (giây).
/// `dir` (khi có) là thư mục tạm owner-only chứa `path`; caller nên gọi
/// [`VoiceRecord::cleanup`] sau khi upload xong (cả khi gửi thất bại).
pub struct VoiceRecord {
    /// Đường dẫn file audio tạm trong thư mục riêng (xem [`voice_temp_dir`]).
    pub path: std::path::PathBuf,
    /// MIME để upload (`audio/aac` cho AAC, `audio/mpeg` cho MP3 fallback).
    pub mime: String,
    /// Thời lượng thu, làm tròn lên giây.
    pub duration_secs: u64,
    /// Số mẫu PCM 16 kHz đã thu (để test/unit tính duration).
    pub samples: u64,
    /// Thư mục tạm owner-only chứa `path` (xoá cùng file khi cleanup).
    pub dir: Option<std::path::PathBuf>,
}

impl VoiceRecord {
    /// Xoá file audio tạm và thư mục chứa nó (nếu còn). Không bao giờ panic.
    pub fn cleanup(&self) {
        let _ = std::fs::remove_file(&self.path);
        if let Some(d) = self.dir.as_ref() {
            let _ = std::fs::remove_dir(d);
        }
    }
}

/// Tạo thư mục tạm owner-only `ctdozlite-voice-<pid>-<tag>[-n]/` dưới `temp_dir()`.
///
/// `create_dir` là atomic (fail nếu đã tồn tại) nên chống TOCTOU; từ chối
/// symlink gài sẵn; trên Unix đặt mode `0o700` ngay sau khi tạo để umask
/// thoáng cũng không làm lộ file voice trong `/tmp` chia sẻ.
pub(crate) fn voice_temp_dir(tag: i64) -> Result<std::path::PathBuf> {
    let base = std::env::temp_dir();
    for attempt in 0..17u32 {
        let suffix = if attempt == 0 {
            format!("{tag}")
        } else {
            format!("{tag}-{attempt}")
        };
        let dir = base.join(format!(
            "ctdozlite-voice-{}-{suffix}",
            std::process::id()
        ));
        // Từ chối symlink có sẵn (kẻ khác gài sẵn link trỏ ra ngoài).
        if let Ok(meta) = std::fs::symlink_metadata(&dir) {
            if meta.file_type().is_symlink() {
                anyhow::bail!("Thư mục tạm voice không an toàn (symlink)");
            }
            continue; // tên đã có thật → thử suffix khác
        }
        match std::fs::create_dir(&dir) {
            Ok(()) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
                }
                // Kiểm tra lại sau khi tạo: phải là dir thật, không symlink.
                let meta = std::fs::symlink_metadata(&dir)
                    .map_err(|e| anyhow::anyhow!("Không stat được thư mục tạm voice ({e})"))?;
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    let _ = std::fs::remove_dir(&dir);
                    anyhow::bail!("Thư mục tạm voice không an toàn");
                }
                return Ok(dir);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => anyhow::bail!("Không tạo được thư mục tạm voice ({e})"),
        }
    }
    anyhow::bail!("Không tạo được thư mục tạm voice (trùng tên)")
}

/// Thu mic thành file MP3 (Zalo voice: `voicemp3`/`sendmp3` nhận `audio/mpeg`).
///
/// Luồng thu tái dùng pattern `media.rs`: cpal default input → downmix mono →
/// resample về 16 kHz → cập nhật `MIC_LEVEL_PERMILLE` cho meter. Encode MP3 bằng
/// `rusty_mp3` (pure-Rust, không thêm C-FFI); không dùng `ffmpeg` ngoài để khỏi
/// phụ thuộc máy user.
/// Đích resample của voice: mọi mic đều về mono 16 kHz trước khi encode.
const VOICE_TARGET_RATE: u32 = 16_000;
/// Giữ tối đa 10 phút thu (16 kHz mono).
const VOICE_MAX_SAMPLES: usize = 16000 * 600;

/// Resampler tuyến tính có nhớ phase, dùng chung cho callback mic (gọi nhiều
/// lần, mỗi lần một buffer) và cho test thuần.
struct RecResampler {
    /// Số frame input cho mỗi mẫu 16 kHz (`in_rate/16000`; < 1 khi upsample).
    ratio: f64,
    /// Frame mono input chưa tiêu thụ (đuôi carried qua callbacks).
    buf: Vec<f32>,
    /// Vị trí nguồn kế tiếp (tính theo `buf`), giữ phần lẻ qua callbacks.
    src: f64,
}

impl RecResampler {
    fn new(in_rate: u32) -> Self {
        Self {
            ratio: in_rate.max(1) as f64 / VOICE_TARGET_RATE as f64,
            buf: Vec::new(),
            src: 0.0,
        }
    }

    /// Đẩy thêm frame mono input, trả các mẫu 16 kHz hoàn chỉnh.
    fn push_frames(&mut self, frames: &[f32]) -> Vec<f32> {
        self.buf.extend_from_slice(frames);
        let len = self.buf.len();
        let mut out = Vec::with_capacity((frames.len() as f64 / self.ratio).ceil() as usize + 1);
        while self.src + 1.0 < len as f64 {
            let i0 = self.src as usize;
            let frac = (self.src - i0 as f64) as f32;
            let a = self.buf[i0];
            out.push(a + (self.buf[i0 + 1] - a) * frac);
            self.src += self.ratio;
        }
        let consumed = (self.src as usize).min(self.buf.len());
        self.buf.drain(..consumed);
        self.src -= consumed as f64;
        out
    }

    /// Xả đuôi còn lại khi dừng thu (không mất mẫu cuối).
    fn flush(&mut self) -> Vec<f32> {
        let mut out = Vec::new();
        let len = self.buf.len();
        while self.src < len as f64 {
            out.push(self.buf[(self.src as usize).min(len.saturating_sub(1))]);
            self.src += self.ratio;
        }
        self.buf.clear();
        self.src = 0.0;
        out
    }
}

/// Hàm thuần để test: mono `input` ở `in_rate` → mono 16 kHz.

/// State chia sẻ giữa `VoiceRecorder` và callback mic (`'static`).
#[derive(Clone)]
struct RecIngest {
    pcm: Arc<Mutex<Vec<f32>>>,
    resamp: Arc<Mutex<RecResampler>>,
    stop: Arc<AtomicBool>,
    last_peak: Arc<Mutex<f32>>,
}

/// Downmix interleaved `data` (mỗi frame `channels` mẫu) về mono, resample về
/// 16 kHz, append vào `pcm`, cập nhật meter. `sample` convert 1 mẫu về f32.
fn ingest_interleaved<S: Copy>(
    st: &RecIngest,
    data: &[S],
    channels: usize,
    sample: fn(S) -> f32,
) {
    if st.stop.load(Ordering::Relaxed) {
        return;
    }
    let ch = channels.max(1);
    let total_frames = data.len() / ch;
    if total_frames == 0 {
        return;
    }
    // Downmix về mono trước để resampler chỉ làm việc trên 1 kênh.
    let mut mono = Vec::with_capacity(total_frames);
    for f in 0..total_frames {
        let mut sum = 0.0f32;
        for c in 0..ch {
            sum += sample(data[f * ch + c]);
        }
        mono.push(sum / ch as f32);
    }
    let mut peak = 0.0f32;
    if let (Ok(mut resamp), Ok(mut pcm)) = (st.resamp.lock(), st.pcm.lock()) {
        for v in resamp.push_frames(&mono) {
            let a = v.abs();
            if a > peak {
                peak = a;
            }
            pcm.push(v);
        }
        if pcm.len() > VOICE_MAX_SAMPLES {
            let drop_n = pcm.len() - VOICE_MAX_SAMPLES;
            pcm.drain(..drop_n);
        }
    }
    crate::media::set_mic_level_from_peak(peak);
    if let Ok(mut g) = st.last_peak.lock() {
        *g = peak;
    }
}

/// Xóa meter của recorder, nhưng không đè level của call đang active: chỉ xóa
/// khi mức hiện tại đúng là mức recorder đã đặt (so sánh sau lượng tử hóa
/// permille — call active ghi giá trị khác sẽ không khớp nên được giữ nguyên).
fn clear_recorder_meter(last_peak: &Arc<Mutex<f32>>) {
    let ours = last_peak
        .lock()
        .map(|g| (g.clamp(0.0, 1.0) * 1000.0) as u32)
        .unwrap_or(u32::MAX);
    if crate::media::mic_level_permille() == ours {
        crate::media::set_mic_level_from_peak(0.0);
    }
}
pub struct VoiceRecorder {
    stop: Arc<AtomicBool>,
    // Giữ `Stream` trực tiếp: cpal::Stream không Send nên không spawn thread giữ
    // được — callback mic sống chừng nào struct còn sống (GUI giữ tới lúc gửi/huỷ).
    _stream: Option<cpal::Stream>,
    pcm: Arc<Mutex<Vec<f32>>>,
    resamp: Arc<Mutex<RecResampler>>,
    last_peak: Arc<Mutex<f32>>,
    error: Arc<Mutex<Option<String>>>,
    started_at: std::time::Instant,
}

impl Drop for VoiceRecorder {
    /// Mọi đường dừng (cancel / stop_and_encode Ok+Err / rớt giữa chừng) đều
    /// tắt callback và xóa meter của recorder (không đè call đang active).
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        clear_recorder_meter(&self.last_peak);
    }
}

impl VoiceRecorder {
    /// Mở mic mặc định và bắt đầu thu. Lỗi (không mic / không quyền macOS /
    /// thiết bị bận) trả `Err` message thân thiện để GUI toast — không panic.
    pub fn start() -> Result<Self> {
        use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
        let host = cpal::default_host();
        let input_dev = host.default_input_device().ok_or_else(|| {
            anyhow::anyhow!("Không tìm thấy micro trên máy. Hãy cắm micro rồi thử lại.")
        })?;
        let in_cfg = input_dev
            .default_input_config()
            .map_err(|e| mic_friendly_error("Không mở được micro", &e.to_string()))?;
        let in_rate = in_cfg.sample_rate().0.max(1);
        let in_channels = (in_cfg.channels() as usize).max(1);
        let sample_format = in_cfg.sample_format();
        let in_cfg_std: cpal::StreamConfig = in_cfg.into();
        let pcm: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::with_capacity(16000 * 8)));
        let resamp: Arc<Mutex<RecResampler>> =
            Arc::new(Mutex::new(RecResampler::new(in_rate)));
        let last_peak: Arc<Mutex<f32>> = Arc::new(Mutex::new(0.0));
        let stop = Arc::new(AtomicBool::new(false));
        let st = RecIngest {
            pcm: pcm.clone(),
            resamp: resamp.clone(),
            stop: stop.clone(),
            last_peak: last_peak.clone(),
        };
        let error = Arc::new(Mutex::new(None::<String>));
        // Mỗi nhánh match cần err-callback riêng (closure không Copy).
        let mk_err = |err_cb: Arc<Mutex<Option<String>>>| {
            move |e: cpal::StreamError| {
                if let Ok(mut g) = err_cb.lock() {
                    if g.is_none() {
                        *g = Some(
                            mic_friendly_error("Lỗi micro khi đang thu", &e.to_string()).to_string(),
                        );
                    }
                }
            }
        };
        // Build theo đúng sample format thiết bị quảng cáo (mic chỉ nhận
        // integer sẽ fail nếu ép f32), convert về f32 rồi xử lý chung.
        let stream = match sample_format {
            cpal::SampleFormat::F32 => {
                let st = st.clone();
                input_dev.build_input_stream(
                    &in_cfg_std,
                    move |data: &[f32], _| ingest_interleaved(&st, data, in_channels, |v| v),
                    mk_err(error.clone()),
                    None,
                )
            }
            cpal::SampleFormat::I16 => {
                let st = st.clone();
                input_dev.build_input_stream(
                    &in_cfg_std,
                    move |data: &[i16], _| {
                        ingest_interleaved(&st, data, in_channels, |v| v as f32 / 32768.0)
                    },
                    mk_err(error.clone()),
                    None,
                )
            }
            cpal::SampleFormat::U16 => {
                let st = st.clone();
                input_dev.build_input_stream(
                    &in_cfg_std,
                    move |data: &[u16], _| {
                        ingest_interleaved(&st, data, in_channels, |v| {
                            (v as f32 - 32768.0) / 32768.0
                        })
                    },
                    mk_err(error.clone()),
                    None,
                )
            }
            fmt => {
                return Err(mic_friendly_error(
                    "Không mở được micro để thu",
                    &format!("định dạng mẫu không hỗ trợ ({fmt:?})"),
                ));
            }
        }
        .map_err(|e| mic_friendly_error("Không mở được micro để thu", &e.to_string()))?;
        stream.play().map_err(|e| {
            anyhow::anyhow!("Không bắt đầu thu được ({e}). Kiểm tra quyền Micro trong System Settings → Privacy & Security → Microphone.")
        })?;
        Ok(Self {
            stop,
            _stream: Some(stream),
            pcm,
            resamp,
            last_peak,
            error,
            started_at: std::time::Instant::now(),
        })
    }

    /// Số mẫu 16 kHz đã thu (để render timer).
    pub fn samples(&self) -> u64 {
        self.pcm.lock().map(|b| b.len() as u64).unwrap_or(0)
    }

    /// Thời gian đã thu (để render timer).
    pub fn elapsed(&self) -> std::time::Duration {
        self.started_at.elapsed()
    }

    /// Lỗi bất đồng bộ từ mic callback (nếu có).
    pub fn take_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|mut g| g.take())
    }

    /// Hủy thu, bỏ dữ liệu (nút X). `Drop` xóa meter của recorder.
    pub fn cancel(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        drop(self._stream.take());
    }

    /// Stop capture and take the recorded mono samples without encoding.
    ///
    /// The `cpal::Stream` owned by the recorder is not `Send`, so the
    /// recorder itself cannot move to a background thread; stopping capture,
    /// dropping the stream and flushing the resampler tail stay on the
    /// caller's thread, and only the resulting sample buffer (which is
    /// `Send`) crosses to the encoder via [`encode_voice_samples`]. Returns
    /// an error when no samples were captured.
    pub fn stop_and_take_samples(mut self) -> Result<Vec<f32>> {
        self.stop.store(true, Ordering::Relaxed);
        drop(self._stream.take());
        if let (Ok(mut resamp), Ok(mut pcm)) = (self.resamp.lock(), self.pcm.lock()) {
            pcm.extend(resamp.flush());
        }
        let samples_vec: Vec<f32> = self
            .pcm
            .lock()
            .map(|mut b| std::mem::take(&mut *b))
            .unwrap_or_default();
        if samples_vec.is_empty() {
            anyhow::bail!("Chưa thu được âm thanh nào — hãy giữ micro và nói to hơn.");
        }
        Ok(samples_vec)
    }

    /// Stop recording and encode it synchronously.
    ///
    /// Encodes PCM to AAC (ffmpeg) with an MP3 fallback into an owner-only
    /// temp directory. Callers must invoke [`VoiceRecord::cleanup`] after
    /// upload, including on failure paths that surface a record.
    pub fn stop_and_encode(self) -> Result<VoiceRecord> {
        let samples_vec = self.stop_and_take_samples()?;
        encode_voice_samples(samples_vec)
    }
}

/// Encode captured mono 16 kHz samples into a [`VoiceRecord`].
///
/// Prefers AAC via ffmpeg and falls back to MP3, writing into an owner-only
/// temp directory. This is the blocking half of
/// [`VoiceRecorder::stop_and_encode`], split out so callers can run it on a
/// background thread after [`VoiceRecorder::stop_and_take_samples`].
pub fn encode_voice_samples(samples_vec: Vec<f32>) -> Result<VoiceRecord> {
    if samples_vec.is_empty() {
        anyhow::bail!("Chưa thu được âm thanh nào — hãy giữ micro và nói to hơn.");
    }
    let duration_secs = (samples_vec.len() as u64).div_ceil(16000).max(1);
    let tag = crate::login::unix_now();
    let samples_n = samples_vec.len() as u64;
    match encode_mono_aac_16k(&samples_vec, tag) {
        Ok((path, dir)) => {
            return Ok(VoiceRecord {
                path,
                mime: "audio/aac".into(),
                duration_secs,
                samples: samples_n,
                dir: Some(dir),
            });
        }
        Err(_) => {}
    }
    let dir = voice_temp_dir(tag)?;
    let mp3_bytes = encode_mono_mp3_16k(&samples_vec).inspect_err(|_| {
        let _ = std::fs::remove_dir(&dir);
    })?;
    let path = dir.join(format!("ctdozlite_voice_{tag}.mp3"));
    if let Err(e) = std::fs::write(&path, &mp3_bytes) {
        let _ = std::fs::remove_dir(&dir);
        anyhow::bail!("Không ghi được file thoại tạm ({e})");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(VoiceRecord {
        path,
        mime: "audio/mpeg".into(),
        duration_secs,
        samples: samples_n,
        dir: Some(dir),
    })
}

/// Message lỗi mic thân thiện, đặc biệt khi macOS từ chối quyền (không crash).
fn mic_friendly_error(ctx: &str, raw: &str) -> anyhow::Error {
    if raw.contains("Permission") || raw.contains("permission") || raw.contains("NotAllowed") {
        anyhow::anyhow!(
            "{ctx}: Zalo Lite chưa được cấp quyền Micro. Mở System Settings → Privacy & Security → Microphone và bật cho ứng dụng, rồi thử lại."
        )
    } else {
        anyhow::anyhow!("{ctx} ({raw}). Kiểm tra micro có bị app khác giữ không.")
    }
}

/// Encode PCM mono 16 kHz float `[-1, 1]` → MP3 bytes (pure-Rust `rusty_mp3`,
/// CBR 64 kbps mono — đủ cho voice, file nhẹ).
pub fn encode_mono_mp3_16k(pcm_mono_16k: &[f32]) -> Result<Vec<u8>> {
    if pcm_mono_16k.is_empty() {
        anyhow::bail!("Không có mẫu âm thanh để encode");
    }
    let mut enc = rusty_mp3::Mp3Encoder::new(rusty_mp3::Mp3EncoderConfig {
        bitrate_kbps: 64,
        vbr_quality: None,
    });
    enc.push_pcm_f32(pcm_mono_16k, 1, 16000)
        .map_err(|e| anyhow::anyhow!("encode MP3 thất bại ({e:?})"))?;
    enc.finish();
    let mut out = Vec::new();
    loop {
        match enc.next_packet() {
            Ok(pkt) => out.extend_from_slice(&pkt),
            Err(rusty_mp3::Error::Eof) => break,
            Err(rusty_mp3::Error::Again) => {
                anyhow::bail!("encode MP3 thất bại (Again sau finish)")
            }
            Err(e) => anyhow::bail!("encode MP3 thất bại ({e:?})"),
        }
    }
    if out.is_empty() {
        anyhow::bail!("encode MP3 cho ra 0 byte");
    }
    Ok(out)
}

/// Encode PCM mono 16 kHz float → file AAC (.aac ADTS) qua ffmpeg (stdin raw f32le).
/// Trả `(file, dir)`: file nằm trong thư mục tạm owner-only mới tạo.
/// Err khi không có ffmpeg hoặc ffmpeg fail → caller fallback MP3.
/// Luôn dọn dir khi fail (không để lại file mồ côi trong `/tmp` chia sẻ).
pub fn encode_mono_aac_16k(
    pcm_mono_16k: &[f32],
    tag: i64,
) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    use std::io::Write;
    if pcm_mono_16k.is_empty() {
        anyhow::bail!("Không có mẫu âm thanh để encode");
    }
    let dir = voice_temp_dir(tag)?;
    let path = dir.join(format!("ctdozlite_voice_{tag}.aac"));
    let spawn_r = std::process::Command::new("ffmpeg")
        .args([
            "-y", "-loglevel", "error",
            "-f", "f32le", "-ar", "16000", "-ac", "1", "-i", "pipe:0",
            "-c:a", "aac", "-b:a", "64k", "-f", "adts",
            path.to_string_lossy().as_ref(),
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let mut child = match spawn_r {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_dir(&dir);
            anyhow::bail!("Không chạy được ffmpeg ({e})");
        }
    };
    let mut pcm_bytes = Vec::with_capacity(pcm_mono_16k.len() * 4);
    for s in pcm_mono_16k {
        pcm_bytes.extend_from_slice(&s.to_le_bytes());
    }
    let write_r = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("Không mở được stdin của ffmpeg"))
        .and_then(|mut stdin| {
            stdin
                .write_all(&pcm_bytes)
                .map_err(|e| anyhow::anyhow!("Ghi PCM vào ffmpeg thất bại ({e})"))
        });
    if let Err(e) = write_r {
        let _ = child.wait();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        return Err(e);
    }
    let status = child.wait().map_err(|e| anyhow::anyhow!("ffmpeg lỗi ({e})"))?;
    if !status.success() || path.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
        anyhow::bail!("ffmpeg encode AAC thất bại");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok((path, dir))
}

fn run_pass_through(stop: Arc<AtomicBool>) -> Result<()> {
    let host = cpal::default_host();
    let input_dev = host
        .default_input_device()
        .ok_or_else(|| anyhow::anyhow!("no default input device"))?;
    let output_dev = host
        .default_output_device()
        .ok_or_else(|| anyhow::anyhow!("no default output device"))?;

    let in_cfg = input_dev.default_input_config()?;
    let out_cfg = output_dev.default_output_config()?;

    let channels = in_cfg.channels() as usize;

    let ring: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::with_capacity(48000)));
    let ring_in = ring.clone();
    let ring_out = ring.clone();

    let input_stream = input_dev.build_input_stream(
        &in_cfg.into(),
        move |data: &[f32], _| {
            if let Ok(mut buf) = ring_in.lock() {
                buf.extend_from_slice(data);
                if buf.len() > 48000 * channels {
                    let drop = buf.len() - 48000 * channels;
                    buf.drain(0..drop);
                }
            }
        },
        |e| eprintln!("input stream error: {e}"),
        None,
    )?;
    input_stream.play()?;

    let output_stream = output_dev.build_output_stream(
        &out_cfg.into(),
        move |data: &mut [f32], _| {
            if let Ok(mut buf) = ring_out.lock() {
                let n = data.len().min(buf.len());
                for (i, slot) in data.iter_mut().enumerate() {
                    *slot = if i < n { buf[i] } else { 0.0 };
                }
                if n > 0 {
                    buf.drain(0..n);
                }
            } else {
                for s in data.iter_mut() {
                    *s = 0.0;
                }
            }
        },
        |e| eprintln!("output stream error: {e}"),
        None,
    )?;
    output_stream.play()?;

    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    drop(input_stream);
    drop(output_stream);
    Ok(())
}

/// List available input (microphone) device names.
pub fn list_input_devices() -> Result<Vec<String>> {
    let host = cpal::default_host();
    let mut out = Vec::new();
    for d in host.input_devices()? {
        if let Ok(name) = d.name() {
            out.push(name);
        }
    }
    Ok(out)
}

/// List available output (speaker) device names.
pub fn list_output_devices() -> Result<Vec<String>> {
    let host = cpal::default_host();
    let mut out = Vec::new();
    for d in host.output_devices()? {
        if let Ok(name) = d.name() {
            out.push(name);
        }
    }
    Ok(out)
}

/// Open the default mic and speaker and run pass-through for `seconds` (smoke test).
pub fn run_loopback(seconds: u64) -> Result<()> {
    let session = AudioHandle::start()?;
    std::thread::sleep(std::time::Duration::from_secs(seconds));
    drop(session);
    Ok(())
}

/// Hard cap for one voice message (5 minutes): the GUI auto-finishes the
/// recording into its preview bar at this point.
pub const VOICE_MAX_RECORD_SECS: u64 = 300;

/// Decoded voice clip: mono PCM at [`VOICE_TARGET_RATE`], f32 in `[-1, 1]`.
pub struct VoiceClip {
    /// Mono 16 kHz samples, capped at [`VOICE_MAX_SAMPLES`].
    pub samples: Vec<f32>,
}

impl VoiceClip {
    /// Clip length in seconds.
    pub fn duration_secs(&self) -> f64 {
        self.samples.len() as f64 / VOICE_TARGET_RATE as f64
    }
}

/// Decode compressed voice bytes (AAC/M4A/MP3/OGG…) into a [`VoiceClip`].
///
/// ffmpeg (already the AAC encoder's runtime dependency) decodes when it is
/// installed; MP3 falls back to the pure-Rust `rusty_mp3` decoder. Callers on
/// the GUI side must run this on a background thread.
///
/// # Errors
/// Empty input, or neither decoder produced any samples.
pub fn decode_voice_bytes(bytes: &[u8], file_name: &str) -> Result<VoiceClip> {
    if bytes.is_empty() {
        anyhow::bail!("File thoại rỗng");
    }
    let ffmpeg_samples = decode_ffmpeg(bytes).unwrap_or_default();
    if !ffmpeg_samples.is_empty() {
        return Ok(VoiceClip {
            samples: ffmpeg_samples,
        });
    }
    let samples = decode_mp3_pure(bytes).map_err(|_| {
        anyhow::anyhow!(
            "Không giải mã được \"{file_name}\" trong app (định dạng này cần ffmpeg)"
        )
    })?;
    Ok(VoiceClip { samples })
}

/// Decode compressed audio with the ffmpeg CLI (stdin -> f32le 16 kHz mono stdout).
///
/// The payload is written from a second thread so ffmpeg can never deadlock on
/// a full stdin pipe while its stdout pipe is full, and `-t` bounds the output
/// to [`VOICE_MAX_SAMPLES`] even for a hostile file.
fn decode_ffmpeg(bytes: &[u8]) -> Result<Vec<f32>> {
    use std::io::{Read, Write};
    let max_secs = ((VOICE_MAX_SAMPLES / VOICE_TARGET_RATE as usize) as u32).to_string();
    let mut child = std::process::Command::new("ffmpeg")
        .args([
            "-loglevel",
            "error",
            "-i",
            "pipe:0",
            "-t",
            max_secs.as_str(),
            "-f",
            "f32le",
            "-ac",
            "1",
            "-ar",
            "16000",
            "pipe:1",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| anyhow::anyhow!("ffmpeg: {e}"))?;
    let payload = bytes.to_vec();
    let writer = child.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&payload);
        })
    });
    let mut raw = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut raw);
    }
    let status = child.wait();
    if let Some(w) = writer {
        let _ = w.join();
    }
    if !status.map(|s| s.success()).unwrap_or(false) {
        anyhow::bail!("ffmpeg không giải mã được");
    }
    Ok(pcm_bytes_to_samples(&raw))
}

/// Convert little-endian f32le bytes to samples, capped at [`VOICE_MAX_SAMPLES`].
fn pcm_bytes_to_samples(raw: &[u8]) -> Vec<f32> {
    let mut out: Vec<f32> = raw
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect();
    out.truncate(VOICE_MAX_SAMPLES);
    out
}

/// Decode MP3 bytes with the pure-Rust decoder, downmixing and resampling to 16 kHz mono.
fn decode_mp3_pure(bytes: &[u8]) -> Result<Vec<f32>> {
    let mut decoder = rusty_mp3::Mp3Decoder::new();
    decoder.push(bytes);
    decoder.flush();
    let mut resamp: Option<RecResampler> = None;
    let mut out = Vec::new();
    while let Ok(frame) = decoder.next_frame() {
        let rs = resamp.get_or_insert_with(|| RecResampler::new(frame.sample_rate));
        let ch = frame.channels.max(1) as usize;
        let mono: Vec<f32> = frame
            .samples
            .chunks(ch)
            .map(|f| f.iter().sum::<f32>() / ch as f32)
            .collect();
        out.extend(rs.push_frames(&mono));
        if out.len() >= VOICE_MAX_SAMPLES {
            break;
        }
    }
    if let Some(mut rs) = resamp {
        out.extend(rs.flush());
    }
    out.truncate(VOICE_MAX_SAMPLES);
    if out.is_empty() {
        anyhow::bail!("MP3 không có mẫu âm thanh");
    }
    Ok(out)
}

/// Shared state of one playing voice clip: written by the cpal output callback,
/// read by the GUI. Every field is atomic because the two run on different threads.
pub struct VoicePlayback {
    samples: Arc<Vec<f32>>,
    /// Playback position in source samples, stored as f64 bits (atomics have no f64).
    position: AtomicU64,
    playing: AtomicBool,
    /// Playback speed in percent (100 = 1x, 150 = 1.5x, 200 = 2x).
    speed_x100: AtomicU32,
    error: Mutex<Option<String>>,
}

impl VoicePlayback {
    fn new(samples: Vec<f32>) -> Self {
        Self {
            samples: Arc::new(samples),
            position: AtomicU64::new(0.0f64.to_bits()),
            playing: AtomicBool::new(true),
            speed_x100: AtomicU32::new(100),
            error: Mutex::new(None),
        }
    }

    /// Total clip length in seconds.
    pub fn duration_secs(&self) -> f64 {
        self.samples.len() as f64 / VOICE_TARGET_RATE as f64
    }

    /// Current media position in seconds.
    pub fn position_secs(&self) -> f64 {
        f64::from_bits(self.position.load(Ordering::Relaxed)) / VOICE_TARGET_RATE as f64
    }

    /// Whether the output callback is currently consuming samples.
    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    /// Pause/resume; pressing play after the end restarts from the beginning.
    pub fn set_playing(&self, playing: bool) {
        if playing && self.position_secs() >= self.duration_secs() - 0.01 {
            self.position.store(0.0f64.to_bits(), Ordering::Relaxed);
        }
        self.playing.store(playing, Ordering::Relaxed);
    }

    /// Flip pause/play and return the new playing flag.
    pub fn toggle(&self) -> bool {
        let next = !self.is_playing();
        self.set_playing(next);
        next
    }

    /// Jump to `secs`, clamped into the clip.
    pub fn seek_secs(&self, secs: f64) {
        let clamped = secs.clamp(0.0, self.duration_secs());
        self.position.store(
            (clamped * VOICE_TARGET_RATE as f64).to_bits(),
            Ordering::Relaxed,
        );
    }

    /// Current speed in percent (100/150/200).
    pub fn speed_x100(&self) -> u32 {
        self.speed_x100.load(Ordering::Relaxed)
    }

    /// Cycle 1x -> 1.5x -> 2x -> 1x and return the new percent.
    pub fn cycle_speed(&self) -> u32 {
        let next = match self.speed_x100() {
            150 => 200,
            200 => 100,
            _ => 150,
        };
        self.speed_x100.store(next, Ordering::Relaxed);
        next
    }

    /// Take a pending device error, if any.
    pub fn take_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|mut g| g.take())
    }
}

/// Handle to the thread that owns the cpal output stream of one clip.
/// Dropping it stops playback and joins that thread.
pub struct VoiceOutput {
    playback: Arc<VoicePlayback>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl VoiceOutput {
    /// Play `clip` on the default output device.
    ///
    /// The cpal stream is created and owned by a dedicated thread because
    /// `cpal::Stream` is `!Send`; the GUI only shares atomics with it.
    pub fn start(clip: VoiceClip) -> Self {
        let playback = Arc::new(VoicePlayback::new(clip.samples));
        let stop = Arc::new(AtomicBool::new(false));
        let pb = playback.clone();
        let st = stop.clone();
        let thread = thread::spawn(move || {
            if let Err(e) = run_voice_output(pb.clone(), st) {
                if let Ok(mut g) = pb.error.lock() {
                    *g = Some(e.to_string());
                }
            }
        });
        Self {
            playback,
            stop,
            thread: Some(thread),
        }
    }

    /// Shared playback state (position, pause, speed) for the GUI.
    pub fn playback(&self) -> &Arc<VoicePlayback> {
        &self.playback
    }
}

impl Drop for VoiceOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Open the default output device and keep the cpal stream alive until `stop`.
fn run_voice_output(playback: Arc<VoicePlayback>, stop: Arc<AtomicBool>) -> Result<()> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| anyhow::anyhow!("Không tìm thấy loa trên máy"))?;
    let cfg = device.default_output_config()?;
    let sample_format = cfg.sample_format();
    let config: cpal::StreamConfig = cfg.into();
    let channels = config.channels as usize;
    let out_rate = config.sample_rate.0;
    let mk_err = |pb: Arc<VoicePlayback>| {
        move |e: cpal::StreamError| {
            if let Ok(mut g) = pb.error.lock() {
                *g = Some(format!("Lỗi loa: {e}"));
            }
        }
    };
    let stream = match sample_format {
        cpal::SampleFormat::F32 => {
            let pb = playback.clone();
            device.build_output_stream(
                &config,
                move |data: &mut [f32], _| fill_output(data, channels, out_rate, &pb),
                mk_err(playback.clone()),
                None,
            )?
        }
        cpal::SampleFormat::I16 => {
            let pb = playback.clone();
            device.build_output_stream(
                &config,
                move |data: &mut [i16], _| fill_output(data, channels, out_rate, &pb),
                mk_err(playback.clone()),
                None,
            )?
        }
        cpal::SampleFormat::U16 => {
            let pb = playback.clone();
            device.build_output_stream(
                &config,
                move |data: &mut [u16], _| fill_output(data, channels, out_rate, &pb),
                mk_err(playback.clone()),
                None,
            )?
        }
        fmt => anyhow::bail!("Định dạng âm thanh loa không hỗ trợ ({fmt:?})"),
    };
    stream.play()?;
    while !stop.load(Ordering::Relaxed) {
        thread::sleep(std::time::Duration::from_millis(10));
    }
    drop(stream);
    Ok(())
}

/// Resample the mono clip into the interleaved device buffer at the current
/// position and speed; silence while paused. Only this callback advances the
/// shared position, so the GUI never touches the audio data.
fn fill_output<S>(data: &mut [S], channels: usize, out_rate: u32, playback: &VoicePlayback)
where
    S: cpal::Sample + cpal::FromSample<f32>,
{
    let ch = channels.max(1);
    let speed = playback.speed_x100.load(Ordering::Relaxed) as f64 / 100.0;
    let step = (VOICE_TARGET_RATE as f64 / out_rate.max(1) as f64) * speed;
    let samples = &playback.samples;
    let len = samples.len();
    if len == 0 || !playback.playing.load(Ordering::Relaxed) {
        for s in data.iter_mut() {
            *s = S::from_sample(0.0f32);
        }
        return;
    }
    let mut pos = f64::from_bits(playback.position.load(Ordering::Relaxed));
    for frame in data.chunks_mut(ch) {
        let v = if pos >= len as f64 {
            0.0
        } else {
            let i = pos as usize;
            if i + 1 < len {
                let frac = (pos - i as f64) as f32;
                samples[i] + (samples[i + 1] - samples[i]) * frac
            } else {
                samples[i]
            }
        };
        let v = v.clamp(-1.0, 1.0);
        for s in frame.iter_mut() {
            *s = S::from_sample(v);
        }
        pos += step;
    }
    if pos >= len as f64 {
        playback.playing.store(false, Ordering::Relaxed);
        pos = len as f64;
    }
    playback.position.store(pos.to_bits(), Ordering::Relaxed);
}

#[cfg(test)]
mod voice_tests {
    use super::*;

    #[test]
    fn pure_mp3_decode_round_trips_encoded_voice() {
        let pcm: Vec<f32> = (0..16_000)
            .map(|i| ((i as f32) * 0.05).sin() * 0.3)
            .collect();
        let mp3 = encode_mono_mp3_16k(&pcm).expect("encode MP3");
        let decoded = decode_mp3_pure(&mp3).expect("decode MP3");
        assert!(
            decoded.len() >= 12_000,
            "decoded too few samples: {}",
            decoded.len()
        );
    }

    #[test]
    fn playback_position_seek_and_speed_are_clamped() {
        let pb = VoicePlayback::new(vec![0.0; 16_000]);
        assert!((pb.duration_secs() - 1.0).abs() < 1e-6);
        assert_eq!(pb.speed_x100(), 100);
        assert_eq!(pb.cycle_speed(), 150);
        assert_eq!(pb.cycle_speed(), 200);
        assert_eq!(pb.cycle_speed(), 100);
        pb.seek_secs(99.0);
        assert!((pb.position_secs() - 1.0).abs() < 1e-6);
        pb.seek_secs(-3.0);
        assert_eq!(pb.position_secs(), 0.0);
    }

    #[test]
    fn decode_rejects_empty_payload() {
        assert!(decode_voice_bytes(&[], "x.mp3").is_err());
    }
}
