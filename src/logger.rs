//! Global request/response logger and dev inspection scanner.
//!
//! In Dev mode (`--dev`), logs raw decrypted payloads, endpoint metrics, and provides
//! a diagnostic scanner. In Production mode, logs and dev panels are hidden and sanitized.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, LazyLock};

/// Fixed capacity of the always-on error ring used by diagnostics export.
pub const ERROR_RING_CAPACITY: usize = 500;
/// Maximum characters one exported log line may keep.
pub const EXPORT_LINE_MAX_CHARS: usize = 240;
/// Current crash log size cap before rotation.
pub const CRASH_LOG_MAX_BYTES: u64 = 1_000_000;
/// Number of rotated crash log generations kept beside the current file.
pub const CRASH_LOG_GENERATIONS: usize = 3;
/// Maximum characters of a single crash log line.
pub const CRASH_LOG_LINE_MAX_CHARS: usize = 16_384;

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub id: usize,
    pub timestamp: String,
    pub method: String,
    pub url: String,
    pub status: Option<u16>,
    pub latency_ms: u128,
    pub payload_preview: String,
    pub decrypted_preview: Option<String>,
    pub is_error: bool,
    pub error_msg: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ScanFinding {
    pub level: FindingLevel,
    pub title: String,
    pub detail: String,
    pub suggestion: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindingLevel {
    Info,
    Warning,
    Critical,
}

pub struct LoggerState {
    pub dev_mode: bool,
    pub entries: Vec<LogEntry>,
    pub max_entries: usize,
    counter: usize,
    error_ring: VecDeque<LogEntry>,
}

impl Default for LoggerState {
    fn default() -> Self {
        Self {
            dev_mode: false,
            entries: Vec::new(),
            max_entries: 500,
            counter: 0,
            error_ring: VecDeque::with_capacity(ERROR_RING_CAPACITY),
        }
    }
}

impl LoggerState {
    /// Request entries remain dev-only, exactly like the dev log panel.
    fn record_request(&mut self, entry: LogEntry) {
        if !self.dev_mode {
            return;
        }
        self.push_dev(entry);
    }

    /// Errors always land in the bounded diagnostics ring; the dev panel also
    /// sees them when dev mode is on.
    fn record_error(&mut self, entry: LogEntry) {
        if self.dev_mode {
            self.push_dev(entry.clone());
        }
        if self.error_ring.len() >= ERROR_RING_CAPACITY {
            self.error_ring.pop_front();
        }
        self.error_ring.push_back(entry);
    }

    fn push_dev(&mut self, entry: LogEntry) {
        self.entries.push(entry);
        while self.entries.len() > self.max_entries {
            self.entries.remove(0);
        }
    }

    /// Always-on error ring, oldest first.
    pub fn error_entries(&self) -> Vec<LogEntry> {
        self.error_ring.iter().cloned().collect()
    }

    pub fn error_ring_len(&self) -> usize {
        self.error_ring.len()
    }
}

pub static LOGGER: LazyLock<Arc<Mutex<LoggerState>>> = LazyLock::new(|| {
    Arc::new(Mutex::new(LoggerState::default()))
});

/// Initialize logging configuration.
pub fn init(dev_mode: bool) {
    if let Ok(mut state) = LOGGER.lock() {
        state.dev_mode = dev_mode;
    }
}

pub fn is_dev_mode() -> bool {
    LOGGER.lock().map(|s| s.dev_mode).unwrap_or(false)
}

pub fn log_request(
    method: &str,
    url: &str,
    status: Option<u16>,
    latency_ms: u128,
    payload_preview: &str,
    decrypted_preview: Option<&str>,
    error_msg: Option<&str>,
) {
    if !is_dev_mode() {
        return;
    }
    let now = crate::login::unix_now();
    let time_str = format!(
        "{:02}:{:02}:{:02}",
        (now / 3600) % 24,
        (now / 60) % 60,
        now % 60
    );

    let is_error = status.map(|s| s >= 400).unwrap_or(false) || error_msg.is_some();

    if let Ok(mut state) = LOGGER.lock() {
        state.counter += 1;
        let entry = LogEntry {
            id: state.counter,
            timestamp: time_str,
            method: method.to_string(),
            url: url.to_string(),
            status,
            latency_ms,
            payload_preview: payload_preview.to_string(),
            decrypted_preview: decrypted_preview.map(str::to_string),
            is_error,
            error_msg: error_msg.map(str::to_string),
        };

        state.record_request(entry);
    }
}

/// Record an error in the always-on bounded ring, independent of dev flags.
pub fn log_error(context: &str, err: &str) {
    let now = crate::login::unix_now();
    let time_str = format!(
        "{:02}:{:02}:{:02}",
        (now / 3600) % 24,
        (now / 60) % 60,
        now % 60
    );

    if let Ok(mut state) = LOGGER.lock() {
        state.counter += 1;
        let entry = LogEntry {
            id: state.counter,
            timestamp: time_str,
            method: "ERR".to_string(),
            url: context.to_string(),
            status: None,
            latency_ms: 0,
            payload_preview: String::new(),
            decrypted_preview: None,
            is_error: true,
            error_msg: Some(err.to_string()),
        };

        state.record_error(entry);
    }
}

/// Ghi log sync ra file `sync_debug.log` (luôn ghi, kể cả production) để
/// chẩn đoán đồng bộ điện thoại. Xoay file khi > 1MB.
pub fn log_sync(msg: &str) {
    use std::io::Write;
    let candidates: [std::path::PathBuf; 2] = [
        std::path::PathBuf::from("sync_debug.log"),
        std::env::temp_dir().join("ctdozlite_sync_debug.log"),
    ];
    for path in &candidates {
        if path.metadata().map(|m| m.len()).unwrap_or(0) > 1_000_000 {
            let _ = std::fs::remove_file(path);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let now = crate::login::unix_now();
            let _ = writeln!(
                f,
                "[{:02}:{:02}:{:02}] {}",
                (now / 3600) % 24,
                (now / 60) % 60,
                now % 60,
                msg.chars().take(500).collect::<String>()
            );
            return;
        }
    }
}

pub fn get_entries() -> Vec<LogEntry> {
    LOGGER.lock().map(|s| s.entries.clone()).unwrap_or_default()
}

pub fn clear_entries() {
    if let Ok(mut state) = LOGGER.lock() {
        state.entries.clear();
    }
}

/// Drop the always-on error ring.
///
/// Called when the active account changes or the user logs out: the ring is
/// process-wide, so without this reset diagnostics would mix errors from two
/// accounts and could expose one account's data while another is active.
pub fn clear_error_ring() {
    if let Ok(mut state) = LOGGER.lock() {
        state.error_ring.clear();
    }
}

/// Always-on error ring snapshot, oldest first (diagnostics export source).
pub fn get_error_entries() -> Vec<LogEntry> {
    LOGGER
        .lock()
        .map(|s| s.error_entries())
        .unwrap_or_default()
}

/// Format at most `limit` recent errors as bounded, redacted export lines.
pub fn error_tail_for_export(limit: usize) -> Vec<String> {
    let mut entries = get_error_entries();
    let keep_from = entries.len().saturating_sub(limit);
    entries.drain(0..keep_from);
    entries
        .iter()
        .map(|e| {
            redact_for_export(&format!(
                "{} {}: {}",
                e.timestamp,
                e.url,
                e.error_msg.as_deref().unwrap_or_default()
            ))
        })
        .collect()
}

const SECRET_MARKERS: [&str; 11] = [
    "sek",
    "enk",
    "cookie",
    "token",
    "imei",
    "password",
    "passwd",
    "secret",
    "authorization",
    "api_key",
    "apikey",
];

fn looks_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SECRET_MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Bound one exported line and redact everything after a secret-looking token.
///
/// Diagnostics may only carry allowlisted data, so this is deliberately
/// conservative: a token whose key looks sensitive keeps the key but loses its
/// value, and every token from there on is dropped. That covers shapes the old
/// next-token rule leaked, such as `{"zpw_sek":"x"}`, `Authorization: Bearer x`
/// and `api_key: sk-1`.
pub fn redact_for_export(line: &str) -> String {
    let cleaned: String = line
        .chars()
        .map(|c| if c.is_control() && c != '\t' { ' ' } else { c })
        .collect();
    let mut out: Vec<String> = Vec::new();
    for token in cleaned.split_whitespace() {
        if let Some(eq) = token.find('=') {
            let key = &token[..eq];
            if looks_secret_key(key) {
                out.push(format!("{key}=[redacted]"));
                break;
            }
        }
        if looks_secret_key(token) {
            out.push("[redacted]".to_string());
            break;
        }
        out.push(token.to_string());
    }
    out.join(" ")
        .chars()
        .take(EXPORT_LINE_MAX_CHARS)
        .collect()
}

/// Rotate the crash log into numbered generations, dropping only the oldest.
///
/// `crash.log` becomes `.1`, `.1` becomes `.2`, and so on; a generation is only
/// ever removed when rotation overwrites it.
pub fn rotate_crash_log(path: &Path, generations: usize) -> std::io::Result<()> {
    fn gen_path(path: &Path, n: usize) -> PathBuf {
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(".{n}"));
        PathBuf::from(name)
    }
    if generations == 0 {
        return match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        };
    }
    let _ = std::fs::remove_file(gen_path(path, generations));
    for n in (1..generations).rev() {
        match std::fs::rename(gen_path(path, n), gen_path(path, n + 1)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    match std::fs::rename(path, gen_path(path, 1)) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Append one crash line, rotating first when it would push the file past `max_bytes`.
///
/// At most `max_bytes * (generations + 1)` bytes survive across all generations,
/// and the newest lines always stay in `crash.log`.
pub fn append_crash_log_with(
    path: &Path,
    line: &str,
    max_bytes: u64,
    generations: usize,
) -> std::io::Result<()> {
    use std::io::Write;
    let bounded: String = line.chars().take(CRASH_LOG_LINE_MAX_CHARS).collect();
    let bounded = if bounded.ends_with('\n') {
        bounded
    } else {
        format!("{bounded}\n")
    };
    let current_len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if current_len > 0 && current_len.saturating_add(bounded.len() as u64) > max_bytes {
        rotate_crash_log(path, generations)?;
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(bounded.as_bytes())?;
    file.flush()
}

/// Append to `crash.log` beside the current working directory with the standard caps.
pub fn append_crash_log(path: &Path, line: &str) -> std::io::Result<()> {
    append_crash_log_with(path, line, CRASH_LOG_MAX_BYTES, CRASH_LOG_GENERATIONS)
}

/// Read the newest `max_lines` crash lines, bounded to `max_bytes` from the end.
pub fn crash_log_tail(path: &Path, max_lines: usize, max_bytes: u64) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max_bytes);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.take(max_bytes).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text.lines().map(redact_for_export).collect();
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    if lines.len() > max_lines {
        lines.drain(0..lines.len() - max_lines);
    }
    lines
}

/// Diagnostic scanner: runs automated heuristics across captured logs and identifies
/// authentication, cryptographic, or network protocol anomalies.
pub fn scan_logs() -> Vec<ScanFinding> {
    let entries = get_entries();
    let mut findings = Vec::new();

    if entries.is_empty() {
        findings.push(ScanFinding {
            level: FindingLevel::Info,
            title: "Chưa có lưu lượng mạng".into(),
            detail: "Hệ thống chưa ghi nhận request/response nào để quét.".into(),
            suggestion: "Thực hiện thao tác đăng nhập hoặc tải lại danh sách bạn bè.".into(),
        });
        return findings;
    }

    let mut err_count = 0;
    let mut has_login = false;
    let mut has_friend_list = false;
    let mut has_crypto_err = false;

    for e in &entries {
        if e.is_error {
            err_count += 1;
        }
        if e.url.contains("login") || e.url.contains("authen") {
            has_login = true;
        }
        if e.url.contains("getfriends") || e.url.contains("preloadconvers") {
            has_friend_list = true;
        }

        if let Some(err) = &e.error_msg {
            if err.contains("18022") || err.contains("Signature") {
                has_crypto_err = true;
                findings.push(ScanFinding {
                    level: FindingLevel::Critical,
                    title: "Lỗi chữ ký (18022 Invalid Signature)".into(),
                    detail: format!("Request tới {} bị từ chối chữ ký.", e.url),
                    suggestion: "Kiểm tra tập trường ký trong signkey và thứ tự tham số.".into(),
                });
            } else if err.contains("18060") || err.contains("encryption protocol") {
                has_crypto_err = true;
                findings.push(ScanFinding {
                    level: FindingLevel::Critical,
                    title: "Lỗi giao thức mã hóa (18060)".into(),
                    detail: format!("Server từ chối tham số chưa mã hoá tại {}.", e.url),
                    suggestion: "Bắt buộc sử dụng ParamCipher v2 cho endpoint này.".into(),
                });
            } else if err.contains("600") || err.contains("zpw_sek") {
                findings.push(ScanFinding {
                    level: FindingLevel::Warning,
                    title: "Thiếu cookie phiên (600 zpw_sek not found)".into(),
                    detail: format!("Endpoint {} yêu cầu cookie phiên xác thực.", e.url),
                    suggestion: "Đảm bảo quét QR hoặc đăng nhập mật khẩu đã hoàn tất trước khi gọi.".into(),
                });
            }
        }
    }

    if err_count == 0 && !has_crypto_err {
        findings.push(ScanFinding {
            level: FindingLevel::Info,
            title: "Trạng thái giao thức hoạt động tốt".into(),
            detail: format!("Đã quét {} requests, toàn bộ phản hồi mã thành công (200 OK / error_code 0).", entries.len()),
            suggestion: "Không phát hiện lỗi mã hoá hay rò rỉ giao thức.".into(),
        });
    }

    if has_login && !has_friend_list {
        findings.push(ScanFinding {
            level: FindingLevel::Warning,
            title: "Đã đăng nhập nhưng chưa đồng bộ tin nhắn".into(),
            detail: "Đã có gói xác thực nhưng chưa thấy request getfriends/preloadconvers.".into(),
            suggestion: "Bấm nút làm mới (Refresh) để tải hội thoại.".into(),
        });
    }

    findings
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: usize) -> LogEntry {
        LogEntry {
            id,
            timestamp: "00:00:00".into(),
            method: "ERR".into(),
            url: "test::context".into(),
            status: None,
            latency_ms: 0,
            payload_preview: String::new(),
            decrypted_preview: None,
            is_error: true,
            error_msg: Some(format!("err-{id}")),
        }
    }

    #[test]
    fn error_ring_keeps_the_newest_500_and_drops_the_oldest() {
        let mut state = LoggerState::default();
        for id in 0..600 {
            state.record_error(entry(id));
        }
        assert_eq!(state.error_ring_len(), ERROR_RING_CAPACITY);
        let kept = state.error_entries();
        assert_eq!(kept.first().unwrap().id, 100);
        assert_eq!(kept.last().unwrap().id, 599);
        assert_eq!(kept.len(), ERROR_RING_CAPACITY);
    }

    #[test]
    fn request_entries_stay_dev_only_while_errors_are_always_kept() {
        let mut prod = LoggerState::default();
        prod.record_request(entry(1));
        prod.record_error(entry(2));
        assert!(prod.entries.is_empty());
        assert_eq!(prod.error_ring_len(), 1);

        let mut dev = LoggerState {
            dev_mode: true,
            ..Default::default()
        };
        dev.record_request(entry(3));
        dev.record_error(entry(4));
        assert_eq!(dev.entries.len(), 2);
        assert_eq!(dev.error_ring_len(), 1);
    }

    #[test]
    fn crash_log_rotation_caps_generations_and_keeps_newest_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crash.log");
        let max_bytes = 100u64;
        for i in 0..40 {
            append_crash_log_with(&path, &format!("line-{i:03}"), max_bytes, CRASH_LOG_GENERATIONS)
                .unwrap();
        }
        let gen_path = |n: usize| dir.path().join(format!("crash.log.{n}"));
        for n in 1..=CRASH_LOG_GENERATIONS {
            assert!(gen_path(n).exists(), "generation {n} must exist");
            assert!(std::fs::metadata(gen_path(n)).unwrap().len() <= max_bytes);
        }
        assert!(!gen_path(CRASH_LOG_GENERATIONS + 1).exists());
        assert!(std::fs::metadata(&path).unwrap().len() <= max_bytes);
        let current = std::fs::read_to_string(&path).unwrap();
        assert!(current.contains("line-039"));
        let previous = std::fs::read_to_string(gen_path(1)).unwrap();
        assert!(!previous.contains("line-039"));
        assert!(previous.contains("line-0"));
    }

    #[test]
    fn crash_log_tail_is_bounded_and_keeps_the_newest_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crash.log");
        let body: String = (0..50).map(|i| format!("line-{i:03}\n")).collect();
        std::fs::write(&path, body).unwrap();
        let tail = crash_log_tail(&path, 5, 60);
        assert_eq!(tail.len(), 5);
        assert!(tail.last().unwrap().contains("line-049"));
        assert!(tail.iter().all(|line| line.starts_with("line-")));
    }

    #[test]
    fn redact_for_export_drops_secret_values_and_bounds_length() {
        let line = "login zpw_sek=abc123 cookie=xyz token plain-secret ok";
        let out = redact_for_export(line);
        assert!(out.contains("zpw_sek=[redacted]"));
        assert!(!out.contains("abc123"));
        assert!(!out.contains("xyz"));
        assert!(!out.contains("plain-secret"));
        assert!(!out.contains("ok"));
        let long = "a".repeat(1000);
        assert_eq!(redact_for_export(&long).chars().count(), EXPORT_LINE_MAX_CHARS);
    }

    #[test]
    fn redact_for_export_covers_json_header_and_inline_key_shapes() {
        let json = redact_for_export(r#"payload {"zpw_sek":"s3cr3t-value"} tail"#);
        assert!(!json.contains("s3cr3t-value"));
        assert!(!json.contains("tail"));

        assert_eq!(
            redact_for_export("Authorization: Bearer abc.def.ghi"),
            "[redacted]"
        );
        assert_eq!(
            redact_for_export("request api_key: sk-1 secret"),
            "request [redacted]"
        );
        assert_eq!(
            redact_for_export("url=https://example.test zpw_sek=abc"),
            "url=https://example.test zpw_sek=[redacted]"
        );
    }
}
