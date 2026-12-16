use image::ImageEncoder;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Maximum encoded image payload accepted for printing (32 MiB).
pub const MAX_PRINT_IMAGE_BYTES: usize = 32 * 1024 * 1024;
/// Maximum width or height accepted when decoding a printable image.
pub const MAX_PRINT_IMAGE_DIM: u32 = 12_000;
/// Legacy default margin (in millimetres) kept for backwards compatibility.
pub const FIT_IN_PAGE_MARGIN_MM: f32 = 8.0;
/// Gap between adjacent tiles (in millimetres) when printing multiple photos per sheet.
pub const MULTI_UP_GUTTER_MM: f32 = 4.0;

/// Supported paper presets for direct image printing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaperSize {
    #[default]
    A4,
    A5,
    A6,
    A3,
    B5,
    Letter,
    Photo4x6,
    Photo5x7,
}

impl PaperSize {
    /// Ordered list of paper presets displayed in the print window.
    pub const ALL: [PaperSize; 8] = [
        PaperSize::A4,
        PaperSize::A5,
        PaperSize::A6,
        PaperSize::A3,
        PaperSize::B5,
        PaperSize::Letter,
        PaperSize::Photo4x6,
        PaperSize::Photo5x7,
    ];

    /// Full human-readable label including physical dimensions.
    pub fn label(self) -> &'static str {
        match self {
            Self::A4 => "A4 (210 × 297 mm)",
            Self::A5 => "A5 (148 × 210 mm)",
            Self::A6 => "A6 (105 × 148 mm)",
            Self::A3 => "A3 (297 × 420 mm)",
            Self::B5 => "B5 (176 × 250 mm)",
            Self::Letter => "Letter (216 × 279 mm)",
            Self::Photo4x6 => "Ảnh 10 × 15 cm (4×6)",
            Self::Photo5x7 => "Ảnh 13 × 18 cm (5×7)",
        }
    }

    /// Compact badge label for status summaries.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::A4 => "A4",
            Self::A5 => "A5",
            Self::A6 => "A6",
            Self::A3 => "A3",
            Self::B5 => "B5",
            Self::Letter => "Letter",
            Self::Photo4x6 => "10×15",
            Self::Photo5x7 => "13×18",
        }
    }

    /// Portrait `(width_mm, height_mm)` dimensions of the sheet.
    pub fn dimensions_mm(self) -> (f32, f32) {
        match self {
            Self::A4 => (210.0, 297.0),
            Self::A5 => (148.0, 210.0),
            Self::A6 => (105.0, 148.0),
            Self::A3 => (297.0, 420.0),
            Self::B5 => (176.0, 250.0),
            Self::Letter => (215.9, 279.4),
            Self::Photo4x6 => (101.6, 152.4),
            Self::Photo5x7 => (127.0, 177.8),
        }
    }

    /// Standard CUPS `media` option name used on macOS and Linux.
    pub fn cups_media(self) -> &'static str {
        match self {
            Self::A4 => "iso_a4_210x297mm",
            Self::A5 => "iso_a5_148x210mm",
            Self::A6 => "iso_a6_105x148mm",
            Self::A3 => "iso_a3_297x420mm",
            Self::B5 => "iso_b5_176x250mm",
            Self::Letter => "na_letter_8.5x11in",
            Self::Photo4x6 => "na_index-4x6_4x6in",
            Self::Photo5x7 => "na_5x7_5x7in",
        }
    }
}

/// Page orientation preference selected by the user.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrintOrientation {
    #[default]
    Auto,
    Portrait,
    Landscape,
}

impl PrintOrientation {
    /// Ordered list of orientation choices shown in the print window.
    pub const ALL: [PrintOrientation; 3] = [Self::Auto, Self::Portrait, Self::Landscape];

    /// Display label in Vietnamese.
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Tự động",
            Self::Portrait => "Dọc",
            Self::Landscape => "Ngang",
        }
    }

    /// Resolves `Auto` against the image aspect ratio (`width > height` → `Landscape`).
    pub fn resolve(self, img_w: u32, img_h: u32) -> ResolvedOrientation {
        match self {
            Self::Auto => {
                if img_w > img_h {
                    ResolvedOrientation::Landscape
                } else {
                    ResolvedOrientation::Portrait
                }
            }
            Self::Portrait => ResolvedOrientation::Portrait,
            Self::Landscape => ResolvedOrientation::Landscape,
        }
    }
}

/// Concrete portrait or landscape orientation used when laying out a sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedOrientation {
    Portrait,
    Landscape,
}

impl ResolvedOrientation {
    /// Display label in Vietnamese.
    pub fn label(self) -> &'static str {
        match self {
            Self::Portrait => "Dọc",
            Self::Landscape => "Ngang",
        }
    }
}

/// How the image is fitted inside each printable cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrintFitMode {
    #[default]
    FitInPage,
    FillFullPage,
}

impl PrintFitMode {
    /// Ordered list of page fit modes shown in the print window.
    pub const ALL: [PrintFitMode; 2] = [Self::FitInPage, Self::FillFullPage];

    /// Display title in Vietnamese.
    pub fn label(self) -> &'static str {
        match self {
            Self::FitInPage => "Vừa khung",
            Self::FillFullPage => "Phủ kín",
        }
    }

    /// Short mode name for summaries.
    pub fn short_label(self) -> &'static str {
        self.label()
    }

    /// Concise helper subtitle explaining crop/margin behavior.
    pub fn description(self) -> &'static str {
        match self {
            Self::FitInPage => "Giữ trọn toàn bộ ảnh trong vùng in, không cắt viền",
            Self::FillFullPage => "Lấp đầy khung in, tự cắt cân giữa không méo hình",
        }
    }
}

/// Color processing applied to the image before rendering/printing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PrintColorMode {
    #[default]
    Color,
    Grayscale,
    DocumentEnhance,
}

impl PrintColorMode {
    /// Ordered list of color processing presets.
    pub const ALL: [PrintColorMode; 3] = [Self::Color, Self::Grayscale, Self::DocumentEnhance];

    /// Display label in Vietnamese.
    pub fn label(self) -> &'static str {
        match self {
            Self::Color => "In màu",
            Self::Grayscale => "Đen trắng",
            Self::DocumentEnhance => "Tài liệu",
        }
    }

    /// Short explanation of the color mode behavior.
    pub fn description(self) -> &'static str {
        match self {
            Self::Color => "Giữ nguyên màu sắc gốc của ảnh",
            Self::Grayscale => "Chuyển thang xám tiết kiệm mực",
            Self::DocumentEnhance => "Làm trắng nền giấy, tăng độ rõ nét chữ chụp",
        }
    }
}

/// Page outer margin preset around the printable canvas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrintMarginPreset {
    None,
    Narrow,
    #[default]
    Normal,
    Wide,
}

impl PrintMarginPreset {
    /// Ordered list of page margin presets.
    pub const ALL: [PrintMarginPreset; 4] = [Self::None, Self::Narrow, Self::Normal, Self::Wide];

    /// Outer margin per edge in millimetres.
    pub fn mm(self) -> f32 {
        match self {
            Self::None => 0.0,
            Self::Narrow => 5.0,
            Self::Normal => 10.0,
            Self::Wide => 15.0,
        }
    }

    /// Short numeric label for segmented buttons.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::None => "0 mm",
            Self::Narrow => "5 mm",
            Self::Normal => "10 mm",
            Self::Wide => "15 mm",
        }
    }

    /// Descriptive Vietnamese preset name.
    pub fn name_label(self) -> &'static str {
        match self {
            Self::None => "Không lề",
            Self::Narrow => "Hẹp",
            Self::Normal => "Chuẩn",
            Self::Wide => "Rộng",
        }
    }
}

/// Number of repeated image tiles arranged per printed page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrintGridLayout {
    #[default]
    One,
    Two,
    Four,
    Nine,
}

impl PrintGridLayout {
    /// Ordered list of page tiling presets.
    pub const ALL: [PrintGridLayout; 4] = [Self::One, Self::Two, Self::Four, Self::Nine];

    /// Total number of image tiles per sheet.
    pub fn count(self) -> usize {
        match self {
            Self::One => 1,
            Self::Two => 2,
            Self::Four => 4,
            Self::Nine => 9,
        }
    }

    /// Grid `(columns, rows)` adjusted to paper orientation.
    pub fn grid_dims(self, is_landscape: bool) -> (u32, u32) {
        match self {
            Self::One => (1, 1),
            Self::Two => {
                if is_landscape {
                    (2, 1)
                } else {
                    (1, 2)
                }
            }
            Self::Four => (2, 2),
            Self::Nine => (3, 3),
        }
    }

    /// Compact Vietnamese segmented button label.
    pub fn short_label(self) -> &'static str {
        match self {
            Self::One => "1 ảnh",
            Self::Two => "2 ảnh",
            Self::Four => "4 ảnh",
            Self::Nine => "9 ảnh",
        }
    }
}

/// Alignment of an image inside its printable cell when spare space exists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrintAlignment {
    Start,
    #[default]
    Center,
    End,
}

impl PrintAlignment {
    /// Ordered list of alignment choices.
    pub const ALL: [PrintAlignment; 3] = [Self::Start, Self::Center, Self::End];

    /// Display label in Vietnamese.
    pub fn label(self) -> &'static str {
        match self {
            Self::Start => "Đầu",
            Self::Center => "Giữa",
            Self::End => "Cuối",
        }
    }
}

/// Print quality preset sent to OS spoolers and used for page rendering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrintQuality {
    Draft,
    #[default]
    Standard,
    High,
}

impl PrintQuality {
    /// Ordered list of print quality choices.
    pub const ALL: [PrintQuality; 3] = [Self::Draft, Self::Standard, Self::High];

    /// Display label in Vietnamese.
    pub fn label(self) -> &'static str {
        match self {
            Self::Draft => "Nháp",
            Self::Standard => "Tiêu chuẩn",
            Self::High => "Cao",
        }
    }

    /// Target raster DPI for PNG export and CUPS page composition.
    pub fn render_dpi(self) -> u32 {
        match self {
            Self::Draft => 180,
            Self::Standard => 240,
            Self::High => 300,
        }
    }

    /// IPP `print-quality` numeric code (`3 = draft`, `4 = normal`, `5 = high`).
    pub fn cups_quality(self) -> u8 {
        match self {
            Self::Draft => 3,
            Self::Standard => 4,
            Self::High => 5,
        }
    }
}

fn default_print_copies() -> u16 {
    1
}

fn default_print_scale_percent() -> u16 {
    100
}

/// Persisted user print configuration shared across print dialogs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrintOptions {
    #[serde(default)]
    pub printer_name: String,
    #[serde(default)]
    pub paper_size: PaperSize,
    #[serde(default)]
    pub orientation: PrintOrientation,
    #[serde(default)]
    pub fit_mode: PrintFitMode,
    #[serde(default = "default_print_copies")]
    pub copies: u16,
    #[serde(default)]
    pub color_mode: PrintColorMode,
    #[serde(default)]
    pub margin_preset: PrintMarginPreset,
    #[serde(default)]
    pub grid_layout: PrintGridLayout,
    #[serde(default = "default_print_scale_percent")]
    pub scale_percent: u16,
    #[serde(default)]
    pub alignment: PrintAlignment,
    #[serde(default)]
    pub quality: PrintQuality,
    #[serde(default)]
    pub draw_tile_border: bool,
    #[serde(default)]
    pub rotation_quarter_turns: u8,
    #[serde(default)]
    pub flip_horizontal: bool,
    #[serde(default)]
    pub flip_vertical: bool,
}

impl Default for PrintOptions {
    fn default() -> Self {
        Self {
            printer_name: String::new(),
            paper_size: PaperSize::default(),
            orientation: PrintOrientation::default(),
            fit_mode: PrintFitMode::default(),
            copies: 1,
            color_mode: PrintColorMode::default(),
            margin_preset: PrintMarginPreset::default(),
            grid_layout: PrintGridLayout::default(),
            scale_percent: default_print_scale_percent(),
            alignment: PrintAlignment::default(),
            quality: PrintQuality::default(),
            draw_tile_border: false,
            rotation_quarter_turns: 0,
            flip_horizontal: false,
            flip_vertical: false,
        }
    }
}

impl PrintOptions {
    /// Returns `copies` clamped to the safe range `1..=99`.
    pub fn clamped_copies(&self) -> u16 {
        self.copies.clamp(1, 99)
    }

    /// Returns `scale_percent` clamped to the safe range `25..=200`.
    pub fn clamped_scale_percent(&self) -> u16 {
        self.scale_percent.clamp(25, 200)
    }

    /// Returns quarter turns normalized to `0..=3`.
    pub fn normalized_rotation(&self) -> u8 {
        self.rotation_quarter_turns % 4
    }

    /// Rotates 90 degrees clockwise.
    pub fn rotate_cw(&mut self) {
        self.rotation_quarter_turns = (self.rotation_quarter_turns + 1) % 4;
    }

    /// Rotates 90 degrees counter-clockwise.
    pub fn rotate_ccw(&mut self) {
        self.rotation_quarter_turns = (self.rotation_quarter_turns + 3) % 4;
    }

    /// Clears transient per-image orientation/flip edits when opening a new photo.
    pub fn reset_per_photo_transforms(&mut self) {
        self.rotation_quarter_turns = 0;
        self.flip_horizontal = false;
        self.flip_vertical = false;
    }

    /// Restores layout, transform, and quality options to defaults while keeping the chosen printer.
    pub fn reset_layout_defaults(&mut self) {
        let printer = std::mem::take(&mut self.printer_name);
        *self = Self {
            printer_name: printer,
            ..Self::default()
        };
    }

    /// Returns `true` when any transform or non-default layout tweak is active.
    pub fn has_custom_adjustments(&self) -> bool {
        self.normalized_rotation() != 0
            || self.flip_horizontal
            || self.flip_vertical
            || self.clamped_scale_percent() != 100
            || self.color_mode != PrintColorMode::Color
            || self.grid_layout != PrintGridLayout::One
            || self.alignment != PrintAlignment::Center
            || self.draw_tile_border
            || self.margin_preset != PrintMarginPreset::Normal
    }
}

/// Installed OS printer descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrinterInfo {
    pub name: String,
    pub is_default: bool,
    pub is_offline: bool,
}

/// Source crop rectangle and destination placement rectangle for printing and live preview.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrintLayoutRect {
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub dst_x: i32,
    pub dst_y: i32,
    pub dst_w: u32,
    pub dst_h: u32,
}

/// Returns oriented `(width_mm, height_mm)` for `paper` given `orientation` and image dimensions.
pub fn page_size_mm(
    paper: PaperSize,
    orientation: PrintOrientation,
    img_w: u32,
    img_h: u32,
) -> (f32, f32) {
    let (w, h) = paper.dimensions_mm();
    match orientation.resolve(img_w, img_h) {
        ResolvedOrientation::Portrait => (w.min(h), w.max(h)),
        ResolvedOrientation::Landscape => (w.max(h), w.min(h)),
    }
}

/// Returns effective `(width, height)` after applying quarter-turn rotation.
pub fn transformed_dimensions(img_w: u32, img_h: u32, rotation_quarter_turns: u8) -> (u32, u32) {
    if rotation_quarter_turns % 2 == 1 {
        (img_h, img_w)
    } else {
        (img_w, img_h)
    }
}

/// Applies rotation, flip, and print color mode to an RGBA image buffer.
pub fn apply_image_transforms(rgba: &image::RgbaImage, options: &PrintOptions) -> image::RgbaImage {
    let mut out = match options.normalized_rotation() {
        1 => image::imageops::rotate90(rgba),
        2 => image::imageops::rotate180(rgba),
        3 => image::imageops::rotate270(rgba),
        _ => rgba.clone(),
    };
    if options.flip_horizontal {
        image::imageops::flip_horizontal_in_place(&mut out);
    }
    if options.flip_vertical {
        image::imageops::flip_vertical_in_place(&mut out);
    }
    match options.color_mode {
        PrintColorMode::Color => {}
        PrintColorMode::Grayscale => {
            for px in out.pixels_mut() {
                let r = px.0[0] as u32;
                let g = px.0[1] as u32;
                let b = px.0[2] as u32;
                let luma = ((54 * r + 183 * g + 19 * b + 128) >> 8).min(255) as u8;
                px.0[0] = luma;
                px.0[1] = luma;
                px.0[2] = luma;
            }
        }
        PrintColorMode::DocumentEnhance => {
            let mut hist = [0u32; 256];
            let mut opaque_count = 0u64;
            for px in out.pixels() {
                if px.0[3] <= 16 {
                    continue;
                }
                let r = px.0[0] as u32;
                let g = px.0[1] as u32;
                let b = px.0[2] as u32;
                let luma = ((54 * r + 183 * g + 19 * b + 128) >> 8).min(255) as usize;
                hist[luma] += 1;
                opaque_count += 1;
            }

            let (black_pt, white_pt) = if opaque_count > 0 {
                let low_target = (opaque_count / 200).max(1);
                let high_target = (opaque_count * 85 / 100).max(low_target);
                let mut acc = 0u64;
                let mut b_idx = 0usize;
                let mut found_b = false;
                let mut w_idx = 255usize;
                for (i, &count) in hist.iter().enumerate() {
                    acc += count as u64;
                    if !found_b && acc >= low_target {
                        b_idx = i;
                        found_b = true;
                    }
                    if acc >= high_target {
                        w_idx = i;
                        break;
                    }
                }
                let wp = (w_idx as f32).clamp(96.0, 255.0);
                let bp = (b_idx as f32).min((wp - 64.0).max(0.0));
                (bp, wp)
            } else {
                (0.0_f32, 255.0_f32)
            };

            let span = (white_pt - black_pt).max(24.0);
            for px in out.pixels_mut() {
                let r = px.0[0] as u32;
                let g = px.0[1] as u32;
                let b = px.0[2] as u32;
                let luma = ((54 * r + 183 * g + 19 * b + 128) >> 8) as f32;
                let norm = ((luma - black_pt) / span).clamp(0.0, 1.0);
                let enhanced = if norm >= 0.92 {
                    1.0
                } else {
                    norm.powf(1.25)
                };
                let val = (enhanced * 255.0).round().clamp(0.0, 255.0) as u8;
                px.0[0] = val;
                px.0[1] = val;
                px.0[2] = val;
            }
        }
    }
    out
}

/// Applies preview rotation, flip, and color mode directly on raw RGBA preview bytes.
pub fn apply_preview_rgba_transforms(
    width: usize,
    height: usize,
    rgba_bytes: &[u8],
    options: &PrintOptions,
) -> Option<(usize, usize, Vec<u8>)> {
    let w_u32 = u32::try_from(width).ok()?;
    let h_u32 = u32::try_from(height).ok()?;
    let expected = width.checked_mul(height)?.checked_mul(4)?;
    if rgba_bytes.len() != expected || w_u32 == 0 || h_u32 == 0 {
        return None;
    }
    let img = image::RgbaImage::from_raw(w_u32, h_u32, rgba_bytes.to_vec())?;
    let transformed = apply_image_transforms(&img, options);
    let (tw, th) = transformed.dimensions();
    Some((tw as usize, th as usize, transformed.into_raw()))
}

/// Computes source crop and destination rectangle so live preview and OS output match identically.
pub fn compute_print_layout(
    img_w: u32,
    img_h: u32,
    canvas_w: u32,
    canvas_h: u32,
    margin_x: u32,
    margin_y: u32,
    fit_mode: PrintFitMode,
) -> Option<PrintLayoutRect> {
    if img_w == 0 || img_h == 0 || canvas_w == 0 || canvas_h == 0 {
        return None;
    }

    match fit_mode {
        PrintFitMode::FitInPage => {
            let mx = margin_x.min(canvas_w / 3);
            let my = margin_y.min(canvas_h / 3);
            let avail_w = canvas_w.saturating_sub(mx.saturating_mul(2)).max(1) as f64;
            let avail_h = canvas_h.saturating_sub(my.saturating_mul(2)).max(1) as f64;
            let scale = (avail_w / img_w as f64).min(avail_h / img_h as f64);
            let dst_w = ((img_w as f64 * scale).round() as u32).clamp(1, canvas_w);
            let dst_h = ((img_h as f64 * scale).round() as u32).clamp(1, canvas_h);
            let dst_x = ((canvas_w.saturating_sub(dst_w)) / 2) as i32;
            let dst_y = ((canvas_h.saturating_sub(dst_h)) / 2) as i32;
            Some(PrintLayoutRect {
                src_x: 0,
                src_y: 0,
                src_w: img_w,
                src_h: img_h,
                dst_x,
                dst_y,
                dst_w,
                dst_h,
            })
        }
        PrintFitMode::FillFullPage => {
            let img_aspect = img_w as f64 / img_h as f64;
            let canvas_aspect = canvas_w as f64 / canvas_h as f64;
            let (src_x, src_y, src_w, src_h) = if img_aspect > canvas_aspect {
                let target_w = ((img_h as f64 * canvas_aspect).round() as u32).clamp(1, img_w);
                let crop_x = (img_w.saturating_sub(target_w)) / 2;
                (crop_x, 0, target_w, img_h)
            } else if img_aspect < canvas_aspect {
                let target_h = ((img_w as f64 / canvas_aspect).round() as u32).clamp(1, img_h);
                let crop_y = (img_h.saturating_sub(target_h)) / 2;
                (0, crop_y, img_w, target_h)
            } else {
                (0, 0, img_w, img_h)
            };
            Some(PrintLayoutRect {
                src_x,
                src_y,
                src_w,
                src_h,
                dst_x: 0,
                dst_y: 0,
                dst_w: canvas_w,
                dst_h: canvas_h,
            })
        }
    }
}

/// Computes every tile rectangle for the selected margins, grid layout, zoom scale, and alignment.
#[allow(clippy::too_many_arguments)]
pub fn compute_page_tiles(
    img_w: u32,
    img_h: u32,
    canvas_w: u32,
    canvas_h: u32,
    margin_x: u32,
    margin_y: u32,
    gutter_x: u32,
    gutter_y: u32,
    options: &PrintOptions,
) -> Vec<PrintLayoutRect> {
    if img_w == 0 || img_h == 0 || canvas_w == 0 || canvas_h == 0 {
        return Vec::new();
    }

    let mx = margin_x.min(canvas_w / 3);
    let my = margin_y.min(canvas_h / 3);
    let avail_w = canvas_w.saturating_sub(mx.saturating_mul(2)).max(1);
    let avail_h = canvas_h.saturating_sub(my.saturating_mul(2)).max(1);

    let (cols, rows) = options.grid_layout.grid_dims(canvas_w > canvas_h);
    let gx = if cols > 1 {
        gutter_x.min(avail_w / (cols * 3).max(1))
    } else {
        0
    };
    let gy = if rows > 1 {
        gutter_y.min(avail_h / (rows * 3).max(1))
    } else {
        0
    };

    let cell_w = avail_w
        .saturating_sub(gx.saturating_mul(cols.saturating_sub(1)))
        .checked_div(cols.max(1))
        .unwrap_or(avail_w)
        .max(1);
    let cell_h = avail_h
        .saturating_sub(gy.saturating_mul(rows.saturating_sub(1)))
        .checked_div(rows.max(1))
        .unwrap_or(avail_h)
        .max(1);

    let grid_total_w = cell_w
        .saturating_mul(cols)
        .saturating_add(gx.saturating_mul(cols.saturating_sub(1)));
    let grid_total_h = cell_h
        .saturating_mul(rows)
        .saturating_add(gy.saturating_mul(rows.saturating_sub(1)));
    let origin_x = mx.saturating_add(avail_w.saturating_sub(grid_total_w) / 2);
    let origin_y = my.saturating_add(avail_h.saturating_sub(grid_total_h) / 2);

    let scale = options.clamped_scale_percent() as f64 / 100.0;
    let mut tiles = Vec::with_capacity((cols * rows) as usize);

    let Some(base) = compute_print_layout(img_w, img_h, cell_w, cell_h, 0, 0, options.fit_mode)
    else {
        return Vec::new();
    };

    let (src_x, src_y, src_w, src_h, dst_w, dst_h) = if (scale - 1.0).abs() < 0.001 {
        (
            base.src_x,
            base.src_y,
            base.src_w,
            base.src_h,
            base.dst_w,
            base.dst_h,
        )
    } else if scale < 1.0 {
        let dw = ((base.dst_w as f64 * scale).round() as u32).clamp(1, cell_w);
        let dh = ((base.dst_h as f64 * scale).round() as u32).clamp(1, cell_h);
        (base.src_x, base.src_y, base.src_w, base.src_h, dw, dh)
    } else {
        let want_w = (base.dst_w as f64 * scale).max(1.0);
        let want_h = (base.dst_h as f64 * scale).max(1.0);
        let dw = (want_w.round() as u32).clamp(1, cell_w);
        let dh = (want_h.round() as u32).clamp(1, cell_h);
        let cw = ((base.src_w as f64 * (dw as f64 / want_w)).round() as u32)
            .clamp(1, base.src_w.max(1));
        let ch = ((base.src_h as f64 * (dh as f64 / want_h)).round() as u32)
            .clamp(1, base.src_h.max(1));
        let sx = base
            .src_x
            .saturating_add(base.src_w.saturating_sub(cw) / 2)
            .min(img_w.saturating_sub(cw));
        let sy = base
            .src_y
            .saturating_add(base.src_h.saturating_sub(ch) / 2)
            .min(img_h.saturating_sub(ch));
        (sx, sy, cw, ch, dw, dh)
    };

    let (off_x, off_y) = if dst_h < cell_h && dst_w == cell_w {
        let oy = match options.alignment {
            PrintAlignment::Start => 0,
            PrintAlignment::Center => cell_h.saturating_sub(dst_h) / 2,
            PrintAlignment::End => cell_h.saturating_sub(dst_h),
        };
        (0, oy)
    } else if dst_w < cell_w && dst_h == cell_h {
        let ox = match options.alignment {
            PrintAlignment::Start => 0,
            PrintAlignment::Center => cell_w.saturating_sub(dst_w) / 2,
            PrintAlignment::End => cell_w.saturating_sub(dst_w),
        };
        (ox, 0)
    } else if dst_w < cell_w && dst_h < cell_h {
        let ox = match options.alignment {
            PrintAlignment::Start => 0,
            PrintAlignment::Center => cell_w.saturating_sub(dst_w) / 2,
            PrintAlignment::End => cell_w.saturating_sub(dst_w),
        };
        let oy = match options.alignment {
            PrintAlignment::Start => 0,
            PrintAlignment::Center => cell_h.saturating_sub(dst_h) / 2,
            PrintAlignment::End => cell_h.saturating_sub(dst_h),
        };
        (ox, oy)
    } else {
        (
            cell_w.saturating_sub(dst_w) / 2,
            cell_h.saturating_sub(dst_h) / 2,
        )
    };

    for row in 0..rows {
        for col in 0..cols {
            let cell_x = origin_x.saturating_add(col.saturating_mul(cell_w.saturating_add(gx)));
            let cell_y = origin_y.saturating_add(row.saturating_mul(cell_h.saturating_add(gy)));
            tiles.push(PrintLayoutRect {
                src_x,
                src_y,
                src_w,
                src_h,
                dst_x: cell_x.saturating_add(off_x) as i32,
                dst_y: cell_y.saturating_add(off_y) as i32,
                dst_w,
                dst_h,
            });
        }
    }

    tiles
}

/// Estimates physical print DPI of each image tile for the active paper, margins, grid, and zoom.
pub fn effective_print_dpi(img_w: u32, img_h: u32, options: &PrintOptions) -> Option<u32> {
    if img_w == 0 || img_h == 0 {
        return None;
    }
    let (tw, th) = transformed_dimensions(img_w, img_h, options.normalized_rotation());
    let (w_mm, h_mm) = page_size_mm(options.paper_size, options.orientation, tw, th);
    let canvas_w = (w_mm * 10.0).round().max(1.0) as u32;
    let canvas_h = (h_mm * 10.0).round().max(1.0) as u32;
    let margin = (options.margin_preset.mm() * 10.0).round().max(0.0) as u32;
    let gutter = (MULTI_UP_GUTTER_MM * 10.0).round().max(0.0) as u32;
    let tiles = compute_page_tiles(
        tw, th, canvas_w, canvas_h, margin, margin, gutter, gutter, options,
    );
    let first = tiles.first()?;
    let width_in = (first.dst_w as f64 / 10.0) / 25.4;
    let height_in = (first.dst_h as f64 / 10.0) / 25.4;
    if width_in <= 0.0 || height_in <= 0.0 {
        return None;
    }
    let dpi_x = first.src_w as f64 / width_in;
    let dpi_y = first.src_h as f64 / height_in;
    Some(dpi_x.min(dpi_y).round().max(1.0) as u32)
}

/// Primary printable decode under strict dimension limits.
///
/// The dimension cap is [`MAX_PRINT_IMAGE_DIM`] per side; the allocation cap
/// intentionally stays at the `image` crate default (512 MiB), so every image
/// at or below the dimension cap that decoded before keeps decoding.
fn decode_printable_primary(bytes: &[u8]) -> Result<image::DynamicImage, image::ImageError> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_PRINT_IMAGE_DIM);
    limits.max_image_height = Some(MAX_PRINT_IMAGE_DIM);
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(image::ImageError::IoError)?;
    reader.limits(limits);
    reader.decode()
}

/// Decodes raw image bytes (including JXL backup photos) with strict size and dimension caps.
///
/// A readable header claiming a dimension above [`MAX_PRINT_IMAGE_DIM`] is
/// rejected with the dimension error before any pixels are decoded; payloads
/// whose header cannot be read keep the existing primary-then-backup flow.
pub fn decode_printable_image(bytes: &[u8]) -> Result<image::RgbaImage, String> {
    if bytes.is_empty() {
        return Err("Dữ liệu ảnh trống".to_string());
    }
    if bytes.len() > MAX_PRINT_IMAGE_BYTES {
        return Err(format!(
            "Ảnh quá lớn để in (tối đa {} MiB)",
            MAX_PRINT_IMAGE_BYTES / (1024 * 1024)
        ));
    }
    let header_dimensions = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok());
    if let Some((width, height)) = header_dimensions {
        if width > MAX_PRINT_IMAGE_DIM || height > MAX_PRINT_IMAGE_DIM {
            return Err(format!(
                "Độ phân giải ảnh quá lớn ({width}×{height}, tối đa {MAX_PRINT_IMAGE_DIM}px)"
            ));
        }
    }
    let rgba = match decode_printable_primary(bytes) {
        Ok(img) => img.into_rgba8(),
        Err(primary_err) => crate::backup::decode_backup_image(bytes)
            .map_err(|_| format!("Không giải mã được ảnh để in: {primary_err}"))?,
    };
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return Err("Kích thước ảnh không hợp lệ".to_string());
    }
    if w > MAX_PRINT_IMAGE_DIM || h > MAX_PRINT_IMAGE_DIM {
        return Err(format!(
            "Độ phân giải ảnh quá lớn ({w}×{h}, tối đa {MAX_PRINT_IMAGE_DIM}px)"
        ));
    }
    Ok(rgba)
}

/// Composites `rgba` over pure white and writes bottom-up 32-bpp BGRA rows for Win32 GDI.
pub fn rgba_to_bottom_up_bgra_on_white(rgba: &image::RgbaImage) -> Vec<u8> {
    let (w, h) = rgba.dimensions();
    let row_bytes = (w as usize).saturating_mul(4);
    let mut out = vec![0xFFu8; row_bytes.saturating_mul(h as usize)];
    let raw = rgba.as_raw();
    for y in 0..h as usize {
        let src_row_start = (h as usize - 1 - y).saturating_mul(row_bytes);
        let dst_row_start = y.saturating_mul(row_bytes);
        for x in 0..w as usize {
            let si = src_row_start + x * 4;
            let di = dst_row_start + x * 4;
            let r = raw[si] as u32;
            let g = raw[si + 1] as u32;
            let b = raw[si + 2] as u32;
            let a = raw[si + 3] as u32;
            let inv = 255 - a;
            out[di] = ((b * a + 255 * inv + 127) / 255) as u8;
            out[di + 1] = ((g * a + 255 * inv + 127) / 255) as u8;
            out[di + 2] = ((r * a + 255 * inv + 127) / 255) as u8;
            out[di + 3] = 0xFF;
        }
    }
    out
}

fn draw_rgb_tile_border(page: &mut image::RgbImage, tile: &PrintLayoutRect, thickness: u32) {
    let (cw, ch) = page.dimensions();
    let t = thickness.max(1);
    let x0 = tile.dst_x.max(0) as u32;
    let y0 = tile.dst_y.max(0) as u32;
    let x1 = (tile.dst_x as i64 + tile.dst_w as i64).clamp(0, cw as i64) as u32;
    let y1 = (tile.dst_y as i64 + tile.dst_h as i64).clamp(0, ch as i64) as u32;
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let border_rgb = image::Rgb([196, 200, 208]);
    for dy in 0..t.min(y1 - y0) {
        for x in x0..x1 {
            page.put_pixel(x, y0 + dy, border_rgb);
            page.put_pixel(x, y1 - 1 - dy, border_rgb);
        }
    }
    for dx in 0..t.min(x1 - x0) {
        for y in y0..y1 {
            page.put_pixel(x0 + dx, y, border_rgb);
            page.put_pixel(x1 - 1 - dx, y, border_rgb);
        }
    }
}

fn render_page_rgb(
    rgba: &image::RgbaImage,
    options: &PrintOptions,
    dpi: u32,
) -> Result<image::RgbImage, String> {
    const MAX_PAGE_SIDE_PX: u32 = 4200;
    let prepared = apply_image_transforms(rgba, options);
    let (img_w, img_h) = prepared.dimensions();
    let (w_mm, h_mm) = page_size_mm(options.paper_size, options.orientation, img_w, img_h);
    let safe_dpi = dpi.clamp(72, 600) as f32;
    let raw_w = (w_mm / 25.4 * safe_dpi).round().max(1.0);
    let raw_h = (h_mm / 25.4 * safe_dpi).round().max(1.0);
    let downscale = (MAX_PAGE_SIDE_PX as f32 / raw_w.max(raw_h)).min(1.0);
    let canvas_w = (raw_w * downscale).round().max(1.0) as u32;
    let canvas_h = (raw_h * downscale).round().max(1.0) as u32;

    let margin_px = (options.margin_preset.mm() / 25.4 * safe_dpi * downscale)
        .round()
        .max(0.0) as u32;
    let gutter_px = (MULTI_UP_GUTTER_MM / 25.4 * safe_dpi * downscale)
        .round()
        .max(0.0) as u32;

    let tiles = compute_page_tiles(
        img_w, img_h, canvas_w, canvas_h, margin_px, margin_px, gutter_px, gutter_px, options,
    );
    if tiles.is_empty() {
        return Err("Không thể tính bố cục trang in".to_string());
    }

    let first = tiles[0];
    let cropped = image::imageops::crop_imm(
        &prepared,
        first.src_x,
        first.src_y,
        first.src_w,
        first.src_h,
    )
    .to_image();
    let resized = image::imageops::resize(
        &cropped,
        first.dst_w,
        first.dst_h,
        image::imageops::FilterType::Triangle,
    );

    let mut page = image::RgbImage::from_pixel(canvas_w, canvas_h, image::Rgb([255, 255, 255]));
    let border_thickness = ((safe_dpi * downscale) / 180.0).round().clamp(1.0, 2.0) as u32;

    for tile in &tiles {
        for y in 0..tile.dst_h.min(resized.height()) {
            let py = tile.dst_y + y as i32;
            if py < 0 || py >= canvas_h as i32 {
                continue;
            }
            for x in 0..tile.dst_w.min(resized.width()) {
                let px = tile.dst_x + x as i32;
                if px < 0 || px >= canvas_w as i32 {
                    continue;
                }
                let p = resized.get_pixel(x, y).0;
                let a = p[3] as u32;
                let inv = 255 - a;
                let rr = ((p[0] as u32 * a + 255 * inv + 127) / 255) as u8;
                let gg = ((p[1] as u32 * a + 255 * inv + 127) / 255) as u8;
                let bb = ((p[2] as u32 * a + 255 * inv + 127) / 255) as u8;
                page.put_pixel(px as u32, py as u32, image::Rgb([rr, gg, bb]));
            }
        }
        if options.draw_tile_border {
            draw_rgb_tile_border(&mut page, tile, border_thickness);
        }
    }

    Ok(page)
}

fn encode_rgb_png(page: &image::RgbImage) -> Result<Vec<u8>, String> {
    let mut png_bytes = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut png_bytes);
    encoder
        .write_image(
            page.as_raw(),
            page.width(),
            page.height(),
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("Lỗi nén ảnh trang in: {e}"))?;
    Ok(png_bytes)
}

/// Renders an oriented white page PNG matching preview margins, grid tiles, transforms, and color mode.
pub fn render_page_png_bytes(
    rgba: &image::RgbaImage,
    options: &PrintOptions,
    dpi: u32,
) -> Result<Vec<u8>, String> {
    let page = render_page_rgb(rgba, options, dpi)?;
    encode_rgb_png(&page)
}

/// Parses `lpstat -d` and `lpstat -p` output into sorted, deduplicated [`PrinterInfo`] entries.
pub fn parse_lpstat_output(default_out: &str, printers_out: &str) -> Vec<PrinterInfo> {
    let default_name = default_out.lines().find_map(|line| {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.to_ascii_lowercase().contains("no system default") {
            return None;
        }
        let rhs = trimmed.rsplit(':').next().unwrap_or(trimmed).trim();
        let candidate = rhs.split_whitespace().last().unwrap_or("").trim();
        (!candidate.is_empty()).then(|| candidate.to_string())
    });

    let mut seen = HashSet::new();
    let mut printers = Vec::new();
    for line in printers_out.lines() {
        let mut parts = line.split_whitespace();
        let Some(head) = parts.next() else {
            continue;
        };
        let Some(name) = parts.next() else {
            continue;
        };
        let rest_lower = parts.collect::<Vec<_>>().join(" ").to_ascii_lowercase();
        let looks_like_printer_row = head.eq_ignore_ascii_case("printer")
            || rest_lower.contains("idle")
            || rest_lower.contains("printing")
            || rest_lower.contains("disabled");
        if !looks_like_printer_row || name.is_empty() {
            continue;
        }
        let key = name.to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let is_default = default_name
            .as_deref()
            .is_some_and(|def| def.eq_ignore_ascii_case(name));
        let is_offline = rest_lower.contains("disabled") || rest_lower.contains("offline");
        printers.push(PrinterInfo {
            name: name.to_string(),
            is_default,
            is_offline,
        });
    }

    printers.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    printers
}

/// Lists printers installed on the current operating system, default printer first.
pub fn list_printers() -> Vec<PrinterInfo> {
    #[cfg(target_os = "windows")]
    {
        list_printers_windows()
    }
    #[cfg(not(target_os = "windows"))]
    {
        list_printers_cups()
    }
}

/// Prints encoded image bytes directly to the chosen (or default) OS printer.
pub fn print_image_bytes(
    bytes: &[u8],
    doc_name: &str,
    options: &PrintOptions,
) -> Result<String, String> {
    let rgba = decode_printable_image(bytes)?;
    let requested = options.printer_name.trim();
    let printer = if !requested.is_empty() {
        requested.to_string()
    } else {
        let installed = list_printers();
        installed
            .iter()
            .find(|p| p.is_default)
            .or_else(|| installed.first())
            .map(|p| p.name.clone())
            .ok_or_else(|| "Không tìm thấy máy in nào được cài đặt trên hệ thống.".to_string())?
    };

    if printer.contains('\0') {
        return Err("Tên máy in không hợp lệ".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        print_image_windows(&rgba, &printer, doc_name, options)?;
        Ok(printer)
    }
    #[cfg(not(target_os = "windows"))]
    {
        print_image_cups(&rgba, &printer, doc_name, options)?;
        Ok(printer)
    }
}

#[cfg(target_os = "windows")]
fn to_wide_null(s: &str) -> Result<Vec<u16>, String> {
    if s.contains('\0') {
        return Err("Chuỗi chứa ký tự NUL không hợp lệ".to_string());
    }
    Ok(s.encode_utf16().chain(std::iter::once(0)).collect())
}

#[cfg(target_os = "windows")]
unsafe fn utf16_ptr_to_string(ptr: *const u16) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    while len < 512 {
        if *ptr.add(len) == 0 {
            break;
        }
        len += 1;
    }
    if len == 0 {
        return None;
    }
    let slice = std::slice::from_raw_parts(ptr, len);
    Some(String::from_utf16_lossy(slice).trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(target_os = "windows")]
fn list_printers_windows() -> Vec<PrinterInfo> {
    use windows_sys::Win32::Graphics::Printing::{
        EnumPrintersW, GetDefaultPrinterW, PRINTER_ATTRIBUTE_WORK_OFFLINE,
        PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL, PRINTER_INFO_4W,
    };

    let mut default_len = 0u32;
    unsafe {
        GetDefaultPrinterW(std::ptr::null_mut(), &mut default_len);
    }
    let default_name = if default_len > 1 && default_len <= 1024 {
        let mut buf = vec![0u16; default_len as usize];
        let ok = unsafe { GetDefaultPrinterW(buf.as_mut_ptr(), &mut default_len) };
        if ok != 0 {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let s = String::from_utf16_lossy(&buf[..end]).trim().to_string();
            (!s.is_empty()).then_some(s)
        } else {
            None
        }
    } else {
        None
    };

    let flags = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS;
    let mut needed = 0u32;
    let mut returned = 0u32;
    unsafe {
        EnumPrintersW(
            flags,
            std::ptr::null(),
            4,
            std::ptr::null_mut(),
            0,
            &mut needed,
            &mut returned,
        );
    }

    let mut printers = Vec::new();
    let mut seen = HashSet::new();
    if needed > 0 && needed <= 8 * 1024 * 1024 {
        let words = (needed as usize).div_ceil(8);
        let mut buf = vec![0u64; words];
        let ok = unsafe {
            EnumPrintersW(
                flags,
                std::ptr::null(),
                4,
                buf.as_mut_ptr().cast::<u8>(),
                needed,
                &mut needed,
                &mut returned,
            )
        };
        if ok != 0 {
            let min_bytes = (returned as usize).saturating_mul(std::mem::size_of::<PRINTER_INFO_4W>());
            if min_bytes <= buf.len().saturating_mul(8) {
                let infos = unsafe {
                    std::slice::from_raw_parts(
                        buf.as_ptr().cast::<PRINTER_INFO_4W>(),
                        returned as usize,
                    )
                };
                for info in infos {
                    if let Some(name) = unsafe { utf16_ptr_to_string(info.pPrinterName) } {
                        let key = name.to_ascii_lowercase();
                        if seen.insert(key) {
                            let is_default = default_name
                                .as_deref()
                                .is_some_and(|d| d.eq_ignore_ascii_case(&name));
                            let is_offline = (info.Attributes & PRINTER_ATTRIBUTE_WORK_OFFLINE) != 0;
                            printers.push(PrinterInfo {
                                name,
                                is_default,
                                is_offline,
                            });
                        }
                    }
                }
            }
        }
    }

    if let Some(def) = default_name {
        let key = def.to_ascii_lowercase();
        if seen.insert(key) {
            printers.push(PrinterInfo {
                name: def,
                is_default: true,
                is_offline: false,
            });
        }
    }

    printers.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    printers
}

#[cfg(target_os = "windows")]
struct PrinterHandleGuard(windows_sys::Win32::Graphics::Printing::PRINTER_HANDLE);

#[cfg(target_os = "windows")]
impl Drop for PrinterHandleGuard {
    fn drop(&mut self) {
        if !self.0.Value.is_null() {
            unsafe {
                windows_sys::Win32::Graphics::Printing::ClosePrinter(self.0);
            }
        }
    }
}

#[cfg(target_os = "windows")]
struct DcGuard(windows_sys::Win32::Graphics::Gdi::HDC);

#[cfg(target_os = "windows")]
impl Drop for DcGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Graphics::Gdi::DeleteDC(self.0);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn print_image_windows(
    rgba: &image::RgbaImage,
    printer_name: &str,
    doc_name: &str,
    options: &PrintOptions,
) -> Result<(), String> {
    use windows_sys::Win32::Graphics::Gdi::{
        CreateDCW, GetDeviceCaps, SetBrushOrgEx, SetStretchBltMode, StretchDIBits, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DEVMODEW, DIB_RGB_COLORS, DMCOLOR_COLOR, DMCOLOR_MONOCHROME,
        DMPAPER_A3, DMPAPER_A4, DMPAPER_A5, DMPAPER_A6, DMPAPER_B5, DMPAPER_LETTER, DMRES_DRAFT,
        DMRES_HIGH, DMRES_MEDIUM, DMORIENT_LANDSCAPE, DMORIENT_PORTRAIT, DM_COLOR, DM_COPIES,
        DM_IN_BUFFER, DM_ORIENTATION, DM_OUT_BUFFER, DM_PAPERLENGTH, DM_PAPERSIZE, DM_PAPERWIDTH,
        DM_PRINTQUALITY, HALFTONE, HORZRES, LOGPIXELSX, LOGPIXELSY, SRCCOPY, VERTRES,
    };
    use windows_sys::Win32::Graphics::Printing::{
        DocumentPropertiesW, OpenPrinterW, PRINTER_HANDLE,
    };
    use windows_sys::Win32::Storage::Xps::{
        AbortDoc, EndDoc, EndPage, StartDocW, StartPage, DOCINFOW,
    };

    const IDOK_WIN32: i32 = 1;
    let printer_w = to_wide_null(printer_name)?;
    let prepared = apply_image_transforms(rgba, options);
    let (img_w, img_h) = prepared.dimensions();
    let resolved_orientation = options.orientation.resolve(img_w, img_h);

    let mut handle = PRINTER_HANDLE::default();
    let opened = unsafe { OpenPrinterW(printer_w.as_ptr(), &mut handle, std::ptr::null()) };
    let mut devmode_storage: Vec<u64> = Vec::new();
    let mut has_devmode = false;

    if opened != 0 && !handle.Value.is_null() {
        let _handle_guard = PrinterHandleGuard(handle);
        let dm_size = unsafe {
            DocumentPropertiesW(
                std::ptr::null_mut(),
                handle,
                printer_w.as_ptr() as *mut u16,
                std::ptr::null_mut(),
                std::ptr::null(),
                0,
            )
        };
        if dm_size > 0
            && (dm_size as usize) >= std::mem::size_of::<DEVMODEW>()
            && dm_size <= 256 * 1024
        {
            devmode_storage = vec![0u64; (dm_size as usize).div_ceil(8)];
            let dm_ptr = devmode_storage.as_mut_ptr().cast::<DEVMODEW>();
            let got = unsafe {
                DocumentPropertiesW(
                    std::ptr::null_mut(),
                    handle,
                    printer_w.as_ptr() as *mut u16,
                    dm_ptr,
                    std::ptr::null(),
                    DM_OUT_BUFFER,
                )
            };
            if got == IDOK_WIN32 {
                unsafe {
                    let dm = &mut *dm_ptr;
                    dm.dmFields |= DM_ORIENTATION | DM_COPIES | DM_COLOR | DM_PRINTQUALITY;
                    dm.Anonymous1.Anonymous1.dmOrientation = match resolved_orientation {
                        ResolvedOrientation::Portrait => DMORIENT_PORTRAIT as i16,
                        ResolvedOrientation::Landscape => DMORIENT_LANDSCAPE as i16,
                    };
                    dm.Anonymous1.Anonymous1.dmCopies = 1;
                    dm.dmColor = match options.color_mode {
                        PrintColorMode::Color => DMCOLOR_COLOR,
                        PrintColorMode::Grayscale | PrintColorMode::DocumentEnhance => {
                            DMCOLOR_MONOCHROME
                        }
                    };
                    dm.Anonymous1.Anonymous1.dmPrintQuality = match options.quality {
                        PrintQuality::Draft => DMRES_DRAFT as i16,
                        PrintQuality::Standard => DMRES_MEDIUM as i16,
                        PrintQuality::High => DMRES_HIGH as i16,
                    };
                    match options.paper_size {
                        PaperSize::A4 => {
                            dm.dmFields =
                                (dm.dmFields & !(DM_PAPERWIDTH | DM_PAPERLENGTH)) | DM_PAPERSIZE;
                            dm.Anonymous1.Anonymous1.dmPaperSize = DMPAPER_A4 as i16;
                        }
                        PaperSize::A5 => {
                            dm.dmFields =
                                (dm.dmFields & !(DM_PAPERWIDTH | DM_PAPERLENGTH)) | DM_PAPERSIZE;
                            dm.Anonymous1.Anonymous1.dmPaperSize = DMPAPER_A5 as i16;
                        }
                        PaperSize::A6 => {
                            dm.dmFields =
                                (dm.dmFields & !(DM_PAPERWIDTH | DM_PAPERLENGTH)) | DM_PAPERSIZE;
                            dm.Anonymous1.Anonymous1.dmPaperSize = DMPAPER_A6 as i16;
                        }
                        PaperSize::A3 => {
                            dm.dmFields =
                                (dm.dmFields & !(DM_PAPERWIDTH | DM_PAPERLENGTH)) | DM_PAPERSIZE;
                            dm.Anonymous1.Anonymous1.dmPaperSize = DMPAPER_A3 as i16;
                        }
                        PaperSize::B5 => {
                            dm.dmFields =
                                (dm.dmFields & !(DM_PAPERWIDTH | DM_PAPERLENGTH)) | DM_PAPERSIZE;
                            dm.Anonymous1.Anonymous1.dmPaperSize = DMPAPER_B5 as i16;
                        }
                        PaperSize::Letter => {
                            dm.dmFields =
                                (dm.dmFields & !(DM_PAPERWIDTH | DM_PAPERLENGTH)) | DM_PAPERSIZE;
                            dm.Anonymous1.Anonymous1.dmPaperSize = DMPAPER_LETTER as i16;
                        }
                        PaperSize::Photo4x6 => {
                            dm.dmFields =
                                (dm.dmFields & !DM_PAPERSIZE) | DM_PAPERWIDTH | DM_PAPERLENGTH;
                            dm.Anonymous1.Anonymous1.dmPaperSize = 0;
                            dm.Anonymous1.Anonymous1.dmPaperWidth = 1016;
                            dm.Anonymous1.Anonymous1.dmPaperLength = 1524;
                        }
                        PaperSize::Photo5x7 => {
                            dm.dmFields =
                                (dm.dmFields & !DM_PAPERSIZE) | DM_PAPERWIDTH | DM_PAPERLENGTH;
                            dm.Anonymous1.Anonymous1.dmPaperSize = 0;
                            dm.Anonymous1.Anonymous1.dmPaperWidth = 1270;
                            dm.Anonymous1.Anonymous1.dmPaperLength = 1778;
                        }
                    }
                    let merged = DocumentPropertiesW(
                        std::ptr::null_mut(),
                        handle,
                        printer_w.as_ptr() as *mut u16,
                        dm_ptr,
                        dm_ptr,
                        DM_IN_BUFFER | DM_OUT_BUFFER,
                    );
                    if merged == IDOK_WIN32 {
                        has_devmode = true;
                    }
                }
            }
        }
    }

    let driver_w = to_wide_null("WINSPOOL")?;
    let dm_arg = if has_devmode {
        devmode_storage.as_ptr().cast::<DEVMODEW>()
    } else {
        std::ptr::null()
    };
    let hdc = unsafe {
        CreateDCW(
            driver_w.as_ptr(),
            printer_w.as_ptr(),
            std::ptr::null(),
            dm_arg,
        )
    };
    if hdc.is_null() {
        return Err(format!(
            "Không thể tạo ngữ cảnh in cho máy in \"{printer_name}\""
        ));
    }
    let dc_guard = DcGuard(hdc);

    let (canvas_w, canvas_h, dpi_x, dpi_y) = unsafe {
        (
            GetDeviceCaps(hdc, HORZRES as i32).max(1) as u32,
            GetDeviceCaps(hdc, VERTRES as i32).max(1) as u32,
            GetDeviceCaps(hdc, LOGPIXELSX as i32).max(72) as u32,
            GetDeviceCaps(hdc, LOGPIXELSY as i32).max(72) as u32,
        )
    };

    let margin_mm = options.margin_preset.mm();
    let margin_x = ((margin_mm / 25.4) * dpi_x as f32).round().max(0.0) as u32;
    let margin_y = ((margin_mm / 25.4) * dpi_y as f32).round().max(0.0) as u32;
    let gutter_x = ((MULTI_UP_GUTTER_MM / 25.4) * dpi_x as f32)
        .round()
        .max(0.0) as u32;
    let gutter_y = ((MULTI_UP_GUTTER_MM / 25.4) * dpi_y as f32)
        .round()
        .max(0.0) as u32;

    let tiles = compute_page_tiles(
        img_w, img_h, canvas_w, canvas_h, margin_x, margin_y, gutter_x, gutter_y, options,
    );
    let first = tiles
        .first()
        .copied()
        .ok_or_else(|| "Không thể tính vùng in hợp lệ".to_string())?;

    let cropped = image::imageops::crop_imm(
        &prepared,
        first.src_x,
        first.src_y,
        first.src_w,
        first.src_h,
    )
    .to_image();
    let (cw, ch) = cropped.dimensions();
    let bgra_bits = rgba_to_bottom_up_bgra_on_white(&cropped);

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: cw as i32,
            biHeight: ch as i32,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: bgra_bits.len() as u32,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        ..Default::default()
    };

    let border_px: [u8; 4] = [208, 200, 196, 255];
    let border_bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: 1,
            biHeight: 1,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 4,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        ..Default::default()
    };
    let border_t = (dpi_x / 180).clamp(1, 3) as i32;

    let clean_doc = if doc_name.trim().is_empty() {
        "ctdozlite - In ảnh"
    } else {
        doc_name.trim()
    };
    let doc_w = to_wide_null(clean_doc)?;
    let di = DOCINFOW {
        cbSize: std::mem::size_of::<DOCINFOW>() as i32,
        lpszDocName: doc_w.as_ptr(),
        lpszOutput: std::ptr::null(),
        lpszDatatype: std::ptr::null(),
        fwType: 0,
    };

    let job_id = unsafe { StartDocW(hdc, &di) };
    if job_id <= 0 {
        return Err("Không thể bắt đầu tác vụ in (người dùng đã hủy hoặc máy in lỗi)".to_string());
    }

    let copies = options.clamped_copies();
    for _ in 0..copies {
        if unsafe { StartPage(hdc) } <= 0 {
            unsafe { AbortDoc(hdc) };
            return Err("Không thể tạo trang in mới".to_string());
        }
        unsafe {
            SetStretchBltMode(hdc, HALFTONE);
            SetBrushOrgEx(hdc, 0, 0, std::ptr::null_mut());
        }
        for tile in &tiles {
            let copied = unsafe {
                StretchDIBits(
                    hdc,
                    tile.dst_x,
                    tile.dst_y,
                    tile.dst_w as i32,
                    tile.dst_h as i32,
                    0,
                    0,
                    cw as i32,
                    ch as i32,
                    bgra_bits.as_ptr().cast(),
                    &bmi,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                )
            };
            if copied <= 0 {
                unsafe { AbortDoc(hdc) };
                return Err("Không thể vẽ dữ liệu ảnh lên trang in".to_string());
            }
            if options.draw_tile_border {
                let dw = tile.dst_w as i32;
                let dh = tile.dst_h as i32;
                let t = border_t.min(dw.max(1)).min(dh.max(1));
                unsafe {
                    StretchDIBits(
                        hdc,
                        tile.dst_x,
                        tile.dst_y,
                        dw,
                        t,
                        0,
                        0,
                        1,
                        1,
                        border_px.as_ptr().cast(),
                        &border_bmi,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                    StretchDIBits(
                        hdc,
                        tile.dst_x,
                        tile.dst_y + dh - t,
                        dw,
                        t,
                        0,
                        0,
                        1,
                        1,
                        border_px.as_ptr().cast(),
                        &border_bmi,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                    StretchDIBits(
                        hdc,
                        tile.dst_x,
                        tile.dst_y,
                        t,
                        dh,
                        0,
                        0,
                        1,
                        1,
                        border_px.as_ptr().cast(),
                        &border_bmi,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                    StretchDIBits(
                        hdc,
                        tile.dst_x + dw - t,
                        tile.dst_y,
                        t,
                        dh,
                        0,
                        0,
                        1,
                        1,
                        border_px.as_ptr().cast(),
                        &border_bmi,
                        DIB_RGB_COLORS,
                        SRCCOPY,
                    );
                }
            }
        }
        if unsafe { EndPage(hdc) } <= 0 {
            unsafe { AbortDoc(hdc) };
            return Err("Lỗi hoàn tất trang in".to_string());
        }
    }

    if unsafe { EndDoc(hdc) } <= 0 {
        unsafe { AbortDoc(hdc) };
        return Err("Lỗi đóng tác vụ in".to_string());
    }

    drop(dc_guard);
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn list_printers_cups() -> Vec<PrinterInfo> {
    let default_out = std::process::Command::new("lpstat")
        .env("LC_ALL", "C")
        .arg("-d")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let printers_out = std::process::Command::new("lpstat")
        .env("LC_ALL", "C")
        .arg("-p")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    parse_lpstat_output(&default_out, &printers_out)
}

#[cfg(not(target_os = "windows"))]
fn print_image_cups(
    rgba: &image::RgbaImage,
    printer_name: &str,
    doc_name: &str,
    options: &PrintOptions,
) -> Result<(), String> {
    let mut page = render_page_rgb(rgba, options, options.quality.render_dpi())?;
    let (img_w, img_h) = rgba.dimensions();
    let (tw, th) = transformed_dimensions(img_w, img_h, options.normalized_rotation());
    if options.orientation.resolve(tw, th) == ResolvedOrientation::Landscape {
        page = image::imageops::rotate90(&page);
    }
    let png_bytes = encode_rgb_png(&page)?;
    let safe_title = if doc_name.trim().is_empty() {
        "ctdozlite-image"
    } else {
        doc_name.trim()
    };

    let unique_id = format!(
        "ctdozlite_print_{}_{}.png",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let tmp_path = std::env::temp_dir().join(unique_id);
    std::fs::write(&tmp_path, &png_bytes)
        .map_err(|e| format!("Không thể tạo tệp tạm để in: {e}"))?;

    let color_opt = match options.color_mode {
        PrintColorMode::Color => "print-color-mode=color",
        PrintColorMode::Grayscale | PrintColorMode::DocumentEnhance => {
            "print-color-mode=monochrome"
        }
    };
    let quality_opt = format!("print-quality={}", options.quality.cups_quality());

    let output = std::process::Command::new("lp")
        .arg("-d")
        .arg(printer_name)
        .arg("-n")
        .arg(options.clamped_copies().to_string())
        .arg("-t")
        .arg(safe_title)
        .arg("-o")
        .arg(format!("media={}", options.paper_size.cups_media()))
        .arg("-o")
        .arg("fit-to-page")
        .arg("-o")
        .arg("orientation-requested=3")
        .arg("-o")
        .arg(color_opt)
        .arg("-o")
        .arg(quality_opt)
        .arg("--")
        .arg(&tmp_path)
        .output();
    let _ = std::fs::remove_file(&tmp_path);

    let out = output.map_err(|e| format!("Không thể chạy lệnh in `lp`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("mã lỗi {}", out.status)
        } else {
            stderr
        };
        return Err(format!("Lỗi gửi lệnh in tới \"{printer_name}\": {detail}"));
    }
    Ok(())
}
