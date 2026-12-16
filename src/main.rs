//! Zalo client in Rust — complete TUI & GUI.
//!
//! Protocol reimplemented from Zalo PC 26.10.11.
//!
//! Startup trace (`CTDOZLITE_STARTUP_TRACE=1`) reports session load, ingest and
//! hydrate for both frontends, and `first_frame` for the GUI only: it is marked
//! on the first `update_frame`, while the TUI's first draw happens inside
//! `tui::run_tui` with no hook to mark it (marking before the loop would
//! misreport the phase).

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

use anyhow::Result;
use session::Session;
pub use zalo_rust::{
    account_manager, agent, api_mcp, audio, auth, background, call, chat, clock, crypto, data_dir,
    endpoints,
    feed, gui, history_sync, ipc, llm, logger, login, media, media_resources, mem_compact,
    message_model,
    os_notify, os_theme, param_cipher, qr, reactions, scheduler, session, single_instance, socket,
    storage_manager, store, tg_bridge, tui, ui, unread, updater, voip_log,
};

pub const POLL_SECS: u64 = 4;

fn run_async<F: std::future::Future<Output = Result<()>>>(fut: F) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    rt.block_on(fut)
}

fn main() -> Result<()> {
    // Small arena cap before any thread allocates (see `tune_allocator`).
    mem_compact::tune_allocator();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let hidden = args
        .iter()
        .any(|a| a == background::HIDDEN_FLAG || a == "--background")
        && !cfg!(target_os = "macos");
    let daemon_role = args.iter().any(|a| a == "--daemon");
    let standalone = args.iter().any(|a| a == "--standalone");
    let takeover = args.iter().any(|a| a == background::TAKEOVER_FLAG);
    // `--open-thread <id>` or `ctdozlite://open/<id>`: the conversation to
    // open. A following flag is not an id, and empty/"0" name nothing.
    let open_thread = args
        .iter()
        .position(|a| a == "--open-thread")
        .and_then(|index| args.get(index + 1))
        .and_then(|value| single_instance::open_target(value))
        .or_else(|| args.iter().find_map(|arg| deeplink_open_thread(arg)));
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("ctdozlite v{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.iter().any(|a| a == "--check-update") {
        return run_async(async {
            match gui::check_github_release_cli().await {
                Ok(info) => {
                    if info.has_update {
                        println!(
                            "🚀 Có bản cập nhật mới v{} trên GitHub (hiện tại: v{})",
                            info.latest_version, info.current_version
                        );
                        println!("   Tiêu đề: {}", info.release_title);
                        println!("   Trang phát hành: {}", info.html_url);
                        if let Some(ref dl) = info.download_url {
                            println!("   Tải xuống: {dl}");
                        }
                        if !info.release_notes.trim().is_empty() {
                            println!("\n📋 Nội dung cập nhật & sửa lỗi (GitHub Releases API):");
                            for line in info.release_notes.lines() {
                                let trimmed = line.trim();
                                if trimmed.starts_with("- ")
                                    || trimmed.starts_with("* ")
                                    || trimmed.starts_with("### ")
                                {
                                    println!("   {trimmed}");
                                }
                            }
                        }
                        updater::notify_os_new_update_detached(
                            &info.latest_version,
                            &info.current_version,
                            &info.release_title,
                        );
                    } else {
                        println!(
                            "✅ Bạn đang sử dụng phiên bản mới nhất (v{})",
                            info.current_version
                        );
                    }
                    Ok(())
                }
                Err(e) => {
                    eprintln!("⚠️ Không kiểm tra được bản cập nhật từ GitHub API: {e}");
                    std::process::exit(1);
                }
            }
        });
    }
    #[cfg(windows)]
    if data_dir::set_persistent_directory(&args)? {
        return Ok(());
    }
    // Private camera helper modes (`--list-cameras`, `--capture-camera <id>`)
    // run before credentials, logging or the data directory are touched.
    if media::run_camera_helper_if_requested(&std::env::args().collect::<Vec<_>>())? {
        return Ok(());
    }
    let data_path = data_dir::initialize(&args)?;
    if args.iter().any(|a| a == "--print-data-dir") {
        println!("{}", data_path.display());
        return Ok(());
    }
    std::panic::set_hook(Box::new(|info| {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let bt = std::backtrace::Backtrace::force_capture();
        let msg = format!("[{ts}] PANIC: {info}\n{bt}\n");
        eprint!("{msg}");
        let _ = crate::logger::append_crash_log(std::path::Path::new("crash.log"), &msg);
    }));
    let dev_mode = args
        .iter()
        .any(|a| a == "--dev" || a == "-v" || a == "--verbose");
    let dump = args.iter().any(|a| a == "-d" || a == "--dump");
    let dump_raw = args.iter().any(|a| a == "--dump-raw");
    let force_tui = args.iter().any(|a| a == "--tui");
    let force_gui = args.iter().any(|a| a == "--gui");
    let force_qr = args.iter().any(|a| a == "--qr");
    let force_logout = args.iter().any(|a| a == "--logout");
    let force_mcp = args.iter().any(|a| a == "--mcp");
    if let Some(i) = args.iter().position(|a| a == "--auth") {
        let sub = args.get(i + 1).cloned().unwrap_or_else(|| "status".into());
        match sub.as_str() {
            "status" => {
                let set_key = std::fs::read_to_string("app_settings.json")
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .and_then(|v| v.get("llm_api_key").and_then(|k| k.as_str()).map(str::to_string))
                    .unwrap_or_default();
                let (key, src) = auth::resolve_key(&set_key);
                println!("LLM key: {} ({})", auth::mask(&key), auth::describe_source(src));
                return Ok(());
            }
            "set" => {
                let key = args.get(i + 2).cloned().unwrap_or_default();
                if key.trim().is_empty() {
                    anyhow::bail!("--auth set <key>: thiếu key");
                }
                auth::keychain_set(key.trim())?;
                println!("Đã lưu key vào OS keychain (ctdozlite/llm-api-key).");
                return Ok(());
            }
            "clear" => {
                auth::keychain_clear()?;
                println!("Đã xóa key khỏi OS keychain.");
                return Ok(());
            }
            _ => anyhow::bail!("--auth status|set <key>|clear"),
        }
    }
    let offline_mode = args.iter().any(|a| a == "--offline");
    let thread_arg: Option<String> = args
        .iter()
        .position(|a| a == "--thread")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let agent_mode = args.iter().any(|a| a == "--agent");
    let agent_send = args.iter().any(|a| a == "--agent-send");
    let agent_poll: u64 = args
        .iter()
        .position(|a| a == "--agent-poll")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(30);
    let tg_bridge = args.iter().any(|a| a == "--tg-bridge");
    let tg_map: String = args
        .iter()
        .position(|a| a == "--tg-map")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .unwrap_or_default();
    let tg_owner_raw = args
        .iter()
        .position(|a| a == "--tg-owner")
        .and_then(|i| args.get(i + 1))
        .map(String::as_str);
    let tg_owner: i64 = tg_bridge::tg_owner_from_arg(tg_owner_raw);
    let tg_quota_gb: u64 = args
        .iter()
        .position(|a| a == "--bridge-quota-gb")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(10);
    let tg_dry = args.iter().any(|a| a == "--dry-run");
    let tg_media = args.iter().any(|a| a == "--media");
    let api_port_explicit = data_dir::api_port_arg(&args);
    let api_port_env = data_dir::api_port_env();
    let api_port = api_port_explicit.or(api_port_env);
    let cli_proxy: Option<String> = args
        .iter()
        .position(|a| a == "--proxy")
        .and_then(|i| args.get(i + 1).cloned())
        .or_else(|| {
            args.iter()
                .find_map(|a| a.strip_prefix("--proxy=").map(str::to_string))
        });

    logger::init(dev_mode);
    chat::startup_trace::init_from_env();

    // Before `--logout`, so a second launch cannot delete the running GUI's session.
    let headless_api = api_port.is_some() && args.iter().any(|a| a == "--api-only");
    let launches_gui = LaunchFlags {
        gui: force_gui,
        hidden,
        tui: force_tui,
        qr: force_qr,
        logout: force_logout,
        mcp: force_mcp,
        agent: agent_mode,
        tg_bridge,
        headless_api,
        phone: args.iter().any(|a| a.starts_with("--phone")),
    }
    .launches_gui();

    let mut remote = false;
    let probe_eligible = !takeover
        && !agent_mode
        && !tg_bridge
        && !force_mcp
        && !headless_api
        && (launches_gui || force_logout);
    if probe_eligible {
        let want_show = !hidden && !force_logout && !standalone;
        let probe = ipc::probe_daemon(
            std::time::Duration::from_millis(500),
            open_thread.clone(),
            want_show,
        );
        match probe {
            ipc::ProbeResult::Absent => {}
            ipc::ProbeResult::Incompatible => {
                // Another protocol: falling back would double-poll (D2).
                eprintln!(
                    "ctdozlite: tiến trình nền đang chạy phiên bản không tương thích. \
                     Hãy nâng cấp ctdozlite hoặc khởi động lại tiến trình nền rồi thử lại."
                );
                std::process::exit(1);
            }
            ipc::ProbeResult::Available | ipc::ProbeResult::Busy => {
                let busy = matches!(probe, ipc::ProbeResult::Busy);
                if force_logout {
                    eprintln!("ctdozlite đang chạy: hãy thoát tiến trình nền trước khi đăng xuất.");
                    std::process::exit(1);
                }
                if standalone {
                    eprintln!(
                        "ctdozlite: tiến trình nền đang chạy; không thể khởi chạy độc lập \
                         với --standalone. Hãy thoát tiến trình nền trước hoặc bỏ --standalone."
                    );
                    std::process::exit(1);
                }
                if hidden {
                    return Ok(());
                }
                if daemon_role && !force_gui {
                    if busy {
                        println!("ℹ️ ctdozlite đang chạy, đã mở lại cửa sổ hiện có.");
                        return Ok(());
                    }
                    if open_thread.is_none() {
                        return Ok(());
                    }
                    // --open-thread: fall through as a viewer so it opens.
                }
                if busy {
                    if !hidden {
                        println!("ℹ️ ctdozlite đang chạy, đã mở lại cửa sổ hiện có.");
                    }
                    return Ok(());
                }
                remote = true;
            }
        }
    }

    let mut instance_guard = None;
    if (launches_gui || force_logout) && !remote {
        let here = std::path::Path::new(".");
        match single_instance::acquire(here) {
            Ok(single_instance::Acquired::Primary(guard)) => {
                if launches_gui {
                    instance_guard = Some(guard);
                }
            }
            Ok(single_instance::Acquired::AlreadyRunning) if !launches_gui => {
                // Refused: non-zero so callers know the logout did not happen.
                eprintln!("ctdozlite đang chạy: hãy thoát ứng dụng trước khi đăng xuất.");
                std::process::exit(1);
            }
            Ok(single_instance::Acquired::AlreadyRunning) => {
                // A handing-over process releases the lock as it exits: wait.
                if hidden || takeover {
                    for _ in 0..60 {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        match single_instance::acquire(here) {
                            Ok(single_instance::Acquired::Primary(guard)) => {
                                instance_guard = Some(guard);
                                break;
                            }
                            Ok(single_instance::Acquired::AlreadyRunning) => {}
                            Err(err) => {
                                logger::log_error("main::single_instance", &err.to_string());
                                break;
                            }
                        }
                    }
                }
                if instance_guard.is_none() {
                    if hidden {
                        return Ok(());
                    }
                    // Exits right away: the in-memory log would lose this.
                    match single_instance::notify_running_open(here, open_thread.as_deref()) {
                        Ok(()) => println!("ℹ️ ctdozlite đang chạy, đã mở lại cửa sổ hiện có."),
                        Err(err) => eprintln!("ctdozlite: không gọi được cửa sổ đang chạy: {err}"),
                    }
                    return Ok(());
                }
            }
            // Fail open: a broken lock file must not keep the app from starting.
            Err(err) => logger::log_error("main::single_instance", &err.to_string()),
        }
    }

    if force_logout {
        let _ = std::fs::remove_file("session.json");
        let _ = std::fs::remove_file("threads_cache.json");
        println!("✓ Đã đăng xuất và xóa phiên lưu trữ cũ (session.json, threads_cache.json).");
        if !force_gui && !force_tui && !force_qr {
            return Ok(());
        }
    }

    // MCP stdio: stdout is JSON-RPC only; human logs go to stderr.
    macro_rules! user_msg {
        ($($arg:tt)*) => {
            if force_mcp {
                eprintln!($($arg)*);
            } else {
                println!($($arg)*);
            }
        };
    }

    if dev_mode {
        user_msg!(
            "🔧 [DEV MODE ACTIVATED] – Quét log, chẩn đoán giao thức và trace chi tiết được bật."
        );
    } else {
        user_msg!("🔒 [PRODUCTION MODE] – Toàn bộ nhật ký và dev inspector được ẩn.");
    }

    let mut s = Session::new(dev_mode, dump, dump_raw)?;
    if let Some(ref p) = cli_proxy {
        if let Some(norm) = s.set_proxy(Some(p))? {
            user_msg!(
                "🌐 Đã kích hoạt Proxy cho phiên này: {}",
                session::redact_proxy_url(&norm)
            );
        }
    }

    // A remote viewer never loads the session: the daemon owns it, and
    // loading can rewrite a legacy plaintext file.
    let mut session_load_notice: Option<String> = None;
    let session_restored = if !force_logout && !remote {
        match s.load_from_file("session.json") {
            Ok(()) => {
                if let Some(li) = &s.login {
                    let name = if li.display_name.is_empty() {
                        "Zalo User"
                    } else {
                        &li.display_name
                    };
                    user_msg!(
                        "✓ Đã khôi phục phiên từ session.json: {name} (UIN: {})",
                        li.uin
                    );
                    true
                } else {
                    false
                }
            }
            Err(err) => {
                // Exists but cannot be opened (keyring, foreign machine, corrupt):
                // say so instead of silently showing a fresh login screen.
                if std::path::Path::new("session.json").exists() {
                    let msg = format!(
                        "Không mở được phiên đã lưu: {err}. Hãy đăng nhập lại (QR)."
                    );
                    eprintln!("⚠️ {msg}");
                    session_load_notice = Some(msg);
                }
                false
            }
        }
    } else {
        false
    };
    chat::startup_trace::mark(chat::startup_trace::Phase::SessionLoad);

    if agent_mode {
        let Some(tid) = thread_arg.clone() else {
            anyhow::bail!("--agent yêu cầu --thread <id>");
        };
        let db = store::db_path_for_account(s.login.as_ref().map(|l| l.uin.as_str()).unwrap_or(""));
        return run_async(agent::run_agent_loop(s, db, tid, agent_poll, agent_send));
    }

    if tg_bridge {
        let map = tg_bridge::parse_topic_map(&tg_map);
        if map.is_empty() {
            anyhow::bail!("--tg-bridge yêu cầu --tg-map \"<tg_chat>[/topic]:<zalo_tid>[,...]\"");
        }
        if !tg_bridge::bridge_owner_is_configured(tg_owner) {
            anyhow::bail!("--tg-bridge yêu cầu --tg-owner <telegram_user_id> hợp lệ (khác 0)");
        }
        let db = store::db_path_for_account(s.login.as_ref().map(|l| l.uin.as_str()).unwrap_or(""));
        return run_async(tg_bridge::run_bridge_loop_full(
            s,
            db,
            data_path,
            tg_quota_gb * 1024 * 1024 * 1024,
            map,
            tg_owner,
            tg_dry,
            tg_media,
        ));
    }
    let cli_uin = s
        .login
        .as_ref()
        .map(|l| l.uin.as_str())
        .unwrap_or("")
        .to_string();
    let cli_db = store::db_path_for_account(&cli_uin);
    if force_mcp {
        account_manager::set_active_uin(&cli_uin);
        let shared = std::sync::Arc::new(tokio::sync::Mutex::new(s));
        let mut cfg =
            api_mcp::McpConfig::from_cli_and_env(&args).map_err(|e| anyhow::anyhow!("{e}"))?;
        cfg.enable_background_sync = !api_mcp::McpConfig::background_sync_disabled(&args);
        if cfg.bound_thread.is_none() {
            cfg.bound_thread = thread_arg;
        }
        return run_async(async move {
            let enable_background_sync = cfg.enable_background_sync;
            let runtime = api_mcp::McpRuntime::new(shared, cli_db, cfg);
            let _guard = api_mcp::RuntimeShutdownGuard::new(std::sync::Arc::clone(&runtime));
            if enable_background_sync {
                runtime.start_background_workers();
            }
            api_mcp::run_mcp_stdio_server_with_runtime(runtime).await
        });
    }

    let launch_gui = force_gui
        || hidden
        || (!force_tui && !force_qr && !args.iter().any(|a| a.starts_with("--phone")));

    // #21 recovery: an expired marker is a remembered verdict, not proof. One
    // bounded probe clears it when the server still accepts the credentials
    // (for example after a refusal caused by a second client), so it neither
    // forces a QR login nor keeps the daemon from starting; a dead session
    // stays marked. `--offline` never probes.
    if launch_gui && session_restored && s.is_expired_marked() && !offline_mode {
        let _ = run_async(async {
            let status = match tokio::time::timeout(
                std::time::Duration::from_secs(6),
                s.session_status(),
            )
            .await
            {
                Ok(status) => status,
                Err(_) => session::SessionStatus::Unreachable,
            };
            if status == session::SessionStatus::Valid {
                s.clear_expired();
                s.save_to_file("session.json")?;
                if let Some(uin) = s.login.as_ref().map(|l| l.uin.clone()) {
                    let _ = account_manager::save_current_account_snapshot(&uin);
                }
                user_msg!("✓ Phiên đã lưu vẫn được máy chủ chấp nhận; đã xóa dấu hết hạn.");
            }
            Ok(())
        });
    }

    if let Some(port) = api_port {
        account_manager::set_active_uin(&cli_uin);
        if args.iter().any(|a| a == "--api-only") {
            let shared = std::sync::Arc::new(tokio::sync::Mutex::new(s));
            let mut cfg =
                api_mcp::McpConfig::from_cli_and_env(&args).map_err(|e| anyhow::anyhow!("{e}"))?;
            cfg.enable_background_sync = !api_mcp::McpConfig::background_sync_disabled(&args);
            if cfg
                .api_token
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                anyhow::bail!("Cần đặt CTDOZLITE_API_TOKEN để bật REST/MCP HTTP");
            }
            println!("🌐 REST API & MCP HTTP server đang lắng nghe tại http://127.0.0.1:{port}/api/v1/status");
            return run_async(async move {
                let enable_background_sync = cfg.enable_background_sync;
                let runtime = api_mcp::McpRuntime::new(shared, cli_db, cfg);
                let _guard = api_mcp::RuntimeShutdownGuard::new(std::sync::Arc::clone(&runtime));
                if enable_background_sync {
                    runtime.start_background_workers();
                }
                api_mcp::run_local_http_server_with_runtime(runtime, port).await
            });
        }
        if launch_gui {
            std::env::set_var("CTDOZLITE_API_PORT", port.to_string());
        }
    }

    os_notify::prewarm();

    if launch_gui {
        println!("🚀 Đang khởi chạy giao diện đồ họa ctdozlite (egui)…");
        background::apply_setting(gui::autostart_on_boot_setting());
        #[cfg(target_os = "linux")]
        os_theme::apply_cursor_env();
        // `--daemon` runs headless (no window, no GL), gated on `!force_gui`.
        // On Wayland `--hidden` needs it too: winit cannot hide a window there.
        #[cfg(target_os = "linux")]
        let _hidden_wants_daemon = hidden && background::on_wayland();
        #[cfg(not(target_os = "linux"))]
        let _hidden_wants_daemon = false;
        #[cfg(not(target_os = "macos"))]
        if (daemon_role || _hidden_wants_daemon)
            && !force_gui
            && s.login.is_some()
            && !s.is_expired_marked()
        {
            if let Some(guard) = instance_guard.take() {
                let has_api_token = api_mcp::McpConfig::from_cli_and_env(&args)
                    .ok()
                    .and_then(|cfg| cfg.api_token)
                    .is_some();
                match api_mcp::daemon_api_port(api_port_explicit, api_port_env, has_api_token) {
                    Some(port) if port > 0 => {
                        std::env::set_var("CTDOZLITE_API_PORT", port.to_string());
                    }
                    Some(_) => std::env::remove_var("CTDOZLITE_API_PORT"),
                    None => {
                        std::env::remove_var("CTDOZLITE_API_PORT");
                        eprintln!("⚠️ MCP/REST cục bộ tắt: chưa đặt CTDOZLITE_API_TOKEN");
                    }
                }
                return gui::run_daemon(s, guard);
            }
        }
        os_theme::prewarm();
        #[cfg(target_os = "windows")]
        if dev_mode {
            #[link(name = "kernel32")]
            extern "system" {
                fn AttachConsole(dw_process_id: u32) -> i32;
            }
            unsafe {
                let _ = AttachConsole(0xFFFF_FFFF); // ATTACH_PARENT_PROCESS
            }
        }
        let mut viewport = eframe::egui::ViewportBuilder::default()
            .with_app_id("ctdozlite")
            .with_decorations(false)
            .with_inner_size(background::RESTORE_WINDOW_SIZE)
            .with_min_inner_size(background::RESTORE_MIN_WINDOW_SIZE)
            .with_title("ctdozlite");
        // Restore saved bounds before mapping; the first frame clamps them. Wayland compositors may ignore restored position (best effort there; size and maximized still apply).
        if !hidden {
            if let Some(geometry) = background::persisted_window_geometry() {
                if geometry.is_sane() {
                    viewport = viewport
                        .with_inner_size([geometry.width, geometry.height])
                        .with_position([geometry.x, geometry.y]);
                }
            }
        }
        // A hidden launch starts 1x1: eframe maps the window for one frame
        // before hiding it. Without a session it stays visible for QR login,
        // and a visible remote viewer keeps the normal restore size.
        if hidden && !s.is_expired_marked() && (s.login.is_some() || remote) {
            viewport = viewport
                .with_inner_size(background::HIDDEN_WINDOW_SIZE)
                .with_min_inner_size(background::HIDDEN_WINDOW_SIZE);
        }
        if let Some(icon) = gui::load_app_icon() {
            viewport = viewport.with_icon(std::sync::Arc::new(icon));
        }
        let native_options = eframe::NativeOptions {
            viewport,
            ..Default::default()
        };

        let startup_uin = s.login.as_ref().map(|l| l.uin.as_str()).unwrap_or("");
        account_manager::set_active_uin(startup_uin);
        // The daemon owns the account snapshot; a remote viewer skips it.
        if !remote && !startup_uin.is_empty() {
            let _ = account_manager::save_current_account_snapshot(startup_uin);
        }

        let app_session = s;
        if let Some(thread_id) = open_thread {
            gui::request_open_thread(thread_id);
        }
        // Borrowed: the guard (and lock) must outlive the creator closure.
        let show_target = if remote { None } else { instance_guard.as_mut() };
        let res = eframe::run_native(
            "ctdozlite",
            native_options,
            Box::new(move |cc| {
                if let Some(guard) = show_target {
                    let ctx = cc.egui_ctx.clone();
                    single_instance::set_show_window_handler(gui::leave_background_mode);
                    guard.spawn_show_listener_with(move |thread| {
                        if let Some(thread) = thread {
                            gui::request_open_thread(thread);
                        }
                        single_instance::show_window(&ctx);
                    });
                }
                let app = gui::ZaloGuiApp::new(
                    cc,
                    app_session,
                    dev_mode,
                    Vec::new(),
                    hidden,
                    remote,
                    session_load_notice,
                );
                Ok(Box::new(app))
            }),
        )
        .map_err(|e| anyhow::anyhow!("Không thể khởi chạy GUI: {e}"));
        if let Err(ref e) = res {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = crate::logger::append_crash_log(
                std::path::Path::new("crash.log"),
                &format!("[{ts}] EFRAME_EXIT_ERR: {e}"),
            );
        }
        if res.is_ok() {
            std::process::exit(0);
        }
        return res;
    }

    run_async(async move {
    if let Some(port) = api_port {
        if !remote {
            let args_vec: Vec<String> = std::env::args().collect();
            match api_mcp::McpConfig::from_cli_and_env(&args_vec) {
                Ok(mut cfg) => {
                    cfg.allow_empty_account_db_fallback = offline_mode && cli_uin.is_empty();
                    match api_mcp::bind_local_http_listener(&cfg, port).await {
                        Ok(listener) => {
                            let bound_port =
                                listener.local_addr().map(|a| a.port()).unwrap_or(port);
                            let shared = std::sync::Arc::new(tokio::sync::Mutex::new(s.clone()));
                            println!("🌐 REST API & MCP HTTP server đang lắng nghe tại http://127.0.0.1:{bound_port}/api/v1/status");
                            tokio::spawn(async move {
                                let runtime = api_mcp::McpRuntime::new(shared, cli_db, cfg);
                                let _guard = api_mcp::RuntimeShutdownGuard::new(
                                    std::sync::Arc::clone(&runtime),
                                );
                                if let Err(e) =
                                    api_mcp::serve_http_on_listener(runtime, listener).await
                                {
                                    eprintln!("⚠️ Máy chủ HTTP dừng đột ngột: {e}");
                                }
                            });
                        }
                        Err(e) => {
                            eprintln!(
                                "⚠️ Không thể khởi động máy chủ HTTP (--api-port {port}), tiếp tục mở TUI: {e}"
                            );
                        }
                    }
                }
                Err(e) => {
                    eprintln!(
                        "⚠️ Cấu hình HTTP (--api-port {port}) không hợp lệ, bỏ qua máy chủ HTTP và tiếp tục mở TUI: {e}"
                    );
                }
            }
        }
    }
    if !offline_mode {
        if let Ok(resp) = login::get_server_info(&s).await {
        if let Some(d) = resp.get("data") {
            s.apply_server_info(d);
        }
        if dev_mode {
            println!(
                "✓ getServerInfo: chat {} • convers {}",
                s.domains.chat, s.domains.conversation
            );
        }
        }
    }

    println!("🖥️ Khởi chạy chế độ dòng lệnh TUI…");

    // Only a server verdict (`600`/`-102`) may destroy the session (#21).
    let mut session_restored = session_restored;
    let mut server_ok = false;
    if session_restored && s.is_expired_marked() {
        // Already marked expired; credentials stay until a new login.
        println!(
            "⚠️ Phiên trong session.json đã bị máy chủ từ chối ở lần chạy trước. Cần đăng nhập lại."
        );
        session_restored = false;
    } else if session_restored && !offline_mode {
        match s.session_status().await {
            session::SessionStatus::Valid => server_ok = true,
            session::SessionStatus::Expired => {
                println!(
                    "⚠️ Phiên đăng nhập đã hết hạn (máy chủ từ chối zpw_sek). Cần đăng nhập lại."
                );
                // Record the verdict only; the file is replaced after login.
                s.mark_expired();
                if let Err(e) = s.save_to_file("session.json") {
                    eprintln!("! Không ghi được dấu hết hạn vào session.json: {e}");
                }
                session_restored = false;
            }
            session::SessionStatus::Unreachable => {
                // Offline: keep the session, run on cached threads/history.
                println!(
                    "⚠️ Không kết nối được máy chủ Zalo — giữ nguyên phiên, chạy tiếp với dữ liệu cục bộ. Bấm 'r' để thử lại."
                );
            }
        }
    }

    let mut logged_in_now = false;
    if offline_mode && !session_restored {
        println!("📴 Chế độ offline: chạy với dữ liệu cục bộ, không kết nối máy chủ.");
    } else if force_qr || !session_restored {
        if force_qr {
            println!("… Đang tạo mã QR");
            let _ = qr::login_via_qr(&mut s, "vi").await?;
            logged_in_now = true;
        } else {
            let arg_val = |name: &str| -> Option<String> {
                args.iter()
                    .position(|a| a == name)
                    .and_then(|i| args.get(i + 1))
                    .cloned()
            };

            let phone = match arg_val("--phone") {
                Some(v) => v,
                None => ui::prompt("Số điện thoại: ")?,
            };
            let password = match arg_val("--pass") {
                Some(v) => v,
                None => ui::prompt_password("Mật khẩu: ")?,
            };
            let iso = match arg_val("--iso") {
                Some(v) => v,
                None => ui::prompt_default("Mã quốc gia", "VN")?,
            };

            if !phone.trim().is_empty() && !password.is_empty() {
                println!("… Đang đăng nhập mật khẩu");
                let v1 = args.iter().any(|a| a == "--v1");
                let _ = if v1 {
                    login::login_by_password_v1(&mut s, phone.trim(), &password).await?
                } else {
                    login::login_by_password(&mut s, phone.trim(), &password, iso.trim()).await?
                };
                logged_in_now = true;
            }
        }
    }

    if logged_in_now {
        // First moment the old `session.json` may be replaced (#21).
        if let Err(e) = s.save_to_file("session.json") {
            eprintln!("! Không lưu được session.json: {e}");
        }
        server_ok = true;
    }

    let mut initial_threads = chat::load_threads_cache();
    for notice in chat::take_snapshot_notices() {
        eprintln!("⚠️ {notice}");
    }
    let tui_uin = s.login.as_ref().map(|l| l.uin.as_str()).unwrap_or("");
    let tui_db = store::db_path_for_account(tui_uin);
    store::load_history_into_threads(&tui_db, &mut initial_threads, 200);
    if s.login.is_some() && server_ok && !offline_mode {
        match chat::get_friends(&s).await {
            Ok(list) => {
                for ft in list {
                    if let Some(ex) = initial_threads.iter_mut().find(|t| t.id == ft.id) {
                        if !ft.name.is_empty() {
                            ex.name = ft.name;
                        }
                        ex.is_group = ex.is_group || ft.is_group;
                    } else {
                        initial_threads.push(ft);
                    }
                }
                let mut poll_state = chat::PollState::default();
                if let Err(e) =
                    chat::poll_new_messages(&s, &mut poll_state, &mut initial_threads).await
                {
                    crate::logger::log_error("main::poll_new_messages", &e.to_string());
                    eprintln!("! Lỗi tải tin nhắn gần nhất: {e}");
                }
            }
            Err(e) => {
                crate::logger::log_error("main::get_friends", &e.to_string());
                eprintln!("! Lỗi tải danh sách bạn bè: {e}");
            }
        }
    }

    let mut tui_app = tui::TuiApp::new(&mut s, initial_threads);
    if let Some(ref want) = thread_arg {
        if tui_app.select_thread_by_id(want) {
            println!("✓ Đã mở hội thoại: {want}");
        } else {
            eprintln!("! Không tìm thấy hội thoại: {want}");
        }
    }
    tui::run_tui(tui_app).await?;

    Ok(())
    })
}

/// Conversation named by a `ctdozlite://open/<tid>` link, if `arg` is one.
///
/// On macOS this is currently registration-only: `packaging/macos/Info.plist`
/// declares the `ctdozlite` URL scheme, but no `kAEGetURL` Apple Event
/// handler is registered yet, so links opened from other apps never reach
/// this argv parser there (the in-app dispatch below is inert on macOS
/// until then). Blocked plan: register the Apple Event handler in the
/// native macOS glue and route the URL through this parser into
/// `gui::request_open_thread`; do not claim deeplink support on macOS
/// before that lands.
fn deeplink_open_thread(arg: &str) -> Option<String> {
    let rest = arg.strip_prefix("ctdozlite://")?;
    let rest = rest.strip_prefix("open/")?;
    let tid = rest.split(['?', '#']).next().unwrap_or_default();
    single_instance::open_target(tid)
}

/// Command-line modes that decide whether this launch ends in the GUI.
#[derive(Debug, Default, Clone, Copy)]
struct LaunchFlags {
    gui: bool,
    /// `--hidden`: starts in the GUI without showing a window.
    hidden: bool,
    tui: bool,
    qr: bool,
    logout: bool,
    mcp: bool,
    agent: bool,
    tg_bridge: bool,
    /// `--api-only` with a port: the headless REST server, which returns before the GUI.
    headless_api: bool,
    phone: bool,
}

impl LaunchFlags {
    /// Whether `main` reaches the GUI branch, so this launch must hold the single-instance
    /// lock. Mirrors the early returns in `main`: agent, Telegram bridge, MCP and the
    /// headless API server return first whatever `--gui` says; a bare `--logout` returns
    /// after deleting the session.
    fn launches_gui(self) -> bool {
        if self.agent || self.tg_bridge || self.mcp || self.headless_api {
            return false;
        }
        if self.logout && !self.gui && !self.tui && !self.qr {
            return false;
        }
        self.gui || self.hidden || !(self.tui || self.qr || self.phone)
    }
}
