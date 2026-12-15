//! Native Windows notification-area icon and message callbacks on the GUI thread.

use std::{cell::Cell, io, mem::size_of, ptr::null_mut, rc::Rc};

use eframe::egui;
use windows_sys::{
    core::w,
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        Graphics::Gdi::{
            CreateDIBSection, CreateRectRgn, DeleteObject, GetDC, RedrawWindow, ReleaseDC,
            SetWindowRgn, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, RDW_INTERNALPAINT,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{Shell::*, WindowsAndMessaging::*},
    },
};

const TRAY_MESSAGE: u32 = WM_APP + 1;
const KEY_SELECT: u32 = NIN_SELECT | 1;
const OPEN_COMMAND: u32 = 1;
const QUIT_COMMAND: u32 = 2;
const CLASS: windows_sys::core::PCWSTR = w!("ctdozlite.NotificationArea");

#[derive(Clone, Copy, PartialEq, Eq)]
/// A user action or lifecycle event from the Windows shell.
pub(super) enum Action {
    Open,
    Quit,
    ExplorerRestarted,
}

struct Callbacks {
    ctx: egui::Context,
    main_window: HWND,
    taskbar_created: u32,
    action: Cell<Option<Action>>,
    /// Thread the balloon currently shown is tagged with, if any.
    ///
    /// A Windows balloon has exactly one clickable action (the balloon
    /// itself), so the tag lives beside it instead of inside `Action`: the
    /// window proc reads it when the click arrives, asks for that
    /// conversation's composer focus and opens it. `Cell` like `action`: the
    /// window proc and the GUI thread are the only, serialized, users.
    balloon_thread: Cell<Option<String>>,
}

/// Owns the icon and the hidden window that receives its callbacks.
pub(super) struct Tray {
    hwnd: HWND,
    icon: HICON,
    /// Generated unread-badge icon (`null` while unread is zero), owned by
    /// this tray and destroyed on swap/drop; the resource `icon` is never owned.
    badge_icon: HICON,
    /// Live unread total last applied to the tooltip and badge.
    unread: usize,
    callbacks: Rc<Callbacks>,
    parked_window: ParkedWindow,
    parked_since_ms: i64,
    message_alerts: super::TrayMessageAlerts,
    /// Thread of the newest eligible message alert, attached to the next
    /// balloon so a click can open it.
    alert_thread: Cell<Option<String>>,
}

/// The main window stays iconic for repaint events, with an empty region to hide its minimized bar.
struct ParkedWindow {
    hwnd: HWND,
    style: isize,
    placement: WINDOWPLACEMENT,
}

impl ParkedWindow {
    fn capture(hwnd: HWND) -> io::Result<Self> {
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: The app owns hwnd, and placement is writable for the duration of the call.
        unsafe {
            if GetWindowPlacement(hwnd, &mut placement) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                hwnd,
                style: GetWindowLongPtrW(hwnd, GWL_EXSTYLE),
                placement,
            })
        }
    }

    fn park(&self) -> io::Result<()> {
        let tray_style = (self.style | WS_EX_TOOLWINDOW as isize) & !(WS_EX_APPWINDOW as isize);
        // SAFETY: The GUI thread owns the window and any region Win32 has not taken.
        unsafe {
            ShowWindow(self.hwnd, SW_HIDE);
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, tray_style);
            let applied = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            if (applied & WS_EX_TOOLWINDOW as isize) == 0
                || (applied & WS_EX_APPWINDOW as isize) != 0
            {
                self.restore();
                return Err(io::Error::other(
                    "Windows did not apply the tray window style",
                ));
            }
            let region = CreateRectRgn(0, 0, 0, 0);
            if region.is_null() {
                self.restore();
                return Err(io::Error::other(
                    "Windows could not create an empty window region",
                ));
            }
            if SetWindowRgn(self.hwnd, region, 0) == 0 {
                DeleteObject(region);
                self.restore();
                return Err(io::Error::other(
                    "Windows could not hide the minimized window",
                ));
            }
            ShowWindow(self.hwnd, SW_SHOWMINNOACTIVE);
            if IsIconic(self.hwnd) == 0 || IsWindowVisible(self.hwnd) == 0 {
                self.restore();
                return Err(io::Error::other("Windows did not minimize the tray window"));
            }
        }
        Ok(())
    }

    fn restore(&self) {
        let mut placement = self.placement;
        if placement.showCmd == SW_SHOWMINIMIZED as u32 {
            placement.showCmd = if placement.flags & WPF_RESTORETOMAXIMIZED != 0 {
                SW_SHOWMAXIMIZED as u32
            } else {
                SW_SHOWNORMAL as u32
            };
        }
        // SAFETY: The app still owns hwnd and placement was read from this window.
        unsafe {
            ShowWindow(self.hwnd, SW_HIDE);
            SetWindowRgn(self.hwnd, null_mut(), 0);
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, self.style);
            if SetWindowPlacement(self.hwnd, &placement) == 0 {
                ShowWindow(self.hwnd, SW_RESTORE);
            }
        }
    }
}

impl Tray {
    /// Install the icon before the caller hides its main window.
    ///
    /// # Errors
    /// Returns an error if the callback window or shell icon cannot be created.
    pub(super) fn new(ctx: &egui::Context, hwnd: usize) -> io::Result<Self> {
        let parked_window = ParkedWindow::capture(hwnd as HWND)?;
        // SAFETY: The GUI thread owns the class and keeps callbacks alive until DestroyWindow.
        unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            let loaded_icon = LoadIconW(instance, 1_usize as windows_sys::core::PCWSTR);
            let icon = if loaded_icon.is_null() {
                LoadIconW(null_mut(), IDI_APPLICATION)
            } else {
                loaded_icon
            };
            let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
            if icon.is_null() || taskbar_created == 0 {
                return Err(io::Error::last_os_error());
            }
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: CLASS,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                return Err(io::Error::last_os_error());
            }
            let callbacks = Rc::new(Callbacks {
                ctx: ctx.clone(),
                main_window: parked_window.hwnd,
                taskbar_created,
                action: Cell::new(None),
                balloon_thread: Cell::new(None),
            });
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                CLASS,
                w!("ctdozlite"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                instance,
                Rc::as_ptr(&callbacks).cast(),
            );
            if hwnd.is_null() {
                let error = io::Error::last_os_error();
                UnregisterClassW(CLASS, instance);
                return Err(error);
            }
            let tray = Self {
                hwnd,
                icon,
                badge_icon: null_mut(),
                unread: 0,
                callbacks,
                parked_window,
                parked_since_ms: crate::clock::normalize_ts_ms(crate::login::unix_now()),
                message_alerts: Default::default(),
                alert_thread: Cell::new(None),
            };
            if tray.register() {
                tray.parked_window.park()?;
                Ok(tray)
            } else {
                Err(io::Error::other(format!(
                    "Windows did not register the tray icon: {}",
                    io::Error::last_os_error()
                )))
            }
        }
    }

    /// Return the main window to its normal taskbar style and placement.
    pub(super) fn restore_window(self) {
        self.parked_window.restore();
    }

    /// Record eligible live delivery separately from the unread and message stores.
    ///
    /// A new alert also tags the next balloon with its conversation, so
    /// clicking that balloon can open the thread (Windows offers no per-button
    /// balloon actions). The tag is only set when `tag_alert` is true (the
    /// caller's tray bubble mode is not Off); recording itself is unchanged.
    pub(super) fn record_message_alerts(
        &mut self,
        account: &str,
        thread: &str,
        messages: &[super::ChatMessage],
        seen: &str,
        tag_alert: bool,
    ) -> bool {
        let alert = self
            .message_alerts
            .record(account, thread, messages, seen, self.parked_since_ms);
        if alert && tag_alert {
            self.alert_thread.set(Some(thread.to_owned()));
        }
        alert
    }

    /// Drop any pending balloon tag so a later balloon cannot open a stale
    /// conversation (used when tray bubbles are turned Off).
    pub(super) fn clear_alert_thread(&self) {
        self.alert_thread.take();
    }

    /// The icon currently shown: the generated badge variant while unread,
    /// else the resource icon loaded at construction.
    fn current_icon(&self) -> HICON {
        if self.badge_icon.is_null() {
            self.icon
        } else {
            self.badge_icon
        }
    }

    /// The tooltip for the live unread count.
    fn current_tip(&self) -> String {
        super::windows_tray_tip(self.unread)
    }

    /// Drive the tooltip and badge icon from the live unread total.
    ///
    /// No-ops when the count is unchanged, so per-frame calls stay free. The
    /// badge reuses the shared count-badge renderer
    /// (`theme::load_app_icon_with_badge`, the same one as the taskbar icon)
    /// converted to an `HICON` below; on failure the previous icon stays and
    /// only the tooltip updates.
    pub(super) fn set_unread(&mut self, unread: usize) {
        if unread == self.unread {
            return;
        }
        self.unread = unread;
        let mut replaced_icon: HICON = null_mut();
        if unread > 0 {
            let badge = super::theme::load_app_icon_with_badge(unread)
                .and_then(|data| hicon_from_rgba(&data.rgba, data.width, data.height));
            if let Some(badge) = badge {
                replaced_icon = std::mem::replace(&mut self.badge_icon, badge);
            }
        } else {
            replaced_icon = std::mem::replace(&mut self.badge_icon, null_mut());
        }
        let mut data = icon_data(self.hwnd);
        data.uFlags = NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.hIcon = self.current_icon();
        data.szTip = wide_text(&self.current_tip());
        // SAFETY: The callback window is live, and `data` outlives the call.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
            if !replaced_icon.is_null() {
                DestroyIcon(replaced_icon);
            }
        }
    }

    /// Reinstall the icon after Explorer has discarded its notification area.
    pub(super) fn register(&self) -> bool {
        let mut add_data = icon_data(self.hwnd);
        add_data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        add_data.hIcon = self.current_icon();
        add_data.uCallbackMessage = TRAY_MESSAGE;
        add_data.szTip = wide_text(&self.current_tip());
        // SAFETY: The callback window is live, and structs are initialized for Shell_NotifyIconW.
        unsafe {
            if Shell_NotifyIconW(NIM_ADD, &add_data) == 0 {
                return false;
            }
            let mut ver_data = icon_data(self.hwnd);
            ver_data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            if Shell_NotifyIconW(NIM_SETVERSION, &ver_data) == 0 {
                return false;
            }
            let mut tip_data = icon_data(self.hwnd);
            tip_data.uFlags = NIF_TIP | NIF_SHOWTIP;
            tip_data.szTip = wide_text(&self.current_tip());
            let _ = Shell_NotifyIconW(NIM_MODIFY, &tip_data);
            true
        }
    }

    /// Take the action queued by the shell callback.
    pub(super) fn take_action(&self) -> Option<Action> {
        self.callbacks.action.take()
    }

    /// Ask Windows to show a private message alert under the tray icon,
    /// opening the alerting conversation when the balloon is clicked.
    pub(super) fn notify(&self, body: &str) -> bool {
        let thread = self.alert_thread.take();
        self.notify_tagged(body, thread.as_deref())
    }

    /// [`Tray::notify`] with an explicit conversation tag.
    ///
    /// An empty/`"0"` id names no thread and degrades to a plain balloon.
    pub(super) fn notify_tagged(&self, body: &str, thread: Option<&str>) -> bool {
        let thread = thread
            .map(str::trim)
            .filter(|id| !id.is_empty() && *id != "0")
            .map(str::to_owned);
        self.callbacks.balloon_thread.set(thread);
        let mut data = icon_data(self.hwnd);
        data.uFlags = NIF_INFO;
        data.szInfoTitle = wide_text("ctdozlite");
        data.szInfo = wide_text(body);
        data.dwInfoFlags = NIIF_INFO | NIIF_RESPECT_QUIET_TIME | NIIF_NOSOUND;
        // SAFETY: The window still owns this icon and data lives through the call.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) != 0 }
    }
}

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: The GUI thread still owns the window, class, callbacks and badge icon.
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &icon_data(self.hwnd));
            if !self.badge_icon.is_null() {
                DestroyIcon(self.badge_icon);
            }
            DestroyWindow(self.hwnd);
            UnregisterClassW(CLASS, GetModuleHandleW(std::ptr::null()));
        }
    }
}

/// Build an owned `HICON` from straight RGBA pixels through GDI DIB sections.
///
/// A top-down 32bpp BGRA color bitmap carries the converted pixels and a
/// zeroed 1bpp mask (rows padded to 32-bit boundaries) marks them opaque;
/// `CreateIconIndirect` combines both. Returns `None` on any GDI failure, and
/// every handle created here is released before returning.
fn hicon_from_rgba(rgba: &[u8], width: u32, height: u32) -> Option<HICON> {
    if width == 0 || height == 0 || width > 256 || height > 256 {
        return None;
    }
    let pixels = (width as usize).checked_mul(height as usize)?;
    let color_bytes = pixels.checked_mul(4)?;
    if rgba.len() < color_bytes {
        return None;
    }
    let mask_row_bytes = (width as usize).div_ceil(32).checked_mul(4)?;
    let mask_bytes = mask_row_bytes.checked_mul(height as usize)?;
    // SAFETY: Every handle is created and released on this GUI thread; DIB-section writes stay within their sections.
    unsafe {
        let dc = GetDC(null_mut());
        if dc.is_null() {
            return None;
        }
        let color_info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            bmiColors: [Default::default()],
        };
        let mut color_bits: *mut std::ffi::c_void = null_mut();
        let color_bmp = CreateDIBSection(
            dc,
            &color_info,
            DIB_RGB_COLORS,
            &mut color_bits,
            null_mut(),
            0,
        );
        if color_bmp.is_null() || color_bits.is_null() {
            if !color_bmp.is_null() {
                DeleteObject(color_bmp);
            }
            ReleaseDC(null_mut(), dc);
            return None;
        }
        let dst = std::slice::from_raw_parts_mut(color_bits as *mut u8, color_bytes);
        for index in 0..pixels {
            let src = index * 4;
            dst[src] = rgba[src + 2];
            dst[src + 1] = rgba[src + 1];
            dst[src + 2] = rgba[src];
            dst[src + 3] = rgba[src + 3];
        }
        let mask_info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: height as i32,
                biPlanes: 1,
                biBitCount: 1,
                biCompression: BI_RGB,
                ..Default::default()
            },
            bmiColors: [Default::default()],
        };
        let mut mask_bits: *mut std::ffi::c_void = null_mut();
        let mask_bmp = CreateDIBSection(
            dc,
            &mask_info,
            DIB_RGB_COLORS,
            &mut mask_bits,
            null_mut(),
            0,
        );
        ReleaseDC(null_mut(), dc);
        if mask_bmp.is_null() || mask_bits.is_null() {
            if !mask_bmp.is_null() {
                DeleteObject(mask_bmp);
            }
            DeleteObject(color_bmp);
            return None;
        }
        std::slice::from_raw_parts_mut(mask_bits as *mut u8, mask_bytes).fill(0);
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&info);
        DeleteObject(mask_bmp);
        DeleteObject(color_bmp);
        if icon.is_null() {
            None
        } else {
            Some(icon)
        }
    }
}

fn wide_text<const N: usize>(value: &str) -> [u16; N] {
    let mut text = [0; N];
    for (out, unit) in text.iter_mut().take(N - 1).zip(value.encode_utf16()) {
        *out = unit;
    }
    text
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: WM_NCCREATE provides the Rc pointer, which is cleared before its owner drops.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        if message == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        }
        let callbacks = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Callbacks;
        if let Some(callbacks) = callbacks.as_ref() {
            let action = if message == callbacks.taskbar_created {
                Some(Action::ExplorerRestarted)
            } else if message == TRAY_MESSAGE {
                let event = (lparam as u32) & 0xffff;
                match event {
                    NIN_BALLOONUSERCLICK => {
                        if let Some(thread) = callbacks.balloon_thread.take() {
                            callbacks.ctx.memory_mut(|memory| {
                                memory.request_focus(egui::Id::new((
                                    "chat_composer_input",
                                    thread.clone(),
                                )))
                            });
                            super::request_open_thread(thread);
                        }
                        Some(Action::Open)
                    }
                    WM_LBUTTONUP | NIN_SELECT | KEY_SELECT => Some(Action::Open),
                    WM_CONTEXTMENU => {
                        let ptr = callbacks as *const Callbacks;
                        Rc::increment_strong_count(ptr);
                        let callbacks = Rc::from_raw(ptr);
                        if let Some(action) = tray_menu(hwnd, wparam) {
                            queue_action(&callbacks, action);
                        }
                        return 0;
                    }
                    _ => None,
                }
            } else {
                return DefWindowProcW(hwnd, message, wparam, lparam);
            };
            if let Some(action) = action {
                queue_action(callbacks, action);
            }
            return 0;
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }
}

fn queue_action(callbacks: &Callbacks, action: Action) {
    let queued = callbacks.action.get();
    if queued != Some(Action::Quit) && (action != Action::ExplorerRestarted || queued.is_none()) {
        callbacks.action.set(Some(action));
        // SAFETY: The GUI thread owns the main window, and the redraw only queues a paint.
        unsafe {
            let _ = RedrawWindow(
                callbacks.main_window,
                std::ptr::null(),
                null_mut(),
                RDW_INTERNALPAINT,
            );
        }
        callbacks.ctx.request_repaint();
    }
}

fn tray_menu(hwnd: HWND, anchor: WPARAM) -> Option<Action> {
    let x = (anchor as u16 as i16) as i32;
    let y = ((anchor >> 16) as u16 as i16) as i32;
    // SAFETY: hwnd is the live callback window and the popup is local to this call.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return None;
        }
        let result = if AppendMenuW(menu, MF_STRING, OPEN_COMMAND as usize, w!("Mở ctdozlite")) != 0
            && AppendMenuW(
                menu,
                MF_STRING,
                QUIT_COMMAND as usize,
                w!("Thoát hoàn toàn"),
            ) != 0
        {
            SetForegroundWindow(hwnd);
            let selected = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                x,
                y,
                0,
                hwnd,
                std::ptr::null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
            match selected as u32 {
                OPEN_COMMAND => Some(Action::Open),
                QUIT_COMMAND => Some(Action::Quit),
                _ => {
                    Shell_NotifyIconW(NIM_SETFOCUS, &icon_data(hwnd));
                    None
                }
            }
        } else {
            None
        };
        DestroyMenu(menu);
        result
    }
}
