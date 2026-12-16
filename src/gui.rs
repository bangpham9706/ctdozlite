//! Complete native desktop GUI powered by `eframe` and `egui`.
//!
//! Designed with the UI/UX Pro Max Minimalism & Swiss Style system:
//! - Zero-idle-CPU reactive architecture (event-driven repaint, zero per-frame Thread cloning)
//! - Custom vector icons rendered via `egui::Painter` (zero texture/SVG bloat)
//! - High-contrast Light & Dark semantic color tokens (`#0068FF` / `#2563EB` primary, `#059669` online accent)
//! - Filterable conversation sidebar (`Tất cả`, `Cá nhân`, `Nhóm`), avatar badges, and grouped chat bubbles
//! - Built-in Zalo Sticker rendering & picker (`[Nhãn dán]`)

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Duration;

use eframe::egui::{
    self, Align, Color32, CursorIcon, FontId, Id, Key, Layout, Margin, Pos2, Rect, RichText,
    Rounding, Sense, Stroke, TextureHandle, TextureOptions, Vec2,
};

use crate::chat::{ChatMessage, Thread};
use crate::logger::{self, FindingLevel, LogEntry, ScanFinding};
use crate::qr::QrLogin;
use crate::session::Session;

mod app_lock_ui;
pub(crate) mod attachments;
mod color_emoji;
mod daemon;
mod ipc_bridge;
pub(crate) mod ipc_convert;
mod ipc_client;
pub(crate) mod messages;
pub(crate) mod modals;
mod poll_card;
mod reactions_dialog;
mod stickers;
mod theme;
#[cfg(target_os = "linux")]
mod tray;
#[cfg(windows)]
mod windows_tray;
pub(crate) mod worker;
pub(crate) mod workspace;

pub use workspace::sanitize_sidebar_preview_text;
pub use messages::{
    classify_oa_banner_state, compute_oa_banner_size, compute_oa_card_width,
    compute_video_thumb_size, cover_uv_for, extract_oa_card_view, image_file_preview_size,
    media_source_size, normalize_oa_card_copy, oa_card_has_banner, parse_inline_md_runs,
    parse_inline_md_runs_for_message, photo_display_size, resolve_oa_card_header,
    resolve_oa_card_primary_url, InlineMdRun, OaBannerState,
};
use messages::*;
use poll_card::*;
use stickers::*;
use theme::*;
pub use crate::media::run_bounded_pipe_command;
pub use modals::{
    call_bottom_panel_height, clamp_progress_fraction, compute_call_incoming_columns,
    compute_call_top_bar_layout, image_viewer_fetch_exhausted, image_viewer_wheel_zoom,
    toast_has_leading_icon, IMAGE_VIEWER_WHEEL_ZOOM_STEP,
};
pub use theme::{clickable_row_with_bg, emoji_to_tex_key, load_app_icon, lucide, REACTION_LIST};
pub use worker::WorkerCmd;
#[cfg(windows)]
pub use worker::{
    flush_app_settings_with, save_app_settings_with, start_settings_writer_with,
    write_app_settings, SettingsRequest,
};
use worker::*;

fn merge_sent_message(thread: &mut Thread, message: ChatMessage) {
    crate::chat::merge_sent_message(thread, message);
}

/// Stable identity for one GIF across pages and recents: the Giphy id when
/// present, otherwise the original media URL (forwarded GIFs carry no id).
pub(crate) fn gif_identity_key(gif: &crate::chat::GifItem) -> String {
    if gif.id.trim().is_empty() {
        gif.href.clone()
    } else {
        gif.id.clone()
    }
}

/// Merge the incoming thread's mute state into an existing thread after a thread merge.
fn merge_thread_muted_state(
    existing: &mut Thread,
    settings_muted_until: Option<i64>,
    incoming_settings_fresh: bool,
    now_ts: i64,
) {
    if let Some(until) = settings_muted_until {
        existing.presentation.muted = true;
        existing.unread.muted = true;
        existing.unread.muted_until = (until > 0).then_some(until);
    } else if incoming_settings_fresh {
        existing.presentation.muted = existing.unread.is_muted_at(now_ts);
    } else if existing.unread.muted_until.is_some_and(|u| u <= now_ts) {
        existing.presentation.muted = false;
        existing.unread.muted = false;
        existing.unread.muted_until = None;
    }
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WinRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl WinRect {
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }
}

#[cfg(target_os = "windows")]
#[derive(Clone, Copy, Debug)]
struct WinResizeDrag {
    dir: egui::ResizeDirection,
    start_cursor_x: i32,
    start_cursor_y: i32,
    start_rect: WinRect,
    last_rect: WinRect,
}

/// Computes the target Win32 window rectangle during an 8-direction border drag,
/// clamping width and height to `(min_w, min_h)` without flipping opposite edges.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn compute_resized_rect(
    start: WinRect,
    dir: egui::ResizeDirection,
    dx: i32,
    dy: i32,
    min_w: i32,
    min_h: i32,
) -> WinRect {
    let min_w = min_w.max(1);
    let min_h = min_h.max(1);
    let mut r = start;

    match dir {
        egui::ResizeDirection::West
        | egui::ResizeDirection::NorthWest
        | egui::ResizeDirection::SouthWest => {
            let max_left = r.right.saturating_sub(min_w);
            r.left = start.left.saturating_add(dx).min(max_left);
        }
        egui::ResizeDirection::East
        | egui::ResizeDirection::NorthEast
        | egui::ResizeDirection::SouthEast => {
            let min_right = r.left.saturating_add(min_w);
            r.right = start.right.saturating_add(dx).max(min_right);
        }
        egui::ResizeDirection::North | egui::ResizeDirection::South => {}
    }

    match dir {
        egui::ResizeDirection::North
        | egui::ResizeDirection::NorthWest
        | egui::ResizeDirection::NorthEast => {
            let max_top = r.bottom.saturating_sub(min_h);
            r.top = start.top.saturating_add(dy).min(max_top);
        }
        egui::ResizeDirection::South
        | egui::ResizeDirection::SouthWest
        | egui::ResizeDirection::SouthEast => {
            let min_bottom = r.top.saturating_add(min_h);
            r.bottom = start.bottom.saturating_add(dy).max(min_bottom);
        }
        egui::ResizeDirection::West | egui::ResizeDirection::East => {}
    }

    r
}

#[cfg(target_os = "windows")]
mod win32_frameless {
    use super::WinRect;
    use std::sync::{Mutex, OnceLock};

    const GWL_STYLE: i32 = -16;
    const GWL_EXSTYLE: i32 = -20;
    const GWLP_WNDPROC: i32 = -4;

    const WM_STYLECHANGING: u32 = 0x007C;
    const WM_NCDESTROY: u32 = 0x0082;

    // winit keeps caption/thickframe bits on undecorated windows; Intel WGL drivers shift rendering on them.
    /// leaving an unrendered black border on the top/left edges.
    const WS_BORDER: u32 = 0x0080_0000;
    const WS_DLGFRAME: u32 = 0x0040_0000;
    const WS_CAPTION: u32 = WS_BORDER | WS_DLGFRAME;
    const WS_THICKFRAME: u32 = 0x0004_0000;
    const STRIP_STYLE_MASK: u32 = WS_CAPTION | WS_THICKFRAME;

    const WS_EX_DLGMODALFRAME: u32 = 0x0000_0001;
    const WS_EX_WINDOWEDGE: u32 = 0x0000_0100;
    const WS_EX_CLIENTEDGE: u32 = 0x0000_0200;
    const STRIP_EX_STYLE_MASK: u32 = WS_EX_DLGMODALFRAME | WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE;

    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOZORDER: u32 = 0x0004;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    const GW_OWNER: u32 = 4;
    const MONITOR_DEFAULTTONEAREST: u32 = 2;
    const SPI_GETWORKAREA: u32 = 0x0030;

    static ORIG_WNDPROCS: OnceLock<Mutex<Vec<(usize, usize)>>> = OnceLock::new();

    #[repr(C)]
    struct StyleStruct {
        style_old: u32,
        style_new: u32,
    }

    #[repr(C)]
    struct RawPoint {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: WinRect,
        rc_work: WinRect,
        dw_flags: u32,
    }

    struct EnumSearchState {
        visible_match: usize,
        any_match: usize,
    }

    struct EnumTitleState<'a> {
        target_title: &'a str,
        matched: usize,
    }

    #[link(name = "opengl32")]
    extern "system" {
        fn wglGetCurrentDC() -> usize;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentThreadId() -> u32;
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: usize,
            dw_attribute: u32,
            pv_attribute: *const u32,
            cb_attribute: u32,
        ) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn WindowFromDC(hdc: usize) -> usize;
        fn GetActiveWindow() -> usize;
        fn EnumThreadWindows(
            dw_thread_id: u32,
            lpfn: unsafe extern "system" fn(usize, isize) -> i32,
            l_param: isize,
        ) -> i32;
        fn GetWindow(hwnd: usize, u_cmd: u32) -> usize;
        fn GetWindowTextW(hwnd: usize, lp_string: *mut u16, n_max_count: i32) -> i32;
        fn IsWindow(hwnd: usize) -> i32;
        fn IsWindowVisible(hwnd: usize) -> i32;
        fn GetWindowLongW(hwnd: usize, n_index: i32) -> i32;
        fn SetWindowLongW(hwnd: usize, n_index: i32, dw_new_long: i32) -> i32;
        #[cfg(target_pointer_width = "64")]
        fn SetWindowLongPtrW(hwnd: usize, n_index: i32, dw_new_long: isize) -> isize;
        fn CallWindowProcW(
            lp_prev_wnd_func: usize,
            hwnd: usize,
            msg: u32,
            w_param: usize,
            l_param: isize,
        ) -> isize;
        fn SetWindowPos(
            hwnd: usize,
            hwnd_insert_after: usize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: u32,
        ) -> i32;
        fn GetWindowRect(hwnd: usize, lp_rect: *mut WinRect) -> i32;
        fn GetCursorPos(lp_point: *mut RawPoint) -> i32;
        fn MonitorFromWindow(hwnd: usize, dw_flags: u32) -> usize;
        fn GetMonitorInfoW(h_monitor: usize, lpmi: *mut MonitorInfo) -> i32;
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut WinRect,
            f_win_ini: u32,
        ) -> i32;
    }

    #[inline]
    fn strip_style_bits(style: u32) -> u32 {
        style & !STRIP_STYLE_MASK
    }

    #[inline]
    fn strip_ex_style_bits(ex_style: u32) -> u32 {
        ex_style & !STRIP_EX_STYLE_MASK
    }

    unsafe fn set_window_long_ptr(hwnd: usize, index: i32, new_val: isize) -> isize {
        #[cfg(target_pointer_width = "64")]
        // SAFETY: Caller passes a valid Win32 `HWND` and pointer-sized index/value on 64-bit Windows.
        unsafe {
            SetWindowLongPtrW(hwnd, index, new_val)
        }
        #[cfg(not(target_pointer_width = "64"))]
        // SAFETY: On 32-bit Windows `SetWindowLongW` accepts pointer-width values.
        unsafe {
            SetWindowLongW(hwnd, index, new_val as i32) as isize
        }
    }

    fn wndproc_map() -> &'static Mutex<Vec<(usize, usize)>> {
        ORIG_WNDPROCS.get_or_init(|| Mutex::new(Vec::new()))
    }

    fn lookup_orig_wndproc(hwnd: usize) -> usize {
        let guard = wndproc_map().lock().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .find(|&&(h, _)| h == hwnd)
            .map_or(0, |&(_, proc_ptr)| proc_ptr)
    }

    fn store_orig_wndproc(hwnd: usize, orig: usize) {
        let mut guard = wndproc_map().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.iter_mut().find(|entry| entry.0 == hwnd) {
            entry.1 = orig;
        } else {
            guard.push((hwnd, orig));
        }
    }

    fn remove_orig_wndproc(hwnd: usize) -> usize {
        let mut guard = wndproc_map().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(idx) = guard.iter().position(|&(h, _)| h == hwnd) {
            guard.swap_remove(idx).1
        } else {
            0
        }
    }

    /// Intercepts `WM_STYLECHANGING` synchronously before Win32 commits `SetWindowLongW` changes,
    /// preventing `winit` (`set_visible`, maximize/restore, DPI updates) from re-enabling borders.
    unsafe extern "system" fn frameless_subclass_wndproc(
        hwnd: usize,
        msg: u32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        if msg == WM_STYLECHANGING && l_param != 0 {
            // Win32 places `GWL_STYLE` (-16) / `GWL_EXSTYLE` (-20) in the low 32 bits of `w_param`.
            let style_kind = w_param as i32;
            // SAFETY: For `WM_STYLECHANGING` with non-null `l_param`, Win32 guarantees `l_param`
            // points to a live mutable `STYLESTRUCT` for the duration of the message.
            let style_struct = unsafe { &mut *(l_param as *mut StyleStruct) };
            if style_kind == GWL_STYLE {
                style_struct.style_new = strip_style_bits(style_struct.style_new);
            } else if style_kind == GWL_EXSTYLE {
                style_struct.style_new = strip_ex_style_bits(style_struct.style_new);
            }
        }

        let orig = if msg == WM_NCDESTROY {
            let removed = remove_orig_wndproc(hwnd);
            if removed != 0 {
                // SAFETY: Restoring original `WndProc` on `WM_NCDESTROY` detaches subclass cleanly.
                let _ = unsafe { set_window_long_ptr(hwnd, GWLP_WNDPROC, removed as isize) };
            }
            removed
        } else {
            lookup_orig_wndproc(hwnd)
        };

        if orig != 0 {
            // SAFETY: `orig` is the valid previous `WndProc` saved when this subclass was installed.
            unsafe { CallWindowProcW(orig, hwnd, msg, w_param, l_param) }
        } else {
            0
        }
    }

    unsafe extern "system" fn enum_thread_window_cb(hwnd: usize, l_param: isize) -> i32 {
        // SAFETY: `l_param` points to stack-allocated `EnumSearchState` owned by `find_window_hwnd`.
        let state = unsafe { &mut *(l_param as *mut EnumSearchState) };
        // SAFETY: Win32 passes a valid thread `HWND` into `EnumThreadWindows` callback.
        let is_top_level = unsafe { GetWindow(hwnd, GW_OWNER) } == 0;
        if !is_top_level {
            return 1;
        }
        let Some(rect) = get_window_rect(hwnd) else {
            return 1;
        };
        // Skip winit/IME helper windows and the 380x156 corner popup so only the main window matches.
        if rect.width() < 400 || rect.height() < 300 {
            return 1;
        }
        // SAFETY: `hwnd` was enumerated by Win32 and verified non-null above.
        if unsafe { IsWindowVisible(hwnd) } != 0 {
            state.visible_match = hwnd;
            return 0;
        }
        if state.any_match == 0 {
            state.any_match = hwnd;
        }
        1
    }

    unsafe extern "system" fn enum_title_window_cb(hwnd: usize, l_param: isize) -> i32 {
        // SAFETY: `l_param` points to stack-allocated `EnumTitleState` owned by caller.
        let state = unsafe { &mut *(l_param as *mut EnumTitleState<'_>) };
        let mut buf = [0u16; 128];
        // SAFETY: `hwnd` comes from `EnumThreadWindows` and `buf` is a 128-unit stack buffer.
        let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
            if title == state.target_title {
                state.matched = hwnd;
                return 0;
            }
        }
        1
    }

    fn find_thread_window_by_title(title: &str) -> usize {
        let mut state = EnumTitleState {
            target_title: title,
            matched: 0,
        };
        // SAFETY: `state` outlives the synchronous `EnumThreadWindows` call on this thread.
        unsafe {
            let tid = GetCurrentThreadId();
            let _ = EnumThreadWindows(
                tid,
                enum_title_window_cb,
                (&mut state as *mut EnumTitleState<'_>) as isize,
            );
        }
        state.matched
    }

    pub(super) fn is_valid_window(hwnd: usize) -> bool {
        if hwnd == 0 {
            return false;
        }
        // SAFETY: `IsWindow` safely validates arbitrary handle integers without dereferencing.
        unsafe { IsWindow(hwnd) != 0 }
    }

    pub(super) fn find_window_hwnd() -> usize {
        // SAFETY: `wglGetCurrentDC` and `WindowFromDC` operate on thread-local GL state.
        let dc_hwnd = unsafe {
            let hdc = wglGetCurrentDC();
            if hdc == 0 {
                0
            } else {
                WindowFromDC(hdc)
            }
        };
        if dc_hwnd != 0
            && get_window_rect(dc_hwnd).is_some_and(|r| r.width() >= 400 && r.height() >= 300)
        {
            return dc_hwnd;
        }

        // Prefer exact main window title lookup before falling back to active/size heuristics.
        let by_title = find_thread_window_by_title("ctdozlite");
        if by_title != 0 {
            return by_title;
        }

        // SAFETY: `GetActiveWindow` returns the calling thread's active window or zero.
        let active = unsafe { GetActiveWindow() };
        if active != 0 {
            // SAFETY: `active` is non-zero and owned by the calling thread.
            let is_top_level = unsafe { GetWindow(active, GW_OWNER) } == 0;
            if is_top_level
                && get_window_rect(active).is_some_and(|r| r.width() >= 400 && r.height() >= 300)
            {
                return active;
            }
        }

        let mut state = EnumSearchState {
            visible_match: 0,
            any_match: 0,
        };
        // SAFETY: `state` outlives the synchronous `EnumThreadWindows` call on this thread.
        unsafe {
            let tid = GetCurrentThreadId();
            let _ = EnumThreadWindows(
                tid,
                enum_thread_window_cb,
                (&mut state as *mut EnumSearchState) as isize,
            );
        }
        if state.visible_match != 0 {
            state.visible_match
        } else {
            state.any_match
        }
    }

    /// Strips any pre-existing caption/thickframe bits and issues `SWP_FRAMECHANGED` so Win32 and
    /// WGL immediately reset the drawable origin to `(0, 0)`.
    pub(super) fn sync_frameless_style(hwnd: usize) -> bool {
        if !is_valid_window(hwnd) {
            return false;
        }
        // SAFETY: `hwnd` was just verified by `IsWindow` on the GUI thread.
        unsafe {
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            if (style & STRIP_STYLE_MASK) == 0 && (ex_style & STRIP_EX_STYLE_MASK) == 0 {
                return false;
            }
            let new_style = strip_style_bits(style) as i32;
            let new_ex_style = strip_ex_style_bits(ex_style) as i32;
            let _ = SetWindowLongW(hwnd, GWL_STYLE, new_style);
            let _ = SetWindowLongW(hwnd, GWL_EXSTYLE, new_ex_style);
            let _ = SetWindowPos(
                hwnd,
                0,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
            true
        }
    }

    /// Attaches the `WM_STYLECHANGING` filter once per `HWND` and strips initial border bits.
    /// Returns `(newly_subclassed, style_changed)`.
    pub(super) fn install_frameless_subclass(hwnd: usize) -> (bool, bool) {
        if !is_valid_window(hwnd) {
            return (false, false);
        }
        let mut newly_subclassed = false;
        if lookup_orig_wndproc(hwnd) == 0 {
            let sub_ptr = frameless_subclass_wndproc as *const () as usize;
            // SAFETY: `hwnd` is a valid Win32 window created on this GUI thread.
            let prev =
                unsafe { set_window_long_ptr(hwnd, GWLP_WNDPROC, sub_ptr as isize) } as usize;
            if prev != 0 && prev != sub_ptr {
                store_orig_wndproc(hwnd, prev);
                newly_subclassed = true;
            }
        }
        let style_changed = sync_frameless_style(hwnd);
        (newly_subclassed, style_changed)
    }

    /// Protects secondary frameless viewports (such as the corner notification popup) identified by
    /// their exact title on the GUI thread, returning `true` when style/subclass was just applied.
    pub(super) fn sync_frameless_window_by_title(title: &str, rounded_corners: bool) -> bool {
        let matched = find_thread_window_by_title(title);
        if matched == 0 {
            return false;
        }
        let (newly_subclassed, style_changed) = install_frameless_subclass(matched);
        if rounded_corners && (newly_subclassed || style_changed) {
            /// Enable hardware-clipped rounded corners on Windows 11; Windows 10 ignores safely.
            const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
            const DWMWCP_ROUND: u32 = 2;
            let pref = DWMWCP_ROUND;
            // SAFETY: `matched` is a valid HWND and `pref` is a stack 4-byte DWORD.
            let _ = unsafe {
                DwmSetWindowAttribute(
                    matched,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    &pref,
                    std::mem::size_of::<u32>() as u32,
                )
            };
        }
        newly_subclassed || style_changed
    }

    pub(super) fn get_window_rect(hwnd: usize) -> Option<WinRect> {
        if !is_valid_window(hwnd) {
            return None;
        }
        let mut raw = WinRect::default();
        // SAFETY: `hwnd` is a valid Win32 window and `raw` is a properly aligned output struct.
        let ok = unsafe { GetWindowRect(hwnd, &mut raw) != 0 };
        ok.then_some(raw)
    }

    pub(super) fn set_window_rect(hwnd: usize, rect: WinRect, frame_changed: bool) {
        if !is_valid_window(hwnd) {
            return;
        }
        let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
        if frame_changed {
            flags |= SWP_FRAMECHANGED;
        }
        // SAFETY: `hwnd` was verified by `IsWindow` and width/height are clamped positive.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                0,
                rect.left,
                rect.top,
                rect.width().max(1),
                rect.height().max(1),
                flags,
            );
        }
    }

    pub(super) fn get_cursor_pos() -> Option<(i32, i32)> {
        let mut pt = RawPoint { x: 0, y: 0 };
        // SAFETY: `pt` is a stack-allocated Win32 `POINT` initialized to zero.
        let ok = unsafe { GetCursorPos(&mut pt) != 0 };
        ok.then_some((pt.x, pt.y))
    }

    pub(super) fn get_monitor_work_area(hwnd: usize) -> Option<WinRect> {
        if !is_valid_window(hwnd) {
            return None;
        }
        // SAFETY: `MonitorFromWindow` accepts valid `HWND` and `MonitorInfo` sets `cb_size` first.
        unsafe {
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if mon == 0 {
                return None;
            }
            let mut info = MonitorInfo {
                cb_size: std::mem::size_of::<MonitorInfo>() as u32,
                rc_monitor: WinRect::default(),
                rc_work: WinRect::default(),
                dw_flags: 0,
            };
            if GetMonitorInfoW(mon, &mut info) == 0 {
                return None;
            }
            (info.rc_work.width() > 0 && info.rc_work.height() > 0).then_some(info.rc_work)
        }
    }

    pub(super) fn active_window_work_area() -> Option<WinRect> {
        // SAFETY: `GetActiveWindow` returns the thread's active `HWND` or zero.
        let active = unsafe { GetActiveWindow() };
        if let Some(work) = get_monitor_work_area(active) {
            return Some(work);
        }
        let hwnd = find_window_hwnd();
        if let Some(work) = get_monitor_work_area(hwnd) {
            return Some(work);
        }
        let mut primary_work = WinRect::default();
        // SAFETY: `primary_work` is a stack-allocated `RECT` passed to `SPI_GETWORKAREA`.
        let ok = unsafe {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut primary_work as *mut WinRect, 0) != 0
        };
        (ok && primary_work.width() > 0 && primary_work.height() > 0).then_some(primary_work)
    }
}

/// Display name for a reaction sender inside a thread: group member name when
/// resolved, the sender id as-is when numeric/unknown, thread name otherwise.
fn resolve_reactor_name(thread: &Thread, sender_id: &str) -> String {
    if sender_id.trim().is_empty() {
        return thread.name.clone();
    }
    if let Some(member) = thread
        .presentation
        .members
        .iter()
        .find(|m| m.id == sender_id && !m.name.trim().is_empty())
    {
        return member.name.clone();
    }
    // 1-1 threads carry the peer name on the thread itself.
    if !thread.is_group && !thread.name.trim().is_empty() {
        return thread.name.clone();
    }
    sender_id.to_string()
}
/// Find the message a reaction targets: ID match first (`message_id`, then
/// `client_message_id`), timestamp only as fallback (#1745). Timestamp-first
/// could attribute a reaction to an outgoing message in an earlier thread
/// when two threads share a timestamp.
fn find_reaction_target<'a>(
    messages: &'a [ChatMessage],
    ev: &crate::reactions::ReactionEvent,
) -> Option<&'a ChatMessage> {
    if !ev.message_id.is_empty() {
        if let Some(m) = messages.iter().find(|m| m.id == ev.message_id) {
            return Some(m);
        }
    }
    if !ev.client_message_id.is_empty() {
        if let Some(m) = messages
            .iter()
            .find(|m| m.client_message_id == ev.client_message_id)
        {
            return Some(m);
        }
    }
    if ev.ts > 0 {
        return messages.iter().find(|m| m.ts == ev.ts);
    }
    None
}
/// One backup request and its cancellation state shared with the worker.
pub struct BackupOperation {
    account_id: String,
    cancelled: std::sync::atomic::AtomicBool,
}

impl BackupOperation {
    fn cancel(&self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Identifies the account and cache generation for a restored-media request.
pub struct BackupMediaScope {
    account_id: String,
    generation: u64,
    retired: std::sync::atomic::AtomicBool,
}

impl BackupMediaScope {
    fn is_current(&self) -> bool {
        !self.retired.load(std::sync::atomic::Ordering::SeqCst)
            && self.account_id == crate::account_manager::active_uin()
    }

    /// Rebuild a scope from its wire-carried account and generation.
    ///
    /// The daemon cannot receive this process's `Arc`, so the remote path
    /// carries the two identity fields; the rebuilt scope starts unretired
    /// and `is_current` still rejects it once the active account changes.
    pub(crate) fn from_wire(
        account_id: String,
        generation: u64,
    ) -> std::sync::Arc<BackupMediaScope> {
        std::sync::Arc::new(BackupMediaScope {
            account_id,
            generation,
            retired: Default::default(),
        })
    }

    /// Account id carried on the wire for this scope.
    pub(crate) fn wire_account_id(&self) -> &str {
        &self.account_id
    }

    /// Cache generation carried on the wire for this scope.
    pub(crate) fn wire_generation(&self) -> u64 {
        self.generation
    }
}

struct PendingTextureUpload {
    image: egui::ColorImage,
    backup: Option<(std::sync::Arc<BackupMediaScope>, tokio::sync::OwnedSemaphorePermit)>,
}

/// Classifies a restored image fetch for the UI's existing retry policy.
pub enum BackupImageError {
    Stale,
    Transient,
    Permanent,
}

impl BackupImageError {
    /// Stable wire code carried by `WireEvent::BackupImageFetched`.
    pub(crate) fn wire_code(&self) -> &'static str {
        match self {
            Self::Stale => "stale",
            Self::Transient => "transient",
            Self::Permanent => "permanent",
        }
    }

    /// Decode a wire code; unknown codes degrade to `Transient` so a newer daemon never strands the viewer pending.
    pub(crate) fn from_wire_code(code: &str) -> Self {
        match code {
            "stale" => Self::Stale,
            "permanent" => Self::Permanent,
            _ => Self::Transient,
        }
    }
}

pub use crate::ipc::LocalHistoryRequest;

/// Select the most recent non-hidden conversation when startup loads sidebar summaries without message bodies.
pub fn startup_selected_thread_index(threads: &[Thread], hidden: &HashSet<String>) -> Option<usize> {
    let newest = |thread: &Thread| {
        crate::clock::normalize_ts_ms(
            thread
                .messages
                .last()
                .map_or(thread.presentation.last_message_ts, |m| m.ts),
        )
    };
    threads
        .iter()
        .enumerate()
        .filter(|(_, thread)| !thread.presentation.hidden && !hidden.contains(&thread.id))
        .max_by_key(|(_, thread)| newest(thread))
        .or_else(|| threads.iter().enumerate().max_by_key(|(_, thread)| newest(thread)))
        .map(|(index, _)| index)
}

/// Vietnamese toast shown when an account operation is refused in remote
/// (IPC-attached) mode, where the daemon owns the account (fix wave).
pub(crate) const REMOTE_ACCOUNT_GATE_MSG: &str =
    "⚠️ Tiến trình nền đang quản lý tài khoản: không thể chuyển tài khoản, thêm tài khoản hay đăng xuất trong chế độ này.";

/// Generic toast for a feature the attached GUI cannot drive in remote mode.
pub(crate) const REMOTE_UNSUPPORTED_MSG: &str =
    "⚠️ Không hỗ trợ thao tác này khi đang xem qua tiến trình nền.";

/// Which thread flag a [`GuiEvent::ThreadFlagReconciled`] reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ThreadFlagKind {
    Pin,
    MarkUnread,
    Hide,
}

/// Authoritative snapshot refetched right after a thread flag mutation.
#[derive(Clone, Debug)]
pub enum ThreadFlagSnapshot {
    /// `/api/pinconvers/list` pinned conversation ids.
    Pinned(Vec<String>),
    /// `/api/conv/getUnreadMark` manual unread marks.
    ManualUnread(Vec<crate::unread::ManualUnreadMark>),
}
/// One encoded call-video access unit travelling from the media producer to
/// the call-video decoder. The payload stays encoded until a background
/// decoder turns it into the existing call texture.
#[derive(Clone)]
pub struct CallVideoAu {
    /// Stable stream/texture key (`call_local_video`, `call_remote_video[_N]`).
    pub stream_key: String,
    /// Encoded Annex-B H.264 access unit.
    pub au: Vec<u8>,
    /// True when the unit carries an IDR the decoder can start from.
    pub keyframe: bool,
    /// Monotonic per-stream unit counter; a gap means units were dropped.
    pub seq: u32,
    /// RTP timestamp shared by the unit's packets.
    pub ts: u32,
}

/// Group-call participant roster entry; the wire type lives in the IPC
/// protocol module so `ipc.rs` never depends on the GUI layer (R3).
pub use crate::ipc::CallParticipant;

/// Local state saved when a thread flag is applied optimistically.
///
/// A failed mutation restores exactly these values instead of guessing (`1`
/// unread, pinned appended at the end), and a later mutation of the same flag
/// supersedes the entry so its stale reconcile cannot clobber newer state.
#[derive(Clone, Debug)]
enum ThreadFlagPrev {
    Pin {
        pinned: bool,
        list_index: Option<usize>,
        thread_pinned: Option<bool>,
    },
    MarkUnread {
        unread: Option<usize>,
        reaction_unread: Option<usize>,
        marked_unread: Option<bool>,
    },
    Hide {
        hidden: bool,
    },
}

/// Monotonic sequence for optimistic thread-flag mutations. The pending map
/// keeps only the newest sequence per flag, so a global counter gives the same
/// per-flag ordering as a counter per flag (mirrors `op_seq`/`MUTE_SYNC_EPOCH`).
static THREAD_FLAG_OP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_thread_flag_op_seq() -> u64 {
    THREAD_FLAG_OP_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

/// Terminal failure of a copy-image-to-clipboard request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyImageError {
    /// Source dimensions exceed the official copy gate (`> 8000` on either side).
    TooLarge,
    /// Bytes, decode, encode, or the OS clipboard write were unavailable.
    Unavailable,
}

impl CopyImageError {
    /// Stable wire code carried by `WireEvent::ImageCopiedToClipboard`.
    pub(crate) fn wire_code(self) -> &'static str {
        match self {
            Self::TooLarge => "too_large",
            Self::Unavailable => "unavailable",
        }
    }

    /// Decode a wire code; unknown codes degrade to `Unavailable` so a newer daemon never strands the viewer pending.
    pub(crate) fn from_wire_code(code: &str) -> Self {
        match code {
            "too_large" => Self::TooLarge,
            _ => Self::Unavailable,
        }
    }
}

pub enum GuiEvent {
    /// Result of a Settings folder/file picker run on a background thread.
    SettingsPathPicked {
        uin: String,
        epoch: u64,
        purpose: PickPurpose,
        pick: FolderPick,
    },
    /// Terminal response for a Settings authorization action.
    NotificationAuthorization {
        request_id: u64,
        result: Result<
            crate::native_notifications::AuthorizationStatus,
            crate::native_notifications::NotificationError,
        >,
    },
    /// Result of a user-initiated backup file selection.
    BackupFileSelected {
        operation: std::sync::Arc<BackupOperation>,
        path: Option<std::path::PathBuf>,
    },
    /// Result of temporary local backup-key recovery.
    BackupKeyRecovered {
        operation: std::sync::Arc<BackupOperation>,
        result: Result<zeroize::Zeroizing<String>, String>,
    },
    /// Non-sensitive phase update from the importer.
    BackupProgress {
        operation: std::sync::Arc<BackupOperation>,
        phase: String,
    },
    /// Terminal response for the local backup import.
    BackupImportFinished {
        operation: std::sync::Arc<BackupOperation>,
        result: Result<(crate::backup::BackupImportSummary, Vec<Thread>, bool), String>,
    },
    /// Terminal response for restoring an own-format backup.
    OwnBackupImported {
        operation: std::sync::Arc<BackupOperation>,
        result: Result<(crate::backup::OwnBackupImportReport, Vec<Thread>, bool), String>,
    },
    QrReady {
        qr_login: QrLogin,
        qr_image: egui::ColorImage,
    },
    QrScanned {
        name: String,
    },
    QrFailed(String),
    LoginSuccess {
        name: String,
        uin: String,
        avatar: Option<String>,
    },
    LoginFailed(String),
    FriendsLoaded {
        account: String,
        epoch: u64,
        ids: HashSet<String>,
    },
    /// Diff-only roster refresh relayed from the daemon: membership ids that
    /// changed since the last sync. Consumed from cache only, never the network.
    RosterUpdated {
        account: String,
        epoch: u64,
        added_friends: Vec<String>,
        removed_friends: Vec<String>,
        added_groups: Vec<String>,
        removed_groups: Vec<String>,
    },
    ThreadsUpdated {
        account: String,
        epoch: u64,
        threads: Vec<Thread>,
    },
    /// Account- and epoch-scoped thread update emitted by Phone Sync V1/V2 importers.
    SyncThreadsUpdated {
        account: String,
        epoch: u64,
        threads: Vec<Thread>,
    },
    StartupThreadsLoaded {
        account: String,
        epoch: u64,
        threads: Vec<Thread>,
        /// Snapshot identity completeness (fix wave): the daemon snapshot is
        /// the remote GUI's only identity source, so it carries the full
        /// `AccountInfo` fields beside the account/epoch pair. Standalone
        /// boot fills them from the session `LoginInfo`.
        name: String,
        avatar: Option<String>,
        send2me_id: String,
        is_logged_in: bool,
        expired: bool,
    },
    LocalHistoryLoaded {
        request: LocalHistoryRequest,
        thread: Option<Thread>,
    },
    /// A batch received directly from a live message transport.
    LiveThreadsUpdated {
        account: String,
        epoch: u64,
        threads: Vec<Thread>,
    },
    /// Hydrated historical messages loaded from SQLite/cloud; merged for display without firing live triggers.
    HistoryThreadsLoaded {
        threads: Vec<Thread>,
        account_uin: String,
        epoch: u64,
        /// From a "Tải thêm" click: draw the rows it adds above the open chat's window.
        user_initiated: bool,
        /// Trim the thread below this (`history_sync::history_window_edge`); `None` keeps all.
        window_edge_ts: Option<i64>,
    },
    /// The Windows settings worker completed the queued write.
    #[cfg(windows)]
    SettingsSaveFailed,
    /// The Windows settings worker finished processing queued writes before exit.
    #[cfg(windows)]
    SettingsFlushed,
    MessageSent {
        client_message_id: String,
        thread_id: String,
        text: String,
        msg_id: String,
    },
    StickerSent {
        client_message_id: String,
        thread_id: String,
        msg_id: String,
        sticker_id: u64,
        cate_id: u64,
        sticker_type: u32,
    },
    ContactCardSent {
        client_message_id: String,
        thread_id: String,
        msg_id: String,
        contact_uid: String,
    },
    /// A GIF send was accepted; `gif` reconstructs the bubble when no
    /// optimistic pending bubble carries the media fields.
    GifSent {
        client_message_id: String,
        thread_id: String,
        msg_id: String,
        gif_id: String,
        gif: crate::chat::GifItem,
    },
    GifSearchResults {
        keyword: String,
        offset: u32,
        items: Vec<crate::chat::GifItem>,
    },
    GifTrendingLoaded {
        offset: u32,
        items: Vec<crate::chat::GifItem>,
    },
    AttachmentSent {
        thread_id: String,
        msg: ChatMessage,
    },
    /// Files resolved by a picker, paste or drop, ready to join the composer queue.
    AttachmentsPrepared(attachments::PreparedBatch),
    StickerImageReady {
        key: String,
        image: egui::ColorImage,
    },
    StickerImageFailed {
        key: String,
        permanent: bool,
    },
    /// A restored image and the permit covering its decoded pixels until the UI consumes them.
    BackupImageFetched {
        scope: std::sync::Arc<BackupMediaScope>,
        key: String,
        result: Result<(egui::ColorImage, tokio::sync::OwnedSemaphorePermit), BackupImageError>,
    },
    ZInstantCardLoaded {
        msg_id: String,
        card: crate::chat::OaRichCard,
    },
    /// Stitched map preview image is ready for GPU texture upload.
    MapImageReady {
        key: String,
        image: egui::ColorImage,
    },
    /// Map preview fetch or decode failed; UI should transition out of loading state.
    MapImageFailed {
        key: String,
        error: String,
    },
    StickerStoreLoaded(Vec<crate::chat::StickerPackInfo>),
    StickerPackItemsLoaded {
        cate_id: u64,
        name: String,
        items: Vec<crate::chat::StickerItem>,
    },
    StickerSearchResults {
        keyword: String,
        items: Vec<crate::chat::StickerItem>,
    },
    StickerSuggestKeywordsLoaded(Vec<String>),
    ComposerStickerSuggestions {
        keyword: String,
        items: Vec<crate::chat::StickerItem>,
    },
    LinkPreviewReady(crate::chat::LinkMetadata),
    MessageTranslated {
        thread_id: String,
        msg_id: String,
        /// Translated text, or why translation did not happen (already in
        /// the target language, or the translation request failed). Both
        /// arms are terminal: they clear `translate_pending`.
        result: Result<String, String>,
        /// Generation lúc request được gửi; stale completion bị bỏ qua.
        generation: u64,
    },
    /// Kết quả tìm tin trong SQLite do worker trả về. `generation` khớp lần
    /// gửi gần nhất thì mới áp; kết quả của query cũ bị bỏ.
    MessageSearchResults {
        generation: u64,
        hits: Vec<crate::ipc::SearchHit>,
    },
    GroupMembersLoaded {
        group_id: String,
        members: Vec<crate::chat::SidebarMember>,
    },
    PhoneLookupSuccess(crate::chat::PhoneLookupResult),
    PhoneLookupFailed(String),
    FriendStatusChecked {
        user_id: String,
        status: crate::chat::FriendshipStatus,
        online: Option<(bool, String)>,
        is_oa: bool,
    },
    QuoteSent {
        client_message_id: String,
        thread_id: String,
        text: String,
        msg_id: String,
        quoted: ChatMessage,
    },
    Reacted {
        thread_id: String,
        msg_id: String,
        ts: i64,
        reaction: String,
    },
    ReactionEventsReceived(Vec<crate::reactions::ReactionEvent>),
    MessageDeleted {
        thread_id: String,
        msg_id: String,
        ts: i64,
    },
    MessageRecalled {
        thread_id: String,
        msg_id: String,
        ts: i64,
    },
    /// Sửa tin xong (WaveA3): tin cũ đã recall + tin mới đã gửi.
    /// GUI: thay text cũ = text mới, gắn `edited`, lưu bản cũ vào SQLite.
    MessageEdited {
        thread_id: String,
        old_msg_id: String,
        old_text: String,
        new_text: String,
        new_msg_id: String,
        new_ts: i64,
    },
    /// Tin nhắn tự xoá đã hết hạn (worker sweep 2s) — apply text biến mất vào GUI.
    VanishExpired {
        thread_id: String,
        expired_ids: Vec<String>,
    },
    /// Worker đã persist vanish xong — apply `VanishSetting` vào thread RAM.
    VanishSettingChanged {
        thread_id: String,
        duration_sec: i64,
        started_at_sec: i64,
    },
    ForwardFinished {
        target_name: String,
        error: Option<String>,
        /// Messages the server accepted in this target's batch.
        sent: usize,
        /// Messages the batch tried to send to this target.
        total: usize,
    },
    /// Result of one in-chat search round (worker → workspace).
    ThreadSearchResults {
        thread_id: String,
        query: String,
        request_id: u64,
        match_ids: Vec<String>,
        truncated: bool,
        error: Option<String>,
    },
    /// Attachment upload progress pushed by the connection owner; the GUI
    /// applies it to the composer registry (not a new protocol event).
    UploadProgress {
        progress: crate::gui::attachments::UploadBatchProgress,
    },
    ScreenshotCaptured {
        path: std::path::PathBuf,
        width: u32,
        height: u32,
        image: egui::ColorImage,
    },
    TypingEventsReceived(Vec<crate::chat::TypingEvent>),
    SeenEventsReceived(Vec<crate::chat::SeenEvent>),
    SendFailed {
        thread_id: String,
        text: String,
        error: String,
        /// Stored outbox cli id of the failed attempt, for live sends and for
        /// sends recovered at startup; `None` only when no row was stored.
        client_message_id: Option<String>,
    },
    SessionExpired(String),
    /// The server could not be reached: the session is intact, show it and retry (#21).
    SessionUnreachable(String),
    /// `zalo_history.db` + `threads_cache.json` were removed on request (#21).
    LocalDataWiped,
    CallStateChanged(String),
    IncomingCall {
        call_id: i64,
        caller_id: String,
        caller_name: String,
        is_video: bool,
        is_group: bool,
        /// Whether the peer offered screen sharing (`showShareScreenBtn`).
        show_share_screen_btn: bool,
    },
    /// Screen-share state changed in the active call (local or peer).
    CallScreenShareChanged {
        sharing: bool,
        self_sharing: bool,
        sharer_uid: String,
        sharer_name: String,
        show_share_screen_btn: bool,
        cam_enabled: bool,
    },
    CallRejected {
        code: i64,
        reason: String,
    },
    /// Encoded call-video unit: decoded off the UI thread in remote mode.
    CallVideoAu(CallVideoAu),
    /// Live group-call roster with per-participant media flags, keyed by uid.
    CallParticipants(Vec<CallParticipant>),
    StatusUpdate(String),
    /// Visible toast notice; rendered via the toast overlay (`show_toast`).
    Toast(String),
    RefreshFinished {
        threads: usize,
        messages: usize,
        errors: Vec<String>,
        manual: bool,
    },
    ScheduledListUpdated,
    SyncFinished {
        added: usize,
        errors: Vec<String>,
        cancelled: bool,
    },
    UpdateCheckFinished {
        result: Result<UpdateCheckResult, String>,
        silent: bool,
    },
    UpdateDownloadStatus {
        downloading: bool,
        message: String,
    },
    UpdateDownloadProgress {
        downloaded: u64,
        total: u64,
    },
    UpdateAppliedAndRestarting(String),
    SocialProfileLoaded(Result<crate::feed::SocialUserProfile, String>),
    SocialAvatarsLoaded(Result<Vec<crate::feed::FeedMedia>, String>),
    SocialTimelineLoaded(
        Result<
            (
                Vec<crate::feed::SocialUserProfile>,
                Vec<crate::feed::FeedItem>,
            ),
            String,
        >,
    ),
    MuteSnapshotSynced {
        account: String,
        epoch: u64,
        mute_map: HashMap<String, i64>,
    },
    PinnedSnapshotSynced {
        account: String,
        epoch: u64,
        pinned_ids: Vec<String>,
    },
    /// Outcome of a pin/mark-unread/hide mutation plus the snapshot refetched
    /// afterwards, so the GUI rolls back an optimistic update on failure and
    /// reconciles to server truth instead of keeping the guess.
    ThreadFlagReconciled {
        account: String,
        epoch: u64,
        kind: ThreadFlagKind,
        thread_id: String,
        desired: bool,
        ok: bool,
        error: Option<String>,
        snapshot: Option<ThreadFlagSnapshot>,
        /// Sequence assigned when the mutation was dispatched; a reconcile for
        /// an older sequence is ignored so concurrent toggles cannot reorder.
        op_seq: u64,
    },
    /// A flag mutation was dropped locally (remote mode has no wire mapping):
    /// roll the optimistic pin/hide/unread state back without a server round.
    ThreadFlagDropped {
        kind: ThreadFlagKind,
        thread_id: String,
        desired: bool,
        op_seq: u64,
        message: String,
    },
    /// One page of stored media rows from the worker; `request_id` routes it
    /// back to the media drawer state that asked for it.
    MediaPageLoaded {
        request_id: u64,
        rows: Vec<crate::store::StoredMessage>,
        has_more: bool,
        error: Option<String>,
    },
    MuteEventsReceived {
        account: String,
        epoch: u64,
        events: Vec<crate::chat::MuteControlEvent>,
    },
    /// Server-synced `archived_chat_status` setting for the active account.
    ArchivedChatStatusSynced {
        uin: String,
        activation_gen: u64,
        enabled: bool,
    },
    /// Completion event for toggling `split_priority_inbox` (`archivedChatStatus`).
    ArchivedChatStatusUpdated {
        uin: String,
        activation_gen: u64,
        enabled: bool,
        previous: bool,
        op_seq: u64,
        error: Option<String>,
    },
    /// Server-synced archived conversation list snapshot (`/api/archivedchat/list`).
    ArchivedChatListSynced {
        uin: String,
        activation_gen: u64,
        items: Option<Vec<crate::chat::ArchivedChatItem>>,
        version: i64,
    },
    /// Completion event for moving a conversation between "Ưu tiên" and "Khác".
    ArchivedThreadUpdated {
        uin: String,
        activation_gen: u64,
        thread_id: String,
        is_group: bool,
        archived: bool,
        previous_archived: bool,
        op_seq: u64,
        version: i64,
        synced_snapshot: Option<(Vec<crate::chat::ArchivedChatItem>, i64)>,
        error: Option<String>,
    },
    PhoneSyncProgress {
        uin: String,
        progress: f32,
        status: String,
    },
    PhoneSyncFinished {
        uin: String,
        threads: Vec<Thread>,
        protocol: crate::history_sync::PhoneSyncProtocol,
        added: usize,
        phone_added: usize,
        cloud_added: usize,
        active_threads: usize,
        conversations_discovered: usize,
        cancelled: bool,
        failure_reason: Option<crate::sync_state::SyncFailureReason>,
        error: Option<String>,
        /// Why the phone (Sync V2) step could not start, captured by the worker for this run.
        phone_error: Option<String>,
        warnings: Vec<String>,
    },
    /// Result of pinning/unpinning a single chat message through the group-board API.
    MessagePinResult {
        thread_id: String,
        msg_id: String,
        pin: bool,
        topic_id: String,
        error: Option<String>,
    },
    /// Detail of one group poll, or why it could not be read.
    PollDetailLoaded {
        poll_id: String,
        result: Result<crate::poll::PollDetail, String>,
    },
    /// Outcome of `WorkerCmd::VotePoll`: the reply's options, or the error.
    PollVoted {
        poll_id: String,
        result: Result<Vec<crate::poll::PollOption>, String>,
    },
    /// Outcome of `WorkerCmd::CreatePoll`: the created poll's detail, or the error.
    PollCreated {
        thread_id: String,
        result: Result<crate::poll::PollDetail, String>,
    },
    /// Outcome of `WorkerCmd::SharePoll`.
    PollShared {
        poll_id: String,
        result: Result<(), String>,
    },
    /// Outcome of `WorkerCmd::LockPoll`, before the detail re-read.
    PollLocked {
        poll_id: String,
        result: Result<(), String>,
    },
    /// Outcome of `WorkerCmd::AddPollOption`, before the detail re-read.
    PollOptionAdded {
        poll_id: String,
        result: Result<(), String>,
    },
    /// Server-side pinned board items for one conversation.
    BoardPinsUpdated {
        thread_id: String,
        topics: Vec<crate::chat::BoardTopic>,
        error: Option<String>,
    },
    ProxyUpdated(Result<Option<String>, String>),
    FileDownloaded(Result<(String, String), String>),
    /// Answer to `WorkerCmd::SaveMedia`; `result` is `(file_name, full_path)`.
    MediaSaved {
        url: String,
        result: Result<(String, String), String>,
    },
    /// Throttled byte counter for one download-manager transfer; `id` is stable per row and
    /// `percent` is present only when the total size is known.
    DownloadProgress {
        id: u64,
        name: String,
        downloaded: u64,
        total: Option<u64>,
        percent: Option<u8>,
    },
    /// Terminal event for one download-manager transfer.
    DownloadFinished {
        id: u64,
        outcome: DownloadOutcome,
    },
    /// Decoded preview texture + original image payload + OS printer list for print dialog.
    PrintImageReady {
        request_id: u64,
        printers: Vec<crate::image_print::PrinterInfo>,
        image_bytes: std::sync::Arc<Vec<u8>>,
        image_dims: (u32, u32),
        preview: egui::ColorImage,
    },
    /// Failed to fetch/decode image for printing; still surfaces detected OS printers.
    PrintImageFailed {
        request_id: u64,
        printers: Vec<crate::image_print::PrinterInfo>,
        error: String,
    },
    /// Completion of `WorkerCmd::ExecuteImagePrint`.
    ImagePrintFinished {
        request_id: u64,
        result: Result<String, String>,
    },
    /// Completion of `WorkerCmd::ExportPrintPagePng`; `result` is `(file_name, full_path)`.
    PrintPageExported {
        request_id: u64,
        result: Result<(String, String), String>,
    },
    /// Decoded full-resolution source pixels for the photo editor.
    PhotoEditorSourceReady {
        request_id: u64,
        image: image::RgbaImage,
    },
    /// Source load or decode failed for the photo editor; `error` is Vietnamese.
    PhotoEditorSourceFailed {
        request_id: u64,
        error: String,
    },
    /// Worker finished downloading and extracting the document preview (session-only).
    DocPreviewReady {
        msg_id: String,
        /// Extracted text; empty on a page update.
        text: String,
        thumb: Option<egui::ColorImage>,
        /// Total visual pages rendered for this document (bounded by `MAX_PREVIEW_PAGES`).
        total_pages: usize,
        /// Page indices whose PNG decode failed on the worker (wire field `failed_pages`).
        failed_pages: Vec<u32>,
        /// Visual pages decoded off the UI thread as `(index, RGBA image, source PNG)`.
        pages: Vec<(usize, egui::ColorImage, std::sync::Arc<Vec<u8>>)>,
    },
    /// Worker báo lỗi xem trước tài liệu (quá lớn / định dạng cũ / lỗi mạng).
    DocPreviewFailed {
        msg_id: String,
        err: String,
    },
    /// Worker read an image from the clipboard off the UI thread.
    ///
    /// `path` is `None` when the clipboard holds no image; `width`/`height`
    /// are the original pixel dimensions when an image was found.
    ClipboardImageReady {
        path: Option<std::path::PathBuf>,
        width: u32,
        height: u32,
    },
    /// Worker finished one copy-image-to-clipboard request off the UI thread.
    ImageCopiedToClipboard {
        request_id: u64,
        result: Result<(), CopyImageError>,
    },
    /// Worker finished one `LoadThreadMediaPage` request for the thread-info drawer.
    ThreadMediaPageLoaded {
        request_seq: u64,
        thread_id: String,
        category: crate::store::ThreadMediaCategory,
        page: Result<crate::store::ThreadMediaPage, String>,
    },
    LoggedOut,
    HistoryReachedStart {
        thread_id: String,
        account_uin: String,
    },
    /// Worker finished a `LoadGroupHistory` request; `completed` is false on retryable error/drop.
    HistoryLoadFinished {
        thread_id: String,
        account_uin: String,
        completed: bool,
    },
    /// Account-scoped status bar update emitted by history loading tasks.
    HistoryStatusUpdate {
        text: String,
        account_uin: String,
    },
    /// An account that is signed in but not shown received new messages.
    BackgroundAccountActivity(crate::background_accounts::BackgroundActivity),
    AccountSwitched {
        uin: String,
        epoch: u64,
        name: String,
        avatar: Option<String>,
        send2me_id: String,
        threads: Vec<Thread>,
    },
    AccountSwitchFailed(String),
    /// Worker thread đã nạp xong note + watch của 1 nhóm (DB off UI thread).
    /// `note: None` = DB lỗi → disable editor, hiện retry.
    GroupNoteLoaded {
        thread_id: String,
        uin: String,
        note: Option<String>,
        watch: Vec<String>,
        error: Option<String>,
    },
    /// Kết quả auto-save note (debounce) từ worker thread.
    GroupNoteSaved {
        thread_id: String,
        saved_at_label: String,
        error: Option<String>,
    },
    /// Worker thread đã tính xong stats nhóm (DB + RAM snapshot).
    GroupStatsReady {
        thread_id: String,
        uin: String,
        stats: crate::group_stats::GroupStats,
    },
    /// 1..n reminder tới giờ (worker tick claim) → toast + click nhảy tới tin (WaveA1).
    /// `ReminderItem` carries no account id, so the viewer can only attribute a frame
    /// by activation generation: it drops one whose `active_account_epoch` no longer
    /// matches the current account epoch.
    ReminderDue(Vec<crate::store::ReminderItem>),
    /// Danh sách reminder thay đổi (thêm/xoá) → refresh modal (WaveA1).

    ReminderListUpdated,
    /// Background draft read finished for one thread (restore on thread open).
    DraftRestored {
        account: String,
        thread_id: String,
        text: String,
        reply_ref: String,
    },
    /// Saved-items reload finished off the UI thread; `account` must match
    /// the active UIN or the payload is dropped as stale.
    SavedItemsLoaded {
        account: String,
        items: Vec<crate::store::SavedItem>,
    },
    /// Draft-thread and reminder caches reloaded off the UI thread.
    DraftReminderCacheLoaded {
        account: String,
        draft_threads: Vec<String>,
        reminders: Vec<crate::store::ReminderItem>,
        /// `(thread_id, text, reply_ref)` for every thread with a stored draft.
        drafts: Vec<(String, String, String)>,
    },
    /// Group-workspace LLM privacy flag loaded off the UI thread.
    GroupPrivacyLoaded {
        thread_id: String,
        uin: String,
        allowed: bool,
    },
    /// Group-workspace LLM privacy flag write finished off the UI thread.
    GroupPrivacySaved {
        thread_id: String,
        uin: String,
        allowed: bool,
        ok: bool,
        error: Option<String>,
    },
    /// Group watch keyword list changed off the UI thread.
    GroupWatchUpdated {
        uin: String,
        thread_id: String,
        keywords: Vec<String>,
        ok: bool,
        added_kw: Option<String>,
    },
    /// Reminder save finished off the UI thread.
    ReminderSaved {
        account: String,
        thread_id: String,
        msg_id: String,
        due_at: i64,
        now_sec: i64,
        error: Option<String>,
    },
    /// Star toggle persisted by the worker (standalone or daemon); the GUI
    /// rolls its optimistic flag back when `error` is set.
    MessageStarred {
        uin: String,
        epoch: u64,
        thread_id: String,
        msg_id: String,
        starred: bool,
        error: Option<String>,
    },
    /// Script per-thread chạy xong → toast output (worker tick / on_message / chạy thử).
    /// Toast from a background task. An empty `thread_id` marks a task-level
    /// completion (saved-account deletion): its files are gone by then, so the
    /// handler refreshes the cached saved-credentials flag too.
    ScriptToast { thread_id: String, message: String },
    /// Kết quả rời nhóm gửi từ worker thread
    GroupLeft {
        uin: String,
        activation_gen: u64,
        group_id: String,
        success: bool,
        error: Option<String>,
    },
    /// Terminal result of `WorkerCmd::DeleteThread`: in remote mode the viewer
    /// removes the thread only on success, and toasts `error` otherwise.
    ThreadDeleted {
        thread_id: String,
        is_group: bool,
        error: Option<String>,
    },
    /// Log script của thread đang mở thay đổi → drawer Scripts refresh.
    ScriptLogsUpdated { thread_id: String },
    /// Kết quả tóm tắt nhóm chạy off-UI-thread (`INV-3`).
    GroupSummaryReady { message: String },
    /// Danh sách script của thread đã nạp từ SQLite off-UI-thread (`INV-3`).
    ThreadScriptsLoaded {
        thread_id: String,
        scripts: Vec<crate::thread_script::ThreadScript>,
        logs: Vec<crate::thread_script::ScriptLog>,
    },
    /// Kết quả lưu / xoá / bật-tắt script trong SQLite off-UI-thread (`INV-3`).
    ThreadScriptSaved {
        thread_id: String,
        close_editor: bool,
        ok: bool,
        toast: Option<String>,
        logs: Option<Vec<crate::thread_script::ScriptLog>>,
    },
    /// Kết quả chạy thử script Rhai off-UI-thread (`INV-3`).
    ThreadScriptRunResult {
        thread_id: String,
        output: String,
        outbox: Vec<crate::thread_script::OutboxMsg>,
        toasts: Vec<String>,
        is_group: bool,
        logs: Vec<crate::thread_script::ScriptLog>,
    },
    /// Worker detected an OS sleep/hibernate wall-clock jump exceeding the threshold.
    SystemWakeDetected { jump_secs: i64 },
    /// The remote viewer attached to a daemon again. Anything still pinned in
    /// `loading_stickers` was requested on the lost connection, whose answers
    /// died with it, so the GUI releases those keys for a retry.
    DaemonReconnected,
    /// Periodic 5-second watchdog heartbeat emitted only when idle auto-lock is active.
    LockWatchdogTick,
    /// Worker completed credential wipe and session teardown after forgot-passcode sign-out.
    ForgotLockSignedOut,
}

/// Where a star toggle write is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StarDispatch {
    /// Send `WorkerCmd::SetMessageStarred` to the session worker or daemon.
    Worker,
    /// No worker channel in standalone mode: write on a spawned local thread.
    LocalFallback,
    /// Remote mode without a worker channel: refuse before any local write.
    Reject,
}

/// Decide the star-toggle route from the mode flags alone.
pub(crate) fn star_dispatch(remote: bool, worker_available: bool) -> StarDispatch {
    if worker_available {
        StarDispatch::Worker
    } else if remote {
        StarDispatch::Reject
    } else {
        StarDispatch::LocalFallback
    }
}

/// Roll an optimistic star flag back after a failed worker write.
///
/// A newer toggle that already moved the flag away from `starred` wins, so
/// a late failure for an older toggle never clobbers it. Returns `true`
/// when the flag was rolled back.
pub(crate) fn reconcile_star_flag(
    threads: &mut [Thread],
    thread_id: &str,
    msg_id: &str,
    starred: bool,
    failed: bool,
) -> bool {
    if !failed {
        return false;
    }
    let Some(thread) = threads.iter_mut().find(|t| t.id == thread_id) else {
        return false;
    };
    let Some(message) = thread.messages.iter_mut().find(|m| m.id == msg_id) else {
        return false;
    };
    if message.is_starred == starred {
        message.is_starred = !starred;
        true
    } else {
        false
    }
}

/// Route one star toggle to the worker that owns the account store.
///
/// Standalone and remote both go through `WORKER_TX` (the session worker or
/// the daemon IPC bridge), so the daemon learns the flag instead of a
/// GUI-process-only SQLite write. The spawned local fallback only runs
/// standalone when no worker is installed yet. A free function (not a
/// method) so callers holding a mutable message borrow can still dispatch.
///
/// # Errors
/// Returns the user-facing message when remote mode has no worker channel,
/// so the caller rolls its optimistic flag back before any local write.
pub(crate) fn dispatch_message_starred(
    remote: bool,
    uin: &str,
    epoch: u64,
    event_tx: &Sender<GuiEvent>,
    thread_id: &str,
    msg_id: &str,
    starred: bool,
) -> Result<(), String> {
    match star_dispatch(remote, WORKER_TX.get().is_some()) {
        StarDispatch::Worker => {
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::SetMessageStarred {
                    uin: uin.to_string(),
                    epoch,
                    thread_id: thread_id.to_string(),
                    msg_id: msg_id.to_string(),
                    starred,
                });
            }
            Ok(())
        }
        StarDispatch::LocalFallback => {
            let uin = uin.to_string();
            let tx = event_tx.clone();
            let tid = thread_id.to_string();
            let mid = msg_id.to_string();
            std::thread::spawn(move || {
                let error = match crate::store::MessageStore::open(
                    &crate::store::db_path_for_account(&uin),
                ) {
                    Ok(mut st) => st
                        .set_message_starred(
                            &mid,
                            &tid,
                            starred,
                            crate::login::unix_now() as i64,
                        )
                        .err()
                        .map(|e| e.to_string()),
                    Err(e) => Some(e.to_string()),
                };
                let _ = tx.send(GuiEvent::MessageStarred {
                    uin,
                    epoch,
                    thread_id: tid,
                    msg_id: mid,
                    starred,
                    error,
                });
            });
            Ok(())
        }
        StarDispatch::Reject => Err("Chế độ từ xa chưa hỗ trợ lưu tin nhắn".to_string()),
    }
}

/// Terminal state of one download-manager transfer, mirrored to every coalesced row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadOutcome {
    /// Saved to disk: the final file name and its full path.
    Saved { file_name: String, path: String },
    /// The user cancelled it; its partial file was removed.
    Cancelled,
    /// The transfer failed; `error` is a user-facing Vietnamese message.
    Failed(String),
}

/// Where one downloads-panel row stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DownloadRowState {
    Active,
    Saved { path: String },
    Failed { error: String },
    Cancelled,
}

/// One row of the downloads panel, fed by [`GuiEvent::DownloadProgress`] and
/// [`GuiEvent::DownloadFinished`].
#[derive(Clone, Debug)]
pub struct DownloadRow {
    pub id: u64,
    pub name: String,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub percent: Option<u8>,
    pub state: DownloadRowState,
    pub updated_at: std::time::Instant,
}

impl DownloadRow {
    /// True while the transfer behind this row still runs.
    pub fn is_active(&self) -> bool {
        self.state == DownloadRowState::Active
    }

    /// Fraction 0..=1 for a progress bar; `None` when the total size is unknown.
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total.filter(|t| *t > 0)?;
        Some((self.downloaded as f32 / total as f32).clamp(0.0, 1.0))
    }
}

/// Returns `(has_error, has_warning)` from the latest completed phone sync report.
pub fn sync_report_has_issue(report: Option<&crate::history_sync::PhoneSyncReport>) -> (bool, bool) {
    match report {
        Some(rep) if rep.failure_reason.is_some() || rep.error.is_some() => (true, false),
        Some(rep) if !rep.warnings.is_empty() => (false, true),
        _ => (false, false),
    }
}

/// Builds a concise, live hover tooltip for the sidebar Sync Center button.
pub fn sync_sidebar_tooltip(
    phone_busy: bool,
    history_busy: bool,
    phone_progress: f32,
    phone_status: &str,
    snapshot: Option<&crate::sync_state::SyncProgressSnapshot>,
    report: Option<&crate::history_sync::PhoneSyncReport>,
) -> String {
    if phone_busy {
        let safe_prog = clamp_progress_fraction(phone_progress);
        let pct = (safe_prog * 100.0).round() as u32;
        if let Some(snap) = snapshot {
            let batches = match snap.total_batches {
                Some(total) if total > 0 => format!("Gói {}/{}", snap.received_batches, total),
                _ if snap.received_batches > 0 => format!("{} gói", snap.received_batches),
                _ => "Đang chờ gói".to_string(),
            };
            let state = match &snap.step {
                crate::sync_state::SyncSessionStep::WaitingConfirm => {
                    "Đang chờ xác nhận trên điện thoại"
                }
                crate::sync_state::SyncSessionStep::Preparing => {
                    "Điện thoại đang chuẩn bị dữ liệu"
                }
                crate::sync_state::SyncSessionStep::ReceivingBackup => "Đang nhận dữ liệu",
                crate::sync_state::SyncSessionStep::Fulfilled => "Đang lưu vào cơ sở dữ liệu",
                crate::sync_state::SyncSessionStep::FallbackV1 => "Đang dùng Sync V1 dự phòng",
                _ => "Đang đồng bộ từ điện thoại",
            };
            if snap.imported_messages > 0 {
                return format!(
                    "Trung tâm đồng bộ · {pct}% · {state} ({batches} · +{} tin)",
                    snap.imported_messages
                );
            }
            return format!("Trung tâm đồng bộ · {pct}% · {state} ({batches})");
        }
        if !phone_status.trim().is_empty() {
            return format!("Trung tâm đồng bộ · {pct}% · {}", phone_status.trim());
        }
        return format!("Trung tâm đồng bộ · Đang đồng bộ điện thoại ({pct}%)");
    }
    if history_busy {
        return "Trung tâm đồng bộ · Đang đồng bộ lịch sử Nhóm & Cloud…".to_string();
    }
    let (has_err, has_warn) = sync_report_has_issue(report);
    if !phone_status.trim().is_empty() {
        let prefix = if has_err {
            "Đồng bộ gần nhất gặp lỗi"
        } else if has_warn {
            "Đồng bộ gần nhất có cảnh báo"
        } else {
            "Trung tâm đồng bộ"
        };
        return format!("{prefix} · {} (Bấm để mở)", phone_status.trim());
    }
    "Trung tâm đồng bộ (Điện thoại, Nhóm & Cloud)".to_string()
}

/// Maps a typed [`crate::sync_state::SyncFailureReason`] to a concise Vietnamese diagnostic string.
pub fn sync_failure_reason_label(reason: &crate::sync_state::SyncFailureReason) -> String {
    use crate::sync_state::SyncFailureReason;
    match reason {
        SyncFailureReason::ConnectTimeout => {
            "Hết thời gian chờ điện thoại kết nối và xác nhận yêu cầu đồng bộ.".to_string()
        }
        SyncFailureReason::BatchTimeout => {
            "Hết thời gian chờ điện thoại gửi gói dữ liệu đồng bộ.".to_string()
        }
        SyncFailureReason::WakeupTimeout => {
            "Hết thời gian chờ điện thoại thức dậy và tiếp tục đồng bộ.".to_string()
        }
        SyncFailureReason::SessionRecordTimeout => {
            "Hết thời gian chờ khóa phiên giải mã từ điện thoại.".to_string()
        }
        SyncFailureReason::UserRejected => {
            "Điện thoại đã từ chối yêu cầu đồng bộ.".to_string()
        }
        SyncFailureReason::UserCancelled => {
            "Người dùng đã hủy yêu cầu đồng bộ.".to_string()
        }
        SyncFailureReason::MobileBusy => {
            "Điện thoại đang bận đồng bộ hoặc khôi phục dữ liệu.".to_string()
        }
        SyncFailureReason::MobileLowStorage => {
            "Điện thoại không đủ dung lượng trống để chuẩn bị dữ liệu đồng bộ.".to_string()
        }
        SyncFailureReason::MobileLogout => {
            "Zalo trên điện thoại đã đăng xuất.".to_string()
        }
        SyncFailureReason::SocketClosed => {
            "Kết nối WebSocket bị ngắt trong quá trình đồng bộ.".to_string()
        }
        SyncFailureReason::ProtocolError(code) => {
            format!("Lỗi giao thức đồng bộ từ máy chủ Zalo (mã {code}).")
        }
        SyncFailureReason::CryptoError => {
            "Lỗi giải mã hoặc xác thực gói dữ liệu đồng bộ.".to_string()
        }
    }
}

/// Formats an accurate Vietnamese completion summary for a finished phone sync run.
pub fn phone_sync_completion_message(
    report: &crate::history_sync::PhoneSyncReport,
    cancelled: bool,
    phone_error: Option<&str>,
) -> String {
    use crate::history_sync::PhoneSyncProtocol;
    use crate::sync_state::SyncFailureReason;

    let discover_note = if report.conversations_discovered > 0 {
        format!(", phát hiện {} hội thoại", report.conversations_discovered)
    } else {
        String::new()
    };
    let warning_note = report
        .warnings
        .first()
        .map(|first| {
            format!(
                " · {} cảnh báo (vd. {})",
                report.warnings.len(),
                crate::history_sync::sanitize_sync_warning(first)
            )
        })
        .unwrap_or_default();

    if cancelled || matches!(report.failure_reason, Some(SyncFailureReason::UserCancelled)) {
        if report.phone_added > 0 || report.cloud_added > 0 || report.added > 0 {
            let mut parts = Vec::new();
            if report.phone_added > 0 {
                parts.push(format!("{} tin từ điện thoại", report.phone_added));
            }
            if report.cloud_added > 0 {
                parts.push(format!("{} tin từ Cloud/Nhóm", report.cloud_added));
            }
            if parts.is_empty() {
                parts.push(format!("{} tin mới", report.added));
            }
            return format!(
                "Đã dừng đồng bộ (đã lưu {}; {} hội thoại{discover_note}).{warning_note}",
                parts.join(" và "),
                report.active_threads
            );
        }
        return "Đã hủy đồng bộ tin nhắn từ điện thoại.".to_string();
    }

    if let Some(reason) = report.failure_reason.as_ref() {
        let reason_text = sync_failure_reason_label(reason);
        if report.phone_added > 0 || report.cloud_added > 0 || report.added > 0 {
            let mut parts = Vec::new();
            if report.phone_added > 0 {
                parts.push(format!("{} tin từ điện thoại", report.phone_added));
            }
            if report.cloud_added > 0 {
                parts.push(format!("{} tin từ Cloud/Nhóm", report.cloud_added));
            }
            if parts.is_empty() {
                parts.push(format!("{} tin mới", report.added));
            }
            return format!(
                "⚠️ Đồng bộ chưa hoàn tất ({reason_text}) Đã lưu {} ({} hội thoại{discover_note}).{warning_note}",
                parts.join(" và "),
                report.active_threads
            );
        }
        return format!("⚠️ Đồng bộ điện thoại không thành công: {reason_text}{warning_note}");
    }

    match report.protocol {
        PhoneSyncProtocol::V2 | PhoneSyncProtocol::V1 => {
            let proto_label = match report.protocol {
                PhoneSyncProtocol::V2 => "Sync V2",
                PhoneSyncProtocol::V1 => "Sync V1",
                PhoneSyncProtocol::CloudOnly => "Cloud/Nhóm",
            };
            let prefix = if !report.warnings.is_empty() {
                "Đồng bộ chưa đầy đủ"
            } else {
                "Đã hoàn tất đồng bộ"
            };
            if report.phone_added > 0 {
                if report.cloud_added > 0 {
                    format!(
                        "{prefix} ({proto_label}): {} tin mới từ điện thoại và {} tin từ Cloud/Nhóm ({} hội thoại{discover_note}).{warning_note}",
                        report.phone_added, report.cloud_added, report.active_threads
                    )
                } else {
                    format!(
                        "{prefix} ({proto_label}): {} tin mới từ điện thoại ({} hội thoại{discover_note}).{warning_note}",
                        report.phone_added, report.active_threads
                    )
                }
            } else if report.cloud_added > 0 {
                format!(
                    "{prefix} ({proto_label}): điện thoại đã xác nhận, không có tin mới (đã cập nhật mới nhất) · {} tin mới từ Cloud/Nhóm ({} hội thoại{discover_note}).{warning_note}",
                    report.cloud_added, report.active_threads
                )
            } else {
                format!(
                    "{prefix} ({proto_label}): điện thoại đã xác nhận, không có tin nhắn mới (dữ liệu đã cập nhật mới nhất, {} hội thoại{discover_note}).{warning_note}",
                    report.active_threads
                )
            }
        }
        PhoneSyncProtocol::CloudOnly => {
            let err_detail = report.error.as_deref().or(phone_error);
            let cloud_count = report.cloud_added.max(report.added);
            if let Some(err) = err_detail {
                if cloud_count > 0 {
                    let prefix = if !report.warnings.is_empty() {
                        "Đồng bộ chưa đầy đủ"
                    } else {
                        "Đã hoàn tất Cloud/Nhóm"
                    };
                    format!(
                        "{prefix}: {cloud_count} tin mới từ Cloud/Nhóm ({} hội thoại{discover_note}). Không đồng bộ được từ điện thoại: {err}{warning_note}",
                        report.active_threads
                    )
                } else {
                    format!("⚠️ Đồng bộ thất bại: {err}{warning_note}")
                }
            } else {
                let prefix = if !report.warnings.is_empty() {
                    "Đồng bộ chưa đầy đủ"
                } else {
                    "Đã hoàn tất"
                };
                format!(
                    "{prefix} đồng bộ Cloud/Nhóm: {cloud_count} tin mới ({} hội thoại{discover_note}).{warning_note}",
                    report.active_threads
                )
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub release_title: String,
    pub release_notes: String,
    pub html_url: String,
    pub download_url: Option<String>,
    pub asset_name: Option<String>,
    pub asset_size: u64,
    pub expected_sha256: Option<String>,
    pub published_at: String,
}

/// Compare semantic versions (`"v0.0.2"` > `"0.0.1"`).
pub(crate) fn default_quick_reply_items() -> Vec<String> {
    vec![
        "Anh/em đang bận chút, lát gọi lại nhé!".into(),
        "Đang trong cuộc họp, nhắn tin giúp mình nhé.".into(),
        "Hiện không tiện nghe máy, có việc gì gấp không ạ?".into(),
        "Đang ngoài đường ồn quá, lát về mình gọi lại nha.".into(),
    ]
}

/// Compare semantic versions (`"v0.0.2"` > `"0.0.1"`).
pub fn is_newer_semver(remote: &str, current: &str) -> bool {
    crate::updater::is_newer_semver(remote, current)
}

/// Query GitHub Releases API (`/repos/ctdoteam1110/ctdozlite/releases/latest`) for updates.
pub async fn check_github_release_cli() -> Result<UpdateCheckResult, String> {
    worker::fetch_github_latest_release(AppSettings::read_receive_beta_from_disk()).await
}

/// Whether the saved settings ask for the app to start at login.
pub fn autostart_on_boot_setting() -> bool {
    AppSettings::load().autostart_on_boot
}

/// Run the headless background mode (no window, no GL) until the daemon is stopped.
pub fn run_daemon(
    session: crate::session::Session,
    instance_guard: crate::single_instance::InstanceGuard,
) -> anyhow::Result<()> {
    daemon::run(session, instance_guard)
}

#[derive(Debug, Clone)]
struct ActiveCallOverlay {
    /// Engine call id this overlay represents (0 when unknown, e.g. outgoing dial).
    call_id: i64,
    partner_id: String,
    partner_name: String,
    is_video: bool,
    is_group: bool,
    state_label: String,
    started_at: std::time::Instant,
    mic_muted: bool,
    /// Outbound hold is in effect for this direct call (optimistic UI state).
    on_hold: bool,
    /// Microphone mute state captured when hold started, restored on resume.
    mic_muted_before_hold: bool,
    cam_enabled: bool,
    is_incoming_ringing: bool,
    /// Engine reached an in-call state; the ring watchdog no longer applies.
    connected: bool,
    error_code: Option<i64>,
    error_reason: Option<String>,
    /// When a terminal error was shown; the watchdog closes the dialog after a bounded linger.
    error_at: Option<std::time::Instant>,
    speaker_view: bool,
    pinned_tile_idx: usize,
    call_page: usize,
    members_popover_open: bool,
    invite_search_query: String,
    quick_reply_popover_open: bool,
    /// Remote group-call participants keyed by uid, as reported over IPC.
    participants: Vec<CallParticipant>,
    /// Collapsed PiP/mini state of the call viewport; closing it enters this
    /// state instead of hanging up, and only the hangup button ends the call.
    mini_window: bool,
    /// Whether the peer offered the screen-share button (`showShareScreenBtn`).
    show_share_screen_btn: bool,
    /// Someone is sharing their screen in this call.
    screen_sharing: bool,
    /// The local user is the active screen sharer.
    screen_sharing_self: bool,
    /// Sharer uid from the wire, empty when idle or unknown.
    screen_sharer_uid: String,
    /// Display name of the current sharer, resolved for the share tile.
    screen_sharer_name: String,
}

impl ActiveCallOverlay {
    /// Creates an active call overlay state with consistent defaults across call entry points.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        partner_id: String,
        partner_name: String,
        is_video: bool,
        is_group: bool,
        state_label: String,
        cam_enabled: bool,
        is_incoming_ringing: bool,
    ) -> Self {
        Self {
            call_id: 0,
            partner_id,
            partner_name,
            is_video,
            is_group,
            state_label,
            started_at: std::time::Instant::now(),
            mic_muted: false,
            on_hold: false,
            mic_muted_before_hold: false,
            cam_enabled,
            is_incoming_ringing,
            connected: false,
            error_code: None,
            error_reason: None,
            error_at: None,
            speaker_view: false,
            pinned_tile_idx: 0,
            call_page: 0,
            members_popover_open: false,
            invite_search_query: String::new(),
            quick_reply_popover_open: false,
            participants: Vec::new(),
            mini_window: false,
            show_share_screen_btn: true,
            screen_sharing: false,
            screen_sharing_self: false,
            screen_sharer_uid: String::new(),
            screen_sharer_name: String::new(),
        }
    }

    /// Time since the phase the watchdog bounds began: error display, else call start.
    fn watchdog_elapsed(&self) -> Duration {
        match self.error_at {
            Some(at) if self.error_reason.is_some() => at.elapsed(),
            _ => self.started_at.elapsed(),
        }
    }
}

#[derive(Debug, Clone)]
struct ImageViewerModal {
    tex_key: String,
    hd_tex_key: Option<String>,
    full_url: String,
    title: String,
    sender: String,
    time: String,
    zoom: f32,
    pan: Vec2,
    /// Wheel delta accumulated toward the next zoom step; reset whenever zoom/pan reset so
    /// a leftover partial notch cannot bleed into the next photo or viewer session.
    wheel_accum: f32,
    /// Every photo of the open conversation, oldest first, for prev/next browsing.
    /// Filled lazily by the viewer on its first frame (empty = not built yet).
    gallery: Vec<GalleryPhoto>,
    /// Position of the shown photo in `gallery`.
    gallery_index: usize,
    /// In-flight copy-to-clipboard request id for the shown photo, if any.
    copy_pending_request: Option<u64>,
}

/// One visual document page decoded on the worker thread.
///
/// `image` is ready for texture upload and `png` is kept so Print can reuse
/// `ExecuteImagePrint` without re-encoding pixels on the UI thread.
pub(super) struct DocPreviewPageImage {
    pub image: egui::ColorImage,
    pub png: std::sync::Arc<Vec<u8>>,
}

impl DocPreviewPageImage {
    /// Heap bytes of the decoded pixels plus the encoded PNG.
    fn heap_bytes(&self) -> usize {
        self.image
            .size
            .iter()
            .fold(4usize, |acc, side| acc.saturating_mul(*side))
            .saturating_add(self.png.len())
    }
}

/// Visual pages of one document preview: the total page count plus the pages
/// the worker has decoded so far, indexed by page number.
pub(super) struct DocPreviewPages {
    pub total: usize,
    pub pages: Vec<Option<DocPreviewPageImage>>,
    /// Page indices whose decode failed on the worker (current page renders an error line).
    pub failed_pages: Vec<u32>,
}

impl DocPreviewPages {
    fn heap_bytes(&self) -> usize {
        self.pages
            .iter()
            .flatten()
            .map(DocPreviewPageImage::heap_bytes)
            .sum::<usize>()
            .saturating_add(
                self.pages
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Option<DocPreviewPageImage>>()),
            )
    }
}

/// In-flight photo-editor source load; results whose request id no longer
/// matches this marker (closed, superseded, or after an account switch) drop.
#[derive(Debug, Clone)]
struct PhotoEditorLoading {
    request_id: u64,
    title: String,
}

struct ImagePrintModal {
    request_id: u64,
    needs_focus: bool,
    url: String,
    fallback_url: Option<String>,
    title: String,
    loading: bool,
    printing: bool,
    exporting: bool,
    show_margin_guide: bool,
    show_advanced: bool,
    error: Option<String>,
    printers: Vec<crate::image_print::PrinterInfo>,
    options: crate::image_print::PrintOptions,
    image_bytes: Option<std::sync::Arc<Vec<u8>>>,
    image_dims: Option<(u32, u32)>,
    preview_source: Option<std::sync::Arc<egui::ColorImage>>,
    preview_key: Option<(u8, bool, bool, crate::image_print::PrintColorMode)>,
    preview_tex: Option<TextureHandle>,
}

/// One photo the image viewer can step to.
#[derive(Debug, Clone)]
struct GalleryPhoto {
    tex_key: String,
    thumb_url: String,
    full_url: String,
    title: String,
    sender: String,
    time: String,
}

#[derive(Debug, Clone)]
struct MapViewerModal {
    /// Target pin latitude.
    lat: f64,
    /// Target pin longitude.
    lon: f64,
    /// Current viewport center latitude (changes when panning).
    center_lat: f64,
    /// Current viewport center longitude (changes when panning).
    center_lon: f64,
    /// Current Slippy Map zoom level (`3..=18`).
    zoom: u8,
    /// Visual drag offset while panning before releasing the pointer.
    drag_offset: Vec2,
    title: Option<String>,
    address: Option<String>,
    sender: String,
    time: String,
}

#[derive(Debug, Clone)]
pub(crate) struct VideoPlayerModal {
    pub url: String,
    pub title: String,
    pub sender: String,
    pub time: String,
    pub thumb_key: Option<String>,
    pub is_downloaded: bool,
    pub is_downloading: bool,
    pub play_on_download: bool,
    pub cached_path: Option<std::path::PathBuf>,
}

/// Local in-app video playback: an ffmpeg decode pipeline on blocking threads
/// with bounded channels, driven from the video player modal.
///
/// Nothing here runs on the UI thread: ffmpeg subprocesses are spawned and read
/// on dedicated threads, frames travel over a bounded `sync_channel`, and the UI
/// thread only uploads a ready frame as an egui texture and draws it. Playback is
/// local to this process on purpose: the decoded file already lives in the local
/// cache, so it needs no daemon round-trip and no remote wire pair. Audio reuses
/// the `cpal` stack that `audio.rs` already depends on (that file only exposes
/// capture, so the output stream lives here).
pub(crate) mod video_playback {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, Condvar, Mutex};

    /// Fixed decoded frame width. Frames are letterboxed to this size so one
    /// texture is reused for the whole file and memory per frame is constant.
    pub(crate) const FRAME_W: usize = 854;
    /// Fixed decoded frame height (see [`FRAME_W`]).
    pub(crate) const FRAME_H: usize = 480;
    /// Decode rate cap: ffmpeg renders at most this many frames per second.
    pub(crate) const FRAME_FPS: u32 = 24;
    /// Bounded transport capacity. The decoder thread waits while this many
    /// frames are queued, applying backpressure to ffmpeg instead of growing.
    pub(crate) const FRAME_QUEUE_CAP: usize = 3;
    /// UI-side buffer cap. Received-but-not-shown frames above this drop the
    /// oldest one so playback stays near real time.
    pub(crate) const UI_FRAME_BUFFER_CAP: usize = 4;
    /// Audio ring bound in seconds: the feeder waits past this instead of
    /// dropping samples, so audio stays continuous while memory stays bounded.
    pub(crate) const AUDIO_RING_SECS: usize = 1;

    /// Sample ring shared with the cpal callback, plus the condvar the feeder
    /// parks on while the ring is full and the drain wait parks on while it is
    /// not empty. The callback notifies after popping, so both waits are
    /// event-driven with a bounded timeout instead of a sleep poll.
    type AudioRing = (Mutex<VecDeque<f32>>, Condvar);

    static NEXT_PLAYBACK_ID: AtomicU64 = AtomicU64::new(1);

    /// One decoded frame with its presentation timestamp.
    pub(crate) struct VideoFrame {
        pts_ms: u64,
        image: egui::ColorImage,
    }

    /// State shared with the decode threads.
    #[derive(Default)]
    pub(crate) struct PlaybackShared {
        stop: AtomicBool,
        paused: AtomicBool,
        /// Total length in milliseconds, probed off the UI thread; 0 = unknown.
        duration_ms: AtomicU64,
        error: Mutex<Option<String>>,
    }

    impl PlaybackShared {
        fn stop(&self) {
            self.stop.store(true, Ordering::Relaxed);
        }

        fn is_stopped(&self) -> bool {
            self.stop.load(Ordering::Relaxed)
        }

        fn take_error(&self) -> Option<String> {
            self.error.lock().ok().and_then(|mut g| g.take())
        }

        fn set_error(&self, message: impl Into<String>) {
            if let Ok(mut g) = self.error.lock() {
                g.get_or_insert(message.into());
            }
        }
    }

    /// UI-side playback handle kept in [`ZaloGuiApp`].
    pub(crate) struct VideoPlayback {
        id: u64,
        path: std::path::PathBuf,
        title: String,
        duration_ms: Option<u64>,
        frame_rx: mpsc::Receiver<VideoFrame>,
        pending: VecDeque<VideoFrame>,
        shared: Arc<PlaybackShared>,
        texture: Option<TextureHandle>,
        started: std::time::Instant,
        paused_at: Option<std::time::Instant>,
        paused_total: std::time::Duration,
        position_ms: u64,
        source_done: bool,
        ended: bool,
    }

    impl VideoPlayback {
        /// Wall-clock position, excluding paused time.
        fn elapsed_ms(&self) -> u64 {
            let paused = self.paused_total
                + self.paused_at.map(|at| at.elapsed()).unwrap_or_default();
            self.started.elapsed().saturating_sub(paused).as_millis() as u64
        }

        pub(crate) fn is_paused(&self) -> bool {
            self.paused_at.is_some()
        }

        pub(crate) fn toggle_pause(&mut self) {
            if let Some(at) = self.paused_at.take() {
                self.paused_total += at.elapsed();
                self.shared.paused.store(false, Ordering::Relaxed);
            } else {
                self.paused_at = Some(std::time::Instant::now());
                self.shared.paused.store(true, Ordering::Relaxed);
            }
        }

        pub(crate) fn stop(&self) {
            self.shared.stop();
        }

        pub(crate) fn texture(&self) -> Option<&TextureHandle> {
            self.texture.as_ref()
        }

        pub(crate) fn path(&self) -> &std::path::Path {
            &self.path
        }

        pub(crate) fn title(&self) -> &str {
            &self.title
        }

        pub(crate) fn ended(&self) -> bool {
            self.ended
        }

        pub(crate) fn position_ms(&self) -> u64 {
            self.position_ms
        }

        /// Effective total length: the caller's duration first, else the value
        /// the decoder thread probed from the file.
        pub(crate) fn total_ms(&self) -> Option<u64> {
            self.duration_ms.or_else(|| match self.shared.duration_ms.load(Ordering::Relaxed) {
                0 => None,
                ms => Some(ms),
            })
        }

        /// Drain the bounded channel into the UI buffer and upload the next
        /// frame due on the wall clock as an egui texture. Returns a decode
        /// error for the caller to toast and fall back on.
        pub(crate) fn poll(&mut self, ctx: &egui::Context) -> Option<String> {
            let error = self.shared.take_error();
            if !self.is_paused() && !self.ended {
                for _ in 0..8 {
                    match self.frame_rx.try_recv() {
                        Ok(frame) => {
                            push_bounded(&mut self.pending, frame, UI_FRAME_BUFFER_CAP);
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            self.source_done = true;
                            break;
                        }
                    }
                }
                let elapsed = self.elapsed_ms();
                while self
                    .pending
                    .front()
                    .is_some_and(|frame| frame.pts_ms <= elapsed + 40)
                {
                    if let Some(frame) = self.pending.pop_front() {
                        self.position_ms = frame.pts_ms;
                        match self.texture.take() {
                            Some(mut tex) => {
                                tex.set(frame.image, egui::TextureOptions::LINEAR);
                                self.texture = Some(tex);
                            }
                            None => {
                                self.texture = Some(ctx.load_texture(
                                    format!("video_frame_{}", self.id),
                                    frame.image,
                                    egui::TextureOptions::LINEAR,
                                ))
                            }
                        }
                    }
                }
                if self.source_done && self.pending.is_empty() {
                    self.ended = true;
                }
            }
            if self.ended {
                self.stop();
            } else if self.is_paused() {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
            } else {
                ctx.request_repaint_after(std::time::Duration::from_millis(16));
            }
            error
        }
    }

    /// Start decoding `path` on two blocking threads: video frames into the
    /// bounded transport and audio samples into the cpal output ring.
    pub(crate) fn start(
        path: std::path::PathBuf,
        title: String,
        duration_ms: Option<u64>,
    ) -> VideoPlayback {
        let id = NEXT_PLAYBACK_ID.fetch_add(1, Ordering::Relaxed);
        let shared = Arc::new(PlaybackShared::default());
        let (tx, frame_rx) = mpsc::sync_channel(FRAME_QUEUE_CAP);
        spawn_video_decoder(path.clone(), tx, shared.clone());
        spawn_audio_feeder(path.clone(), shared.clone());
        VideoPlayback {
            id,
            path,
            title,
            duration_ms,
            frame_rx,
            pending: VecDeque::new(),
            shared,
            texture: None,
            started: std::time::Instant::now(),
            paused_at: None,
            paused_total: std::time::Duration::ZERO,
            position_ms: 0,
            source_done: false,
            ended: false,
        }
    }

    /// Push `item`, dropping the oldest entry past `cap`. Returns true when an
    /// entry was dropped.
    pub(crate) fn push_bounded<T>(buf: &mut VecDeque<T>, item: T, cap: usize) -> bool {
        let mut dropped = false;
        if cap > 0 && buf.len() >= cap {
            buf.pop_front();
            dropped = true;
        }
        buf.push_back(item);
        dropped
    }

    /// `mm:ss` or `h:mm:ss` for player chrome; `--:--` when unknown.
    pub(crate) fn format_playback_time(ms: Option<u64>) -> String {
        let Some(ms) = ms else {
            return "--:--".to_string();
        };
        let total = ms / 1000;
        let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
        if h > 0 {
            format!("{h}:{m:02}:{s:02}")
        } else {
            format!("{m:02}:{s:02}")
        }
    }

    fn spawn_video_decoder(
        path: std::path::PathBuf,
        tx: mpsc::SyncSender<VideoFrame>,
        shared: Arc<PlaybackShared>,
    ) {
        let spawned = std::thread::Builder::new()
            .name("video-decode".into())
            .spawn(move || {
                let (duration_ms, _, _) = crate::chat::probe_video_metadata(&path);
                if duration_ms > 0 {
                    shared.duration_ms.store(duration_ms, Ordering::Relaxed);
                }
                let path_str = path.to_string_lossy().into_owned();
                let filter = format!(
                    "fps={FRAME_FPS},scale={FRAME_W}:{FRAME_H}:force_original_aspect_ratio=decrease,pad={FRAME_W}:{FRAME_H}:(ow-iw)/2:(oh-ih)/2"
                );
                let mut cmd = crate::media::ffmpeg_command();
                cmd.args([
                    "-v",
                    "error",
                    "-i",
                    path_str.as_str(),
                    "-an",
                    "-vf",
                    filter.as_str(),
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "rgba",
                    "pipe:1",
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null());
                let Ok(mut child) = cmd.spawn() else {
                    shared.set_error(
                        "Máy chưa có ffmpeg nên không phát video trong ứng dụng được. Cài ffmpeg rồi thử lại, hoặc dùng trình phát hệ thống.",
                    );
                    return;
                };
                let Some(mut stdout) = child.stdout.take() else {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                };
                let mut bytes = vec![0u8; FRAME_W * FRAME_H * 4];
                let mut index: u64 = 0;
                'decode: loop {
                    if shared.is_stopped() {
                        break;
                    }
                    if std::io::Read::read_exact(&mut stdout, &mut bytes).is_err() {
                        break;
                    }
                    let image = egui::ColorImage::from_rgba_unmultiplied([FRAME_W, FRAME_H], &bytes);
                    let frame = VideoFrame {
                        pts_ms: index.saturating_mul(1000) / u64::from(FRAME_FPS),
                        image,
                    };
                    index += 1;
                    if shared.is_stopped() {
                        break 'decode;
                    }
                    if tx.send(frame).is_err() {
                        break 'decode;
                    }
                }
                let _ = child.kill();
                let status = child.wait();
                if index == 0
                    && !shared.is_stopped()
                    && status.map(|st| !st.success()).unwrap_or(true)
                {
                    shared.set_error(
                        "Không giải mã được video (ffmpeg lỗi hoặc định dạng không hỗ trợ)",
                    );
                }
            });
        if let Err(err) = spawned {
            crate::logger::log_error("gui::video_playback", &err.to_string());
        }
    }

    fn spawn_audio_feeder(path: std::path::PathBuf, shared: Arc<PlaybackShared>) {
        let spawned = std::thread::Builder::new()
            .name("video-audio".into())
            .spawn(move || {
                use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
                let host = cpal::default_host();
                let Some(device) = host.default_output_device() else {
                    return;
                };
                let Ok(default_cfg) = device.default_output_config() else {
                    return;
                };
                let sample_format = default_cfg.sample_format();
                let stream_cfg: cpal::StreamConfig = default_cfg.into();
                let rate = stream_cfg.sample_rate.0.max(1);
                let channels = usize::from(stream_cfg.channels).max(1);
                let ring_cap = rate as usize * channels * AUDIO_RING_SECS;
                let ring: Arc<AudioRing> = Arc::new((
                    Mutex::new(VecDeque::with_capacity(ring_cap)),
                    Condvar::new(),
                ));

                fn ignore_err(_err: cpal::StreamError) {}

                fn fill(ring: &AudioRing, out: &mut [f32]) {
                    if let Ok(mut q) = ring.0.lock() {
                        for slot in out.iter_mut() {
                            *slot = q.pop_front().unwrap_or(0.0);
                        }
                        drop(q);
                        ring.1.notify_all();
                    } else {
                        out.fill(0.0);
                    }
                }

                let stream = match sample_format {
                    cpal::SampleFormat::F32 => {
                        let ring = ring.clone();
                        let sh = shared.clone();
                        device.build_output_stream(
                            &stream_cfg,
                            move |data: &mut [f32], _| {
                                if sh.paused.load(Ordering::Relaxed) {
                                    data.fill(0.0);
                                } else {
                                    fill(&ring, data);
                                }
                            },
                            ignore_err,
                            None,
                        )
                    }
                    cpal::SampleFormat::I16 => {
                        let ring = ring.clone();
                        let sh = shared.clone();
                        device.build_output_stream(
                            &stream_cfg,
                            move |data: &mut [i16], _| {
                                let mut tmp = vec![0.0f32; data.len()];
                                if sh.paused.load(Ordering::Relaxed) {
                                    tmp.fill(0.0);
                                } else {
                                    fill(&ring, &mut tmp);
                                }
                                for (slot, sample) in data.iter_mut().zip(tmp) {
                                    *slot = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
                                }
                            },
                            ignore_err,
                            None,
                        )
                    }
                    cpal::SampleFormat::U16 => {
                        let ring = ring.clone();
                        let sh = shared.clone();
                        device.build_output_stream(
                            &stream_cfg,
                            move |data: &mut [u16], _| {
                                let mut tmp = vec![0.0f32; data.len()];
                                if sh.paused.load(Ordering::Relaxed) {
                                    tmp.fill(0.0);
                                } else {
                                    fill(&ring, &mut tmp);
                                }
                                for (slot, sample) in data.iter_mut().zip(tmp) {
                                    *slot =
                                        ((sample.clamp(-1.0, 1.0) * 0.5 + 0.5) * u16::MAX as f32) as u16;
                                }
                            },
                            ignore_err,
                            None,
                        )
                    }
                    _ => return,
                };
                let Ok(stream) = stream else {
                    return;
                };
                if stream.play().is_err() {
                    return;
                }

                let mut cmd = crate::media::ffmpeg_command();
                let path_str = path.to_string_lossy().into_owned();
                let rate_str = rate.to_string();
                let channels_str = channels.to_string();
                cmd.args([
                    "-v",
                    "error",
                    "-i",
                    path_str.as_str(),
                    "-vn",
                    "-f",
                    "f32le",
                    "-ac",
                    channels_str.as_str(),
                    "-ar",
                    rate_str.as_str(),
                    "pipe:1",
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null());
                let Ok(mut child) = cmd.spawn() else {
                    return;
                };
                let Some(mut stdout) = child.stdout.take() else {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                };
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    if shared.is_stopped() {
                        break;
                    }
                    let Ok(n) = std::io::Read::read(&mut stdout, &mut buf) else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    let samples: Vec<f32> = buf[..n]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| f32::from_le_bytes(*c))
                        .collect();
                    let mut pushed = 0;
                    while pushed < samples.len() {
                        if shared.is_stopped() {
                            break;
                        }
                        let mut q = match ring.0.lock() {
                            Ok(q) => q,
                            Err(_) => break,
                        };
                        let space = ring_cap.saturating_sub(q.len());
                        let take = space.min(samples.len() - pushed);
                        q.extend(&samples[pushed..pushed + take]);
                        pushed += take;
                        if pushed < samples.len() {
                            let _ = ring
                                .1
                                .wait_timeout(q, std::time::Duration::from_millis(2));
                        }
                    }
                }
                let _ = child.kill();
                let _ = child.wait();
                let drain_deadline = std::time::Instant::now()
                    + std::time::Duration::from_secs(AUDIO_RING_SECS as u64 + 1);
                while !shared.is_stopped() {
                    let now = std::time::Instant::now();
                    if now >= drain_deadline {
                        break;
                    }
                    let q = match ring.0.lock() {
                        Ok(q) => q,
                        Err(_) => break,
                    };
                    if q.is_empty() {
                        break;
                    }
                    let remaining = drain_deadline.saturating_duration_since(now);
                    let _ = ring.1.wait_timeout(
                        q,
                        remaining.min(std::time::Duration::from_millis(20)),
                    );
                }
                drop(stream);
            });
        if let Err(err) = spawned {
            crate::logger::log_error("gui::video_playback", &err.to_string());
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn playback_time_formats_minutes_and_hours() {
            assert_eq!(format_playback_time(None), "--:--");
            assert_eq!(format_playback_time(Some(0)), "00:00");
            assert_eq!(format_playback_time(Some(65_000)), "01:05");
            assert_eq!(format_playback_time(Some(3_725_000)), "1:02:05");
        }

        #[test]
        fn push_bounded_drops_oldest_at_cap() {
            let mut buf = VecDeque::new();
            assert!(!push_bounded(&mut buf, 1, 2));
            assert!(!push_bounded(&mut buf, 2, 2));
            assert!(push_bounded(&mut buf, 3, 2));
            assert_eq!(buf.into_iter().collect::<Vec<_>>(), vec![2, 3]);
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FeedModalTab {
    Profile,
    Avatars,
    Packet50001,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContactsSubTab {
    Friends,
    Groups,
    FriendRequests,
    GroupInvites,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Account,
    Privacy,
    Sync,
    DataStorage,
    Appearance,
    Notifications,
    Messages,
    Utilities,
    Update,
}
fn settings_default_true() -> bool {
    true
}

/// One global keyboard shortcut, shared by key handling and the Settings help list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShortcutId {
    Quit,
    LockApp,
    PrivacySettings,
    Screenshot,
    SearchInChat,
}

/// What a registered shortcut does when it fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShortcutAction {
    Quit,
    LockApp,
    OpenPrivacySettings,
    TriggerScreenshot,
    SearchInChat,
}

/// One key chord: a key plus the modifiers that must be held.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShortcutChord {
    pub(crate) key: Key,
    pub(crate) modifiers: egui::Modifiers,
    pub(crate) match_mode: ShortcutMatch,
}

/// How a chord's modifiers are compared against the pressed set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShortcutMatch {
    /// Require the chord's modifiers; extra Shift/Alt still match.
    Logical,
    /// Require exactly the chord's modifiers.
    Exact,
    /// Require the chord's modifiers to be held; ignore any extra ones.
    Contains,
}

impl ShortcutChord {
    /// Whether this chord is pressed in the given frame input.
    pub(crate) fn pressed(&self, input: &egui::InputState) -> bool {
        input.key_pressed(self.key)
            && match self.match_mode {
                ShortcutMatch::Logical => input.modifiers.matches_logically(self.modifiers),
                ShortcutMatch::Exact => input.modifiers.matches_exact(self.modifiers),
                ShortcutMatch::Contains => input.modifiers.contains(self.modifiers),
            }
    }

    /// Human-readable chord for the Settings help list.
    pub(crate) fn display(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.modifiers.command {
            parts.push(if cfg!(target_os = "macos") { "⌘" } else { "Ctrl" });
        } else if self.modifiers.ctrl {
            parts.push("Ctrl");
        }
        if self.modifiers.shift {
            parts.push("Shift");
        }
        if self.modifiers.alt {
            parts.push("Alt");
        }
        parts.push(self.key.name());
        parts.join("+")
    }
}

/// A registry entry: id → keys → action → label.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ShortcutSpec {
    pub(crate) id: ShortcutId,
    pub(crate) chords: &'static [ShortcutChord],
    pub(crate) action: ShortcutAction,
    pub(crate) label: &'static str,
}

/// The single shortcut table: key handling looks ids up here and the Settings help list renders it.
pub(crate) const SHORTCUT_REGISTRY: &[ShortcutSpec] = &[
    ShortcutSpec {
        id: ShortcutId::Quit,
        chords: &[ShortcutChord {
            key: Key::Q,
            modifiers: egui::Modifiers::CTRL,
            match_mode: ShortcutMatch::Logical,
        }],
        action: ShortcutAction::Quit,
        label: "Thoát ứng dụng",
    },
    ShortcutSpec {
        id: ShortcutId::LockApp,
        chords: &[
            ShortcutChord {
                key: Key::L,
                modifiers: egui::Modifiers::CTRL,
                match_mode: ShortcutMatch::Exact,
            },
            ShortcutChord {
                key: Key::L,
                modifiers: egui::Modifiers::COMMAND,
                match_mode: ShortcutMatch::Exact,
            },
        ],
        action: ShortcutAction::LockApp,
        label: "Khoá ứng dụng",
    },
    ShortcutSpec {
        id: ShortcutId::PrivacySettings,
        chords: &[
            ShortcutChord {
                key: Key::P,
                modifiers: egui::Modifiers::CTRL.plus(egui::Modifiers::SHIFT),
                match_mode: ShortcutMatch::Contains,
            },
            ShortcutChord {
                key: Key::P,
                modifiers: egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                match_mode: ShortcutMatch::Contains,
            },
        ],
        action: ShortcutAction::OpenPrivacySettings,
        label: "Mở cài đặt quyền riêng tư",
    },
    ShortcutSpec {
        id: ShortcutId::Screenshot,
        chords: &[
            ShortcutChord {
                key: Key::A,
                modifiers: egui::Modifiers::ALT,
                match_mode: ShortcutMatch::Contains,
            },
            ShortcutChord {
                key: Key::A,
                modifiers: egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                match_mode: ShortcutMatch::Contains,
            },
            ShortcutChord {
                key: Key::X,
                modifiers: egui::Modifiers::COMMAND.plus(egui::Modifiers::SHIFT),
                match_mode: ShortcutMatch::Contains,
            },
        ],
        action: ShortcutAction::TriggerScreenshot,
        label: "Chụp màn hình",
    },
    ShortcutSpec {
        id: ShortcutId::SearchInChat,
        chords: &[ShortcutChord {
            key: Key::F,
            modifiers: egui::Modifiers::COMMAND,
            match_mode: ShortcutMatch::Contains,
        }],
        action: ShortcutAction::SearchInChat,
        label: "Tìm kiếm tin nhắn trong hội thoại",
    },
];

/// Look up a registered shortcut by id.
pub(crate) fn shortcut_spec(id: ShortcutId) -> Option<&'static ShortcutSpec> {
    SHORTCUT_REGISTRY.iter().find(|spec| spec.id == id)
}

/// Whether the given shortcut is pressed this frame.
pub(crate) fn shortcut_pressed(input: &egui::InputState, id: ShortcutId) -> bool {
    shortcut_spec(id).is_some_and(|spec| spec.chords.iter().any(|chord| chord.pressed(input)))
}

/// The first shell-wide shortcut pressed this frame, in registry order.
pub(crate) fn shell_shortcut_action(input: &egui::InputState) -> Option<ShortcutAction> {
    SHORTCUT_REGISTRY
        .iter()
        .find(|spec| spec.chords.iter().any(|chord| chord.pressed(input)))
        .map(|spec| spec.action)
}

/// Attach an accessible name to a custom-painted control.
///
/// Icon-only buttons draw no text, so the name repeats the Vietnamese tooltip/action wording.
pub(crate) fn a11y_label(resp: &egui::Response, label: impl Into<String>) {
    let label = label.into();
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label.as_str()));
}

/// Name a widget response and hand it back for further chaining.
pub(crate) fn a11y_named(resp: egui::Response, label: impl Into<String>) -> egui::Response {
    a11y_label(&resp, label);
    resp
}

/// Rule lọc của 1 Chat Folder (WaveA3, Telegram-style).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct ChatFolder {
    /// Tên hiển thị (duy nhất, trim).
    pub name: String,
    /// Lọc theo nhãn phân loại (thread_labels). Rỗng = mọi nhãn.
    pub labels: Vec<String>,
    /// Chỉ thread 1-1 (cá nhân).
    pub only_direct: bool,
    /// Chỉ nhóm.
    pub only_groups: bool,
    /// Chỉ thread có tin chưa đọc.
    pub only_unread: bool,
    /// Gán tay theo thread id (chuột phải → thêm/bỏ).
    pub thread_ids: Vec<String>,
}

impl ChatFolder {
    /// `true` khi folder không có rule nào (hiện tất cả như tab Tất cả).
    pub fn is_empty_rule(&self) -> bool {
        self.labels.is_empty()
            && self.thread_ids.is_empty()
            && !self.only_direct
            && !self.only_groups
            && !self.only_unread
    }

    pub(crate) fn matches_label(
        &self,
        thread_id: &str,
        labels: &HashMap<String, String>,
    ) -> bool {
        if self.labels.is_empty() {
            return true;
        }
        labels
            .get(thread_id)
            .is_some_and(|l| self.labels.iter().any(|x| x == l))
    }
}

/// Tin đang sửa (WaveA3): editor mở với text cũ; Enter = recall cũ + gửi mới.
#[derive(Debug, Clone)]
pub(crate) struct EditingMessage {
    pub thread_id: String,
    pub is_group: bool,
    pub msg_id: String,
    pub msg_ts: i64,
    pub old_text: String,
    pub draft: String,
}
pub use crate::ipc::TrayBubbleMode;

/// Windows tray tooltip text driven by the live unread total.
#[cfg(any(windows, test))]
pub(crate) fn windows_tray_tip(unread: usize) -> String {
    if unread > 0 {
        format!("ctdozlite — {unread} tin chưa đọc")
    } else {
        "ctdozlite".to_owned()
    }
}

/// Format the simple count-only tray notification text ("Có n tin nhắn mới").
pub(crate) fn format_simple_tray_notification(unread_total: usize) -> String {
    let count = unread_total.max(1);
    format!("Có {count} tin nhắn mới")
}

/// Generic body shown instead of message text for preview-hidden threads (and
/// fully masked banners): the thread name may show, message text never does.
pub(crate) const PREVIEW_HIDDEN_BODY: &str = "Bạn có thông báo mới";

/// Do-not-disturb duration presets, offered in Settings and the tray menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DndPreset {
    /// DND off (`dnd_until == 0`).
    None,
    /// Suppress notifications for one hour from now.
    OneHour,
    /// Suppress notifications for four hours from now.
    FourHours,
    /// Suppress notifications until the next local 08:00.
    Until8Am,
}

impl DndPreset {
    /// Vietnamese button label for this preset.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::None => "Tắt DND",
            Self::OneHour => "1 giờ",
            Self::FourHours => "4 giờ",
            Self::Until8Am => "Đến 8:00 sáng",
        }
    }

    /// Vietnamese toast shown after applying this preset.
    pub(crate) fn toast(self) -> &'static str {
        match self {
            Self::None => "🔔 Đã tắt chế độ không làm phiền (DND)",
            Self::OneHour => "🔕 Đã bật chế độ không làm phiền (DND) trong 1 giờ",
            Self::FourHours => "🔕 Đã bật chế độ không làm phiền (DND) trong 4 giờ",
            Self::Until8Am => "🔕 Đã bật chế độ không làm phiền (DND) đến 8:00 sáng",
        }
    }
}

/// Compute the `dnd_until` unix-seconds value for `preset` at `now_unix`.
pub(crate) fn compute_dnd_until(preset: DndPreset, now_unix: i64) -> i64 {
    match preset {
        DndPreset::None => 0,
        DndPreset::OneHour => now_unix + 3600,
        DndPreset::FourHours => now_unix + 4 * 3600,
        DndPreset::Until8Am => next_local_8am_unix(now_unix),
    }
}

/// Unix seconds of the next local 08:00 strictly after `now_unix`.
///
/// Falls back to `now + 8h` when the local calendar cannot resolve the
/// target (rare DST gaps), so a preset never silently becomes "no DND".
pub(crate) fn next_local_8am_unix(now_unix: i64) -> i64 {
    use chrono::TimeZone;
    if let Some(dt) = chrono::Local.timestamp_opt(now_unix, 0).single() {
        let today = dt.date_naive();
        for date in [today, today.succ_opt().unwrap_or(today)] {
            if let Some(naive) = date.and_hms_opt(8, 0, 0) {
                if let Some(target) = chrono::Local.from_local_datetime(&naive).earliest() {
                    let ts = target.timestamp();
                    if ts > now_unix {
                        return ts;
                    }
                }
            }
        }
    }
    now_unix + 8 * 3600
}

/// Banner payload `(title, body, tag)` for one conversation notification.
///
/// The tag is the thread id and is kept in every mode, so activating the
/// banner opens the right conversation. `masked` (app locked or a locked
/// hidden thread) hides name and text; `preview_hidden` shows the thread name
/// with a generic body and no message text; otherwise title/body pass through.
pub(crate) fn chat_banner_payload(
    thread_name: &str,
    body: &str,
    thread_id: &str,
    masked: bool,
    preview_hidden: bool,
) -> (String, String, Option<String>) {
    let tag = Some(thread_id.to_owned());
    if masked {
        ("ctdozlite".to_owned(), PREVIEW_HIDDEN_BODY.to_owned(), tag)
    } else if preview_hidden {
        (thread_name.to_owned(), PREVIEW_HIDDEN_BODY.to_owned(), tag)
    } else {
        (thread_name.to_owned(), body.to_owned(), tag)
    }
}

/// One locally ranked GIF recent: the tray item plus its usage point.
///
/// Persisted in [`AppSettings`] (serde-defaulted, so older settings files
/// decode with an empty list). Ranking mirrors the official client: every
/// existing point is halved, a reused GIF gains 100, a new one enters at 100.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct GifRecentEntry {
    pub(crate) gif: crate::chat::GifItem,
    #[serde(default)]
    pub(crate) point: u32,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct AppSettings {
    show_all_contacts: bool,
    language: String,
    pub(crate) autostart_on_boot: bool,
    close_to_tray: bool,
    remember_login: bool,
    download_dir: String,
    #[serde(default)]
    pub(crate) storage_root: String,
    /// Mã ngôn ngữ đích cho dịch tin nhắn (vi/en/zh/ja/ko...). Mặc định vi.
    translate_target: String,
    show_birthday: String,
    show_online_status: bool,
    show_seen_status: bool,
    allow_message_from: String,
    block_typing: bool,
    block_delivered: bool,
    block_seen: bool,
    allow_call_from: String,
    allow_search_by_phone: bool,
    friend_src_qr: bool,
    friend_src_group: bool,
    friend_src_card: bool,
    pub(crate) theme_mode: String, // "light" | "dark" | "system"
    pub(crate) use_avatar_as_wallpaper: bool,
    pub(crate) font_family: String,
    pub(crate) font_scale: f32,
    #[serde(default = "default_scroll_speed")]
    pub(crate) scroll_speed: f32,
    #[serde(default = "settings_default_true")]
    pub(crate) animations_enabled: bool,
    /// Set once the user changes the animation toggle, so the OS reduced-motion default stops applying.
    #[serde(default)]
    pub(crate) animations_user_override: bool,
    #[serde(default = "settings_default_animation_speed")]
    pub(crate) animation_speed: f32,
    pub(crate) custom_primary_color: Option<String>,
    pub(crate) custom_accent_color: Option<String>,
    pub(crate) custom_bubble_out_bg: Option<String>,
    pub(crate) custom_bubble_in_bg: Option<String>,
    enable_notifications: bool,
    play_notification_sound: bool,
    #[serde(default)]
    pub(crate) tray_bubble_mode: TrayBubbleMode,
    /// Global do-not-disturb expiry in unix seconds; 0 = off. Checked first in
    /// every notification path, so banners, sound and bubbles stop together.
    #[serde(default)]
    pub(crate) dnd_until: i64,
    quick_messages_enabled: bool,
    quick_reply_enabled: bool,
    quick_reply_items: Vec<String>,
    #[serde(skip)]
    quick_reply_draft: String,
    hidden_chat_pin_enabled: bool,
    #[serde(default)]
    pub(super) hidden_chat_pin_salt: String,
    #[serde(default)]
    pub(super) hidden_chat_pin_hash: String,
    split_priority_inbox: bool,
    #[serde(default)]
    split_priority_inbox_by_uin: HashMap<String, bool>,
    excel_paste_mode: String, // "image" | "text" | "ask"
    #[serde(default = "settings_default_true")]
    render_markdown: bool,
    #[serde(default = "settings_default_true")]
    zalo_single_star_bold: bool,
    double_click_to_reply: bool,
    show_typing_indicator: bool,
    send_message_key: String, // "enter" | "cmd_enter"
    suggest_stickers_while_typing: bool,
    suggest_mentions: bool,
    enable_gif_search: bool,
    /// Locally ranked GIF recents for the picker (see [`GifRecentEntry`]).
    #[serde(default)]
    pub(crate) gif_recents: Vec<GifRecentEntry>,
    enable_sticker_keyword_search: bool,
    /// Play videos in the in-app ffmpeg player instead of the OS player.
    #[serde(default = "settings_default_true")]
    pub(crate) in_app_video_player: bool,
    selected_mic_device: String,
    selected_camera_device: String,
    mic_gain_percent: u32,
    /// Call noise-suppression toggle persisted GUI-side and pushed to the daemon worker (default off).
    #[serde(default)]
    pub(crate) call_noise_suppression_enabled: bool,
    /// Call adaptation-ladder toggle persisted GUI-side and pushed to the daemon worker (default off).
    #[serde(default)]
    pub(crate) call_adaptation_enabled: bool,
    /// Call acoustic echo cancellation toggle persisted GUI-side and pushed to the daemon worker (default on).
    #[serde(default = "settings_default_true")]
    pub(crate) call_aec_enabled: bool,
    /// Call automatic gain control toggle persisted GUI-side and pushed to the daemon worker (default on).
    #[serde(default = "settings_default_true")]
    pub(crate) call_agc_enabled: bool,
    pinned_threads: Vec<String>,
    muted_threads: HashMap<String, i64>,
    hidden_threads: HashSet<String>,
    /// Conversations whose banners show the thread name but never message text.
    #[serde(default)]
    pub(crate) preview_hidden_threads: HashSet<String>,
    /// Nhãn phân loại thread (WaveA3 gán tay chuột phải). Sibling đang dùng nhưng thiếu khai báo.
    #[serde(default)]
    thread_labels: HashMap<String, String>,
    #[serde(default)]
    chat_folders: Vec<ChatFolder>,
    /// Folder đang active ("" = Tất cả). Lưu cùng settings.
    #[serde(default)]
    active_chat_folder: String,
    #[serde(default)]
    pinned_threads_by_uin: HashMap<String, Vec<String>>,
    #[serde(default)]
    muted_threads_by_uin: HashMap<String, HashMap<String, i64>>,
    #[serde(default)]
    hidden_threads_by_uin: HashMap<String, HashSet<String>>,
    #[serde(default)]
    preview_hidden_threads_by_uin: HashMap<String, HashSet<String>>,
    #[serde(default)]
    thread_labels_by_uin: HashMap<String, HashMap<String, String>>,
    #[serde(default)]
    chat_folders_by_uin: HashMap<String, Vec<ChatFolder>>,
    #[serde(default)]
    active_chat_folder_by_uin: HashMap<String, String>,
    auto_check_updates: bool,
    #[serde(default)]
    receive_beta_updates: bool,
    skipped_update_version: String,
    proxy_url: String,
    multi_profile_name: String,
    /// LLM endpoint (OpenAI-compatible). Trống = resolve từ opencode.json / Ollama local.
    #[serde(default)]
    llm_base_url: String,
    #[serde(default)]
    llm_api_key: String,
    #[serde(default)]
    llm_model: String,
    #[serde(default)]
    pub(crate) print_options: crate::image_print::PrintOptions,
    info_drawer_open: bool,
    /// Main-window size, position and maximized state restored at startup.
    #[serde(default)]
    pub(crate) window_geometry: Option<crate::background::WindowGeometry>,
}

impl Default for AppSettings {
    fn default() -> Self {
        let default_dl = std::env::var("USERPROFILE")
            .ok()
            .map(|p| format!(r"{p}\Downloads\Zalo Received Files"))
            .or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .map(|h| format!("{h}/Downloads/Zalo Received Files"))
            })
            .unwrap_or_else(|| "Downloads/Zalo Received Files".into());
        Self {
            show_all_contacts: false,
            language: "Tiếng Việt".into(),
            autostart_on_boot: true,
            close_to_tray: true,
            remember_login: true,
            download_dir: default_dl,
            storage_root: String::new(),
            translate_target: "vi".into(),
            show_birthday: "Không hiện".into(),
            show_online_status: true,
            show_seen_status: true,
            block_typing: false,
            block_delivered: false,
            block_seen: false,
            allow_message_from: "Tất cả mọi người".into(),
            allow_call_from: "Bạn bè và người lạ từng liên hệ".into(),
            allow_search_by_phone: true,
            friend_src_qr: true,
            friend_src_group: true,
            friend_src_card: true,
            theme_mode: "dark".into(),
            use_avatar_as_wallpaper: false,
            font_family: "default".into(),
            font_scale: 1.0,
            scroll_speed: default_scroll_speed(),
            animations_enabled: true,
            animations_user_override: false,
            animation_speed: 1.0,
            custom_primary_color: None,
            custom_accent_color: None,
            custom_bubble_out_bg: None,
            custom_bubble_in_bg: None,
            enable_notifications: true,
            play_notification_sound: true,
            tray_bubble_mode: TrayBubbleMode::Full,
            dnd_until: 0,
            quick_messages_enabled: true,
            quick_reply_enabled: true,
            quick_reply_items: default_quick_reply_items(),
            quick_reply_draft: String::new(),
            hidden_chat_pin_enabled: false,
            hidden_chat_pin_salt: String::new(),
            hidden_chat_pin_hash: String::new(),
            split_priority_inbox: false,
            split_priority_inbox_by_uin: HashMap::new(),
            excel_paste_mode: "ask".into(),
            render_markdown: true,
            zalo_single_star_bold: true,
            double_click_to_reply: true,
            show_typing_indicator: true,
            send_message_key: "enter".into(),
            suggest_stickers_while_typing: true,
            suggest_mentions: true,
            enable_gif_search: true,
            gif_recents: Vec::new(),
            enable_sticker_keyword_search: true,
            in_app_video_player: true,
            selected_mic_device: String::new(),
            selected_camera_device: String::new(),
            mic_gain_percent: 100,
            call_noise_suppression_enabled: false,
            call_adaptation_enabled: false,
            call_aec_enabled: true,
            call_agc_enabled: true,
            pinned_threads: Vec::new(),
            muted_threads: HashMap::new(),
            hidden_threads: HashSet::new(),
            preview_hidden_threads: HashSet::new(),
            thread_labels: HashMap::new(),
            chat_folders: Vec::new(),
            active_chat_folder: String::new(),
            pinned_threads_by_uin: HashMap::new(),
            muted_threads_by_uin: HashMap::new(),
            hidden_threads_by_uin: HashMap::new(),
            preview_hidden_threads_by_uin: HashMap::new(),
            thread_labels_by_uin: HashMap::new(),
            chat_folders_by_uin: HashMap::new(),
            active_chat_folder_by_uin: HashMap::new(),
            auto_check_updates: true,
            receive_beta_updates: false,
            skipped_update_version: String::new(),
            proxy_url: String::new(),
            multi_profile_name: "acc2".into(),
            llm_base_url: String::new(),
            llm_api_key: String::new(),
            llm_model: String::new(),
            print_options: crate::image_print::PrintOptions::default(),
            info_drawer_open: false,
            window_geometry: None,
        }
    }
}

impl AppSettings {
    pub(crate) fn normalized_font_scale(&self) -> f32 {
        if self.font_scale.is_nan() || self.font_scale.is_infinite() || self.font_scale <= 0.0 {
            1.0
        } else {
            self.font_scale.clamp(0.5, 3.0)
        }
    }

    pub(crate) fn normalized_animation_speed(&self) -> f32 {
        if !self.animation_speed.is_finite() || self.animation_speed <= 0.0 {
            1.0
        } else {
            self.animation_speed.clamp(0.5, 2.0)
        }
    }

    pub(crate) fn normalized_scroll_speed(&self) -> f32 {
        if !self.scroll_speed.is_finite() || self.scroll_speed <= 0.0 {
            default_scroll_speed()
        } else {
            self.scroll_speed.clamp(0.5, 4.0)
        }
    }

    pub(super) fn has_hidden_chat_pin(&self) -> bool {
        crate::app_lock::hidden_chat_requires_pin(
            self.hidden_chat_pin_enabled,
            &self.hidden_chat_pin_salt,
            &self.hidden_chat_pin_hash,
        )
    }

    pub(crate) fn normalize_muted_threads_at(&mut self, now_unix: i64) {
        crate::unread::normalize_muted_threads(&mut self.muted_threads, now_unix);
    }

    /// Whether do-not-disturb is active at `now_unix`. An expired or zero
    /// `dnd_until` is off and never suppresses anything.
    pub(crate) fn dnd_active_at(&self, now_unix: i64) -> bool {
        self.dnd_until > now_unix
    }

    /// Clear an expired `dnd_until` back to 0; returns whether it cleared.
    pub(crate) fn normalize_dnd_at(&mut self, now_unix: i64) -> bool {
        if self.dnd_until != 0 && self.dnd_until <= now_unix {
            self.dnd_until = 0;
            true
        } else {
            false
        }
    }

    pub(crate) fn load() -> Self {
        let mut settings = std::fs::read_to_string("app_settings.json")
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .unwrap_or_default();
        settings.pinned_threads =
            crate::chat::sanitize_pinned_thread_ids(&settings.pinned_threads);
        settings.normalize_muted_threads_at(crate::login::unix_now() as i64);
        settings.normalize_dnd_at(crate::login::unix_now());
        crate::storage_manager::set_storage_root(&settings.storage_root);
        settings
    }
    fn read_receive_beta_from_disk() -> bool {
        std::fs::read_to_string("app_settings.json")
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("receive_beta_updates").and_then(|b| b.as_bool()))
            .unwrap_or(false)
    }


    pub(crate) fn save_account_preferences(&mut self, uin: &str) {
        if !crate::account_manager::is_safe_uin(uin) {
            return;
        }
        let uin_key = uin.to_owned();
        self.pinned_threads = crate::chat::sanitize_pinned_thread_ids(&self.pinned_threads);
        self.pinned_threads_by_uin
            .insert(uin_key.clone(), self.pinned_threads.clone());
        self.muted_threads_by_uin
            .insert(uin_key.clone(), self.muted_threads.clone());
        self.hidden_threads_by_uin
            .insert(uin_key.clone(), self.hidden_threads.clone());
        self.preview_hidden_threads_by_uin
            .insert(uin_key.clone(), self.preview_hidden_threads.clone());
        self.thread_labels_by_uin
            .insert(uin_key.clone(), self.thread_labels.clone());
        self.chat_folders_by_uin
            .insert(uin_key.clone(), self.chat_folders.clone());
        self.active_chat_folder_by_uin
            .insert(uin_key, self.active_chat_folder.clone());
    }

    pub(crate) fn switch_account_preferences(
        &mut self,
        prev_uin: Option<&str>,
        next_uin: &str,
        now_unix: i64,
    ) {
        if prev_uin != Some(next_uin) {
            logger::clear_error_ring();
        }
        if let Some(prev) = prev_uin.filter(|u| crate::account_manager::is_safe_uin(u) && *u != next_uin) {
            self.save_account_preferences(prev);
        }
        if crate::account_manager::is_safe_uin(next_uin) {
            let has_saved = self.pinned_threads_by_uin.contains_key(next_uin)
                || self.muted_threads_by_uin.contains_key(next_uin)
                || self.hidden_threads_by_uin.contains_key(next_uin)
                || self.preview_hidden_threads_by_uin.contains_key(next_uin)
                || self.thread_labels_by_uin.contains_key(next_uin)
                || self.chat_folders_by_uin.contains_key(next_uin)
                || self.active_chat_folder_by_uin.contains_key(next_uin);
            let all_maps_empty = self.pinned_threads_by_uin.is_empty()
                && self.muted_threads_by_uin.is_empty()
                && self.hidden_threads_by_uin.is_empty()
                && self.preview_hidden_threads_by_uin.is_empty()
                && self.thread_labels_by_uin.is_empty()
                && self.chat_folders_by_uin.is_empty()
                && self.active_chat_folder_by_uin.is_empty();
            if has_saved {
                self.pinned_threads = self
                    .pinned_threads_by_uin
                    .get(next_uin)
                    .cloned()
                    .unwrap_or_default();
                self.muted_threads = self
                    .muted_threads_by_uin
                    .get(next_uin)
                    .cloned()
                    .unwrap_or_default();
                self.hidden_threads = self
                    .hidden_threads_by_uin
                    .get(next_uin)
                    .cloned()
                    .unwrap_or_default();
                self.preview_hidden_threads = self
                    .preview_hidden_threads_by_uin
                    .get(next_uin)
                    .cloned()
                    .unwrap_or_default();
                self.thread_labels = self
                    .thread_labels_by_uin
                    .get(next_uin)
                    .cloned()
                    .unwrap_or_default();
                self.chat_folders = self
                    .chat_folders_by_uin
                    .get(next_uin)
                    .cloned()
                    .unwrap_or_default();
                self.active_chat_folder = self
                    .active_chat_folder_by_uin
                    .get(next_uin)
                    .cloned()
                    .unwrap_or_default();
            } else if prev_uin.is_none() && all_maps_empty {
                self.save_account_preferences(next_uin);
            } else {
                self.pinned_threads.clear();
                self.muted_threads.clear();
                self.hidden_threads.clear();
                self.preview_hidden_threads.clear();
                self.thread_labels.clear();
                self.chat_folders.clear();
                self.active_chat_folder.clear();
                self.save_account_preferences(next_uin);
            }
        } else {
            self.pinned_threads.clear();
            self.muted_threads.clear();
            self.hidden_threads.clear();
            self.preview_hidden_threads.clear();
            self.thread_labels.clear();
            self.chat_folders.clear();
            self.active_chat_folder.clear();
        }
        self.pinned_threads = crate::chat::sanitize_pinned_thread_ids(&self.pinned_threads);
        self.normalize_muted_threads_at(now_unix);
        self.normalize_dnd_at(now_unix);
    }

    fn save(&self) {
        let mut to_save = self.clone();
        let active_uin = crate::account_manager::active_uin();
        if crate::account_manager::is_safe_uin(&active_uin) {
            to_save.save_account_preferences(&active_uin);
        }
        if let Ok(json) = serde_json::to_string_pretty(&to_save) {
            #[cfg(windows)]
            worker::save_app_settings(json);
            #[cfg(not(windows))]
            let _ = std::fs::write("app_settings.json", json);
        }
    }
}

/// Apply an account preference switch on serialized `AppSettings` JSON and return the updated JSON.
pub fn switch_account_settings_json(
    settings_json: &str,
    prev_uin: Option<&str>,
    next_uin: &str,
    now_unix: i64,
) -> serde_json::Result<String> {
    let mut settings: AppSettings = serde_json::from_str(settings_json)?;
    settings.switch_account_preferences(prev_uin, next_uin, now_unix);
    serde_json::to_string(&settings)
}

/// A loaded-message jump stays bound to its conversation and exact reference.
struct QuoteJump {
    thread_id: String,
    reference: String,
    /// Egui time (seconds) at which the highlight expires.
    highlight_until: f64,
    scroll_pending: bool,
}

impl QuoteJump {
    fn target_index(
        &self,
        thread_id: &str,
        messages: &[ChatMessage],
        now: f64,
    ) -> Option<usize> {
        if self.thread_id != thread_id || now >= self.highlight_until {
            return None;
        }
        crate::message_navigation::unique_reference_index(messages, &self.reference)
    }
}

/// Bubbles rendered per step in the chat view; "Tải thêm tin nhắn cũ" adds another step.
const CHAT_RENDER_STEP: usize = 150;

/// Minimum interval between two pinned-board refresh attempts for the same thread.
///
/// The server pinned-list API is parked (see `maybe_refresh_board_pins`), so this currently
/// bounds only throttle bookkeeping; the pinned strip renders local `is_pinned` state.
const BOARD_PINS_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

/// Worker → GUI channel that wakes the UI on every send. The GUI no longer repaints on a
/// 1.2 s timer, so an event sent without a repaint would sit unseen until the next mouse move.
#[derive(Clone)]
pub struct GuiTx {
    tx: Sender<GuiEvent>,
    ctx: egui::Context,
}

impl GuiTx {
    pub fn new(tx: Sender<GuiEvent>, ctx: egui::Context) -> Self {
        Self { tx, ctx }
    }

    /// Same contract as `Sender::send` (callers already `let _ =` it), plus the wake-up.
    #[allow(clippy::result_large_err)]
    pub fn send(&self, ev: GuiEvent) -> Result<(), std::sync::mpsc::SendError<GuiEvent>> {
        let res = self.tx.send(ev);
        self.ctx.request_repaint();
        res
    }
}

#[derive(Clone)]
pub(crate) struct IncomingPopupState {
    pub(crate) thread_id: String,
    pub(crate) sender_name: String,
    pub(crate) preview_text: String,
    pub(crate) avatar_url: Option<String>,
    pub(crate) is_group: bool,
    pub(crate) unread_total: usize,
    pub(crate) created_at: std::time::Instant,
    pub(crate) reply_draft: String,
}

impl IncomingPopupState {
    pub(crate) fn new(
        thread_id: String,
        sender_name: String,
        preview_text: String,
        avatar_url: Option<String>,
        is_group: bool,
        unread_total: usize,
    ) -> Self {
        Self {
            thread_id,
            sender_name,
            preview_text,
            avatar_url,
            is_group,
            unread_total: unread_total.max(1),
            created_at: std::time::Instant::now(),
            reply_draft: String::new(),
        }
    }
}

/// Message search hits for the sidebar: (thread_idx, msg_id, sender, text, is_outgoing).
pub(crate) type MsgHits = Vec<(usize, String, String, String, bool)>;

/// Active passcode management workflow inside the Settings -> Security panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum AppLockSettingsAction {
    #[default]
    Idle,
    Enabling,
    Changing,
    Disabling,
}

/// Ephemeral UI state for the passcode lock screen, activity tracking, and settings drafts.
pub(super) struct AppLockUiState {
    pub(super) unlock_input: String,
    pub(super) unlock_error: Option<String>,
    pub(super) focus_requested: bool,
    pub(super) confirm_forgot_open: bool,
    pub(super) corrupted_config: bool,
    pub(super) settings_action: AppLockSettingsAction,
    pub(super) draft_mode: crate::app_lock::PasscodeMode,
    pub(super) draft_current: String,
    pub(super) draft_new: String,
    pub(super) draft_confirm: String,
    pub(super) settings_error: Option<String>,
    pub(super) last_activity_ui_time: f64,
    pub(super) last_frame_wall_unix: i64,
    pub(super) last_frame_ui_time: f64,
}

impl Default for AppLockUiState {
    fn default() -> Self {
        Self {
            unlock_input: String::new(),
            unlock_error: None,
            focus_requested: false,
            confirm_forgot_open: false,
            corrupted_config: false,
            settings_action: AppLockSettingsAction::Idle,
            draft_mode: crate::app_lock::PasscodeMode::Pin4,
            draft_current: String::new(),
            draft_new: String::new(),
            draft_confirm: String::new(),
            settings_error: None,
            last_activity_ui_time: 0.0,
            last_frame_wall_unix: crate::login::unix_now(),
            last_frame_ui_time: 0.0,
        }
    }
}

impl AppLockUiState {
    /// Reset Settings -> Privacy passcode form drafts and inline validation error.
    pub(super) fn reset_settings_drafts(&mut self) {
        self.settings_action = AppLockSettingsAction::Idle;
        self.draft_current.clear();
        self.draft_new.clear();
        self.draft_confirm.clear();
        self.settings_error = None;
    }

    /// Scrub ephemeral unlock inputs, forgot-passcode confirmation, and plaintext settings drafts on lock.
    pub(super) fn clear_sensitive_on_lock(&mut self) {
        self.unlock_input.clear();
        self.unlock_error = None;
        self.confirm_forgot_open = false;
        self.focus_requested = true;
        self.reset_settings_drafts();
    }
}

/// Compute effective window focus, always treating a locked window as unfocused.
fn combine_effective_focus(os_focused: bool, app_locked: bool) -> bool {
    os_focused && !app_locked
}

/// Decide whether a lock trigger may lock the app given persisted config, lock state, and credentials.
fn should_trigger_lock_with_creds(
    cfg: &crate::app_lock::AppLockConfig,
    app_locked: bool,
    has_creds: bool,
) -> bool {
    !app_locked && cfg.enabled && has_creds
}

/// Refresh `last_activity_ui_time` when user input is observed in the current frame.
fn record_activity_if_input(last_activity_ui_time: &mut f64, now_ui: f64, has_user_input: bool) {
    if has_user_input {
        *last_activity_ui_time = now_ui;
    }
}

/// Format sender title and truncated 96-char preview for an incoming chat alert.
fn format_incoming_notification_text(
    thread_name: &str,
    is_group: bool,
    sender_raw: &str,
    text_raw: &str,
) -> (String, String) {
    let sender_label = if is_group && !sender_raw.is_empty() {
        format!("{sender_raw} · {thread_name}")
    } else {
        thread_name.to_string()
    };
    let preview_raw = text_raw.trim();
    let preview_short = if preview_raw.chars().count() > 96 {
        let s: String = preview_raw.chars().take(96).collect();
        format!("{s}…")
    } else if preview_raw.is_empty() {
        "[ Đính kèm / Nhãn dán ]".to_string()
    } else {
        preview_raw.to_string()
    };
    (sender_label, preview_short)
}

/// Apply lock-screen notification masking to `(title, body, avatar_url)` when active.
fn mask_chat_notification_payload(
    should_mask: bool,
    title: &str,
    body: &str,
    avt_url: Option<String>,
    unread_count: usize,
) -> (String, String, Option<String>) {
    let (masked_title, masked_body) = crate::app_lock::mask_notification_content(
        should_mask,
        should_mask,
        title,
        body,
        unread_count,
    );
    let masked_avt = if should_mask { None } else { avt_url };
    (masked_title, masked_body, masked_avt)
}

/// Format `status_msg` for an incoming VoIP call, hiding caller identity while locked.
fn incoming_call_status_text(app_locked: bool, resolved_name: &str, is_video: bool) -> String {
    if app_locked {
        "📲 Cuộc gọi đến — mở khoá để xem & trả lời".to_string()
    } else {
        format!(
            "📲 Cuộc gọi {} đến từ {resolved_name}…",
            if is_video { "video" } else { "thoại" }
        )
    }
}

/// Parse the numeric code from a worker error string the existing paths already
/// surface (`"server error 429: …"` from `SessionError`, or `"server error 429"`
/// from the forward/recall arms).
fn server_error_code(raw: &str) -> Option<i64> {
    let rest = raw.trim().strip_prefix("server error ")?;
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    digits.parse::<i64>().ok()
}

/// Pin flag to show after a `MessagePinResult` settles.
///
/// On success the flag becomes the desired state, which is idempotent
/// for the optimistic local flip and applies the change for a remote
/// viewer that waited for the acknowledgement. On failure an
/// optimistic flip (current already equals the desired state) rolls
/// back, while a not-yet-applied remote flag stays untouched.
fn pin_flag_after_result(current_is_pinned: bool, desired_pin: bool, failed: bool) -> bool {
    if failed {
        if current_is_pinned == desired_pin {
            !desired_pin
        } else {
            current_is_pinned
        }
    } else {
        desired_pin
    }
}

/// Explain a recall failure already surfaced by the worker, in Vietnamese.
///
/// Known codes follow `docs/standards/api-design-and-error-handling.md`
/// (`600`/`-102` session gone, `429` rate limited). An unknown code keeps the
/// raw code (the existing path already surfaced it) behind a generic clause;
/// the server stays the ultimate gate on whether a recall is still allowed.
fn recall_failure_text(raw: &str) -> String {
    if raw.contains("chưa đăng nhập") {
        return "phiên đăng nhập đã hết hạn, vui lòng đăng nhập lại".into();
    }
    match server_error_code(raw) {
        Some(600 | -102) => "phiên đăng nhập đã hết hạn, vui lòng đăng nhập lại".into(),
        Some(429) => "thao tác quá nhanh, vui lòng thử lại sau ít giây".into(),
        Some(code) => format!("máy chủ đã từ chối (mã {code}), vui lòng thử lại sau"),
        None => "không thu hồi được tin nhắn này, vui lòng thử lại sau".into(),
    }
}

/// Explain a forward failure already surfaced by the worker, in Vietnamese
/// (same code meanings as [`recall_failure_text`]).
fn forward_failure_text(raw: &str) -> String {
    if raw.contains("chưa đăng nhập") {
        return "phiên đăng nhập đã hết hạn, vui lòng đăng nhập lại".into();
    }
    match server_error_code(raw) {
        Some(600 | -102) => "phiên đăng nhập đã hết hạn, vui lòng đăng nhập lại".into(),
        Some(429) => "thao tác quá nhanh, vui lòng thử lại sau ít giây".into(),
        Some(code) => format!("máy chủ đã từ chối (mã {code}), vui lòng thử lại sau"),
        None => "không chuyển tiếp được tin nhắn này, vui lòng thử lại sau".into(),
    }
}

/// Decide whether the signed-in display name may appear in the custom title bar.
fn title_bar_shows_user_name(
    compact_title_bar: bool,
    is_logged_in: bool,
    app_locked: bool,
    user_name: &str,
) -> bool {
    !compact_title_bar && is_logged_in && !app_locked && !user_name.is_empty()
}

/// Decide whether the "Xem lịch sử đã lưu" button may appear in the custom title bar.
fn title_bar_shows_saved_history_btn(
    app_locked: bool,
    is_logged_in: bool,
    has_threads: bool,
) -> bool {
    !app_locked && !is_logged_in && has_threads
}

/// Decide whether the update status pill may appear in the custom title bar.
fn title_bar_shows_update_pill(
    app_locked: bool,
    has_update: bool,
    compact_title_bar: bool,
) -> bool {
    !app_locked && has_update && !compact_title_bar
}

/// Decide whether the Quick-Lock button appears in the custom title bar.
fn title_bar_shows_lock_button(
    app_locked: bool,
    has_session_or_saved_creds: bool,
    _enabled: bool,
) -> bool {
    !app_locked && has_session_or_saved_creds
}

/// Return whether standard floating toast overlays may render (suppressed while locked).
pub(super) fn toast_overlay_allows_standard_toast(app_locked: bool) -> bool {
    !app_locked
}

/// Mask toast text and scrub file-reveal metadata while lock-screen notification hiding is active.
fn prepare_toast_payload(
    app_locked: bool,
    hide_notifications_when_locked: bool,
    raw: String,
    reveal_path: Option<String>,
) -> (String, Option<String>) {
    let masked = crate::app_lock::mask_toast_text(
        app_locked,
        hide_notifications_when_locked,
        "Thông báo mới",
        raw,
    );
    let safe_reveal = if app_locked && hide_notifications_when_locked {
        None
    } else {
        reveal_path
    };
    (masked, safe_reveal)
}

/// Return true only when an active call overlay represents a live call (not a closed error dialog).
fn is_live_active_call(call: Option<&ActiveCallOverlay>) -> bool {
    call.is_some_and(|c| c.error_reason.is_none())
}

/// Call states that end the lifecycle: the overlay must not outlive them.
pub(crate) fn call_state_is_terminal(state: &str) -> bool {
    matches!(
        state,
        "ended"
            | "free"
            | "rejected"
            | "busy"
            | "timeout"
            | "no_answer"
            | "unresponsive"
            | "failed"
            | "cancelled"
            | "canceled"
    )
}

/// Toast for a terminal state the user did not trigger, `None` for a normal hangup.
fn call_state_terminal_toast(state: &str) -> Option<&'static str> {
    matches!(state, "busy" | "timeout" | "no_answer" | "unresponsive")
        .then_some("Người nhận bận hoặc không phản hồi")
}

/// Toast for a server rejection code: `1..=5` mean busy, declined, interrupted or no answer.
fn call_rejected_toast(code: i64, reason: &str) -> Option<&'static str> {
    let reason = reason.to_lowercase();
    let busy = matches!(code, 1..=5)
        || reason.contains("bận")
        || reason.contains("từ chối")
        || reason.contains("không trả lời")
        || reason.contains("không phản hồi");
    busy.then(|| crate::call::call_failure_reason(code))
}

/// What an `IncomingCall` means for the overlay already on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IncomingCallAbsorb {
    /// No overlay for this call: open the normal ringing window.
    None,
    /// Repeated invite: keep the window and only adopt the media kind.
    Replay,
    /// Peer camera-on upgrade of a connected voice call: the engine waits for an answer.
    VideoUpgrade,
}

/// Absorbs a repeated or voice→video `IncomingCall` for the overlay already on screen:
/// one window keeps its lifecycle state and only the media kind is upgraded. A repeated
/// invite carries the call id the overlay already shows. A connected overlay with a
/// different id is adopted only when the event can be a voice→video upgrade (same
/// partner and group kind, video on, overlay still on audio and not ringing): the engine
/// sends no other `IncomingCall` for a call it already has, so anything else is a fresh
/// invite that must ring instead of being swallowed by a stale connected overlay.
fn absorb_incoming_call_replay(
    call: &mut ActiveCallOverlay,
    call_id: i64,
    caller_id: &str,
    is_video: bool,
    is_group: bool,
) -> IncomingCallAbsorb {
    if call.error_reason.is_some() {
        return IncomingCallAbsorb::None;
    }
    let same_call = call_id != 0 && call.call_id == call_id;
    let upgrade_peer = call_id != 0
        && is_video
        && !call.is_video
        && call.connected
        && !call.is_incoming_ringing
        && call.partner_id == caller_id
        && call.is_group == is_group;
    if !same_call && !upgrade_peer {
        return IncomingCallAbsorb::None;
    }
    call.call_id = call_id;
    if is_video {
        call.is_video = true;
    }
    if upgrade_peer {
        IncomingCallAbsorb::VideoUpgrade
    } else {
        IncomingCallAbsorb::Replay
    }
}

/// Whether an unabsorbed ringing invite must leave the connected overlay in place.
///
/// The engine sends `IncomingCall` for a call it already has only as a voice→video
/// upgrade (absorbed above), so an unabsorbed invite means the overlay missed its
/// terminal event. A connected overlay without a video stage is stale and is replaced by
/// the new invite; a video-stage overlay is kept only for a video invite, where a
/// leg-swap replay can carry a new call id that is indistinguishable from a new call here.
fn connected_overlay_keeps_invite(call: Option<&ActiveCallOverlay>, is_video: bool) -> bool {
    call.is_some_and(|c| c.connected && c.error_reason.is_none() && c.is_video && is_video)
}

/// The engine marks `video_upgrade_pending` and waits for an `AnswerCall`; the GUI
/// auto-acknowledges it with the camera off so the video media path switches without a
/// 402/407 or a MediaHandle restart. The user can enable the camera from the in-call dock.
fn video_upgrade_answer(call_id: i64) -> WorkerCmd {
    WorkerCmd::AnswerCall {
        accept: true,
        cam_start_off: true,
        call_id: call_id.to_string(),
    }
}

/// Pre-connect watchdog: a ringing/connecting call older than this is closed.
const CALL_CONNECT_WATCHDOG: Duration = Duration::from_secs(120);
/// Post-error linger: the rejection dialog stays readable but never hangs.
const CALL_ERROR_WATCHDOG: Duration = Duration::from_secs(30);

/// Watchdog deadline for an overlay phase, measured from its anchor. A live connected
/// call is never on the watchdog (see [`call_watchdog_keeps_live_call`]), so only the
/// pre-connect and post-error phases need a deadline.
fn call_watchdog_timeout(has_error: bool) -> Duration {
    if has_error {
        CALL_ERROR_WATCHDOG
    } else {
        CALL_CONNECT_WATCHDOG
    }
}

/// A genuinely connected call is never torn down by the watchdog: the engine or
/// the user ends it, so a missed terminal event cannot kill a live call.
fn call_watchdog_keeps_live_call(has_error: bool, connected: bool) -> bool {
    connected && !has_error
}

/// Whether a terminal state must leave a recently shown rejection dialog readable.
fn terminal_state_keeps_error_dialog(call: Option<&ActiveCallOverlay>) -> bool {
    call.is_some_and(|c| c.error_reason.is_some() && c.watchdog_elapsed() < CALL_ERROR_WATCHDOG)
}

/// Build OS reaction notification `(title, body, tag)` payloads, collapsing
/// into one masked banner when lock-screen notification hiding is active.
/// Each payload keeps its thread id as the click tag.
#[cfg(any(not(target_os = "windows"), test))]
fn reaction_os_notify_payloads(
    mask_notifications: bool,
    masked_reactions: &[(String, String, Option<String>, bool, String)],
) -> Vec<(String, String, Option<String>)> {
    if masked_reactions.is_empty() {
        return Vec::new();
    }
    if mask_notifications {
        let (title, body) = crate::app_lock::mask_notification_content(
            true,
            true,
            "",
            "",
            masked_reactions.len(),
        );
        let tag = masked_reactions
            .first()
            .map(|(tid, _, _, _, _)| tid.clone());
        vec![(title, body, tag)]
    } else {
        masked_reactions
            .iter()
            .map(|(tid, title, _, _, body)| {
                (title.clone(), body.clone(), Some(tid.clone()))
            })
            .collect()
    }
}

/// Right-side top-edge width reserved for title-bar control buttons in frameless resize hit-testing.
fn title_bar_controls_reserve_width(shows_lock_btn: bool) -> f32 {
    if shows_lock_btn {
        216.0
    } else {
        180.0
    }
}

#[derive(Clone, Debug)]
pub(super) struct MentionProfileSheet {
    pub uid: String,
    pub name: String,
    pub avatar: Option<String>,
    pub role_label: String,
    pub role_kind: String,
    pub thread_id: String,
    pub is_group_context: bool,
}

/// Sender avatar/name lookups for the open group chat.
///
/// Rebuilding them from every direct thread each frame is wasteful, so they are kept
/// until the cheap input version `(threads len, group id, member count)` changes.
#[derive(Default)]
pub(super) struct GroupSenderMaps {
    version: Option<u64>,
    avatars: std::sync::Arc<HashMap<String, String>>,
    names: std::sync::Arc<HashMap<String, String>>,
}

/// Debounce window for composer draft autosave: one store write per pause,
/// never one per keystroke.
const DRAFT_AUTOSAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(800);

/// Debounce state for the composer draft autosave.
#[derive(Default)]
struct DraftAutosaveState {
    /// Account the watched composer belongs to.
    account: String,
    /// Thread the watched composer belongs to.
    thread_id: String,
    /// Text last observed in the composer (change detector).
    observed_text: String,
    /// Reply reference last observed in the composer.
    observed_reply: String,
    /// Text last handed to the worker.
    saved_text: String,
    /// Reply reference last handed to the worker.
    saved_reply: String,
    /// Egui time (seconds) when the running debounce window expires; `None` while idle.
    deadline: Option<f64>,
}

impl DraftAutosaveState {
    /// Start watching a thread's composer with its current content already
    /// considered saved, so a thread switch never writes the loaded draft back.
    fn watching(account: String, thread_id: String, text: String, reply: String) -> Self {
        Self {
            account,
            thread_id,
            observed_text: text.clone(),
            observed_reply: reply.clone(),
            saved_text: text,
            saved_reply: reply,
            deadline: None,
        }
    }
}

pub struct ZaloGuiApp {
    dark_mode: bool,
    theme_dirty: bool,
    /// Whether the OS reduced-motion preference currently suppresses animations.
    os_reduced_motion_active: bool,
    cached_palette: ThemePalette,

    is_logged_in: bool,
    user_name: String,
    user_uin: String,
    active_account_epoch: u64,
    settings_pick_in_flight: bool,
    account_switch_in_flight: bool,
    user_avatar: Option<String>,
    /// UIN tài khoản đang dùng trước khi bấm "Thêm tài khoản mới" (#103):
    /// login screen hiện nút quay lại, Hủy → SwitchAccount về uin này.
    pub(crate) pending_add_account_uin: Option<String>,
    /// New incoming messages per inactive account, shown as badges in the account menu.
    pub(crate) background_unread: HashMap<String, usize>,
    /// Saved accounts listed in the account menu; refreshed when the menu opens so the
    /// directory scan stays off the per-frame path.
    pub(crate) account_menu_accounts: Vec<crate::account_manager::AccountProfile>,
    /// Cached flag indicating saved session credentials exist on disk, avoiding per-frame scans.
    has_saved_credentials_cached: bool,

    login_tab: LoginTab,
    phone_input: String,
    password_input: String,
    login_in_progress: bool,
    login_status_msg: String,
    /// Why an existing `session.json` could not be opened at startup (locked or
    /// unavailable OS keyring, foreign machine, corrupt vault). Rendered above
    /// the saved-account list so a failed restore never looks like "no session".
    saved_session_notice: Option<String>,

    qr_texture: Option<TextureHandle>,
    qr_blurred_texture: Option<TextureHandle>,
    qr_state: QrVisualState,
    qr_scanned_name: String,
    qr_expires_at_ui_time: Option<f64>,
    qr_timeout_secs: u64,
    qr_status: String,

    threads: Vec<Thread>,
    friend_ids: HashSet<String>,
    send2me_id: String,
    /// Event ledger for reaction counts (see `reactions::ReactionInbox`).
    reaction_inbox: crate::reactions::ReactionInbox,
    selected_thread_index: usize,
    thread_filter: ThreadFilter,
    search_query: String,
    /// Generation of the newest DB message search dispatched for the sidebar.
    search_generation: u64,
    /// Raw query that generation was sent for: a mismatch means the cached
    /// hits belong to an older query and must not be merged.
    search_sent_query: String,
    /// Query watched by the 500ms debounce before a search is dispatched.
    search_debounce_query: String,
    /// egui frame time (seconds) when `search_debounce_query` last changed.
    search_debounce_at: f64,
    /// egui frame time when the in-flight search was dispatched; `None` once
    /// its answer was applied. A command dropped by an IPC reconnect leaves it
    /// `Some`, so the sidebar can retry instead of waiting forever.
    search_dispatched_at: Option<f64>,
    /// Latest worker hits for `search_generation`, resolved against the
    /// live thread list when merged into the sidebar.
    search_db_hits: Vec<crate::ipc::SearchHit>,
    input_message: String,
    status_msg: String,
    pub(crate) voice_recorder: Option<crate::audio::VoiceRecorder>,

    replying_to: Option<ChatMessage>,
    forward_msg: Option<ChatMessage>,
    /// Multi-forward selection, kept in thread order (oldest first).
    multi_forward_selection: Vec<ChatMessage>,
    /// Thread the selection belongs to; a switch clears the selection.
    multi_forward_thread_id: String,
    /// Snapshot of the selection the forward modal acts on (empty = single forward).
    forward_batch: Vec<ChatMessage>,
    forward_filter: String,
    forward_tab: u8,
    forward_category: Option<String>,
    forward_selected_ids: Vec<String>,
    forward_note: String,
    mention_profile_sheet: Option<MentionProfileSheet>,
    /// (thread id, message id) whose reaction list is open.
    reactions_dialog: Option<(String, String)>,
    /// Selected reaction type tab in that dialog (None = all).
    reactions_tab: Option<i32>,
    filter_starred_only: bool,
    pub(crate) send_hd_original: bool,
    pub(crate) typing_map: HashMap<String, (String, std::time::Instant)>,
    active_call: Option<ActiveCallOverlay>,
    /// Call-sound decision state for single-process mode; in IPC mode
    /// the daemon owns call sounds (ADR 0005, D7 as amended).
    call_sound_tracker: crate::media::CallSoundTracker,
    image_viewer: Option<ImageViewerModal>,
    image_print_modal: Option<ImagePrintModal>,
    next_print_request_id: u64,
    next_copy_request_id: u64,
    photo_editor_loading: Option<PhotoEditorLoading>,
    next_photo_editor_request_id: u64,
    map_viewer: Option<MapViewerModal>,
    pub(crate) video_player: Option<VideoPlayerModal>,
    /// In-app video player session (local ffmpeg decode; see `video_playback`).
    pub(crate) video_playback: Option<video_playback::VideoPlayback>,

    info_drawer_open: bool,
    sidebar_collapsed: bool,
    last_sidebar_rail: bool,
    /// Sidebar list cache (query, filter, len, fingerprint, selected, indices, at).
    /// Avoids re-filter+sort (~1300 threads) every repaint (#135).
    thread_list_cache: crate::gui::workspace::ThreadListCache,
    /// LLM connection test result (transient, not persisted).
    llm_test_result: Option<String>,
    profile_menu_open: bool,
    sync_popover_open: bool,
    sync_btn_rect: Option<Rect>,
    /// "Xoá dữ liệu tin nhắn cục bộ" is pending confirmation (#21).
    wipe_confirm_open: bool,
    /// "Đăng xuất" is pending confirmation (#130).
    pub(crate) logout_confirm_open: bool,
    toast_notice: Option<(String, std::time::Instant)>,
    /// Saved file shown by the current toast's "Mở thư mục" button, if any.
    toast_reveal_path: Option<String>,
    /// Rich corner notification popup for incoming messages
    incoming_popup: Option<IncomingPopupState>,
    phone_modal_open: bool,
    phone_modal_input: String,
    phone_lookup_loading: bool,
    phone_lookup_result: Option<crate::chat::PhoneLookupResult>,
    phone_lookup_error: Option<String>,
    in_chat_search_open: bool,
    in_chat_search_query: String,
    in_chat_search_focus_pending: bool,
    /// Picker chọn thời gian tin nhắn tự xoá ở thread header (local-only).
    vanish_picker_open: bool,
    sticker_picker_open: bool,
    sticker_tab: StickerTab,
    sticker_picker_expanded: bool,
    sticker_emoji_category: usize,
    /// Local filter text for the emoji tab, matched against category names, keywords and glyphs.
    emoji_picker_filter: String,
    sticker_dock_scroll_delta: f32,
    sticker_picker_last_rect: Option<Rect>,
    sticker_textures: HashMap<String, TextureHandle>,
    texture_lru: crate::media_resources::ResourceLru,
    last_frame_textures: HashSet<String>,
    loading_stickers: HashSet<String>,
    /// Tracks sticker/avatar/thumb URLs that failed to download: `(attempts, last_failed_at)`.
    failed_stickers: HashMap<String, (u8, std::time::Instant)>,
    map_textures: HashMap<String, TextureHandle>,
    loading_maps: HashSet<String>,
    failed_maps: HashMap<String, String>,
    /// Decoded non-call textures queued for bounded per-frame GPU upload.
    pending_texture_uploads: VecDeque<(String, PendingTextureUpload)>,
    emoji_textures: HashMap<String, TextureHandle>,
    app_logo_texture: Option<TextureHandle>,
    sticker_store_packs: Vec<crate::chat::StickerPackInfo>,
    sticker_store_loading: bool,
    sticker_store_attempted: bool,
    sticker_store_filter: String,
    sticker_pack_items: HashMap<u64, Vec<crate::chat::StickerItem>>,
    loading_sticker_packs: HashSet<u64>,
    failed_sticker_packs: HashSet<u64>,
    pinned_sticker_packs: Vec<(u64, String)>,
    sticker_search_query: String,
    sticker_search_results: Vec<crate::chat::StickerItem>,
    sticker_search_loading: bool,
    last_sticker_search_dispatched: String,
    last_sticker_search_edit_at: std::time::Instant,
    gif_search_query: String,
    gif_search_results: Vec<crate::chat::GifItem>,
    gif_search_loading: bool,
    gif_search_offset: u32,
    last_gif_search_dispatched: String,
    last_gif_search_edit_at: std::time::Instant,
    gif_trending: Vec<crate::chat::GifItem>,
    gif_trending_loading: bool,
    gif_trending_offset: u32,
    gif_trending_attempted: bool,
    sticker_suggest_keywords: HashSet<String>,
    composer_sticker_cache: HashMap<String, Vec<crate::chat::StickerItem>>,
    composer_sticker_loading: HashSet<String>,
    dismissed_sticker_suggest_for: String,
    last_composer_text: String,
    last_composer_edit_at: std::time::Instant,
    composer_sticker_selected: Option<usize>,
    composer_mention_selected: usize,
    dismissed_mention_suggest_for: String,
    composer_focus_pending: bool,
    /// Emoji picked from the sticker picker's Emoji tab, inserted at the composer cursor.
    pending_emoji_insert: Option<String>,
    /// Composer attachment queue (paste, drop, pickers, screenshots), capped at
    /// [`attachments::MAX_PENDING_ATTACHMENTS`].
    pending_attachments: Vec<attachments::PendingAttachment>,
    unread_counts: HashMap<String, usize>,
    reaction_unread_counts: HashMap<String, usize>,
    /// Latest optimistic pin/mark-unread/hide op per flag: sequence, the exact
    /// pre-mutation state to restore when the mutation fails, and whether the
    /// success toast is suppressed because a bulk summary toast covers this op.
    thread_flag_pending: HashMap<(ThreadFlagKind, String), (u64, ThreadFlagPrev, bool)>,
    /// In-flight media-drawer page requests: `request_id` → drawer temp-state id.
    media_page_requests: HashMap<u64, egui::Id>,
    /// Message IDs that have already triggered an unread bump/notification in this session (#146).
    notified_msg_ids: HashSet<String>,
    /// `(uin, banner progress)`: persisted so replayed reactions do not re-banner.
    reaction_banner_mark: (String, crate::reactions::BannerMark),
    link_metadata_cache: HashMap<String, crate::chat::LinkMetadata>,
    loading_link_previews: HashSet<String>,
    /// Tin đang chờ dịch (translate_request_key) → disable menu Dịch.
    translate_pending: HashSet<String>,
    /// Generation mới nhất của mỗi request dịch → bỏ stale completion.
    translate_generation: HashMap<String, u64>,
    dismissed_link_preview_for: String,
    friend_status_map: HashMap<String, crate::chat::FriendshipStatus>,
    checking_friend_status: HashSet<String>,
    group_members_map: HashMap<String, Vec<crate::chat::SidebarMember>>,
    /// Sender avatar/name maps for the open group chat, rebuilt only when their cheap
    /// input version (thread count, group id, member count) changes.
    group_sender_maps: GroupSenderMaps,
    fetching_group_members: HashSet<String>,
    group_member_search: String,
    /// Group Workspace: ghi chú đang sửa theo thread (thread_id → text).
    group_note_drafts: HashMap<String, String>,
    /// Thread đã nạp ghi chú từ SQLite (tránh đọc lại mỗi frame).
    group_note_loaded: HashSet<String>,
    /// Lần sửa ghi chú cuối (thread_id → instant) để auto-save debounce ~1s.
    /// Giữ pending khi save fail → tick sau thử lại (không mất draft).
    group_note_edited_at: HashMap<String, std::time::Instant>,
    /// Mốc save fail gần nhất (thread_id → instant): debounce retry, tránh spam DB.
    group_note_save_retry_at: HashMap<String, std::time::Instant>,
    /// Trạng thái lưu ghi chú hiển thị dưới editor ("Đã lưu HH:MM" / "Đang lưu…").
    group_note_saved_label: HashMap<String, String>,
    /// Từ khóa mới đang nhập trong ô theo dõi (theo thread).
    group_watch_inputs: HashMap<String, String>,
    /// Cache keyword DB để render list (thread_id → keywords).
    group_watch_cache: HashMap<String, Vec<String>>,
    /// Stats nhóm đang hiển thị (thread_id → (fetched_at, stats)).
    group_stats_cache: HashMap<String, (std::time::Instant, crate::group_stats::GroupStats)>,
    /// Nhóm đang nạp note/watch async (tránh spawn trùng mỗi frame).
    group_note_loading: HashSet<String>,
    /// Nhóm nạp note/watch lỗi DB (thread_id → message): editor disable + nút thử lại.
    group_note_load_error: HashMap<String, String>,
    /// Nhóm đang tính stats async (tránh spawn trùng mỗi frame).
    group_stats_loading: HashSet<String>,
    /// Cached LLM-media privacy flag per group, loaded off the UI thread.
    group_privacy_cache: HashMap<String, bool>,
    /// Groups whose privacy flag load is in flight.
    group_privacy_loading: HashSet<String>,
    /// Toast tóm tắt nhóm chờ hiển thị sau khi vẽ xong workspace (tránh borrow ui).
    group_summary_pending: Option<String>,
    /// Nhảy tới tin khớp chờ thực hiện sau khi vẽ xong workspace.
    group_jump_pending: Option<(String, String)>,
    /// Scripts per-thread: tab drawer (0 = list, 1 = editor), script đang sửa, draft code.
    script_tab: usize,
    script_list_cache: HashMap<String, Vec<crate::thread_script::ThreadScript>>,
    script_logs_cache: HashMap<String, Vec<crate::thread_script::ScriptLog>>,
    script_loading_threads: HashSet<String>,
    script_editing_id: Option<i64>,
    script_name_draft: String,
    script_trigger_draft: String,
    script_arg_draft: String,
    script_code_draft: String,
    script_output: String,
    /// Pending confirmation before permanently deleting a thread (`(idx, tid, name, is_group, last_msg_id)`).
    pending_delete_thread: Option<(usize, String, String, bool, String)>,
    /// Pending confirmation before leaving a group (`(idx, group_id, group_name)`).
    pub(crate) pending_leave_group: Option<(usize, String, String)>,
    /// Group poll cards (session-only), keyed by poll id.
    polls: HashMap<String, PollCardState>,
    /// Poll creation draft while its modal is open.
    poll_create_draft: Option<PollCreateDraftState>,
    /// Xem trước tài liệu (session-only): msg_id → text đã trích.
    doc_previews: crate::mem_compact::CompressedTextCache,
    memory_compact_ticks: u32,
    /// Visual pages per document (`msg_id` → decoded pages); the worker decodes PNGs.
    doc_preview_blobs: crate::mem_compact::BoundedCache<String, DocPreviewPages>,
    doc_preview_thumbs: crate::mem_compact::BoundedCache<String, (TextureHandle, usize)>,
    /// Texture of the page shown in the document viewer: `(msg_id, page index, texture)`.
    doc_viewer_textures: Option<(String, usize, TextureHandle)>,
    /// msg_id đang tải xem trước (tránh gửi trùng mỗi frame).
    doc_preview_loading: HashSet<String>,
    /// Media URLs being saved to Downloads, so repeated clicks do not save duplicates.
    saving_media: HashSet<String>,
    /// Downloads-panel rows keyed by the download-manager id.
    pub(crate) downloads: HashMap<u64, DownloadRow>,
    /// msg_id xem trước lỗi (msg_id → message): hiện lỗi + cho thử lại.
    doc_preview_errors: HashMap<String, String>,
    /// Popup xem đầy đủ text tài liệu (msg_id, file_name, text).
    doc_viewer: Option<(String, String, String)>,
    /// Source URL carried alongside `doc_viewer` as `(msg_id, url)`.
    ///
    /// The `msg_id` guard makes a stale entry from a previous document
    /// harmless: the viewer only uses it when it matches the open document.
    /// Gallery paths set this from the media row URL; the viewer falls back
    /// to a RAM lookup by `msg_id` when it is absent.
    pub(crate) doc_viewer_source_url: Option<(String, String)>,
    /// Gallery document whose preview was requested and should auto-open the viewer on `DocPreviewReady`.
    pub(crate) pending_gallery_doc_preview: Option<String>,
    user_online_map: HashMap<String, (bool, String)>,
    allow_quit: bool,
    #[cfg(windows)]
    windows_tray: Option<windows_tray::Tray>,
    #[cfg(windows)]
    windows_quit_deadline_secs: Option<f64>,
    #[cfg(windows)]
    windows_quit_ready: bool,
    settings_modal_open: bool,
    backup_file: Option<std::path::PathBuf>,
    backup_key: zeroize::Zeroizing<String>,
    backup_operation: Option<std::sync::Arc<BackupOperation>>,
    backup_status: String,
    settings_tab: SettingsTab,
    storage_media_expanded: bool,
    notification_authorization: crate::native_notifications::AuthorizationState,
    settings: AppSettings,
    update_checking: bool,
    update_downloading: bool,
    update_progress: Option<(u64, u64)>,
    update_status: String,
    update_info: Option<UpdateCheckResult>,
    update_modal_open: bool,
    update_banner_dismissed: bool,
    last_notified_update_version: Option<String>,
    dev_mode: bool,
    /// Remote-client mode (ADR 0005): commands go to the daemon over IPC;
    /// tray/OS banners/script runner are gated off (see `ZaloGuiApp::new`).
    remote: bool,
    /// Monotonic epoch for daemon prefs syncs (the daemon drops stale ones).
    daemon_prefs_epoch: u64,
    /// Last prefs payload handed to the daemon (or applied locally); the
    /// per-frame diff compares against it.
    daemon_prefs_last_sent: Option<crate::ipc::DaemonPrefs>,
    /// Force the next prefs sync even if the payload is unchanged (startup:
    /// the daemon must get one sync right after attach).
    daemon_prefs_force: bool,
    dev_panel_open: bool,
    dev_tab: DevTab,
    selected_log: Option<LogEntry>,
    scanner_findings: Vec<ScanFinding>,
    feed_modal_open: bool,
    feed_modal_tab: FeedModalTab,
    feed_target_uid: String,
    feed_loading_profile: bool,
    feed_profile: Option<crate::feed::SocialUserProfile>,
    feed_profile_error: Option<String>,
    feed_loading_avatars: bool,
    feed_avatars: Vec<crate::feed::FeedMedia>,
    feed_avatars_error: Option<String>,
    feed_loading_timeline: bool,
    /// Last timeline sync error, kept apart from `feed_profile_error` so a failed feed load
    /// is not shown (or retried) as a failed profile fetch.
    feed_timeline_error: Option<String>,
    feed_items: Vec<crate::feed::FeedItem>,
    feed_friend_profiles: Vec<crate::feed::SocialUserProfile>,
    feed_search_query: String,
    feed_pkt_owner_id: String,
    feed_pkt_viewer_id: String,
    feed_pkt_tab: u32,
    feed_pkt_page: u32,
    feed_pkt_count: u32,
    contacts_view_open: bool,
    contacts_sub_tab: ContactsSubTab,
    contacts_search_query: String,
    /// Contact-card picker (composer attach menu): open flag, search text, and
    /// the selected `(contact_uid, display name)` pairs (capped at 9 by the UI).
    contact_card_picker_open: bool,
    contact_card_picker_search: String,
    contact_card_picker_selected: Vec<(String, String)>,
    schedule_modal_open: bool,
    schedule_custom_input: String,
    schedule_editing_id: Option<i64>,
    scheduled_items: Vec<crate::scheduler::ScheduledMessage>,
    phone_sync_progress: f32,
    phone_sync_status: String,
    phone_sync_last_report: Option<crate::history_sync::PhoneSyncReport>,
    /// Hộp "Đã lưu" toàn cục (WaveA2): modal + cache + draft ghi chú/hạn.
    pub(crate) saved_modal_open: bool,
    pub(crate) saved_items: Vec<crate::store::SavedItem>,
    /// True while a background saved-items reload is in flight.
    saved_items_refresh_inflight: bool,
    /// True while a background draft/reminder cache reload is in flight.
    draft_reminder_refresh_inflight: bool,
    pub(crate) saved_note_drafts: std::collections::HashMap<String, String>,
    pub(crate) saved_due_drafts: std::collections::HashMap<String, String>,
    /// Nháp composer theo hội thoại (WaveA1): thread_id → text. Persist SQLite bảng `drafts`.
    draft_map: HashMap<String, String>,
    /// reply_to đang treo theo hội thoại (WaveA1): thread_id → msg_id được trả lời.
    draft_reply_map: HashMap<String, String>,
    /// Thread đang có nháp (cache từ `list_draft_threads`, để vẽ badge "nháp") (WaveA1).
    draft_threads: HashSet<String>,
    /// Debounce state for the composer draft autosave.
    draft_autosave: DraftAutosaveState,
    /// Thread whose background draft read is in flight.
    draft_restore_inflight: Option<String>,
    /// Modal quản lý reminder + cache list (WaveA1).
    reminder_modal_open: bool,
    reminder_items: Vec<crate::store::ReminderItem>,
    /// Reminder tới giờ chờ click nhảy tới tin (toast click → QuoteJump) (WaveA1).
    reminder_due_pending: Vec<crate::store::ReminderItem>,
    /// Tin đang chọn nhắc (picker nhanh: thread_id, msg_id, preview) (WaveA1).
    remind_pick_msg: Option<(String, String, String)>,
    remind_custom_open: bool,
    remind_custom_input: String,
    /// Tin đang sửa (WaveA3): None = không sửa; Some = editor mở với text cũ.
    pub(crate) editing_message: Option<EditingMessage>,
    /// Lịch sử bản cũ đã nạp (msg_id → records) để vẽ modal (WaveA3).
    pub(crate) edit_history_cache: HashMap<String, Vec<crate::store::MessageEditRecord>>,
    /// Modal lịch sử sửa đang mở (msg_id, text hiện tại) (WaveA3).
    pub(crate) edit_history_open: Option<(String, String)>,
    /// Modal quản lý Chat Folders (WaveA3).
    pub(crate) folder_modal_open: bool,
    last_typing_sent_at: Option<(String, std::time::Instant)>,
    last_synced_icon_unread: Option<usize>,
    /// System-tray icon with an unread dot; `None` when the tray thread could not start.
    #[cfg(target_os = "linux")]
    tray: Option<tray::TrayHandle>,
    /// Whether the first frame opens the window maximized.
    /// A restored geometry supersedes it.
    maximize_on_start: bool,
    /// Changed window geometry waiting for its resize/move burst to settle
    /// before it is written to `app_settings.json` once.
    window_geometry_pending: Option<crate::background::WindowGeometry>,
    /// egui time (seconds) when `window_geometry_pending` last changed.
    window_geometry_changed_at: Option<f64>,
    /// Geometry capture stays off until this egui time so a just-applied
    /// restore rect becomes the capture baseline instead of a change.
    window_geometry_settle_until: f64,
    /// Whether the window was in background mode last frame: showing it again
    /// re-applies the persisted geometry instead of keeping the default size.
    window_was_in_background: bool,
    /// Whether the persisted geometry still has to be applied on the first frame.
    window_geometry_restore_pending: bool,
    /// Whether the user launched the app in background mode (`--hidden`):
    /// the window goes back to the background after a login.
    wants_background: bool,
    /// Frames still to keep a `--hidden` start's window hidden; 0 otherwise.
    hidden_start_frames: u8,
    /// Whether the `first_frame` startup-trace milestone was already emitted.
    /// The mark lives in the first `update_frame`, not in app construction
    /// (which runs before startup ingest and would understate the timeline).
    first_frame_traced: bool,
    event_rx: Receiver<GuiEvent>,
    event_tx: Sender<GuiEvent>,
    /// Bounded handoff to the background call-video decoder (remote viewer).
    call_video_tx: std::sync::mpsc::SyncSender<CallVideoAu>,
    /// (thread id, number of newest bubbles rendered) — see `CHAT_RENDER_STEP`.
    chat_render_window: (String, usize),
    local_history_request: Option<LocalHistoryRequest>,
    local_history_sequence: u64,
    local_history_failed: bool,
    quote_jump: Option<QuoteJump>,
    /// Pinned-strip cycle for the open thread: `(thread id, offset from the newest pin)`.
    pinned_strip_cursor: (String, usize),
    /// Last pinned-board refresh attempt per thread (egui seconds), bounded by
    /// `BOARD_PINS_REFRESH_INTERVAL`.
    last_board_pins_refresh: Option<(String, f64)>,
    /// Twemoji textures painted over emoji glyphs at the end of each frame.
    color_emoji: color_emoji::ColorEmoji,
    ime_active: bool,
    ime_just_committed: bool,
    ime_is_cjk: bool,
    history_reached_start: HashSet<String>,
    /// Threads whose initial auto-hydration completed successfully; prevents repeated SQLite/HTTP work on 1-1 DMs.
    hydrated_threads: HashSet<String>,
    /// Threads with an in-flight auto-hydration request awaiting worker completion.
    hydrating_threads: HashSet<String>,
    /// Threads whose vanish timer was explicitly disabled by the user in this session;
    /// prevents stale in-flight history snapshots from re-enabling the timer during merge.
    vanish_user_disabled: HashSet<String>,
    force_scroll_to_bottom: bool,
    #[cfg(target_os = "windows")]
    win_hwnd: usize,
    #[cfg(target_os = "windows")]
    win_maximized: bool,
    #[cfg(target_os = "windows")]
    win_restore_rect: Option<WinRect>,
    #[cfg(target_os = "windows")]
    win_resize_drag: Option<WinResizeDrag>,
    /// Persisted application lock configuration loaded from `app_lock.json`.
    pub(super) app_lock_config: crate::app_lock::AppLockConfig,
    /// Whether the lock screen gate currently hides workspace and login content.
    pub(super) app_locked: bool,
    /// Live mirror of `app_locked` shared with the embedded REST/MCP server worker,
    /// so App Lock lock/unlock gates or reopens those surfaces without a restart.
    pub(super) app_locked_shared: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Ephemeral UI state for passcode entry, activity tracking, and settings drafts.
    pub(super) app_lock_ui: AppLockUiState,
    pub(super) unlocked_hidden_threads: HashSet<String>,
    pub(super) hidden_pin_modal: Option<HiddenPinModalState>,
    pub(super) hidden_pin_search_cache: (String, bool),
    /// Per-account archived ("Khác") membership, version, and optimistic rollback baselines.
    pub(super) archived_state: crate::chat::ArchivedMembershipState,
    /// Monotonic local revision bumped on every archived-set mutation to bust sidebar cache.
    pub(super) archived_ui_rev: u64,
    /// Optimistic toggle state for `split_priority_inbox` with separate server-confirmed baseline.
    pub(super) split_priority_state: crate::chat::SplitPriorityOptimisticState,
}

#[derive(Clone, Debug)]
pub(super) enum HiddenPinAction {
    Setup,
    Change,
    Disable,
    ResetAll,
    UnlockThread {
        idx: usize,
        thread_id: String,
        is_group: bool,
    },
    UnhideThread {
        thread_id: String,
        is_group: bool,
    },
}

#[derive(Clone, Debug)]
pub(super) struct HiddenPinModalState {
    pub(super) action: HiddenPinAction,
    pub(super) current_pin: String,
    pub(super) new_pin: String,
    pub(super) confirm_pin: String,
    pub(super) error: Option<String>,
    pub(super) focus_pending: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum LoginTab {
    QrCode,
    Password,
}

#[derive(Debug, PartialEq, Eq)]
enum DevTab {
    Logs,
    Scanner,
    CryptoState,
}

/// Every user-visible string in `threads` (names + message bodies), for font coverage checks.
fn thread_texts(threads: &[Thread]) -> impl Iterator<Item = &str> {
    threads.iter().flat_map(|t| {
        std::iter::once(t.name.as_str()).chain(t.messages.iter().map(|m| m.text.as_str()))
    })
}

/// Whether the window is hidden and the app is running in the background.
///
/// A module static rather than an app field because the show paths (the tray
/// menu, and a second launch waking this one) only hold an `egui::Context`.
static BACKGROUND_MODE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Conversation a notification asked this launch to open, if any.
static PENDING_OPEN_THREAD: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// Ask the GUI to open `thread_id` once its thread list contains it.
pub fn request_open_thread(thread_id: String) {
    *PENDING_OPEN_THREAD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(thread_id);
}

/// Messages kept per thread while the window is hidden.
///
/// The normal cap keeps a lot of history ready for scrolling; with no window
/// there is nothing to scroll, and the rest reloads from SQLite on demand.
const HIDDEN_THREAD_MESSAGE_CAP: usize = 24;

/// How many frames a `--hidden` start keeps hiding the window for.
///
/// eframe shows the window itself once the first frame is painted, and it
/// draws before it applies that frame's viewport commands, so one hide is
/// overridden; it is re-sent for a few frames to win.
const HIDDEN_START_FRAMES: u8 = 3;

/// Seconds a resize/move burst must settle before its geometry is saved once.
///
/// The write goes through the existing settings store (`AppSettings::save`),
/// never per resize event; a save-on-close backstop covers a burst cut short
/// by quitting.
const WINDOW_GEOMETRY_SAVE_DEBOUNCE: f64 = 0.5;

/// Seconds after a geometry restore during which capture stays off, so the
/// asynchronously applied viewport rect is not mistaken for a user change.
const WINDOW_GEOMETRY_RESTORE_SETTLE: f64 = 1.0;

/// Whether the window is hidden right now.
pub(crate) fn in_background_mode() -> bool {
    BACKGROUND_MODE.load(std::sync::atomic::Ordering::Acquire)
}

/// Hide the window and keep running in the background.
///
/// The hide goes first so the window is already unmapped when it is resized;
/// then the window shrinks to [`crate::background::HIDDEN_WINDOW_SIZE`], because
/// everything sized after the window shrinks with it, which is most of what a
/// background instance can give back. It is un-maximized too, or the window
/// manager keeps the maximized size.
pub(crate) fn enter_background_mode(ctx: &egui::Context) {
    BACKGROUND_MODE.store(true, std::sync::atomic::Ordering::Release);
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(
        crate::background::HIDDEN_WINDOW_SIZE.into(),
    ));
    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
        crate::background::HIDDEN_WINDOW_SIZE.into(),
    ));
    ctx.request_repaint();
}

/// Bring the window back on screen at its normal size.
pub fn leave_background_mode(ctx: &egui::Context) {
    BACKGROUND_MODE.store(false, std::sync::atomic::Ordering::Release);
    ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(
        crate::background::RESTORE_MIN_WINDOW_SIZE.into(),
    ));
    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(
        crate::background::RESTORE_WINDOW_SIZE.into(),
    ));
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    // X11 drops maximize for an unmapped window, so send it while showing it.
    #[cfg(not(windows))]
    ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.request_repaint();
}

impl ZaloGuiApp {
    /// Open the conversation a notification asked for, once it is loaded.
    ///
    /// The request can arrive before the thread list does (a launch from a
    /// notification starts with an empty list), so it is kept until the thread
    /// exists instead of being dropped.
    fn open_pending_thread(&mut self, ctx: &egui::Context) {
        let pending = PENDING_OPEN_THREAD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(thread_id) = pending else {
            return;
        };
        let Some(index) = self.threads.iter().position(|t| t.id == thread_id) else {
            return;
        };
        *PENDING_OPEN_THREAD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.selected_thread_index = index;
        self.force_scroll_to_bottom = true;
        leave_background_mode(ctx);
    }

    pub fn new(
        cc: &eframe::CreationContext<'_>,
        mut session: Session,
        dev_mode: bool,
        initial_threads: Vec<Thread>,
        start_hidden: bool,
        remote: bool,
        saved_session_notice: Option<String>,
    ) -> Self {
        // A hidden launch without a session shows the window (QR login is the only way in); a remote viewer has no local session but still starts hidden.
        let hide_start = start_hidden
            && (remote || (session.login.is_some() && !session.is_expired_marked()));
        let hidden_start_frames = if hide_start {
            enter_background_mode(&cc.egui_ctx);
            HIDDEN_START_FRAMES
        } else {
            0
        };
        let mut loaded_settings = AppSettings::load();
        let stored_window_geometry = loaded_settings
            .window_geometry
            .filter(|geom| geom.is_sane());
        let maximize_on_start =
            !hide_start && !cfg!(target_os = "windows") && stored_window_geometry.is_none();
        let window_geometry_restore_pending = stored_window_geometry.is_some() && !hide_start;
        setup_custom_fonts_with_choice(&cc.egui_ctx, &loaded_settings.font_family);
        let safe_scale = loaded_settings.normalized_font_scale();
        cc.egui_ctx.set_zoom_factor(safe_scale);
        if session.proxy_url.is_none() && !loaded_settings.proxy_url.trim().is_empty() {
            let _ = session.set_proxy(Some(&loaded_settings.proxy_url));
        } else if let Some(ref p) = session.proxy_url {
            if loaded_settings.proxy_url.trim().is_empty() {
                loaded_settings.proxy_url = p.clone();
            }
        }
        crate::media::set_selected_mic_device(&loaded_settings.selected_mic_device);
        crate::media::set_selected_camera_device(&loaded_settings.selected_camera_device);
        crate::media::set_mic_gain_percent(loaded_settings.mic_gain_percent);
        crate::session::set_privacy_blocker(
            loaded_settings.block_typing,
            loaded_settings.block_delivered,
            loaded_settings.block_seen,
        );
        let repaint_ctx = cc.egui_ctx.clone();
        crate::os_theme::set_change_callback(Box::new(move || repaint_ctx.request_repaint()));
        let dark_mode = resolve_dark_mode(&loaded_settings.theme_mode, &cc.egui_ctx);
        let mut initial_palette = ThemePalette::load_with_custom_override(dark_mode);
        initial_palette.apply_custom_colors(
            loaded_settings.custom_primary_color.as_deref(),
            loaded_settings.custom_accent_color.as_deref(),
            loaded_settings.custom_bubble_out_bg.as_deref(),
            loaded_settings.custom_bubble_in_bg.as_deref(),
        );
        initial_palette.apply_to_ctx_with_anim(
            &cc.egui_ctx,
            loaded_settings.animations_enabled,
            loaded_settings.normalized_animation_speed(),
        );

        let (tx, rx) = channel();
        let (call_video_tx, call_video_rx) =
            std::sync::mpsc::sync_channel::<CallVideoAu>(CALL_VIDEO_DECODE_QUEUE);
        if remote {
            let call_video_events = tx.clone();
            std::thread::spawn(move || run_call_video_decoder(call_video_rx, call_video_events));
        }

        // A session the server already refused jumps straight to the login prompt (#21).
        let is_logged_in = session.login.is_some() && !session.is_expired_marked();
        let (user_name, user_uin, user_avatar) = session
            .login
            .as_ref()
            .map(|l| {
                (
                    l.display_name.clone(),
                    l.uin.clone(),
                    if l.avatar.is_empty() {
                        None
                    } else {
                        Some(l.avatar.clone())
                    },
                )
            })
            .unwrap_or_default();

        // Media written from the first frame on must land in this account's cache.
        crate::account_manager::set_active_uin(&user_uin);
        let active_account_epoch = crate::account_manager::account_epoch();
        loaded_settings.split_priority_inbox = crate::chat::resolve_split_priority_inbox_for_uin(
            is_logged_in.then_some(user_uin.as_str()),
            &loaded_settings.split_priority_inbox_by_uin,
        );
        let now_ts = crate::login::unix_now() as i64;
        loaded_settings.switch_account_preferences(None, &user_uin, now_ts);
        set_backup_media_scope(&user_uin);

        let mut send2me_id = String::new();
        let mut threads = initial_threads;
        if let Some(li) = session.login.as_ref() {
            send2me_id = li.send2me_id.clone();
            if !li.send2me_id.is_empty() {
                for t in threads.iter_mut() {
                    if !t.is_group && t.name.contains("Cloud của tôi") {
                        t.id = li.send2me_id.clone();
                    }
                }
            }
        }
        let friend_ids: HashSet<String> = threads
            .iter()
            .filter(|t| !t.is_group && t.presentation.is_friend == Some(true))
            .map(|t| t.id.clone())
            .collect();
        crate::unread::reconcile_muted_threads_with_threads(
            &mut loaded_settings.muted_threads,
            &threads,
            now_ts,
        );
        crate::chat::apply_pinned_threads(&mut threads, &loaded_settings.pinned_threads);
        for t in threads.iter_mut() {
            crate::unread::apply_muted_settings_to_thread(
                &loaded_settings.muted_threads,
                t,
                now_ts,
            );
        }
        crate::chat::deduplicate_threads(&mut threads, None);
        if let Ok(mut watch) = VANISH_THREADS.lock() {
            *watch = (
                user_uin.clone(),
                active_account_epoch,
                threads
                    .iter()
                    .filter(|t| t.vanish.as_ref().is_some_and(|v| v.enabled()))
                    .map(|t| t.id.clone())
                    .collect(),
            );
        }
        let selected_thread_index =
            startup_selected_thread_index(&threads, &loaded_settings.hidden_threads).unwrap_or(0);
        let startup_sched_db = crate::store::db_path_for_account(&user_uin);
        let cfg_res = crate::app_lock::AppLockConfig::load_default();
        let has_creds = crate::account_manager::has_any_saved_credentials();
        let (start_locked, corrupted) =
            crate::app_lock::should_lock_on_startup(&cfg_res, has_creds);
        let app_lock_config = cfg_res.ok().flatten().unwrap_or_default();
        worker::set_idle_lock_timeout_secs(if app_lock_config.enabled {
            app_lock_config.idle_timeout_secs
        } else {
            0
        });

        let app = Self {
            dark_mode,
            theme_dirty: false,
            os_reduced_motion_active: false,
            cached_palette: initial_palette,
            is_logged_in,
            user_name,
            user_uin,
            active_account_epoch,
            settings_pick_in_flight: false,
            account_switch_in_flight: false,
            user_avatar,
            pending_add_account_uin: None,
            background_unread: HashMap::new(),
            account_menu_accounts: Vec::new(),
            has_saved_credentials_cached: has_creds,
            login_tab: LoginTab::QrCode,
            phone_input: String::new(),
            password_input: String::new(),
            login_in_progress: false,
            login_status_msg: String::new(),
            saved_session_notice,
            qr_texture: None,
            qr_blurred_texture: None,
            qr_state: QrVisualState::Loading,
            qr_scanned_name: String::new(),
            qr_expires_at_ui_time: None,
            qr_timeout_secs: 180,
            qr_status: "Đang tạo mã QR đăng nhập…".into(),
            threads,
            friend_ids,
            send2me_id,
            reaction_inbox: crate::reactions::ReactionInbox::default(),

            selected_thread_index,            thread_filter: ThreadFilter::All,
            search_query: String::new(),
            search_generation: 0,
            search_sent_query: String::new(),
            search_debounce_query: String::new(),
            search_debounce_at: 0.0,
            search_dispatched_at: None,
            search_db_hits: Vec::new(),
            input_message: String::new(),
            voice_recorder: None,
            replying_to: None,
            forward_msg: None,
            multi_forward_selection: Vec::new(),
            multi_forward_thread_id: String::new(),
            forward_batch: Vec::new(),
            forward_filter: String::new(),
            forward_tab: 0,
            forward_category: None,
            forward_selected_ids: Vec::new(),
            forward_note: String::new(),
            mention_profile_sheet: None,
            reactions_dialog: None,
            reactions_tab: None,
            filter_starred_only: false,
            send_hd_original: true,
            typing_map: HashMap::new(),
            active_call: None,
            call_sound_tracker: crate::media::CallSoundTracker::new(),
            image_viewer: None,
            image_print_modal: None,
            next_print_request_id: 0,
            next_copy_request_id: 0,
            photo_editor_loading: None,
            next_photo_editor_request_id: 0,
            map_viewer: None,
            video_player: None,
            video_playback: None,
            status_msg: "Trực tuyến · Sẵn sàng".into(),
            info_drawer_open: loaded_settings.info_drawer_open,
            sidebar_collapsed: false,
            last_sidebar_rail: false,
            thread_list_cache: None,
            llm_test_result: None,
            profile_menu_open: false,
            sync_popover_open: false,
            sync_btn_rect: None,
            wipe_confirm_open: false,
            logout_confirm_open: false,
            toast_notice: None,
            toast_reveal_path: None,
            incoming_popup: None,
            phone_modal_open: false,
            phone_modal_input: String::new(),
            phone_lookup_loading: false,
            phone_lookup_result: None,
            phone_lookup_error: None,
            in_chat_search_open: false,
            in_chat_search_query: String::new(),
            in_chat_search_focus_pending: false,
            vanish_picker_open: false,
            sticker_picker_open: false,
            sticker_tab: StickerTab::Popular,
            sticker_picker_expanded: false,
            sticker_emoji_category: 0,
            emoji_picker_filter: String::new(),
            sticker_dock_scroll_delta: 0.0,
            sticker_picker_last_rect: None,
            pending_emoji_insert: None,
            sticker_textures: HashMap::new(),
            texture_lru: crate::media_resources::ResourceLru::new(24 * 1024 * 1024),
            last_frame_textures: HashSet::new(),
            loading_stickers: HashSet::new(),
            failed_stickers: HashMap::new(),
            map_textures: HashMap::new(),
            loading_maps: HashSet::new(),
            failed_maps: HashMap::new(),
            pending_texture_uploads: VecDeque::new(),
            emoji_textures: load_default_emoji_textures(&cc.egui_ctx),
            app_logo_texture: load_app_logo_texture(&cc.egui_ctx),
            sticker_store_packs: Vec::new(),
            sticker_store_loading: false,
            sticker_store_attempted: false,
            sticker_store_filter: String::new(),
            sticker_pack_items: FEATURED_PACK_TABS
                .iter()
                .filter_map(|&(cid, _)| builtin_pack_stickers(cid).map(|items| (cid, items)))
                .collect(),
            loading_sticker_packs: HashSet::new(),
            failed_sticker_packs: HashSet::new(),
            pinned_sticker_packs: FEATURED_PACK_TABS
                .iter()
                .map(|&(cid, title)| (cid, title.to_string()))
                .collect(),
            sticker_search_query: String::new(),
            sticker_search_results: Vec::new(),
            sticker_search_loading: false,
            last_sticker_search_dispatched: String::new(),
            last_sticker_search_edit_at: std::time::Instant::now(),
            gif_search_query: String::new(),
            gif_search_results: Vec::new(),
            gif_search_loading: false,
            gif_search_offset: 0,
            last_gif_search_dispatched: String::new(),
            last_gif_search_edit_at: std::time::Instant::now(),
            gif_trending: Vec::new(),
            gif_trending_loading: false,
            gif_trending_offset: 0,
            gif_trending_attempted: false,
            sticker_suggest_keywords: HashSet::new(),
            composer_sticker_cache: HashMap::new(),
            composer_sticker_loading: HashSet::new(),
            dismissed_sticker_suggest_for: String::new(),
            last_composer_text: String::new(),
            last_composer_edit_at: std::time::Instant::now(),
            composer_sticker_selected: None,
            composer_mention_selected: 0,
            dismissed_mention_suggest_for: String::new(),
            composer_focus_pending: false,
            pending_attachments: Vec::new(),
            unread_counts: HashMap::new(),
            reaction_unread_counts: HashMap::new(),
            thread_flag_pending: HashMap::new(),
            media_page_requests: HashMap::new(),
            notified_msg_ids: HashSet::new(),
            reaction_banner_mark: (String::new(), Default::default()),
            link_metadata_cache: HashMap::new(),
            loading_link_previews: HashSet::new(),
            translate_pending: HashSet::new(),
            translate_generation: HashMap::new(),
            dismissed_link_preview_for: String::new(),
            friend_status_map: HashMap::new(),
            checking_friend_status: HashSet::new(),
            group_members_map: HashMap::new(),
            group_sender_maps: GroupSenderMaps::default(),
            fetching_group_members: HashSet::new(),
            group_member_search: String::new(),
            group_note_drafts: HashMap::new(),
            group_note_loaded: HashSet::new(),
            group_note_edited_at: HashMap::new(),
            group_note_save_retry_at: HashMap::new(),
            group_note_saved_label: HashMap::new(),
            group_watch_inputs: HashMap::new(),
            group_watch_cache: HashMap::new(),
            group_stats_cache: HashMap::new(),
            group_note_loading: HashSet::new(),
            group_note_load_error: HashMap::new(),
            group_stats_loading: HashSet::new(),
            group_privacy_cache: HashMap::new(),
            group_privacy_loading: HashSet::new(),
            group_summary_pending: None,
            group_jump_pending: None,
            script_tab: 0,
            script_list_cache: HashMap::new(),
            script_logs_cache: HashMap::new(),
            script_loading_threads: HashSet::new(),
            script_editing_id: None,
            script_name_draft: String::new(),
            script_trigger_draft: "manual".to_string(),
            script_arg_draft: String::new(),
            script_code_draft: String::new(),
            script_output: String::new(),
            pending_delete_thread: None,
            pending_leave_group: None,
            polls: HashMap::new(),
            poll_create_draft: None,
            doc_previews: crate::mem_compact::CompressedTextCache::new(32, 1024 * 1024),
            memory_compact_ticks: 0,
            doc_preview_blobs: crate::mem_compact::BoundedCache::new(2, 32 * 1024 * 1024),
            doc_preview_thumbs: crate::mem_compact::BoundedCache::new(6, 3 * 1024 * 1024),
            doc_viewer_textures: None,
            doc_preview_loading: HashSet::new(),
            saving_media: HashSet::new(),
            downloads: HashMap::new(),
            doc_preview_errors: HashMap::new(),
            doc_viewer: None,
            doc_viewer_source_url: None,
            pending_gallery_doc_preview: None,
            user_online_map: HashMap::new(),
            allow_quit: false,
            #[cfg(windows)]
            windows_tray: None,
            #[cfg(windows)]
            windows_quit_deadline_secs: None,
            #[cfg(windows)]
            windows_quit_ready: false,
            settings_modal_open: false,
            backup_file: None,
            backup_key: zeroize::Zeroizing::new(String::new()),
            backup_operation: None,
            backup_status: String::new(),
            settings_tab: SettingsTab::General,
            storage_media_expanded: false,
            notification_authorization: Default::default(),
            settings: loaded_settings,
            update_checking: false,
            update_downloading: false,
            update_progress: None,
            update_status: String::new(),
            update_info: None,
            update_modal_open: false,
            update_banner_dismissed: false,
            last_notified_update_version: None,
            dev_mode,
            remote,
            daemon_prefs_epoch: 0,
            daemon_prefs_last_sent: None,
            daemon_prefs_force: true,
            dev_panel_open: false,
            dev_tab: DevTab::Logs,
            selected_log: None,
            scanner_findings: Vec::new(),
            feed_modal_open: false,
            feed_modal_tab: FeedModalTab::Profile,
            feed_target_uid: String::new(),
            feed_loading_profile: false,
            feed_profile: None,
            feed_profile_error: None,
            feed_loading_avatars: false,
            feed_avatars: Vec::new(),
            feed_avatars_error: None,
            feed_loading_timeline: false,
            feed_timeline_error: None,
            feed_items: Vec::new(),
            feed_friend_profiles: Vec::new(),
            feed_search_query: String::new(),
            feed_pkt_owner_id: String::new(),
            feed_pkt_viewer_id: String::new(),
            feed_pkt_tab: 0,
            feed_pkt_page: 1,
            feed_pkt_count: 20,
            contacts_view_open: false,
            contacts_sub_tab: ContactsSubTab::Friends,
            contacts_search_query: String::new(),
            contact_card_picker_open: false,
            contact_card_picker_search: String::new(),
            contact_card_picker_selected: Vec::new(),
            schedule_modal_open: false,
            schedule_custom_input: String::new(),
            schedule_editing_id: None,
            scheduled_items: crate::scheduler::list_pending_scheduled(&startup_sched_db, None)
                .unwrap_or_default(),
            phone_sync_progress: 0.0,
            phone_sync_status: String::new(),
            phone_sync_last_report: None,
            saved_modal_open: false,
            saved_items: Vec::new(),
            saved_items_refresh_inflight: false,
            draft_reminder_refresh_inflight: false,
            saved_note_drafts: std::collections::HashMap::new(),
            saved_due_drafts: std::collections::HashMap::new(),
            draft_map: HashMap::new(),
            draft_reply_map: HashMap::new(),
            draft_threads: HashSet::new(),
            draft_autosave: DraftAutosaveState::default(),
            draft_restore_inflight: None,
            reminder_modal_open: false,
            reminder_items: Vec::new(),
            reminder_due_pending: Vec::new(),
            remind_pick_msg: None,
            remind_custom_open: false,
            remind_custom_input: String::new(),
            editing_message: None,
            edit_history_cache: HashMap::new(),
            edit_history_open: None,
            folder_modal_open: false,
            last_typing_sent_at: None,
            last_synced_icon_unread: None,
            #[cfg(target_os = "linux")]
            // Remote: the daemon owns the tray; a second one would double-notify (ADR 0005 D7/D11).
            tray: if remote {
                None
            } else {
                tray::spawn(cc.egui_ctx.clone())
            },
            maximize_on_start,
            window_geometry_pending: None,
            window_geometry_changed_at: None,
            window_geometry_settle_until: 0.0,
            window_was_in_background: hide_start,
            window_geometry_restore_pending,
            wants_background: start_hidden,
            hidden_start_frames,
            first_frame_traced: false,
            event_rx: rx,
            event_tx: tx.clone(),
            call_video_tx,
            chat_render_window: (String::new(), CHAT_RENDER_STEP),
            local_history_request: None,
            local_history_sequence: 0,
            local_history_failed: false,
            quote_jump: None,
            pinned_strip_cursor: (String::new(), 0),
            last_board_pins_refresh: None,
            color_emoji: Default::default(),
            ime_active: false,
            ime_just_committed: false,
            ime_is_cjk: false,
            history_reached_start: HashSet::new(),
            hydrated_threads: HashSet::new(),
            hydrating_threads: HashSet::new(),
            vanish_user_disabled: HashSet::new(),
            force_scroll_to_bottom: false,
            #[cfg(target_os = "windows")]
            win_hwnd: {
                let hwnd = win32_frameless::find_window_hwnd();
                let _ = win32_frameless::install_frameless_subclass(hwnd);
                hwnd
            },
            #[cfg(target_os = "windows")]
            win_maximized: false,
            #[cfg(target_os = "windows")]
            win_restore_rect: None,
            #[cfg(target_os = "windows")]
            win_resize_drag: None,
            app_lock_config,
            app_locked: start_locked,
            app_locked_shared: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                start_locked,
            )),
            app_lock_ui: AppLockUiState {
                focus_requested: start_locked,
                corrupted_config: corrupted,
                ..Default::default()
            },
            unlocked_hidden_threads: HashSet::new(),
            hidden_pin_modal: None,
            hidden_pin_search_cache: (String::new(), false),
            archived_state: crate::chat::ArchivedMembershipState::default(),
            archived_ui_rev: 0,
            split_priority_state: crate::chat::SplitPriorityOptimisticState::default(),
        };
        let mut app = app;
        #[cfg(target_os = "linux")]
        if !remote {
            // Notification clicks restore the window and open the thread; remote mode registers no callback (the daemon forwards clicks, ADR 0005 D7/D11).
            let ctx = cc.egui_ctx.clone();
            crate::os_notify::set_open_callback(move |tag| {
                if let Some(tag) = tag {
                    request_open_thread(tag);
                }
                leave_background_mode(&ctx);
            });
        }
        let _ = app.reload_custom_sticker_packs();

        if let Ok(exe_path) = std::env::current_exe() {
            let old_path = exe_path.with_extension("exe.old");
            let _ = std::fs::remove_file(&old_path);
            let old_unix = exe_path.with_extension("old");
            let _ = std::fs::remove_file(&old_unix);
        }

        app.publish_known_threads();
        let gui_tx = GuiTx {
            tx,
            ctx: cc.egui_ctx.clone(),
        };
        #[cfg(windows)]
        worker::start_settings_writer(&gui_tx);
        worker::set_receive_beta_updates(app.settings.receive_beta_updates);
        if remote {
            // ADR 0005 D5/D7: remote mode runs no in-process worker or banners; commands
            // go to the daemon via `ipc_client`. The Windows settings writer stays GUI-owned.
            crate::os_notify::set_os_banners_suppressed(true);
            ipc_client::install(gui_tx.clone(), cc.egui_ctx.clone());
        } else {
            spawn_session_worker(
                session,
                gui_tx,
                cc.egui_ctx.clone(),
                app.app_locked_shared.clone(),
            );
        }
        app.sync_daemon_prefs();
        ensure_cjk_font(&cc.egui_ctx, thread_texts(&app.threads));

        if !remote {
            if let Some(wtx) = WORKER_TX.get() {
                if is_logged_in {
                    let _ = wtx.send(WorkerCmd::RefreshThreads);
                } else {
                    let _ = wtx.send(WorkerCmd::RequestQr);
                }
                let _ = wtx.send(WorkerCmd::CheckForUpdates { silent: true });
            }
        }
        app
    }
}

/// Apply an authoritative server mute snapshot to `muted_threads` and all open threads,
/// matching group and DM ID prefixes consistently.
pub(crate) fn apply_mute_snapshot_to_state(
    muted_threads: &mut HashMap<String, i64>,
    threads: &mut [Thread],
    mut mute_map: HashMap<String, i64>,
    now_ts: i64,
) {
    crate::unread::normalize_muted_threads(&mut mute_map, now_ts);
    *muted_threads = mute_map;
    for t in threads {
        if let Some(until) =
            crate::unread::active_mute_until(muted_threads, &t.id, t.is_group, now_ts)
        {
            t.presentation.muted = true;
            t.unread.muted = true;
            t.unread.muted_until = (until > 0).then_some(until);
        } else {
            t.presentation.muted = false;
            t.unread.muted = false;
            t.unread.muted_until = None;
        }
        t.unread.settings_fresh = true;
        t.unread.fresh = true;
    }
}

/// Apply real-time mute/unmute control events to `muted_threads` and matching threads.
pub(crate) fn apply_mute_events_to_state(
    muted_threads: &mut HashMap<String, i64>,
    threads: &mut [Thread],
    events: Vec<crate::chat::MuteControlEvent>,
) -> bool {
    let mut changed = false;
    for ev in events {
        if ev.muted {
            let until_val = ev
                .settings_until
                .unwrap_or_else(|| ev.muted_until.unwrap_or(-1));
            crate::unread::set_muted_thread(muted_threads, &ev.thread_id, ev.is_group, until_val);
        } else {
            crate::unread::clear_muted_thread(muted_threads, &ev.thread_id, ev.is_group);
        }
        for t in threads.iter_mut().filter(|t| {
            t.is_group == ev.is_group
                && crate::unread::mute_key_matches(&ev.thread_id, &t.id, t.is_group)
        }) {
            t.presentation.muted = ev.muted;
            t.unread.muted = ev.muted;
            t.unread.muted_until = ev.muted_until;
            t.unread.settings_fresh = true;
            t.unread.fresh = true;
        }
        changed = true;
    }
    changed
}

/// Maximum retries after an initial sticker/image download failure (1 initial + 2 retries = 3 attempts).
const MAX_STICKER_FETCH_ATTEMPTS: u8 = 3;
/// Cooldown window before retrying a failed sticker/image download.
const STICKER_RETRY_COOLDOWN: Duration = Duration::from_secs(30);

/// Returns `true` when `key` has not exceeded retry limits and its cooldown elapsed.
pub(crate) fn can_attempt_sticker_fetch(
    failures: &HashMap<String, (u8, std::time::Instant)>,
    key: &str,
    now: std::time::Instant,
) -> bool {
    match failures.get(key) {
        None => true,
        Some(&(attempts, last_fail)) => {
            attempts < MAX_STICKER_FETCH_ATTEMPTS
                && now.saturating_duration_since(last_fail) >= STICKER_RETRY_COOLDOWN
        }
    }
}

/// Canonical cache key for photo/link thumbnails so `.jxl` and `.jpg` variants share one texture and cache file.
pub fn thumb_cache_key(url: &str) -> String {
    let canonical = crate::store::jxl_to_jpg_url(url);
    media_texture_key("thumb_", &canonical)
}

/// Canonical cache key for full-resolution image viewer textures so `.jxl` and `.jpg` share one cache entry.
pub fn hd_cache_key(url: &str) -> String {
    let canonical = crate::store::jxl_to_jpg_url(url);
    media_texture_key("hd_", &canonical)
}

fn media_texture_key(prefix: &str, url: &str) -> String {
    let hash = crate::crypto::md5_hex(url);
    if url.starts_with("backup-media:") {
        BACKUP_MEDIA_SCOPE.with(|scope| format!("{prefix}backup_{}_{hash}", scope.borrow().generation))
    } else {
        format!("{prefix}{hash}")
    }
}

fn retire_backup_media_scope() {
    backup_media_scope()
        .retired
        .store(true, std::sync::atomic::Ordering::SeqCst);
}

fn backup_media_scope() -> std::sync::Arc<BackupMediaScope> {
    BACKUP_MEDIA_SCOPE.with(|scope| scope.borrow().clone())
}

fn set_backup_media_scope(account_id: &str) {
    retire_backup_media_scope();
    BACKUP_MEDIA_SCOPE.with(|scope| {
        let generation = scope.borrow().generation.wrapping_add(1);
        scope.replace(std::sync::Arc::new(BackupMediaScope {
            account_id: account_id.to_owned(),
            generation,
            retired: Default::default(),
        }));
    });
}

/// Returns `true` when `key` has reached `MAX_STICKER_FETCH_ATTEMPTS`.
pub(crate) fn is_sticker_fetch_exhausted(
    failures: &HashMap<String, (u8, std::time::Instant)>,
    key: &str,
) -> bool {
    failures
        .get(key)
        .is_some_and(|&(attempts, _)| attempts >= MAX_STICKER_FETCH_ATTEMPTS)
}

/// Records a sticker/image fetch failure with timestamp and capped attempt count.
pub(crate) fn record_sticker_fetch_failure(
    failures: &mut HashMap<String, (u8, std::time::Instant)>,
    key: &str,
    now: std::time::Instant,
) {
    let entry = failures.entry(key.to_string()).or_insert((0, now));
    entry.0 = entry.0.saturating_add(1);
    entry.1 = now;
}

/// Maximum decoded non-call textures uploaded per frame so bulk arrivals never hitch the UI thread.
pub(crate) const MAX_TEXTURE_UPLOADS_PER_FRAME: usize = 12;

/// Returns `true` when `key` belongs to live call video/audio-overlay frames uploaded immediately.
pub(crate) fn is_call_texture_key(key: &str) -> bool {
    key.starts_with("call_")
}

/// Bounded handoff size for encoded call video headed to the decoder.
const CALL_VIDEO_DECODE_QUEUE: usize = 8;

/// Maximum live decoders kept by the call-video worker (one per participant stream).
const CALL_VIDEO_MAX_DECODERS: usize = 8;

/// Decoder-loop iteration ticks past which a remote stream that stops
/// sending access units (for example a peer turning its camera off in a
/// two-process viewer, where the producer-side texture clear never crosses
/// IPC) loses its stale texture via the existing local
/// `StickerImageFailed` path.
///
/// Every loop iteration advances every tracked stream by one tick and
/// resets the receiving stream, whether the iteration woke on a unit or on
/// the 100 ms receive timeout, so a silent stream still crosses this
/// threshold while another stream keeps sending; counting iterations keeps
/// this off wall-clock timers on the decoder thread.
const CALL_VIDEO_AU_STARVATION_TICKS: u32 = 18;

/// Advance every tracked stream by one decoder-loop iteration, resetting
/// `received_key` to zero when a unit arrived on this iteration.
///
/// A stream key seen for the first time is inserted at zero by its first
/// received unit, matching the previous insert-on-receipt behaviour.
fn advance_stream_idle_ticks(idle_ticks: &mut HashMap<String, u32>, received_key: Option<&str>) {
    for idle in idle_ticks.values_mut() {
        *idle = idle.saturating_add(1);
    }
    if let Some(key) = received_key {
        idle_ticks.insert(key.to_string(), 0);
    }
}

/// Returns the stream keys idle past `max_idle` ticks that were not already
/// cleared, marking each returned key cleared exactly once per episode.
fn starved_stream_keys(
    idle_ticks: &HashMap<String, u32>,
    cleared: &mut HashSet<String>,
    max_idle: u32,
) -> Vec<String> {
    let mut starved = Vec::new();
    for (key, idle) in idle_ticks {
        if cleared.contains(key) {
            continue;
        }
        if *idle > max_idle {
            cleared.insert(key.clone());
            starved.push(key.clone());
        }
    }
    starved
}

/// Decodes encoded call-video units off the UI thread and feeds the existing
/// `StickerImageReady` call-texture path.
///
/// Units are only decoded once a stream is synchronized: the first unit and
/// any unit after a sequence gap must be a keyframe, so a dropped backlog
/// never feeds the decoder dangling references. A stream silent past
/// [`CALL_VIDEO_AU_STARVATION_TICKS`] idle ticks emits one local
/// `StickerImageFailed` so its texture clears even though the
/// producer-side clear stays in-process; the decoder only runs for remote
/// viewers, so standalone rendering is unchanged.
fn run_call_video_decoder(
    rx: std::sync::mpsc::Receiver<CallVideoAu>,
    event_tx: Sender<GuiEvent>,
) {
    let mut decoders: HashMap<String, ctdozlite_native_video_codec::VideoDecoder> = HashMap::new();
    let mut synced: HashMap<String, bool> = HashMap::new();
    let mut last_seq: HashMap<String, u32> = HashMap::new();
    let mut idle_ticks: HashMap<String, u32> = HashMap::new();
    let mut starved_cleared: HashSet<String> = HashSet::new();
    loop {
        let received = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(job) => Some(job),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let received_key = received.as_ref().map(|job| job.stream_key.clone());
        advance_stream_idle_ticks(&mut idle_ticks, received_key.as_deref());
        if let Some(key) = &received_key {
            starved_cleared.remove(key);
        }
        let starved = starved_stream_keys(
            &idle_ticks,
            &mut starved_cleared,
            CALL_VIDEO_AU_STARVATION_TICKS,
        );
        let mut send_failed = false;
        for key in starved {
            if event_tx
                .send(GuiEvent::StickerImageFailed {
                    key,
                    permanent: false,
                })
                .is_err()
            {
                send_failed = true;
                break;
            }
        }
        if send_failed {
            break;
        }
        let Some(job) = received else {
            continue;
        };
        let CallVideoAu {
            stream_key,
            au,
            keyframe,
            seq,
            ..
        } = job;
        if au.is_empty() {
            continue;
        }
        let gap = last_seq
            .get(&stream_key)
            .is_some_and(|prev| prev.wrapping_add(1) != seq);
        last_seq.insert(stream_key.clone(), seq);
        if gap {
            synced.insert(stream_key.clone(), false);
            if let Some(decoder) = decoders.get_mut(&stream_key) {
                let _ = decoder.reset();
            }
        }
        if !keyframe && !synced.get(&stream_key).copied().unwrap_or(false) {
            continue;
        }
        if keyframe {
            synced.insert(stream_key.clone(), true);
        }
        if !decoders.contains_key(&stream_key) && decoders.len() >= CALL_VIDEO_MAX_DECODERS {
            decoders.clear();
        }
        let decoder = match decoders.entry(stream_key.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let Ok(decoder) = ctdozlite_native_video_codec::VideoDecoder::new() else {
                    continue;
                };
                entry.insert(decoder)
            }
        };
        match decoder.decode(&au) {
            Ok(Some(frame)) => {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [frame.width, frame.height],
                    &frame.rgba,
                );
                if event_tx
                    .send(GuiEvent::StickerImageReady {
                        key: stream_key,
                        image,
                    })
                    .is_err()
                {
                    break;
                }
            }
            Ok(None) => {}
            Err(_) => {
                synced.insert(stream_key.clone(), false);
                let _ = decoder.reset();
            }
        }
    }
}

/// Handles a failed download, marking `permanent` failures exhausted immediately.
pub(crate) fn handle_sticker_fetch_failure_ex(
    loading: &mut HashSet<String>,
    failures: &mut HashMap<String, (u8, std::time::Instant)>,
    key: &str,
    now: std::time::Instant,
    permanent: bool,
) -> bool {
    if is_call_texture_key(key) {
        loading.remove(key);
        return key.starts_with("call_remote_video");
    }
    if permanent {
        failures.insert(key.to_string(), (MAX_STICKER_FETCH_ATTEMPTS, now));
        return false;
    }
    record_sticker_fetch_failure(failures, key, now);
    false
}

/// Releases cooled non-call failed keys from `loading` when retries remain, leaving exhausted keys blocked.
pub(crate) fn release_cooled_failed_stickers_with_elapsed<F>(
    loading: &mut HashSet<String>,
    failures: &HashMap<String, (u8, std::time::Instant)>,
    mut elapsed_fn: F,
) where
    F: FnMut(std::time::Instant) -> Duration,
{
    loading.retain(|key| match failures.get(key.as_str()) {
        None => true,
        Some(&(attempts, last_fail)) => {
            attempts >= MAX_STICKER_FETCH_ATTEMPTS || elapsed_fn(last_fail) < STICKER_RETRY_COOLDOWN
        }
    });
}

const MAX_PENDING_TEXTURE_UPLOADS: usize = 32;

/// Enqueues a decoded texture upload, replacing any stale queued payload for the same `key`,
/// and evicting the oldest queued payload if the queue exceeds [`MAX_PENDING_TEXTURE_UPLOADS`].
pub(crate) fn push_pending_texture_upload<T>(
    queue: &mut VecDeque<(String, T)>,
    key: String,
    payload: T,
) -> Option<String> {
    if let Some((_, existing)) = queue.iter_mut().find(|(k, _)| k == &key) {
        *existing = payload;
        return None;
    }
    let evicted = if queue.len() >= MAX_PENDING_TEXTURE_UPLOADS {
        queue.pop_front().map(|(k, _)| k)
    } else {
        None
    };
    queue.push_back((key, payload));
    evicted
}

/// Drains at most `limit` queued uploads and returns whether additional items remain queued.
pub(crate) fn take_pending_upload_batch<T>(
    queue: &mut VecDeque<(String, T)>,
    limit: usize,
) -> (Vec<(String, T)>, bool) {
    let take_n = queue.len().min(limit);
    let mut batch = Vec::with_capacity(take_n);
    for _ in 0..take_n {
        if let Some(item) = queue.pop_front() {
            batch.push(item);
        }
    }
    (batch, !queue.is_empty())
}

/// Stores an uploaded texture in the cache and marks it live for the current frame before LRU eviction.
pub(super) fn install_uploaded_texture<T>(
    textures: &mut HashMap<String, T>,
    texture_lru: &mut crate::media_resources::ResourceLru,
    last_frame_textures: &mut HashSet<String>,
    loading_stickers: &mut HashSet<String>,
    key: String,
    tex: T,
    bytes: u64,
    protect_call_frame: bool,
) {
    loading_stickers.remove(&key);
    last_frame_textures.insert(key.clone());
    insert_texture_with_lru(
        textures,
        texture_lru,
        last_frame_textures,
        key,
        tex,
        bytes,
        protect_call_frame,
    );
}

thread_local! {
    static FRAME_TOUCHED_TEXTURES: std::cell::RefCell<HashSet<String>> =
        std::cell::RefCell::new(HashSet::new());
    static BACKUP_MEDIA_SCOPE: std::cell::RefCell<std::sync::Arc<BackupMediaScope>> =
        std::cell::RefCell::new(std::sync::Arc::new(BackupMediaScope {
            account_id: String::new(),
            generation: 0,
            retired: Default::default(),
        }));
}

pub(crate) fn mark_texture_used(key: &str) {
    FRAME_TOUCHED_TEXTURES.with(|cell| {
        if let Ok(mut set) = cell.try_borrow_mut() {
            set.insert(key.to_owned());
        }
    });
}

fn drain_frame_touched_textures() -> HashSet<String> {
    FRAME_TOUCHED_TEXTURES.with(|cell| {
        cell.try_borrow_mut()
            .map(|mut set| std::mem::take(&mut *set))
            .unwrap_or_default()
    })
}

pub(super) const CALL_REMOTE_VIDEO_KEYS: [&str; 6] = [
    "call_remote_video",
    "call_remote_video_1",
    "call_remote_video_2",
    "call_remote_video_3",
    "call_remote_video_4",
    "call_remote_video_5",
];

/// Inserts or replaces a texture in both `textures` and `texture_lru`, protecting active call
/// video frames from same-batch eviction before their first paint in `render_call_overlay`.
pub(super) fn insert_texture_with_lru<T>(
    textures: &mut HashMap<String, T>,
    texture_lru: &mut crate::media_resources::ResourceLru,
    last_frame_textures: &mut HashSet<String>,
    key: String,
    tex: T,
    bytes: u64,
    protect_call_frame: bool,
) {
    textures.insert(key.clone(), tex);
    if protect_call_frame && key.starts_with("call_") {
        mark_texture_used(&key);
        last_frame_textures.insert(key.clone());
    }
    for evicted_key in texture_lru.insert_protecting(key, bytes, last_frame_textures) {
        textures.remove(&evicted_key);
    }
}

/// Removes a cached texture from `textures`, `texture_lru`, and `last_frame_textures`.
pub(super) fn remove_cached_texture<T>(
    textures: &mut HashMap<String, T>,
    texture_lru: &mut crate::media_resources::ResourceLru,
    last_frame_textures: &mut HashSet<String>,
    key: &str,
) {
    textures.remove(key);
    texture_lru.remove(key);
    last_frame_textures.remove(key);
}

/// Clears remote call video textures (and local preview when `include_local` is true) from
/// both `textures` and `texture_lru` so stale frame byte counts do not leak across calls.
/// Extra legs publish under a reserved namespace with a dynamic slot suffix, so those keys
/// are swept by prefix rather than from the fixed list.
pub(super) fn clear_call_video_textures<T>(
    textures: &mut HashMap<String, T>,
    texture_lru: &mut crate::media_resources::ResourceLru,
    last_frame_textures: &mut HashSet<String>,
    include_local: bool,
) {
    for key in CALL_REMOTE_VIDEO_KEYS {
        remove_cached_texture(textures, texture_lru, last_frame_textures, key);
    }
    let leg_keys: Vec<String> = textures
        .keys()
        .filter(|key| key.starts_with("call_remote_video_leg_"))
        .cloned()
        .collect();
    for key in leg_keys {
        remove_cached_texture(textures, texture_lru, last_frame_textures, &key);
    }
    if include_local {
        remove_cached_texture(textures, texture_lru, last_frame_textures, "call_local_video");
    }
}

/// Texture key shared by every avatar URL of one image file, mirroring the paint path in
/// `gui::theme`: the stable file key, else the query-less URL path, hashed under `avt_`.
pub(crate) fn avatar_texture_key(avatar: Option<&str>) -> Option<String> {
    let url = avatar?.trim();
    if url.is_empty()
        || url.ends_with("/default")
        || url.contains("default_avatar")
        || url.contains("avatar_default")
        || !(url.starts_with("http://") || url.starts_with("https://"))
    {
        return None;
    }
    let file_or_base = crate::chat::avatar_file_key(Some(url))
        .unwrap_or_else(|| url.split('?').next().unwrap_or(url).to_string());
    Some(format!("avt_{}", crate::crypto::md5_hex(&file_or_base)))
}

/// Texture caches touched when an avatar URL rotates to a fresher token.
struct AvatarTextureCaches<'a, T> {
    textures: &'a mut HashMap<String, T>,
    texture_lru: &'a mut crate::media_resources::ResourceLru,
    last_frame_textures: &'a mut HashSet<String>,
    pending_uploads: &'a mut VecDeque<(String, PendingTextureUpload)>,
    loading_stickers: &'a mut HashSet<String>,
    failed_stickers: &'a mut HashMap<String, (u8, std::time::Instant)>,
}

/// Drops cached paint plus retry/upload bookkeeping for an avatar whose URL rotated to a
/// newer query token under the same texture key, so the next paint refetches the fresh URL.
fn invalidate_avatar_texture_for_fresher_url<T>(
    caches: AvatarTextureCaches<'_, T>,
    cached_url: Option<&str>,
    incoming_url: Option<&str>,
) -> bool {
    if !crate::chat::avatar_url_is_fresher(cached_url, incoming_url) {
        return false;
    }
    let Some(key) = avatar_texture_key(incoming_url) else {
        return false;
    };
    remove_cached_texture(
        caches.textures,
        caches.texture_lru,
        caches.last_frame_textures,
        &key,
    );
    caches.pending_uploads.retain(|(pending_key, _)| pending_key != &key);
    caches.loading_stickers.remove(&key);
    caches.failed_stickers.remove(&key);
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CameraReadiness {
    Ready,
    MissingFfmpeg,
    NoCameraDevice,
}

/// Evaluates whether local camera capture is ready given FFmpeg availability and camera list.
pub(super) fn evaluate_camera_readiness(ffmpeg_ok: bool, cams: &[String]) -> CameraReadiness {
    if !ffmpeg_ok {
        CameraReadiness::MissingFfmpeg
    } else if cams.is_empty() {
        CameraReadiness::NoCameraDevice
    } else {
        CameraReadiness::Ready
    }
}

/// Computes the next `cam_enabled` state on camera toggle and returns the failure reason when
/// enabling is blocked locally so callers skip redundant `SetCallMediaState(false)` signaling.
pub(super) fn next_camera_toggle_state(
    current_enabled: bool,
    readiness: CameraReadiness,
) -> (bool, Option<CameraReadiness>) {
    if current_enabled {
        (false, None)
    } else if readiness == CameraReadiness::Ready {
        (true, None)
    } else {
        (false, Some(readiness))
    }
}

/// Computes initial `cam_enabled` for an incoming call without blocking the UI event loop.
pub(super) fn incoming_initial_cam_enabled(
    is_video: bool,
    ffmpeg_ok: bool,
    cams: &[String],
    scanning: bool,
) -> bool {
    is_video && ffmpeg_ok && (scanning || !cams.is_empty())
}

/// Warmed camera readiness for UI reads: `0` unknown, otherwise [`CameraReadiness`] encoded.
static CAMERA_READINESS_CACHE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0);
/// Keeps at most one blocking readiness probe in flight.
static CAMERA_READINESS_WARMING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn encode_camera_readiness(readiness: CameraReadiness) -> u8 {
    match readiness {
        CameraReadiness::Ready => 1,
        CameraReadiness::MissingFfmpeg => 2,
        CameraReadiness::NoCameraDevice => 3,
    }
}

fn decode_camera_readiness(code: u8) -> Option<CameraReadiness> {
    match code {
        1 => Some(CameraReadiness::Ready),
        2 => Some(CameraReadiness::MissingFfmpeg),
        3 => Some(CameraReadiness::NoCameraDevice),
        _ => None,
    }
}

/// Last warmed readiness, readable without touching ffmpeg or enumerating devices.
pub(super) fn camera_readiness_cached() -> Option<CameraReadiness> {
    decode_camera_readiness(
        CAMERA_READINESS_CACHE.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Runs the blocking ffmpeg/device probe and stores the result; worker blocking pool only.
pub(super) fn warm_camera_readiness_now() {
    struct WarmReset;
    impl Drop for WarmReset {
        fn drop(&mut self) {
            CAMERA_READINESS_WARMING.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    if CAMERA_READINESS_WARMING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let _reset = WarmReset;
    let ffmpeg_ok = crate::media::is_ffmpeg_available();
    let (_, mut cams) = crate::media::list_media_devices(false);
    if cams.is_empty() {
        cams = crate::media::list_media_devices(true).1;
    }
    CAMERA_READINESS_CACHE.store(
        encode_camera_readiness(evaluate_camera_readiness(ffmpeg_ok, &cams)),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// Formats the call toolbar camera label without masking an empty camera list as an active default.
pub(super) fn format_call_camera_label<'a>(
    selected_camera: &'a str,
    cams: &'a [String],
    scanning: bool,
) -> &'a str {
    if !selected_camera.is_empty() {
        selected_camera
    } else if let Some(first) = cams.first() {
        first.as_str()
    } else if scanning {
        "Đang quét…"
    } else {
        "Không có camera"
    }
}

fn enqueue_fetch_cmd(
    loading_stickers: &mut HashSet<String>,
    failed_stickers: &HashMap<String, (u8, std::time::Instant)>,
    key: String,
    cmd: WorkerCmd,
) {
    if loading_stickers.contains(&key)
        || !can_attempt_sticker_fetch(failed_stickers, &key, std::time::Instant::now())
    {
        return;
    }
    if WORKER_TX.get().is_some_and(|tx| tx.send(cmd).is_ok()) {
        loading_stickers.insert(key);
    }
}

/// Queues a worker download for a sticker/avatar/thumbnail without borrowing the full `ZaloGuiApp`.
pub(crate) fn queue_sticker_fetch(
    sticker_textures: &HashMap<String, TextureHandle>,
    loading_stickers: &mut HashSet<String>,
    failed_stickers: &HashMap<String, (u8, std::time::Instant)>,
    key: String,
    url: String,
) {
    if sticker_textures.contains_key(&key) {
        mark_texture_used(&key);
        return;
    }
    if url.is_empty() {
        return;
    }
    let cmd = if let Some(media_id) = url.strip_prefix("backup-media:") {
        let scope = backup_media_scope();
        if !scope.is_current() || scope.account_id.is_empty() {
            return;
        }
        WorkerCmd::FetchBackupImage {
            scope,
            key: key.clone(),
            media_id: media_id.to_owned(),
        }
    } else {
        WorkerCmd::FetchStickerImage { key: key.clone(), url }
    };
    enqueue_fetch_cmd(loading_stickers, failed_stickers, key, cmd);
}

/// Queues background hydration of a ZInstant PC HTML OA card without borrowing `ZaloGuiApp`.
pub(crate) fn queue_zinstant_fetch(
    loading_stickers: &mut HashSet<String>,
    failed_stickers: &HashMap<String, (u8, std::time::Instant)>,
    msg_id: String,
    url: String,
    base_card: crate::chat::OaRichCard,
) {
    if msg_id.is_empty() || url.is_empty() {
        return;
    }
    let key = format!("zinst_{msg_id}");
    enqueue_fetch_cmd(
        loading_stickers,
        failed_stickers,
        key,
        WorkerCmd::FetchZInstantCard {
            msg_id,
            url,
            base_card,
        },
    );
}

/// Emit a masked or unmasked corner popup and OS banner without borrowing `self.threads`.
#[allow(clippy::too_many_arguments)]
fn push_thread_chat_notification(
    thread: &Thread,
    sender_raw: &str,
    text_raw: &str,
    unread_count: usize,
    should_mask: bool,
    preview_hidden: bool,
    tray_bubble_mode: TrayBubbleMode,
    sticker_textures: &HashMap<String, TextureHandle>,
    loading_stickers: &mut HashSet<String>,
    failed_stickers: &HashMap<String, (u8, std::time::Instant)>,
    incoming_popup: &mut Option<IncomingPopupState>,
    chat_banners: &mut Vec<(String, String, Option<String>)>,
) {
    let tag = Some(thread.id.clone());
    match tray_bubble_mode {
        TrayBubbleMode::Off => {
            *incoming_popup = None;
        }
        TrayBubbleMode::Simple => {
            let simple_body = format_simple_tray_notification(unread_count);
            *incoming_popup = Some(IncomingPopupState::new(
                thread.id.clone(),
                "ctdozlite".to_string(),
                simple_body.clone(),
                None,
                thread.is_group,
                unread_count,
            ));
            chat_banners.push(("ctdozlite".to_string(), simple_body, tag));
        }
        TrayBubbleMode::Full => {
            let (sender_label, preview_short) = format_incoming_notification_text(
                &thread.name,
                thread.is_group,
                sender_raw,
                text_raw,
            );
            let raw_avt = thread.avatar.clone().filter(|u| !u.trim().is_empty());
            let (title, body, avt_url) = if should_mask {
                mask_chat_notification_payload(
                    true,
                    &sender_label,
                    &preview_short,
                    raw_avt,
                    unread_count,
                )
            } else if preview_hidden {
                (thread.name.clone(), PREVIEW_HIDDEN_BODY.to_owned(), raw_avt)
            } else {
                mask_chat_notification_payload(
                    false,
                    &sender_label,
                    &preview_short,
                    raw_avt,
                    unread_count,
                )
            };
            if let Some(ref url) = avt_url {
                let tex_key = thumb_cache_key(url);
                queue_sticker_fetch(
                    sticker_textures,
                    loading_stickers,
                    failed_stickers,
                    tex_key,
                    url.clone(),
                );
            }
            *incoming_popup = Some(IncomingPopupState::new(
                thread.id.clone(),
                title.clone(),
                body.clone(),
                avt_url,
                thread.is_group,
                unread_count,
            ));
            chat_banners.push((title, body, tag));
        }
    }
}

impl ZaloGuiApp {
    /// Reads the warmed FFmpeg/camera readiness, displaying a distinct toast when FFmpeg is
    /// absent versus when no local camera device is detected.
    ///
    /// The blocking probe runs on the worker ([`worker::warm_camera_readiness`]); the UI thread
    /// never waits on `ffmpeg -version` or device enumeration. A cold cache returns
    /// [`CameraReadiness::Ready`] while that warm runs, so the first toggle is never refused.
    pub(super) fn probe_local_camera_readiness(&mut self, call_start: bool) -> CameraReadiness {
        let Some(readiness) = camera_readiness_cached() else {
            worker::warm_camera_readiness(None);
            return CameraReadiness::Ready;
        };
        if readiness == CameraReadiness::MissingFfmpeg {
            let msg = if call_start {
                "⚠️ Không tìm thấy ffmpeg để bật Camera (cài bằng: winget install Gyan.FFmpeg hoặc đặt FFMPEG_PATH)"
            } else {
                "⚠️ Cần cài đặt ffmpeg để bật Camera (winget install Gyan.FFmpeg hoặc đặt FFMPEG_PATH)"
            };
            self.show_toast(msg);
            return readiness;
        }
        if readiness == CameraReadiness::NoCameraDevice {
            let _ = crate::media::list_media_devices_nonblocking(true);
            let msg = if call_start {
                "⚠️ Không phát hiện thiết bị Camera trên máy — đang gọi không hình"
            } else {
                "⚠️ Không tìm thấy thiết bị Camera nào trên máy (kiểm tra kết nối hoặc bấm Quét lại)"
            };
            self.show_toast(msg);
        }
        readiness
    }

    /// Closes the call window when the engine's terminal event is missed: the pre-connect
    /// and post-error phases each have a bounded deadline. A connected call is exempt on
    /// purpose (no max watchdog), so a connected overlay is only replaced by a fresh
    /// invite or ended by the engine or the user.
    fn tick_call_watchdog(&mut self, ctx: &egui::Context) {
        let Some(call) = self.active_call.as_ref() else {
            return;
        };
        let has_error = call.error_reason.is_some();
        let connected = call.connected;
        if call_watchdog_keeps_live_call(has_error, connected) {
            return;
        }
        if call.watchdog_elapsed() < call_watchdog_timeout(has_error) {
            return;
        }
        if !has_error {
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::EndCall);
            }
        }
        self.active_call = None;
        clear_call_video_textures(
            &mut self.sticker_textures,
            &mut self.texture_lru,
            &mut self.last_frame_textures,
            true,
        );
        if !has_error {
            self.show_toast("Cuộc gọi không phản hồi");
        }
        ctx.request_repaint();
    }

    /// Initializes the call overlay and dispatches `WorkerCmd::StartCall` with consistent
    /// camera readiness checks across header buttons and call-again bubble actions.
    ///
    /// The overlay is created before the readiness probe so the call window opens immediately.
    pub(super) fn start_outgoing_call(
        &mut self,
        partner_id: String,
        partner_name: String,
        is_video: bool,
        is_group: bool,
        state_label: String,
    ) {
        if is_live_active_call(self.active_call.as_ref()) {
            self.show_toast(crate::call::CALL_IN_ANOTHER_CALL_TEXT);
            return;
        }
        self.active_call = Some(ActiveCallOverlay::new(
            partner_id.clone(),
            partner_name.clone(),
            is_video,
            is_group,
            state_label,
            false,
            false,
        ));
        let can_cam = if is_video {
            self.probe_local_camera_readiness(true) == CameraReadiness::Ready
        } else {
            false
        };
        if let Some(call) = self.active_call.as_mut() {
            call.cam_enabled = can_cam;
        }
        if let Some(tx) = WORKER_TX.get() {
            let _ = tx.send(WorkerCmd::StartCall {
                partner_id,
                partner_name,
                partner_avatar: None,
                is_video,
                is_group,
            });
        }
    }

    /// Shows the shared image viewer for one already-resolved texture key and full-resolution
    /// url; the thumb loads under the loading state and the `hd_` texture is requested eagerly.
    fn show_image_viewer(
        &mut self,
        tex_key: String,
        full_url: String,
        title: String,
        sender: String,
    ) {
        self.request_sticker_image(tex_key.clone(), full_url.clone());
        let hd_tex_key = self.request_hd_texture(&full_url);
        self.image_viewer = Some(ImageViewerModal {
            tex_key,
            hd_tex_key,
            full_url,
            title,
            sender,
            time: String::new(),
            zoom: 1.0,
            pan: Vec2::ZERO,
            wheel_accum: 0.0,
            gallery: Vec::new(),
            gallery_index: 0,
            copy_pending_request: None,
        });
    }

    /// Opens the shared image viewer on one avatar's original CDN url (thumb under the loading
    /// state, `hd_` texture for full resolution). Composite/default/empty avatars open nothing.
    pub(super) fn open_avatar_image_viewer(&mut self, name: &str, avatar_url: Option<&str>) {
        let Some((tex_key, full_url)) = avatar_viewer_target(avatar_url) else {
            return;
        };
        let clean_name = name.trim();
        let title = if clean_name.is_empty() {
            "Ảnh đại diện".to_string()
        } else {
            format!("Ảnh đại diện của {clean_name}")
        };
        self.show_image_viewer(tex_key, full_url, title, clean_name.to_string());
    }

    /// Opens the direct image print modal and starts loading the full-resolution photo off-thread.
    pub(super) fn open_image_print_modal(
        &mut self,
        url: String,
        fallback_url: Option<String>,
        title: String,
    ) {
        self.next_print_request_id = self.next_print_request_id.wrapping_add(1).max(1);
        let request_id = self.next_print_request_id;
        let clean_title = if title.trim().is_empty() {
            "Hình ảnh".to_string()
        } else {
            title.trim().to_string()
        };
        let mut options = self.settings.print_options.clone();
        options.reset_per_photo_transforms();
        options.copies = options.clamped_copies();
        options.scale_percent = options.clamped_scale_percent();
        self.image_print_modal = Some(ImagePrintModal {
            request_id,
            needs_focus: true,
            url: url.clone(),
            fallback_url: fallback_url.clone(),
            title: clean_title,
            loading: true,
            printing: false,
            exporting: false,
            show_margin_guide: false,
            show_advanced: false,
            error: None,
            printers: Vec::new(),
            options,
            image_bytes: None,
            image_dims: None,
            preview_source: None,
            preview_key: None,
            preview_tex: None,
        });

        let dispatched = WORKER_TX.get().is_some_and(|tx| {
            tx.send(WorkerCmd::LoadPrintPreview {
                request_id,
                url,
                fallback_url,
                backup_scope: backup_media_scope(),
            })
            .is_ok()
        });
        if !dispatched {
            if let Some(modal) = self.image_print_modal.as_mut() {
                modal.loading = false;
                modal.error = Some("Không thể khởi động tác vụ nạp ảnh để in".to_string());
            }
        }
    }

    /// Opens the photo editor on a full-resolution source loaded off-thread.
    ///
    /// Returns `true` only when the load was dispatched and the loading state
    /// is now pending, so the viewer can close itself; remote mode, a load
    /// already in flight, and dispatch failure report a Vietnamese toast and
    /// return `false` without opening an editor.
    pub(super) fn open_photo_editor(
        &mut self,
        url: String,
        fallback_url: Option<String>,
        title: String,
    ) -> bool {
        if self.remote {
            self.show_toast("Chỉnh sửa ảnh chưa khả dụng ở chế độ từ xa");
            return false;
        }
        if self.photo_editor_loading.is_some() {
            self.show_toast("Đang tải ảnh để chỉnh sửa, vui lòng chờ…");
            return false;
        }
        self.next_photo_editor_request_id =
            self.next_photo_editor_request_id.wrapping_add(1).max(1);
        let request_id = self.next_photo_editor_request_id;
        let clean_title = if title.trim().is_empty() {
            "Chỉnh sửa ảnh".to_string()
        } else {
            title.trim().to_string()
        };
        self.photo_editor_loading = Some(PhotoEditorLoading {
            request_id,
            title: clean_title,
        });

        let dispatched = WORKER_TX.get().is_some_and(|tx| {
            tx.send(WorkerCmd::LoadPhotoEditorSource {
                request_id,
                url,
                fallback_url,
                backup_scope: backup_media_scope(),
            })
            .is_ok()
        });
        if !dispatched {
            self.photo_editor_loading = None;
            self.show_toast("Không thể khởi động tác vụ nạp ảnh để chỉnh sửa");
        }
        dispatched
    }

    /// Ask the worker to save a photo/video into the configured download directory, ignoring
    /// repeat clicks while the same URL is still being saved.
    pub(super) fn save_media(&mut self, url: String, file_name: String) {
        self.save_media_with_cache(url, file_name, None);
    }

    /// Ask the worker to save a photo/video into the configured download directory, reusing
    /// `cached_path` when available so playback caches are copied off the UI thread.
    pub(super) fn save_media_with_cache(
        &mut self,
        url: String,
        file_name: String,
        cached_path: Option<std::path::PathBuf>,
    ) {
        let track_key = if url.is_empty() {
            cached_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        } else {
            url.clone()
        };
        if !track_key.is_empty() && self.saving_media.contains(&track_key) {
            self.show_toast("Đang tải, vui lòng chờ…");
            return;
        }
        if WORKER_TX.get().is_some_and(|tx| {
            tx.send(WorkerCmd::SaveMedia {
                url: track_key.clone(),
                file_name,
                download_dir: self.settings.download_dir.clone(),
                cached_path,
                backup_scope: backup_media_scope(),
            })
            .is_ok()
        }) {
            if !track_key.is_empty() {
                self.saving_media.insert(track_key);
            }
            self.show_toast("Đang lưu tập tin về máy…");
        } else {
            self.show_toast("Không thể khởi động tác vụ lưu tập tin");
        }
    }

    /// Caps the downloads panel: the oldest completed rows are dropped first, active rows never.
    fn prune_download_rows(&mut self) {
        const MAX_DOWNLOAD_ROWS: usize = 12;
        if self.downloads.len() <= MAX_DOWNLOAD_ROWS {
            return;
        }
        let mut terminal: Vec<(u64, std::time::Instant)> = self
            .downloads
            .values()
            .filter(|row| !row.is_active())
            .map(|row| (row.id, row.updated_at))
            .collect();
        terminal.sort_by_key(|(_, at)| *at);
        for (id, _) in terminal
            .into_iter()
            .take(self.downloads.len() - MAX_DOWNLOAD_ROWS)
        {
            self.downloads.remove(&id);
        }
    }

    /// Queues a worker download for a sticker/avatar/thumbnail once retry backoff allows it.
    pub(super) fn request_sticker_image(&mut self, key: String, url: String) {
        queue_sticker_fetch(
            &self.sticker_textures,
            &mut self.loading_stickers,
            &self.failed_stickers,
            key,
            url,
        );
    }

    pub(super) fn refresh_cached_palette(&mut self) {
        let mut pal = ThemePalette::load_with_custom_override(self.dark_mode);
        pal.apply_custom_colors(
            self.settings.custom_primary_color.as_deref(),
            self.settings.custom_accent_color.as_deref(),
            self.settings.custom_bubble_out_bg.as_deref(),
            self.settings.custom_bubble_in_bg.as_deref(),
        );
        self.cached_palette = pal;
    }

    fn palette(&self) -> ThemePalette {
        self.cached_palette
    }

    /// Animations really run unless the OS asks for reduced motion and the user did not choose.
    pub(super) fn animations_enabled(&self) -> bool {
        self.settings.animations_enabled && !self.os_reduced_motion_active
    }

    pub(super) fn anim_value(&self, ctx: &egui::Context, id: egui::Id, target: f32, base_secs: f32) -> f32 {
        crate::gui::theme::animate_value_scaled(
            ctx,
            id,
            target,
            base_secs,
            self.animations_enabled(),
            self.settings.normalized_animation_speed(),
        )
    }

    pub(super) fn anim_bool(&self, ctx: &egui::Context, id: egui::Id, value: bool, base_secs: f32) -> f32 {
        crate::gui::theme::animate_bool_scaled(
            ctx,
            id,
            value,
            base_secs,
            self.animations_enabled(),
            self.settings.normalized_animation_speed(),
        )
    }

    pub(super) fn reload_custom_sticker_packs(&mut self) -> usize {
        let packs = load_custom_sticker_packs();
        let count = packs.len();
        for p in packs {
            if !self
                .pinned_sticker_packs
                .iter()
                .any(|(cid, _)| *cid == p.cate_id)
            {
                self.pinned_sticker_packs.push((p.cate_id, p.name.clone()));
            }
            if let Some(items) = builtin_pack_stickers(p.cate_id) {
                self.sticker_pack_items.insert(p.cate_id, items);
            }
        }
        count
    }

    pub(super) fn refresh_scheduled_items(&mut self) {
        let db = crate::store::db_path_for_account(&self.user_uin);
        self.scheduled_items =
            crate::scheduler::list_pending_scheduled(&db, None).unwrap_or_default();
    }
    /// Reload the saved box off the UI thread; the result lands via
    /// [`GuiEvent::SavedItemsLoaded`] and is dropped when the account changed.
    pub(super) fn refresh_saved_items(&mut self) {
        if self.saved_items_refresh_inflight {
            return;
        }
        self.saved_items_refresh_inflight = true;
        let account = self.user_uin.clone();
        let db = crate::store::db_path_for_account(&account);
        let tx = self.event_tx.clone();
        std::thread::spawn(move || {
            let items = crate::store::MessageStore::open(&db)
                .map(|st| st.list_saved_items())
                .unwrap_or_default();
            let _ = tx.send(GuiEvent::SavedItemsLoaded { account, items });
        });
    }

    /// Toast due saved items; the SQLite read runs off the UI thread and
    /// each due item arrives as its own [`GuiEvent::Toast`].
    pub(super) fn toast_due_saved(&mut self) {
        let now = chrono::Local::now().timestamp();
        let db = crate::store::db_path_for_account(&self.user_uin);
        let tx = self.event_tx.clone();
        std::thread::spawn(move || {
            let due = crate::store::MessageStore::open(&db)
                .map(|st| st.due_saved_items(now))
                .unwrap_or_default();
            for s in due {
                let _ = tx.send(GuiEvent::Toast(format!("⏰ Đã lưu tới hạn ({}): {}", crate::scheduler::format_schedule_time(s.due_at), s.text.chars().take(60).collect::<String>())));
            }
        });
    }

    /// Route one star toggle through [`dispatch_message_starred`].
    ///
    /// # Errors
    /// Returns the user-facing message when remote mode has no worker
    /// channel, so the caller rolls its optimistic flag back.
    pub(super) fn dispatch_message_starred(
        &self,
        thread_id: &str,
        msg_id: &str,
        starred: bool,
    ) -> Result<(), String> {
        dispatch_message_starred(
            self.remote,
            &self.user_uin,
            self.active_account_epoch,
            &self.event_tx,
            thread_id,
            msg_id,
            starred,
        )
    }
    /// Lưu nháp composer hiện tại của thread cũ vào RAM + SQLite (WaveA1).
    /// Gọi trước mọi đổi thread. Text rỗng + không reply → xoá row.
    pub(super) fn save_current_draft(&mut self) {
        let old_tid = match self.threads.get(self.selected_thread_index) {
            Some(t) => t.id.clone(),
            None => return,
        };
        let text = self.input_message.clone();
        let reply_ref = self
            .replying_to
            .as_ref()
            .map(|m| m.id.clone())
            .unwrap_or_default();
        self.save_draft_async(old_tid, text, reply_ref);
    }

    /// Cache one thread's draft in RAM and persist it through the worker, so
    /// SQLite is only ever written off the UI thread.
    fn save_draft_async(&mut self, thread_id: String, text: String, reply_ref: String) {
        if text.trim().is_empty() && reply_ref.trim().is_empty() {
            self.draft_map.remove(&thread_id);
            self.draft_reply_map.remove(&thread_id);
            self.draft_threads.remove(&thread_id);
        } else {
            if text.trim().is_empty() {
                self.draft_map.remove(&thread_id);
            } else {
                self.draft_map.insert(thread_id.clone(), text.clone());
            }
            if reply_ref.trim().is_empty() {
                self.draft_reply_map.remove(&thread_id);
            } else {
                self.draft_reply_map
                    .insert(thread_id.clone(), reply_ref.clone());
            }
            self.draft_threads.insert(thread_id.clone());
        }
        if let Some(tx) = WORKER_TX.get() {
            let _ = tx.send(WorkerCmd::SaveDraft {
                uin: self.user_uin.clone(),
                thread_id,
                text,
                reply_ref,
            });
        }
    }

    /// Debounced composer draft autosave: after 800ms without edits, hand the
    /// current text to the worker exactly once. Also starts the background
    /// restore read when a thread opens without a cached draft.
    fn tick_draft_autosave(&mut self, ctx: &egui::Context) {
        if !self.is_logged_in || self.user_uin.is_empty() {
            return;
        }
        let Some(thread_id) = self
            .threads
            .get(self.selected_thread_index)
            .map(|t| t.id.clone())
        else {
            return;
        };
        let text = self.input_message.clone();
        let reply_ref = self
            .replying_to
            .as_ref()
            .map(|m| m.id.clone())
            .unwrap_or_default();
        if self.draft_autosave.account != self.user_uin
            || self.draft_autosave.thread_id != thread_id
        {
            self.draft_restore_inflight = None;
            self.draft_autosave = DraftAutosaveState::watching(
                self.user_uin.clone(),
                thread_id.clone(),
                text,
                reply_ref,
            );
            if !self.draft_map.contains_key(&thread_id)
                && !self.draft_reply_map.contains_key(&thread_id)
            {
                self.spawn_draft_restore(ctx, &thread_id);
            }
            return;
        }
        let now = ctx.input(|i| i.time);
        if text != self.draft_autosave.observed_text
            || reply_ref != self.draft_autosave.observed_reply
        {
            self.draft_autosave.observed_text = text.clone();
            self.draft_autosave.observed_reply = reply_ref.clone();
            self.draft_autosave.deadline = Some(now + DRAFT_AUTOSAVE_DEBOUNCE.as_secs_f64());
        }
        let Some(deadline) = self.draft_autosave.deadline else {
            return;
        };
        if now < deadline {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(deadline - now));
            return;
        }
        self.draft_autosave.deadline = None;
        if text == self.draft_autosave.saved_text
            && reply_ref == self.draft_autosave.saved_reply
        {
            return;
        }
        if text.trim().is_empty()
            && reply_ref.trim().is_empty()
            && !self.draft_map.contains_key(&thread_id)
            && !self.draft_reply_map.contains_key(&thread_id)
        {
            self.draft_autosave.saved_text = text;
            self.draft_autosave.saved_reply = reply_ref;
            return;
        }
        self.draft_autosave.saved_text = text.clone();
        self.draft_autosave.saved_reply = reply_ref.clone();
        self.save_draft_async(thread_id, text, reply_ref);
    }

    /// Read one thread's draft and feed it back as [`GuiEvent::DraftRestored`]
    /// (the UI thread never opens the DB). In remote mode the daemon owns the
    /// store, so the read goes through [`WorkerCmd::LoadDraft`] on the normal
    /// worker channel instead of a GUI-process SQLite open. Every path
    /// answers (empty text when there is no draft or the read fails) so the
    /// restore-inflight marker always clears.
    fn spawn_draft_restore(&mut self, ctx: &egui::Context, thread_id: &str) {
        if self.draft_restore_inflight.as_deref() == Some(thread_id) {
            return;
        }
        if self.remote {
            self.draft_restore_inflight = Some(thread_id.to_string());
            if let Some(tx) = WORKER_TX.get() {
                if tx
                    .send(WorkerCmd::LoadDraft {
                        uin: self.user_uin.clone(),
                        thread_id: thread_id.to_string(),
                    })
                    .is_err()
                {
                    self.draft_restore_inflight = None;
                    crate::logger::log_error(
                        "gui::draft_restore",
                        "LoadDraft gửi tới worker thất bại",
                    );
                    self.show_toast("Không tải được bản nháp đã lưu.");
                }
            } else {
                self.draft_restore_inflight = None;
            }
            return;
        }
        let db = crate::store::db_path_for_account(&self.user_uin);
        if !std::path::Path::new(&db).exists() {
            return;
        }
        let account = self.user_uin.clone();
        let tid = thread_id.to_string();
        let tx = self.event_tx.clone();
        let ctx = ctx.clone();
        self.draft_restore_inflight = Some(tid.clone());
        let spawned = std::thread::Builder::new()
            .name("draft-restore".into())
            .spawn(move || {
                let mut text = String::new();
                let mut reply_ref = String::new();
                match crate::store::MessageStore::open(&db) {
                    Ok(store) => {
                        if let Some(draft) = store.get_draft(&tid) {
                            text = draft.text;
                            reply_ref = draft.reply_ref;
                        }
                    }
                    Err(err) => {
                        crate::logger::log_error(
                            "gui::draft_restore",
                            &err.to_string(),
                        );
                    }
                }
                let _ = tx.send(GuiEvent::DraftRestored {
                    account,
                    thread_id: tid,
                    text,
                    reply_ref,
                });
                ctx.request_repaint();
            });
        if let Err(err) = spawned {
            self.draft_restore_inflight = None;
            crate::logger::log_error("gui::draft_restore", &err.to_string());
            self.show_toast("Không tải được bản nháp đã lưu.");
        }
    }

    /// Flush the composer's unsaved text and wait (bounded) for the FIFO
    /// draft writer to drain before the process exits, so the last debounced
    /// keystrokes are not lost. In remote mode the daemon owns the writer
    /// and no drain ack crosses IPC, so delivery stays best effort there.
    fn flush_pending_draft_and_wait(&mut self) {
        self.flush_pending_draft();
        if self.remote {
            return;
        }
        let Some(tx) = WORKER_TX.get() else {
            return;
        };
        let ack = std::sync::Arc::new(crate::gui::worker::DraftFlushAck::new());
        if tx
            .send(WorkerCmd::FlushDrafts {
                ack: ack.clone(),
            })
            .is_ok()
        {
            ack.wait_timeout(std::time::Duration::from_millis(800));
        }
    }

    /// Hand the composer's unsaved text to the worker before the app goes
    /// away. The store write stays worker-side; the close-to-tray path keeps
    /// running, so delivery there is best effort (the exit path waits for
    /// the drain ack via [`Self::flush_pending_draft_and_wait`]).
    fn flush_pending_draft(&mut self) {
        let Some(thread_id) = self
            .threads
            .get(self.selected_thread_index)
            .map(|t| t.id.clone())
        else {
            return;
        };
        let text = self.input_message.clone();
        let reply_ref = self
            .replying_to
            .as_ref()
            .map(|m| m.id.clone())
            .unwrap_or_default();
        if text == self.draft_autosave.saved_text
            && reply_ref == self.draft_autosave.saved_reply
        {
            return;
        }
        self.draft_autosave.deadline = None;
        self.draft_autosave.saved_text = text.clone();
        self.draft_autosave.saved_reply = reply_ref.clone();
        self.save_draft_async(thread_id, text, reply_ref);
    }

    /// Nạp nháp của thread mới vào composer + reply banner (WaveA1).
    pub(super) fn load_draft_for(&mut self, thread_id: &str) {
        if let Some(text) = self.draft_map.get(thread_id).cloned() {
            self.input_message = text;
        } else {
            self.input_message.clear();
        }
        if let Some(ref_id) = self.draft_reply_map.get(thread_id).cloned() {
            let found = self
                .threads
                .iter()
                .find(|t| t.id == thread_id)
                .and_then(|t| t.messages.iter().find(|m| m.id == ref_id).cloned());
            self.replying_to = found;
            if self.replying_to.is_none() {
                self.draft_reply_map.remove(thread_id);
            }
        } else {
            self.replying_to = None;
        }
        self.dismissed_sticker_suggest_for.clear();
        self.composer_sticker_selected = None;
        self.composer_focus_pending = false;
    }

    /// Background `LoadGroupHistory` for the selected thread unless one is already running.
    ///
    /// A refresh can merge a stale get-last-msgs block into a thread already hydrated this
    /// session, so the refresh path clears `hydrated_threads` and reads the open thread again:
    /// the next delivery trims it to the newest stored window. A disconnected remote viewer
    /// returns early too: the daemon drops `LoadGroupHistory` silently, so sending one would
    /// only wedge `hydrating_threads`.
    fn reload_selected_history(&mut self) {
        let Some(t) = self.threads.get(self.selected_thread_index) else {
            return;
        };
        if t.id.is_empty()
            || self.hydrating_threads.contains(&t.id)
            || self.history_reached_start.contains(&t.id)
        {
            return;
        }
        if self.remote && !ipc_client::is_connected() {
            return;
        }
        let Some(tx) = WORKER_TX.get() else {
            return;
        };
        let sent = tx.send(WorkerCmd::LoadGroupHistory {
            group_id: t.id.clone(),
            is_group: t.is_group,
            have: t.messages.len(),
            user_initiated: false,
        });
        if sent.is_ok() {
            self.hydrating_threads.insert(t.id.clone());
        }
    }

    /// Đổi thread có giữ nháp: lưu cũ → đổi index → nạp mới (WaveA1).
    pub(super) fn switch_thread_with_draft(&mut self, new_index: usize) {
        if new_index >= self.threads.len() {
            return;
        }
        let old_tid = self
            .threads
            .get(self.selected_thread_index)
            .map(|t| t.id.clone())
            .unwrap_or_default();
        let new_tid = self.threads[new_index].id.clone();
        if old_tid == new_tid {
            self.selected_thread_index = new_index;
            if self.local_history_failed {
                self.local_history_request = None;
            }
            return;
        }
        self.local_history_request = None;
        self.multi_forward_selection.clear();
        self.multi_forward_thread_id.clear();
        self.forward_batch.clear();
        if let Some(em) = self.editing_message.take() {
            self.input_message = em.draft;
        }
        self.save_current_draft();
        self.selected_thread_index = new_index;
        self.load_draft_for(&new_tid);
        self.filter_starred_only = false;
        self.force_scroll_to_bottom = true;
        self.chat_render_window = (new_tid, CHAT_RENDER_STEP);
        self.compact_session_memory();
    }

    /// Keep long-running GUI heap usage flat by trimming inactive thread windows and capping caches.
    pub(crate) fn compact_session_memory(&mut self) {
        use std::sync::atomic::{AtomicBool, Ordering};
        static DISK_PRUNED_ONCE: AtomicBool = AtomicBool::new(false);
        if !DISK_PRUNED_ONCE.swap(true, Ordering::Relaxed) {
            std::thread::spawn(|| {
                let _ = crate::storage_manager::prune_cache_to_budget(
                    crate::storage_manager::DEFAULT_CACHE_DISK_BUDGET,
                );
            });
        }
        let active_tid = self
            .threads
            .get(self.selected_thread_index)
            .map(|thread| thread.id.clone());
        let thread_cap = if in_background_mode() {
            HIDDEN_THREAD_MESSAGE_CAP
        } else {
            80
        };
        for thread_id in crate::mem_compact::trim_inactive_threads(
            &mut self.threads,
            active_tid.as_deref(),
            thread_cap,
        ) {
            self.history_reached_start.remove(&thread_id);
        }
        crate::mem_compact::cap_hash_map(&mut self.link_metadata_cache, 192, None);
        crate::mem_compact::cap_hash_map(&mut self.composer_sticker_cache, 48, None);
        crate::mem_compact::cap_hash_map(&mut self.sticker_pack_items, 16, None);
        crate::mem_compact::cap_hash_map(&mut self.group_members_map, 48, active_tid.as_ref());
        crate::mem_compact::cap_hash_map(&mut self.group_stats_cache, 24, active_tid.as_ref());
        crate::mem_compact::cap_hash_map(&mut self.edit_history_cache, 48, None);
        crate::mem_compact::cap_hash_map(&mut self.failed_stickers, 384, None);
        crate::mem_compact::cap_hash_map(&mut self.map_textures, 16, None);
        crate::mem_compact::cap_hash_map(&mut self.failed_maps, 96, None);
        crate::mem_compact::cap_hash_map(&mut self.polls, 96, None);
        crate::mem_compact::cap_hash_map(&mut self.user_online_map, 384, None);
        crate::mem_compact::cap_hash_map(&mut self.doc_preview_errors, 96, None);
        if self.doc_viewer.is_none() {
            self.doc_viewer_textures = None;
        }
        crate::mem_compact::cap_hash_set(&mut self.notified_msg_ids, 2048);
        crate::zproto_host::release_compiled_cache();
        crate::mem_compact::trim_process_memory(false);
    }

    /// Give back the memory that only a visible window needs.
    ///
    /// Everything cached for drawing goes: no window is on screen, and it is
    /// all rebuilt from the local store and the network when the window comes
    /// back. The heap is then handed back to the OS.
    fn trim_for_background(&mut self) {
        // An empty protected set: even what the last frame drew is evicted.
        let evicted = self
            .texture_lru
            .shrink_to_budget(0, &std::collections::HashSet::new());
        for key in evicted {
            self.sticker_textures.remove(&key);
        }
        self.sticker_textures.shrink_to_fit();
        self.last_frame_textures.clear();
        self.last_frame_textures.shrink_to_fit();
        self.color_emoji.clear();
        crate::mem_compact::trim_process_memory(true);
    }

    /// Evict unprotected cached textures down to `target_budget` bytes when idle or locked.
    pub(crate) fn shrink_idle_textures(&mut self, target_budget: u64) {
        let evicted = self
            .texture_lru
            .shrink_to_budget(target_budget, &self.last_frame_textures);
        for key in evicted {
            self.sticker_textures.remove(&key);
        }
        if self.sticker_textures.capacity() > 64
            && self.sticker_textures.capacity() > self.sticker_textures.len() * 4
        {
            self.sticker_textures.shrink_to_fit();
        }
    }

    pub(super) fn load_selected_local_history(&mut self) {
        if !self.is_logged_in {
            return;
        }
        // Remote gate: a disconnected viewer drops LoadLocalHistory silently and would wedge `local_history_request`; when connected the daemon serves it (gate silently).
        if self.remote && !ipc_client::is_connected() {
            return;
        }
        let Some(thread) = self.threads.get(self.selected_thread_index) else {
            return;
        };
        let Some(worker) = WORKER_TX.get() else {
            return;
        };
        let epoch = crate::account_manager::account_epoch();
        if self
            .local_history_request
            .as_ref()
            .is_some_and(|r| r.targets(&self.user_uin, &thread.id, epoch))
        {
            return;
        }
        self.local_history_sequence = self.local_history_sequence.wrapping_add(1);
        let request = LocalHistoryRequest::new(
            &self.user_uin,
            &thread.id,
            epoch,
            self.local_history_sequence,
        );
        if worker.send(WorkerCmd::LoadLocalHistory(request.clone())).is_ok() {
            self.local_history_request = Some(request);
            self.local_history_failed = false;
        }
    }

    /// Tải lại badge nháp + list reminder từ DB acc hiện tại (WaveA1).
    pub(super) fn refresh_draft_reminder_cache(&mut self) {
        if self.draft_reminder_refresh_inflight {
            return;
        }
        self.draft_reminder_refresh_inflight = true;
        let account = self.user_uin.clone();
        let db = crate::store::db_path_for_account(&account);
        let tx = self.event_tx.clone();
        std::thread::spawn(move || {
            let (draft_threads, reminders, drafts) = match crate::store::MessageStore::open(&db) {
                Ok(store) => {
                    let tids = store.list_draft_threads();
                    let drafts = tids
                        .iter()
                        .filter_map(|tid| {
                            store
                                .get_draft(tid)
                                .map(|d| (tid.clone(), d.text, d.reply_ref))
                        })
                        .collect();
                    (tids, store.list_reminders(), drafts)
                }
                Err(_) => (Vec::new(), Vec::new(), Vec::new()),
            };
            let _ = tx.send(GuiEvent::DraftReminderCacheLoaded {
                account,
                draft_threads,
                reminders,
                drafts,
            });
        });
    }

    /// Nhảy tới tin của reminder (đổi thread giữ nháp + QuoteJump highlight) (WaveA1).
    pub(super) fn jump_to_reminder(&mut self, thread_id: &str, msg_id: &str, now: f64) {
        let idx = match self.threads.iter().position(|t| t.id == thread_id) {
            Some(i) => i,
            None => {
                self.show_toast("Hội thoại của tin nhắc không còn trong danh sách");
                return;
            }
        };
        let reference = msg_id.to_string();
        let has_msg = self.threads[idx]
            .messages
            .iter()
            .any(|m| crate::message_navigation::message_matches_reference(m, &reference));
        self.switch_thread_with_draft(idx);
        self.reminder_due_pending
            .retain(|r| !(r.thread_id == thread_id && r.msg_id == msg_id));
        if has_msg {
            self.filter_starred_only = false;
            self.in_chat_search_open = false;
            self.in_chat_search_query.clear();
            self.quote_jump = Some(QuoteJump {
                thread_id: thread_id.to_string(),
                reference,
                highlight_until: now + 5.0,
                scroll_pending: true,
            });
        } else {
            self.show_toast("Chưa tải tin nhắn gốc — hãy tải thêm lịch sử rồi thử lại.");
        }
    }

    /// Hand the worker's poll timer the thread ids/names it maps incoming messages onto.
    fn publish_known_threads(&self) {
        if let Ok(mut known) = KNOWN_THREADS.lock() {
            *known = (
                self.user_uin.clone(),
                self.active_account_epoch,
                self.threads
                    .iter()
                    .map(|t| (t.id.clone(), t.name.clone(), t.is_group))
                    .collect(),
            );
        }
    }
    /// Rebuild `VANISH_THREADS` from the current RAM threads (gui.rs:875).
    /// Called after account switch / hydrate / ThreadsUpdated replace, and to
    /// clear on logout / wipe. Keep in `gui.rs` (not worker) so GUI and sweep
    /// always agree on the watched set.
    fn refresh_vanish_watch(&self) {
        if let Ok(mut watch) = VANISH_THREADS.lock() {
            *watch = (
                self.user_uin.clone(),
                self.active_account_epoch,
                self.threads
                    .iter()
                    .filter(|t| t.vanish.as_ref().is_some_and(|v| v.enabled()))
                    .map(|t| t.id.clone())
                    .collect(),
            );
        }
    }

    /// Re-read the pinned board of the open thread, throttled to one attempt per
    /// `BOARD_PINS_REFRESH_INTERVAL` per thread.
    ///
    /// Parked: no verified server list path exists. `friendboard/list` rejects the request shapes
    /// we can build (error 114), so this only advances the throttle timer and sends nothing. The
    /// pinned strip therefore renders local `is_pinned` state only and makes no server-sync
    /// claim. Once a capture verifies a list shape, send the existing
    /// `WorkerCmd::RefreshBoardPins { thread_id, is_group }` here (its
    /// `GuiEvent::BoardPinsUpdated` handler already stays silent on error); the read-back may
    /// also arrive from socket control events (`pin_message` / `unpin_topic`).
    fn maybe_refresh_board_pins(&mut self, now: f64) {
        let Some(thread_id) = self
            .threads
            .get(self.selected_thread_index)
            .map(|t| t.id.clone())
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        let throttled = self
            .last_board_pins_refresh
            .as_ref()
            .is_some_and(|(last_thread, last_at)| {
                *last_thread == thread_id
                    && now - *last_at < BOARD_PINS_REFRESH_INTERVAL.as_secs_f64()
            });
        if throttled {
            return;
        }
        self.last_board_pins_refresh = Some((thread_id, now));
    }

    fn persist_threads_async(&self) {
        self.publish_known_threads();
        if self.account_switch_in_flight || !crate::account_manager::is_safe_uin(&self.user_uin) {
            return;
        }
        let mut snapshot = self.threads.clone();
        // Optimistic Pending/Failed bubbles are UI-only: the durable pending_sends row owns
        // them, so a restart never resurrects a stuck fake message from the messages table.
        for t in &mut snapshot {
            t.messages.retain(|m| {
                !crate::chat::is_unacked_local_send(m)
                    && !(m.is_outgoing
                        && matches!(
                            m.delivery,
                            crate::message_model::DeliveryState::Pending
                                | crate::message_model::DeliveryState::Failed
                        ))
            });
        }
        if let Some(wtx) = WORKER_TX.get() {
            let _ = wtx.send(WorkerCmd::PersistThreads {
                uin: self.user_uin.clone(),
                epoch: self.active_account_epoch,
                threads: snapshot,
            });
        }
    }
    /// Chạy script on_message/on_keyword cho các tin mới (worker thread, không block UI).
    /// Chỉ script đúng thread + đúng trigger mới chạy; outbox drain qua WorkerCmd::SendMessage.
    fn run_message_scripts(
        db: &str,
        _uin: &str,
        thread_id: &str,
        snapshot: &[Thread],
        fresh: &[ChatMessage],
        tx: &std::sync::mpsc::Sender<GuiEvent>,
    ) {
        let store = match crate::store::MessageStore::open(db) {
            Ok(s) => s,
            Err(_) => return,
        };
        let scripts = store.list_thread_scripts(thread_id);
        if scripts.is_empty() {
            return;
        }
        for s in scripts.iter().filter(|s| s.enabled) {
            let kind = crate::thread_script::parse_trigger(&s.trigger, &s.trigger_arg);
            for m in fresh {
                if !crate::thread_script::trigger_fires_on_message(&kind, &m.text) {
                    continue;
                }
                let ev = crate::thread_script::ScriptEvent::message(&m.text, &m.sender);
                match crate::thread_script::run_script(db, snapshot, thread_id, s, &ev) {
                    Ok(out) => {
                        for o in out.outbox {
                            if let Some(wtx) = WORKER_TX.get() {
                                let is_group = snapshot
                                    .iter()
                                    .find(|t| t.id == o.thread_id)
                                    .map(|t| t.is_group)
                                    .unwrap_or(false);
                                let _ = wtx.send(WorkerCmd::SendMessage {
                                    client_message_id: String::new(),
                                    to_id: o.thread_id.clone(),
                                    text: o.text.clone(),
                                    is_group,
                                });
                            }
                        }
                        for t in out.toasts {
                            let _ = tx.send(GuiEvent::ScriptToast {
                                thread_id: thread_id.to_string(),
                                message: t,
                            });
                        }
                        if !out.output.is_empty() {
                            let _ = tx.send(GuiEvent::ScriptToast {
                                thread_id: thread_id.to_string(),
                                message: format!("⚙️ {}: {}", s.name, out.output),
                            });
                        }
                        let _ = tx.send(GuiEvent::ScriptLogsUpdated {
                            thread_id: thread_id.to_string(),
                        });
                    }
                    Err(e) => {
                        crate::thread_script::persist_error_log(db, thread_id, &s.name, &e.to_string());
                        let _ = tx.send(GuiEvent::ScriptLogsUpdated {
                            thread_id: thread_id.to_string(),
                        });
                    }
                }
            }
        }
    }


    /// Flush every debounced group note now, on a spawned thread per note.
    ///
    /// Called on group switch, merge, or drawer close so typed text is not
    /// lost; completion lands via [`GuiEvent::GroupNoteSaved`], which clears
    /// the pending mark on success and keeps it for retry on failure.
    fn flush_group_note_pending(&mut self) {
        if self.group_note_edited_at.is_empty() {
            return;
        }
        let ids: Vec<String> = self.group_note_edited_at.keys().cloned().collect();
        for tid in ids {
            let draft = self.group_note_drafts.get(&tid).cloned().unwrap_or_default();
            let uin = self.user_uin.clone();
            let tx = self.event_tx.clone();
            std::thread::spawn(move || {
                let db = crate::store::db_path_for_account(&uin);
                let result = crate::store::MessageStore::open(&db).and_then(|mut st| {
                    st.set_group_note(&tid, &draft, chrono::Local::now().timestamp())
                });
                match result {
                    Ok(()) => {
                        let saved_at =
                            crate::clock::message_time(chrono::Local::now().timestamp_millis());
                        let _ = tx.send(GuiEvent::GroupNoteSaved {
                            thread_id: tid,
                            saved_at_label: format!("Đã lưu {saved_at}"),
                            error: None,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(GuiEvent::GroupNoteSaved {
                            thread_id: tid,
                            saved_at_label: String::new(),
                            error: Some(e.to_string()),
                        });
                    }
                }
            });
        }
    }

    /// Update the lock-screen state and mirror it to the live flag shared with
    /// the embedded REST/MCP server, so App Lock takes effect there immediately.
    pub(super) fn set_app_locked(&mut self, locked: bool) {
        self.app_locked = locked;
        self.app_locked_shared
            .store(locked, std::sync::atomic::Ordering::Release);
    }

    /// Activate the application lock screen and close transient modals, popovers, and viewers.
    pub(super) fn lock_now(&mut self, ctx: &egui::Context) {
        self.set_app_locked(true);
        self.incoming_popup = None;
        self.toast_notice = None;
        self.toast_reveal_path = None;
        self.settings_modal_open = false;
        self.contacts_view_open = false;
        self.feed_modal_open = false;
        self.saved_modal_open = false;
        self.profile_menu_open = false;
        self.sync_popover_open = false;
        self.sync_btn_rect = None;
        self.wipe_confirm_open = false;
        self.logout_confirm_open = false;
        self.phone_modal_open = false;
        self.schedule_modal_open = false;
        self.reminder_modal_open = false;
        self.remind_custom_open = false;
        self.folder_modal_open = false;
        self.update_modal_open = false;
        self.dev_panel_open = false;
        self.image_viewer = None;
        self.image_print_modal = None;
        self.photo_editor_loading = None;
        self.map_viewer = None;
        self.stop_video_playback();
        self.video_player = None;
        self.doc_viewer = None;
        self.doc_viewer_source_url = None;
        self.pending_gallery_doc_preview = None;
        self.doc_viewer_textures = None;
        self.forward_msg = None;
        self.forward_selected_ids.clear();
        self.forward_note.clear();
        self.multi_forward_selection.clear();
        self.multi_forward_thread_id.clear();
        self.forward_batch.clear();
        self.reactions_dialog = None;
        self.pending_delete_thread = None;
        self.pending_leave_group = None;
        self.editing_message = None;
        self.edit_history_open = None;
        self.remind_pick_msg = None;
        self.vanish_picker_open = false;
        self.sticker_picker_open = false;
        self.sticker_picker_last_rect = None;
        self.in_chat_search_open = false;
        self.unlocked_hidden_threads.clear();
        self.hidden_pin_modal = None;
        self.hidden_pin_search_cache = (String::new(), false);
        self.app_lock_ui.clear_sensitive_on_lock();
        self.compact_session_memory();
        self.shrink_idle_textures(4 * 1024 * 1024);
        crate::mem_compact::trim_process_memory(true);
        ctx.request_repaint();
        self.sync_daemon_prefs();
    }

    /// Conversations whose banner preview must be masked for one snapshot:
    /// the explicit preview-hidden setting unioned with the hidden threads
    /// that this viewer session has not unlocked (see
    /// [`crate::ipc::DaemonPrefs`]).
    fn derived_preview_hidden_threads(
        explicit: &HashSet<String>,
        hidden: &HashSet<String>,
        unlocked: &HashSet<String>,
    ) -> std::collections::BTreeSet<String> {
        let mut derived: std::collections::BTreeSet<String> =
            explicit.iter().cloned().collect();
        derived.extend(
            hidden
                .iter()
                .filter(|tid| !unlocked.contains(*tid))
                .cloned(),
        );
        derived
    }

    /// Snapshot the daemon-owner prefs from live GUI state (see
    /// [`crate::ipc::DaemonPrefs`] for the frozen field semantics).
    pub(crate) fn build_daemon_prefs(&self) -> crate::ipc::DaemonPrefs {
        Self::build_prefs_from(
            &self.settings,
            &self.unlocked_hidden_threads,
            self.app_locked,
            self.app_lock_config.hide_notifications_when_locked,
        )
    }

    /// Pure snapshot builder shared by the live app and its unit test.
    fn build_prefs_from(
        settings: &AppSettings,
        unlocked_hidden_threads: &HashSet<String>,
        app_locked: bool,
        hide_when_locked: bool,
    ) -> crate::ipc::DaemonPrefs {
        crate::ipc::DaemonPrefs {
            enable_notifications: settings.enable_notifications,
            sound: settings.play_notification_sound,
            tray_bubble_mode: settings.tray_bubble_mode,
            muted_threads: settings.muted_threads.clone(),
            hidden_threads: settings.hidden_threads.iter().cloned().collect(),
            preview_hidden_threads: Self::derived_preview_hidden_threads(
                &settings.preview_hidden_threads,
                &settings.hidden_threads,
                unlocked_hidden_threads,
            ),
            privacy_blockers: crate::ipc::PrivacyBlockers {
                typing: settings.block_typing,
                delivered: settings.block_delivered,
                seen: settings.block_seen,
            },
            app_locked,
            hide_when_locked,
            dnd_until: Self::active_dnd_until(settings),
        }
    }

    /// The DND expiry to mirror to the daemon: `0` unless DND is still active
    /// at `now`, in unix seconds.
    fn current_dnd_until(&self) -> u64 {
        Self::active_dnd_until(&self.settings)
    }

    /// Active DND expiry of `settings` in unix seconds, `0` when inactive.
    fn active_dnd_until(settings: &AppSettings) -> u64 {
        let now = crate::login::unix_now();
        if settings.dnd_active_at(now) {
            settings.dnd_until.max(0) as u64
        } else {
            0
        }
    }

    /// Whether the live settings still match the last synced snapshot.
    /// Reference comparisons only (no per-frame cloning of the mute/hidden
    /// maps), so the end-of-frame catch-all stays cheap.
    fn daemon_prefs_unchanged(&self) -> bool {
        let Some(last) = self.daemon_prefs_last_sent.as_ref() else {
            return false;
        };
        last.enable_notifications == self.settings.enable_notifications
            && last.sound == self.settings.play_notification_sound
            && last.tray_bubble_mode == self.settings.tray_bubble_mode
            && last.muted_threads == self.settings.muted_threads
            && last.hidden_threads.len() == self.settings.hidden_threads.len()
            && last
                .hidden_threads
                .iter()
                .all(|tid| self.settings.hidden_threads.contains(tid))
            && last.privacy_blockers.typing == self.settings.block_typing
            && last.privacy_blockers.delivered == self.settings.block_delivered
            && last.privacy_blockers.seen == self.settings.block_seen
            && last.app_locked == self.app_locked
            && last.hide_when_locked == self.app_lock_config.hide_notifications_when_locked
            && last.dnd_until == self.current_dnd_until()
            && last.preview_hidden_threads.iter().all(|tid| {
                self.settings.preview_hidden_threads.contains(tid)
                    || (self.settings.hidden_threads.contains(tid)
                        && !self.unlocked_hidden_threads.contains(tid))
            })
            && self
                .settings
                .preview_hidden_threads
                .iter()
                .all(|tid| last.preview_hidden_threads.contains(tid))
            && self.settings.hidden_threads.iter().all(|tid| {
                self.unlocked_hidden_threads.contains(tid)
                    || last.preview_hidden_threads.contains(tid)
            })
    }

    /// Push daemon-owner prefs when they changed (cheap diff; no-op
    /// otherwise). Each emission bumps the monotonic epoch.
    ///
    /// Writers covered by the end-of-frame call in `update_frame`: every
    /// settings toggle in `modals.rs` (notifications, sound, tray bubble,
    /// privacy blockers), the app-lock UI writers in `app_lock_ui.rs`
    /// (lock/unlock, hide-when-locked), and the mute/hidden event handlers in
    /// this module and `workspace.rs`. `lock_now` and `apply_hide_thread`
    /// also call it directly so a lock or hide is never a frame late.
    ///
    /// Remote mode queues the wire sync for the IPC manager (which resends
    /// the newest one right after every attach `Hello`); standalone mode
    /// applies the same process-level path locally.
    pub(crate) fn sync_daemon_prefs(&mut self) {
        if !self.daemon_prefs_force && self.daemon_prefs_unchanged() {
            return;
        }
        let prefs = self.build_daemon_prefs();
        self.daemon_prefs_epoch = self.daemon_prefs_epoch.saturating_add(1).max(1);
        self.daemon_prefs_last_sent = Some(prefs.clone());
        self.daemon_prefs_force = false;
        if self.remote {
            ipc_client::queue_daemon_prefs(prefs.to_wire_cmd(self.daemon_prefs_epoch));
        } else {
            prefs.apply_process_state();
            if !prefs.notifications_active() || !prefs.sound {
                self.call_sound_tracker.silence_loops();
                crate::media::stop_call_sounds();
            }
        }
    }

    /// Drive the single-process call sounds for one trigger.
    ///
    /// Remote mode stays silent because the daemon owns call sounds
    /// there (ADR 0005, D7 as amended). The tracker keeps its own
    /// connected history, so the gates read current settings directly
    /// instead of the overlay the terminal arm is about to clear.
    fn drive_call_sound(
        &mut self,
        trigger: crate::media::CallSoundTrigger,
        caller_muted: bool,
    ) {
        if self.remote {
            return;
        }
        let sound_on =
            self.settings.play_notification_sound && self.settings.enable_notifications;
        let dnd_active = self
            .settings
            .dnd_active_at(crate::login::unix_now());
        let action = self
            .call_sound_tracker
            .on_event(trigger, sound_on, dnd_active, caller_muted);
        crate::media::apply_call_sound_action(action);
    }

    pub(super) fn is_thread_hidden(&self, tid: &str, presentation_hidden: bool) -> bool {
        self.settings.hidden_threads.contains(tid) || presentation_hidden
    }

    pub(super) fn is_thread_archived(&self, tid: &str, is_group: bool) -> bool {
        self.archived_state.is_archived(tid, is_group)
    }

    pub(super) fn begin_archived_thread_toggle(
        &mut self,
        tid: &str,
        is_group: bool,
        archive: bool,
    ) -> (bool, u64) {
        let res = self.archived_state.begin_toggle(tid, is_group, archive);
        self.archived_ui_rev = self.archived_ui_rev.wrapping_add(1);
        self.thread_list_cache = None;
        res
    }

    pub(super) fn restore_split_priority_inbox_for_uin(&mut self, uin: Option<&str>) {
        let effective = crate::chat::resolve_split_priority_inbox_for_uin(
            uin,
            &self.settings.split_priority_inbox_by_uin,
        );
        if self.settings.split_priority_inbox != effective {
            self.settings.split_priority_inbox = effective;
            if !effective && self.thread_filter == ThreadFilter::Other {
                self.thread_filter = ThreadFilter::All;
            }
            self.archived_ui_rev = self.archived_ui_rev.wrapping_add(1);
            self.thread_list_cache = None;
        }
    }

    pub(super) fn is_thread_stranger(&self, t: &Thread) -> bool {
        crate::chat::is_stranger_thread(t, &self.friend_ids, &self.send2me_id, &self.user_uin)
    }

    pub(super) fn reset_archived_chat_state(&mut self, next_uin: Option<&str>) {
        self.archived_state.reset();
        self.split_priority_state.reset();
        self.settings.split_priority_inbox = crate::chat::resolve_split_priority_inbox_for_uin(
            next_uin,
            &self.settings.split_priority_inbox_by_uin,
        );
        self.archived_ui_rev = self.archived_ui_rev.wrapping_add(1);
        if self.thread_filter == ThreadFilter::Other {
            self.thread_filter = ThreadFilter::All;
        }
        self.thread_list_cache = None;
    }

    pub(super) fn on_split_priority_inbox_toggled(&mut self, enabled: bool, previous: bool) {
        if !enabled && self.thread_filter == ThreadFilter::Other {
            self.thread_filter = ThreadFilter::All;
        }
        if !self.user_uin.is_empty() {
            self.settings
                .split_priority_inbox_by_uin
                .insert(self.user_uin.clone(), enabled);
        }
        self.archived_ui_rev = self.archived_ui_rev.wrapping_add(1);
        self.thread_list_cache = None;
        self.settings.save();
        if self.is_logged_in && !self.user_uin.is_empty() {
            let (rollback_target, op_seq) = self.split_priority_state.begin_toggle(previous);
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::SetSplitPriorityInbox {
                    uin: self.user_uin.clone(),
                    activation_gen: crate::account_manager::account_epoch(),
                    enabled,
                    previous: rollback_target,
                    op_seq,
                });
            }
        }
    }

    /// Whether previews for `tid` must be fully masked: hidden and not
    /// unlocked in this viewer session, in both standalone and remote modes
    /// (the app-lock mask still wins separately).
    pub(super) fn is_thread_hidden_locked(
        &self,
        tid: &str,
        presentation_hidden: bool,
    ) -> bool {
        self.is_thread_hidden(tid, presentation_hidden)
            && !self.unlocked_hidden_threads.contains(tid)
    }

    pub(super) fn open_hidden_pin_modal(&mut self, action: HiddenPinAction) {
        self.hidden_pin_modal = Some(HiddenPinModalState {
            action,
            current_pin: String::new(),
            new_pin: String::new(),
            confirm_pin: String::new(),
            error: None,
            focus_pending: true,
        });
    }

    pub(super) fn apply_hide_thread(&mut self, tid: String, is_group: bool, hide: bool) {
        let prev_hidden = self.is_thread_hidden(
            &tid,
            self.threads
                .iter()
                .find(|t| t.id == tid)
                .map(|t| t.presentation.hidden)
                .unwrap_or(false),
        );
        if hide {
            self.settings.hidden_threads.insert(tid.clone());
            self.unlocked_hidden_threads.remove(&tid);
        } else {
            self.settings.hidden_threads.remove(&tid);
            self.unlocked_hidden_threads.remove(&tid);
        }
        if let Some(th) = self.threads.iter_mut().find(|t| t.id == tid) {
            th.presentation.hidden = hide;
        }
        if hide {
            let cur_is_tid = self
                .threads
                .get(self.selected_thread_index)
                .is_some_and(|t| t.id == tid);
            if cur_is_tid {
                if let Some(next_idx) = self.threads.iter().position(|t| {
                    t.id != tid && !self.settings.hidden_threads.contains(&t.id) && !t.presentation.hidden
                }) {
                    self.switch_thread_with_draft(next_idx);
                }
            }
        }
        self.thread_list_cache = None;
        self.settings.save();
        self.persist_threads_async();
        let op_seq = self.begin_thread_flag_op(
            ThreadFlagKind::Hide,
            &tid,
            ThreadFlagPrev::Hide {
                hidden: prev_hidden,
            },
        );
        self.sync_daemon_prefs();
        if let Some(tx) = WORKER_TX.get() {
            let _ = tx.send(WorkerCmd::HideThread {
                thread_id: tid,
                is_group,
                hide,
                op_seq,
            });
        }
    }

    /// Remove one thread from RAM and the local store after the daemon
    /// acknowledged a destructive action (`GroupLeft` success,
    /// `ThreadDeleted` success).
    ///
    /// Remote-only: standalone mode performs the same removal before sending
    /// the command, so this is a no-op there and its ordering is unchanged.
    pub(super) fn apply_remote_thread_removed(&mut self, tid: &str) {
        if !self.remote {
            return;
        }
        let uin = self.user_uin.clone();
        let tid_bg = tid.to_string();
        std::thread::spawn(move || {
            let db = crate::store::db_path_for_account(&uin);
            if let Ok(mut store) = crate::store::MessageStore::open(&db) {
                let _ = store.delete_thread(&tid_bg);
            }
        });
        if let Some(pos) = self.threads.iter().position(|t| t.id == tid) {
            self.threads.remove(pos);
            if self.selected_thread_index >= self.threads.len() && !self.threads.is_empty() {
                self.selected_thread_index = self.threads.len() - 1;
            }
        }
        self.persist_threads_async();
    }

    /// Reconcile one pin/mark-unread/hide mutation outcome: confirm the newest
    /// optimistic update, or restore its exact previous state with a Vietnamese
    /// toast naming the failed action. A snapshot carried by the same event is
    /// applied afterwards, so server truth wins over both. Returns whether the
    /// event was the newest op for this flag (stale events change nothing). Bulk
    /// ops registered with suppression skip only the success toast (their caller
    /// already showed a summary); failure toasts are always shown.
    fn reconcile_thread_flag(
        &mut self,
        ctx: &egui::Context,
        kind: ThreadFlagKind,
        tid: &str,
        desired: bool,
        ok: bool,
        error: Option<&str>,
        op_seq: u64,
    ) -> bool {
        let Some((prev, suppress_ok_toast)) =
            self.take_thread_flag_op(kind, tid, op_seq)
        else {
            return false;
        };
        if ok {
            if kind == ThreadFlagKind::Hide {
                self.apply_hidden_flag_state(tid, desired);
            }
            if suppress_ok_toast {
                return true;
            }
            let done = match (kind, desired) {
                (ThreadFlagKind::Pin, true) => "📌 Đã ghim hội thoại",
                (ThreadFlagKind::Pin, false) => "Đã bỏ ghim hội thoại",
                (ThreadFlagKind::MarkUnread, true) => "Đã đánh dấu chưa đọc",
                (ThreadFlagKind::MarkUnread, false) => "Đã đánh dấu đã đọc",
                (ThreadFlagKind::Hide, true) => {
                    if self.settings.has_hidden_chat_pin() {
                        "🙈 Đã ẩn trò chuyện (nhập mã PIN vào ô Tìm kiếm để mở lại)"
                    } else {
                        "🙈 Đã ẩn trò chuyện (gõ tên vào ô Tìm kiếm để mở lại)"
                    }
                }
                (ThreadFlagKind::Hide, false) => "Đã bỏ ẩn trò chuyện",
            };
            self.show_toast(done);
            return true;
        }
        let action = match (kind, desired) {
            (ThreadFlagKind::Pin, true) => "Ghim hội thoại",
            (ThreadFlagKind::Pin, false) => "Bỏ ghim hội thoại",
            (ThreadFlagKind::MarkUnread, true) => "Đánh dấu chưa đọc",
            (ThreadFlagKind::MarkUnread, false) => "Đánh dấu đã đọc",
            (ThreadFlagKind::Hide, true) => "Ẩn trò chuyện",
            (ThreadFlagKind::Hide, false) => "Bỏ ẩn trò chuyện",
        };
        let detail = error.map(|e| format!(": {e}")).unwrap_or_default();
        self.show_toast(format!("❌ {action} thất bại{detail}"));
        match prev {
            ThreadFlagPrev::Pin {
                pinned,
                list_index,
                thread_pinned,
            } => {
                if pinned {
                    if let Some(cur) = self.settings.pinned_threads.iter().position(|x| x == tid) {
                        if let Some(idx) = list_index {
                            if cur != idx {
                                let id = self.settings.pinned_threads.remove(cur);
                                let at = idx.min(self.settings.pinned_threads.len());
                                self.settings.pinned_threads.insert(at, id);
                            }
                        }
                    } else {
                        let at = list_index
                            .unwrap_or(self.settings.pinned_threads.len())
                            .min(self.settings.pinned_threads.len());
                        self.settings.pinned_threads.insert(at, tid.to_string());
                    }
                } else {
                    self.settings.pinned_threads.retain(|x| x != tid);
                }
                if let Some(tp) = thread_pinned {
                    if let Some(th) = self.threads.iter_mut().find(|t| t.id == tid) {
                        th.presentation.pinned = tp;
                    }
                }
                self.thread_list_cache = None;
                self.settings.save();
                self.persist_threads_async();
            }
            ThreadFlagPrev::MarkUnread {
                unread,
                reaction_unread,
                marked_unread,
            } => {
                match unread {
                    Some(v) => {
                        self.unread_counts.insert(tid.to_string(), v);
                    }
                    None => {
                        self.unread_counts.remove(tid);
                    }
                }
                match reaction_unread {
                    Some(v) => {
                        self.reaction_unread_counts.insert(tid.to_string(), v);
                    }
                    None => {
                        self.reaction_unread_counts.remove(tid);
                    }
                }
                if let Some(mu) = marked_unread {
                    if let Some(th) = self.threads.iter_mut().find(|t| t.id == tid) {
                        th.unread.marked_unread = mu;
                    }
                }
                self.persist_threads_async();
                let total_unread: usize = self.unread_counts.values().sum();
                let title = if total_unread > 0 {
                    format!("({total_unread}) ctdozlite")
                } else {
                    "ctdozlite".to_string()
                };
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
            }
            ThreadFlagPrev::Hide { hidden } => self.apply_hidden_flag_state(tid, hidden),
        }
        true
    }

    /// Assign the sequence of one optimistic flag change and stash the exact
    /// state it replaces. A newer op for the same flag supersedes the entry.
    fn begin_thread_flag_op(
        &mut self,
        kind: ThreadFlagKind,
        tid: &str,
        prev: ThreadFlagPrev,
    ) -> u64 {
        self.begin_thread_flag_op_inner(kind, tid, prev, false)
    }

    /// Like [`Self::begin_thread_flag_op`], but the caller shows one bulk
    /// summary toast for the whole batch (ResetAll), so the per-thread success
    /// toast is suppressed; failure toasts still fire per thread.
    fn begin_thread_flag_op_bulk(
        &mut self,
        kind: ThreadFlagKind,
        tid: &str,
        prev: ThreadFlagPrev,
    ) -> u64 {
        self.begin_thread_flag_op_inner(kind, tid, prev, true)
    }

    /// Stash one optimistic op with its success-toast suppression flag.
    fn begin_thread_flag_op_inner(
        &mut self,
        kind: ThreadFlagKind,
        tid: &str,
        prev: ThreadFlagPrev,
        suppress_ok_toast: bool,
    ) -> u64 {
        let seq = next_thread_flag_op_seq();
        self.thread_flag_pending
            .insert((kind, tid.to_string()), (seq, prev, suppress_ok_toast));
        seq
    }

    /// Remove and return the stashed state (and its suppression flag) only when
    /// `op_seq` is still the newest op for the flag; stale or unknown events
    /// return `None`.
    fn take_thread_flag_op(
        &mut self,
        kind: ThreadFlagKind,
        tid: &str,
        op_seq: u64,
    ) -> Option<(ThreadFlagPrev, bool)> {
        let key = (kind, tid.to_string());
        let is_newest = matches!(
            self.thread_flag_pending.get(&key),
            Some((seq, ..)) if *seq == op_seq
        );
        if is_newest {
            self.thread_flag_pending
                .remove(&key)
                .map(|(_, prev, suppress_ok_toast)| (prev, suppress_ok_toast))
        } else {
            None
        }
    }

    /// Set the hidden flag of one thread without sending a worker command.
    fn apply_hidden_flag_state(&mut self, tid: &str, hidden: bool) {
        if hidden {
            self.settings.hidden_threads.insert(tid.to_string());
        } else {
            self.settings.hidden_threads.remove(tid);
        }
        self.unlocked_hidden_threads.remove(tid);
        if let Some(th) = self.threads.iter_mut().find(|t| t.id == tid) {
            th.presentation.hidden = hidden;
        }
        self.thread_list_cache = None;
        self.settings.save();
        self.persist_threads_async();
    }

    /// Replace local pinned-thread state with an authoritative server list.
    fn apply_pinned_snapshot(&mut self, pinned_ids: &[String]) {
        let sanitized = crate::chat::sanitize_pinned_thread_ids(pinned_ids);
        self.settings.pinned_threads = sanitized;
        crate::chat::apply_pinned_threads(&mut self.threads, &self.settings.pinned_threads);
        self.thread_list_cache = None;
        self.settings.save();
        self.persist_threads_async();
    }

    pub(super) fn check_search_query_matches_hidden_pin(&mut self, query: &str) -> bool {
        if !self.settings.has_hidden_chat_pin() {
            return false;
        }
        if query.len() != 4 || !query.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        if self.hidden_pin_search_cache.0 != query {
            let matched = crate::app_lock::verify_hidden_pin_digest(
                query,
                &self.settings.hidden_chat_pin_salt,
                &self.settings.hidden_chat_pin_hash,
            );
            self.hidden_pin_search_cache = (query.to_string(), matched);
        }
        self.hidden_pin_search_cache.1
    }

    /// Evaluate in-memory lock preconditions before checking saved credentials on disk.
    fn try_trigger_lock(&mut self, ctx: &egui::Context) -> bool {
        if self.app_locked || !self.app_lock_config.enabled {
            return false;
        }
        let has_creds = crate::account_manager::has_any_saved_credentials();
        if should_trigger_lock_with_creds(&self.app_lock_config, self.app_locked, has_creds) {
            self.lock_now(ctx);
            true
        } else {
            false
        }
    }

    /// Return whether the window is effectively focused (always false while locked).
    pub(super) fn effective_window_focused(&self, ctx: &egui::Context) -> bool {
        combine_effective_focus(ctx.input(|i| i.focused), self.app_locked)
    }

    /// Return whether notification previews and toast text must be masked while locked.
    pub(super) fn should_mask_notifications(&self) -> bool {
        self.app_locked && self.app_lock_config.hide_notifications_when_locked
    }

    /// Apply a DND preset, persist it like sibling settings, and sync it.
    pub(super) fn apply_dnd_preset(&mut self, preset: DndPreset) {
        let now = crate::login::unix_now();
        self.settings.dnd_until = compute_dnd_until(preset, now);
        self.settings.save();
        self.sync_daemon_prefs();
    }

    /// Toggle DND from the tray menu: clear it when active, else one hour.
    pub(super) fn toggle_dnd_from_tray(&mut self) {
        let preset = if self
            .settings
            .dnd_active_at(crate::login::unix_now())
        {
            DndPreset::None
        } else {
            DndPreset::OneHour
        };
        self.apply_dnd_preset(preset);
        self.show_toast(preset.toast());
    }

    /// Return `(title, body, avatar_url)` masked according to `self.should_mask_notifications()`.
    fn mask_notification_payload(
        &self,
        title: &str,
        body: &str,
        avt_url: Option<String>,
        unread_count: usize,
    ) -> (String, String, Option<String>) {
        mask_chat_notification_payload(
            self.should_mask_notifications(),
            title,
            body,
            avt_url,
            unread_count,
        )
    }

    /// Mask a transient toast message when lock-screen notification hiding is active.
    fn mask_toast_if_locked(&self, fallback: &str, text: String) -> String {
        crate::app_lock::mask_toast_text(
            self.app_locked,
            self.app_lock_config.hide_notifications_when_locked,
            fallback,
            text,
        )
    }

    /// Clear the open map viewer modal and all cached map preview textures/states.
    pub(super) fn clear_map_cache_and_viewer(&mut self) {
        self.map_viewer = None;
        self.map_textures.clear();
        self.loading_maps.clear();
        self.failed_maps.clear();
    }

    fn start_backup_operation(
        &mut self,
        status: &str,
        command: impl FnOnce(std::sync::Arc<BackupOperation>) -> WorkerCmd,
    ) {
        let operation = std::sync::Arc::new(BackupOperation {
            account_id: self.user_uin.clone(),
            cancelled: Default::default(),
        });
        if WORKER_TX
            .get()
            .is_some_and(|tx| tx.send(command(operation.clone())).is_ok())
        {
            self.backup_operation = Some(operation);
            self.backup_status = status.into();
        } else {
            self.backup_status = "Không thể khởi động tác vụ sao lưu".into();
        }
    }

    fn matches_backup_operation(&self, operation: &std::sync::Arc<BackupOperation>) -> bool {
        self.is_logged_in
            && self.user_uin == operation.account_id
            && self.user_uin == crate::account_manager::active_uin()
            && self
                .backup_operation
                .as_ref()
                .is_some_and(|pending| std::sync::Arc::ptr_eq(pending, operation))
    }

    fn reset_backup_ui(&mut self) {
        if let Some(operation) = self.backup_operation.take() {
            operation.cancel();
        }
        self.backup_key = zeroize::Zeroizing::new(String::new());
        self.backup_file = None;
        self.backup_status.clear();
    }

    /// Drop per-account workspace caches: group notes/watch/stats/member identities, doc
    /// previews and scripts. Called when the account changes or its thread list is reloaded.
    fn clear_workspace_caches(&mut self) {
        self.group_members_map.clear();
        self.group_note_drafts.clear();
        self.group_note_loaded.clear();
        self.group_note_edited_at.clear();
        self.group_note_save_retry_at.clear();
        self.group_note_saved_label.clear();
        self.group_watch_inputs.clear();
        self.group_watch_cache.clear();
        self.group_stats_cache.clear();
        self.doc_previews.clear();
        self.doc_preview_blobs.clear();
        self.doc_preview_thumbs.clear();
        self.doc_viewer_source_url = None;
        self.pending_gallery_doc_preview = None;
        self.doc_viewer_textures = None;
        self.script_list_cache.clear();
        self.script_editing_id = None;
        self.script_output.clear();
        self.group_note_loading.clear();
        self.group_note_load_error.clear();
        self.group_stats_loading.clear();
        self.group_summary_pending = None;
        self.group_jump_pending = None;
        self.search_generation = self.search_generation.wrapping_add(1);
        self.search_sent_query.clear();
        self.search_debounce_query.clear();
        self.search_dispatched_at = None;
        self.search_db_hits.clear();
        self.media_page_requests.clear();
        self.thread_flag_pending.clear();
    }

    /// Reset UI session state shared across normal logout and forgot-passcode sign-out.
    fn reset_session_ui_after_logout(&mut self) {
        let prev_uin = self.user_uin.clone();
        self.reset_backup_ui();
        self.phone_sync_progress = 0.0;
        self.phone_sync_status.clear();
        self.phone_sync_last_report = None;
        set_backup_media_scope("");
        self.image_viewer = None;
        self.image_print_modal = None;
        self.photo_editor_loading = None;
        self.is_logged_in = false;
        self.account_switch_in_flight = false;
        self.clear_map_cache_and_viewer();
        self.settings.switch_account_preferences(
            Some(&prev_uin),
            "",
            crate::login::unix_now() as i64,
        );
        self.user_name.clear();
        self.user_uin.clear();
        self.user_avatar = None;
        // Remote: clear the active uin by adopting the current epoch verbatim (no bump) and skip save(); a later save must not key under the previous account.
        if self.remote {
            crate::account_manager::adopt_active_account(
                "",
                crate::account_manager::account_epoch(),
            );
        } else {
            crate::account_manager::set_active_uin("");
            self.active_account_epoch = crate::account_manager::account_epoch();
            self.settings.save();
        }
        self.background_unread.clear();
        self.threads.clear();
        self.friend_ids.clear();
        self.send2me_id.clear();
        self.unread_counts.clear();
        self.reaction_unread_counts.clear();
        self.notified_msg_ids.clear();
        if let Ok(mut watch) = VANISH_THREADS.lock() {
            *watch = (String::new(), 0, Vec::new());
        }
        self.selected_thread_index = 0;
        self.local_history_request = None;
        self.local_history_failed = false;
        self.unlocked_hidden_threads.clear();
        self.hidden_pin_modal = None;
        self.hidden_pin_search_cache = (String::new(), false);
        self.reset_archived_chat_state(None);
        attachments::reset_upload_registry();
        self.reset_qr_loading("Đang xin mã QR mới…");
        self.status_msg = "Đã đăng xuất".into();
        self.clear_workspace_caches();
        self.polls.clear();
        self.poll_create_draft = None;
        self.saved_items.clear();
        self.scheduled_items.clear();
        self.clear_pending_texture_uploads();
        self.incoming_popup = None;
        self.reaction_inbox = crate::reactions::ReactionInbox::default();
        self.publish_known_threads();
    }

    /// Clear active thread's unread badge and advance its read-point when focused (#146).
    fn mark_active_thread_read_if_focused(&mut self, ctx: &egui::Context) {
        if !self.effective_window_focused(ctx) {
            return;
        }
        let Some((tid, hidden)) = self
            .threads
            .get(self.selected_thread_index)
            .map(|t| (t.id.clone(), t.presentation.hidden))
        else {
            return;
        };
        if self.is_thread_hidden_locked(&tid, hidden) {
            return;
        }
        let Some(t) = self.threads.get_mut(self.selected_thread_index) else {
            return;
        };
        let had_unread = self.unread_counts.remove(&tid).is_some();
        let had_react = self.reaction_unread_counts.remove(&tid).is_some();
        if !had_unread && !had_react {
            return;
        }
        for m in &t.messages {
            if !m.id.is_empty() {
                self.notified_msg_ids.insert(m.id.clone());
            }
        }
        if let Some(mid) = advance_thread_read_point(t) {
            let uin_c = self.user_uin.clone();
            std::thread::spawn(move || {
                let db = crate::store::db_path_for_account(&uin_c);
                if let Ok(mut store) = crate::store::MessageStore::open(&db) {
                    let _ = store.set_thread_read(&tid, &mid);
                }
            });
        }
        let total_unread: usize = self.unread_counts.values().sum();
        let title = if total_unread > 0 {
            format!("({total_unread}) ctdozlite")
        } else {
            "ctdozlite".to_string()
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
    }

    /// Drops any pending non-call texture uploads and unblocks their keys in `loading_stickers`.
    fn clear_pending_texture_uploads(&mut self) {
        while let Some((key, _)) = self.pending_texture_uploads.pop_front() {
            self.loading_stickers.remove(&key);
        }
    }

    /// Uploads a decoded image to GPU memory and protects it in `last_frame_textures` until rendered.
    fn upload_decoded_texture(&mut self, ctx: &egui::Context, key: String, image: egui::ColorImage) {
        let options = if is_call_texture_key(&key) {
            TextureOptions::LINEAR
        } else {
            TextureOptions {
                mipmap_mode: Some(egui::TextureFilter::Linear),
                ..TextureOptions::LINEAR
            }
        };
        let bytes = (image.size[0] as u64)
            .saturating_mul(image.size[1] as u64)
            .saturating_mul(4);
        let tex = ctx.load_texture(&key, image, options);
        install_uploaded_texture(
            &mut self.sticker_textures,
            &mut self.texture_lru,
            &mut self.last_frame_textures,
            &mut self.loading_stickers,
            key,
            tex,
            bytes,
            self.active_call.is_some(),
        );
    }

    /// Uploads at most `MAX_TEXTURE_UPLOADS_PER_FRAME` pending textures and schedules another frame if more wait.
    fn drain_pending_texture_uploads(&mut self, ctx: &egui::Context) {
        if self.pending_texture_uploads.is_empty() {
            return;
        }
        let (batch, has_more) = take_pending_upload_batch(
            &mut self.pending_texture_uploads,
            MAX_TEXTURE_UPLOADS_PER_FRAME,
        );
        for (key, PendingTextureUpload { image, backup }) in batch {
            if backup.as_ref().is_some_and(|(scope, _)| !scope.is_current()) {
                self.loading_stickers.remove(&key);
                continue;
            }
            self.upload_decoded_texture(ctx, key, image);
        }
        if has_more {
            ctx.request_repaint();
        }
    }

    fn check_events(&mut self, ctx: &egui::Context) {
        #[cfg(windows)]
        if self.windows_quit_ready {
            return;
        }
        release_cooled_failed_stickers_with_elapsed(
            &mut self.loading_stickers,
            &self.failed_stickers,
            |last_fail| last_fail.elapsed(),
        );
        while let Ok(event) = self.event_rx.try_recv() {
            #[cfg(windows)]
            if self.windows_quit_deadline_secs.is_some()
                && !matches!(&event, GuiEvent::SettingsSaveFailed | GuiEvent::SettingsFlushed)
            {
                continue;
            }
            let startup_summaries = matches!(&event, GuiEvent::StartupThreadsLoaded { .. });
            let live_delivery = matches!(&event, GuiEvent::LiveThreadsUpdated { .. });
            let is_history_delivery = matches!(&event, GuiEvent::HistoryThreadsLoaded { .. });
            let history_user_initiated = matches!(
                &event,
                GuiEvent::HistoryThreadsLoaded {
                    user_initiated: true,
                    ..
                }
            );
            let history_window_edge = match &event {
                GuiEvent::HistoryThreadsLoaded { window_edge_ts, .. } => *window_edge_ts,
                _ => None,
            };
            let cur_epoch = crate::account_manager::account_epoch();
            let event_matches_active = !self.account_switch_in_flight && !self.user_uin.is_empty();
            // Reseed the unread counters after the snapshot merge when an account change cleared them.
            let mut reseed_unread = false;
            let event = match event {
                GuiEvent::StartupThreadsLoaded {
                    account,
                    epoch,
                    threads,
                    name,
                    avatar,
                    send2me_id,
                    is_logged_in,
                    expired,
                } => {
                    // Snapshot identity: on an account change (or first adoption) replace identity
                    // and prefs wholesale; on the same account only present fields overwrite, so a
                    // wire-relayed event never wipes the profile. A signed-out remote snapshot only
                    // updates identity flags.
                    if self.remote && account.is_empty() && !is_logged_in {
                        self.is_logged_in = false;
                        if self.qr_state == QrVisualState::Loading {
                            if let Some(tx) = WORKER_TX.get() {
                                let _ = tx.send(WorkerCmd::RequestQr);
                            }
                        }
                        continue;
                    }
                    if !self.account_switch_in_flight && !account.is_empty() {
                        // Validate the epoch before touching identity or prefs: a stale snapshot must not overwrite them.
                        if epoch != cur_epoch {
                            continue;
                        }
                        let prev_uin = self.user_uin.clone();
                        let account_changed = prev_uin != account;
                        if account_changed {
                            // Per-account reset: drop the previous account's threads/drafts/counters/caches before merging the new snapshot.
                            if !prev_uin.is_empty() {
                                self.flush_group_note_pending();
                                self.clear_map_cache_and_viewer();
                                self.reset_backup_ui();
                                self.phone_sync_progress = 0.0;
                                self.phone_sync_status.clear();
                                self.phone_sync_last_report = None;
                                self.image_viewer = None;
                                self.image_print_modal = None;
                                self.photo_editor_loading = None;
                                self.clear_workspace_caches();
                                self.clear_pending_texture_uploads();
                                self.threads.clear();
                                self.friend_ids.clear();
                                self.unread_counts.clear();
                                reseed_unread = true;
                                self.reaction_unread_counts.clear();
                                self.notified_msg_ids.clear();
                                self.background_unread.remove(&account);
                                self.history_reached_start.clear();
                                self.hydrated_threads.clear();
                                self.hydrating_threads.clear();
                                self.vanish_user_disabled.clear();
                                self.draft_map.clear();
                                self.draft_reply_map.clear();
                                self.draft_threads.clear();
                                self.polls.clear();
                                self.poll_create_draft = None;
                                self.contact_card_picker_open = false;
                                self.contact_card_picker_search.clear();
                                self.contact_card_picker_selected.clear();
                                self.reminder_items.clear();
                                self.reminder_due_pending.clear();
                                self.remind_pick_msg = None;
                                self.remind_custom_open = false;
                                self.remind_custom_input.clear();
                                self.input_message.clear();
                                self.replying_to = None;
                                self.local_history_request = None;
                                self.local_history_failed = false;
                                self.selected_thread_index = 0;
                                self.thread_list_cache = None;
                                self.incoming_popup = None;
                                self.mention_profile_sheet = None;
                                self.feed_profile = None;
                                self.feed_profile_error = None;
                                self.feed_timeline_error = None;
                                self.feed_target_uid.clear();
                                self.feed_loading_profile = false;
                                self.reaction_inbox =
                                    crate::reactions::ReactionInbox::default();
                                self.saved_items.clear();
                                self.thread_flag_pending.clear();
                                self.media_page_requests.clear();
                                self.doc_preview_loading.clear();
                                self.doc_preview_errors.clear();
                                self.sticker_search_query.clear();
                                self.sticker_search_results.clear();
                                self.sticker_search_loading = false;
                                self.gif_search_query.clear();
                                self.gif_search_results.clear();
                                self.gif_search_loading = false;
                                self.gif_search_offset = 0;
                                self.composer_sticker_cache.clear();
                                self.composer_sticker_loading.clear();
                                self.composer_sticker_selected = None;
                                self.feed_avatars.clear();
                                self.feed_avatars_error = None;
                                self.feed_items.clear();
                                self.feed_loading_avatars = false;
                                self.feed_loading_timeline = false;
                                self.hidden_pin_modal = None;
                                self.unlocked_hidden_threads.clear();
                            }
                            self.user_uin = account.clone();
                            self.user_name = name.clone();
                            let old_own_avatar = self.user_avatar.clone();
                            self.user_avatar = avatar.clone().filter(|a| !a.trim().is_empty());
                            invalidate_avatar_texture_for_fresher_url(
                                AvatarTextureCaches {
                    textures: &mut self.sticker_textures,
                    texture_lru: &mut self.texture_lru,
                    last_frame_textures: &mut self.last_frame_textures,
                    pending_uploads: &mut self.pending_texture_uploads,
                    loading_stickers: &mut self.loading_stickers,
                    failed_stickers: &mut self.failed_stickers,
                },
                                old_own_avatar.as_deref(),
                                self.user_avatar.as_deref(),
                            );
                            self.send2me_id = send2me_id.clone();
                            if self.send2me_id.is_empty() {
                                if let Some(cloud) = threads.iter().find(|t| {
                                    !t.is_group && t.name.contains("Cloud của tôi")
                                }) {
                                    self.send2me_id = cloud.id.clone();
                                }
                            }
                            self.is_logged_in = is_logged_in && !expired;
                            // Load the adopted account's saved prefs before the merge applies muted/pinned
                            // settings, and before any save copies the active fields back under this uin
                            // (mirrors boot and AccountSwitched).
                            self.settings.switch_account_preferences(
                                Some(&prev_uin),
                                &account,
                                crate::login::unix_now(),
                            );
                            set_backup_media_scope(&account);
                            self.reset_archived_chat_state(Some(&account));
                            self.refresh_scheduled_items();
                            self.refresh_saved_items();
                        } else {
                            if !name.trim().is_empty() {
                                self.user_name = name.clone();
                            }
                            if avatar.as_deref().is_some_and(|a| !a.trim().is_empty()) {
                                self.user_avatar = avatar.clone();
                            }
                            if !send2me_id.is_empty() {
                                self.send2me_id = send2me_id.clone();
                            }
                            self.is_logged_in =
                                (self.is_logged_in || is_logged_in) && !expired;
                        }
                        if expired {
                            self.is_logged_in = false;
                        }
                        self.active_account_epoch = epoch;
                    }
                    if !event_matches_active
                        && !(self.remote
                            && !self.account_switch_in_flight
                            && !self.user_uin.is_empty()
                            && self.user_uin == account
                            && self.active_account_epoch == epoch
                            && cur_epoch == epoch)
                        || self.user_uin != account
                        || self.active_account_epoch != epoch
                        || cur_epoch != epoch
                    {
                        continue;
                    }
                    GuiEvent::ThreadsUpdated {
                        account,
                        epoch,
                        threads,
                    }
                }
                GuiEvent::SyncThreadsUpdated {
                    account,
                    epoch,
                    threads,
                } => {
                    if !event_matches_active
                        || self.user_uin != account
                        || self.active_account_epoch != epoch
                        || cur_epoch != epoch
                    {
                        continue;
                    }
                    GuiEvent::ThreadsUpdated {
                        account,
                        epoch,
                        threads,
                    }
                }
                GuiEvent::ThreadsUpdated {
                    account,
                    epoch,
                    threads,
                } => {
                    if !event_matches_active
                        || self.user_uin != account
                        || self.active_account_epoch != epoch
                        || cur_epoch != epoch
                    {
                        continue;
                    }
                    GuiEvent::ThreadsUpdated {
                        account,
                        epoch,
                        threads,
                    }
                }
                GuiEvent::LiveThreadsUpdated {
                    account,
                    epoch,
                    threads,
                } => {
                    if !event_matches_active
                        || self.user_uin != account
                        || self.active_account_epoch != epoch
                        || cur_epoch != epoch
                    {
                        continue;
                    }
                    GuiEvent::LiveThreadsUpdated {
                        account,
                        epoch,
                        threads,
                    }
                }
                GuiEvent::HistoryThreadsLoaded {
                    threads,
                    account_uin,
                    epoch,
                    user_initiated,
                    window_edge_ts,
                } => {
                    if !event_matches_active
                        || self.user_uin != account_uin
                        || self.active_account_epoch != epoch
                        || cur_epoch != epoch
                    {
                        continue;
                    }
                    GuiEvent::HistoryThreadsLoaded {
                        threads,
                        account_uin,
                        epoch,
                        user_initiated,
                        window_edge_ts,
                    }
                }
                GuiEvent::FriendsLoaded {
                    account,
                    epoch,
                    ids,
                } => {
                    if !event_matches_active
                        || self.user_uin != account
                        || self.active_account_epoch != epoch
                        || cur_epoch != epoch
                    {
                        continue;
                    }
                    GuiEvent::FriendsLoaded {
                        account,
                        epoch,
                        ids,
                    }
                }
                GuiEvent::RosterUpdated {
                    account,
                    epoch,
                    added_friends,
                    removed_friends,
                    added_groups,
                    removed_groups,
                } => {
                    if !event_matches_active
                        || self.user_uin != account
                        || self.active_account_epoch != epoch
                        || cur_epoch != epoch
                    {
                        continue;
                    }
                    GuiEvent::RosterUpdated {
                        account,
                        epoch,
                        added_friends,
                        removed_friends,
                        added_groups,
                        removed_groups,
                    }
                }
                GuiEvent::MuteSnapshotSynced {
                    account,
                    epoch,
                    mute_map,
                } => {
                    if !event_matches_active
                        || self.user_uin != account
                        || self.active_account_epoch != epoch
                        || cur_epoch != epoch
                    {
                        continue;
                    }
                    GuiEvent::MuteSnapshotSynced {
                        account,
                        epoch,
                        mute_map,
                    }
                }
                GuiEvent::PinnedSnapshotSynced {
                    account,
                    epoch,
                    pinned_ids,
                } => {
                    if !event_matches_active
                        || self.user_uin != account
                        || self.active_account_epoch != epoch
                        || cur_epoch != epoch
                    {
                        continue;
                    }
                    GuiEvent::PinnedSnapshotSynced {
                        account,
                        epoch,
                        pinned_ids,
                    }
                }
                GuiEvent::ThreadFlagReconciled {
                    account,
                    epoch,
                    kind,
                    thread_id,
                    desired,
                    ok,
                    error,
                    snapshot,
                    op_seq,
                } => {
                    if !event_matches_active
                        || self.user_uin != account
                        || self.active_account_epoch != epoch
                        || cur_epoch != epoch
                    {
                        continue;
                    }
                    GuiEvent::ThreadFlagReconciled {
                        account,
                        epoch,
                        kind,
                        thread_id,
                        desired,
                        ok,
                        error,
                        snapshot,
                        op_seq,
                    }
                }
                GuiEvent::MuteEventsReceived {
                    account,
                    epoch,
                    events,
                } => {
                    if !event_matches_active
                        || self.user_uin != account
                        || self.active_account_epoch != epoch
                        || cur_epoch != epoch
                    {
                        continue;
                    }
                    GuiEvent::MuteEventsReceived {
                        account,
                        epoch,
                        events,
                    }
                }
                event => event,
            };
            match event {
                GuiEvent::NotificationAuthorization { request_id, result } => {
                    self.notification_authorization.finish(request_id, result);
                }
                GuiEvent::BackupProgress { operation, phase } => {
                    if self.matches_backup_operation(&operation) && !operation.is_cancelled() {
                        self.backup_status = phase;
                    }
                }
                GuiEvent::BackupKeyRecovered { operation, result } => {
                    if !self.matches_backup_operation(&operation) {
                        continue;
                    }
                    self.backup_operation = None;
                    match result {
                        Ok(key) if !operation.is_cancelled() => {
                            self.backup_key = key;
                            self.backup_status =
                                "Đã xác minh khóa. Hãy chọn Nhập bản sao lưu.".into();
                        }
                        Ok(_) => self.backup_status = "Đã hủy tìm khóa".into(),
                        Err(error) => self.backup_status = error,
                    }
                }
                GuiEvent::SettingsPathPicked {
                    uin,
                    epoch,
                    purpose,
                    pick,
                } => {
                    self.settings_pick_in_flight = false;
                    if crate::chat::matches_account_activation(
                        &uin,
                        epoch,
                        &self.user_uin,
                        crate::account_manager::account_epoch(),
                    ) {
                        self.apply_settings_pick(purpose, pick);
                    }
                }
                GuiEvent::BackupFileSelected { operation, path } => {
                    if !self.matches_backup_operation(&operation) {
                        continue;
                    }
                    self.backup_operation = None;
                    self.backup_status.clear();
                    if let Some(path) = path.filter(|_| !operation.is_cancelled()) {
                        self.backup_key = zeroize::Zeroizing::new(String::new());
                        self.backup_file = Some(path);
                    }
                }
                GuiEvent::BackupImportFinished { operation, result } => {
                    if !self.matches_backup_operation(&operation) {
                        continue;
                    }
                    self.backup_operation = None;
                    self.backup_status = match result {
                        Ok((report, updates, refreshed)) => {
                            for incoming in updates {
                                if let Some(existing) =
                                    self.threads.iter_mut().find(|t| t.id == incoming.id)
                                {
                                    crate::chat::merge_thread_into(existing, incoming, false);
                                } else {
                                    self.threads.push(incoming);
                                }
                            }
                            self.local_history_request = None;
                            self.local_history_failed = false;
                            self.hydrated_threads.clear();
                            self.history_reached_start.clear();
                            format!("Đã nhập {} tin nhắn · {} tệp · {} loại chưa hỗ trợ · {} tệp không có trong sao lưu{}", report.messages_added, report.media_added, report.unsupported_records, report.missing_media, if refreshed { "" } else { " · Không thể làm mới hội thoại, hãy mở lại ứng dụng" })
                        }
                        Err(error) => format!("Không thể nhập bản sao lưu: {error}"),
                    };
                    self.show_toast(self.backup_status.clone());
                }
                GuiEvent::OwnBackupImported { operation, result } => {
                    if !self.matches_backup_operation(&operation) {
                        continue;
                    }
                    self.backup_operation = None;
                    self.backup_status = match result {
                        Ok((report, updates, refreshed)) => {
                            for incoming in updates {
                                if let Some(existing) =
                                    self.threads.iter_mut().find(|t| t.id == incoming.id)
                                {
                                    crate::chat::merge_thread_into(existing, incoming, false);
                                } else {
                                    self.threads.push(incoming);
                                }
                            }
                            self.local_history_request = None;
                            self.local_history_failed = false;
                            self.hydrated_threads.clear();
                            self.history_reached_start.clear();
                            format!("Đã khôi phục bản sao lưu: {} tin nhắn mới · {} hội thoại mới · {} tệp phương tiện{}", report.messages_added, report.threads_added, report.media_added, if refreshed { "" } else { " · Không thể làm mới hội thoại, hãy mở lại ứng dụng" })
                        }
                        Err(error) => format!("Không thể khôi phục bản sao lưu: {error}"),
                    };
                    self.show_toast(self.backup_status.clone());
                }
                GuiEvent::QrReady { qr_login, qr_image } => {
                    let blurred = blur_qr_color_image(&qr_image);
                    self.qr_texture =
                        Some(ctx.load_texture("qr_code_tex", qr_image, TextureOptions::NEAREST));
                    self.qr_blurred_texture =
                        Some(ctx.load_texture("qr_code_blur_tex", blurred, TextureOptions::LINEAR));
                    self.qr_state = QrVisualState::Ready;
                    self.qr_scanned_name.clear();
                    let timeout = qr_login.qr_timeout.max(10);
                    self.qr_timeout_secs = timeout;
                    self.qr_expires_at_ui_time = Some(ctx.input(|i| i.time) + timeout as f64);
                    self.qr_status = "Mở ứng dụng Zalo trên điện thoại và quét mã".into();
                    self.login_in_progress = false;
                }
                GuiEvent::QrScanned { name } => {
                    self.qr_state = QrVisualState::Scanned;
                    self.qr_scanned_name = name.clone();
                    self.qr_expires_at_ui_time = None;
                    self.qr_status =
                        format!("Đã quét bởi {name} — Vui lòng bấm Đăng nhập trên điện thoại…");
                }
                GuiEvent::QrFailed(err) => {
                    self.login_in_progress = false;
                    self.qr_state = QrVisualState::ExpiredOrFailed;
                    self.qr_expires_at_ui_time = None;
                    self.qr_status = err;
                }
                GuiEvent::LoginSuccess { name, uin, avatar } => {
                    // Remote: the daemon owns identity/prefs; mirror the bridge guard so a delayed LoginSuccess for another account cannot switch them.
                    if self.remote
                        && self.is_logged_in
                        && crate::account_manager::active_uin() != uin
                    {
                        continue;
                    }
                    // Đổi acc: flush note pending của acc cũ trước khi đổi identity rồi clear cache workspace.
                    if self.user_uin != uin {
                        self.reset_backup_ui();
                    self.phone_sync_progress = 0.0;
                    self.phone_sync_status.clear();
                    self.phone_sync_last_report = None;
                        set_backup_media_scope(&uin);
                        self.image_viewer = None;
                        self.image_print_modal = None;
                        self.photo_editor_loading = None;
                        self.flush_group_note_pending();
                        self.clear_workspace_caches();
                        self.clear_map_cache_and_viewer();
                        self.clear_pending_texture_uploads();
                        self.reset_archived_chat_state(Some(&uin));
                    } else if !self.is_logged_in {
                        self.reset_archived_chat_state(Some(&uin));
                    } else if !self.split_priority_state.has_in_flight() {
                        self.restore_split_priority_inbox_for_uin(Some(&uin));
                    }
                    let prev_uin = self.user_uin.clone();
                    let is_refresh = self.is_logged_in && self.user_uin == uin;
                    self.is_logged_in = true;
                    self.has_saved_credentials_cached = true;
                    self.pending_add_account_uin = None;
                    self.account_switch_in_flight = false;
                    if !is_refresh || !name.trim().is_empty() {
                        self.user_name = name;
                    }
                    self.user_uin = uin;
                    // Remote: the IPC reader already adopted the daemon's epoch; never bump it
                    // here. Flags/prefs only (the prefs switch below still runs when the account differs).
                    if !self.remote {
                        crate::account_manager::set_active_uin(&self.user_uin);
                        self.active_account_epoch =
                            crate::account_manager::account_epoch();
                    }
                    self.background_unread.remove(&self.user_uin);
                    if !is_refresh {
                        self.settings.switch_account_preferences(
                            Some(&prev_uin),
                            &self.user_uin,
                            crate::login::unix_now() as i64,
                        );
                        self.settings.save();
                    }
                    let incoming_avatar = avatar.filter(|a| !a.trim().is_empty());
                    let old_own_avatar = self.user_avatar.clone();
                    if !is_refresh || incoming_avatar.is_some() {
                        self.user_avatar = incoming_avatar;
                    }
                    invalidate_avatar_texture_for_fresher_url(
                        AvatarTextureCaches {
                    textures: &mut self.sticker_textures,
                    texture_lru: &mut self.texture_lru,
                    last_frame_textures: &mut self.last_frame_textures,
                    pending_uploads: &mut self.pending_texture_uploads,
                    loading_stickers: &mut self.loading_stickers,
                    failed_stickers: &mut self.failed_stickers,
                },
                        old_own_avatar.as_deref(),
                        self.user_avatar.as_deref(),
                    );
                    if !is_refresh {
                        self.threads.clear();
                        self.friend_ids.clear();
                        self.send2me_id.clear();
                        self.unread_counts.clear();
                        self.reaction_unread_counts.clear();
                        self.notified_msg_ids.clear();
                        self.history_reached_start.clear();
                        self.hydrated_threads.clear();
                        self.hydrating_threads.clear();
                        self.local_history_request = None;
                        self.local_history_failed = false;
                        self.vanish_user_disabled.clear();
                        self.draft_map.clear();
                        self.draft_reply_map.clear();
                        self.draft_threads.clear();
                        self.reminder_items.clear();
                        self.reminder_due_pending.clear();
                        self.incoming_popup = None;
                        self.reaction_inbox = crate::reactions::ReactionInbox::default();
                        self.selected_thread_index = 0;
                        self.refresh_scheduled_items();
                        self.refresh_saved_items();
                        self.publish_known_threads();
                    }
                    self.login_in_progress = false;
                    self.composer_sticker_cache.retain(|_, v| !v.is_empty());
                    self.status_msg = "Trực tuyến · Đồng bộ thời gian thực".into();
                    if !self.app_locked {
                        self.app_lock_ui.last_activity_ui_time = ctx.input(|i| i.time);
                    }
                    // The window is a login surface: after sign-in, a `--hidden` launch returns to the background when a tray can bring it back.
                    #[cfg(target_os = "linux")]
                    if self.wants_background
                        && !is_refresh
                        && self.tray.is_some()
                        && tray::host_online()
                        && !crate::background::on_wayland()
                    {
                        enter_background_mode(ctx);
                        self.compact_session_memory();
                        self.trim_for_background();
                    }
                }
                GuiEvent::LoginFailed(err) => {
                    self.login_in_progress = false;
                    self.login_status_msg = format!("Lỗi đăng nhập: {err}");
                }
                GuiEvent::FriendsLoaded { ids, .. } => {
                    if !ids.is_empty() {
                        self.friend_ids = ids;
                        for t in &mut self.threads {
                            if !t.is_group
                                && !crate::chat::is_cloud_thread(t, &self.send2me_id)
                                && !crate::chat::is_oa_or_system_thread(t)
                            {
                                t.presentation.is_friend = Some(self.friend_ids.contains(&t.id));
                            }
                        }
                        self.thread_list_cache = None;
                    }
                }
                GuiEvent::RosterUpdated {
                    added_friends,
                    removed_friends,
                    added_groups,
                    removed_groups,
                    ..
                } => {
                    let mut friend_set_changed = false;
                    for id in removed_friends {
                        friend_set_changed |= self.friend_ids.remove(&id);
                    }
                    for id in added_friends {
                        friend_set_changed |= self.friend_ids.insert(id);
                    }
                    if friend_set_changed {
                        for t in &mut self.threads {
                            if !t.is_group
                                && !crate::chat::is_cloud_thread(t, &self.send2me_id)
                                && !crate::chat::is_oa_or_system_thread(t)
                            {
                                t.presentation.is_friend = Some(self.friend_ids.contains(&t.id));
                            }
                        }
                    }
                    for id in &removed_groups {
                        if self.archived_state.on_group_left(id) {
                            self.archived_ui_rev = self.archived_ui_rev.wrapping_add(1);
                        }
                    }
                    if friend_set_changed
                        || !added_groups.is_empty()
                        || !removed_groups.is_empty()
                    {
                        self.thread_list_cache = None;
                    }
                }
                #[cfg(windows)]
                GuiEvent::SettingsSaveFailed => self.show_toast("Không thể lưu cài đặt."),
                #[cfg(windows)]
                GuiEvent::SettingsFlushed => {
                    self.finish_windows_quit(ctx);
                    break;
                }
                GuiEvent::StartupThreadsLoaded { .. } | GuiEvent::SyncThreadsUpdated { .. } => {}
                GuiEvent::LocalHistoryLoaded { request, thread } => {
                    let focused = self.effective_window_focused(ctx);
                    let block_seen = self.settings.block_seen;
                    let local_uin = self.user_uin.clone();
                    let Some(selected) = self.threads.get_mut(self.selected_thread_index) else {
                        continue;
                    };
                    if !request.is_current(
                        self.local_history_request.as_ref(),
                        &self.user_uin,
                        &selected.id,
                        crate::account_manager::account_epoch(),
                    ) {
                        continue;
                    }
                    if let Some(page) = thread {
                        ensure_cjk_font(ctx, thread_texts(std::slice::from_ref(&page)));
                        crate::chat::merge_thread_into(selected, page, true);
                        if focused {
                            let thread_id = selected.id.clone();
                            let is_group = selected.is_group;
                            if let Some(mid) = advance_thread_read_point(selected) {
                                let thread_id = thread_id.clone();
                                let uin = local_uin;
                                std::thread::spawn(move || {
                                    let db = crate::store::db_path_for_account(&uin);
                                    if let Ok(mut store) = crate::store::MessageStore::open(&db) {
                                        let _ = store.set_thread_read(&thread_id, &mid);
                                    }
                                });
                            }
                            let last_msg_id = selected
                                .messages
                                .last()
                                .map(|m| m.id.clone())
                                .unwrap_or_default();
                            if !block_seen && !last_msg_id.is_empty() {
                                if let Some(tx) = WORKER_TX.get() {
                                    let _ = tx.send(WorkerCmd::SendSeen {
                                        thread_id,
                                        is_group,
                                        last_msg_id,
                                    });
                                }
                            }
                        }
                    } else {
                        self.local_history_failed = true;
                        self.show_toast(
                            "Không tải được tin nhắn đã lưu. Chọn lại hội thoại để thử lại.",
                        );
                    }
                }
                GuiEvent::ThreadsUpdated {
                    threads: updates, ..
                }
                | GuiEvent::LiveThreadsUpdated {
                    threads: updates, ..
                }
                | GuiEvent::HistoryThreadsLoaded {
                    threads: updates, ..
                } => {
                    let parked = self.is_parked_in_windows_tray();
                    let parked_live = parked && live_delivery;
                    if !parked {
                        ensure_cjk_font(ctx, thread_texts(&updates));
                    }
                    if self.is_logged_in && !updates.is_empty() {
                        self.flush_group_note_pending();
                        let prev_selected = self.threads.get(self.selected_thread_index).cloned();
                        let live_ids: HashSet<String> = self
                            .threads
                            .iter()
                            .chain(updates.iter())
                            .filter(|u| !u.id.is_empty() && u.id != "0")
                            .map(|u| u.id.clone())
                            .collect();
                        let update_ids: HashSet<String> = updates
                            .iter()
                            .filter(|u| !u.id.is_empty() && u.id != "0")
                            .map(|u| u.id.clone())
                            .collect();

                        let active_tid = prev_selected
                            .as_ref()
                            .map(|t| t.id.clone())
                            .unwrap_or_default();
                        let is_focused = !parked && self.effective_window_focused(ctx);
                        let mask_notifications = self.should_mask_notifications();
                        let mut new_incoming_alert = false;
                        let mut unread_changed = false;
                        let mut chat_banners: Vec<(String, String, Option<String>)> =
                            Vec::new();
                        let mut watch_toasts: Vec<String> = Vec::new();
                        let mut script_msg_pending: Vec<(String, Vec<ChatMessage>)> = Vec::new();
                        let now_ts = crate::login::unix_now() as i64;
                        let mut changed_member_identities: Vec<(String, String, Option<String>)> =
                            Vec::new();
                        if self.settings.normalize_dnd_at(now_ts) {
                            self.settings.save();
                            self.sync_daemon_prefs();
                        }
                        let dnd_active = self.settings.dnd_active_at(now_ts);
                        for mut nt in updates {
                            let settings_muted_until = crate::unread::active_mute_until(
                                &self.settings.muted_threads,
                                &nt.id,
                                nt.is_group,
                                now_ts,
                            );
                            let incoming_settings_fresh = nt.unread.settings_fresh;
                            crate::unread::apply_muted_settings_to_thread(
                                &self.settings.muted_threads,
                                &mut nt,
                                now_ts,
                            );
                            if let Some(existing) = self.threads.iter_mut().find(|t| t.id == nt.id)
                            {
                                let is_thread_muted = crate::unread::is_thread_muted(
                                    &self.settings.muted_threads,
                                    existing,
                                    now_ts,
                                ) || crate::unread::is_thread_muted(
                                    &self.settings.muted_threads,
                                    &nt,
                                    now_ts,
                                );
                                let was_empty = existing.messages.is_empty();
                                let old_len = existing.messages.len();
                                let old_max_ts = existing
                                    .messages
                                    .iter()
                                    .map(|m| m.ts)
                                    .max()
                                    .unwrap_or(0);
                                let old_ids: std::collections::HashSet<String> = existing
                                    .messages
                                    .iter()
                                    .filter(|m| !m.id.is_empty())
                                    .map(|m| m.id.clone())
                                    .collect();
                                let seen = existing.unread.last_seen_id.as_deref().unwrap_or("");
                                #[cfg(windows)]
                                if parked_live
                                    && !is_thread_muted
                                    && !dnd_active
                                    && self.settings.enable_notifications
                                {
                                    if let Some(tray) = &mut self.windows_tray {
                                        new_incoming_alert |= tray.record_message_alerts(
                                            &self.user_uin,
                                            &nt.id,
                                            &nt.messages,
                                            seen,
                                            self.settings.tray_bubble_mode != TrayBubbleMode::Off,
                                        );
                                    }
                                }
                                let live_unread = parked_live.then(|| {
                                    nt.messages
                                        .iter()
                                        .filter(|m| {
                                            tray_unread_message(m, seen)
                                                && (seen.is_empty() || !old_ids.contains(&m.id))
                                        })
                                        .map(|m| (m.id.clone(), m.sender.clone(), m.text.clone()))
                                        .collect::<Vec<_>>()
                                });
                                let mut nt = nt;
                                if is_history_delivery
                                    && self.vanish_user_disabled.contains(&existing.id)
                                {
                                    nt.vanish = None;
                                }
                                let old_name = existing.name.clone();
                                let old_avatar = existing.avatar.clone();
                                crate::chat::merge_thread_into(existing, nt, true);
                                if let Some(edge) = history_window_edge {
                                    crate::history_sync::trim_below_window(
                                        &mut existing.messages,
                                        edge,
                                    );
                                }
                                invalidate_avatar_texture_for_fresher_url(
                                    AvatarTextureCaches {
                    textures: &mut self.sticker_textures,
                    texture_lru: &mut self.texture_lru,
                    last_frame_textures: &mut self.last_frame_textures,
                    pending_uploads: &mut self.pending_texture_uploads,
                    loading_stickers: &mut self.loading_stickers,
                    failed_stickers: &mut self.failed_stickers,
                },
                                    old_avatar.as_deref(),
                                    existing.avatar.as_deref(),
                                );
                                if existing.name != old_name || existing.avatar != old_avatar {
                                    changed_member_identities.push((
                                        existing.id.clone(),
                                        existing.name.clone(),
                                        existing.avatar.clone(),
                                    ));
                                }
                                merge_thread_muted_state(
                                    existing,
                                    settings_muted_until,
                                    incoming_settings_fresh,
                                    now_ts,
                                );
                                if was_empty
                                    && existing.unread.last_seen_id.is_none()
                                    && !parked_live
                                {
                                    if !parked {
                                        let _ = advance_thread_read_point(existing);
                                    }
                                } else {
                                    let seen = existing.unread.last_seen_id.as_deref().unwrap_or("");
                                    let fresh_unread_ids = live_unread.unwrap_or_else(|| {
                                        collect_fresh_incoming_unread(
                                            &existing.messages,
                                            seen,
                                            &old_ids,
                                            old_max_ts,
                                        )
                                        .into_iter()
                                        .map(|m| (m.id.clone(), m.sender.clone(), m.text.clone()))
                                        .collect()
                                    });
                                    if !fresh_unread_ids.is_empty() {
                                        if self.notified_msg_ids.len() > 8192 {
                                            self.notified_msg_ids.clear();
                                        }
                                        if existing.id == active_tid && is_focused {
                                            for (mid, _, _) in &fresh_unread_ids {
                                                self.notified_msg_ids.insert(mid.clone());
                                            }
                                            self.unread_counts.remove(&existing.id);
                                            if let Some(mid) = advance_thread_read_point(existing) {
                                                let tid_c = existing.id.clone();
                                                let uin_c = self.user_uin.clone();
                                                std::thread::spawn(move || {
                                                    let db = crate::store::db_path_for_account(&uin_c);
                                                    if let Ok(mut store) =
                                                        crate::store::MessageStore::open(&db)
                                                    {
                                                        let _ = store.set_thread_read(&tid_c, &mid);
                                                    }
                                                });
                                            }
                                        } else {
                                            let notify_items: Vec<(String, String, String)> =
                                                fresh_unread_ids
                                                    .into_iter()
                                                    .filter(|(mid, _, _)| {
                                                        self.notified_msg_ids.insert(mid.clone())
                                                    })
                                                    .collect();
                                            let inc_cnt = notify_items.len();
                                            if inc_cnt > 0 {
                                                unread_changed = true;
                                                *self
                                                    .unread_counts
                                                    .entry(existing.id.clone())
                                                    .or_insert(0) += inc_cnt;
                                                if !is_thread_muted
                                                    && !dnd_active
                                                    && !parked
                                                    && !is_history_delivery
                                                {
                                                    new_incoming_alert = true;
                                                    if let Some((_, sender_raw, text_raw)) =
                                                        notify_items.last()
                                                    {
                                                        let unread_for_thread = self
                                                            .unread_counts
                                                            .get(&existing.id)
                                                            .copied()
                                                            .unwrap_or(1);
                                                        let existing_hidden_locked =
                                                            (self.settings.hidden_threads.contains(&existing.id)
                                                                || existing.presentation.hidden)
                                                                && !self.unlocked_hidden_threads.contains(&existing.id);
                                                        push_thread_chat_notification(
                                                            existing,
                                                            sender_raw,
                                                            text_raw,
                                                            unread_for_thread,
                                                            mask_notifications
                                                                || existing_hidden_locked,
                                                            self.settings
                                                                .preview_hidden_threads
                                                                .contains(&existing.id),
                                                            self.settings.tray_bubble_mode,
                                                            &self.sticker_textures,
                                                            &mut self.loading_stickers,
                                                            &self.failed_stickers,
                                                            &mut self.incoming_popup,
                                                            &mut chat_banners,
                                                        );
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                let added = existing.messages.len().saturating_sub(old_len);
                                if added > 0 {
                                    // Group Workspace: toast only live keyword matches (history merges never re-toast), respecting mute and the notifications toggle.
                                    if !is_history_delivery && existing.is_group {
                                        let fresh: Vec<&ChatMessage> = existing
                                            .messages
                                            .iter()
                                            .filter(|m| {
                                                !m.is_outgoing
                                                    && (m.id.is_empty() || !old_ids.contains(&m.id))
                                            })
                                            .collect();
                                        if !fresh.is_empty() {
                                            let hits =
                                                crate::group_watch::match_new_messages(
                                                    &self.user_uin,
                                                    &existing.id,
                                                    &fresh,
                                                );
                                            if !hits.is_empty()
                                                && !is_thread_muted
                                                && !dnd_active
                                                && self.settings.enable_notifications
                                            {
                                                let watch_masked = self
                                                    .settings
                                                    .preview_hidden_threads
                                                    .contains(&existing.id)
                                                    || ((self
                                                        .settings
                                                        .hidden_threads
                                                        .contains(&existing.id)
                                                        || existing.presentation.hidden)
                                                        && !self
                                                            .unlocked_hidden_threads
                                                            .contains(&existing.id));
                                                for h in hits {
                                                    if watch_masked {
                                                        watch_toasts.push(format!(
                                                            "🔔 [{}] {}",
                                                            h.keyword, PREVIEW_HIDDEN_BODY
                                                        ));
                                                    } else {
                                                        watch_toasts.push(format!(
                                                            "🔔 [{}] {}: {}",
                                                            h.keyword, h.sender, h.preview
                                                        ));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    // Script triggers are queued during the merge (avoids borrowing `self.threads`) and skip hydrated history.
                                    if !is_history_delivery {
                                        let fresh_msgs: Vec<ChatMessage> = existing
                                            .messages
                                            .iter()
                                            .filter(|m| {
                                                !m.is_outgoing
                                                    && (m.id.is_empty() || !old_ids.contains(&m.id))
                                            })
                                            .cloned()
                                            .collect();
                                        if !fresh_msgs.is_empty() {
                                            script_msg_pending.push((
                                                existing.id.clone(),
                                                fresh_msgs,
                                            ));
                                        }
                                    }
                                    if existing.id == self.chat_render_window.0 {
                                        self.chat_render_window.1 =
                                            crate::message_navigation::render_limit_after_merge(
                                                &existing.messages,
                                                (!was_empty).then_some(old_max_ts),
                                                self.chat_render_window.1,
                                                added,
                                                history_user_initiated,
                                            );
                                    }
                                }
                            } else if let Some(existing) = self.threads.iter_mut().find(|t| {
                                !update_ids.contains(&t.id)
                                    && crate::chat::threads_represent_same_contact(t, &nt)
                            }) {
                                let mut nt = nt;
                                if is_history_delivery
                                    && self.vanish_user_disabled.contains(&existing.id)
                                {
                                    nt.vanish = None;
                                }
                                let old_name = existing.name.clone();
                                let old_avatar = existing.avatar.clone();
                                crate::chat::merge_thread_into(existing, nt, true);
                                invalidate_avatar_texture_for_fresher_url(
                                    AvatarTextureCaches {
                    textures: &mut self.sticker_textures,
                    texture_lru: &mut self.texture_lru,
                    last_frame_textures: &mut self.last_frame_textures,
                    pending_uploads: &mut self.pending_texture_uploads,
                    loading_stickers: &mut self.loading_stickers,
                    failed_stickers: &mut self.failed_stickers,
                },
                                    old_avatar.as_deref(),
                                    existing.avatar.as_deref(),
                                );
                                if existing.name != old_name || existing.avatar != old_avatar {
                                    changed_member_identities.push((
                                        existing.id.clone(),
                                        existing.name.clone(),
                                        existing.avatar.clone(),
                                    ));
                                }
                                if let Some(edge) = history_window_edge {
                                    crate::history_sync::trim_below_window(
                                        &mut existing.messages,
                                        edge,
                                    );
                                }
                                merge_thread_muted_state(
                                    existing,
                                    settings_muted_until,
                                    incoming_settings_fresh,
                                    now_ts,
                                );
                            } else if !nt.id.is_empty() && nt.id != "0" {
                                // Brand-new thread without a read-point (#1445): seed the read-point at
                                // the newest message and count 0, so the first history batch never floods
                                // as unread; later events count normally.
                                let is_thread_muted = crate::unread::is_thread_muted(
                                    &self.settings.muted_threads,
                                    &nt,
                                    now_ts,
                                );
                                let seen = nt.unread.last_seen_id.as_deref().unwrap_or("");
                                #[cfg(windows)]
                                if parked_live
                                    && !is_thread_muted
                                    && !dnd_active
                                    && self.settings.enable_notifications
                                {
                                    if let Some(tray) = &mut self.windows_tray {
                                        new_incoming_alert |= tray.record_message_alerts(
                                            &self.user_uin,
                                            &nt.id,
                                            &nt.messages,
                                            seen,
                                            self.settings.tray_bubble_mode != TrayBubbleMode::Off,
                                        );
                                    }
                                }
                                if seen.is_empty() && !parked_live {
                                    if !parked {
                                        let _ = advance_thread_read_point(&mut nt);
                                    }
                                    self.threads.push(nt);
                                    continue;
                                }
                                let unseen_items: Vec<(String, String, String)> = nt
                                    .messages
                                    .iter()
                                    .filter(|m| {
                                        !m.is_outgoing
                                            && m.kind != crate::message_model::MessageKind::System
                                            && m.unread_policy.counts_unread()
                                            && (seen.is_empty()
                                                || crate::unread::compare_ids(&m.id, seen)
                                                    == Some(std::cmp::Ordering::Greater))
                                            && (!parked_live || !m.id.is_empty())
                                            && (m.id.is_empty()
                                                || self.notified_msg_ids.insert(m.id.clone()))
                                    })
                                    .map(|m| (m.id.clone(), m.sender.clone(), m.text.clone()))
                                    .collect();
                                let inc_cnt = unseen_items.len();
                                if inc_cnt > 0 && (nt.id != active_tid || !is_focused) {
                                    unread_changed = true;
                                    *self.unread_counts.entry(nt.id.clone()).or_insert(0) +=
                                        inc_cnt;
                                }
                                if !parked
                                    && !is_thread_muted
                                    && !dnd_active
                                    && inc_cnt > 0
                                    && (nt.id != active_tid || !is_focused)
                                {
                                    new_incoming_alert = true;
                                    if let Some((_, sender_raw, text_raw)) =
                                        unseen_items.last()
                                    {
                                        let nt_hidden_locked = self.is_thread_hidden_locked(
                                            &nt.id,
                                            nt.presentation.hidden,
                                        );
                                        push_thread_chat_notification(
                                            &nt,
                                            sender_raw,
                                            text_raw,
                                            inc_cnt,
                                            mask_notifications || nt_hidden_locked,
                                            self.settings
                                                .preview_hidden_threads
                                                .contains(&nt.id),
                                            self.settings.tray_bubble_mode,
                                            &self.sticker_textures,
                                            &mut self.loading_stickers,
                                            &self.failed_stickers,
                                            &mut self.incoming_popup,
                                            &mut chat_banners,
                                        );
                                    }
                                }
                                self.threads.push(nt);
                            }
                        }
                        for (uid, name, avatar) in changed_member_identities {
                            self.apply_contact_identity(&uid, &name, avatar.as_deref());
                        }
                        // Group Workspace: bắn toast khớp keyword sau merge (ưu tiên, sau cùng thắng).
                        if mask_notifications {
                            if let Some(first) = watch_toasts.into_iter().next() {
                                self.show_toast(
                                    self.mask_toast_if_locked("🔔 Bạn có thông báo mới", first),
                                );
                            }
                        } else {
                            for toast in watch_toasts {
                                self.show_toast(toast);
                            }
                        }
                        let notify = new_incoming_alert
                            && !dnd_active
                            && self.settings.enable_notifications;
                        if notify {
                            // Remote: the daemon owns notification sound.
                            if !self.remote && self.settings.play_notification_sound {
                                crate::media::play_notification_chime();
                            }
                            #[cfg(not(target_os = "windows"))]
                            crate::os_notify::notify_chat_batch_tagged(&chat_banners);
                            #[cfg(target_os = "windows")]
                            self.notify_windows_tray();
                            ctx.request_repaint();
                            if !is_focused && !parked {
                                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                                    egui::UserAttentionType::Informational,
                                ));
                            }
                        }
                        if notify || (parked && unread_changed) {
                            let total_unread: usize = self.unread_counts.values().sum();
                            let title = if total_unread > 0 {
                                format!("({total_unread}) ctdozlite")
                            } else {
                                "ctdozlite".to_string()
                            };
                            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
                        }
                        crate::chat::deduplicate_threads(&mut self.threads, Some(&live_ids));
                        if reseed_unread {
                            self.unread_counts = unread_counts_from_read_points(&self.threads);
                        }
                        // Restore the selected thread by exact id first (#63).
                        if let Some(prev) = prev_selected {
                            if let Some(idx) = self.threads.iter().position(|t| t.id == prev.id) {
                                self.selected_thread_index = idx;
                            } else if let Some(idx) = self
                                .threads
                                .iter()
                                .position(|t| crate::chat::threads_represent_same_contact(t, &prev))
                            {
                                self.selected_thread_index = idx;
                            }
                        }
                        if startup_summaries && active_tid.is_empty() {
                            self.selected_thread_index = startup_selected_thread_index(
                                &self.threads,
                                &self.settings.hidden_threads,
                            )
                            .unwrap_or(0);
                        } else if self.selected_thread_index >= self.threads.len() {
                            self.selected_thread_index = self.threads.len().saturating_sub(1);
                        }
                        // A merge may bring a stale history total; the event ledger is authoritative.
                        if !self.reaction_inbox.is_empty() {
                            for t in self.threads.iter_mut() {
                                self.reaction_inbox.apply_to(&mut t.messages);
                            }
                        }
                        self.refresh_vanish_watch();
                        if !is_history_delivery && !startup_summaries {
                            self.persist_threads_async();
                        }
                        // Script hooks: cheap DB gate then run on the RAM snapshot; remote mode skips them (the daemon runs scripts, D11).
                        if !self.remote && !script_msg_pending.is_empty() {
                            let db = crate::store::db_path_for_account(&self.user_uin);
                            let snapshot = self.threads.clone();
                            let tx = self.event_tx.clone();
                            let uin = self.user_uin.clone();
                            std::thread::spawn(move || {
                                let gated: Vec<(String, Vec<ChatMessage>)> =
                                    crate::store::MessageStore::open(&db)
                                        .map(|s| {
                                            script_msg_pending
                                                .into_iter()
                                                .filter(|(tid, _)| {
                                                    s.thread_has_message_scripts(tid)
                                                })
                                                .collect()
                                        })
                                        .unwrap_or_default();
                                for (tid, fresh) in &gated {
                                    Self::run_message_scripts(
                                        &db, &uin, tid, &snapshot, fresh, &tx,
                                    );
                                }
                            });
                        }
                        // A pin/unpin from another device arrives only as an event, so re-read the board.
                        self.maybe_refresh_board_pins(ctx.input(|i| i.time));
                    }
                    self.status_msg = format!("Trực tuyến · Cập nhật {}", crate::ui::clock());
                }
                GuiEvent::SessionExpired(reason) => {
                    self.reset_backup_ui();
                    self.phone_sync_progress = 0.0;
                    self.phone_sync_status.clear();
                    self.phone_sync_last_report = None;
                    let was_logged_in = self.is_logged_in;
                    self.is_logged_in = false;
                    self.map_viewer = None;
                    if was_logged_in || self.qr_texture.is_none() {
                        self.reset_qr_loading(format!(
                            "{reason} — Quét mã QR bên dưới để khôi phục phiên trực tuyến."
                        ));
                    }
                    self.status_msg = format!("{reason} (Lịch sử tin nhắn vẫn được bảo toàn)");
                }
                GuiEvent::SessionUnreachable(reason) => {
                    // Only the network failed: stay logged in and let the next poll retry (#21).
                    self.status_msg = format!("⚠️ {reason} — đang thử lại…");
                }
                GuiEvent::LocalDataWiped => {
                    self.clear_map_cache_and_viewer();
                    self.reset_backup_ui();
                    self.phone_sync_progress = 0.0;
                    self.phone_sync_status.clear();
                    self.phone_sync_last_report = None;
                    set_backup_media_scope(&self.user_uin);
                    self.image_viewer = None;
                    self.image_print_modal = None;
                    self.photo_editor_loading = None;
                    self.threads.clear();
                    self.unread_counts.clear();
                    self.reaction_unread_counts.clear();
                    self.notified_msg_ids.clear();
                    self.history_reached_start.clear();
                    self.hydrated_threads.clear();
                    self.hydrating_threads.clear();
                    self.local_history_request = None;
                    self.local_history_failed = false;
                    self.selected_thread_index = 0;
        self.local_history_request = None;
        self.local_history_failed = false;
                    if let Ok(mut watch) = VANISH_THREADS.lock() {
                        *watch = (String::new(), 0, Vec::new());
                    }
                    self.clear_workspace_caches();
                }
                GuiEvent::BackgroundAccountActivity(activity) => {
                    self.handle_background_account_activity(activity);
                }
                GuiEvent::LoggedOut => {
                    self.reset_session_ui_after_logout();
                    self.refresh_saved_credentials_cache();
                }
                GuiEvent::AccountSwitchFailed(err) => {
                    self.account_switch_in_flight = false;
                    self.status_msg = err.clone();
                    self.show_toast(err);
                }
                GuiEvent::AccountSwitched {
                    uin,
                    epoch,
                    name,
                    avatar,
                    send2me_id,
                    mut threads,
                } => {
                    if epoch < self.active_account_epoch
                        || crate::account_manager::account_epoch() != epoch
                    {
                        continue;
                    }
                    let prev_uin = self.user_uin.clone();
                    self.flush_group_note_pending();
                    self.clear_map_cache_and_viewer();
                    self.reset_backup_ui();
                    self.phone_sync_progress = 0.0;
                    self.phone_sync_status.clear();
                    self.phone_sync_last_report = None;
                    set_backup_media_scope(&uin);
                    self.image_viewer = None;
                    self.image_print_modal = None;
                    self.photo_editor_loading = None;
                    self.is_logged_in = true;
                    self.has_saved_credentials_cached = true;
                    self.pending_add_account_uin = None;
                    self.account_switch_in_flight = false;
                    self.user_uin = uin;
                    crate::account_manager::set_active_uin(&self.user_uin);
                    self.active_account_epoch = epoch;
                    self.send2me_id = send2me_id;
                    let switch_now = crate::login::unix_now() as i64;
                    self.settings.switch_account_preferences(
                        Some(&prev_uin),
                        &self.user_uin,
                        switch_now,
                    );
                    crate::chat::apply_pinned_threads(
                        &mut threads,
                        &self.settings.pinned_threads,
                    );
                    for t in threads.iter_mut() {
                        crate::unread::apply_muted_settings_to_thread(
                            &self.settings.muted_threads,
                            t,
                            switch_now,
                        );
                    }
                    self.settings.save();
                    self.thread_list_cache = None;
                    self.background_unread.remove(&self.user_uin);
                    self.reaction_unread_counts.clear();
                    self.notified_msg_ids.clear();
                    self.unread_counts = unread_counts_from_read_points(&threads);
                    self.user_name = name.clone();
                    let old_own_avatar = self.user_avatar.clone();
                    self.user_avatar = avatar.filter(|a| !a.trim().is_empty());
                    invalidate_avatar_texture_for_fresher_url(
                        AvatarTextureCaches {
                    textures: &mut self.sticker_textures,
                    texture_lru: &mut self.texture_lru,
                    last_frame_textures: &mut self.last_frame_textures,
                    pending_uploads: &mut self.pending_texture_uploads,
                    loading_stickers: &mut self.loading_stickers,
                    failed_stickers: &mut self.failed_stickers,
                },
                        old_own_avatar.as_deref(),
                        self.user_avatar.as_deref(),
                    );
                    self.threads = threads;
                    self.refresh_vanish_watch();
                    self.selected_thread_index = 0;
                    self.local_history_request = None;
                    self.local_history_failed = false;
                    attachments::reset_upload_registry();
                    self.status_msg = format!("Đã chuyển sang tài khoản {name}");
                    self.history_reached_start.clear();
                    self.hydrated_threads.clear();
                    self.hydrating_threads.clear();
                    self.vanish_user_disabled.clear();
                    self.clear_workspace_caches();
                    self.draft_map.clear();
                    self.draft_reply_map.clear();
                    self.draft_threads.clear();
                    self.reminder_items.clear();
                    self.reminder_due_pending.clear();
                    self.remind_pick_msg = None;
                    self.remind_custom_open = false;
                    self.remind_custom_input.clear();
                    self.input_message.clear();
                    self.replying_to = None;
                    self.incoming_popup = None;
                    self.mention_profile_sheet = None;
                    self.feed_profile = None;
                    self.feed_profile_error = None;
                    self.feed_timeline_error = None;
                    self.feed_target_uid.clear();
                    self.feed_loading_profile = false;
                    self.feed_loading_avatars = false;
                    self.feed_loading_timeline = false;
                    self.feed_avatars.clear();
                    self.feed_avatars_error = None;
                    self.feed_items.clear();
                    self.polls.clear();
                    self.poll_create_draft = None;
                    self.saved_items.clear();
                    self.thread_flag_pending.clear();
                    self.media_page_requests.clear();
                    self.doc_preview_loading.clear();
                    self.doc_preview_errors.clear();
                    self.sticker_search_query.clear();
                    self.sticker_search_results.clear();
                    self.sticker_search_loading = false;
                    self.gif_search_query.clear();
                    self.gif_search_results.clear();
                    self.gif_search_loading = false;
                    self.gif_search_offset = 0;
                    self.composer_sticker_cache.clear();
                    self.composer_sticker_loading.clear();
                    self.composer_sticker_selected = None;
                    self.hidden_pin_modal = None;
                    self.unlocked_hidden_threads.clear();
                    self.reaction_inbox = crate::reactions::ReactionInbox::default();
                    let switched_uin = self.user_uin.clone();
                    self.reset_archived_chat_state(Some(&switched_uin));
                    self.refresh_scheduled_items();
                    self.refresh_saved_items();
                    self.publish_known_threads();
                    if let Some(tx) = WORKER_TX.get() {
                        let _ = tx.send(WorkerCmd::RefreshThreads);
                    }
                    if !self.app_locked {
                        self.app_lock_ui.last_activity_ui_time = ctx.input(|i| i.time);
                    }
                }
                GuiEvent::MessageSent {
                    client_message_id,
                    thread_id,
                    text,
                    msg_id,
                } => {
                    self.adopt_pending_bubble(&thread_id, &text, &client_message_id);
                    if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                        t.preview = text.clone();
                        let now = crate::ui::clock();
                        t.time = now.clone();
                        let final_id = if msg_id.is_empty() {
                            format!("out_{client_message_id}")
                        } else {
                            msg_id
                        };
                        merge_sent_message(
                            t,
                            ChatMessage {
                                id: final_id,
                                client_message_id,
                                sender: "Tôi".into(),
                                text,
                                time: now,
                                is_outgoing: true,
                                ts: (crate::login::unix_now() * 1000) as i64,
                                ..Default::default()
                            },
                        );
                        self.persist_threads_async();
                    }
                    self.draft_map.remove(&thread_id);
                    self.draft_reply_map.remove(&thread_id);
                    self.draft_threads.remove(&thread_id);
                    self.save_draft_async(thread_id.clone(), String::new(), String::new());
                    self.status_msg = format!("Đã gửi tin nhắn lúc {}", crate::ui::clock());
                }
                GuiEvent::StickerSent {
                    client_message_id,
                    thread_id,
                    msg_id,
                    sticker_id,
                    cate_id,
                    sticker_type,
                } => {
                    if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                        t.preview = "[Nhãn dán]".into();
                        let now = crate::ui::clock();
                        t.time = now.clone();
                        let final_id = if msg_id.is_empty() {
                            format!("out_{client_message_id}")
                        } else {
                            msg_id
                        };
                        merge_sent_message(
                            t,
                            ChatMessage {
                                id: final_id,
                                client_message_id,
                                sender: "Tôi".into(),
                                text: "[Nhãn dán]".into(),
                                time: now,
                                is_outgoing: true,
                                ts: (crate::login::unix_now() * 1000) as i64,
                                sticker_id: Some(sticker_id),
                                sticker_cate_id: Some(cate_id),
                                sticker_type: Some(sticker_type),
                                ..Default::default()
                            },
                        );
                        self.persist_threads_async();
                    }
                    self.status_msg = format!("Đã gửi nhãn dán lúc {}", crate::ui::clock());
                }
                GuiEvent::ContactCardSent {
                    client_message_id,
                    thread_id,
                    msg_id,
                    contact_uid,
                } => {
                    if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                        let text = t
                            .messages
                            .iter()
                            .find(|m| m.client_message_id == client_message_id)
                            .map(|m| m.text.clone())
                            .filter(|x| x.starts_with("[Danh thiếp]"))
                            .unwrap_or_else(|| "[Danh thiếp]".to_string());
                        t.preview = text.clone();
                        let now = crate::ui::clock();
                        t.time = now.clone();
                        let final_id = if msg_id.is_empty() {
                            format!("out_{client_message_id}")
                        } else {
                            msg_id
                        };
                        merge_sent_message(
                            t,
                            ChatMessage {
                                id: final_id,
                                client_message_id,
                                sender: "Tôi".into(),
                                text,
                                time: now,
                                is_outgoing: true,
                                ts: (crate::login::unix_now() * 1000) as i64,
                                kind: crate::message_model::MessageKind::Contact,
                                contact_uid: Some(contact_uid),
                                ..Default::default()
                            },
                        );
                        self.persist_threads_async();
                    }
                    self.status_msg = format!("Đã gửi danh thiếp lúc {}", crate::ui::clock());
                }
                GuiEvent::GifSent {
                    client_message_id,
                    thread_id,
                    msg_id,
                    gif_id: _,
                    gif,
                } => {
                    if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                        t.preview = "[GIF]".into();
                        let now = crate::ui::clock();
                        t.time = now.clone();
                        let final_id = if msg_id.is_empty() {
                            format!("out_{client_message_id}")
                        } else {
                            msg_id
                        };
                        let (width, height) = (gif.width, gif.height);
                        merge_sent_message(
                            t,
                            ChatMessage {
                                id: final_id,
                                client_message_id,
                                kind: crate::message_model::MessageKind::Gif,
                                sender: "Tôi".into(),
                                text: "[GIF]".into(),
                                time: now,
                                is_outgoing: true,
                                ts: (crate::login::unix_now() * 1000) as i64,
                                delivery: crate::message_model::DeliveryState::ServerAccepted,
                                link_url: Some(gif.href.clone()),
                                link_thumb: Some(if gif.thumb.is_empty() {
                                    gif.href.clone()
                                } else {
                                    gif.thumb.clone()
                                }),
                                media_size: (width > 0 && height > 0).then_some([width, height]),
                                ..Default::default()
                            },
                        );
                        self.persist_threads_async();
                    }
                    self.status_msg = format!("Đã gửi GIF lúc {}", crate::ui::clock());
                }
                GuiEvent::GifSearchResults {
                    keyword,
                    offset,
                    items,
                } => {
                    self.gif_search_loading = false;
                    let count = items.len();
                    if offset == 0 {
                        self.gif_search_results = items;
                        self.gif_search_offset = count as u32;
                    } else {
                        for item in items {
                            let key = gif_identity_key(&item);
                            if !self
                                .gif_search_results
                                .iter()
                                .any(|existing| gif_identity_key(existing) == key)
                            {
                                self.gif_search_results.push(item);
                            }
                        }
                        self.gif_search_offset = offset + count as u32;
                    }
                    self.status_msg =
                        format!("Tìm thấy {count} GIF cho từ khóa \"{keyword}\"");
                }
                GuiEvent::GifTrendingLoaded { offset, items } => {
                    self.gif_trending_loading = false;
                    let count = items.len();
                    if offset == 0 {
                        self.gif_trending = items;
                        self.gif_trending_offset = count as u32;
                    } else {
                        for item in items {
                            let key = gif_identity_key(&item);
                            if !self
                                .gif_trending
                                .iter()
                                .any(|existing| gif_identity_key(existing) == key)
                            {
                                self.gif_trending.push(item);
                            }
                        }
                        self.gif_trending_offset = offset + count as u32;
                    }
                    if count == 0 && offset == 0 {
                        self.status_msg = "Chưa tải được GIF thịnh hành".into();
                    }
                }
                GuiEvent::AttachmentSent { thread_id, msg } => {
                    if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                        t.messages.retain(|m| {
                            !(m.is_outgoing
                                && m.delivery == crate::message_model::DeliveryState::Pending
                                && m.text == msg.text)
                        });
                        t.preview = msg.text.clone();
                        t.time = msg.time.clone();
                        merge_sent_message(t, msg);
                        self.persist_threads_async();
                    }
                    self.status_msg = format!("Đã gửi đính kèm lúc {}", crate::ui::clock());
                }
                GuiEvent::QuoteSent {
                    client_message_id,
                    thread_id,
                    text,
                    msg_id,
                    quoted,
                } => {
                    self.adopt_pending_bubble(&thread_id, &text, &client_message_id);
                    if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                        t.preview = text.clone();
                        let now = crate::ui::clock();
                        t.time = now.clone();
                        let final_id = if msg_id.is_empty() {
                            format!("out_{client_message_id}")
                        } else {
                            msg_id
                        };
                        let reply_to_thumb = quoted
                            .link_thumb
                            .clone()
                            .filter(|u| !u.is_empty())
                            .or_else(|| {
                                quoted
                                    .link_url
                                    .clone()
                                    .filter(|u| crate::chat::is_zalo_photo_cdn_url(u))
                            });
                        let reply_to_text = {
                            let preview = crate::chat::quote_preview_text(&quoted);
                            if preview.trim().is_empty() {
                                Some(quoted.text.clone())
                            } else {
                                Some(preview)
                            }
                        };
                        merge_sent_message(
                            t,
                            ChatMessage {
                                id: final_id,
                                client_message_id,
                                sender: "Tôi".into(),
                                text,
                                time: now,
                                is_outgoing: true,
                                ts: (crate::login::unix_now() * 1000) as i64,
                                reply_to_id: Some(quoted.id.clone()),
                                reply_to_sender: Some(quoted.sender.clone()),
                                reply_to_text,
                                reply_to_thumb,
                                ..Default::default()
                            },
                        );
                        self.persist_threads_async();
                    }
                    self.draft_map.remove(&thread_id);
                    self.draft_reply_map.remove(&thread_id);
                    self.draft_threads.remove(&thread_id);
                    self.save_draft_async(thread_id.clone(), String::new(), String::new());
                    self.status_msg = format!("Đã gửi trả lời lúc {}", crate::ui::clock());
                }
                GuiEvent::Reacted {
                    thread_id,
                    msg_id,
                    ts,
                    reaction,
                } => {
                    if crate::chat::is_clear_reaction(&reaction) {
                        let now_ms = crate::login::unix_now();
                        let mut target_client_id = String::new();
                        if let Some(t) = self.threads.iter().find(|t| t.id == thread_id) {
                            if let Some(m) = t.messages.iter().find(|m| {
                                (!msg_id.is_empty() && m.id == msg_id)
                                    || (ts > 0 && m.ts == ts)
                            }) {
                                target_client_id = m.client_message_id.clone();
                            }
                        }
                        let mut clear_evs = vec![crate::reactions::ReactionEvent {
                            message_id: msg_id.clone(),
                            client_message_id: target_client_id.clone(),
                            thread_id: thread_id.clone(),
                            sender_id: "0".into(),
                            r_type: -1,
                            ts: now_ms,
                            ..Default::default()
                        }];
                        if !self.user_uin.is_empty() && self.user_uin != "0" {
                            clear_evs.push(crate::reactions::ReactionEvent {
                                message_id: msg_id.clone(),
                                client_message_id: target_client_id,
                                thread_id: thread_id.clone(),
                                sender_id: self.user_uin.clone(),
                                r_type: -1,
                                ts: now_ms,
                                ..Default::default()
                            });
                        }
                        self.reaction_inbox.record_new(&clear_evs);
                        let mut changed = false;
                        if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                            changed |= self.reaction_inbox.apply_to(&mut t.messages);
                            for m in t.messages.iter_mut() {
                                if (!msg_id.is_empty() && m.id == msg_id)
                                    || (ts > 0 && m.ts == ts)
                                {
                                    for ev in &clear_evs {
                                        changed |= m.apply_reaction(ev);
                                    }
                                }
                            }
                        }
                        if changed {
                            self.persist_threads_async();
                        }
                        self.status_msg = "Đã thu hồi cảm xúc".into();
                    } else {
                        // Counts come only from the `chat.reaction` echo; adding here double-counted every click.
                        self.status_msg = "Đã thả cảm xúc".into();
                    }
                }
                GuiEvent::ReactionEventsReceived(events) => {
                    // Count/banner only newly accepted peer reactions onto MY OWN messages; ID-first
                    // target lookup (#1745), `is_outgoing` gate (#1812), accepted subset only (#473, #1773).
                    let total = events.len();
                    let pending_before = self.reaction_inbox.pending_len();
                    let accepted = self.reaction_inbox.record_new(&events);
                    let mut changed = false;
                    for t in self.threads.iter_mut() {
                        changed |= self.reaction_inbox.apply_to(&mut t.messages);
                    }
                    crate::reactions::trace_batch(
                        total,
                        total.saturating_sub(
                            self.reaction_inbox
                                .pending_len()
                                .saturating_sub(pending_before),
                        ),
                        usize::from(changed),
                        &[],
                    );
                    if changed {
                        self.persist_threads_async();
                    }
                    // Banners for peer reactions onto MY OWN messages (skip own/removal/historical; respect mute + master toggle).
                    let mut reaction_banners: Vec<(String, String, Option<String>, bool, String)> =
                        Vec::new();
                    let my_uid = self.user_uin.clone();
                    let reactions_notify_on = self.settings.enable_notifications;
                    // Remote gate (fix wave): no GUI-local chime in remote mode.
                    let reactions_sound_on = !self.remote
                        && self.settings.enable_notifications
                        && self.settings.play_notification_sound;
                    let now_ts_react = crate::login::unix_now();
                    if self.reaction_banner_mark.0 != self.user_uin {
                        self.reaction_banner_mark = (
                            self.user_uin.clone(),
                            crate::reactions::load_banner_mark(&self.user_uin),
                        );
                    }
                    let banner_state = self.reaction_banner_mark.1.clone();
                    for ev in &accepted {
                        if ev.r_type < 0 || ev.historical || banner_state.is_done(ev) {
                            continue;
                        }
                        if ev.sender_id.is_empty() || ev.sender_id == my_uid {
                            continue;
                        }
                        for t in &self.threads {
                            let muted = crate::unread::is_thread_muted(
                                &self.settings.muted_threads,
                                t,
                                now_ts_react,
                            );
                            if muted || !reactions_notify_on {
                                continue;
                            }
                            let hit = find_reaction_target(&t.messages, ev);
                            let Some(m) = hit else { continue };
                            if !m.is_outgoing {
                                continue;
                            }
                            let reactor = resolve_reactor_name(t, &ev.sender_id);
                            let body = crate::os_notify::reaction_banner_body(
                                &reactor,
                                &ev.emoji,
                                &m.text,
                            );
                            reaction_banners.push((
                                t.id.clone(),
                                t.name.clone(),
                                t.avatar.clone().filter(|u| !u.trim().is_empty()),
                                t.is_group,
                                body,
                            ));
                            break;
                        }
                    }
                    // Per-thread reaction unread counts (in-memory; summaries persist), same gate as banners plus focus skip.
                    let active_tid_now = self
                        .threads
                        .get(self.selected_thread_index)
                        .map(|t| t.id.clone())
                        .unwrap_or_default();
                    let is_focused_now =
                        !self.is_parked_in_windows_tray() && self.effective_window_focused(ctx);
                    let my_uid_count = self.user_uin.clone();
                    for ev in &accepted {
                        if ev.r_type < 0 || ev.historical || banner_state.is_done(ev) {
                            continue;
                        }
                        if ev.sender_id.is_empty() || ev.sender_id == my_uid_count {
                            continue;
                        }
                        let mut hit_target: Option<(String, bool, bool)> = None;
                        for t in &self.threads {
                            let Some(m) = find_reaction_target(&t.messages, ev) else {
                                continue;
                            };
                            if !m.is_outgoing {
                                continue;
                            }
                            let tid_val = if !ev.thread_id.is_empty() {
                                ev.thread_id.clone()
                            } else {
                                t.id.clone()
                            };
                            let t_muted = crate::unread::is_thread_muted(
                                &self.settings.muted_threads,
                                t,
                                now_ts_react,
                            );
                            hit_target = Some((tid_val, t.is_group, t_muted));
                            break;
                        }
                        let Some((tid, hit_is_group, hit_thread_muted)) = hit_target else {
                            continue;
                        };
                        let is_muted = hit_thread_muted
                            || crate::unread::active_mute_until(
                                &self.settings.muted_threads,
                                &tid,
                                hit_is_group,
                                now_ts_react,
                            )
                            .is_some();
                        if is_muted {
                            continue;
                        }
                        if tid == active_tid_now && is_focused_now {
                            continue;
                        }
                        *self.reaction_unread_counts.entry(tid).or_insert(0) += 1;
                    }
                    // Keep a reaction whose target is not loaded yet pending so a later replay can banner it.
                    let mut next_state = banner_state.clone();
                    for ev in &accepted {
                        let Some(seq) = crate::reactions::banner_seq(ev) else {
                            continue;
                        };
                        if banner_state.is_done(ev) {
                            continue;
                        }
                        let needs_target = !(ev.r_type < 0
                            || ev.historical
                            || ev.sender_id.is_empty()
                            || ev.sender_id == my_uid);
                        let resolved = !needs_target
                            || self
                                .threads
                                .iter()
                                .any(|t| find_reaction_target(&t.messages, ev).is_some());
                        next_state.record(seq, resolved);
                    }
                    if next_state != banner_state {
                        self.reaction_banner_mark.1 = next_state.clone();
                        let uin = self.user_uin.clone();
                        let generation = crate::reactions::next_banner_save_generation();
                        std::thread::spawn(move || {
                            crate::reactions::save_banner_mark(&uin, &next_state, generation)
                        });
                    }
                    if !reaction_banners.is_empty()
                        && reactions_notify_on
                        && !self
                            .settings
                            .dnd_active_at(crate::login::unix_now())
                    {
                        #[cfg(windows)]
                        if self.is_parked_in_windows_tray() {
                            if reactions_sound_on {
                                crate::media::play_notification_chime();
                            }
                            self.notify_windows_tray_with_body("Bạn có lượt bày tỏ cảm xúc mới");
                            continue;
                        }
                        let masked_reactions: Vec<(String, String, Option<String>, bool, String)> =
                            reaction_banners
                                .into_iter()
                                .map(|(tid, title, avt, is_grp, body)| {
                                    let (mut m_title, mut m_body, mut m_avt) =
                                        self.mask_notification_payload(&title, &body, avt, 1);
                                    let presentation_hidden = self
                                        .threads
                                        .iter()
                                        .find(|t| t.id == tid)
                                        .map(|t| t.presentation.hidden)
                                        .unwrap_or(false);
                                    if self.is_thread_hidden_locked(&tid, presentation_hidden) {
                                        m_title = "ctdozlite".to_owned();
                                        m_body = PREVIEW_HIDDEN_BODY.to_owned();
                                        m_avt = None;
                                    } else if self.settings.preview_hidden_threads.contains(&tid)
                                        && !self.should_mask_notifications()
                                    {
                                        m_body = PREVIEW_HIDDEN_BODY.to_owned();
                                    }
                                    (tid, m_title, m_avt, is_grp, m_body)
                                })
                                .collect();
                        match self.settings.tray_bubble_mode {
                            TrayBubbleMode::Off => {}
                            TrayBubbleMode::Simple => {
                                let simple_body =
                                    format_simple_tray_notification(masked_reactions.len());
                                #[cfg(target_os = "windows")]
                                if let Some((tid, _, _, is_grp, _)) = masked_reactions.last() {
                                    self.incoming_popup = Some(IncomingPopupState::new(
                                        tid.clone(),
                                        "ctdozlite".to_string(),
                                        simple_body.clone(),
                                        None,
                                        *is_grp,
                                        masked_reactions.len(),
                                    ));
                                    ctx.request_repaint();
                                }
                                #[cfg(not(target_os = "windows"))]
                                crate::os_notify::notify("ctdozlite", &simple_body);
                            }
                            TrayBubbleMode::Full => {
                                #[cfg(target_os = "windows")]
                                if let Some((tid, title, avt, is_grp, body)) =
                                    masked_reactions.last().cloned()
                                {
                                    self.incoming_popup = Some(IncomingPopupState::new(
                                        tid, title, body, avt, is_grp, 1,
                                    ));
                                    ctx.request_repaint();
                                }
                                #[cfg(not(target_os = "windows"))]
                                crate::os_notify::notify_chat_batch_tagged(
                                    &reaction_os_notify_payloads(
                                        self.should_mask_notifications(),
                                        &masked_reactions,
                                    ),
                                );
                            }
                        }
                        if reactions_sound_on {
                            #[cfg(target_os = "windows")]
                            crate::media::play_notification_chime();
                            #[cfg(not(target_os = "windows"))]
                            crate::os_notify::play_notification_sound();
                        }
                    }
                }
                GuiEvent::MessageDeleted {
                    thread_id,
                    msg_id,
                    ts,
                } => {
                    if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                        t.messages.retain(|m| {
                            !((!msg_id.is_empty() && (m.id == msg_id || m.storage_message_id() == msg_id))
                                || (msg_id.is_empty() && m.ts == ts))
                        });
                        if let Some(last) = t.messages.last() {
                            t.preview = last.text.clone();
                        }
                        self.persist_threads_async();
                    }
                    self.status_msg = "Đã xóa tin nhắn ở phía bạn".into();
                }
                GuiEvent::MessageRecalled {
                    thread_id,
                    msg_id,
                    ts,
                } => {
                    let mut recalled_outgoing = false;
                    if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                        if let Some(m) = t.messages.iter_mut().find(|m| {
                            (!msg_id.is_empty() && (m.id == msg_id || m.storage_message_id() == msg_id))
                                || (msg_id.is_empty() && m.ts == ts)
                        }) {
                            recalled_outgoing = m.is_outgoing;
                            crate::chat::apply_recall_merge(m, "[Tin nhắn đã thu hồi]");
                        }
                        if let Some(last) = t.messages.last() {
                            t.preview = if last.text.trim() == "[Tin nhắn đã thu hồi]" {
                                "Tin nhắn đã được thu hồi".into()
                            } else {
                                last.text.clone()
                            };
                        }
                        self.persist_threads_async();
                    }
                    if recalled_outgoing {
                        self.status_msg = "Đã thu hồi tin nhắn với mọi người".into();
                        self.show_toast("Đã thu hồi tin nhắn với mọi người");
                    } else {
                        self.status_msg = "Có tin nhắn vừa bị thu hồi (đã lưu lại)".into();
                    }
                }
                GuiEvent::MessageEdited {
                    thread_id,
                    old_msg_id,
                    old_text,
                    new_text,
                    new_msg_id,
                    new_ts,
                } => {
                    // Sửa tin xong: thay text tại chỗ, gắn cờ edited, lưu bản cũ; bên kia thấy thu hồi + tin mới.
                    if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                        if let Some(m) = t.messages.iter_mut().find(|m| {
                            (!old_msg_id.is_empty() && m.id == old_msg_id)
                                || (old_msg_id.is_empty() && m.ts == new_ts)
                        }) {
                            m.text = new_text.clone();
                            m.edited = true;
                            m.id = new_msg_id.clone();
                            m.ts = new_ts;
                        }
                        if let Some(last) = t.messages.last() {
                            t.preview = last.text.clone();
                        }
                        self.persist_threads_async();
                    }
                    // Lưu bản cũ vào bảng message_edits (không block UI khi lỗi).
                    {
                        let uin = self.user_uin.clone();
                        let old_msg_id = old_msg_id.clone();
                        let thread_id = thread_id.clone();
                        let old_text = old_text.clone();
                        std::thread::spawn(move || {
                            let db = crate::store::db_path_for_account(&uin);
                            if let Ok(mut st) = crate::store::MessageStore::open(&db) {
                                let _ = st.save_message_edit(&old_msg_id, &thread_id, &old_text, new_ts);
                            }
                        });
                    }
                    self.status_msg = format!("Đã sửa tin nhắn lúc {}", crate::ui::clock());
                }
                GuiEvent::VanishSettingChanged {
                    thread_id,
                    duration_sec,
                    started_at_sec,
                } => {
                    if duration_sec > 0 {
                        self.vanish_user_disabled.remove(&thread_id);
                    } else {
                        self.vanish_user_disabled.insert(thread_id.clone());
                    }
                    if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                        if duration_sec > 0 {
                            t.vanish = Some(crate::chat::VanishSetting {
                                duration_sec,
                                started_at_sec,
                            });
                        } else {
                            t.vanish = None;
                        }
                    }
                    if let Ok(mut watch) = VANISH_THREADS.lock() {
                        if watch.0 == self.user_uin && watch.1 == self.active_account_epoch {
                            watch.2.retain(|id| *id != thread_id);
                            if duration_sec > 0 {
                                watch.2.push(thread_id);
                            }
                        }
                    }
                    if duration_sec > 0 {
                        self.status_msg = "⏳ Đã bật tin nhắn tự xoá cho hội thoại này".into();
                    } else {
                        self.status_msg = "Đã tắt tin nhắn tự xoá".into();
                    }
                }
                GuiEvent::VanishExpired {
                    thread_id,
                    expired_ids,
                } => {
                    if !expired_ids.is_empty() {
                        if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                            let mut flipped = false;
                            for m in t.messages.iter_mut() {
                                if expired_ids.contains(&m.id) {
                                    // `apply_vanish_expiry` clears metadata, so `upsert_message` overwrites
                                    // the row with a tombstone instead of skipping it; the sweep ignores
                                    // tombstones and restart never restores content (#1908).
                                    flipped |= crate::chat::apply_vanish_expiry(m);
                                }
                            }
                            if flipped {
                                if let Some(last) = t.messages.last() {
                                    t.preview = last.text.clone();
                                }
                                self.persist_threads_async();
                            }
                        }
                    }
                }
                GuiEvent::ForwardFinished {
                    target_name,
                    error,
                    sent,
                    total,
                } => {
                    let summary = match error {
                        None => format!("Đã chuyển tiếp tới {target_name}"),
                        Some(err) => {
                            let explained = forward_failure_text(&err);
                            if sent > 0 {
                                format!(
                                    "Đã chuyển tiếp {sent}/{total} tin tới {target_name}: {explained}"
                                )
                            } else {
                                format!("Chuyển tiếp tới {target_name} thất bại: {explained}")
                            }
                        }
                    };
                    self.show_toast(summary.clone());
                    self.status_msg = summary;
                }
                GuiEvent::ThreadSearchResults {
                    thread_id,
                    query,
                    request_id,
                    match_ids,
                    truncated,
                    error,
                } => {
                    // The workspace polls the slot each frame and dedupes by
                    // request_id, so a late reply for an older query is inert.
                    crate::gui::worker::record_thread_search_result(
                        crate::gui::worker::ThreadSearchResult {
                            thread_id,
                            query,
                            request_id,
                            match_ids,
                            truncated,
                            error,
                        },
                    );
                }
                GuiEvent::UploadProgress { progress } => {
                    crate::gui::attachments::apply_remote_upload_progress(progress);
                }
                GuiEvent::ScreenshotCaptured {
                    path,
                    width,
                    height,
                    image,
                } => {
                    self.queue_decoded_image(ctx, path, width, height, image);
                    self.status_msg = format!("Đã chụp ảnh màn hình ({width}×{height} px)");
                }
                GuiEvent::AttachmentsPrepared(batch) => {
                    self.queue_attachments(ctx, batch.items, batch.truncated);
                    for rejected in batch.rejected {
                        self.show_toast(rejected.toast_vi());
                    }
                }
                GuiEvent::TypingEventsReceived(evs) => {
                    for ev in evs {
                        if ev.is_typing {
                            let name = if let Some(t) =
                                self.threads.iter().find(|t| t.id == ev.thread_id)
                            {
                                if t.is_group {
                                    self.group_members_map
                                        .get(&t.id)
                                        .and_then(|members| members.iter().find(|m| m.id == ev.uid))
                                        .map(|m| m.name.clone())
                                        .unwrap_or_else(|| {
                                            if ev.uid.is_empty() {
                                                "Thành viên".to_string()
                                            } else {
                                                format!("Người dùng {}", ev.uid)
                                            }
                                        })
                                } else {
                                    t.name.clone()
                                }
                            } else {
                                "Đối phương".to_string()
                            };
                            self.typing_map.insert(
                                ev.thread_id,
                                (
                                    name,
                                    std::time::Instant::now() + std::time::Duration::from_secs(6),
                                ),
                            );
                        } else {
                            self.typing_map.remove(&ev.thread_id);
                        }
                    }
                    ctx.request_repaint();
                }
                GuiEvent::SeenEventsReceived(evs) => {
                    for ev in evs {
                        if let Some(t) = self.threads.iter_mut().find(|t| t.id == ev.thread_id) {
                            for m in t.messages.iter_mut().filter(|m| m.is_outgoing) {
                                if ev.seen_ts == 0 || m.ts <= ev.seen_ts * 1000 + 5000 {
                                    m.delivery = crate::message_model::DeliveryState::Read;
                                }
                            }
                        }
                    }
                    ctx.request_repaint();
                }
                GuiEvent::StickerImageReady { key, image } => {
                    self.failed_stickers.remove(&key);
                    if is_call_texture_key(&key) {
                        self.upload_decoded_texture(ctx, key, image);
                    } else {
                        if let Some(evicted) = push_pending_texture_upload(
                            &mut self.pending_texture_uploads,
                            key,
                            PendingTextureUpload { image, backup: None },
                        ) {
                            self.loading_stickers.remove(&evicted);
                        }
                    }
                }
                GuiEvent::MapImageReady { key, image } => {
                    self.loading_maps.remove(&key);
                    self.failed_maps.remove(&key);
                    if self.map_textures.len() >= 64 && !self.map_textures.contains_key(&key) {
                        self.map_textures.clear();
                    }
                    let tex = ctx.load_texture(&key, image, TextureOptions::LINEAR);
                    self.map_textures.insert(key, tex);
                }
                GuiEvent::MapImageFailed { key, error } => {
                    self.loading_maps.remove(&key);
                    self.failed_maps.insert(key, error);
                }
                GuiEvent::StickerImageFailed { key, permanent } => {
                    let remove_tex = handle_sticker_fetch_failure_ex(
                        &mut self.loading_stickers,
                        &mut self.failed_stickers,
                        &key,
                        std::time::Instant::now(),
                        permanent,
                    );
                    if remove_tex {
                        remove_cached_texture(
                            &mut self.sticker_textures,
                            &mut self.texture_lru,
                            &mut self.last_frame_textures,
                            &key,
                        );
                    }
                    ctx.request_repaint();
                    if !permanent && !is_sticker_fetch_exhausted(&self.failed_stickers, &key) {
                        ctx.request_repaint_after(STICKER_RETRY_COOLDOWN);
                    }
                }
                GuiEvent::BackupImageFetched { scope, key, result } => {
                    // The generation is part of the key, so this only releases the originating request.
                    if !scope.is_current() {
                        self.loading_stickers.remove(&key);
                        continue;
                    }
                    if !self.loading_stickers.contains(&key) {
                        continue;
                    }
                    match result {
                        Ok((image, permit)) => {
                            self.failed_stickers.remove(&key);
                            if let Some(evicted) = push_pending_texture_upload(
                                &mut self.pending_texture_uploads,
                                key,
                                PendingTextureUpload { image, backup: Some((scope, permit)) },
                            ) {
                                self.loading_stickers.remove(&evicted);
                            }
                        }
                        Err(BackupImageError::Stale) => {
                            self.loading_stickers.remove(&key);
                        }
                        Err(BackupImageError::Transient) => {
                            record_sticker_fetch_failure(
                                &mut self.failed_stickers,
                                &key,
                                std::time::Instant::now(),
                            );
                            if !is_sticker_fetch_exhausted(&self.failed_stickers, &key) {
                                ctx.request_repaint_after(STICKER_RETRY_COOLDOWN);
                            }
                        }
                        Err(BackupImageError::Permanent) => {
                            handle_sticker_fetch_failure_ex(
                                &mut self.loading_stickers,
                                &mut self.failed_stickers,
                                &key,
                                std::time::Instant::now(),
                                true,
                            );
                        }
                    }
                }
                GuiEvent::ZInstantCardLoaded { msg_id, card } => {
                    let key = format!("zinst_{msg_id}");
                    self.loading_stickers.remove(&key);
                    self.failed_stickers.remove(&key);
                    let card_richness = card.richness();
                    let target_zurl = card
                        .zinstant_html_url
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    for thread in &mut self.threads {
                        for m in &mut thread.messages {
                            let id_matches = m.id == msg_id || m.storage_message_id() == msg_id;
                            let cur_richness = m
                                .oa_card
                                .as_ref()
                                .map_or(0, crate::chat::OaRichCard::richness);
                            let same_zurl_upgradable = target_zurl.is_some_and(|z| {
                                m.oa_card
                                    .as_ref()
                                    .and_then(|c| c.zinstant_html_url.as_deref())
                                    .map(str::trim)
                                    == Some(z)
                            }) && card_richness > cur_richness;
                            if (id_matches && card_richness >= cur_richness) || same_zurl_upgradable
                            {
                                m.oa_card = Some(card.clone());
                                self.loading_stickers.remove(&format!("zinst_{}", m.id));
                                self.failed_stickers.remove(&format!("zinst_{}", m.id));
                            }
                        }
                    }
                    ctx.request_repaint();
                }
                GuiEvent::StickerStoreLoaded(packs) => {
                    self.sticker_store_loading = false;
                    self.sticker_store_attempted = true;
                    let count = packs.len();
                    self.sticker_store_packs = packs;
                    if count > 0 {
                        self.status_msg = format!("Đã tải Kho Nhãn Dán Zalo ({count} bộ nhãn)");
                    } else {
                        self.status_msg = "Chưa tải được Kho Nhãn Dán Zalo (thử bấm Tải lại kho)".into();
                    }
                }
                GuiEvent::StickerPackItemsLoaded {
                    cate_id,
                    name,
                    items,
                } => {
                    self.loading_sticker_packs.remove(&cate_id);
                    let count = items.len();
                    if items.is_empty() {
                        self.failed_sticker_packs.insert(cate_id);
                        self.status_msg = format!("Chưa tải được bộ nhãn \"{name}\"");
                    } else {
                        self.failed_sticker_packs.remove(&cate_id);
                        if !self
                            .pinned_sticker_packs
                            .iter()
                            .any(|(id, _)| *id == cate_id)
                        {
                            self.pinned_sticker_packs.insert(0, (cate_id, name.clone()));
                        }
                        self.sticker_pack_items.insert(cate_id, items);
                        self.status_msg = format!("Đã mở bộ nhãn \"{name}\" ({count} nhãn dán)");
                    }
                }
                GuiEvent::StickerSearchResults { keyword, items } => {
                    self.sticker_search_loading = false;
                    let count = items.len();
                    self.sticker_search_results = items;
                    self.status_msg =
                        format!("Tìm thấy {count} nhãn dán cho từ khóa \"{keyword}\"");
                }
                GuiEvent::StickerSuggestKeywordsLoaded(kws) => {
                    for k in kws {
                        self.sticker_suggest_keywords.insert(k);
                    }
                }
                GuiEvent::ComposerStickerSuggestions { keyword, items } => {
                    self.composer_sticker_loading.remove(&keyword);
                    self.composer_sticker_cache.insert(keyword, items);
                }
                GuiEvent::LinkPreviewReady(meta) => {
                    self.loading_link_previews.remove(&meta.url);
                    if !meta.thumb.is_empty() {
                        let key = thumb_cache_key(&meta.thumb);
                        self.request_sticker_image(key, meta.thumb.clone());
                    }
                    let mut updated_any = false;
                    for t in &mut self.threads {
                        for m in &mut t.messages {
                            let matches_url = m.link_url.as_deref() == Some(meta.url.as_str())
                                || crate::chat::extract_first_url(&m.text).as_deref()
                                    == Some(meta.url.as_str());
                            if matches_url {
                                if m.link_url.is_none() {
                                    m.link_url = Some(meta.url.clone());
                                    updated_any = true;
                                }
                                if (m.link_title.is_none()
                                    || m.link_title.as_deref() == Some(meta.url.as_str()))
                                    && !meta.title.is_empty()
                                {
                                    m.link_title = Some(meta.title.clone());
                                    updated_any = true;
                                }
                                if m.link_desc.is_none() && !meta.desc.is_empty() {
                                    m.link_desc = Some(meta.desc.clone());
                                    updated_any = true;
                                }
                                let old_thumb_expired = m
                                    .link_thumb
                                    .as_deref()
                                    .map(|th| {
                                        th.is_empty()
                                            || (th.contains("zpcloud.zdn.vn")
                                                && !self.sticker_textures.contains_key(&thumb_cache_key(th)))
                                    })
                                    .unwrap_or(true);
                                if old_thumb_expired && !meta.thumb.is_empty() {
                                    m.link_thumb = Some(meta.thumb.clone());
                                    updated_any = true;
                                }
                                if m.link_src.is_none() && !meta.src.is_empty() {
                                    m.link_src = Some(meta.src.clone());
                                    updated_any = true;
                                }
                            }
                        }
                    }
                    self.link_metadata_cache.insert(meta.url.clone(), meta);
                    if updated_any {
                        self.persist_threads_async();
                    }
                }
                GuiEvent::MessageTranslated {
                    thread_id,
                    msg_id,
                    result,
                    generation,
                } => {
                    let key = crate::chat::translate_request_key(&thread_id, &msg_id);
                    if self.translate_generation.get(&key).copied().unwrap_or(0) != generation {
                        return;
                    }
                    self.translate_generation.remove(&key);
                    self.translate_pending.remove(&key);
                    match result {
                        Ok(text) => {
                            if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                                if let Some(m) = t.messages.iter_mut().find(|m| {
                                    crate::message_navigation::message_matches_reference(
                                        m, &msg_id,
                                    )
                                }) {
                                    if crate::chat::is_vanished_message(m) {
                                        return;
                                    }
                                    m.translation = Some(text);
                                }
                            }
                        }
                        Err(error) => {
                            self.status_msg = error;
                        }
                    }
                }
                GuiEvent::MessageSearchResults { generation, hits } => {
                    if generation == self.search_generation {
                        self.search_db_hits = hits;
                        self.search_dispatched_at = None;
                        self.thread_list_cache = None;
                    }
                }
                GuiEvent::GroupMembersLoaded { group_id, members } => {
                    self.fetching_group_members.remove(&group_id);
                    let previous_avatars: HashMap<String, Option<String>> = self
                        .group_members_map
                        .get(&group_id)
                        .map(|old| {
                            old.iter()
                                .map(|m| (m.id.clone(), m.avatar.clone()))
                                .collect()
                        })
                        .unwrap_or_default();
                    for m in &members {
                        if let Some(ava_url) = m.avatar.as_deref() {
                            let cached = previous_avatars.get(&m.id).and_then(|a| a.as_deref());
                            invalidate_avatar_texture_for_fresher_url(
                                AvatarTextureCaches {
                    textures: &mut self.sticker_textures,
                    texture_lru: &mut self.texture_lru,
                    last_frame_textures: &mut self.last_frame_textures,
                    pending_uploads: &mut self.pending_texture_uploads,
                    loading_stickers: &mut self.loading_stickers,
                    failed_stickers: &mut self.failed_stickers,
                },
                                cached,
                                Some(ava_url),
                            );
                            if let Some(key) = avatar_texture_key(Some(ava_url)) {
                                self.request_sticker_image(key, ava_url.to_string());
                            }
                        }
                    }
                    if let Some(t) = self.threads.iter_mut().find(|th| th.id == group_id) {
                        t.presentation.members = members.clone();
                    }
                    self.group_members_map.insert(group_id, members);
                }
                GuiEvent::FriendStatusChecked {
                    user_id,
                    status,
                    online,
                    is_oa,
                } => {
                    self.checking_friend_status.remove(&user_id);
                    if is_oa {
                        for t in &mut self.threads {
                            if t.id == user_id {
                                t.presentation.is_oa = Some(true);
                            }
                        }
                        self.friend_status_map.remove(&user_id);
                    } else {
                        self.friend_status_map.insert(user_id.clone(), status);
                        if let Some(onl) = online {
                            self.user_online_map.insert(user_id.clone(), onl);
                        }
                        if let Some(ref mut prof) = self.phone_lookup_result {
                            if prof.user_id == user_id {
                                prof.friendship = status;
                            }
                        }
                    }
                }
                GuiEvent::PhoneLookupSuccess(res) => {
                    self.phone_lookup_loading = false;
                    self.phone_lookup_error = None;
                    self.phone_modal_open = true;
                    self.show_toast(format!("Đã tìm thấy tài khoản: {}", res.display_name));
                    self.friend_status_map
                        .insert(res.user_id.clone(), res.friendship);
                    self.phone_lookup_result = Some(res);
                }
                GuiEvent::PhoneLookupFailed(err) => {
                    self.phone_lookup_loading = false;
                    self.phone_lookup_result = None;
                    self.phone_modal_open = true;
                    self.phone_lookup_error = Some(err);
                }
                GuiEvent::SendFailed {
                    thread_id,
                    text,
                    error,
                    client_message_id,
                } => {
                    let marked = self.mark_pending_bubble_failed(
                        &thread_id,
                        &text,
                        client_message_id.as_deref(),
                    );
                    let recovered = client_message_id
                        .as_deref()
                        .is_some_and(|cli| !cli.is_empty());
                    let surfaced = marked
                        || self.push_failed_bubble_if_absent(
                            &thread_id,
                            &text,
                            client_message_id.as_deref(),
                        );
                    if !surfaced && !recovered && self.input_message.is_empty() && !text.is_empty()
                    {
                        self.input_message = match worker::parse_outbox_retry_key(&text) {
                            Some(worker::OutboxRetryKey::Quote { body, .. })
                            | Some(worker::OutboxRetryKey::Forward { body, .. })
                            | Some(worker::OutboxRetryKey::EditPending { body, .. })
                            | Some(worker::OutboxRetryKey::EditRecalled { body, .. }) => body,
                            None => text.clone(),
                        };
                    }
                    self.mark_send_failed(&thread_id, &text, &error);
                    let toast_text = if error.starts_with('⚠') {
                        error
                    } else {
                        format!("❌ Không gửi được: {error}")
                    };
                    self.show_toast(toast_text);
                }
                GuiEvent::CallStateChanged(state) => {
                    if let Some(trigger) = crate::media::call_sound_trigger_for_state(&state) {
                        self.drive_call_sound(trigger, false);
                    }
                    if call_state_is_terminal(&state) {
                        let keep_error_dialog =
                            terminal_state_keeps_error_dialog(self.active_call.as_ref());
                        clear_call_video_textures(
                            &mut self.sticker_textures,
                            &mut self.texture_lru,
                            &mut self.last_frame_textures,
                            true,
                        );
                        if !keep_error_dialog {
                            self.active_call = None;
                        }
                        if let Some(msg) = call_state_terminal_toast(&state) {
                            self.show_toast(msg);
                        }
                        ctx.request_repaint();
                    } else if let Some(ref mut call) = self.active_call {
                        let was_connected = call.connected;
                        if state == "incall" || state == "connected" {
                            call.is_incoming_ringing = false;
                            call.connected = true;
                        }
                        if call.error_reason.is_none() {
                            call.state_label = match state.as_str() {
                                "calling" | "ringing" => "Đang đổ chuông…".into(),
                                "incoming_ringing" => "Cuộc gọi đến đang đổ chuông…".into(),
                                "connecting" => "Đang kết nối luồng âm thanh/video…".into(),
                                "incall" | "connected" => {
                                    "Đang trong cuộc gọi (Pure-Rust VoIP)".into()
                                }
                                _ => format!("Đang kết nối ({state})…"),
                            };
                        }
                        if (state == "incall" || state == "connected")
                            && !was_connected
                            && call.is_video
                            && !call.cam_enabled
                        {
                            if let Some(tx) = WORKER_TX.get() {
                                let _ = tx.send(WorkerCmd::SetCallMediaState {
                                    is_on_mic: !call.mic_muted,
                                    is_on_cam: false,
                                });
                            }
                        }
                    }
                }
                GuiEvent::IncomingCall {
                    call_id,
                    caller_id,
                    caller_name,
                    is_video,
                    is_group,
                    show_share_screen_btn,
                } => {
                    if is_video {
                        worker::warm_camera_readiness(Some(ctx.clone()));
                    }
                    let was_video = self
                        .active_call
                        .as_ref()
                        .filter(|c| c.call_id == call_id && call_id != 0 && c.error_reason.is_none())
                        .is_some_and(|c| c.is_video);
                    let absorb = self
                        .active_call
                        .as_mut()
                        .map(|existing| {
                            absorb_incoming_call_replay(
                                existing, call_id, &caller_id, is_video, is_group,
                            )
                        })
                        .unwrap_or(IncomingCallAbsorb::None);
                    match absorb {
                        IncomingCallAbsorb::VideoUpgrade => {
                            let sent = WORKER_TX
                                .get()
                                .is_some_and(|tx| tx.send(video_upgrade_answer(call_id)).is_ok());
                            if sent {
                                crate::call::trace_line(
                                    "VIDEO_UPGRADE",
                                    format!("auto-ack call_id={call_id} camera=off"),
                                );
                                self.status_msg =
                                    "Đã nhận luồng video từ đối phương (camera vẫn tắt)".into();
                            } else {
                                crate::call::trace_line(
                                    "VIDEO_UPGRADE",
                                    format!(
                                        "auto-ack call_id={call_id} failed: worker channel unavailable"
                                    ),
                                );
                                self.status_msg =
                                    "⚠️ Không gửi được xác nhận video tới cuộc gọi".into();
                            }
                            ctx.request_repaint();
                            continue;
                        }
                        IncomingCallAbsorb::Replay => {
                            if is_video && !was_video {
                                self.status_msg = "Cuộc gọi đã chuyển sang Video".into();
                            }
                            if let Some(ref mut call) = self.active_call {
                                call.show_share_screen_btn = show_share_screen_btn;
                            }
                            ctx.request_repaint();
                            continue;
                        }
                        IncomingCallAbsorb::None => {}
                    }
                    if connected_overlay_keeps_invite(self.active_call.as_ref(), is_video) {
                        ctx.request_repaint();
                        continue;
                    }
                    let caller_muted = crate::unread::active_mute_until(
                        &self.settings.muted_threads,
                        &caller_id,
                        is_group,
                        crate::login::unix_now(),
                    )
                    .is_some();
                    self.drive_call_sound(
                        crate::media::CallSoundTrigger::IncomingCall,
                        caller_muted,
                    );
                    #[cfg(windows)]
                    self.restore_windows_tray(ctx);
                    let caller_hidden_locked = {
                        let presentation_hidden = self
                            .threads
                            .iter()
                            .find(|t| t.id == caller_id)
                            .map(|t| t.presentation.hidden)
                            .unwrap_or(false);
                        self.is_thread_hidden_locked(&caller_id, presentation_hidden)
                    };
                    let resolved_name = if caller_hidden_locked {
                        "ctdozlite".to_string()
                    } else {
                        self.threads
                            .iter()
                            .find(|t| t.id == caller_id)
                            .map(|t| t.name.clone())
                            .unwrap_or(caller_name)
                    };
                    self.status_msg = incoming_call_status_text(
                        self.app_locked || caller_hidden_locked,
                        &resolved_name,
                        is_video,
                    );
                    let ffmpeg_ok = camera_readiness_cached()
                        .map(|r| r != CameraReadiness::MissingFfmpeg)
                        .unwrap_or_else(crate::media::is_ffmpeg_available_cached);
                    let cam_enabled = if is_video && ffmpeg_ok {
                        let (_, cams, scanning) =
                            crate::media::list_media_devices_nonblocking(false);
                        incoming_initial_cam_enabled(true, true, &cams, scanning)
                    } else {
                        false
                    };
                    let mut incoming = ActiveCallOverlay::new(
                        caller_id,
                        resolved_name,
                        is_video,
                        is_group,
                        "Cuộc gọi đến đang đổ chuông…".into(),
                        cam_enabled,
                        true,
                    );
                    incoming.call_id = call_id;
                    incoming.show_share_screen_btn = show_share_screen_btn;
                    self.active_call = Some(incoming);
                    ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                        egui::UserAttentionType::Critical,
                    ));
                }
                GuiEvent::CallRejected { code, reason } => {
                    self.drive_call_sound(crate::media::CallSoundTrigger::Rejected, false);
                    let toast = call_rejected_toast(code, &reason);
                    let busy = toast.is_some();
                    if let Some(msg) = toast {
                        self.show_toast(msg);
                    }
                    self.status_msg = format!("⚠️ Từ chối cuộc gọi (mã {code}): {reason}");
                    if busy {
                        clear_call_video_textures(
                            &mut self.sticker_textures,
                            &mut self.texture_lru,
                            &mut self.last_frame_textures,
                            true,
                        );
                        self.active_call = None;
                    } else if let Some(call) = self.active_call.as_mut() {
                        call.state_label = "Không thể thực hiện cuộc gọi".into();
                        call.error_code = Some(code);
                        call.error_reason = Some(reason);
                        call.error_at = Some(std::time::Instant::now());
                    }
                    ctx.request_repaint();
                }
                GuiEvent::CallVideoAu(job) => {
                    if self.remote && self.active_call.is_some() && !job.au.is_empty() {
                        let _ = self.call_video_tx.try_send(job);
                    }
                }
                GuiEvent::CallParticipants(list) => {
                    if let Some(ref mut call) = self.active_call {
                        call.participants = list;
                        ctx.request_repaint();
                    }
                }
                GuiEvent::CallScreenShareChanged {
                    sharing,
                    self_sharing,
                    sharer_uid,
                    sharer_name,
                    show_share_screen_btn,
                    cam_enabled,
                } => {
                    if let Some(ref mut call) = self.active_call {
                        call.screen_sharing = sharing;
                        call.screen_sharing_self = self_sharing;
                        call.screen_sharer_uid = sharer_uid.clone();
                        call.show_share_screen_btn = show_share_screen_btn;
                        call.cam_enabled = cam_enabled;
                        call.screen_sharer_name = if !sharing {
                            String::new()
                        } else if self_sharing {
                            "Bạn".to_string()
                        } else if !sharer_name.is_empty() {
                            sharer_name
                        } else if let Some(p) =
                            call.participants.iter().find(|p| p.uid == sharer_uid)
                        {
                            p.name.clone()
                        } else if !call.is_group {
                            call.partner_name.clone()
                        } else {
                            sharer_uid
                        };
                        ctx.request_repaint();
                    }
                }
                GuiEvent::StatusUpdate(msg) => {
                    if msg.starts_with("⏹ Đã hủy gửi") {
                        self.show_toast(msg);
                    } else {
                        self.status_msg = match msg.strip_prefix("Thu hồi thất bại trên máy chủ: ")
                        {
                            Some(raw) => {
                                format!("Thu hồi thất bại: {}", recall_failure_text(raw))
                            }
                            None => msg,
                        };
                    }
                }
                GuiEvent::Toast(msg) => {
                    self.show_toast(msg);
                }
                GuiEvent::ScriptToast { thread_id, message } => {
                    if thread_id.is_empty() {
                        self.refresh_saved_credentials_cache();
                    }
                    self.show_toast(self.mask_toast_if_locked("Thông báo mới", message));
                }
                GuiEvent::GroupLeft {
                    uin,
                    activation_gen,
                    group_id,
                    success,
                    error,
                } => {
                    if !crate::chat::matches_account_activation(
                        &uin,
                        activation_gen,
                        &self.user_uin,
                        crate::account_manager::account_epoch(),
                    ) {
                        continue;
                    }
                    if success {
                        if self.archived_state.on_group_left(&group_id) {
                            self.archived_ui_rev = self.archived_ui_rev.wrapping_add(1);
                            self.thread_list_cache = None;
                        }
                        self.apply_remote_thread_removed(&group_id);
                        self.show_toast("Đã rời nhóm thành công");
                    } else if let Some(err) = error {
                        self.show_toast(format!("Rời nhóm thất bại: {err}"));
                    }
                }
                GuiEvent::ThreadDeleted {
                    thread_id,
                    is_group: _,
                    error,
                } => {
                    if !self.remote {
                        continue;
                    }
                    if let Some(err) = error {
                        self.show_toast(format!("Xoá hội thoại thất bại: {err}"));
                        continue;
                    }
                    let name = self
                        .threads
                        .iter()
                        .find(|t| t.id == thread_id)
                        .map(|t| t.name.clone())
                        .unwrap_or_default();
                    self.apply_remote_thread_removed(&thread_id);
                    self.show_toast(format!("Đã xoá hội thoại \"{name}\""));
                }
                GuiEvent::ScriptLogsUpdated { .. } => {
                    // Drawer Scripts đọc log trực tiếp từ DB khi render nên chỉ cần repaint.
                    ctx.request_repaint();
                }
                GuiEvent::HistoryReachedStart {
                    thread_id,
                    account_uin,
                } => {
                    if !account_uin.is_empty()
                        && !self.user_uin.is_empty()
                        && account_uin != self.user_uin
                    {
                        continue;
                    }
                    self.history_reached_start.insert(thread_id);
                    self.show_toast("Đã hiển thị toàn bộ lịch sử tin nhắn của cuộc trò chuyện này");
                }
                GuiEvent::HistoryLoadFinished {
                    thread_id,
                    account_uin,
                    completed,
                } => {
                    if !account_uin.is_empty()
                        && !self.user_uin.is_empty()
                        && account_uin != self.user_uin
                    {
                        continue;
                    }
                    self.hydrating_threads.remove(&thread_id);
                    if completed {
                        self.hydrated_threads.insert(thread_id);
                    }
                }
                GuiEvent::HistoryStatusUpdate { text, account_uin } => {
                    if !account_uin.is_empty()
                        && !self.user_uin.is_empty()
                        && account_uin != self.user_uin
                    {
                        continue;
                    }
                    self.status_msg = text;
                }
                GuiEvent::GroupNoteLoaded { thread_id, uin, note, watch, error } => {
                    self.group_note_loading.remove(&thread_id);
                    // Stale (đổi acc trước khi worker trả) → bỏ, không đè cache acc mới.
                    if uin != self.user_uin {
                        return;
                    }
                    match note {
                        Some(n) => {
                            // Không đè draft user đang gõ: chỉ nạp khi chưa ai sửa.
                            if !self.group_note_edited_at.contains_key(&thread_id)
                                && !self.group_note_drafts.contains_key(&thread_id)
                            {
                                self.group_note_drafts.insert(thread_id.clone(), n);
                            }
                            self.group_watch_cache.insert(thread_id.clone(), watch);
                            self.group_note_loaded.insert(thread_id.clone());
                            self.group_note_load_error.remove(&thread_id);
                        }
                        None => {
                            self.group_note_load_error.insert(
                                thread_id.clone(),
                                error.unwrap_or_else(|| "Không mở được DB".to_string()),
                            );
                        }
                    }
                }
                GuiEvent::GroupNoteSaved { thread_id, saved_at_label, error } => {
                    match error {
                        None => {
                            self.group_note_saved_label.insert(thread_id.clone(), saved_at_label);
                            // Thành công mới clear pending; fail giữ lại để tick sau retry.
                            self.group_note_edited_at.remove(&thread_id);
                            self.group_note_save_retry_at.remove(&thread_id);
                        }
                        Some(e) => {
                            self.group_note_saved_label.insert(
                                thread_id.clone(),
                                "Lưu thất bại, sẽ thử lại".to_string(),
                            );
                            // Giữ group_note_edited_at (pending) + đánh dấu mốc retry.
                            self.group_note_save_retry_at
                                .insert(thread_id.clone(), std::time::Instant::now());
                            let _ = e;
                        }
                    }
                }
                GuiEvent::GroupStatsReady { thread_id, uin, stats } => {
                    self.group_stats_loading.remove(&thread_id);
                    if uin != self.user_uin {
                        return;
                    }
                    self.group_stats_cache
                        .insert(thread_id, (std::time::Instant::now(), stats));
                }
                GuiEvent::RefreshFinished {
                    threads,
                    messages,
                    errors,
                    manual,
                } => {
                    if messages > 0 {
                        self.hydrated_threads.clear();
                        self.reload_selected_history();
                    }
                    let msg = if errors.is_empty() {
                        format!("✅ Đã làm mới {threads} hội thoại ({messages} tin nhắn)")
                    } else {
                        format!(
                            "⚠️ Làm mới {threads} hội thoại · {} lỗi (vd. {})",
                            errors.len(),
                            errors[0]
                        )
                    };
                    self.status_msg = msg.clone();
                    if manual {
                        self.show_toast(msg);
                    }
                }
                GuiEvent::ScheduledListUpdated => {
                    let prev_cnt = self.scheduled_items.len();
                    self.refresh_scheduled_items();
                    if self.scheduled_items.len() < prev_cnt {
                        if !self.remote
                            && self.settings.enable_notifications
                            && self.settings.play_notification_sound
                            && !self
                                .settings
                                .dnd_active_at(crate::login::unix_now())
                        {
                            crate::media::play_notification_chime();
                        }
                        self.show_toast("⏰ Đã gửi tự động tin nhắn hẹn giờ / nhắc hẹn");
                    }
                }
                GuiEvent::ReminderDue(items) => {
                    if items.is_empty() {
                        return;
                    }
                    if self.active_account_epoch != cur_epoch {
                        continue;
                    }
                    if !self.remote
                        && self.settings.enable_notifications
                        && self.settings.play_notification_sound
                        && !self
                            .settings
                            .dnd_active_at(crate::login::unix_now())
                    {
                        crate::media::play_notification_chime();
                    }
                    for r in &items {
                        if !self.reminder_due_pending.iter().any(|p| {
                            p.thread_id == r.thread_id && p.msg_id == r.msg_id && p.due_at == r.due_at
                        }) {
                            self.reminder_due_pending.push(r.clone());
                        }
                    }
                    self.refresh_draft_reminder_cache();
                    let first = &items[0];
                    let preview: String = first.text_preview.chars().take(80).collect();
                    let extra = if items.len() > 1 {
                        format!(" (+{} nhắc khác)", items.len() - 1)
                    } else {
                        String::new()
                    };
                    let raw_toast =
                        format!("⏰ Nhắc tin: {preview}{extra} — bấm vào đây để xem");
                    self.show_toast(
                        self.mask_toast_if_locked("⏰ Bạn có nhắc hẹn đến hạn", raw_toast),
                    );
                }
                GuiEvent::ReminderListUpdated => {
                    self.refresh_draft_reminder_cache();
                }
                GuiEvent::DraftRestored {
                    account,
                    thread_id,
                    text,
                    reply_ref,
                } => {
                    if account != self.user_uin {
                        continue;
                    }
                    if self.draft_restore_inflight.as_deref() == Some(thread_id.as_str()) {
                        self.draft_restore_inflight = None;
                    }
                    if !text.trim().is_empty() {
                        self.draft_map.insert(thread_id.clone(), text.clone());
                    }
                    if !reply_ref.trim().is_empty() {
                        self.draft_reply_map
                            .insert(thread_id.clone(), reply_ref.clone());
                    }
                    if !text.trim().is_empty() || !reply_ref.trim().is_empty() {
                        self.draft_threads.insert(thread_id.clone());
                    }
                    let is_current = self
                        .threads
                        .get(self.selected_thread_index)
                        .is_some_and(|t| t.id == thread_id);
                    if !is_current || !self.input_message.is_empty() {
                        continue;
                    }
                    self.input_message = text.clone();
                    if !reply_ref.is_empty() {
                        self.replying_to = self
                            .threads
                            .get(self.selected_thread_index)
                            .and_then(|t| {
                                t.messages.iter().find(|m| m.id == reply_ref).cloned()
                            });
                    }
                    self.draft_autosave.observed_text = text.clone();
                    self.draft_autosave.observed_reply = reply_ref.clone();
                    self.draft_autosave.saved_text = text;
                    self.draft_autosave.saved_reply = reply_ref;
                }
                GuiEvent::SavedItemsLoaded { account, items } => {
                    self.saved_items_refresh_inflight = false;
                    if account != self.user_uin {
                        self.refresh_saved_items();
                        continue;
                    }
                    self.saved_items = items;
                }
                GuiEvent::DraftReminderCacheLoaded {
                    account,
                    draft_threads,
                    reminders,
                    drafts,
                } => {
                    self.draft_reminder_refresh_inflight = false;
                    if account != self.user_uin {
                        self.refresh_draft_reminder_cache();
                        continue;
                    }
                    self.draft_threads = draft_threads.into_iter().collect();
                    self.reminder_items = reminders;
                    for (tid, text, reply_ref) in drafts {
                        if self.draft_map.contains_key(&tid) {
                            continue;
                        }
                        if !text.is_empty() {
                            self.draft_map.insert(tid.clone(), text);
                        }
                        if !reply_ref.is_empty() {
                            self.draft_reply_map.insert(tid, reply_ref);
                        }
                    }
                }
                GuiEvent::GroupPrivacyLoaded { thread_id, uin, allowed } => {
                    self.group_privacy_loading.remove(&thread_id);
                    if uin != self.user_uin {
                        continue;
                    }
                    self.group_privacy_cache.insert(thread_id, allowed);
                }
                GuiEvent::GroupPrivacySaved { thread_id, uin, allowed, ok, error } => {
                    if uin != self.user_uin {
                        continue;
                    }
                    if ok {
                        self.group_privacy_cache.insert(thread_id, allowed);
                    } else {
                        self.group_privacy_cache.insert(thread_id, !allowed);
                        if let Some(msg) = error {
                            self.show_toast(msg);
                        }
                        self.show_toast("Không đổi được quyền — giữ nguyên");
                    }
                }
                GuiEvent::GroupWatchUpdated { uin, thread_id, keywords, ok, added_kw } => {
                    if uin != self.user_uin {
                        continue;
                    }
                    if ok {
                        self.group_watch_cache.insert(thread_id.clone(), keywords);
                        if let Some(kw) = &added_kw {
                            if self.group_watch_inputs.get(&thread_id) == Some(kw) {
                                self.group_watch_inputs.insert(thread_id, String::new());
                            }
                        }
                    } else if added_kw.is_some() {
                        self.show_toast("Từ khóa đã có hoặc lưu thất bại");
                    }
                }
                GuiEvent::ReminderSaved { account, thread_id, msg_id, due_at, now_sec, error } => {
                    if account != self.user_uin {
                        continue;
                    }
                    match error {
                        None => {
                            let is_current_pick = self
                                .remind_pick_msg
                                .as_ref()
                                .is_some_and(|(tid, mid, _)| tid == &thread_id && mid == &msg_id);
                            if is_current_pick {
                                self.remind_pick_msg = None;
                                self.remind_custom_open = false;
                                self.remind_custom_input.clear();
                            }
                            self.refresh_draft_reminder_cache();
                            self.show_toast(format!(
                                "⏰ Sẽ nhắc lại lúc {}",
                                crate::scheduler::format_reminder_time(due_at, now_sec)
                            ));
                        }
                        Some(e) => {
                            self.show_toast(format!("⚠️ {e}"));
                        }
                    }
                }
                GuiEvent::MessageStarred { uin, epoch, thread_id, msg_id, starred, error } => {
                    if uin != self.user_uin || epoch != self.active_account_epoch {
                        continue;
                    }
                    let failed = error.is_some();
                    let rolled_back = reconcile_star_flag(
                        &mut self.threads,
                        &thread_id,
                        &msg_id,
                        starred,
                        failed,
                    );
                    if failed && rolled_back {
                        self.persist_threads_async();
                    }
                    match error {
                        None => {
                            self.saved_items_refresh_inflight = false;
                            self.refresh_saved_items();
                        }
                        Some(e) => {
                            let label = if starred { "lưu" } else { "bỏ lưu" };
                            self.show_toast(format!("⚠️ Không {label} được tin nhắn: {e}"));
                        }
                    }
                }
                GuiEvent::SyncFinished {
                    added,
                    errors,
                    cancelled,
                } => {
                    if added > 0 {
                        self.history_reached_start.clear();
                        self.hydrated_threads.clear();
                        self.hydrating_threads.clear();
                    }
                    let mut msg = if !cancelled && added == 0 && errors.is_empty() {
                        let total_have: usize = self
                            .threads
                            .iter()
                            .filter(|t| t.is_group || t.name.contains("Cloud của tôi"))
                            .map(|t| t.messages.len())
                            .sum();
                        format!(
                            "Đồng bộ xong: đã có đầy đủ {total_have} tin nhắn Nhóm/Cloud mới nhất (0 tin cũ hơn trên máy chủ)"
                        )
                    } else {
                        let head = if cancelled {
                            "Đã dừng đồng bộ"
                        } else {
                            "Đồng bộ xong"
                        };
                        format!("{head}: lưu thêm {added} tin cũ")
                    };
                    if let Some(first) = errors.first() {
                        msg.push_str(&format!(" · {} lỗi (vd. {first})", errors.len()));
                    }
                    self.status_msg = msg.clone();
                    self.show_toast(msg);
                }
                GuiEvent::UpdateCheckFinished { result, silent } => {
                    self.update_checking = false;
                    match result {
                        Ok(info) => {
                            if info.has_update {
                                let msg = format!(
                                    "🚀 Có bản cập nhật mới v{} trên GitHub (hiện tại: v{})",
                                    info.latest_version, info.current_version
                                );
                                self.update_status = msg.clone();
                                let is_skipped = silent
                                    && !self.settings.skipped_update_version.is_empty()
                                    && self.settings.skipped_update_version == info.latest_version;
                                let already_notified = self.last_notified_update_version.as_deref()
                                    == Some(info.latest_version.as_str());
                                if !is_skipped {
                                    self.show_toast(msg);
                                    if !already_notified || !silent {
                                        self.last_notified_update_version =
                                            Some(info.latest_version.clone());
                                        self.update_modal_open = true;
                                        self.update_banner_dismissed = false;
                                        if self.settings.enable_notifications {
                                            crate::updater::notify_os_new_update(
                                                &info.latest_version,
                                                &info.current_version,
                                                &info.release_title,
                                            );
                                        }
                                    }
                                }
                            } else {
                                self.update_status = format!(
                                    "✅ Bạn đang sử dụng phiên bản mới nhất (v{})",
                                    info.current_version
                                );
                                if !silent {
                                    self.show_toast(&self.update_status.clone());
                                }
                            }
                            self.update_info = Some(info);
                        }
                        Err(e) => {
                            self.update_status = format!("⚠️ Không kiểm tra được cập nhật: {e}");
                            if !silent {
                                self.show_toast(&self.update_status.clone());
                            }
                        }
                    }
                }
                GuiEvent::UpdateDownloadStatus {
                    downloading,
                    message,
                } => {
                    self.update_downloading = downloading;
                    if !downloading {
                        self.update_progress = None;
                    }
                    self.update_status = message.clone();
                    self.show_toast(message);
                }
                GuiEvent::UpdateDownloadProgress { downloaded, total } => {
                    self.update_downloading = true;
                    self.update_progress = Some((downloaded, total));
                }
                GuiEvent::UpdateAppliedAndRestarting(ver) => {
                    self.update_downloading = false;
                    self.show_toast(format!("✅ Đã cập nhật lên v{ver} — Đang khởi động lại…"));
                    self.allow_quit = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                GuiEvent::SocialProfileLoaded(res) => {
                    self.feed_loading_profile = false;
                    match res {
                        Ok(prof) => {
                            self.apply_social_profile_identity(&prof);
                            self.feed_profile = Some(prof);
                            self.feed_profile_error = None;
                        }
                        Err(e) => {
                            self.feed_profile_error = Some(e);
                        }
                    }
                }
                GuiEvent::SocialAvatarsLoaded(res) => {
                    self.feed_loading_avatars = false;
                    match res {
                        Ok(photos) => {
                            self.feed_avatars = photos;
                            self.feed_avatars_error = None;
                        }
                        Err(e) => {
                            self.feed_avatars_error = Some(e);
                        }
                    }
                }
                GuiEvent::SocialTimelineLoaded(res) => {
                    self.feed_loading_timeline = false;
                    match res {
                        Ok((profiles, items)) => {
                            self.feed_friend_profiles = profiles;
                            self.feed_items = items;
                            self.feed_timeline_error = None;
                        }
                        Err(e) => {
                            self.feed_timeline_error = Some(e);
                        }
                    }
                }
                GuiEvent::MuteSnapshotSynced { mute_map, .. } => {
                    let now_ts = crate::login::unix_now() as i64;
                    apply_mute_snapshot_to_state(
                        &mut self.settings.muted_threads,
                        &mut self.threads,
                        mute_map,
                        now_ts,
                    );
                    self.settings.save();
                    self.persist_threads_async();
                }
                GuiEvent::PinnedSnapshotSynced { pinned_ids, .. } => {
                    self.apply_pinned_snapshot(&pinned_ids);
                }
                GuiEvent::ThreadFlagReconciled {
                    kind,
                    thread_id,
                    desired,
                    ok,
                    error,
                    snapshot,
                    op_seq,
                    ..
                } => {
                    let is_latest = self.reconcile_thread_flag(
                        ctx,
                        kind,
                        &thread_id,
                        desired,
                        ok,
                        error.as_deref(),
                        op_seq,
                    );
                    if is_latest {
                        if let Some(snapshot) = snapshot {
                            match snapshot {
                                ThreadFlagSnapshot::Pinned(ids) => {
                                    self.apply_pinned_snapshot(&ids)
                                }
                                ThreadFlagSnapshot::ManualUnread(marks) => {
                                    crate::unread::merge_manual_unread_marks(
                                        &mut self.threads,
                                        &marks,
                                    );
                                    self.persist_threads_async();
                                }
                            }
                        }
                    }
                }
                GuiEvent::ThreadFlagDropped {
                    kind,
                    thread_id,
                    desired,
                    op_seq,
                    message,
                } => {
                    self.reconcile_thread_flag(
                        ctx,
                        kind,
                        &thread_id,
                        desired,
                        false,
                        Some(&message),
                        op_seq,
                    );
                }
                GuiEvent::MediaPageLoaded {
                    request_id,
                    rows,
                    has_more,
                    error,
                } => {
                    if let Some(state_id) = self.media_page_requests.remove(&request_id) {
                        let mut state: (Vec<crate::store::StoredMessage>, bool) = ctx
                            .data(|d| d.get_temp(state_id))
                            .unwrap_or((Vec::new(), true));
                        if let Some(err) = error {
                            self.show_toast(format!("Không tải thêm được lịch sử: {err}"));
                        } else {
                            for row in rows {
                                if !state.0.iter().any(|r| r.msg_id == row.msg_id) {
                                    state.0.push(row);
                                }
                            }
                            state.1 = has_more;
                        }
                        ctx.data_mut(|d| d.insert_temp(state_id, state));
                    }
                }
                GuiEvent::MuteEventsReceived { events, .. } => {
                    if apply_mute_events_to_state(
                        &mut self.settings.muted_threads,
                        &mut self.threads,
                        events,
                    ) {
                        self.settings.save();
                        self.persist_threads_async();
                    }
                }
                GuiEvent::ArchivedChatStatusSynced {
                    uin,
                    activation_gen,
                    enabled,
                } => {
                    if !crate::chat::matches_account_activation(
                        &uin,
                        activation_gen,
                        &self.user_uin,
                        crate::account_manager::account_epoch(),
                    ) {
                        continue;
                    }
                    let crate::chat::SplitPriorityUpdateEffect::Apply(effective) =
                        self.split_priority_state.on_synced(enabled)
                    else {
                        continue;
                    };
                    let map_changed = self
                        .settings
                        .split_priority_inbox_by_uin
                        .get(&uin)
                        .copied()
                        != Some(effective);
                    if map_changed {
                        self.settings
                            .split_priority_inbox_by_uin
                            .insert(uin, effective);
                    }
                    if self.settings.split_priority_inbox != effective {
                        self.settings.split_priority_inbox = effective;
                        if !effective && self.thread_filter == ThreadFilter::Other {
                            self.thread_filter = ThreadFilter::All;
                        }
                        self.archived_ui_rev = self.archived_ui_rev.wrapping_add(1);
                        self.thread_list_cache = None;
                        self.settings.save();
                    } else if map_changed {
                        self.settings.save();
                    }
                }
                GuiEvent::ArchivedChatStatusUpdated {
                    uin,
                    activation_gen,
                    enabled,
                    previous,
                    op_seq,
                    error,
                } => {
                    if !crate::chat::matches_account_activation(
                        &uin,
                        activation_gen,
                        &self.user_uin,
                        crate::account_manager::account_epoch(),
                    ) {
                        continue;
                    }
                    let effect = self.split_priority_state.on_update_result(
                        op_seq,
                        enabled,
                        previous,
                        error.is_none(),
                    );
                    if let crate::chat::SplitPriorityUpdateEffect::Apply(effective) = effect {
                        self.settings.split_priority_inbox = effective;
                        self.settings
                            .split_priority_inbox_by_uin
                            .insert(uin, effective);
                        if !effective && self.thread_filter == ThreadFilter::Other {
                            self.thread_filter = ThreadFilter::All;
                        }
                        self.archived_ui_rev = self.archived_ui_rev.wrapping_add(1);
                        self.thread_list_cache = None;
                        self.settings.save();
                    }
                    if let Some(err) = error {
                        self.show_toast(format!("Không thể đồng bộ mục Ưu tiên/Khác: {err}"));
                    }
                }
                GuiEvent::ArchivedChatListSynced {
                    uin,
                    activation_gen,
                    items,
                    version,
                } => {
                    if !crate::chat::matches_account_activation(
                        &uin,
                        activation_gen,
                        &self.user_uin,
                        crate::account_manager::account_epoch(),
                    ) {
                        continue;
                    }
                    if self.archived_state.apply_synced_list(items, version) {
                        self.archived_ui_rev = self.archived_ui_rev.wrapping_add(1);
                        self.thread_list_cache = None;
                    }
                }
                GuiEvent::ArchivedThreadUpdated {
                    uin,
                    activation_gen,
                    thread_id,
                    is_group,
                    archived,
                    previous_archived,
                    op_seq,
                    version,
                    synced_snapshot,
                    error,
                } => {
                    if !crate::chat::matches_account_activation(
                        &uin,
                        activation_gen,
                        &self.user_uin,
                        crate::account_manager::account_epoch(),
                    ) {
                        continue;
                    }
                    if self.archived_state.apply_thread_updated(
                        &thread_id,
                        is_group,
                        archived,
                        previous_archived,
                        op_seq,
                        version,
                        synced_snapshot,
                        error.is_none(),
                    ) {
                        self.archived_ui_rev = self.archived_ui_rev.wrapping_add(1);
                        self.thread_list_cache = None;
                    }
                    if let Some(err) = error {
                        self.show_toast(format!("Không thể chuyển mục hội thoại: {err}"));
                    }
                }
                GuiEvent::PhoneSyncProgress {
                    uin,
                    progress,
                    status,
                } => {
                    if !uin.is_empty() && self.user_uin != uin {
                        continue;
                    }
                    self.phone_sync_progress = progress;
                    self.phone_sync_status = status.clone();
                    self.status_msg = status;
                }
                GuiEvent::PhoneSyncFinished {
                    uin,
                    threads,
                    protocol,
                    added,
                    phone_added,
                    cloud_added,
                    active_threads,
                    conversations_discovered,
                    cancelled,
                    failure_reason,
                    error,
                    phone_error,
                    warnings,
                } => {
                    if !uin.is_empty() && self.user_uin != uin {
                        continue;
                    }
                    self.phone_sync_progress = 0.0;
                    if added > 0 || phone_added > 0 || cloud_added > 0 || !threads.is_empty() {
                        self.history_reached_start.clear();
                        self.hydrated_threads.clear();
                        self.hydrating_threads.clear();
                    }
                    if !threads.is_empty() {
                        for mut nt in threads {
                            let is_pinned = crate::chat::is_valid_pinned_conversation_id(&nt.id)
                                && (nt.presentation.pinned
                                    || self.settings.pinned_threads.contains(&nt.id)
                                    || crate::chat::is_pinned_in_list(
                                        &nt.id,
                                        nt.is_group,
                                        &self.settings.pinned_threads,
                                    ));
                            nt.presentation.pinned = is_pinned;
                            if let Some(existing) = self.threads.iter_mut().find(|t| t.id == nt.id)
                            {
                                crate::chat::merge_thread_into(existing, nt, true);
                                existing.presentation.pinned =
                                    crate::chat::is_pinned_in_list(
                                        &existing.id,
                                        existing.is_group,
                                        &self.settings.pinned_threads,
                                    );
                            } else if !nt.id.is_empty() && nt.id != "0" {
                                self.threads.push(nt);
                            }
                        }
                        self.settings.save();
                        self.persist_threads_async();
                    }
                    let report = crate::history_sync::PhoneSyncReport {
                        protocol,
                        added,
                        phone_added,
                        cloud_added,
                        active_threads,
                        conversations_discovered,
                        failure_reason,
                        error,
                        warnings,
                    };
                    let msg = phone_sync_completion_message(
                        &report,
                        cancelled,
                        phone_error.as_deref(),
                    );
                    self.phone_sync_last_report = Some(report);
                    self.phone_sync_status = msg.clone();
                    self.status_msg = msg.clone();
                    self.show_toast(msg);
                }
                GuiEvent::MessagePinResult {
                    thread_id,
                    msg_id,
                    pin,
                    topic_id,
                    error,
                } => {
                    if let Some(err) = error {
                        if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                            if let Some(m) = t.messages.iter_mut().find(|m| m.id == msg_id) {
                                m.is_pinned = pin_flag_after_result(m.is_pinned, pin, true);
                            }
                        }
                        self.persist_threads_async();
                        let msg = if pin {
                            format!("⚠️ Không ghim được tin nhắn: {err}")
                        } else {
                            format!("⚠️ Không bỏ ghim được tin nhắn: {err}")
                        };
                        self.status_msg = msg.clone();
                        self.show_toast(msg);
                    } else {
                        if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                            if let Some(m) = t.messages.iter_mut().find(|m| m.id == msg_id) {
                                m.is_pinned = pin_flag_after_result(m.is_pinned, pin, false);
                                if !topic_id.is_empty() {
                                    m.board_topic_id = topic_id;
                                }
                            }
                        }
                        self.persist_threads_async();
                    }
                }
                GuiEvent::PollDetailLoaded { poll_id, result } => {
                    let st = self.polls.entry(poll_id).or_default();
                    st.loading = false;
                    match result {
                        Ok(detail) => {
                            st.detail = Some(detail);
                            st.error = None;
                        }
                        // A failed refresh keeps the last good detail on screen.
                        Err(e) if st.detail.is_none() => st.error = Some(e),
                        Err(_) => {}
                    }
                }
                GuiEvent::PollVoted { poll_id, result } => {
                    let st = self.polls.entry(poll_id).or_default();
                    st.voting = false;
                    let toast = match result {
                        Ok(options) => {
                            st.draft = None;
                            if let Some(d) = st.detail.as_mut() {
                                d.apply_vote_reply(options);
                            }
                            // The worker re-reads the poll right after a vote.
                            st.loading = true;
                            "Đã lưu bình chọn".to_string()
                        }
                        Err(e) => format!("Có lỗi xảy ra trong quá trình bình chọn: {e}"),
                    };
                    self.show_toast(toast);
                }
                GuiEvent::PollCreated { thread_id: _, result } => {
                    match result {
                        Ok(detail) => {
                            let poll_id = detail.poll_id.clone();
                            let st = self.polls.entry(poll_id).or_default();
                            st.detail = Some(detail);
                            st.loading = false;
                            st.error = None;
                            self.poll_create_draft = None;
                            self.show_toast("Đã tạo bình chọn".to_string());
                        }
                        Err(e) => {
                            if let Some(draft) = self.poll_create_draft.as_mut() {
                                draft.sending = false;
                                draft.error = Some(e.clone());
                            }
                            self.show_toast(format!("Không tạo được bình chọn: {e}"));
                        }
                    }
                }
                GuiEvent::PollShared { poll_id, result } => {
                    let st = self.polls.entry(poll_id).or_default();
                    st.lifecycle_busy = false;
                    let toast = match result {
                        Ok(()) => "Đã chia sẻ bình chọn".to_string(),
                        Err(e) => format!("Có lỗi xảy ra khi chia sẻ bình chọn: {e}"),
                    };
                    self.show_toast(toast);
                }
                GuiEvent::PollLocked { poll_id, result } => {
                    let st = self.polls.entry(poll_id).or_default();
                    st.lifecycle_busy = false;
                    let toast = match result {
                        Ok(()) => {
                            if let Some(d) = st.detail.as_mut() {
                                d.closed = true;
                            }
                            st.loading = true;
                            "Đã đóng bình chọn".to_string()
                        }
                        Err(e) => format!("Có lỗi xảy ra khi đóng bình chọn: {e}"),
                    };
                    self.show_toast(toast);
                }
                GuiEvent::PollOptionAdded { poll_id, result } => {
                    let st = self.polls.entry(poll_id).or_default();
                    st.lifecycle_busy = false;
                    let toast = match result {
                        Ok(()) => {
                            st.loading = true;
                            "Đã thêm phương án".to_string()
                        }
                        Err(e) => format!("Có lỗi xảy ra khi thêm phương án: {e}"),
                    };
                    self.show_toast(toast);
                }
                GuiEvent::BoardPinsUpdated {
                    thread_id,
                    topics,
                    error,
                } => {
                    if let Some(_err) = error {
                        // Board read-back is parked (the list API rejects every shape), so stay silent.
                    } else {
                        // The server is authoritative: match topics to bubbles and drop stale local pin flags.
                        let pinned_ids: Vec<String> =
                            topics.iter().map(|t| t.id.clone()).collect();
                        if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                            let mut changed = false;
                            for m in t.messages.iter_mut() {
                                let mut found: Option<&crate::chat::BoardTopic> = None;
                                for topic in &topics {
                                    if topic.msg_ids.iter().any(|id| {
                                        id == &m.id
                                            || (!m.client_message_id.is_empty()
                                                && id == &m.client_message_id)
                                    }) {
                                        found = Some(topic);
                                        break;
                                    }
                                }
                                match found {
                                    Some(topic) => {
                                        if !m.is_pinned || m.board_topic_id != topic.id {
                                            m.is_pinned = true;
                                            m.board_topic_id = topic.id.clone();
                                            changed = true;
                                        }
                                    }
                                    None => {
                                        if m.is_pinned && !pinned_ids.contains(&m.board_topic_id) {
                                            m.is_pinned = false;
                                            m.board_topic_id.clear();
                                            changed = true;
                                        }
                                    }
                                }
                            }
                            if changed {
                                self.persist_threads_async();
                            }
                        }
                    }
                }
                GuiEvent::ProxyUpdated(res) => match res {
                    Ok(Some(url)) => {
                        let redacted = crate::session::redact_proxy_url(&url);
                        self.settings.proxy_url = url;
                        self.settings.save();
                        let msg = format!("🌐 Đã áp dụng Proxy: {redacted}");
                        self.status_msg = msg.clone();
                        self.show_toast(msg);
                    }
                    Ok(None) => {
                        self.settings.proxy_url.clear();
                        self.settings.save();
                        let msg = "🌐 Đã tắt Proxy (kết nối trực tiếp)".to_string();
                        self.status_msg = msg.clone();
                        self.show_toast(msg);
                    }
                    Err(e) => {
                        // Never render a raw proxy URL: it may carry credentials.
                        let display = if self.settings.proxy_url.trim().is_empty() {
                            e
                        } else {
                            let current = self.settings.proxy_url.trim().to_string();
                            e.replace(&current, &crate::session::redact_proxy_url(&current))
                        };
                        let msg = format!("⚠️ Lỗi cấu hình Proxy: {display}");
                        self.status_msg = msg.clone();
                        self.show_toast(msg);
                    }
                },
                GuiEvent::FileDownloaded(res) => match res {
                    Ok((fname, path)) => {
                        // The toast's "Mở thư mục" button reveals the file on demand (#102).
                        self.show_toast_with_reveal(
                            format!("✅ Đã lưu tập tin \"{fname}\" tại {path}"),
                            path,
                        );
                    }
                    Err(e) => {
                        let msg = format!("⚠️ Lỗi lưu tập tin: {e}");
                        self.status_msg = msg.clone();
                        self.show_toast(msg);
                    }
                },
                GuiEvent::MediaSaved { url, result } => {
                    self.saving_media.remove(&url);
                    match result {
                        Ok((fname, path)) => self.show_toast_with_reveal(
                            format!("Đã lưu \"{fname}\" tại {path}"),
                            path,
                        ),
                        Err(e) => self.show_toast(format!("Lỗi tải về: {e}")),
                    }
                }
                GuiEvent::DownloadProgress {
                    id,
                    name,
                    downloaded,
                    total,
                    percent,
                } => {
                    let now = std::time::Instant::now();
                    let row = self.downloads.entry(id).or_insert_with(|| DownloadRow {
                        id,
                        name: name.clone(),
                        downloaded: 0,
                        total: None,
                        percent: None,
                        state: DownloadRowState::Active,
                        updated_at: now,
                    });
                    row.name = name;
                    row.downloaded = downloaded;
                    row.total = total;
                    row.percent = percent;
                    row.updated_at = now;
                    self.prune_download_rows();
                }
                GuiEvent::DownloadFinished { id, outcome } => {
                    if let Some(row) = self.downloads.get_mut(&id) {
                        row.state = match outcome {
                            DownloadOutcome::Saved { path, .. } => {
                                row.percent = Some(100);
                                DownloadRowState::Saved { path }
                            }
                            DownloadOutcome::Cancelled => DownloadRowState::Cancelled,
                            DownloadOutcome::Failed(error) => DownloadRowState::Failed { error },
                        };
                        row.updated_at = std::time::Instant::now();
                    }
                }
                GuiEvent::PrintImageReady {
                    request_id,
                    printers,
                    image_bytes,
                    image_dims,
                    preview,
                } => {
                    if let Some(modal) = self.image_print_modal.as_mut() {
                        if modal.request_id == request_id {
                            modal.loading = false;
                            modal.error = None;
                            modal.printers = printers;
                            if let Some(matched) = modal
                                .printers
                                .iter()
                                .find(|p| p.name.eq_ignore_ascii_case(modal.options.printer_name.trim()))
                                .or_else(|| modal.printers.iter().find(|p| p.is_default))
                                .or_else(|| modal.printers.first())
                            {
                                modal.options.printer_name = matched.name.clone();
                            }
                            modal.image_bytes = Some(image_bytes);
                            modal.image_dims = Some(image_dims);
                            modal.preview_source = Some(std::sync::Arc::new(preview));
                            modal.preview_key = None;
                            modal.preview_tex = None;
                        }
                    }
                }
                GuiEvent::PrintImageFailed {
                    request_id,
                    printers,
                    error,
                } => {
                    if let Some(modal) = self.image_print_modal.as_mut() {
                        if modal.request_id == request_id {
                            modal.loading = false;
                            modal.printing = false;
                            modal.exporting = false;
                            modal.printers = printers;
                            modal.error = Some(error);
                        }
                    }
                }
                GuiEvent::ImagePrintFinished { request_id, result } => {
                    if self
                        .image_print_modal
                        .as_ref()
                        .is_some_and(|m| m.request_id == request_id)
                    {
                        match result {
                            Ok(printer) => {
                                self.image_print_modal = None;
                                self.show_toast(format!("Đã gửi lệnh in tới {printer}"));
                            }
                            Err(err) => {
                                if let Some(modal) = self.image_print_modal.as_mut() {
                                    modal.printing = false;
                                    modal.error = Some(err.clone());
                                }
                                self.show_toast(format!("Lỗi in ảnh: {err}"));
                            }
                        }
                    } else {
                        match result {
                            Ok(printer) => {
                                self.show_toast(format!("Đã gửi lệnh in tới {printer}"))
                            }
                            Err(err) => self.show_toast(format!("Lỗi in ảnh: {err}")),
                        }
                    }
                }
                GuiEvent::PrintPageExported { request_id, result } => {
                    if let Some(modal) = self.image_print_modal.as_mut() {
                        if modal.request_id == request_id {
                            modal.exporting = false;
                            match result {
                                Ok((fname, path)) => {
                                    self.show_toast_with_reveal(
                                        format!("Đã lưu trang in \"{fname}\" tại {path}"),
                                        path,
                                    );
                                }
                                Err(err) => {
                                    modal.error = Some(err.clone());
                                    self.show_toast(format!("Lỗi lưu trang in: {err}"));
                                }
                            }
                        }
                    }
                }
                GuiEvent::PhotoEditorSourceReady {
                    request_id,
                    image,
                } => {
                    let current = self
                        .photo_editor_loading
                        .as_ref()
                        .filter(|loading| loading.request_id == request_id)
                        .map(|loading| loading.title.clone());
                    if let Some(title) = current {
                        self.photo_editor_loading = None;
                        modals::open_photo_editor_state(ctx, image, title);
                    }
                }
                GuiEvent::PhotoEditorSourceFailed { request_id, error } => {
                    let current = self
                        .photo_editor_loading
                        .as_ref()
                        .is_some_and(|loading| loading.request_id == request_id);
                    if current {
                        self.photo_editor_loading = None;
                        self.show_toast(error);
                    }
                }
                GuiEvent::DocPreviewReady {
                    msg_id,
                    text,
                    thumb,
                    total_pages,
                    failed_pages,
                    pages: ready_pages,
                } => {
                    self.doc_preview_loading.remove(&msg_id);
                    self.doc_preview_errors.remove(&msg_id);
                    let is_initial = ready_pages.is_empty() && failed_pages.is_empty();
                    if total_pages > 0 || !ready_pages.is_empty() || !failed_pages.is_empty() {
                        let mut pages = if is_initial && total_pages > 0 {
                            DocPreviewPages {
                                total: total_pages,
                                pages: Vec::new(),
                                failed_pages: Vec::new(),
                            }
                        } else {
                            self.doc_preview_blobs.remove(&msg_id).unwrap_or(DocPreviewPages {
                                total: total_pages,
                                pages: Vec::new(),
                                failed_pages: Vec::new(),
                            })
                        };
                        pages.total = pages.total.max(total_pages);
                        if pages.pages.len() < pages.total {
                            pages.pages.resize_with(pages.total, || None);
                        }
                        for failed in failed_pages {
                            if !pages.failed_pages.contains(&failed) {
                                pages.failed_pages.push(failed);
                            }
                        }
                        pages.failed_pages.sort_unstable();
                        for (index, image, png) in ready_pages {
                            if index >= pages.pages.len() {
                                pages.pages.resize_with(index + 1, || None);
                                pages.total = pages.total.max(index + 1);
                            }
                            if let Some(slot) = pages.pages.get_mut(index) {
                                *slot = Some(DocPreviewPageImage { image, png });
                            }
                            if let Some(pos) = pages
                                .failed_pages
                                .iter()
                                .position(|failed| *failed as usize == index)
                            {
                                pages.failed_pages.remove(pos);
                            }
                        }
                        let bytes = pages.heap_bytes();
                        self.doc_preview_blobs.insert(msg_id.clone(), pages, bytes);
                    }
                    if let Some(img) = thumb {
                        let thumb_bytes = img.size[0].saturating_mul(img.size[1]).saturating_mul(4);
                        let handle = ctx.load_texture(
                            format!("docthumb_{msg_id}"),
                            img,
                            TextureOptions::LINEAR,
                        );
                        self.doc_preview_thumbs.insert(
                            msg_id.clone(),
                            (handle, total_pages.max(1)),
                            thumb_bytes,
                        );
                    }
                    if is_initial || !text.is_empty() {
                        self.doc_previews.insert(msg_id.clone(), &text);
                    }
                    if self.pending_gallery_doc_preview.as_deref() == Some(msg_id.as_str()) {
                        self.pending_gallery_doc_preview = None;
                        let viewer_text = if text.is_empty() {
                            self.doc_previews.get_text(&msg_id).unwrap_or_default()
                        } else {
                            text.clone()
                        };
                        let mut file_name = String::from("Tài liệu");
                        let mut source_url: Option<String> = self
                            .doc_viewer_source_url
                            .as_ref()
                            .filter(|(id, _)| id == &msg_id)
                            .map(|(_, url)| url.clone())
                            .filter(|url| !url.is_empty());
                        for thread in &self.threads {
                            if let Some(msg) = thread.messages.iter().find(|m| m.id == msg_id) {
                                let url = msg.link_url.clone().unwrap_or_default();
                                let resolved = crate::chat::resolve_attachment_file_name(
                                    msg.link_title.as_deref(),
                                    &msg.text,
                                    &url,
                                );
                                if !resolved.trim().is_empty() {
                                    file_name = resolved;
                                }
                                if source_url.is_none() {
                                    source_url = messages::attachment_download_target(msg)
                                        .map(str::to_string)
                                        .filter(|u| !u.is_empty());
                                }
                                break;
                            }
                        }
                        if let Some(url) = source_url {
                            self.doc_viewer_source_url = Some((msg_id.clone(), url));
                        }
                        self.doc_viewer = Some((msg_id, file_name, viewer_text));
                    }
                }
                GuiEvent::DocPreviewFailed { msg_id, err } => {
                    self.doc_preview_loading.remove(&msg_id);
                    let was_pending =
                        self.pending_gallery_doc_preview.as_deref() == Some(msg_id.as_str());
                    if was_pending {
                        self.pending_gallery_doc_preview = None;
                    }
                    self.doc_preview_errors.insert(msg_id, err.clone());
                    if was_pending {
                        self.show_toast(format!("Không xem trước được tài liệu: {err}"));
                    }
                }
                GuiEvent::ClipboardImageReady {
                    path,
                    width,
                    height,
                } => match path {
                    Some(path) => {
                        self.queue_attachments_with_dims(
                            ctx,
                            vec![attachments::PreparedAttachment {
                                path,
                                preview: None,
                            }],
                            0,
                            Some((width, height)),
                        );
                        self.status_msg =
                            format!("Đã dán ảnh từ clipboard ({width}×{height} px)");
                    }
                    None => {
                        self.show_toast(
                            "Không tìm thấy hình ảnh hoặc tệp nào trong Clipboard".to_string(),
                        );
                    }
                },
                GuiEvent::ImageCopiedToClipboard { request_id, result } => {
                    if let Some(viewer) = self.image_viewer.as_mut() {
                        if viewer.copy_pending_request == Some(request_id) {
                            viewer.copy_pending_request = None;
                        }
                    }
                    match result {
                        Ok(()) => self.show_toast("Đã sao chép"),
                        Err(CopyImageError::TooLarge) => self.show_toast(
                            "Ảnh vượt quá giới hạn để copy. Vui lòng lưu ảnh và gửi trực tiếp.",
                        ),
                        Err(CopyImageError::Unavailable) => {
                            self.show_toast("Không thể sao chép ảnh vào bộ nhớ tạm")
                        }
                    }
                }
                GuiEvent::ThreadMediaPageLoaded {
                    request_seq,
                    thread_id,
                    category,
                    page,
                } => {
                    workspace::apply_thread_media_page(
                        ctx,
                        request_seq,
                        &thread_id,
                        category,
                        page,
                    );
                }
                GuiEvent::GroupSummaryReady { message } => {
                    self.show_toast(message);
                }
                GuiEvent::ThreadScriptsLoaded {
                    thread_id,
                    scripts,
                    logs,
                } => {
                    self.script_loading_threads.remove(&thread_id);
                    self.script_list_cache.insert(thread_id.clone(), scripts);
                    self.script_logs_cache.insert(thread_id, logs);
                }
                GuiEvent::ThreadScriptSaved {
                    thread_id,
                    close_editor,
                    ok,
                    toast,
                    logs,
                } => {
                    self.script_loading_threads.remove(&thread_id);
                    self.script_list_cache.remove(&thread_id);
                    if let Some(updated_logs) = logs {
                        self.script_logs_cache.insert(thread_id, updated_logs);
                    }
                    if ok && close_editor {
                        self.script_tab = 0;
                        self.script_editing_id = None;
                    }
                    if let Some(msg) = toast {
                        self.show_toast(msg);
                    }
                }
                GuiEvent::ThreadScriptRunResult {
                    thread_id,
                    output,
                    outbox,
                    toasts,
                    is_group,
                    logs,
                } => {
                    for o in &outbox {
                        if let Some(wtx) = WORKER_TX.get() {
                            let _ = wtx.send(WorkerCmd::SendMessage {
                                client_message_id: String::new(),
                                to_id: o.thread_id.clone(),
                                text: o.text.clone(),
                                is_group,
                            });
                        }
                    }
                    for t in toasts {
                        self.show_toast(t);
                    }
                    self.script_output = output;
                    self.script_logs_cache.insert(thread_id, logs);
                }
                GuiEvent::SystemWakeDetected { .. } => {
                    if self.app_lock_config.lock_on_sleep {
                        self.try_trigger_lock(ctx);
                    }
                }
                GuiEvent::DaemonReconnected => {
                    // Replies to fetches sent on the lost connection can never
                    // arrive; releasing the keys lets the next frame retry.
                    self.loading_stickers.clear();
                }
                GuiEvent::LockWatchdogTick => {
                    let now_ui = ctx.input(|i| i.time);
                    if !self.app_locked
                        && self.app_lock_config.enabled
                        && crate::app_lock::is_idle_expired(
                            self.app_lock_ui.last_activity_ui_time,
                            now_ui,
                            self.app_lock_config.idle_timeout_secs,
                            is_live_active_call(self.active_call.as_ref()),
                        )
                    {
                        self.try_trigger_lock(ctx);
                    }
                }
                GuiEvent::ForgotLockSignedOut => {
                    self.reset_session_ui_after_logout();
                    self.pending_add_account_uin = None;
                    self.reset_qr_loading("Đang xin mã QR mới…");
                    self.login_in_progress = false;
                    self.account_menu_accounts.clear();
                    self.has_saved_credentials_cached = false;
                    self.active_call = None;
                    self.app_lock_config = crate::app_lock::AppLockConfig::default();
                    self.set_app_locked(false);
                    let now_ui = ctx.input(|i| i.time);
                    self.app_lock_ui = AppLockUiState {
                        last_activity_ui_time: now_ui,
                        last_frame_ui_time: now_ui,
                        ..Default::default()
                    };
                    worker::set_idle_lock_timeout_secs(0);
                    if let Some(tx) = WORKER_TX.get() {
                        let _ = tx.send(WorkerCmd::RequestQr);
                    }
                }
            }
        }
    }
}

/// Hiện file trong trình quản lý file của OS (Finder/Explorer/xdg-open cha).
/// Fire-and-forget: lỗi mở bị bỏ qua, không bao giờ panic UI (#102).
fn reveal_in_file_manager(path: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").args(["-R", path]).spawn();
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        if let Some(raw_select) = crate::storage_manager::windows_explorer_select_arg(path) {
            let _ = std::process::Command::new("explorer")
                .raw_arg(raw_select)
                .spawn();
        } else if let Some(parent) = std::path::Path::new(path).parent() {
            crate::storage_manager::open_in_file_manager(parent);
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        // Reveal the file via `org.freedesktop.FileManager1`, falling back to the folder, on its own thread (`gdbus` is waited on).
        let path = path.to_string();
        let _ = std::thread::Builder::new()
            .name("reveal-file".into())
            .spawn(move || {
                let uri = file_uri(&path);
                let shown = std::process::Command::new("gdbus")
                    .args([
                        "call",
                        "--session",
                        "--dest",
                        "org.freedesktop.FileManager1",
                        "--object-path",
                        "/org/freedesktop/FileManager1",
                        "--method",
                        "org.freedesktop.FileManager1.ShowItems",
                        &format!("['{uri}']"),
                        "",
                    ])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if !shown {
                    let parent = std::path::Path::new(&path)
                        .parent()
                        .map(|p| p.as_os_str().to_owned())
                        .unwrap_or_else(|| ".".into());
                    let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
                }
            });
    }
}

/// `file://` URI for an absolute path, percent-encoding everything outside the RFC 3986
/// unreserved set (and `'`, which would break the GVariant string literal).
#[cfg_attr(any(target_os = "windows", target_os = "macos"), allow(dead_code))]
fn file_uri(path: &str) -> String {
    let mut out = String::from("file://");
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// Lightweight Background Session Worker (2-thread Tokio pool, off-UI disk I/O)

// Main eframe::App Implementation

impl eframe::App for ZaloGuiApp {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        let scroll_scale = self.settings.normalized_scroll_speed();
        if (scroll_scale - 1.0).abs() > f32::EPSILON {
            for event in &mut raw_input.events {
                if let egui::Event::MouseWheel { delta, .. } = event {
                    *delta *= scroll_scale;
                }
            }
        }
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // Keep a `--hidden` launch invisible: eframe maps the window after the first frame, so re-send the hide for a few frames.
        if self.hidden_start_frames > 0 {
            self.hidden_start_frames -= 1;
            enter_background_mode(ctx);
        }
        let in_background = in_background_mode();
        if self.window_geometry_restore_pending {
            self.window_geometry_restore_pending = false;
            self.apply_restored_window_geometry(ctx);
        } else if self.window_was_in_background && !in_background {
            self.apply_restored_window_geometry(ctx);
        }
        self.window_was_in_background = in_background;
        // Open maximized: X11 drops the request for an unmapped window, so send it from the first frame.
        if self.maximize_on_start {
            self.maximize_on_start = false;
            #[cfg(not(windows))]
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
                ctx.request_repaint();
            }
        }
        self.update_frame(ctx, frame);
        // Background mode paints nothing: don't clone emoji galleys into a frame nobody sees.
        if !ctx.will_discard()
            && !self.is_parked_in_windows_tray()
            && !in_background_mode()
        {
            self.color_emoji.paint(ctx);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.flush_pending_draft_and_wait();
        crate::os_theme::shutdown();
        // Stop the notifier too: it owns a D-Bus connection and a thread.
        crate::os_notify::shutdown();
        self.reset_backup_ui();
        if !self.allow_quit {
            use std::io::Write;
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("crash.log")
            {
                let _ = writeln!(
                    f,
                    "[{ts}] UNEXPECTED_EXIT: eframe on_exit called while allow_quit=false"
                );
            }
        }
        #[cfg(windows)]
        drop(self.windows_tray.take());
        self.apply_pending_window_geometry();
        #[cfg(not(windows))]
        self.settings.save();
        std::process::exit(0);
    }
}

impl ZaloGuiApp {
    /// Optimistic Pending bubble for a queued text send; the worker's ack merges it by client id.
    fn queue_pending_bubble(&mut self, thread_id: &str, text: &str) {
        if text.trim().is_empty() {
            return;
        }
        if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            t.messages.push(ChatMessage {
                id: format!("out_pending_{}", crate::chat::next_client_message_id()),
                sender: "Tôi".into(),
                text: text.to_string(),
                time: crate::ui::clock(),
                is_outgoing: true,
                ts: crate::login::unix_now() * 1000,
                delivery: crate::message_model::DeliveryState::Pending,
                ..Default::default()
            });
        }
    }

    /// Optimistic Pending bubble for a queued quote send, carrying the quoted
    /// reference the same way a sent quote bubble does, so a failed quote
    /// retries as a quote instead of falling back to plain text. When the
    /// quoted source is not loaded in the thread at retry time, the retry
    /// falls back to a plain text send that still claims its row by cli id,
    /// losing only the quote linkage.
    fn queue_pending_quote_bubble(
        &mut self,
        thread_id: &str,
        text: &str,
        quoted: &ChatMessage,
        client_id: u64,
    ) {
        if text.trim().is_empty() {
            return;
        }
        let reply_to_thumb = quoted
            .link_thumb
            .clone()
            .filter(|u| !u.is_empty())
            .or_else(|| {
                quoted
                    .link_url
                    .clone()
                    .filter(|u| crate::chat::is_zalo_photo_cdn_url(u))
            });
        let reply_to_text = {
            let preview = crate::chat::quote_preview_text(quoted);
            if preview.trim().is_empty() {
                Some(quoted.text.clone())
            } else {
                Some(preview)
            }
        };
        let (ts, time) = Self::local_bubble_time();
        if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            t.messages.push(ChatMessage {
                id: format!("out_{client_id}"),
                client_message_id: client_id.to_string(),
                sender: "Tôi".into(),
                text: text.to_string(),
                time,
                is_outgoing: true,
                ts,
                delivery: crate::message_model::DeliveryState::Pending,
                reply_to_id: Some(quoted.id.clone()),
                reply_to_sender: Some(quoted.sender.clone()),
                reply_to_text,
                reply_to_thumb,
                ..Default::default()
            });
        }
    }

    /// Adopt the worker's client id on the optimistic bubble so the ack merges into it.
    fn adopt_pending_bubble(&mut self, thread_id: &str, text: &str, client_message_id: &str) {
        if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
            if let Some(m) = t.messages.iter_mut().rev().find(|m| {
                m.is_outgoing
                    && m.delivery == crate::message_model::DeliveryState::Pending
                    && m.text == text
                    && m.client_message_id.is_empty()
            }) {
                m.client_message_id = client_message_id.to_string();
                m.id = format!("out_{client_message_id}");
            }
        }
    }

    /// Mark the optimistic bubble for `text` as Failed; returns true when one was found.
    ///
    /// A numeric stored cli id is adopted onto the bubble (`out_<cli>`), so a
    /// later retry reuses the stored row instead of claiming by text, which a
    /// quote row (stored under its retry key) would miss.
    fn mark_pending_bubble_failed(
        &mut self,
        thread_id: &str,
        text: &str,
        client_message_id: Option<&str>,
    ) -> bool {
        let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
            return false;
        };
        let Some(m) = t.messages.iter_mut().rev().find(|m| {
            m.is_outgoing
                && m.delivery == crate::message_model::DeliveryState::Pending
                && m.text == text
        }) else {
            return false;
        };
        m.delivery = crate::message_model::DeliveryState::Failed;
        if m.client_message_id.is_empty() {
            if let Some(cli) = client_message_id
                .filter(|cli| !cli.is_empty() && cli.bytes().all(|b| b.is_ascii_digit()))
            {
                m.client_message_id = cli.to_string();
                m.id = format!("out_{cli}");
            }
        }
        true
    }

    /// Push the Failed bubble of a recovered outbox row whose optimistic bubble is gone.
    ///
    /// Returns true when the row is already visible (pushed here or appended by the
    /// thread-open history load under the same `out_<cli>` id), false when there is no
    /// client id or no such thread to attach it to. A stored quote/forward retry key
    /// surfaces stripped: quotes keep `reply_to_id` and forwards keep their source
    /// marker, mirroring the thread-open append in the worker, so either retry
    /// replays its original command type. An empty body never pushes a blank bubble.
    /// A still-pending edit row pushes nothing: its recall never completed, so
    /// resending the body plain would duplicate the original message.
    fn push_failed_bubble_if_absent(
        &mut self,
        thread_id: &str,
        text: &str,
        client_message_id: Option<&str>,
    ) -> bool {
        let Some(cli) = client_message_id.filter(|cli| !cli.is_empty()) else {
            return false;
        };
        let Some(thread) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
            return false;
        };
        let bubble_id = format!("out_{cli}");
        if thread
            .messages
            .iter()
            .any(|m| m.id == bubble_id || m.client_message_id == cli)
        {
            return true;
        }
        let (body, reply_to_id, history_source) = match worker::parse_outbox_retry_key(text) {
            Some(worker::OutboxRetryKey::Quote { quoted_id, body, .. }) => {
                (body, Some(quoted_id), None)
            }
            Some(worker::OutboxRetryKey::Forward {
                source_id,
                source_ts,
                body,
            }) => (
                body,
                None,
                Some(worker::forward_source_marker(&source_id, source_ts)),
            ),
            Some(worker::OutboxRetryKey::EditPending { .. }) => return false,
            Some(worker::OutboxRetryKey::EditRecalled { body, .. }) => (body, None, None),
            None => (text.to_string(), None, None),
        };
        if body.trim().is_empty() {
            return false;
        }
        thread.messages.push(ChatMessage {
            id: bubble_id,
            client_message_id: cli.to_string(),
            sender: "Tôi".into(),
            text: body,
            time: crate::ui::clock(),
            is_outgoing: true,
            ts: crate::login::unix_now() * 1000,
            reply_to_id,
            history_source,
            delivery: crate::message_model::DeliveryState::Failed,
            ..Default::default()
        });
        true
    }

    fn update_frame(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.first_frame_traced {
            self.first_frame_traced = true;
            crate::chat::startup_trace::mark(crate::chat::startup_trace::Phase::FirstFrame);
        }
        self.track_window_geometry(ctx);
        #[cfg(windows)]
        self.update_windows_close(ctx);
        if !self.is_parked_in_windows_tray() {
            self.ensure_windows_frameless_subclass(ctx);
        }
        self.memory_compact_ticks = self.memory_compact_ticks.wrapping_add(1);
        if self.memory_compact_ticks == 16 || self.memory_compact_ticks % 128 == 0 {
            self.compact_session_memory();
            if crate::gui::in_background_mode() {
                self.trim_for_background();
            } else if self.is_parked_in_windows_tray() {
                self.shrink_idle_textures(4 * 1024 * 1024);
                crate::mem_compact::trim_process_memory(true);
            } else if !ctx.input(|i| i.focused) {
                self.shrink_idle_textures(8 * 1024 * 1024);
            }
        }

        let shell_action = ctx.input(shell_shortcut_action);
        #[cfg(not(windows))]
        {
            let quit_now = matches!(shell_action, Some(ShortcutAction::Quit))
                || self.take_tray_quit_request();
            if quit_now {
                self.allow_quit = true;
            }
            let close_requested = ctx.input(|i| i.viewport().close_requested());
            if close_requested && !self.allow_quit && self.hides_to_tray() {
                self.flush_pending_draft();
                self.try_trigger_lock(ctx);
                // Hand the background work to the daemon and end this process. If it cannot start,
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                #[cfg(target_os = "macos")]
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                self.apply_pending_window_geometry();
                self.settings.save();
                #[cfg(not(target_os = "macos"))]
                {
                    enter_background_mode(ctx);
                    // The window is gone from the screen: give its memory back.
                    self.compact_session_memory();
                    self.trim_for_background();
                }
            } else if quit_now || close_requested {
                self.allow_quit = true;
                self.flush_pending_draft();
                if let Some(tx) = WORKER_TX.get() {
                    let _ = tx.send(WorkerCmd::EndCall);
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        #[cfg(target_os = "linux")]
        {
            if tray::take_dnd_toggle_request() {
                let now = crate::login::unix_now();
                if self.settings.normalize_dnd_at(now) {
                    self.settings.save();
                    self.sync_daemon_prefs();
                }
                self.toggle_dnd_from_tray();
            }
            if let Some(tray) = self.tray.as_mut() {
                tray.set_state(
                    self.unread_counts.values().sum(),
                    in_background_mode(),
                    self.settings
                        .dnd_active_at(crate::login::unix_now()),
                );
            }
        }
        if !self.app_locked
            && self.app_lock_config.enabled
            && matches!(shell_action, Some(ShortcutAction::LockApp))
        {
            self.try_trigger_lock(ctx);
        }
        if !self.app_locked && matches!(shell_action, Some(ShortcutAction::OpenPrivacySettings)) {
            self.settings_modal_open = true;
            self.settings_tab = SettingsTab::Privacy;
        }
        let os_reduced_motion_active =
            !self.settings.animations_user_override && os_reduced_motion() == Some(true);
        if os_reduced_motion_active != self.os_reduced_motion_active {
            self.os_reduced_motion_active = os_reduced_motion_active;
            self.theme_dirty = true;
        }
        if self.settings.theme_mode == "system" {
            let os_dark = resolve_dark_mode("system", ctx);
            if os_dark != self.dark_mode {
                self.dark_mode = os_dark;
                self.theme_dirty = true;
            }
        }
        let expected_egui_theme = if self.dark_mode {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        };
        if ctx.theme() != expected_egui_theme
            || ctx.style().visuals.dark_mode != self.dark_mode
        {
            self.theme_dirty = true;
        }
        if self.theme_dirty {
            self.refresh_cached_palette();
            self.cached_palette.apply_to_ctx_with_anim(
                ctx,
                self.animations_enabled(),
                self.settings.normalized_animation_speed(),
            );
            self.theme_dirty = false;
        }

        let (now_ui, has_user_input) = ctx.input(|i| {
            let active = !i.events.is_empty()
                || i.pointer.any_pressed()
                || i.pointer.any_released()
                || i.pointer.delta() != Vec2::ZERO;
            (i.time, active)
        });
        record_activity_if_input(
            &mut self.app_lock_ui.last_activity_ui_time,
            now_ui,
            has_user_input,
        );

        self.check_events(ctx);
        self.tick_call_watchdog(ctx);
        self.tick_draft_autosave(ctx);
        self.open_pending_thread(ctx);
        let parked = self.is_parked_in_windows_tray();
        #[cfg(windows)]
        if let Some(tray) = self.windows_tray.as_mut() {
            tray.set_unread(self.unread_counts.values().sum());
        }
        // Hidden: keep uploads queued (textures would be evicted by `trim_for_background`).
        if !parked && !in_background_mode() {
            self.drain_pending_texture_uploads(ctx);
        }

        let now_wall = crate::login::unix_now();
        let wall_delta = now_wall.saturating_sub(self.app_lock_ui.last_frame_wall_unix);
        let ui_delta = (now_ui - self.app_lock_ui.last_frame_ui_time).max(0.0);
        self.app_lock_ui.last_frame_wall_unix = now_wall;
        self.app_lock_ui.last_frame_ui_time = now_ui;

        if !self.app_locked && self.app_lock_config.enabled {
            ctx.request_repaint_after(Duration::from_secs(5));
            let sleep_jumped = self.app_lock_config.lock_on_sleep
                && wall_delta >= crate::app_lock::SLEEP_JUMP_THRESHOLD_SECS
                && (wall_delta as f64 - ui_delta) >= 30.0;
            let idle_expired = crate::app_lock::is_idle_expired(
                self.app_lock_ui.last_activity_ui_time,
                now_ui,
                self.app_lock_config.idle_timeout_secs,
                is_live_active_call(self.active_call.as_ref()),
            );
            if sleep_jumped || idle_expired {
                self.try_trigger_lock(ctx);
            }
        }

        #[cfg(windows)]
        if parked || self.allow_quit {
            self.sync_daemon_prefs();
            return;
        }

        let scr_check = ctx.screen_rect();
        if scr_check.width() < 64.0 || scr_check.height() < 64.0 {
            if self.incoming_popup.is_some() && self.settings.enable_notifications {
                let pal = self.cached_palette.clone();
                self.render_toast_overlay(ctx, &pal);
            }
            self.sync_daemon_prefs();
            return;
        }

        self.ime_just_committed = false;
        ctx.input_mut(|i| {
            let mut ime_commit_in_frame = false;
            let mut ime_space_commit = false;

            #[cfg(target_os = "macos")]
            let space_is_down = {
                #[link(name = "CoreGraphics", kind = "framework")]
                extern "C" {
                    fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
                }
                // state_id = 0 (kCGEventSourceStateCombinedSessionState), key = 49 (kVK_Space)
                unsafe { CGEventSourceKeyState(0, 49) }
            };
            #[cfg(not(target_os = "macos"))]
            let space_is_down = false;

            let space_in_events = i.events.iter().any(|e| match e {
                egui::Event::Key {
                    key: Key::Space,
                    pressed: true,
                    ..
                } => true,
                egui::Event::Text(s) if s == " " => true,
                _ => false,
            }) || i.key_down(Key::Space);

            // Auto-append a trailing space only for a Space-triggered macOS Telex IME commit (#71).
            let enter_pressed = i.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::Key {
                        key: Key::Enter,
                        pressed: true,
                        ..
                    }
                )
            });
            let non_space_trigger = i.events.iter().any(|e| match e {
                egui::Event::Text(s) => s != " ",
                egui::Event::Key {
                    key, pressed: true, ..
                } => !matches!(key, Key::Space | Key::Backspace),
                _ => false,
            });
            let mouse_clicked =
                i.pointer.any_pressed() || i.pointer.any_released() || i.pointer.any_click();
            let space_pressed = space_is_down || space_in_events;
            let mut was_composing = self.ime_active;

            for event in &mut i.events {
                match event {
                    egui::Event::Ime(egui::ImeEvent::Enabled) => {
                        self.ime_active = true;
                        was_composing = true;
                    }
                    egui::Event::Ime(egui::ImeEvent::Preedit(text)) => {
                        self.ime_active = !text.is_empty();
                        self.ime_is_cjk = text.chars().any(crate::gui::theme::is_cjk);
                        if !text.is_empty() {
                            was_composing = true;
                        }
                    }
                    egui::Event::Ime(egui::ImeEvent::Commit(ref mut text)) => {
                        let commit_is_cjk = text.chars().any(crate::gui::theme::is_cjk);
                        self.ime_is_cjk = commit_is_cjk;
                        let inferred_macos_space_commit = cfg!(target_os = "macos")
                            && was_composing
                            && !enter_pressed
                            && !non_space_trigger
                            && !mouse_clicked;
                        if (space_pressed || inferred_macos_space_commit)
                            && !text.is_empty()
                            && !commit_is_cjk
                        {
                            if !text.ends_with(' ') {
                                text.push(' ');
                            }
                            ime_space_commit = true;
                        }
                        self.ime_active = false;
                        self.ime_just_committed = true;
                        ime_commit_in_frame = true;
                    }
                    egui::Event::Ime(egui::ImeEvent::Disabled) => {
                        self.ime_active = false;
                        self.ime_is_cjk = false;
                    }
                    _ => {}
                }
            }

            if ime_space_commit {
                // Prevent duplicate space insertion if winit also forwarded a Space event in the same frame.
                i.events.retain(|e| {
                    !matches!(e, egui::Event::Text(s) if s == " ")
                        && !matches!(
                            e,
                            egui::Event::Key {
                                key: Key::Space,
                                pressed: true,
                                ..
                            }
                        )
                });
            }

            if self.ime_is_cjk && (self.ime_active || ime_commit_in_frame) {
                // Suppress Enter during CJK IME composition so accepting a candidate does not send (#71).
                i.events.retain(|e| {
                    !matches!(
                        e,
                        egui::Event::Key {
                            key: Key::Enter,
                            ..
                        }
                    )
                });
            }
        });

        // No timer repaint: the worker owns the poll timer and every GuiTx send wakes the UI.

        let pal = self.palette();

        self.handle_frameless_resize(ctx);
        self.render_custom_title_bar(ctx, &pal);
        if !self.app_locked && self.dev_mode && self.dev_panel_open {
            egui::TopBottomPanel::bottom("dev_inspector")
                .resizable(true)
                .default_height(250.0)
                .show(ctx, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong("Trình kiểm tra Dev & Giao thức");
                        ui.separator();
                        ui.selectable_value(
                            &mut self.dev_tab,
                            DevTab::Logs,
                            "Lưu lượng mạng (Logs)",
                        );
                        ui.selectable_value(
                            &mut self.dev_tab,
                            DevTab::Scanner,
                            "Quét lỗi hệ thống (Scanner)",
                        );
                        ui.selectable_value(
                            &mut self.dev_tab,
                            DevTab::CryptoState,
                            "Trạng thái Crypto & Keys",
                        );
                        ui.separator();
                        if ui.button("Làm mới quét").clicked() {
                            self.scanner_findings = logger::scan_logs();
                        }
                        if ui.button("Xóa log").clicked() {
                            logger::clear_entries();
                            self.selected_log = None;
                            self.scanner_findings.clear();
                        }
                    });
                    ui.separator();

                    match self.dev_tab {
                        DevTab::Logs => self.render_dev_logs(ui),
                        DevTab::Scanner => self.render_dev_scanner(ui),
                        DevTab::CryptoState => self.render_dev_crypto(ui),
                    }
                });
        }

        if self.app_locked {
            self.render_lock_screen(ctx, &pal);
            if self.incoming_popup.is_some() && self.settings.enable_notifications {
                self.render_toast_overlay(ctx, &pal);
            }
        } else if !self.is_logged_in {
            egui::CentralPanel::default()
                .frame(egui::Frame::none().fill(pal.bg_chat_canvas))
                .show(ctx, |ui| {
                    self.render_login_screen(ui, &pal);
                });
            #[cfg(windows)]
            self.render_toast_overlay(ctx, &pal);
        } else {
            self.mark_active_thread_read_if_focused(ctx);
            self.render_app_lock_setup_modal(ctx, &pal);
            self.render_chat_workspace(ctx, &pal);
            self.render_downloads_panel(ctx, &pal);
        }

        // Auto-notification modal for new GitHub Releases (works on both Login & Chat screens)
        if !self.app_locked {
            self.render_update_notification_modal(ctx, &pal);
        }

        if !self.is_window_maximized(ctx) {
            let screen = ctx.screen_rect();
            ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                Id::new("window_border_overlay"),
            ))
            .rect_stroke(
                screen.shrink(0.5),
                Rounding::ZERO,
                Stroke::new(1.0_f32, pal.border),
            );
        }
        let touched = drain_frame_touched_textures();
        for k in &touched {
            self.texture_lru.touch(k);
        }
        self.last_frame_textures = touched;
        self.sync_daemon_prefs();
    }
}


impl ZaloGuiApp {
    fn resize_cursor_for(dir: egui::ResizeDirection) -> CursorIcon {
        match dir {
            egui::ResizeDirection::NorthWest | egui::ResizeDirection::SouthEast => {
                CursorIcon::ResizeNwSe
            }
            egui::ResizeDirection::NorthEast | egui::ResizeDirection::SouthWest => {
                CursorIcon::ResizeNeSw
            }
            egui::ResizeDirection::West | egui::ResizeDirection::East => {
                CursorIcon::ResizeHorizontal
            }
            egui::ResizeDirection::North | egui::ResizeDirection::South => {
                CursorIcon::ResizeVertical
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn resolve_windows_hwnd(&mut self) -> usize {
        if !win32_frameless::is_valid_window(self.win_hwnd) {
            self.win_hwnd = win32_frameless::find_window_hwnd();
        }
        self.win_hwnd
    }

    fn ensure_windows_frameless_subclass(&mut self, ctx: &egui::Context) {
        #[cfg(target_os = "windows")]
        {
            let hwnd = self.resolve_windows_hwnd();
            if hwnd != 0 {
                let (newly_subclassed, style_changed) =
                    win32_frameless::install_frameless_subclass(hwnd);
                if newly_subclassed || style_changed {
                    ctx.request_repaint();
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        let _ = ctx;
    }

    /// Fold a debounced geometry change into the settings without a disk write.
    ///
    /// A caller that saves right after (the quit paths) uses this as its
    /// save-on-close backstop.
    fn apply_pending_window_geometry(&mut self) {
        if let Some(pending) = self.window_geometry_pending.take() {
            self.settings.window_geometry = Some(pending);
        }
        self.window_geometry_changed_at = None;
    }

    /// Capture the outer rect into the pending geometry and persist it once
    /// the resize/move burst settles.
    ///
    /// Runs before the close/tray handling can park or hide the window, whose
    /// rect stops being user geometry from then on. Capture is skipped while
    /// hidden, parked, minimized or settling after a restore. A maximized rect
    /// is the work area, not restore bounds, so the last non-maximized rect is
    /// kept for a later un-maximize. The save goes through
    /// `AppSettings::save`, the existing settings store, so a burst costs one
    /// write instead of one per event.
    fn track_window_geometry(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        let capture = !in_background_mode()
            && !self.is_parked_in_windows_tray()
            && self.hidden_start_frames == 0
            && now >= self.window_geometry_settle_until;
        if capture {
            let captured = ctx.input(|i| {
                let viewport = i.viewport();
                let minimized = viewport.minimized.unwrap_or(false);
                viewport.outer_rect.filter(|_| !minimized)
            });
            if let Some(outer) =
                captured.filter(|rect| rect.width() >= 64.0 && rect.height() >= 64.0)
            {
                let maximized = self.is_window_maximized(ctx);
                let mut geom = crate::background::WindowGeometry {
                    x: outer.min.x,
                    y: outer.min.y,
                    width: outer.width(),
                    height: outer.height(),
                    maximized,
                };
                if maximized {
                    let previous = self
                        .window_geometry_pending
                        .filter(|geom| !geom.maximized && geom.is_sane())
                        .or_else(|| self.settings.window_geometry.filter(|geom| geom.is_sane()));
                    if let Some(previous) = previous {
                        geom.x = previous.x;
                        geom.y = previous.y;
                        geom.width = previous.width;
                        geom.height = previous.height;
                    }
                }
                let geom = geom.rounded();
                let current = self
                    .window_geometry_pending
                    .or(self.settings.window_geometry);
                if current.map(crate::background::WindowGeometry::rounded) != Some(geom) {
                    self.window_geometry_pending = Some(geom);
                    self.window_geometry_changed_at = Some(now);
                }
            }
        }
        if let (Some(pending), Some(changed_at)) = (
            self.window_geometry_pending,
            self.window_geometry_changed_at,
        ) {
            let elapsed = (now - changed_at).max(0.0);
            if elapsed >= WINDOW_GEOMETRY_SAVE_DEBOUNCE {
                self.settings.window_geometry = Some(pending);
                self.window_geometry_pending = None;
                self.window_geometry_changed_at = None;
                self.settings.save();
            } else {
                ctx.request_repaint_after(Duration::from_secs_f64(
                    WINDOW_GEOMETRY_SAVE_DEBOUNCE - elapsed,
                ));
            }
        }
    }

    /// Apply the persisted geometry, clamped to the target monitor work area.
    ///
    /// Also called when a background instance is shown again: that path
    /// resizes the window to the default restore size, which must not replace
    /// the saved bounds.
    ///
    /// Windows reuses the existing `win32_frameless` helpers
    /// (`get_monitor_work_area`, `set_window_rect`) in physical pixels, so
    /// secondary monitors and negative origins clamp correctly. Other
    /// platforms use egui viewport commands clamped to `monitor_size`, which
    /// carries no origin, so there the work area is assumed to start at
    /// `(0, 0)`.
    ///
    /// Wayland compositors may ignore restored position (best effort there;
    /// size and maximized still apply).
    fn apply_restored_window_geometry(&mut self, ctx: &egui::Context) {
        let Some(stored) = self.settings.window_geometry.filter(|geom| geom.is_sane()) else {
            return;
        };
        self.window_geometry_settle_until = ctx.input(|i| i.time) + WINDOW_GEOMETRY_RESTORE_SETTLE;
        #[cfg(target_os = "windows")]
        if self.apply_restored_window_geometry_win32(ctx, stored) {
            return;
        }
        let work = ctx.input(|i| i.viewport().monitor_size);
        let clamped = match work.filter(|size| size.x > 0.0 && size.y > 0.0) {
            Some(size) => {
                crate::background::clamp_window_geometry(stored, 0.0, 0.0, size.x, size.y)
            }
            None => stored.sanitized(),
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(
            crate::background::RESTORE_MIN_WINDOW_SIZE.into(),
        ));
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(Pos2::new(
            clamped.x, clamped.y,
        )));
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(
            clamped.width,
            clamped.height,
        )));
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(clamped.maximized));
        ctx.request_repaint();
    }

    /// Place the restored window through the existing Win32 helpers.
    ///
    /// Returns `false` when no window handle or work area is available yet, so
    /// the caller falls back to viewport commands.
    #[cfg(target_os = "windows")]
    fn apply_restored_window_geometry_win32(
        &mut self,
        ctx: &egui::Context,
        stored: crate::background::WindowGeometry,
    ) -> bool {
        let hwnd = self.resolve_windows_hwnd();
        if hwnd == 0 {
            return false;
        }
        let Some(work) = win32_frameless::get_monitor_work_area(hwnd) else {
            return false;
        };
        let ppp = ctx.pixels_per_point().max(1.0);
        let clamped = crate::background::clamp_window_geometry(
            stored,
            work.left as f32 / ppp,
            work.top as f32 / ppp,
            work.width() as f32 / ppp,
            work.height() as f32 / ppp,
        );
        let px = |value: f32| (value * ppp).round() as i32;
        let rect = WinRect {
            left: px(clamped.x),
            top: px(clamped.y),
            right: px(clamped.x + clamped.width),
            bottom: px(clamped.y + clamped.height),
        };
        if clamped.maximized {
            self.win_restore_rect = Some(rect);
            win32_frameless::set_window_rect(hwnd, work, true);
            self.win_maximized = true;
        } else {
            win32_frameless::set_window_rect(hwnd, rect, true);
            self.win_maximized = false;
        }
        ctx.request_repaint();
        true
    }

    fn is_window_maximized(&self, ctx: &egui::Context) -> bool {
        #[cfg(target_os = "windows")]
        if self.win_maximized {
            return true;
        }
        ctx.input(|i| i.viewport().maximized.unwrap_or(false))
    }

    fn toggle_maximize(&mut self, ctx: &egui::Context) {
        #[cfg(target_os = "windows")]
        {
            let hwnd = self.resolve_windows_hwnd();
            if hwnd != 0 {
                if !self.win_maximized {
                    self.win_restore_rect = win32_frameless::get_window_rect(hwnd);
                    if let Some(work) = win32_frameless::get_monitor_work_area(hwnd) {
                        win32_frameless::set_window_rect(hwnd, work, true);
                        self.win_maximized = true;
                        ctx.request_repaint();
                        return;
                    }
                } else {
                    let target = self.win_restore_rect.take().unwrap_or_else(|| {
                        let ppp = ctx.pixels_per_point().max(1.0);
                        let w = (1000.0 * ppp).round() as i32;
                        let h = (640.0 * ppp).round() as i32;
                        if let Some(work) = win32_frameless::get_monitor_work_area(hwnd) {
                            let left = work.left + (work.width() - w).max(0) / 2;
                            let top = work.top + (work.height() - h).max(0) / 2;
                            WinRect {
                                left,
                                top,
                                right: left + w,
                                bottom: top + h,
                            }
                        } else {
                            WinRect {
                                left: 80,
                                top: 80,
                                right: 80 + w,
                                bottom: 80 + h,
                            }
                        }
                    });
                    win32_frameless::set_window_rect(hwnd, target, true);
                    self.win_maximized = false;
                    ctx.request_repaint();
                    return;
                }
            }
        }
        let is_max = self.is_window_maximized(ctx);
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!is_max));
    }

    pub(super) fn expand_window_from_narrow(&mut self, ctx: &egui::Context) {
        self.sidebar_collapsed = false;
        #[cfg(target_os = "windows")]
        {
            let hwnd = self.resolve_windows_hwnd();
            if hwnd != 0 {
                if let Some(cur) = win32_frameless::get_window_rect(hwnd) {
                    let ppp = ctx.pixels_per_point().max(1.0);
                    let target_w = (1000.0 * ppp).round() as i32;
                    let target_h = cur.height().max((640.0 * ppp).round() as i32);
                    let mut next = WinRect {
                        left: cur.left,
                        top: cur.top,
                        right: cur.left + target_w.max(cur.width()),
                        bottom: cur.top + target_h,
                    };
                    if let Some(work) = win32_frameless::get_monitor_work_area(hwnd) {
                        if next.right > work.right {
                            let shift = next.right - work.right;
                            next.left = (next.left - shift).max(work.left);
                            next.right = (next.left + target_w.max(cur.width())).min(work.right);
                        }
                        if next.bottom > work.bottom {
                            let shift = next.bottom - work.bottom;
                            next.top = (next.top - shift).max(work.top);
                            next.bottom = (next.top + target_h).min(work.bottom);
                        }
                    }
                    win32_frameless::set_window_rect(hwnd, next, false);
                    ctx.request_repaint();
                    return;
                }
            }
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(1000.0, 680.0)));
        ctx.request_repaint();
    }

    fn restore_before_drag_if_maximized(&mut self, ctx: &egui::Context) {
        #[cfg(target_os = "windows")]
        if self.win_maximized {
            let hwnd = self.resolve_windows_hwnd();
            if hwnd != 0 {
                let ppp = ctx.pixels_per_point().max(1.0);
                let fallback_w = (1000.0 * ppp).round() as i32;
                let fallback_h = (640.0 * ppp).round() as i32;
                let min_w = (480.0 * ppp).round() as i32;
                let min_h = (360.0 * ppp).round() as i32;
                let prev = self.win_restore_rect.take();
                let rw = prev.map_or(fallback_w, |r| r.width()).max(min_w);
                let rh = prev.map_or(fallback_h, |r| r.height()).max(min_h);
                if let (Some((cx, cy)), Some(work)) = (
                    win32_frameless::get_cursor_pos(),
                    win32_frameless::get_monitor_work_area(hwnd),
                ) {
                    let frac =
                        ((cx - work.left) as f32 / work.width().max(1) as f32).clamp(0.05, 0.95);
                    let left = cx - (rw as f32 * frac).round() as i32;
                    let top = (cy - (16.0 * ppp).round() as i32).max(work.top);
                    win32_frameless::set_window_rect(
                        hwnd,
                        WinRect {
                            left,
                            top,
                            right: left + rw,
                            bottom: top + rh,
                        },
                        true,
                    );
                }
                self.win_maximized = false;
            }
        }
        #[cfg(not(target_os = "windows"))]
        let _ = ctx;
    }

    fn handle_frameless_resize(&mut self, ctx: &egui::Context) {
        if self.is_window_maximized(ctx) {
            #[cfg(target_os = "windows")]
            {
                self.win_resize_drag = None;
            }
            return;
        }

        #[cfg(target_os = "windows")]
        if let Some(mut drag) = self.win_resize_drag {
            if ctx.input(|i| i.pointer.primary_down()) {
                ctx.set_cursor_icon(Self::resize_cursor_for(drag.dir));
                let hwnd = self.resolve_windows_hwnd();
                if hwnd != 0 {
                    if let Some((cx, cy)) = win32_frameless::get_cursor_pos() {
                        let ppp = ctx.pixels_per_point().max(1.0);
                        let min_w = (480.0 * ppp).round() as i32;
                        let min_h = (360.0 * ppp).round() as i32;
                        let target = compute_resized_rect(
                            drag.start_rect,
                            drag.dir,
                            cx.saturating_sub(drag.start_cursor_x),
                            cy.saturating_sub(drag.start_cursor_y),
                            min_w,
                            min_h,
                        );
                        if target != drag.last_rect {
                            win32_frameless::set_window_rect(hwnd, target, false);
                            drag.last_rect = target;
                            self.win_resize_drag = Some(drag);
                        }
                    }
                }
                ctx.request_repaint();
                return;
            }
            self.win_resize_drag = None;
        }

        let screen = ctx.screen_rect();
        let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) else {
            return;
        };
        // Keep the top-right window controls clickable up to the frameless corner.
        let reserve_w = title_bar_controls_reserve_width(title_bar_shows_lock_button(
            self.app_locked,
            self.is_logged_in || self.has_saved_credentials_cached,
            self.app_lock_config.enabled,
        ));
        if pos.y < screen.top() + 34.0 && pos.x >= screen.right() - reserve_w {
            return;
        }
        let border = 5.0_f32;
        let corner = 9.0_f32;
        let left = (pos.x - screen.left()).abs() <= border;
        let right = (screen.right() - pos.x).abs() <= border;
        let top = (pos.y - screen.top()).abs() <= border;
        let bottom = (screen.bottom() - pos.y).abs() <= border;

        let left_c = (pos.x - screen.left()).abs() <= corner;
        let right_c = (screen.right() - pos.x).abs() <= corner;
        let top_c = (pos.y - screen.top()).abs() <= corner;
        let bottom_c = (screen.bottom() - pos.y).abs() <= corner;

        let dir = if top_c && left_c && (top || left) {
            Some(egui::ResizeDirection::NorthWest)
        } else if top_c && right_c && (top || right) {
            Some(egui::ResizeDirection::NorthEast)
        } else if bottom_c && left_c && (bottom || left) {
            Some(egui::ResizeDirection::SouthWest)
        } else if bottom_c && right_c && (bottom || right) {
            Some(egui::ResizeDirection::SouthEast)
        } else if left {
            Some(egui::ResizeDirection::West)
        } else if right {
            Some(egui::ResizeDirection::East)
        } else if top {
            Some(egui::ResizeDirection::North)
        } else if bottom {
            Some(egui::ResizeDirection::South)
        } else {
            None
        };

        if let Some(dir) = dir {
            ctx.set_cursor_icon(Self::resize_cursor_for(dir));
            if ctx.input(|i| i.pointer.button_pressed(egui::PointerButton::Primary)) {
                #[cfg(target_os = "windows")]
                {
                    let hwnd = self.resolve_windows_hwnd();
                    if let (Some((cx, cy)), Some(rect)) = (
                        win32_frameless::get_cursor_pos(),
                        win32_frameless::get_window_rect(hwnd),
                    ) {
                        self.win_resize_drag = Some(WinResizeDrag {
                            dir,
                            start_cursor_x: cx,
                            start_cursor_y: cy,
                            start_rect: rect,
                            last_rect: rect,
                        });
                        ctx.request_repaint();
                        return;
                    }
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
            }
        }
    }

    fn render_custom_title_bar(&mut self, ctx: &egui::Context, pal: &ThemePalette) {
        let is_maximized = self.is_window_maximized(ctx);
        let mut toggle_max_requested = false;
        let mut drag_started = false;
        #[cfg(target_os = "windows")]
        let resizing_now = self.win_resize_drag.is_some();
        #[cfg(not(target_os = "windows"))]
        let resizing_now = false;
        let total_unread: usize = self.unread_counts.values().sum();
        if self.last_synced_icon_unread != Some(total_unread) {
            self.last_synced_icon_unread = Some(total_unread);
            if let Some(icon) = crate::gui::theme::load_app_icon_with_badge(total_unread) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Icon(Some(std::sync::Arc::new(icon))));
            }
        }

        egui::TopBottomPanel::top("custom_title_bar")
            .exact_height(32.0)
            .frame(
                egui::Frame::none()
                    .fill(pal.bg_app)
                    .inner_margin(Margin {
                        left: 12.0,
                        right: 0.0,
                        top: 0.0,
                        bottom: 0.0,
                    })
                    .stroke(Stroke::new(1.0_f32, pal.border)),
            )
            .show(ctx, |ui| {
                let bar_rect = ui.max_rect();
                let mut buttons_left_x = bar_rect.right();

                ui.horizontal_centered(|ui| {
                    let (logo_rect, _) =
                        ui.allocate_exact_size(Vec2::new(20.0, 20.0), Sense::hover());
                    if let Some(tex) = &self.app_logo_texture {
                        ui.painter().image(
                            tex.id(),
                            logo_rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        ui.painter()
                            .rect_filled(logo_rect, Rounding::same(5.0), pal.primary);
                    }

                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("ctdozlite")
                            .color(pal.text_primary)
                            .size(13.5)
                            .strong(),
                    );

                    let compact_title_bar = bar_rect.width() < 560.0;
                    if !compact_title_bar {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                                .color(pal.text_secondary)
                                .size(11.5),
                        );
                    }

                    if title_bar_shows_user_name(
                        compact_title_bar,
                        self.is_logged_in,
                        self.app_locked,
                        &self.user_name,
                    ) {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!("·  {}", truncate_chars(&self.user_name, 18)))
                                .color(pal.text_secondary)
                                .size(12.0),
                        );
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;

                        let (close_rect, close_resp) =
                            ui.allocate_exact_size(Vec2::new(46.0, 32.0), Sense::click());
                        if close_resp.hovered() {
                            ui.painter().rect_filled(
                                close_rect,
                                Rounding::ZERO,
                                Color32::from_rgb(232, 17, 35),
                            );
                        }
                        let close_fg = if close_resp.hovered() {
                            Color32::WHITE
                        } else {
                            pal.text_secondary
                        };
                        let cc = close_rect.center();
                        let d = 4.6_f32;
                        ui.painter().line_segment(
                            [Pos2::new(cc.x - d, cc.y - d), Pos2::new(cc.x + d, cc.y + d)],
                            Stroke::new(1.4_f32, close_fg),
                        );
                        ui.painter().line_segment(
                            [Pos2::new(cc.x + d, cc.y - d), Pos2::new(cc.x - d, cc.y + d)],
                            Stroke::new(1.4_f32, close_fg),
                        );
                        let to_tray = self.hides_to_tray();
                        let close_tip = if to_tray {
                            "Ẩn xuống khay hệ thống (thoát: menu icon khay hoặc Ctrl+Q)"
                        } else {
                            "Đóng ứng dụng (Ctrl+Q)"
                        };
                        let close_resp = close_resp.on_hover_text(close_tip);
                        a11y_label(&close_resp, close_tip);
                        if close_resp.clicked() {
                            #[cfg(windows)]
                            {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                                ctx.request_repaint();
                            }
                            #[cfg(not(windows))]
                            if to_tray {
                                self.try_trigger_lock(ctx);
                                #[cfg(target_os = "macos")]
                                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                                #[cfg(not(target_os = "macos"))]
                                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                            } else {
                                self.allow_quit = true;
                                if let Some(tx) = WORKER_TX.get() {
                                    let _ = tx.send(WorkerCmd::EndCall);
                                }
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                        }

                        let (max_rect, max_resp) =
                            ui.allocate_exact_size(Vec2::new(46.0, 32.0), Sense::click());
                        if max_resp.hovered() {
                            ui.painter()
                                .rect_filled(max_rect, Rounding::ZERO, pal.bg_hover);
                        }
                        let max_fg = if max_resp.hovered() {
                            pal.text_primary
                        } else {
                            pal.text_secondary
                        };
                        let mc = max_rect.center();
                        if is_maximized {
                            let back = Rect::from_center_size(
                                Pos2::new(mc.x + 1.2, mc.y - 1.2),
                                Vec2::splat(7.8),
                            );
                            let front = Rect::from_center_size(
                                Pos2::new(mc.x - 1.2, mc.y + 1.2),
                                Vec2::splat(7.8),
                            );
                            ui.painter()
                                .rect_stroke(back, Rounding::same(1.0), Stroke::new(1.25_f32, max_fg));
                            ui.painter().rect_filled(
                                front,
                                Rounding::same(1.0),
                                if max_resp.hovered() {
                                    pal.bg_hover
                                } else {
                                    pal.bg_app
                                },
                            );
                            ui.painter()
                                .rect_stroke(front, Rounding::same(1.0), Stroke::new(1.25_f32, max_fg));
                        } else {
                            let sq = Rect::from_center_size(mc, Vec2::splat(9.5));
                            ui.painter()
                                .rect_stroke(sq, Rounding::same(1.2), Stroke::new(1.3_f32, max_fg));
                        }
                        let max_tip = if is_maximized {
                            "Khôi phục kích thước"
                        } else {
                            "Phóng to toàn màn hình"
                        };
                        let max_resp = max_resp.on_hover_text(max_tip);
                        a11y_label(&max_resp, max_tip);
                        if max_resp.clicked() {
                            toggle_max_requested = true;
                        }

                        let (min_rect, min_resp) =
                            ui.allocate_exact_size(Vec2::new(46.0, 32.0), Sense::click());
                        if min_resp.hovered() {
                            ui.painter()
                                .rect_filled(min_rect, Rounding::ZERO, pal.bg_hover);
                        }
                        let min_fg = if min_resp.hovered() {
                            pal.text_primary
                        } else {
                            pal.text_secondary
                        };
                        let mnc = min_rect.center();
                        ui.painter().line_segment(
                            [Pos2::new(mnc.x - 5.0, mnc.y), Pos2::new(mnc.x + 5.0, mnc.y)],
                            Stroke::new(1.4_f32, min_fg),
                        );
                        let min_resp = min_resp.on_hover_text("Thu nhỏ");
                        a11y_label(&min_resp, "Thu nhỏ");
                        if min_resp.clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }

                        let (title_div, _) =
                            ui.allocate_exact_size(Vec2::new(11.0, 32.0), Sense::hover());
                        ui.painter().line_segment(
                            [
                                Pos2::new(title_div.center().x, title_div.top() + 9.0),
                                Pos2::new(title_div.center().x, title_div.bottom() - 9.0),
                            ],
                            Stroke::new(1.0_f32, pal.border),
                        );

                        let (th_rect, th_resp) =
                            ui.allocate_exact_size(Vec2::new(36.0, 32.0), Sense::click());
                        if th_resp.hovered() {
                            ui.painter()
                                .rect_filled(th_rect, Rounding::ZERO, pal.bg_hover);
                        }
                        let th_icon = if self.dark_mode {
                            lucide::SUN
                        } else {
                            lucide::MOON
                        };
                        ui.painter().text(
                            th_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            th_icon,
                            FontId::proportional(13.5),
                            if th_resp.hovered() {
                                pal.text_primary
                            } else {
                                pal.text_muted
                            },
                        );
                        let th_resp = th_resp
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text("Chuyển đổi giao diện Sáng / Tối");
                        a11y_label(&th_resp, "Chuyển đổi giao diện Sáng / Tối");
                        if th_resp.clicked() {
                            self.dark_mode = !self.dark_mode;
                            self.settings.theme_mode = if self.dark_mode {
                                "dark".to_string()
                            } else {
                                "light".to_string()
                            };
                            let _ = self.settings.save();
                            self.theme_dirty = true;
                        }

                        buttons_left_x = th_rect.left();

                        if title_bar_shows_lock_button(
                            self.app_locked,
                            self.is_logged_in || self.has_saved_credentials_cached,
                            self.app_lock_config.enabled,
                        ) {
                            let (lock_rect, lock_resp) =
                                ui.allocate_exact_size(Vec2::new(36.0, 32.0), Sense::click());
                            if lock_resp.hovered() {
                                ui.painter()
                                    .rect_filled(lock_rect, Rounding::ZERO, pal.bg_hover);
                            }
                            let (lock_color, lock_tip) = if self.app_lock_config.enabled {
                                (
                                    if lock_resp.hovered() {
                                        pal.primary_hover
                                    } else {
                                        pal.primary
                                    },
                                    if cfg!(target_os = "macos") {
                                        "Khoá ứng dụng (Cmd+L)"
                                    } else {
                                        "Khoá ứng dụng (Ctrl+L)"
                                    },
                                )
                            } else {
                                (
                                    if lock_resp.hovered() {
                                        pal.text_primary
                                    } else {
                                        pal.text_muted
                                    },
                                    "Thiết lập khoá ứng dụng (App Lock)",
                                )
                            };
                            ui.painter().text(
                                lock_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                lucide::LOCK,
                                FontId::proportional(13.5),
                                lock_color,
                            );
                            let lock_resp = lock_resp
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text(lock_tip);
                            a11y_label(&lock_resp, lock_tip);
                            if lock_resp.clicked() {
                                if self.app_lock_config.enabled {
                                    self.refresh_saved_credentials_cache();
                                    if self.is_logged_in || self.has_saved_credentials_cached {
                                        self.lock_now(ctx);
                                    }
                                } else if self.is_logged_in {
                                    self.open_app_lock_setup_modal(ctx);
                                } else {
                                    self.show_toast("Đăng nhập để thiết lập Khoá ứng dụng");
                                }
                            }
                            buttons_left_x = lock_rect.left();
                        }

                        if !self.app_locked {
                            if let Some(ref upd) = self.update_info {
                                if title_bar_shows_update_pill(
                                    self.app_locked,
                                    upd.has_update,
                                    compact_title_bar,
                                ) {
                                    ui.add_space(6.0);
                                    let badge_txt = if self.update_downloading {
                                        let (dl, tot) = self.update_progress.unwrap_or((0, 0));
                                        if tot > 0 {
                                            let pct = ((dl as f64 / tot as f64) * 100.0).clamp(0.0, 100.0);
                                            format!("{} Đang cập nhật {pct:.0}%", lucide::REFRESH)
                                        } else {
                                            format!("{} Đang tải cập nhật…", lucide::REFRESH)
                                        }
                                    } else {
                                        format!("{} Cập nhật mới v{}", lucide::SPARKLES, upd.latest_version)
                                    };
                                    let upd_pill = egui::Button::new(
                                        RichText::new(badge_txt)
                                            .size(11.2)
                                            .color(pal.primary_fg)
                                            .strong(),
                                    )
                                    .fill(pal.primary)
                                    .rounding(Rounding::same(5.0));
                                    let r = ui
                                        .add(upd_pill)
                                        .on_hover_cursor(CursorIcon::PointingHand)
                                        .on_hover_text(format!(
                                            "Đã có phiên bản v{} trên GitHub Releases — Bấm để xem chi tiết & cập nhật tự động",
                                            upd.latest_version
                                        ));
                                    buttons_left_x = r.rect.left() - 8.0;
                                    if r.clicked() {
                                        self.update_modal_open = true;
                                        self.update_banner_dismissed = false;
                                    }
                                }
                            }
                        }

                        if title_bar_shows_saved_history_btn(
                            self.app_locked,
                            self.is_logged_in,
                            !self.threads.is_empty(),
                        ) {
                            ui.add_space(8.0);
                            let hist_btn = egui::Button::new(
                                RichText::new("Xem lịch sử đã lưu")
                                    .size(11.5)
                                    .color(pal.primary_hover)
                                    .strong(),
                            )
                            .fill(pal.soft_tint(pal.primary))
                            .stroke(Stroke::new(1.0_f32, pal.soft_stroke(pal.primary)))
                            .rounding(Rounding::same(5.0));
                            let r = ui
                                .add(hist_btn)
                                .on_hover_cursor(CursorIcon::PointingHand);
                            buttons_left_x = r.rect.left() - 8.0;
                            if r.clicked() {
                                self.is_logged_in = true;
                            }
                        }
                    });
                });

                // 3. Interactive drag / double-click region covering everything left of the control buttons
                let drag_rect = Rect::from_min_max(
                    bar_rect.min,
                    Pos2::new((buttons_left_x - 2.0).max(bar_rect.left() + 40.0), bar_rect.max.y),
                );
                let drag_resp = ui.interact(
                    drag_rect,
                    Id::new("custom_title_bar_drag"),
                    Sense::click_and_drag(),
                );
                if !resizing_now && drag_resp.double_clicked() {
                    toggle_max_requested = true;
                } else if !resizing_now && drag_resp.drag_started_by(egui::PointerButton::Primary) {
                    drag_started = true;
                }
            });

        if toggle_max_requested {
            self.toggle_maximize(ctx);
        } else if drag_started {
            self.restore_before_drag_if_maximized(ctx);
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
    }
}

/// Seconds the QR login pane waits for a `QrReady` before giving up on the
/// Loading spinner and showing the retry state instead. Bounds every path
/// that can strand Loading with no terminal event — most importantly a
/// connected older daemon that silently drops the unknown `RequestQr` wire
/// variant, where no drop synthesis ever fires.
const QR_LOADING_TIMEOUT_SECS: f64 = 45.0;

/// Visual lifecycle state of the login QR stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QrVisualState {
    Loading,
    Ready,
    Scanned,
    ExpiredOrFailed,
}

/// Produces an optically blurred, camera-unscannable copy of a QR image using a 3-pass separable box blur.
pub fn blur_qr_color_image(src: &egui::ColorImage) -> egui::ColorImage {
    let w = src.size[0];
    let h = src.size[1];
    if w == 0 || h == 0 || src.pixels.len() != w.saturating_mul(h) {
        return egui::ColorImage::default();
    }
    let radius = ((w.min(h) as f32 * 0.085).round() as usize).max(3).min(18);
    let mut buf: Vec<[f32; 3]> = src
        .pixels
        .iter()
        .map(|c| [c.r() as f32, c.g() as f32, c.b() as f32])
        .collect();
    let mut tmp = vec![[0.0_f32; 3]; buf.len()];
    let r_i = radius as isize;
    let win = (radius * 2 + 1) as f32;

    for _ in 0..3 {
        let w_max = (w - 1) as isize;
        for y in 0..h {
            let row = y * w;
            let mut acc = [0.0_f32; 3];
            for k in -r_i..=r_i {
                let sx = k.max(0).min(w_max) as usize;
                let p = buf[row + sx];
                acc[0] += p[0];
                acc[1] += p[1];
                acc[2] += p[2];
            }
            for x in 0..w {
                tmp[row + x] = [acc[0] / win, acc[1] / win, acc[2] / win];
                let x_i = x as isize;
                let sub_x = (x_i - r_i).max(0).min(w_max) as usize;
                let add_x = (x_i + r_i + 1).max(0).min(w_max) as usize;
                let p_sub = buf[row + sub_x];
                let p_add = buf[row + add_x];
                acc[0] += p_add[0] - p_sub[0];
                acc[1] += p_add[1] - p_sub[1];
                acc[2] += p_add[2] - p_sub[2];
            }
        }

        let h_max = (h - 1) as isize;
        for x in 0..w {
            let mut acc = [0.0_f32; 3];
            for k in -r_i..=r_i {
                let sy = k.max(0).min(h_max) as usize;
                let p = tmp[sy * w + x];
                acc[0] += p[0];
                acc[1] += p[1];
                acc[2] += p[2];
            }
            for y in 0..h {
                buf[y * w + x] = [acc[0] / win, acc[1] / win, acc[2] / win];
                let y_i = y as isize;
                let sub_y = (y_i - r_i).max(0).min(h_max) as usize;
                let add_y = (y_i + r_i + 1).max(0).min(h_max) as usize;
                let p_sub = tmp[sub_y * w + x];
                let p_add = tmp[add_y * w + x];
                acc[0] += p_add[0] - p_sub[0];
                acc[1] += p_add[1] - p_sub[1];
                acc[2] += p_add[2] - p_sub[2];
            }
        }
    }

    let pixels: Vec<Color32> = buf
        .into_iter()
        .map(|p| {
            let r = (p[0] * 0.72 + 248.0 * 0.28).round().max(0.0).min(255.0) as u8;
            let g = (p[1] * 0.72 + 250.0 * 0.28).round().max(0.0).min(255.0) as u8;
            let b = (p[2] * 0.72 + 252.0 * 0.28).round().max(0.0).min(255.0) as u8;
            Color32::from_rgb(r, g, b)
        })
        .collect();
    egui::ColorImage { size: [w, h], pixels }
}

/// Classifies a raw QR error into a calm overlay headline, subtitle, and clean detail line.
pub fn format_qr_error_summary(raw: &str) -> (&'static str, &'static str, String) {
    let stripped = raw.trim().trim_start_matches("⚠️").trim();
    let stripped = stripped
        .strip_prefix("Quét QR thất bại hoặc hết hạn:")
        .or_else(|| stripped.strip_prefix("Xác nhận đăng nhập QR thất bại:"))
        .unwrap_or(stripped)
        .trim();
    let detail = if stripped.is_empty() {
        "Mã QR không còn hiệu lực.".to_string()
    } else {
        let mut chars = stripped.chars();
        match chars.next() {
            Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
            None => "Mã QR không còn hiệu lực.".to_string(),
        }
    };
    let lower = detail.to_lowercase();
    if lower.contains("18012") || lower.contains("giới hạn") || lower.contains("quá nhiều") {
        ("Tạm giới hạn tạo mã", "Vui lòng đợi rồi thử lại", detail)
    } else if lower.contains("hết thời gian")
        || lower.contains("hết hạn")
        || lower.contains("hết hiệu lực")
        || lower.contains("timeout")
        || lower.contains("expired")
    {
        ("Mã QR đã hết hạn", "Tải mã mới để tiếp tục quét", detail)
    } else {
        ("Không thể quét mã QR", "Tải mã mới để thử lại", detail)
    }
}

/// Formats remaining QR validity seconds as `MM:SS`.
pub fn format_qr_remaining(secs: u64) -> String {
    let mins = secs / 60;
    let rem = secs % 60;
    format!("{mins:02}:{rem:02}")
}

/// Pure layout geometry for the login screen across desktop 2-column and narrow 1-column widths.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoginLayoutMetrics {
    pub two_column: bool,
    pub shell_w: f32,
    pub left_w: f32,
    pub right_w: f32,
    pub pane_pad_x: f32,
    pub pane_pad_y: f32,
    pub qr_img_side: f32,
    pub qr_box_side: f32,
    pub top_pad: f32,
}

/// Computes responsive geometry for the login split shell without unchecked dynamic clamps.
pub fn compute_login_layout(avail_w: f32, avail_h: f32) -> LoginLayoutMetrics {
    let w = if avail_w.is_finite() && avail_w > 0.0 {
        avail_w
    } else {
        480.0
    };
    let h = if avail_h.is_finite() && avail_h > 0.0 {
        avail_h
    } else {
        360.0
    };
    let two_column = w >= 740.0;
    if two_column {
        let max_shell = (w - 48.0).max(320.0);
        let shell_w = max_shell.min(820.0).max(660.0_f32.min(max_shell));
        let left_w = (shell_w * 0.45).round().max(260.0);
        let right_w = (shell_w - left_w - 1.0).max(280.0);
        let pane_pad_x = if shell_w < 740.0 { 22.0 } else { 28.0 };
        let pane_pad_y = 26.0;
        let right_inner_w = (right_w - pane_pad_x * 2.0).max(180.0);
        let qr_box_side = (right_inner_w - 16.0).min(244.0).max(176.0);
        let qr_img_side = (qr_box_side - 24.0).max(152.0);
        let top_pad = ((h - 470.0) * 0.42).max(18.0);
        LoginLayoutMetrics {
            two_column: true,
            shell_w,
            left_w,
            right_w,
            pane_pad_x,
            pane_pad_y,
            qr_img_side,
            qr_box_side,
            top_pad,
        }
    } else {
        let outer_margin = if w < 420.0 { 16.0 } else { 32.0 };
        let max_shell = (w - outer_margin).max(180.0);
        let shell_w = max_shell.min(420.0);
        let pane_pad_x = if shell_w < 340.0 { 16.0 } else { 24.0 };
        let pane_pad_y = 20.0;
        let inner_w = (shell_w - pane_pad_x * 2.0).max(140.0);
        let qr_box_side = (inner_w - 8.0).min(244.0).max(140.0);
        let qr_img_side = (qr_box_side - 24.0).max(116.0);
        let top_pad = ((h - 520.0) * 0.30).max(14.0);
        LoginLayoutMetrics {
            two_column: false,
            shell_w,
            left_w: shell_w,
            right_w: shell_w,
            pane_pad_x,
            pane_pad_y,
            qr_img_side,
            qr_box_side,
            top_pad,
        }
    }
}

impl ZaloGuiApp {
    fn render_login_screen(&mut self, ui: &mut egui::Ui, pal: &ThemePalette) {
        let saved = crate::account_manager::list_saved_accounts(&self.user_uin);
        let adding_account = self.pending_add_account_uin.is_some();
        egui::ScrollArea::vertical()
            .id_salt("login_screen_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let avail_w = ui.available_width();
                let avail_h = ui.available_height();
                let metrics = compute_login_layout(avail_w, avail_h);
                let side_pad = ((avail_w - metrics.shell_w) * 0.5).max(0.0);
                let base_spacing_x = ui.spacing().item_spacing.x;

                ui.add_space(metrics.top_pad);
                if metrics.two_column {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(side_pad);

                        let left_bg_idx = ui.painter().add(egui::Shape::Noop);
                        let right_bg_idx = ui.painter().add(egui::Shape::Noop);
                        let split_resp = ui
                            .allocate_ui_with_layout(
                                Vec2::new(metrics.shell_w, 0.0),
                                Layout::left_to_right(Align::Min),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(metrics.left_w, 0.0),
                                        Layout::top_down(Align::Min),
                                        |ui| {
                                            egui::Frame::none()
                                                .inner_margin(Margin::symmetric(
                                                    metrics.pane_pad_x,
                                                    metrics.pane_pad_y,
                                                ))
                                                .show(ui, |ui| {
                                                    ui.spacing_mut().item_spacing.x = base_spacing_x;
                                                    let left_inner_w =
                                                        (metrics.left_w - metrics.pane_pad_x * 2.0)
                                                            .max(160.0);
                                                    ui.set_width(left_inner_w);
                                                    self.render_login_brand_pane(
                                                        ui,
                                                        pal,
                                                        &saved,
                                                        adding_account,
                                                        left_inner_w,
                                                    );
                                                });
                                        },
                                    );
                                    ui.add_space(1.0);
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(metrics.right_w, 0.0),
                                        Layout::top_down(Align::Min),
                                        |ui| {
                                            egui::Frame::none()
                                                .inner_margin(Margin::symmetric(
                                                    metrics.pane_pad_x,
                                                    metrics.pane_pad_y,
                                                ))
                                                .show(ui, |ui| {
                                                    ui.spacing_mut().item_spacing.x = base_spacing_x;
                                                    let right_inner_w = (metrics.right_w
                                                        - metrics.pane_pad_x * 2.0)
                                                        .max(180.0);
                                                    ui.set_width(right_inner_w);
                                                    self.render_login_auth_pane(
                                                        ui,
                                                        pal,
                                                        metrics,
                                                        right_inner_w,
                                                    );
                                                });
                                        },
                                    );
                                },
                            )
                            .response;

                        let outer_rect = split_resp.rect;
                        let split_x = (outer_rect.left() + metrics.left_w).round();
                        let left_rect = Rect::from_min_max(
                            outer_rect.min,
                            Pos2::new(split_x, outer_rect.bottom()),
                        );
                        let right_rect = Rect::from_min_max(
                            Pos2::new(split_x, outer_rect.top()),
                            outer_rect.max,
                        );
                        ui.painter().set(
                            left_bg_idx,
                            egui::Shape::rect_filled(
                                left_rect,
                                Rounding {
                                    nw: 12.0,
                                    sw: 12.0,
                                    ne: 0.0,
                                    se: 0.0,
                                },
                                pal.bg_sidebar,
                            ),
                        );
                        ui.painter().set(
                            right_bg_idx,
                            egui::Shape::rect_filled(
                                right_rect,
                                Rounding {
                                    nw: 0.0,
                                    sw: 0.0,
                                    ne: 12.0,
                                    se: 12.0,
                                },
                                pal.bg_elevated,
                            ),
                        );
                        ui.painter().line_segment(
                            [
                                Pos2::new(split_x, outer_rect.top() + 1.0),
                                Pos2::new(split_x, outer_rect.bottom() - 1.0),
                            ],
                            Stroke::new(1.0_f32, pal.border),
                        );
                        ui.painter().rect_stroke(
                            outer_rect,
                            Rounding::same(12.0),
                            Stroke::new(1.0_f32, pal.border),
                        );
                    });
                } else {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(side_pad);

                        egui::Frame::none()
                            .fill(pal.bg_elevated)
                            .rounding(Rounding::same(12.0))
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .inner_margin(Margin::symmetric(
                                metrics.pane_pad_x,
                                metrics.pane_pad_y,
                            ))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = base_spacing_x;
                                let inner_w =
                                    (metrics.shell_w - metrics.pane_pad_x * 2.0).max(140.0);
                                ui.set_width(inner_w);
                                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                                    ui.horizontal(|ui| {
                                        if let Some(tex) = &self.app_logo_texture {
                                            ui.image((tex.id(), Vec2::new(36.0, 36.0)));
                                            ui.add_space(10.0);
                                        }
                                        ui.vertical(|ui| {
                                            ui.label(
                                                RichText::new(if adding_account {
                                                    "Thêm tài khoản Zalo"
                                                } else {
                                                    "ctdozlite"
                                                })
                                                .font(FontId::new(
                                                    17.0,
                                                    crate::gui::theme::font_family_semibold(),
                                                ))
                                                .color(pal.text_primary),
                                            );
                                            ui.label(
                                                RichText::new(if adding_account {
                                                    "Tài khoản hiện tại vẫn được giữ nguyên"
                                                } else {
                                                    "Nhẹ, bảo mật và đồng bộ thời gian thực"
                                                })
                                                .size(12.0)
                                                .color(pal.text_secondary),
                                            );
                                        });
                                    });
                                    ui.add_space(12.0);
                                    let (div_rect, _) = ui.allocate_exact_size(
                                        Vec2::new(inner_w, 1.0),
                                        Sense::hover(),
                                    );
                                    ui.painter().line_segment(
                                        [
                                            Pos2::new(div_rect.left(), div_rect.center().y),
                                            Pos2::new(div_rect.right(), div_rect.center().y),
                                        ],
                                        Stroke::new(1.0_f32, pal.border),
                                    );
                                    ui.add_space(14.0);

                                    self.render_login_auth_pane(ui, pal, metrics, inner_w);

                                    if adding_account {
                                        ui.add_space(14.0);
                                        self.render_login_add_account_exit_button(ui, pal, inner_w);
                                    }

                                    if !saved.is_empty() || self.saved_session_notice.is_some() {
                                        ui.add_space(14.0);
                                        let (saved_div_rect, _) = ui.allocate_exact_size(
                                            Vec2::new(inner_w, 1.0),
                                            Sense::hover(),
                                        );
                                        ui.painter().line_segment(
                                            [
                                                Pos2::new(
                                                    saved_div_rect.left(),
                                                    saved_div_rect.center().y,
                                                ),
                                                Pos2::new(
                                                    saved_div_rect.right(),
                                                    saved_div_rect.center().y,
                                                ),
                                            ],
                                            Stroke::new(1.0_f32, pal.border),
                                        );
                                        ui.add_space(12.0);
                                        self.render_saved_accounts_on_login(
                                            ui, pal, &saved, inner_w, true,
                                        );
                                    }
                                });
                            });
                    });
                }

                ui.add_space(24.0);
            });
    }

    fn render_login_brand_pane(
        &mut self,
        ui: &mut egui::Ui,
        pal: &ThemePalette,
        saved: &[crate::account_manager::AccountProfile],
        adding_account: bool,
        inner_w: f32,
    ) {
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            let pane_top = ui.cursor().top();
            ui.horizontal(|ui| {
                if let Some(tex) = &self.app_logo_texture {
                    ui.image((tex.id(), Vec2::new(44.0, 44.0)));
                    ui.add_space(10.0);
                }
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("ctdozlite")
                            .font(FontId::new(16.5, crate::gui::theme::font_family_semibold()))
                            .color(pal.text_primary),
                    );
                    ui.label(
                        RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                            .size(11.5)
                            .color(pal.text_muted),
                    );
                });
            });

            ui.add_space(18.0);
            ui.label(
                RichText::new(if adding_account {
                    "Thêm tài khoản Zalo"
                } else {
                    "Đăng nhập"
                })
                .font(FontId::new(21.0, crate::gui::theme::font_family_semibold()))
                .color(pal.text_primary),
            );
            ui.add_space(5.0);
            ui.add(
                egui::Label::new(
                    RichText::new(if adding_account {
                        "Tài khoản hiện tại vẫn được giữ nguyên phiên hoạt động."
                    } else {
                        "Nhẹ, bảo mật và đồng bộ tin nhắn thời gian thực."
                    })
                    .size(13.0)
                    .color(pal.text_secondary),
                )
                .wrap(),
            );

            ui.add_space(16.0);
            let (div_rect, _) = ui.allocate_exact_size(Vec2::new(inner_w, 1.0), Sense::hover());
            ui.painter().line_segment(
                [
                    Pos2::new(div_rect.left(), div_rect.center().y),
                    Pos2::new(div_rect.right(), div_rect.center().y),
                ],
                Stroke::new(1.0_f32, pal.border),
            );
            ui.add_space(16.0);

            if !saved.is_empty() || self.saved_session_notice.is_some() {
                self.render_saved_accounts_on_login(ui, pal, saved, inner_w, true);
            } else {
                self.render_login_quick_guide(ui, pal, inner_w);
            }

            if adding_account {
                ui.add_space(16.0);
                self.render_login_add_account_exit_button(ui, pal, inner_w);
            }

            let used_h = (ui.cursor().top() - pane_top).max(0.0);
            ui.add_space((336.0 - used_h).max(18.0));
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(lucide::LOCK)
                        .size(11.5)
                        .color(pal.text_muted),
                );
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("Phiên đăng nhập lưu riêng trên thiết bị này")
                            .size(11.5)
                            .color(pal.text_muted),
                    )
                    .wrap(),
                );
            });
        });
    }

    fn render_login_quick_guide(&self, ui: &mut egui::Ui, pal: &ThemePalette, inner_w: f32) {
        let heading = match self.login_tab {
            LoginTab::QrCode => "Cách đăng nhập nhanh",
            LoginTab::Password => "Bảo mật phiên cục bộ",
        };
        ui.label(
            RichText::new(heading)
                .font(FontId::new(12.5, crate::gui::theme::font_family_semibold()))
                .color(pal.text_primary),
        );
        ui.add_space(10.0);

        let items: [(&str, &str); 3] = match self.login_tab {
            LoginTab::QrCode => [
                ("1", "Mở ứng dụng Zalo trên điện thoại."),
                ("2", "Chọn biểu tượng quét mã QR ở thanh tìm kiếm."),
                ("3", "Hướng camera vào mã QR bên phải và xác nhận."),
            ],
            LoginTab::Password => [
                (
                    lucide::SHIELD_CHECK,
                    "Khóa phiên lưu mã hóa cục bộ trên máy này.",
                ),
                (
                    lucide::CLOUD,
                    "Đồng bộ tin nhắn, media và nhóm thời gian thực.",
                ),
                (
                    lucide::LOCK,
                    "Mật khẩu chỉ gửi xác thực, không lưu dạng văn bản.",
                ),
            ],
        };

        for (idx, (badge, text)) in items.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.set_width(inner_w);
                let (badge_rect, _) =
                    ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
                ui.painter().rect_filled(
                    badge_rect,
                    Rounding::same(6.0),
                    pal.bg_elevated,
                );
                ui.painter().rect_stroke(
                    badge_rect,
                    Rounding::same(6.0),
                    Stroke::new(1.0_f32, pal.border),
                );
                ui.painter().text(
                    badge_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    *badge,
                    FontId::new(
                        if self.login_tab == LoginTab::QrCode {
                            11.5
                        } else {
                            12.5
                        },
                        crate::gui::theme::font_family_semibold(),
                    ),
                    pal.text_secondary,
                );
                ui.add_space(8.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(*text)
                            .size(12.5)
                            .color(pal.text_secondary),
                    )
                    .wrap(),
                );
            });
            if idx + 1 < items.len() {
                ui.add_space(9.0);
            }
        }
    }

    fn render_login_add_account_exit_button(
        &mut self,
        ui: &mut egui::Ui,
        pal: &ThemePalette,
        width: f32,
    ) {
        let back = egui::Button::new(
            RichText::new(format!(
                "{}  Quay lại tài khoản hiện tại",
                lucide::CHEVRON_LEFT
            ))
            .size(12.5)
            .color(pal.text_primary),
        )
        .fill(pal.bg_elevated)
        .stroke(Stroke::new(1.0_f32, pal.border))
        .rounding(Rounding::same(8.0))
        .min_size(Vec2::new(width.max(140.0), 34.0));
        if ui
            .add(back)
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text("Thoát thêm tài khoản và quay lại phiên đang dùng")
            .clicked()
        {
            self.exit_add_account();
        }
    }

    fn render_login_auth_pane(
        &mut self,
        ui: &mut egui::Ui,
        pal: &ThemePalette,
        metrics: LoginLayoutMetrics,
        inner_w: f32,
    ) {
        egui::Frame::none()
            .fill(pal.bg_input_track)
            .rounding(Rounding::same(11.0))
            .inner_margin(Margin::same(4.0))
            .show(ui, |ui| {
                let slide_t = self.anim_bool(
                    ui.ctx(),
                    Id::new("login_tab_slide"),
                    self.login_tab == LoginTab::Password,
                    0.16,
                );
                let track_w = (inner_w - 8.0).max(120.0);
                let tab_w = ((track_w - 4.0) / 2.0).max(60.0);
                let (track_rect, _) =
                    ui.allocate_exact_size(Vec2::new(track_w, 34.0), Sense::hover());
                let left_rect =
                    Rect::from_min_size(track_rect.min, Vec2::new(tab_w, 34.0));
                let right_rect = Rect::from_min_size(
                    Pos2::new(track_rect.right() - tab_w, track_rect.top()),
                    Vec2::new(tab_w, 34.0),
                );
                let pill_x = egui::lerp(left_rect.left()..=right_rect.left(), slide_t);
                let pill_rect =
                    Rect::from_min_size(Pos2::new(pill_x, track_rect.top()), Vec2::new(tab_w, 34.0));
                ui.painter()
                    .rect_filled(pill_rect, Rounding::same(8.0), pal.primary);

                for (rect, tab, title) in [
                    (left_rect, LoginTab::QrCode, "Quét mã QR"),
                    (right_rect, LoginTab::Password, "Số điện thoại"),
                ] {
                    let resp = ui.interact(
                        rect,
                        Id::new(("login_tab_btn", title)),
                        Sense::click(),
                    );
                    let active = self.login_tab == tab;
                    let label_col = if active {
                        pal.primary_fg
                    } else if resp.hovered() {
                        pal.text_primary
                    } else {
                        pal.text_secondary
                    };
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        title,
                        FontId::new(13.0, crate::gui::theme::font_family_semibold()),
                        label_col,
                    );
                    if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                        self.login_tab = tab;
                    }
                }
            });

        ui.add_space(18.0);

        match self.login_tab {
            LoginTab::QrCode => {
                let mut remaining_secs: Option<u64> = None;
                if self.qr_state == QrVisualState::Ready {
                    if let Some(expires_at) = self.qr_expires_at_ui_time {
                        let rem = expires_at - ui.input(|i| i.time);
                        if rem <= 0.0 {
                            self.qr_state = QrVisualState::ExpiredOrFailed;
                            self.qr_expires_at_ui_time = None;
                            self.qr_status = format!(
                                "hết thời gian chờ quét QR ({}s)",
                                self.qr_timeout_secs
                            );
                        } else {
                            remaining_secs = Some(rem.ceil() as u64);
                            ui.ctx().request_repaint_after(Duration::from_secs(1));
                        }
                    }
                }
                if self.qr_state == QrVisualState::Loading {
                    let now = ui.input(|i| i.time);
                    match self.qr_expires_at_ui_time {
                        None => {
                            self.qr_expires_at_ui_time =
                                Some(now + QR_LOADING_TIMEOUT_SECS);
                            ui.ctx().request_repaint_after(Duration::from_secs(1));
                        }
                        Some(deadline) if now >= deadline => {
                            self.qr_state = QrVisualState::ExpiredOrFailed;
                            self.qr_expires_at_ui_time = None;
                            self.qr_status = format!(
                                "hết thời gian chờ tạo mã QR ({}s)",
                                QR_LOADING_TIMEOUT_SECS as u64
                            );
                        }
                        Some(_) => {
                            ui.ctx().request_repaint_after(Duration::from_secs(1));
                        }
                    }
                }

                let mut request_new_qr = false;
                ui.vertical_centered(|ui| {
                    match self.qr_state {
                        QrVisualState::Ready if self.qr_texture.is_some() => {
                            if let Some(tex) = &self.qr_texture {
                                egui::Frame::none()
                                    .fill(Color32::WHITE)
                                    .rounding(Rounding::same(12.0))
                                    .stroke(Stroke::new(1.0_f32, pal.border))
                                    .inner_margin(Margin::same(12.0))
                                    .show(ui, |ui| {
                                        ui.image((tex.id(), Vec2::splat(metrics.qr_img_side)));
                                    });
                            }

                            ui.add_space(12.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&self.qr_status)
                                        .color(pal.text_secondary)
                                        .size(12.5),
                                )
                                .wrap(),
                            );
                            if let Some(rem) = remaining_secs {
                                ui.add_space(4.0);
                                let label_col = if rem <= 20 {
                                    pal.danger_text
                                } else {
                                    pal.text_muted
                                };
                                ui.label(
                                    RichText::new(format!(
                                        "{}  Hiệu lực còn {}",
                                        lucide::CLOCK,
                                        format_qr_remaining(rem)
                                    ))
                                    .size(11.5)
                                    .color(label_col),
                                );
                            }
                            ui.add_space(12.0);
                            let refresh_btn = egui::Button::new(
                                RichText::new(format!("{}  Làm mới mã QR", lucide::REFRESH))
                                    .size(13.0)
                                    .color(pal.text_primary),
                            )
                            .fill(pal.bg_input)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .rounding(Rounding::same(8.0))
                            .min_size(Vec2::new(inner_w.min(220.0), 36.0));
                            if ui
                                .add_enabled(!self.login_in_progress, refresh_btn)
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                request_new_qr = true;
                            }
                        }
                        QrVisualState::ExpiredOrFailed => {
                            let (qr_box_rect, _) = ui.allocate_exact_size(
                                Vec2::splat(metrics.qr_box_side),
                                Sense::hover(),
                            );
                            if let Some(blur_tex) = &self.qr_blurred_texture {
                                ui.painter().rect_filled(
                                    qr_box_rect,
                                    Rounding::same(12.0),
                                    Color32::WHITE,
                                );
                                ui.painter().image(
                                    blur_tex.id(),
                                    qr_box_rect.shrink(12.0),
                                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                                let [r, g, b, _] = pal.bg_elevated.to_array();
                                ui.painter().rect_filled(
                                    qr_box_rect,
                                    Rounding::same(12.0),
                                    Color32::from_rgba_unmultiplied(
                                        r,
                                        g,
                                        b,
                                        if pal.is_dark { 172 } else { 190 },
                                    ),
                                );
                            } else {
                                ui.painter().rect_filled(
                                    qr_box_rect,
                                    Rounding::same(12.0),
                                    pal.bg_input_track,
                                );
                            }
                            ui.painter().rect_stroke(
                                qr_box_rect,
                                Rounding::same(12.0),
                                Stroke::new(1.0_f32, pal.border),
                            );

                            let (overlay_title, overlay_sub, clean_detail) =
                                format_qr_error_summary(&self.qr_status);
                            ui.allocate_new_ui(
                                egui::UiBuilder::new().max_rect(qr_box_rect),
                                |ui| {
                                    ui.add_space(((metrics.qr_box_side - 124.0) * 0.5).max(12.0));
                                    let card_w =
                                        (metrics.qr_box_side - 36.0).min(196.0).max(148.0);
                                    let card_inner_w = (card_w - 28.0).max(120.0);
                                    let card_side_pad =
                                        ((qr_box_rect.width() - card_w) * 0.5).max(8.0);
                                    let base_spacing_x = ui.spacing().item_spacing.x;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 0.0;
                                        ui.add_space(card_side_pad);
                                        egui::Frame::none()
                                            .fill(pal.bg_elevated)
                                            .rounding(Rounding::same(12.0))
                                            .stroke(Stroke::new(1.0_f32, pal.border))
                                            .inner_margin(Margin::symmetric(14.0, 12.0))
                                            .show(ui, |ui| {
                                                ui.spacing_mut().item_spacing.x = base_spacing_x;
                                                ui.set_width(card_inner_w);
                                                ui.vertical_centered(|ui| {
                                                    ui.label(
                                                        RichText::new(overlay_title)
                                                            .font(FontId::new(
                                                                13.0,
                                                                crate::gui::theme::font_family_semibold(),
                                                            ))
                                                            .color(pal.text_primary),
                                                    );
                                                    ui.add_space(3.0);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(overlay_sub)
                                                                .size(11.5)
                                                                .color(pal.text_secondary),
                                                        )
                                                        .wrap(),
                                                    );
                                                    ui.add_space(10.0);
                                                    let retry_btn = egui::Button::new(
                                                        RichText::new(format!(
                                                            "{}  Tải mã mới",
                                                            lucide::REFRESH
                                                        ))
                                                        .size(12.5)
                                                        .color(pal.primary_fg)
                                                        .strong(),
                                                    )
                                                    .fill(pal.primary)
                                                    .rounding(Rounding::same(8.0))
                                                    .min_size(Vec2::new(card_inner_w, 34.0));
                                                    if ui
                                                        .add_enabled(
                                                            !self.login_in_progress,
                                                            retry_btn,
                                                        )
                                                        .on_hover_cursor(CursorIcon::PointingHand)
                                                        .clicked()
                                                    {
                                                        request_new_qr = true;
                                                    }
                                                });
                                            });
                                    });
                                },
                            );

                            ui.add_space(12.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(clean_detail)
                                        .color(pal.danger_text)
                                        .size(12.0),
                                )
                                .wrap(),
                            );
                        }
                        QrVisualState::Scanned => {
                            let (qr_box_rect, _) = ui.allocate_exact_size(
                                Vec2::splat(metrics.qr_box_side),
                                Sense::hover(),
                            );
                            if let Some(blur_tex) = &self.qr_blurred_texture {
                                ui.painter().rect_filled(
                                    qr_box_rect,
                                    Rounding::same(12.0),
                                    Color32::WHITE,
                                );
                                ui.painter().image(
                                    blur_tex.id(),
                                    qr_box_rect.shrink(12.0),
                                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                                let [r, g, b, _] = pal.bg_elevated.to_array();
                                ui.painter().rect_filled(
                                    qr_box_rect,
                                    Rounding::same(12.0),
                                    Color32::from_rgba_unmultiplied(
                                        r,
                                        g,
                                        b,
                                        if pal.is_dark { 172 } else { 190 },
                                    ),
                                );
                            } else {
                                ui.painter().rect_filled(
                                    qr_box_rect,
                                    Rounding::same(12.0),
                                    pal.bg_input_track,
                                );
                            }
                            ui.painter().rect_stroke(
                                qr_box_rect,
                                Rounding::same(12.0),
                                Stroke::new(1.0_f32, pal.border),
                            );

                            ui.allocate_new_ui(
                                egui::UiBuilder::new().max_rect(qr_box_rect),
                                |ui| {
                                    ui.add_space(((metrics.qr_box_side - 118.0) * 0.5).max(12.0));
                                    let card_w =
                                        (metrics.qr_box_side - 36.0).min(196.0).max(148.0);
                                    let card_inner_w = (card_w - 28.0).max(120.0);
                                    let card_side_pad =
                                        ((qr_box_rect.width() - card_w) * 0.5).max(8.0);
                                    let base_spacing_x = ui.spacing().item_spacing.x;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 0.0;
                                        ui.add_space(card_side_pad);
                                        egui::Frame::none()
                                            .fill(pal.bg_elevated)
                                            .rounding(Rounding::same(12.0))
                                            .stroke(Stroke::new(1.0_f32, pal.border))
                                            .inner_margin(Margin::symmetric(14.0, 12.0))
                                            .show(ui, |ui| {
                                                ui.spacing_mut().item_spacing.x = base_spacing_x;
                                                ui.set_width(card_inner_w);
                                                ui.vertical_centered(|ui| {
                                                    let (badge_rect, _) = ui.allocate_exact_size(
                                                        Vec2::splat(28.0),
                                                        Sense::hover(),
                                                    );
                                                    ui.painter().circle_filled(
                                                        badge_rect.center(),
                                                        14.0,
                                                        pal.accent_online,
                                                    );
                                                    ui.painter().text(
                                                        badge_rect.center(),
                                                        egui::Align2::CENTER_CENTER,
                                                        lucide::CHECK,
                                                        FontId::proportional(14.0),
                                                        pal.primary_fg,
                                                    );
                                                    ui.add_space(6.0);
                                                    ui.label(
                                                        RichText::new("Đã quét mã QR")
                                                            .font(FontId::new(
                                                                13.0,
                                                                crate::gui::theme::font_family_semibold(),
                                                            ))
                                                            .color(pal.text_primary),
                                                    );
                                                    ui.add_space(3.0);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(format!(
                                                                "Bấm Đăng nhập trên điện thoại ({})",
                                                                self.qr_scanned_name
                                                            ))
                                                            .size(11.5)
                                                            .color(pal.text_secondary),
                                                        )
                                                        .wrap(),
                                                    );
                                                });
                                            });
                                    });
                                },
                            );

                            ui.add_space(12.0);
                            let other_btn = egui::Button::new(
                                RichText::new(format!("{}  Dùng mã QR khác", lucide::REFRESH))
                                    .size(13.0)
                                    .color(pal.text_primary),
                            )
                            .fill(pal.bg_input)
                            .stroke(Stroke::new(1.0_f32, pal.border))
                            .rounding(Rounding::same(8.0))
                            .min_size(Vec2::new(inner_w.min(220.0), 34.0));
                            if ui
                                .add_enabled(!self.login_in_progress, other_btn)
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .clicked()
                            {
                                request_new_qr = true;
                            }
                        }
                        QrVisualState::Loading | QrVisualState::Ready => {
                            let (rect, _) = ui.allocate_exact_size(
                                Vec2::splat(metrics.qr_box_side),
                                Sense::hover(),
                            );
                            ui.painter().rect_filled(
                                rect,
                                Rounding::same(12.0),
                                pal.bg_input_track,
                            );
                            ui.painter().rect_stroke(
                                rect,
                                Rounding::same(12.0),
                                Stroke::new(1.0_f32, pal.border),
                            );
                            draw_icon_refresh(
                                ui.painter(),
                                rect.center() - Vec2::new(0.0, 14.0),
                                18.0,
                                pal.text_muted,
                            );
                            ui.painter().text(
                                rect.center() + Vec2::new(0.0, 12.0),
                                egui::Align2::CENTER_CENTER,
                                "Đang tạo mã QR…",
                                FontId::proportional(13.0),
                                pal.text_secondary,
                            );

                            ui.add_space(12.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&self.qr_status)
                                        .color(pal.text_secondary)
                                        .size(12.5),
                                )
                                .wrap(),
                            );
                        }
                    }

                    if request_new_qr && !self.login_in_progress {
                        self.login_in_progress = true;
                        self.reset_qr_loading("Đang xin mã QR mới…");
                        if let Some(tx) = WORKER_TX.get() {
                            let _ = tx.send(WorkerCmd::RequestQr);
                        }
                    }
                });
            }
            LoginTab::Password => {
                let phone_id = Id::new("login_phone_input");
                let pass_id = Id::new("login_password_input");
                let phone_focused = ui.memory(|m| m.has_focus(phone_id));
                let pass_focused = ui.memory(|m| m.has_focus(pass_id));
                let mut submit_requested = false;

                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    ui.label(
                        RichText::new("Số điện thoại")
                            .font(FontId::new(12.5, crate::gui::theme::font_family_semibold()))
                            .color(pal.text_secondary),
                    );
                    ui.add_space(4.0);
                    crate::gui::theme::styled_input_frame(pal, phone_focused).show(ui, |ui| {
                        ui.add_sized(
                            [ui.available_width(), 22.0],
                            egui::TextEdit::singleline(&mut self.phone_input)
                                .id(phone_id)
                                .frame(false)
                                .hint_text("Ví dụ: 0912345678"),
                        );
                    });
                    ui.add_space(12.0);

                    ui.label(
                        RichText::new("Mật khẩu")
                            .font(FontId::new(12.5, crate::gui::theme::font_family_semibold()))
                            .color(pal.text_secondary),
                    );
                    ui.add_space(4.0);
                    let pass_resp =
                        crate::gui::theme::styled_input_frame(pal, pass_focused)
                            .show(ui, |ui| {
                                ui.add_sized(
                                    [ui.available_width(), 22.0],
                                    egui::TextEdit::singleline(&mut self.password_input)
                                        .id(pass_id)
                                        .frame(false)
                                        .password(true)
                                        .hint_text("Nhập mật khẩu Zalo"),
                                )
                            })
                            .inner;
                    if pass_resp.lost_focus()
                        && ui.input(|i| i.key_pressed(Key::Enter))
                        && !self.login_in_progress
                        && !self.phone_input.trim().is_empty()
                    {
                        submit_requested = true;
                    }
                    ui.add_space(14.0);

                    if !self.login_status_msg.is_empty() {
                        let (fill, stroke, text_col) = if self.login_in_progress {
                            (pal.bg_input_track, pal.border, pal.text_secondary)
                        } else {
                            (
                                pal.soft_tint(pal.danger),
                                pal.soft_stroke(pal.danger),
                                pal.danger_text,
                            )
                        };
                        egui::Frame::none()
                            .fill(fill)
                            .stroke(Stroke::new(1.0_f32, stroke))
                            .rounding(Rounding::same(8.0))
                            .inner_margin(Margin::symmetric(10.0, 8.0))
                            .show(ui, |ui| {
                                ui.set_width((inner_w - 20.0).max(100.0));
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&self.login_status_msg)
                                            .color(text_col)
                                            .size(12.5),
                                    )
                                    .wrap(),
                                );
                            });
                        ui.add_space(12.0);
                    }

                    let btn = egui::Button::new(
                        RichText::new(if self.login_in_progress {
                            "Đang đăng nhập…"
                        } else {
                            "Đăng nhập"
                        })
                        .color(pal.primary_fg)
                        .size(14.0)
                        .strong(),
                    )
                    .fill(pal.primary)
                    .rounding(Rounding::same(8.0))
                    .min_size(Vec2::new(inner_w, 38.0));

                    if ui
                        .add_enabled(!self.login_in_progress, btn)
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .clicked()
                    {
                        submit_requested = true;
                    }

                    ui.add_space(10.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new("Mẹo: Quét mã QR nhanh hơn và ổn định hơn trên máy mới.")
                                .size(11.5)
                                .color(pal.text_muted),
                        )
                        .wrap(),
                    );
                });

                if submit_requested {
                    self.login_in_progress = true;
                    self.login_status_msg = "Đang kết nối…".into();
                    if let Some(tx) = WORKER_TX.get() {
                        let _ = tx.send(WorkerCmd::LoginPassword {
                            phone: self.phone_input.clone(),
                            pass: self.password_input.clone(),
                        });
                    }
                }
            }
        }
    }

    fn reset_qr_loading(&mut self, status: impl Into<String>) {
        self.qr_texture = None;
        self.qr_blurred_texture = None;
        self.qr_state = QrVisualState::Loading;
        self.qr_scanned_name.clear();
        self.qr_expires_at_ui_time = None;
        self.qr_status = status.into();
    }

    /// Raise OS banners and the menu badge for messages received by an inactive account.
    fn handle_background_account_activity(
        &mut self,
        activity: crate::background_accounts::BackgroundActivity,
    ) {
        // The listener of an account that just became active may still flush one event.
        if activity.uin == self.user_uin {
            return;
        }
        // Mute state is evaluated per account by the listener; `settings.muted_threads` is the active account's and must not apply here.
        let unread = activity.incoming.max(1);
        let banners: Vec<(String, String)> = activity
            .banners
            .iter()
            .map(|b| {
                let background_hidden = self
                    .settings
                    .hidden_threads_by_uin
                    .get(&activity.uin)
                    .is_some_and(|set| set.contains(&b.thread_id));
                let background_preview_hidden = self
                    .settings
                    .preview_hidden_threads_by_uin
                    .get(&activity.uin)
                    .is_some_and(|set| set.contains(&b.thread_id));
                if background_hidden {
                    return ("ctdozlite".to_string(), PREVIEW_HIDDEN_BODY.to_string());
                }
                let raw_title = format!("{} → {}", b.title, activity.account_name);
                let body = if background_preview_hidden {
                    PREVIEW_HIDDEN_BODY
                } else {
                    b.body.as_str()
                };
                let (title, body, _) =
                    self.mask_notification_payload(&raw_title, body, None, unread);
                (title, body)
            })
            .collect();
        if banners.is_empty() {
            return;
        }
        *self
            .background_unread
            .entry(activity.uin.clone())
            .or_insert(0) += unread;
        if self.settings.enable_notifications
            && !self
                .settings
                .dnd_active_at(crate::login::unix_now())
        {
            if !self.remote && self.settings.play_notification_sound {
                crate::media::play_notification_chime();
            }
            match self.settings.tray_bubble_mode {
                TrayBubbleMode::Off => {}
                TrayBubbleMode::Simple => {
                    let total_unread = self.unread_counts.values().sum::<usize>()
                        + self.background_unread.values().sum::<usize>();
                    let simple_body = format_simple_tray_notification(total_unread);
                    #[cfg(target_os = "windows")]
                    if self.is_parked_in_windows_tray() {
                        self.notify_windows_tray_with_count("Bạn có tin nhắn mới", total_unread);
                        return;
                    }
                    #[cfg(target_os = "windows")]
                    {
                        self.incoming_popup = Some(IncomingPopupState::new(
                            String::new(),
                            "ctdozlite".to_string(),
                            simple_body,
                            None,
                            false,
                            total_unread,
                        ));
                    }
                    #[cfg(not(target_os = "windows"))]
                    crate::os_notify::notify("ctdozlite", &simple_body);
                }
                TrayBubbleMode::Full => {
                    #[cfg(target_os = "windows")]
                    if self.is_parked_in_windows_tray() {
                        self.notify_windows_tray();
                        return;
                    }
                    #[cfg(target_os = "windows")]
                    if let Some((title, body)) = banners.last().cloned() {
                        self.incoming_popup = Some(IncomingPopupState::new(
                            String::new(),
                            title,
                            body,
                            None,
                            false,
                            activity.incoming,
                        ));
                    }
                    #[cfg(not(target_os = "windows"))]
                    crate::os_notify::notify_chat_batch(&banners);
                }
            }
        }
    }

    /// Refresh the cached saved-credentials flag without running disk checks per frame.
    pub(crate) fn refresh_saved_credentials_cache(&mut self) {
        self.has_saved_credentials_cached =
            self.is_logged_in || crate::account_manager::has_any_saved_credentials();
    }

    /// Delete a saved account off the UI thread.
    ///
    /// `delete_saved_account` takes the credential-wipe mutex, the account process
    /// lock and rewrites the wipe generation file, so it must never run on the UI
    /// thread. The outcome comes back as an ordinary script toast (empty thread id),
    /// which also refreshes the cached saved-credentials flag.
    pub(super) fn spawn_saved_account_delete(&mut self, uin: String) {
        let tx = self.event_tx.clone();
        std::thread::spawn(move || {
            let message = match crate::account_manager::delete_saved_account(&uin) {
                Ok(()) => "✅ Đã xóa tài khoản đã lưu khỏi thiết bị.".to_string(),
                Err(error) => format!("⚠️ Không thể xóa hết dữ liệu tài khoản: {error}"),
            };
            let _ = tx.send(GuiEvent::ScriptToast {
                thread_id: String::new(),
                message,
            });
        });
    }

    /// Reload the saved accounts shown in the account menu.
    pub(crate) fn refresh_account_menu_accounts(&mut self) {
        self.account_menu_accounts = crate::account_manager::list_saved_accounts(&self.user_uin);
        for account in &mut self.account_menu_accounts {
            if account.uin == self.user_uin {
                if !self.user_name.trim().is_empty() {
                    account.display_name = crate::account_manager::account_label(
                        &account.uin,
                        &self.user_name,
                        &account.phone,
                    );
                }
                if let Some(avatar) = self.user_avatar.clone().filter(|a| !a.trim().is_empty()) {
                    account.avatar = Some(avatar);
                }
            }
        }
        self.has_saved_credentials_cached = self.is_logged_in
            || !self.account_menu_accounts.is_empty()
            || crate::account_manager::has_any_saved_credentials();
    }

    /// Propagate a contact's newest name/avatar into its thread row and cached group
    /// member entries, dropping textures pinned under an unchanged file key.
    fn apply_contact_identity(&mut self, uid: &str, name: &str, avatar: Option<&str>) {
        if uid.is_empty() {
            return;
        }
        let send2me_id = self.send2me_id.clone();
        if let Some(thread) = self.threads.iter_mut().find(|t| t.id == uid) {
            if !crate::chat::is_cloud_thread(thread, &send2me_id) {
                crate::chat::adopt_profile_thread_name(thread, name);
            }
            let old_avatar = thread.avatar.clone();
            if crate::chat::should_replace_avatar(thread.avatar.as_deref(), avatar)
                || crate::chat::avatar_url_is_fresher(thread.avatar.as_deref(), avatar)
            {
                thread.avatar = avatar.map(str::to_string);
            }
            invalidate_avatar_texture_for_fresher_url(
                AvatarTextureCaches {
                    textures: &mut self.sticker_textures,
                    texture_lru: &mut self.texture_lru,
                    last_frame_textures: &mut self.last_frame_textures,
                    pending_uploads: &mut self.pending_texture_uploads,
                    loading_stickers: &mut self.loading_stickers,
                    failed_stickers: &mut self.failed_stickers,
                },
                old_avatar.as_deref(),
                thread.avatar.as_deref(),
            );
        }
        for members in self.group_members_map.values_mut() {
            for member in members.iter_mut().filter(|m| m.id == uid) {
                if !name.trim().is_empty() {
                    member.name = name.to_string();
                }
                let old_avatar = member.avatar.clone();
                if crate::chat::should_replace_avatar(member.avatar.as_deref(), avatar)
                    || crate::chat::avatar_url_is_fresher(member.avatar.as_deref(), avatar)
                {
                    member.avatar = avatar.map(str::to_string);
                }
                invalidate_avatar_texture_for_fresher_url(
                    AvatarTextureCaches {
                    textures: &mut self.sticker_textures,
                    texture_lru: &mut self.texture_lru,
                    last_frame_textures: &mut self.last_frame_textures,
                    pending_uploads: &mut self.pending_texture_uploads,
                    loading_stickers: &mut self.loading_stickers,
                    failed_stickers: &mut self.failed_stickers,
                },
                    old_avatar.as_deref(),
                    member.avatar.as_deref(),
                );
            }
        }
    }

    /// Adopt a fetched social profile's newest name/avatar into thread and member surfaces.
    fn apply_social_profile_identity(&mut self, prof: &crate::feed::SocialUserProfile) {
        let uid = crate::feed::clean_feed_uid(&prof.uid);
        if uid.is_empty() {
            return;
        }
        let name = if crate::feed::is_placeholder_author_name(&prof.display_name, &uid) {
            prof.zalo_name.as_str()
        } else {
            prof.display_name.as_str()
        };
        let name = if crate::feed::is_placeholder_author_name(name, &uid) {
            ""
        } else {
            name
        };
        let avatar = Some(prof.avatar_url.as_str())
            .filter(|u| !u.trim().is_empty() && !u.ends_with("/default"));
        self.apply_contact_identity(&uid, name, avatar);
    }

    /// Switch the UI to another saved account without scanning a QR code again.
    pub(crate) fn switch_to_saved_account(&mut self, target_uin: String) {
        if self.account_switch_in_flight {
            return;
        }
        // The in-flight flag would make the viewer ignore the answering snapshot.
        if !self.remote {
            self.account_switch_in_flight = true;
            self.flush_group_note_pending();
        }
        self.status_msg = "Đang chuyển tài khoản…".into();
        if let Some(tx) = WORKER_TX.get() {
            let _ = tx.send(WorkerCmd::SwitchAccount { target_uin });
        }
    }

    /// Open the login screen to sign in one more account while keeping the current one.
    pub(crate) fn begin_add_account(&mut self) {
        // Remote gate (fix wave): refused before any snapshot/save/mutation.
        if self.remote {
            self.show_toast(REMOTE_ACCOUNT_GATE_MSG);
            return;
        }
        self.flush_group_note_pending();
        if let Err(e) = crate::account_manager::save_current_account_snapshot(&self.user_uin) {
            self.show_toast(format!("⚠️ Không lưu được phiên hiện tại: {e}"));
            self.pending_add_account_uin = None;
            return;
        }
        let prev_uin = self.user_uin.clone();
        self.settings.switch_account_preferences(
            Some(&prev_uin),
            "",
            crate::login::unix_now() as i64,
        );
        self.has_saved_credentials_cached = true;
        if !self.user_uin.is_empty() {
            self.pending_add_account_uin = Some(self.user_uin.clone());
        }
        self.reset_backup_ui();
        set_backup_media_scope("");
        self.image_viewer = None;
        self.image_print_modal = None;
        self.photo_editor_loading = None;
        self.is_logged_in = false;
        self.account_switch_in_flight = false;
        self.clear_map_cache_and_viewer();
        self.user_name.clear();
        self.user_uin.clear();
        crate::account_manager::set_active_uin("");
        self.active_account_epoch = crate::account_manager::account_epoch();
        self.settings.save();
        if let Ok(mut kt) = KNOWN_THREADS.lock() {
            *kt = (String::new(), 0, Vec::new());
        }
        if let Ok(mut watch) = VANISH_THREADS.lock() {
            *watch = (String::new(), 0, Vec::new());
        }
        self.reset_archived_chat_state(None);
        self.threads.clear();
        self.selected_thread_index = 0;
        self.local_history_request = None;
        self.local_history_failed = false;
        self.clear_pending_texture_uploads();
        self.reset_qr_loading("Đang xin mã QR mới…");
        self.login_tab = LoginTab::QrCode;
        self.login_in_progress = true;
        self.login_status_msg.clear();
        self.phone_input.clear();
        self.password_input.clear();
        self.reset_qr_loading("Đang xin mã QR mới…");
        self.status_msg = "Đang xin mã QR đăng nhập tài khoản mới…".into();
        if let Some(tx) = WORKER_TX.get() {
            let _ = tx.send(WorkerCmd::RequestQr);
        }
    }

    /// Leave the add-account login screen and return to the account used before.
    fn exit_add_account(&mut self) {
        // Remote gate: leaving add-account sends SwitchAccount, refused before any state mutation.
        if self.remote {
            self.show_toast(REMOTE_ACCOUNT_GATE_MSG);
            return;
        }
        let Some(prev_uin) = self.pending_add_account_uin.take() else {
            return;
        };
        self.login_in_progress = false;
        self.account_switch_in_flight = true;
        self.login_status_msg.clear();
        self.password_input.clear();
        self.status_msg = "Đã thoát thêm tài khoản".into();
        if let Some(tx) = WORKER_TX.get() {
            let _ = tx.send(WorkerCmd::SwitchAccount {
                target_uin: prev_uin,
            });
        }
    }

    fn show_toast(&mut self, msg: impl Into<String>) {
        let raw = msg.into();
        let mask = self.should_mask_notifications();
        let (text, _) = prepare_toast_payload(
            self.app_locked,
            self.app_lock_config.hide_notifications_when_locked,
            raw.clone(),
            None,
        );
        if !mask {
            self.status_msg = raw;
        }
        self.toast_notice = Some((text, std::time::Instant::now()));
        self.toast_reveal_path = None;
    }

    /// Toast with an "Mở thư mục" button that reveals `path` in the OS file manager.
    fn show_toast_with_reveal(&mut self, msg: impl Into<String>, path: String) {
        let (_, reveal) = prepare_toast_payload(
            self.app_locked,
            self.app_lock_config.hide_notifications_when_locked,
            String::new(),
            Some(path),
        );
        self.show_toast(msg);
        self.toast_reveal_path = reveal;
    }

    /// Append files to the composer queue, skipping duplicates and anything past the cap,
    /// then toast a summary. `truncated` counts files already dropped upstream.
    fn queue_attachments(
        &mut self,
        ctx: &egui::Context,
        items: Vec<attachments::PreparedAttachment>,
        truncated: usize,
    ) {
        self.queue_attachments_with_dims(ctx, items, truncated, None);
    }

    /// Queue attachments, keeping `dims_hint` for preview-less items (path-only clipboard images).
    fn queue_attachments_with_dims(
        &mut self,
        ctx: &egui::Context,
        items: Vec<attachments::PreparedAttachment>,
        truncated: usize,
        dims_hint: Option<(u32, u32)>,
    ) {
        let mut queued_paths: Vec<std::path::PathBuf> =
            self.pending_attachments.iter().map(|a| a.path.clone()).collect();
        let mut rejected = truncated;
        let mut added = 0usize;
        for item in items {
            let (n_added, n_rejected) = attachments::merge_into_queue(
                &mut queued_paths,
                vec![item.path.clone()],
                attachments::MAX_PENDING_ATTACHMENTS,
            );
            rejected += n_rejected;
            if n_added == 0 {
                continue;
            }
            added += 1;
            let (dims, thumb) = match item.preview {
                Some((w, h, col)) => {
                    let tex = ctx.load_texture(
                        format!("attach_preview_{}", item.path.display()),
                        col,
                        TextureOptions::LINEAR,
                    );
                    (Some((w, h)), Some(tex))
                }
                None => (dims_hint, None),
            };
            self.pending_attachments.push(attachments::PendingAttachment {
                path: item.path,
                dims,
                thumb,
            });
        }
        if added > 0 {
            self.composer_focus_pending = true;
        }
        let total = self.pending_attachments.len();
        let msg = match (added, rejected) {
            (0, 0) => "Không có tập tin mới để đính kèm".to_string(),
            (a, 0) => format!("Đã thêm {a} tệp ({total} đang chờ) — nhấn Enter để gửi"),
            (a, r) => format!(
                "Đã thêm {a} tệp, bỏ qua {r} tệp vì vượt giới hạn {} tệp",
                attachments::MAX_PENDING_ATTACHMENTS
            ),
        };
        self.show_toast(msg);
    }

    /// Queue whatever the clipboard holds: copied files first (decoded on the worker),
    /// otherwise an image read on the worker. Returns `false` when there is nothing attachable.
    fn paste_clipboard_attachments(&mut self, ctx: &egui::Context) -> bool {
        let files = attachments::read_clipboard_file_list();
        if !files.is_empty() {
            if let Some(tx) = WORKER_TX.get() {
                let _ = tx.send(WorkerCmd::PrepareAttachments { paths: files });
            }
            return true;
        }
        let has_text_paste = ctx.input(|i| {
            i.events
                .iter()
                .any(|e| matches!(e, egui::Event::Paste(s) if !s.is_empty()))
        });
        if has_text_paste {
            return false;
        }
        if let Some(tx) = WORKER_TX.get() {
            return tx.send(WorkerCmd::ReadClipboardImage).is_ok();
        }
        false
    }

    /// Queue an image already decoded on the UI thread (raw clipboard bitmap, screenshot).
    fn queue_decoded_image(
        &mut self,
        ctx: &egui::Context,
        path: std::path::PathBuf,
        width: u32,
        height: u32,
        image: egui::ColorImage,
    ) {
        self.queue_attachments(
            ctx,
            vec![attachments::PreparedAttachment {
                path,
                preview: Some((width, height, image)),
            }],
            0,
        );
    }
}

fn settings_default_animation_speed() -> f32 {
    1.0
}

fn default_scroll_speed() -> f32 {
    2.2
}

/// Decide whether the dark palette should be used for a settings `theme_mode`.
///
/// `"light"` and `"dark"` force the choice. `"system"` prefers the theme egui
/// received from the windowing backend; when that backend reports no theme, the
/// OS is queried instead (see `detect_system_dark_mode`).
pub fn resolve_dark_mode(theme_mode: &str, ctx: &egui::Context) -> bool {
    resolve_dark_mode_with_os(theme_mode, ctx, detect_system_dark_mode)
}

/// [`resolve_dark_mode`] with the OS detector injected, so the "no egui theme"
/// fallback can be asserted without reading the real desktop settings.
pub fn resolve_dark_mode_with_os(
    theme_mode: &str,
    ctx: &egui::Context,
    os_dark_mode: impl FnOnce() -> Option<bool>,
) -> bool {
    match theme_mode {
        "light" => false,
        "system" => match ctx.input(|i| i.raw.system_theme) {
            Some(sys) => sys == egui::Theme::Dark,
            None => os_dark_mode().unwrap_or(true),
        },
        _ => true,
    }
}

/// Resolve the OS dark-mode preference when egui/winit supplied no
/// `system_theme`. winit never reports a theme on Linux, so the GNOME settings
/// are consulted there; other platforms keep their existing behaviour.
pub(super) fn detect_system_dark_mode() -> Option<bool> {
    #[cfg(target_os = "windows")]
    {
        detect_windows_os_dark_mode()
    }
    #[cfg(target_os = "linux")]
    {
        crate::os_theme::system_dark_mode()
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        None
    }
}

#[cfg(target_os = "windows")]
fn detect_windows_os_dark_mode() -> Option<bool> {
    /// Query HKCU\...\Personalize\AppsUseLightTheme without extra crate deps (0 = dark, 1 = light).
    type Hkey = isize;
    const HKEY_CURRENT_USER: Hkey = -0x7FFF_FFFF_isize; // 0x80000001
    const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            hkey: Hkey,
            lpSubKey: *const u16,
            lpValue: *const u16,
            dwFlags: u32,
            pdwType: *mut u32,
            pvData: *mut core::ffi::c_void,
            pcbData: *mut u32,
        ) -> i32;
    }
    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let val_name = to_wide("AppsUseLightTheme");
    let mut val: u32 = 1;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    // SAFETY: Stack pointers (`val`, `size`) and null-terminated UTF-16 buffers stay valid across synchronous Win32 API call.
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            val_name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut val as *mut u32).cast(),
            &mut size,
        )
    };
    if rc == 0 {
        Some(val == 0)
    } else {
        None
    }
}

/// Advance a thread's local read-point monotonically using visible numeric IDs,
/// falling back to the last non-empty message ID when no numeric ID exists.
pub(crate) fn advance_thread_read_point(thread: &mut Thread) -> Option<String> {
    let before = thread.unread.last_seen_id.clone();
    thread.unread.read_visible(&thread.messages);
    if thread.unread.last_seen_id.is_none() {
        if let Some(last_id) = thread
            .messages
            .iter()
            .rev()
            .find_map(|m| (!m.id.is_empty()).then(|| m.id.clone()))
        {
            thread.unread.last_seen_id = Some(last_id);
        }
    }
    if thread.unread.last_seen_id.is_some() {
        thread.unread.last_seen_id.clone()
    } else {
        before
    }
}

/// Filter incoming unread messages added to an existing thread after `merge_thread_into`.
///
/// Ignores outgoing/system messages, messages already present before merge, older backfilled
/// messages (`ts < old_max_ts`), non-orderable IDs when a read-point exists, and anything
/// at or behind `seen` (#146).
fn collect_fresh_incoming_unread<'a>(
    messages: &'a [ChatMessage],
    seen: &str,
    old_ids: &HashSet<String>,
    old_max_ts: i64,
) -> Vec<&'a ChatMessage> {
    messages
        .iter()
        .filter(|m| {
            if m.is_outgoing
                || m.kind == crate::message_model::MessageKind::System
                || !m.unread_policy.counts_unread()
            {
                return false;
            }
            if m.id.is_empty() || old_ids.contains(&m.id) {
                return false;
            }
            if old_max_ts > 0 && m.ts < old_max_ts {
                return false;
            }
            if seen.is_empty() {
                old_max_ts > 0 && m.ts > old_max_ts
            } else {
                crate::unread::compare_ids(&m.id, seen) == Some(std::cmp::Ordering::Greater)
            }
        })
        .collect()
}

fn tray_unread_message(message: &ChatMessage, seen: &str) -> bool {
    !message.id.is_empty()
        && !message.is_outgoing
        && message.kind != crate::message_model::MessageKind::System
        && message.unread_policy.counts_unread()
        && (seen.is_empty()
            || crate::unread::compare_ids(&message.id, seen) == Some(std::cmp::Ordering::Greater))
}

/// Message alerts already requested during the current stay in the tray.
#[cfg(any(windows, test))]
#[derive(Default)]
struct TrayMessageAlerts {
    delivered: HashSet<(String, String, String)>,
}

#[cfg(any(windows, test))]
impl TrayMessageAlerts {
    fn record(
        &mut self,
        account: &str,
        thread: &str,
        messages: &[ChatMessage],
        seen: &str,
        since_ms: i64,
    ) -> bool {
        let mut should_alert = false;
        for message in messages.iter().filter(|message| {
            tray_unread_message(message, seen)
                && crate::clock::normalize_ts_ms(message.ts) >= since_ms
        }) {
            should_alert |= self.delivered.insert((
                account.to_owned(),
                thread.to_owned(),
                message.id.clone(),
            ));
        }
        should_alert
    }
}

/// Count incoming messages newer than each thread's read-point.
///
/// Threads without a read-point, and message ids that cannot be ordered against it,
/// count as read: a freshly loaded history must not light up as unread (#1445).
fn unread_counts_from_read_points(threads: &[Thread]) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for thread in threads {
        let Some(seen) = thread.unread.last_seen_id.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let unread = thread
            .messages
            .iter()
            .filter(|m| {
                !m.is_outgoing
                    && crate::unread::compare_ids(&m.id, seen)
                        == Some(std::cmp::Ordering::Greater)
            })
            .count();
        if unread > 0 {
            counts.insert(thread.id.clone(), unread);
        }
    }
    counts
}


#[cfg(any(windows, test))]
pub fn tray_notification_body(mask_notifications: bool, body: &str) -> &str {
    if mask_notifications {
        "Bạn có thông báo mới"
    } else {
        body
    }
}

impl ZaloGuiApp {
    #[cfg(windows)]
    fn notify_windows_tray(&self) {
        self.notify_windows_tray_with_body("Bạn có tin nhắn mới");
    }

    /// Show a Windows tray balloon while leaving sound preference to the application chime.
    #[cfg(windows)]
    fn notify_windows_tray_with_body(&self, body: &str) {
        self.notify_windows_tray_with_count(body, self.unread_counts.values().sum());
    }

    /// Show a Windows tray balloon with an explicit unread count for Simple mode.
    #[cfg(windows)]
    fn notify_windows_tray_with_count(&self, body: &str, unread_count: usize) {
        if self.settings.tray_bubble_mode == TrayBubbleMode::Off {
            if let Some(tray) = &self.windows_tray {
                tray.clear_alert_thread();
            }
            return;
        }
        if let Some(tray) = &self.windows_tray {
            let effective = if self.settings.tray_bubble_mode == TrayBubbleMode::Simple {
                format_simple_tray_notification(unread_count)
            } else {
                tray_notification_body(self.should_mask_notifications(), body).to_string()
            };
            if !tray.notify(&effective) {
                eprintln!("Windows did not accept the tray notification");
            }
        }
    }

    fn is_parked_in_windows_tray(&self) -> bool {
        #[cfg(windows)]
        {
            self.windows_tray.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    #[cfg(windows)]
    fn restore_windows_tray(&mut self, ctx: &egui::Context) {
        if let Some(tray) = self.windows_tray.take() {
            tray.restore_window();
            if self.app_locked {
                self.app_lock_ui.focus_requested = true;
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            ensure_cjk_font(ctx, thread_texts(&self.threads));
        }
    }

    #[cfg(windows)]
    fn update_windows_close(&mut self, ctx: &egui::Context) {
        use windows_tray::Action;
        let action = self
            .windows_tray
            .as_ref()
            .and_then(windows_tray::Tray::take_action);
        match action {
            Some(Action::Open) if !self.allow_quit => self.restore_windows_tray(ctx),
            Some(Action::ExplorerRestarted)
                if !self.allow_quit
                    && !self.windows_tray.as_ref().is_some_and(windows_tray::Tray::register) =>
            {
                self.restore_windows_tray(ctx);
                self.show_toast("Không thể khôi phục biểu tượng khay hệ thống.");
            }
            _ => {}
        }
        if crate::single_instance::take_show_request()
            && !self.allow_quit
            && action != Some(Action::Quit)
        {
            if self.windows_tray.is_some() {
                self.restore_windows_tray(ctx);
            } else {
                if self.app_locked {
                    self.app_lock_ui.focus_requested = true;
                }
                leave_background_mode(ctx);
            }
        }

        let (close_requested, ctrl_q, now_ui) = ctx.input(|i| {
            (
                i.viewport().close_requested(),
                shortcut_pressed(i, ShortcutId::Quit),
                i.time,
            )
        });
        let quit = self.allow_quit || action == Some(Action::Quit) || ctrl_q;
        if close_requested && !self.windows_quit_ready {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if !self.windows_quit_ready && (quit || close_requested) {
            match windows_close_action(quit, self.settings.close_to_tray, self.active_call.is_some())
            {
                WindowsCloseAction::Quit => self.begin_windows_quit(ctx),
                WindowsCloseAction::Minimize => {
                    self.try_trigger_lock(ctx);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
                WindowsCloseAction::Park if self.windows_tray.is_none() => {
                    let hwnd = self.resolve_windows_hwnd();
                    match windows_tray::Tray::new(ctx, hwnd) {
                        Ok(tray) => {
                            self.windows_tray = Some(tray);
                            self.incoming_popup = None;
                            self.try_trigger_lock(ctx);
                        }
                        Err(err) => {
                            crate::logger::log_error("gui::windows_tray", &err.to_string());
                            eprintln!("Could not create Windows tray icon: {err}");
                            self.show_toast("Không thể tạo biểu tượng khay hệ thống.");
                        }
                    }
                }
                WindowsCloseAction::Park => {}
            }
        }
        if self
            .windows_quit_deadline_secs
            .is_some_and(|deadline| now_ui >= deadline)
        {
            self.finish_windows_quit(ctx);
        }
    }

    /// Begin Windows app shutdown with best-effort call cleanup and bounded settings flush.
    #[cfg(windows)]
    fn begin_windows_quit(&mut self, ctx: &egui::Context) {
        if self.windows_quit_deadline_secs.is_some() {
            return;
        }
        self.allow_quit = true;
        if let Some(tx) = WORKER_TX.get() {
            let _ = tx.send(WorkerCmd::EndCall);
        }
        self.apply_pending_window_geometry();
        self.settings.save();
        if worker::flush_app_settings() {
            let timeout_secs = 2.0_f64;
            let now_ui = ctx.input(|i| i.time);
            self.windows_quit_deadline_secs = Some(now_ui + timeout_secs);
            ctx.request_repaint_after(Duration::from_secs_f64(timeout_secs));
        } else {
            self.finish_windows_quit(ctx);
        }
    }

    #[cfg(windows)]
    fn finish_windows_quit(&mut self, ctx: &egui::Context) {
        self.windows_quit_deadline_secs = None;
        self.windows_quit_ready = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        ctx.request_repaint();
    }

    /// Closing the window hides it to the tray (or macOS Dock) instead of quitting when enabled.
    fn hides_to_tray(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            // winit cannot hide a window on Wayland (set_visible is a no-op), so X must quit there.
            self.settings.close_to_tray
                && self.tray.is_some()
                && tray::host_online()
                && !crate::background::on_wayland()
        }
        #[cfg(windows)]
        {
            self.settings.close_to_tray && self.active_call.is_none()
        }
        #[cfg(target_os = "macos")]
        {
            self.settings.close_to_tray
        }
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        {
            false
        }
    }

    /// A pending "Thoát" from the tray menu.
    #[cfg(not(windows))]
    fn take_tray_quit_request(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            tray::take_quit_request()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
}


#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
pub enum WindowsCloseAction {
    Quit,
    Minimize,
    Park,
}

#[cfg(any(windows, test))]
pub fn windows_close_action(quit: bool, close_to_tray: bool, active_call: bool) -> WindowsCloseAction {
    if quit || !close_to_tray {
        WindowsCloseAction::Quit
    } else if active_call {
        WindowsCloseAction::Minimize
    } else {
        WindowsCloseAction::Park
    }
}

#[cfg(test)]
mod tray_bubble_tests {
    use super::*;

    #[test]
    fn tray_bubble_mode_serde_roundtrip() {
        for (mode, expected) in [
            (TrayBubbleMode::Full, "\"full\""),
            (TrayBubbleMode::Simple, "\"simple\""),
            (TrayBubbleMode::Off, "\"off\""),
        ] {
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, expected);
            let parsed: TrayBubbleMode = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, mode);
        }
    }

    #[test]
    fn simple_tray_notification_formats_unread_count() {
        assert_eq!(format_simple_tray_notification(0), "Có 1 tin nhắn mới");
        assert_eq!(format_simple_tray_notification(1), "Có 1 tin nhắn mới");
        assert_eq!(format_simple_tray_notification(5), "Có 5 tin nhắn mới");
    }

    #[test]
    fn windows_tray_tip_reports_live_unread() {
        assert_eq!(windows_tray_tip(0), "ctdozlite");
        assert_eq!(windows_tray_tip(1), "ctdozlite — 1 tin chưa đọc");
        assert_eq!(windows_tray_tip(42), "ctdozlite — 42 tin chưa đọc");
    }

    #[test]
    fn app_settings_tray_defaults_and_roundtrip() {
        let legacy: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(legacy.close_to_tray);
        assert_eq!(legacy.tray_bubble_mode, TrayBubbleMode::Full);

        let custom = AppSettings {
            close_to_tray: false,
            tray_bubble_mode: TrayBubbleMode::Simple,
            ..AppSettings::default()
        };
        let raw = serde_json::to_string(&custom).unwrap();
        let parsed: AppSettings = serde_json::from_str(&raw).unwrap();
        assert!(!parsed.close_to_tray);
        assert_eq!(parsed.tray_bubble_mode, TrayBubbleMode::Simple);
    }

    #[test]
    fn push_thread_chat_notification_respects_tray_bubble_mode() {
        let thread = Thread {
            id: "thread-1".into(),
            name: "Alice".into(),
            ..Default::default()
        };
        let textures = HashMap::new();
        let mut loading = HashSet::new();
        let failed = HashMap::new();

        // Off mode suppresses popup and banner.
        let mut popup = None;
        let mut banners = Vec::new();
        push_thread_chat_notification(
            &thread,
            "Alice",
            "Secret text",
            3,
            false,
            false,
            TrayBubbleMode::Off,
            &textures,
            &mut loading,
            &failed,
            &mut popup,
            &mut banners,
        );
        assert!(popup.is_none());
        assert!(banners.is_empty());

        // Simple mode hides sender/content and reports only the count.
        let mut popup = None;
        let mut banners = Vec::new();
        push_thread_chat_notification(
            &thread,
            "Alice",
            "Secret text",
            3,
            false,
            false,
            TrayBubbleMode::Simple,
            &textures,
            &mut loading,
            &failed,
            &mut popup,
            &mut banners,
        );
        let p = popup.expect("simple mode should populate popup");
        assert_eq!(p.sender_name, "ctdozlite");
        assert_eq!(p.preview_text, "Có 3 tin nhắn mới");
        assert_eq!(
            banners,
            vec![(
                "ctdozlite".to_string(),
                "Có 3 tin nhắn mới".to_string(),
                Some("thread-1".to_string())
            )]
        );

        // Full mode preserves sender and preview text.
        let mut popup = None;
        let mut banners = Vec::new();
        push_thread_chat_notification(
            &thread,
            "Alice",
            "Xin chào",
            2,
            false,
            false,
            TrayBubbleMode::Full,
            &textures,
            &mut loading,
            &failed,
            &mut popup,
            &mut banners,
        );
        let p = popup.expect("full mode should populate popup");
        assert_eq!(p.sender_name, "Alice");
        assert!(p.preview_text.contains("Xin chào"));
        assert_eq!(banners.len(), 1);
        assert_eq!(banners[0].2, Some("thread-1".to_string()));
    }

    #[test]
    fn preview_hidden_banner_shows_name_hides_text_keeps_tag() {
        let thread = Thread {
            id: "thread-9".into(),
            name: "Alice".into(),
            ..Default::default()
        };
        let textures = HashMap::new();
        let mut loading = HashSet::new();
        let failed = HashMap::new();

        let mut popup = None;
        let mut banners = Vec::new();
        push_thread_chat_notification(
            &thread,
            "Alice",
            "Secret text",
            1,
            false,
            true,
            TrayBubbleMode::Full,
            &textures,
            &mut loading,
            &failed,
            &mut popup,
            &mut banners,
        );
        let p = popup.expect("preview-hidden popup");
        assert_eq!(p.thread_id, "thread-9");
        assert_eq!(p.sender_name, "Alice");
        assert_eq!(p.preview_text, PREVIEW_HIDDEN_BODY);
        assert!(!p.preview_text.contains("Secret"));
        assert_eq!(
            banners,
            vec![(
                "Alice".to_string(),
                PREVIEW_HIDDEN_BODY.to_string(),
                Some("thread-9".to_string())
            )]
        );

        let (title, body, tag) =
            chat_banner_payload("Alice", "Secret text", "thread-9", true, true);
        assert_eq!(title, "ctdozlite");
        assert_eq!(body, PREVIEW_HIDDEN_BODY);
        assert_eq!(tag, Some("thread-9".to_string()));
    }

    #[test]
    fn reaction_payloads_carry_thread_tags() {
        let reactions: Vec<(String, String, Option<String>, bool, String)> = vec![
            (
                "t1".to_string(),
                "Alice".to_string(),
                None,
                false,
                "hi".to_string(),
            ),
            (
                "t2".to_string(),
                "Bob".to_string(),
                None,
                false,
                "yo".to_string(),
            ),
        ];
        let plain = reaction_os_notify_payloads(false, &reactions);
        assert_eq!(plain.len(), 2);
        assert_eq!(plain[0].2.as_deref(), Some("t1"));
        assert_eq!(plain[1].2.as_deref(), Some("t2"));
        let masked = reaction_os_notify_payloads(true, &reactions);
        assert_eq!(masked.len(), 1);
        assert_eq!(masked[0].2.as_deref(), Some("t1"));
        assert!(!masked[0].1.contains("hi"));
    }

    #[test]
    fn dnd_presets_and_expiry() {
        let now = 1_800_000_000;
        assert_eq!(compute_dnd_until(DndPreset::None, now), 0);
        assert_eq!(compute_dnd_until(DndPreset::OneHour, now), now + 3600);
        assert_eq!(compute_dnd_until(DndPreset::FourHours, now), now + 14_400);

        let until_8am = compute_dnd_until(DndPreset::Until8Am, now);
        assert!(until_8am > now && until_8am <= now + 90_000);
        {
            use chrono::{Timelike, TimeZone};
            let dt = chrono::Local
                .timestamp_opt(until_8am, 0)
                .single()
                .expect("8AM target resolves locally");
            assert_eq!(dt.hour(), 8);
            assert_eq!(dt.minute(), 0);
            assert_eq!(dt.second(), 0);
        }

        let mut settings = AppSettings::default();
        assert!(!settings.dnd_active_at(now));
        settings.dnd_until = now + 60;
        assert!(settings.dnd_active_at(now));
        assert!(!settings.normalize_dnd_at(now));
        assert!(settings.normalize_dnd_at(now + 60));
        assert_eq!(settings.dnd_until, 0);
    }

    #[test]
    fn build_daemon_prefs_unions_explicit_preview_and_locked_hidden() {
        let mut settings = AppSettings::default();
        settings.preview_hidden_threads.insert("explicit-only".to_string());
        settings.hidden_threads.insert("hidden-locked".to_string());
        settings.hidden_threads.insert("hidden-unlocked".to_string());
        let unlocked: HashSet<String> = HashSet::from(["hidden-unlocked".to_string()]);
        let prefs = ZaloGuiApp::build_prefs_from(&settings, &unlocked, false, false);
        assert!(
            prefs
                .preview_hidden_threads
                .contains("explicit-only"),
            "an explicit-only preview thread reaches the daemon preview set"
        );
        assert!(prefs.preview_hidden_threads.contains("hidden-locked"));
        assert!(
            !prefs.preview_hidden_threads.contains("hidden-unlocked"),
            "an unlocked hidden thread leaves the preview set"
        );
        assert!(prefs.hidden_threads.contains("hidden-locked"));
    }

    #[test]
    fn preview_hidden_and_dnd_settings_roundtrip() {
        let legacy: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(legacy.preview_hidden_threads.is_empty());
        assert_eq!(legacy.dnd_until, 0);

        let mut custom = AppSettings::default();
        custom.preview_hidden_threads.insert("thread-1".to_string());
        custom.dnd_until = 1_900_000_000;
        let raw = serde_json::to_string(&custom).unwrap();
        let parsed: AppSettings = serde_json::from_str(&raw).unwrap();
        assert!(parsed.preview_hidden_threads.contains("thread-1"));
        assert_eq!(parsed.dnd_until, 1_900_000_000);
    }
}

#[cfg(test)]
mod shortcut_registry_tests {
    use super::*;

    #[test]
    fn every_registered_shortcut_has_keys_and_a_label() {
        for spec in SHORTCUT_REGISTRY {
            assert!(!spec.chords.is_empty(), "{:?}", spec.id);
            assert!(!spec.label.is_empty(), "{:?}", spec.id);
        }
    }

    #[test]
    fn registry_ids_are_unique() {
        for (i, a) in SHORTCUT_REGISTRY.iter().enumerate() {
            for b in &SHORTCUT_REGISTRY[i + 1..] {
                assert_ne!(a.id, b.id);
            }
        }
    }

    #[test]
    fn quit_chord_displays_its_key() {
        let quit = shortcut_spec(ShortcutId::Quit).expect("quit registered");
        assert!(quit.chords[0].display().ends_with('Q'));
    }

    #[test]
    fn server_error_code_parses_fixtures() {
        assert_eq!(server_error_code("server error 600: gone"), Some(600));
        assert_eq!(server_error_code("server error -102"), Some(-102));
        assert_eq!(server_error_code("server error 429: chậm"), Some(429));
        assert_eq!(server_error_code("server error 500"), Some(500));
        assert_eq!(server_error_code("server error abc"), None);
        assert_eq!(server_error_code("server error "), None);
        assert_eq!(server_error_code("lỗi mạng"), None);
        assert_eq!(server_error_code(""), None);
    }

    #[test]
    fn recall_failure_text_known_and_unknown_codes() {
        let expired = "phiên đăng nhập đã hết hạn, vui lòng đăng nhập lại";
        assert_eq!(recall_failure_text("server error 600: gone"), expired);
        assert_eq!(recall_failure_text("server error -102"), expired);
        assert_eq!(
            recall_failure_text("chưa đăng nhập"),
            expired
        );
        assert_eq!(
            recall_failure_text("server error 429: slow down"),
            "thao tác quá nhanh, vui lòng thử lại sau ít giây"
        );
        assert_eq!(
            recall_failure_text("server error 500: boom"),
            "máy chủ đã từ chối (mã 500), vui lòng thử lại sau"
        );
        assert_eq!(
            recall_failure_text("server error abc"),
            "không thu hồi được tin nhắn này, vui lòng thử lại sau"
        );
        assert_eq!(
            recall_failure_text("lỗi không xác định"),
            "không thu hồi được tin nhắn này, vui lòng thử lại sau"
        );
    }

    #[test]
    fn pin_flag_after_result_covers_optimistic_and_remote_paths() {
        assert!(pin_flag_after_result(false, true, false));
        assert!(!pin_flag_after_result(true, false, false));
        assert!(!pin_flag_after_result(true, true, true));
        assert!(pin_flag_after_result(false, false, true));
        assert!(!pin_flag_after_result(false, true, true));
        assert!(pin_flag_after_result(true, false, true));
    }

    #[test]
    fn forward_failure_text_known_and_unknown_codes() {
        let expired = "phiên đăng nhập đã hết hạn, vui lòng đăng nhập lại";
        assert_eq!(forward_failure_text("server error 600"), expired);
        assert_eq!(forward_failure_text("server error -102: gone"), expired);
        assert_eq!(
            forward_failure_text("chưa đăng nhập"),
            expired
        );
        assert_eq!(
            forward_failure_text("server error 429"),
            "thao tác quá nhanh, vui lòng thử lại sau ít giây"
        );
        assert_eq!(
            forward_failure_text("server error 403"),
            "máy chủ đã từ chối (mã 403), vui lòng thử lại sau"
        );
        assert_eq!(
            forward_failure_text("không xác định"),
            "không chuyển tiếp được tin nhắn này, vui lòng thử lại sau"
        );
    }
}

#[cfg(test)]
mod avatar_freshness_tests {
    use super::*;

    const AVATAR_V1: &str = "https://avatar.example.com/p/abc123456789.jpg?time=100&key=a";
    const AVATAR_V2: &str = "https://avatar.example.com/p/abc123456789.jpg?time=200&key=b";

    #[test]
    fn avatar_texture_key_hashes_the_file_key_not_the_token() {
        let k1 = avatar_texture_key(Some(AVATAR_V1)).expect("key");
        let k2 = avatar_texture_key(Some(AVATAR_V2)).expect("key");
        assert_eq!(k1, k2, "one file shares one texture key");
        assert!(k1.starts_with("avt_"));
        assert_eq!(avatar_texture_key(None), None);
        assert_eq!(
            avatar_texture_key(Some("https://cdn.example.com/default")),
            None
        );
    }

    #[test]
    fn avatar_viewer_target_reuses_the_paint_texture_key() {
        let key = avatar_texture_key(Some(AVATAR_V1)).expect("key");
        assert_eq!(
            avatar_viewer_target(Some(AVATAR_V1)),
            Some((key, AVATAR_V1.to_string()))
        );
        assert_eq!(avatar_viewer_target(Some("multi:An|https://x/y.jpg")), None);
        assert_eq!(
            avatar_viewer_target(Some("https://cdn.example.com/default")),
            None
        );
        assert_eq!(avatar_viewer_target(Some("local:///tmp/a.png")), None);
        assert_eq!(avatar_viewer_target(None), None);
    }

    #[test]
    fn fresher_url_drops_texture_retry_and_pending_upload() {
        let key = avatar_texture_key(Some(AVATAR_V2)).expect("key");
        let mut textures: HashMap<String, ()> = HashMap::new();
        textures.insert(key.clone(), ());
        let mut lru = crate::media_resources::ResourceLru::new(1024);
        lru.insert(key.clone(), 10);
        let mut last_frame = HashSet::from([key.clone()]);
        let mut pending: VecDeque<(String, PendingTextureUpload)> = VecDeque::new();
        pending.push_back((
            key.clone(),
            PendingTextureUpload {
                image: egui::ColorImage::default(),
                backup: None,
            },
        ));
        let mut loading = HashSet::from([key.clone()]);
        let mut failed = HashMap::from([(
            key.clone(),
            (MAX_STICKER_FETCH_ATTEMPTS, std::time::Instant::now()),
        )]);

        assert!(invalidate_avatar_texture_for_fresher_url(
            AvatarTextureCaches {
                textures: &mut textures,
                texture_lru: &mut lru,
                last_frame_textures: &mut last_frame,
                pending_uploads: &mut pending,
                loading_stickers: &mut loading,
                failed_stickers: &mut failed,
            },
            Some(AVATAR_V1),
            Some(AVATAR_V2),
        ));
        assert!(textures.is_empty());
        assert_eq!(lru.used(), 0);
        assert!(!last_frame.contains(&key));
        assert!(pending.is_empty());
        assert!(!loading.contains(&key));
        assert!(!failed.contains_key(&key));

        assert!(!invalidate_avatar_texture_for_fresher_url(
            AvatarTextureCaches {
                textures: &mut textures,
                texture_lru: &mut lru,
                last_frame_textures: &mut last_frame,
                pending_uploads: &mut pending,
                loading_stickers: &mut loading,
                failed_stickers: &mut failed,
            },
            Some(AVATAR_V2),
            Some(AVATAR_V1),
        ));
}
}
/// Call-video starvation and call-toggle settings defaults.
#[cfg(test)]
mod call_video_tests {
    use super::*;

    /// A silent stream is reported once, then deduped until a fresh unit arrives.
    #[test]
    fn starved_stream_reported_once_per_episode() {
        let mut idle_ticks = HashMap::new();
        idle_ticks.insert("call_remote_video".to_string(), CALL_VIDEO_AU_STARVATION_TICKS);
        let mut cleared = HashSet::new();
        assert!(starved_stream_keys(&idle_ticks, &mut cleared, CALL_VIDEO_AU_STARVATION_TICKS).is_empty());
        idle_ticks.insert(
            "call_remote_video".to_string(),
            CALL_VIDEO_AU_STARVATION_TICKS + 1,
        );
        assert_eq!(
            starved_stream_keys(&idle_ticks, &mut cleared, CALL_VIDEO_AU_STARVATION_TICKS),
            vec!["call_remote_video".to_string()]
        );
        assert!(
            starved_stream_keys(&idle_ticks, &mut cleared, CALL_VIDEO_AU_STARVATION_TICKS).is_empty(),
            "second check dedupes by key presence"
        );
    }

    /// Units on one stream advance a silent peer on every iteration while
    /// resetting only the receiving stream.
    #[test]
    fn silent_stream_advances_while_peer_receives() {
        let mut idle_ticks: HashMap<String, u32> = HashMap::new();
        idle_ticks.insert("call_remote_video_a".to_string(), 0);
        idle_ticks.insert("call_remote_video_b".to_string(), 0);
        for _ in 0..=CALL_VIDEO_AU_STARVATION_TICKS {
            advance_stream_idle_ticks(&mut idle_ticks, Some("call_remote_video_a"));
        }
        assert_eq!(idle_ticks["call_remote_video_a"], 0);
        let mut cleared = HashSet::new();
        assert_eq!(
            starved_stream_keys(&idle_ticks, &mut cleared, CALL_VIDEO_AU_STARVATION_TICKS),
            vec!["call_remote_video_b".to_string()]
        );
    }

    /// Legacy settings without the call toggles keep both off; APM stages default on.
    #[test]
    fn call_toggles_default_off_in_legacy_settings() {
        let legacy: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(!legacy.call_noise_suppression_enabled);
        assert!(!legacy.call_adaptation_enabled);
        assert!(legacy.call_aec_enabled);
        assert!(legacy.call_agc_enabled);
    }

    /// Call-end cleanup drops the dynamic leg namespace as well as the fixed keys.
    #[test]
    fn call_video_cleanup_drops_leg_namespaced_textures() {
        let mut textures: HashMap<String, ()> = HashMap::from([
            ("call_remote_video".to_string(), ()),
            ("call_remote_video_1".to_string(), ()),
            ("call_remote_video_leg_1".to_string(), ()),
            ("call_local_video".to_string(), ()),
            ("sticker".to_string(), ()),
        ]);
        let mut lru = crate::media_resources::ResourceLru::new(1024);
        for key in textures.keys() {
            lru.insert(key.clone(), 10);
        }
        let mut last_frame: HashSet<String> = textures.keys().cloned().collect();
        clear_call_video_textures(&mut textures, &mut lru, &mut last_frame, false);
        assert!(!textures.contains_key("call_remote_video"));
        assert!(!textures.contains_key("call_remote_video_1"));
        assert!(!textures.contains_key("call_remote_video_leg_1"));
        assert!(
            textures.contains_key("call_local_video"),
            "local preview survives without include_local"
        );
        assert!(textures.contains_key("sticker"));
        assert_eq!(lru.used(), 20);
    }
}

#[cfg(test)]
mod doc_preview_pages_tests {
    use super::*;

    #[test]
    fn heap_bytes_counts_pixels_png_and_slots() {
        let pages = DocPreviewPages {
            total: 2,
            pages: vec![
                Some(DocPreviewPageImage {
                    image: egui::ColorImage::new([4, 2], egui::Color32::WHITE),
                    png: std::sync::Arc::new(vec![0u8; 10]),
                }),
                None,
            ],
            failed_pages: vec![1],
        };
        let expected = 4 * 2 * 4
            + 10
            + pages.pages.capacity() * std::mem::size_of::<Option<DocPreviewPageImage>>();
        assert_eq!(pages.heap_bytes(), expected);
    }

    #[test]
    fn heap_bytes_is_zero_for_an_empty_page_list() {
        let pages = DocPreviewPages {
            total: 0,
            pages: Vec::new(),
            failed_pages: Vec::new(),
        };
        assert_eq!(pages.heap_bytes(), 0);
    }
}

#[cfg(test)]
mod call_lifecycle_tests {
    use super::*;

    fn overlay(call_id: i64, is_video: bool) -> ActiveCallOverlay {
        let mut call = ActiveCallOverlay::new(
            "u1".into(),
            "An".into(),
            is_video,
            false,
            "Đang đổ chuông…".into(),
            false,
            true,
        );
        call.call_id = call_id;
        call
    }

    #[test]
    fn terminal_call_states_end_the_overlay() {
        for state in [
            "ended",
            "free",
            "rejected",
            "busy",
            "timeout",
            "no_answer",
            "failed",
        ] {
            assert!(call_state_is_terminal(state), "{state} must be terminal");
        }
        for state in ["calling", "ringing", "connecting", "incall", "connected"] {
            assert!(!call_state_is_terminal(state), "{state} is not terminal");
        }
    }

    #[test]
    fn busy_and_timeout_states_share_the_vietnamese_toast() {
        assert_eq!(
            call_state_terminal_toast("busy"),
            Some("Người nhận bận hoặc không phản hồi")
        );
        assert_eq!(
            call_state_terminal_toast("timeout"),
            Some("Người nhận bận hoặc không phản hồi")
        );
        assert_eq!(call_state_terminal_toast("ended"), None);
        assert_eq!(call_state_terminal_toast("free"), None);
    }

    #[test]
    fn rejection_codes_share_the_failure_mapping() {
        assert_eq!(
            call_rejected_toast(1, ""),
            Some(crate::call::CALL_FAILURE_TEXT)
        );
        assert_eq!(
            call_rejected_toast(5, "Kết nối thoại bị gián đoạn"),
            Some("Kết nối thoại bị gián đoạn")
        );
        assert_eq!(
            call_rejected_toast(0, "Người nhận đang bận"),
            Some(crate::call::CALL_FAILURE_TEXT)
        );
        assert_eq!(
            call_rejected_toast(3, "Người nhận đã từ chối cuộc gọi"),
            Some(crate::call::CALL_FAILURE_TEXT)
        );
        assert_eq!(call_rejected_toast(0, "boom"), None);
    }

    #[test]
    fn watchdog_is_bounded_per_phase() {
        assert_eq!(call_watchdog_timeout(false), CALL_CONNECT_WATCHDOG);
        assert_eq!(call_watchdog_timeout(true), CALL_ERROR_WATCHDOG);
        assert!(CALL_CONNECT_WATCHDOG <= Duration::from_secs(180));
        assert!(CALL_ERROR_WATCHDOG <= Duration::from_secs(60));
    }

    #[test]
    fn outgoing_call_is_refused_only_while_the_overlay_is_live() {
        assert!(!is_live_active_call(None));
        let mut dialing = overlay(0, false);
        dialing.is_incoming_ringing = false;
        assert!(is_live_active_call(Some(&dialing)));
        let mut connected = overlay(7, false);
        connected.is_incoming_ringing = false;
        connected.connected = true;
        assert!(is_live_active_call(Some(&connected)));
        let incoming = overlay(9, false);
        assert!(is_live_active_call(Some(&incoming)));
        let mut errored = overlay(3, false);
        errored.error_reason = Some("boom".into());
        assert!(!is_live_active_call(Some(&errored)));
        assert_eq!(
            crate::call::CALL_IN_ANOTHER_CALL_TEXT,
            "Bạn đang ở trong một cuộc gọi khác"
        );
    }

    #[test]
    fn repeated_incoming_call_upgrades_without_replacing_state() {
        let mut call = overlay(7, false);
        assert_eq!(
            absorb_incoming_call_replay(&mut call, 7, "u1", true, false),
            IncomingCallAbsorb::Replay
        );
        assert!(call.is_video);
        assert!(call.is_incoming_ringing);
        assert_eq!(call.call_id, 7);
        assert_eq!(call.partner_id, "u1");
        assert_eq!(
            absorb_incoming_call_replay(&mut call, 8, "u1", true, false),
            IncomingCallAbsorb::None
        );
        assert_eq!(
            absorb_incoming_call_replay(&mut call, 0, "u1", true, false),
            IncomingCallAbsorb::None
        );
        assert_eq!(call.call_id, 7);
    }

    #[test]
    fn outgoing_overlay_adopts_the_engine_call_id_on_first_upgrade() {
        let mut call = overlay(0, false);
        call.is_incoming_ringing = false;
        call.connected = true;
        let started = call.started_at;
        assert_eq!(
            absorb_incoming_call_replay(&mut call, 7, "u1", true, false),
            IncomingCallAbsorb::VideoUpgrade
        );
        assert_eq!(call.call_id, 7);
        assert_eq!(call.started_at, started);
        assert!(call.connected);
        assert!(call.is_video);
        assert_eq!(
            absorb_incoming_call_replay(&mut call, 7, "u1", true, false),
            IncomingCallAbsorb::Replay
        );
        let mut dial = overlay(0, false);
        assert_eq!(
            absorb_incoming_call_replay(&mut dial, 7, "u1", true, false),
            IncomingCallAbsorb::None
        );
        dial.connected = true;
        assert_eq!(
            absorb_incoming_call_replay(&mut dial, 7, "u1", false, false),
            IncomingCallAbsorb::None,
            "a voice invite is never a video upgrade; a stale overlay must not swallow it"
        );
        assert_eq!(dial.call_id, 0);
    }

    #[test]
    fn connected_overlay_adopts_the_call_id_after_a_leg_swap() {
        let mut call = overlay(7, false);
        call.is_incoming_ringing = false;
        call.connected = true;
        assert_eq!(
            absorb_incoming_call_replay(&mut call, 9, "u1", true, false),
            IncomingCallAbsorb::VideoUpgrade
        );
        assert_eq!(call.call_id, 9);
        assert!(call.is_video);
        assert_eq!(
            absorb_incoming_call_replay(&mut call, 9, "u1", true, false),
            IncomingCallAbsorb::Replay
        );
    }

    #[test]
    fn fresh_invites_are_not_swallowed_by_a_stale_connected_overlay() {
        let mut stale = overlay(7, false);
        stale.is_incoming_ringing = false;
        stale.connected = true;
        assert_eq!(
            absorb_incoming_call_replay(&mut stale, 31, "u1", false, false),
            IncomingCallAbsorb::None
        );
        assert!(
            !connected_overlay_keeps_invite(Some(&stale), false),
            "a connected audio overlay is stale once a fresh invite arrives"
        );

        let mut group_mismatch = overlay(7, false);
        group_mismatch.is_incoming_ringing = false;
        group_mismatch.connected = true;
        assert_eq!(
            absorb_incoming_call_replay(&mut group_mismatch, 9, "u1", true, true),
            IncomingCallAbsorb::None,
            "a group invite is not an upgrade of a one-to-one call"
        );

        let mut video_stage = overlay(7, true);
        video_stage.is_incoming_ringing = false;
        video_stage.connected = true;
        assert_eq!(
            absorb_incoming_call_replay(&mut video_stage, 31, "u1", true, false),
            IncomingCallAbsorb::None
        );
        assert!(
            connected_overlay_keeps_invite(Some(&video_stage), true),
            "a video-stage overlay keeps an ambiguous video invite"
        );
        assert!(
            !connected_overlay_keeps_invite(Some(&video_stage), false),
            "a voice invite cannot be an upgrade of a video call"
        );
    }

    #[test]
    fn video_upgrade_auto_ack_keeps_the_camera_off() {
        match video_upgrade_answer(7) {
            WorkerCmd::AnswerCall {
                accept,
                cam_start_off,
                call_id,
            } => {
                assert!(accept);
                assert!(cam_start_off);
                assert_eq!(call_id, "7");
            }
            _ => panic!("unexpected answer command"),
        }
    }

    #[test]
    fn watchdog_never_ends_a_connected_call() {
        assert!(call_watchdog_keeps_live_call(false, true));
        assert!(!call_watchdog_keeps_live_call(true, true));
        assert!(!call_watchdog_keeps_live_call(false, false));
    }

    #[test]
    fn terminal_state_keeps_a_fresh_rejection_dialog() {
        let mut call = overlay(7, false);
        assert!(!terminal_state_keeps_error_dialog(Some(&call)));
        call.error_reason = Some("boom".into());
        call.error_at = Some(std::time::Instant::now());
        assert!(terminal_state_keeps_error_dialog(Some(&call)));
        assert!(!terminal_state_keeps_error_dialog(None));
        call.error_at =
            Some(std::time::Instant::now() - CALL_ERROR_WATCHDOG - Duration::from_secs(1));
        assert!(!terminal_state_keeps_error_dialog(Some(&call)));
    }

    #[test]
    fn watchdog_ignores_a_stale_error_anchor_after_retry() {
        let mut call = overlay(0, true);
        call.error_at = Some(std::time::Instant::now());
        call.error_reason = Some("boom".into());
        assert!(call.watchdog_elapsed() < Duration::from_secs(1));
        call.error_reason = None;
        call.started_at = std::time::Instant::now() - Duration::from_secs(5);
        assert!(call.watchdog_elapsed() >= Duration::from_secs(4));
    }

    #[test]
    fn camera_readiness_cache_roundtrips() {
        for readiness in [
            CameraReadiness::Ready,
            CameraReadiness::MissingFfmpeg,
            CameraReadiness::NoCameraDevice,
        ] {
            assert_eq!(
                decode_camera_readiness(encode_camera_readiness(readiness)),
                Some(readiness)
            );
        }
        assert_eq!(decode_camera_readiness(0), None);
        assert_eq!(decode_camera_readiness(9), None);
    }
}

#[cfg(test)]
mod star_dispatch_tests {
    use super::*;

    fn thread_with_starred(msg_id: &str, starred: bool) -> Vec<Thread> {
        let mut message = ChatMessage::default();
        message.id = msg_id.to_string();
        message.is_starred = starred;
        vec![Thread {
            id: "t1".to_string(),
            messages: vec![message],
            ..Thread::default()
        }]
    }

    #[test]
    fn star_dispatch_prefers_the_worker_in_both_modes() {
        assert_eq!(star_dispatch(false, true), StarDispatch::Worker);
        assert_eq!(star_dispatch(true, true), StarDispatch::Worker);
    }

    #[test]
    fn star_dispatch_rejects_remote_without_a_worker() {
        assert_eq!(star_dispatch(true, false), StarDispatch::Reject);
    }

    #[test]
    fn star_dispatch_falls_back_locally_only_standalone() {
        assert_eq!(star_dispatch(false, false), StarDispatch::LocalFallback);
    }

    #[test]
    fn star_reconcile_rolls_back_a_failed_optimistic_toggle() {
        let mut threads = thread_with_starred("m1", true);
        assert!(reconcile_star_flag(&mut threads, "t1", "m1", true, true));
        assert!(!threads[0].messages[0].is_starred);
    }

    #[test]
    fn star_reconcile_keeps_a_newer_toggle_on_failure() {
        let mut threads = thread_with_starred("m1", false);
        assert!(!reconcile_star_flag(&mut threads, "t1", "m1", true, true));
        assert!(!threads[0].messages[0].is_starred);
    }

    #[test]
    fn star_reconcile_leaves_success_untouched() {
        let mut threads = thread_with_starred("m1", true);
        assert!(!reconcile_star_flag(&mut threads, "t1", "m1", true, false));
        assert!(threads[0].messages[0].is_starred);
        assert!(!reconcile_star_flag(&mut threads, "missing", "m1", true, true));
    }
}
