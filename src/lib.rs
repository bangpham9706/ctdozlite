pub mod account_manager;
/// Application passcode lock config, PBKDF2-HMAC-SHA256 verification, and sleep/idle policy.
pub mod app_lock;
pub mod audio;
pub mod background_accounts;
/// Compatibility helpers for Zalo Desktop backup files.
pub mod backup;
/// Temporary local recovery of an authorized Desktop backup key.
pub mod backup_recovery;
pub mod call;
pub mod chat;
pub mod clock;
pub mod crypto;
pub mod doc_preview;
pub mod endpoints;
pub mod feed;
pub mod gui;
pub mod history_sync;
/// Location parsing, Web Mercator tile math, stitching, and cookieless tile fetching.
pub mod location;
pub mod logger;
pub mod login;
pub mod media;
pub mod message_model;
/// Exact quoted-message references in loaded conversations.
pub mod message_navigation;
pub mod param_cipher;
pub mod photo_album_layout;
/// Group poll detail, vote state and request params.
pub mod poll;
pub mod qr;
pub mod reactions;
pub mod session;
/// Machine- and OS-user-bound encrypted envelope storage for session credentials.
pub mod session_vault;
/// One GUI process per data folder: instance lock and "show window" requests.
pub mod single_instance;
/// Deferred raise/focus after tray or second-instance show (X11 YesWait + Wayland).
pub mod window_activate;
pub mod socket;
pub mod storage_manager;
pub mod store;
/// Pure Sync V2 protobuf decoder, message/conversation normalizer, and bounded decompression.
pub mod sync_proto;
/// Typed, `sync_id`-keyed Sync V2 session state machine and Idle/Active timer engine.
pub mod sync_state;
/// Pure-Rust Sync V2 cryptography matching `libzproto_wasm_bg`.
pub mod sync_v2_crypto;
pub mod group_llm;
pub mod group_stats;
pub mod group_watch;
pub mod tui;
pub mod ui;
pub mod unread;
pub mod voip_log;
pub mod zproto_host;

/// Writable storage selection and private atomic session writes.
pub mod data_dir;
/// Bounded media downloads, cache isolation, and resource admission.
pub mod media_resources;
/// High-ratio Zstd memory compression and bounded cache eviction helpers.
pub mod mem_compact;
/// Bounded release downloads and transactional installation.
pub mod updater;
/// Scheduled message queue backed by SQLite (#38, #24).
pub mod scheduler;
/// Local HTTP REST API, MCP JSON-RPC 2.0 server, and auto-reply rules (#35).
pub mod agent;
pub mod api_mcp;
pub mod auth;
pub mod llm;
/// Fire-and-forget OS desktop banners + notification sound for chat events.
/// Shared backend for chat/message/reaction banners
/// (DailyNotifier is intentionally NOT used: its payload is hardcoded generic).
pub mod os_notify;
/// OS light/dark preference for the GUI "system" theme mode (Linux via gsettings).
pub mod os_theme;
pub mod thread_script;
pub mod tg_bridge;

/// Native notification authorization without delivery.
pub mod native_notifications;
/// Direct cross-platform image layout and OS printing backend (#277).
pub mod image_print;
pub mod startup_diagnostics;

/// Clipboard DIB/PNG encoding & checked decoding across platforms.
pub mod clipboard_dib;
