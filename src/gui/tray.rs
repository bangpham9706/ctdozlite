//! Linux system-tray icon (StatusNotifierItem) that shows a small red dot while there are
//! unread messages.
//!
//! The tray runs on its own thread with a current-thread Tokio runtime, so D-Bus traffic never
//! touches the UI thread. The UI only pushes the unread total through a non-blocking channel.

use eframe::egui;
use ksni::TrayMethods;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Pixel sizes offered to the tray host; it picks the closest one to its panel height.
const ICON_SIZES: [u32; 3] = [22, 32, 64];

/// Set by the tray's "Thoát" item; the UI then quits instead of hiding to the tray.
static QUIT_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Set by the tray's DND item; the owning loop (GUI update or daemon tick)
/// toggles do-not-disturb and persists it.
static DND_TOGGLE_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Whether a tray host (StatusNotifierWatcher) currently shows our icon. Closing the
/// window only hides it while this is true, so the user can always get it back.
static HOST_ONLINE: AtomicBool = AtomicBool::new(false);

/// Take (and clear) a pending "Thoát" request from the tray menu.
pub fn take_quit_request() -> bool {
    QUIT_REQUESTED.swap(false, Ordering::AcqRel)
}

/// Take (and clear) a pending DND toggle request from the tray menu.
pub fn take_dnd_toggle_request() -> bool {
    DND_TOGGLE_REQUESTED.swap(false, Ordering::AcqRel)
}

/// `true` while the tray icon is shown by a host.
pub fn host_online() -> bool {
    HOST_ONLINE.load(Ordering::Acquire)
}

/// What the tray icon shows: how many messages are unread, and whether the
/// app currently has no window on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayState {
    pub unread: usize,
    pub hidden: bool,
    /// Whether do-not-disturb is currently active (reflected in the menu).
    pub dnd_active: bool,
}

/// What "show the app" means for this process.
enum ShowTarget {
    /// GUI mode: bring this process's window back.
    Window(egui::Context),
    /// Background mode: ask the main loop to hand over to the GUI.
    Handover(Arc<AtomicBool>),
}

impl ShowTarget {
    fn request(&self) {
        match self {
            Self::Window(ctx) => crate::gui::leave_background_mode(ctx),
            Self::Handover(flag) => {
                flag.store(true, Ordering::Release);
            }
        }
    }

    fn wake(&self) {
        if let Self::Window(ctx) = self {
            ctx.request_repaint();
        }
    }
}

/// UI-side handle; dropping it shuts the tray thread down.
pub struct TrayHandle {
    tx: mpsc::UnboundedSender<TrayState>,
    last_sent: Option<TrayState>,
}

impl TrayHandle {
    /// Forward the state to the tray when it changed since the last call. Never blocks.
    pub fn set_state(&mut self, unread: usize, hidden: bool, dnd_active: bool) {
        let state = TrayState {
            unread,
            hidden,
            dnd_active,
        };
        if self.last_sent == Some(state) {
            return;
        }
        self.last_sent = Some(state);
        let _ = self.tx.send(state);
    }
}

/// Start the tray thread. Returns `None` when the thread cannot be spawned; a desktop without
/// a tray host is not an error, the icon simply never shows.
pub fn spawn(ctx: egui::Context) -> Option<TrayHandle> {
    spawn_with(ShowTarget::Window(ctx))
}

/// Start the tray for the headless background mode: "show" sets `request` instead
/// of touching a window, because there is none in this process.
pub fn spawn_background(request: Arc<AtomicBool>) -> Option<TrayHandle> {
    spawn_with(ShowTarget::Handover(request))
}

fn spawn_with(target: ShowTarget) -> Option<TrayHandle> {
    let (tx, mut rx) = mpsc::unbounded_channel::<TrayState>();
    std::thread::Builder::new()
        .name("ctdozlite-tray".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                // In background mode there is no window at all, so the icon
                // reports "running in background" from the start.
                let hidden = matches!(target, ShowTarget::Handover(_));
                let tray = AppTray {
                    state: TrayState {
                        unread: 0,
                        hidden,
                        dnd_active: false,
                    },
                    icons: render_icons(),
                    target,
                };
                // `assume_sni_available` keeps the service alive when the tray host (e.g. the
                // GNOME AppIndicator extension) starts after us or is restarted.
                let handle = match tray.assume_sni_available(true).spawn().await {
                    Ok(handle) => {
                        // `watcher_offline` flips this back when no host is running.
                        HOST_ONLINE.store(true, Ordering::Release);
                        handle
                    }
                    Err(err) => {
                        crate::logger::log_error("gui::tray::spawn", &err.to_string());
                        return;
                    }
                };
                while let Some(state) = rx.recv().await {
                    if handle.update(|t| t.state = state).await.is_none() {
                        break;
                    }
                }
                handle.shutdown().await;
            });
        })
        .ok()?;
    Some(TrayHandle {
        tx,
        last_sent: None,
    })
}

/// Pre-rendered icons so the tray host's frequent property reads do no image work.
struct TrayIcons {
    normal: Vec<ksni::Icon>,
    unread: Vec<ksni::Icon>,
}

struct AppTray {
    state: TrayState,
    icons: TrayIcons,
    target: ShowTarget,
}

/// Tray title: the window is either on screen or hidden while the app runs on.
fn title(state: TrayState) -> String {
    match (state.hidden, state.dnd_active) {
        (true, true) => "ctdozlite — đang chạy nền · DND".into(),
        (true, false) => "ctdozlite — đang chạy nền".into(),
        (false, true) => "ctdozlite · DND".into(),
        (false, false) => "ctdozlite".into(),
    }
}

/// Tray status line: unread count and whether a window is up.
fn status_line(state: TrayState) -> String {
    let running = if state.hidden {
        "Đang chạy nền"
    } else {
        "Đang mở"
    };
    let base = if state.unread > 0 {
        format!("{running} · {} tin nhắn chưa đọc", state.unread)
    } else {
        format!("{running} · không có tin nhắn mới")
    };
    if state.dnd_active {
        format!("{base} · DND đang bật")
    } else {
        base
    }
}

impl AppTray {
    /// Put the window back on screen at its normal size.
    fn show_window(&self) {
        self.target.request();
    }
}

impl ksni::Tray for AppTray {
    fn id(&self) -> String {
        "ctdozlite".into()
    }

    fn title(&self) -> String {
        title(self.state)
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::Communications
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        if self.state.unread > 0 {
            self.icons.unread.clone()
        } else {
            self.icons.normal.clone()
        }
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: title(self.state),
            description: status_line(self.state),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.show_window();
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        let status = status_line(self.state);
        vec![
            StandardItem {
                label: status,
                enabled: false,
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem {
                label: "Mở ctdozlite".into(),
                activate: Box::new(|t: &mut Self| t.show_window()),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: if self.state.dnd_active {
                    "Tắt không làm phiền (DND)".into()
                } else {
                    "Bật không làm phiền (DND) — 1 giờ".into()
                },
                activate: Box::new(|t: &mut Self| {
                    DND_TOGGLE_REQUESTED.store(true, Ordering::Release);
                    t.target.wake();
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Thoát".into(),
                icon_name: "application-exit".into(),
                activate: Box::new(|t: &mut Self| {
                    QUIT_REQUESTED.store(true, Ordering::Release);
                    if let ShowTarget::Window(ctx) = &t.target {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    t.target.wake();
                }),
                ..Default::default()
            }
            .into(),
        ]
    }

    fn watcher_online(&self) {
        HOST_ONLINE.store(true, Ordering::Release);
    }

    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        // No host shows the icon: closing the window must quit again, or the user could
        // not bring it back. A window that is hidden right now has to come back, since
        // the tray was the only way to show it.
        HOST_ONLINE.store(false, Ordering::Release);
        if self.state.hidden {
            self.show_window();
        }
        // Keep running: the host may come back (extension reload, shell restart).
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dnd_state_is_reflected_in_title_and_status() {
        let base = TrayState {
            unread: 2,
            hidden: false,
            dnd_active: false,
        };
        let dnd = TrayState {
            dnd_active: true,
            ..base
        };
        assert!(!title(base).contains("DND"));
        assert!(!status_line(base).contains("DND"));
        assert!(title(dnd).contains("DND"));
        assert!(status_line(dnd).contains("DND"));
    }
}

fn render_icons() -> TrayIcons {
    let base = image::load_from_memory(crate::gui::theme::APP_ICON_PNG)
        .map(|img| img.into_rgba8())
        .ok();
    let render = |with_dot: bool| -> Vec<ksni::Icon> {
        let Some(base) = &base else {
            return Vec::new();
        };
        ICON_SIZES
            .iter()
            .map(|&size| {
                let mut img = image::imageops::resize(
                    base,
                    size,
                    size,
                    image::imageops::FilterType::Lanczos3,
                );
                if with_dot {
                    draw_unread_dot(&mut img);
                }
                to_ksni_icon(img)
            })
            .collect()
    };
    TrayIcons {
        normal: render(false),
        unread: render(true),
    }
}

/// Anti-aliased red dot with a white ring in the bottom-right corner, about 40% of the icon.
pub(crate) fn draw_unread_dot(img: &mut image::RgbaImage) {
    let size = img.width().min(img.height()) as f32;
    let radius = size * 0.2;
    let ring = (size * 0.06).max(1.0);
    let cx = size - radius - ring;
    let cy = size - radius - ring;
    let (w, h) = img.dimensions();
    for y in 0..h {
        for x in 0..w {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            // Coverage of a 1px-wide edge for anti-aliasing.
            let outer = (radius + ring + 0.5 - dist).clamp(0.0, 1.0);
            if outer <= 0.0 {
                continue;
            }
            let inner = (radius + 0.5 - dist).clamp(0.0, 1.0);
            blend(img.get_pixel_mut(x, y), [255, 255, 255], outer);
            blend(img.get_pixel_mut(x, y), [230, 30, 40], inner);
        }
    }
}

fn blend(px: &mut image::Rgba<u8>, rgb: [u8; 3], alpha: f32) {
    if alpha <= 0.0 {
        return;
    }
    let dst_a = px[3] as f32 / 255.0;
    let out_a = alpha + dst_a * (1.0 - alpha);
    for c in 0..3 {
        let v = (rgb[c] as f32 * alpha + px[c] as f32 * dst_a * (1.0 - alpha)) / out_a;
        px[c] = v.round().clamp(0.0, 255.0) as u8;
    }
    px[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

/// SNI pixmaps are ARGB32 in network byte order.
fn to_ksni_icon(img: image::RgbaImage) -> ksni::Icon {
    let (width, height) = img.dimensions();
    let mut data = img.into_raw();
    for px in data.chunks_exact_mut(4) {
        px.rotate_right(1);
    }
    ksni::Icon {
        width: width as i32,
        height: height as i32,
        data,
    }
}
