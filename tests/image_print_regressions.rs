use image::{ImageEncoder, Rgba, RgbaImage};
use zalo_rust::image_print::{
    apply_image_transforms, apply_preview_rgba_transforms, compute_page_tiles,
    compute_print_layout, decode_printable_image, effective_print_dpi, list_printers, page_size_mm,
    parse_lpstat_output, render_page_png_bytes, rgba_to_bottom_up_bgra_on_white,
    transformed_dimensions, PaperSize, PrintAlignment, PrintColorMode, PrintFitMode,
    PrintGridLayout, PrintMarginPreset, PrintOptions, PrintOrientation, PrintQuality, PrinterInfo,
    ResolvedOrientation, MAX_PRINT_IMAGE_BYTES,
};

fn encode_png(rgba: &RgbaImage) -> Vec<u8> {
    let mut out = Vec::new();
    let enc = image::codecs::png::PngEncoder::new(&mut out);
    enc.write_image(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
        image::ExtendedColorType::Rgba8,
    )
    .unwrap();
    out
}

#[test]
fn paper_size_and_auto_orientation_match_image_aspect() {
    assert_eq!(
        PrintOrientation::Auto.resolve(1920, 1080),
        ResolvedOrientation::Landscape
    );
    assert_eq!(
        PrintOrientation::Auto.resolve(1080, 1920),
        ResolvedOrientation::Portrait
    );
    assert_eq!(
        PrintOrientation::Auto.resolve(1000, 1000),
        ResolvedOrientation::Portrait
    );
    assert_eq!(
        PrintOrientation::Portrait.resolve(1920, 1080),
        ResolvedOrientation::Portrait
    );
    assert_eq!(
        PrintOrientation::Landscape.resolve(1080, 1920),
        ResolvedOrientation::Landscape
    );

    let (w, h) = page_size_mm(PaperSize::A4, PrintOrientation::Auto, 1600, 900);
    assert!((w - 297.0).abs() < 0.01 && (h - 210.0).abs() < 0.01);

    let (w2, h2) = page_size_mm(PaperSize::Photo4x6, PrintOrientation::Portrait, 1600, 900);
    assert!((w2 - 101.6).abs() < 0.01 && (h2 - 152.4).abs() < 0.01);
}

#[test]
fn fit_in_page_keeps_entire_image_centered_within_margins_without_cropping() {
    let layout = compute_print_layout(1600, 900, 2480, 3508, 120, 120, PrintFitMode::FitInPage)
        .expect("valid layout");
    assert_eq!(
        (layout.src_x, layout.src_y, layout.src_w, layout.src_h),
        (0, 0, 1600, 900)
    );
    assert_eq!(layout.dst_w, 2240);
    assert_eq!(layout.dst_h, 1260);
    assert_eq!(layout.dst_x, 120);
    assert_eq!(layout.dst_y, (3508 - 1260) / 2);
}

#[test]
fn fill_full_page_fills_entire_canvas_and_center_crops_without_distortion() {
    let layout =
        compute_print_layout(2000, 1000, 1000, 1000, 80, 80, PrintFitMode::FillFullPage)
            .expect("valid fill layout");
    assert_eq!(
        (layout.dst_x, layout.dst_y, layout.dst_w, layout.dst_h),
        (0, 0, 1000, 1000)
    );
    assert_eq!(
        (layout.src_x, layout.src_y, layout.src_w, layout.src_h),
        (500, 0, 1000, 1000)
    );

    let tall_layout =
        compute_print_layout(1000, 2000, 1000, 1000, 80, 80, PrintFitMode::FillFullPage)
            .expect("valid tall fill layout");
    assert_eq!(
        (
            tall_layout.src_x,
            tall_layout.src_y,
            tall_layout.src_w,
            tall_layout.src_h
        ),
        (0, 500, 1000, 1000)
    );
}

#[test]
fn decode_and_bottom_up_bgra_composite_alpha_onto_white() {
    let mut img = RgbaImage::new(2, 2);
    img.put_pixel(0, 0, Rgba([255, 0, 0, 255]));
    img.put_pixel(1, 0, Rgba([0, 0, 0, 0]));
    img.put_pixel(0, 1, Rgba([0, 255, 0, 255]));
    img.put_pixel(1, 1, Rgba([0, 0, 255, 128]));

    let encoded = encode_png(&img);
    let decoded = decode_printable_image(&encoded).expect("decode valid png");
    assert_eq!(decoded.dimensions(), (2, 2));

    let bgra = rgba_to_bottom_up_bgra_on_white(&decoded);
    assert_eq!(bgra.len(), 2 * 2 * 4);
    assert_eq!(&bgra[0..4], &[0, 255, 0, 255]);
    assert_eq!(&bgra[4..8], &[255, 127, 127, 255]);
    assert_eq!(&bgra[8..12], &[0, 0, 255, 255]);
    assert_eq!(&bgra[12..16], &[255, 255, 255, 255]);

    assert!(decode_printable_image(&[]).is_err());
    let oversized = vec![0u8; MAX_PRINT_IMAGE_BYTES + 1];
    assert!(decode_printable_image(&oversized).is_err());
}

/// CRC-32 (IEEE) as used by PNG chunks, computed bitwise for fixtures.
fn png_chunk_crc(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[test]
fn decode_printable_image_rejects_header_claimed_oversize_before_decode() {
    let mut claimed = encode_png(&RgbaImage::new(2, 2));
    claimed[16..20].copy_from_slice(&100_000u32.to_be_bytes());
    claimed[20..24].copy_from_slice(&100_000u32.to_be_bytes());
    let crc = png_chunk_crc(&claimed[12..29]);
    claimed[29..33].copy_from_slice(&crc.to_be_bytes());
    let err = decode_printable_image(&claimed).expect_err("claimed oversize rejected");
    assert!(err.contains("Độ phân giải ảnh quá lớn"), "{err}");
    assert!(err.contains("100000×100000"), "{err}");
    assert!(err.contains("12000"), "{err}");

    let wide = encode_png(&RgbaImage::new(12_001, 1));
    let err = decode_printable_image(&wide).expect_err("valid oversize rejected");
    assert!(err.contains("Độ phân giải ảnh quá lớn"), "{err}");
}

#[test]
fn render_page_png_bytes_applies_margins_for_fit_and_bleed_for_full_page() {
    let solid_blue = RgbaImage::from_pixel(400, 400, Rgba([20, 80, 220, 255]));
    let fit_opts = PrintOptions {
        paper_size: PaperSize::A5,
        orientation: PrintOrientation::Portrait,
        fit_mode: PrintFitMode::FitInPage,
        margin_preset: PrintMarginPreset::Normal,
        ..Default::default()
    };
    let fit_png = render_page_png_bytes(&solid_blue, &fit_opts, 120).expect("fit png");
    let fit_img = image::load_from_memory(&fit_png).unwrap().into_rgb8();
    assert!(fit_img.height() > fit_img.width());
    assert_eq!(fit_img.get_pixel(0, 0).0, [255, 255, 255]);
    assert_eq!(
        fit_img
            .get_pixel(fit_img.width() / 2, fit_img.height() / 2)
            .0,
        [20, 80, 220]
    );

    let bleed_opts = PrintOptions {
        fit_mode: PrintFitMode::FillFullPage,
        margin_preset: PrintMarginPreset::None,
        ..fit_opts.clone()
    };
    let bleed_png = render_page_png_bytes(&solid_blue, &bleed_opts, 120).expect("bleed png");
    let bleed_img = image::load_from_memory(&bleed_png).unwrap().into_rgb8();
    assert_eq!(bleed_img.get_pixel(0, 0).0, [20, 80, 220]);
    assert_eq!(
        bleed_img
            .get_pixel(bleed_img.width() - 1, bleed_img.height() - 1)
            .0,
        [20, 80, 220]
    );

    let full_with_margin_opts = PrintOptions {
        fit_mode: PrintFitMode::FillFullPage,
        margin_preset: PrintMarginPreset::Normal,
        ..fit_opts
    };
    let margin_png =
        render_page_png_bytes(&solid_blue, &full_with_margin_opts, 120).expect("margin png");
    let margin_img = image::load_from_memory(&margin_png).unwrap().into_rgb8();
    assert_eq!(margin_img.get_pixel(0, 0).0, [255, 255, 255]);
    assert_eq!(
        margin_img
            .get_pixel(margin_img.width() / 2, margin_img.height() / 2)
            .0,
        [20, 80, 220]
    );
}

#[test]
fn parse_lpstat_output_extracts_default_and_printers_sorted() {
    let default_out = "system default destination: Canon_LBP2900\n";
    let printers_out = "\
printer Zebra_ZD420 is idle.  enabled since Mon 01 Jan 2026\n\
printer Canon_LBP2900 is idle.  enabled since Mon 01 Jan 2026\n\
printer canon_lbp2900 is idle.\n\
printer Brother_DCP disabled since Tue 02 Jan 2026\n";
    let parsed = parse_lpstat_output(default_out, printers_out);
    assert_eq!(
        parsed,
        vec![
            PrinterInfo {
                name: "Canon_LBP2900".into(),
                is_default: true,
                is_offline: false,
            },
            PrinterInfo {
                name: "Brother_DCP".into(),
                is_default: false,
                is_offline: true,
            },
            PrinterInfo {
                name: "Zebra_ZD420".into(),
                is_default: false,
                is_offline: false,
            },
        ]
    );
}

#[test]
fn print_options_serde_defaults_and_copies_clamping() {
    let opts: PrintOptions = serde_json::from_str("{}").expect("empty object deserializes");
    assert_eq!(opts.paper_size, PaperSize::A4);
    assert_eq!(opts.orientation, PrintOrientation::Auto);
    assert_eq!(opts.fit_mode, PrintFitMode::FitInPage);
    assert_eq!(opts.clamped_copies(), 1);
    assert_eq!(opts.clamped_scale_percent(), 100);

    let custom = PrintOptions {
        printer_name: "HP LaserJet".into(),
        paper_size: PaperSize::Photo4x6,
        orientation: PrintOrientation::Landscape,
        fit_mode: PrintFitMode::FillFullPage,
        copies: 250,
        color_mode: PrintColorMode::DocumentEnhance,
        margin_preset: PrintMarginPreset::Narrow,
        grid_layout: PrintGridLayout::Four,
        scale_percent: 120,
        alignment: PrintAlignment::End,
        quality: PrintQuality::High,
        draw_tile_border: true,
        rotation_quarter_turns: 3,
        flip_horizontal: true,
        flip_vertical: false,
    };
    assert_eq!(custom.clamped_copies(), 99);
    assert_eq!(custom.clamped_scale_percent(), 120);
    let roundtrip: PrintOptions =
        serde_json::from_str(&serde_json::to_string(&custom).unwrap()).unwrap();
    assert_eq!(roundtrip, custom);
}

#[test]
fn transforms_rotate_flip_and_color_modes_produce_expected_pixels() {
    assert_eq!(transformed_dimensions(400, 200, 0), (400, 200));
    assert_eq!(transformed_dimensions(400, 200, 1), (200, 400));
    assert_eq!(transformed_dimensions(400, 200, 2), (400, 200));
    assert_eq!(transformed_dimensions(400, 200, 3), (200, 400));

    let mut img = RgbaImage::new(4, 2);
    for y in 0..2 {
        for x in 0..4 {
            let px = match (x < 2, y == 0) {
                (true, true) => Rgba([250, 20, 20, 255]),
                (false, true) => Rgba([20, 250, 20, 255]),
                (true, false) => Rgba([20, 20, 250, 255]),
                (false, false) => Rgba([220, 200, 40, 255]),
            };
            img.put_pixel(x, y, px);
        }
    }

    let mut rot_opts = PrintOptions::default();
    rot_opts.rotate_cw();
    let rot90 = apply_image_transforms(&img, &rot_opts);
    assert_eq!(rot90.dimensions(), (2, 4));
    assert_eq!(rot90.get_pixel(0, 0).0, [20, 20, 250, 255]);
    assert_eq!(rot90.get_pixel(1, 0).0, [250, 20, 20, 255]);

    rot_opts.rotate_cw();
    let rot180 = apply_image_transforms(&img, &rot_opts);
    assert_eq!(rot180.dimensions(), (4, 2));
    assert_eq!(rot180.get_pixel(0, 0).0, [220, 200, 40, 255]);

    rot_opts.rotate_cw();
    let rot270 = apply_image_transforms(&img, &rot_opts);
    assert_eq!(rot270.dimensions(), (2, 4));
    assert_eq!(rot270.get_pixel(0, 0).0, [20, 250, 20, 255]);

    let flip_h = apply_image_transforms(
        &img,
        &PrintOptions {
            flip_horizontal: true,
            ..Default::default()
        },
    );
    assert_eq!(flip_h.get_pixel(0, 0).0, [20, 250, 20, 255]);

    let flip_v = apply_image_transforms(
        &img,
        &PrintOptions {
            flip_vertical: true,
            ..Default::default()
        },
    );
    assert_eq!(flip_v.get_pixel(0, 0).0, [20, 20, 250, 255]);

    let gray = apply_image_transforms(
        &img,
        &PrintOptions {
            color_mode: PrintColorMode::Grayscale,
            ..Default::default()
        },
    );
    let g0 = gray.get_pixel(0, 0).0;
    assert_eq!(g0[0], g0[1]);
    assert_eq!(g0[1], g0[2]);
    assert_eq!(g0[3], 255);
    assert_eq!(g0[0], ((54 * 250 + 183 * 20 + 19 * 20 + 128) >> 8) as u8);

    let (pw, ph, pbytes) = apply_preview_rgba_transforms(
        4,
        2,
        img.as_raw(),
        &PrintOptions {
            rotation_quarter_turns: 1,
            color_mode: PrintColorMode::Grayscale,
            ..Default::default()
        },
    )
    .expect("preview transforms succeed");
    assert_eq!((pw, ph), (2, 4));
    assert_eq!(pbytes.len(), 2 * 4 * 4);
    assert_eq!(pbytes[0], pbytes[1]);

    let mut doc = RgbaImage::from_pixel(16, 16, Rgba([220, 220, 220, 255]));
    doc.put_pixel(4, 4, Rgba([30, 30, 30, 255]));
    doc.put_pixel(5, 4, Rgba([30, 30, 30, 255]));
    let doc_out = apply_image_transforms(
        &doc,
        &PrintOptions {
            color_mode: PrintColorMode::DocumentEnhance,
            ..Default::default()
        },
    );
    assert_eq!(doc_out.get_pixel(0, 0).0, [255, 255, 255, 255]);
    assert!(doc_out.get_pixel(4, 4).0[0] <= 25);
}

#[test]
fn multi_up_grid_scale_and_alignment_place_tiles_within_bounds() {
    for (grid, expected) in [
        (PrintGridLayout::One, 1),
        (PrintGridLayout::Two, 2),
        (PrintGridLayout::Four, 4),
        (PrintGridLayout::Nine, 9),
    ] {
        let opts = PrintOptions {
            grid_layout: grid,
            margin_preset: PrintMarginPreset::Narrow,
            ..Default::default()
        };
        let tiles = compute_page_tiles(1600, 900, 2000, 2800, 100, 100, 40, 40, &opts);
        assert_eq!(tiles.len(), expected);
        for i in 0..tiles.len() {
            let a = tiles[i];
            assert!(a.dst_x >= 100 && a.dst_y >= 100);
            assert!(a.dst_x + a.dst_w as i32 <= 1900);
            assert!(a.dst_y + a.dst_h as i32 <= 2700);
            for b in &tiles[(i + 1)..] {
                let separated = a.dst_x + a.dst_w as i32 <= b.dst_x
                    || b.dst_x + b.dst_w as i32 <= a.dst_x
                    || a.dst_y + a.dst_h as i32 <= b.dst_y
                    || b.dst_y + b.dst_h as i32 <= a.dst_y;
                assert!(separated, "tiles {i} overlapped: {a:?} vs {b:?}");
            }
        }
    }

    let base = compute_page_tiles(
        1600,
        900,
        2000,
        2800,
        100,
        100,
        40,
        40,
        &PrintOptions::default(),
    )[0];
    let half = compute_page_tiles(
        1600,
        900,
        2000,
        2800,
        100,
        100,
        40,
        40,
        &PrintOptions {
            scale_percent: 50,
            ..Default::default()
        },
    )[0];
    assert_eq!(half.dst_w, base.dst_w / 2);
    assert!(half.dst_h.abs_diff(base.dst_h / 2) <= 1);

    let zoom_in = compute_page_tiles(
        1600,
        900,
        2000,
        2800,
        100,
        100,
        40,
        40,
        &PrintOptions {
            scale_percent: 150,
            ..Default::default()
        },
    )[0];
    assert!(zoom_in.dst_x >= 100 && zoom_in.dst_x + zoom_in.dst_w as i32 <= 1900);
    assert!(zoom_in.dst_y >= 100 && zoom_in.dst_y + zoom_in.dst_h as i32 <= 2700);
    assert!(zoom_in.src_w < 1600);

    let start_tile = compute_page_tiles(
        1600,
        900,
        2000,
        2800,
        100,
        100,
        40,
        40,
        &PrintOptions {
            alignment: PrintAlignment::Start,
            ..Default::default()
        },
    )[0];
    let center_tile = compute_page_tiles(
        1600,
        900,
        2000,
        2800,
        100,
        100,
        40,
        40,
        &PrintOptions {
            alignment: PrintAlignment::Center,
            ..Default::default()
        },
    )[0];
    let end_tile = compute_page_tiles(
        1600,
        900,
        2000,
        2800,
        100,
        100,
        40,
        40,
        &PrintOptions {
            alignment: PrintAlignment::End,
            ..Default::default()
        },
    )[0];
    assert!(start_tile.dst_y < center_tile.dst_y && center_tile.dst_y < end_tile.dst_y);
}

#[test]
fn effective_print_dpi_and_all_paper_sizes_are_consistent() {
    let mut media_set = std::collections::HashSet::new();
    for paper in PaperSize::ALL {
        let (w, h) = paper.dimensions_mm();
        assert!(w > 0.0 && h > 0.0);
        assert!(!paper.label().is_empty());
        assert!(!paper.short_label().is_empty());
        assert!(media_set.insert(paper.cups_media()));
    }
    assert_eq!(media_set.len(), 8);

    let a3_dpi = effective_print_dpi(
        1000,
        800,
        &PrintOptions {
            paper_size: PaperSize::A3,
            ..Default::default()
        },
    )
    .expect("a3 dpi");
    let a6_dpi = effective_print_dpi(
        1000,
        800,
        &PrintOptions {
            paper_size: PaperSize::A6,
            ..Default::default()
        },
    )
    .expect("a6 dpi");
    assert!(a6_dpi > a3_dpi * 2);

    let (tw, th) = transformed_dimensions(1600, 900, 1);
    assert_eq!(
        PrintOrientation::Auto.resolve(tw, th),
        ResolvedOrientation::Portrait
    );
}

#[test]
fn legacy_print_options_json_deserializes_with_safe_defaults() {
    let legacy = r#"{
        "printer_name": "HP LaserJet",
        "paper_size": "Letter",
        "orientation": "Landscape",
        "fit_mode": "FillFullPage",
        "copies": 300
    }"#;
    let opts: PrintOptions = serde_json::from_str(legacy).expect("legacy json deserializes");
    assert_eq!(opts.printer_name, "HP LaserJet");
    assert_eq!(opts.paper_size, PaperSize::Letter);
    assert_eq!(opts.orientation, PrintOrientation::Landscape);
    assert_eq!(opts.fit_mode, PrintFitMode::FillFullPage);
    assert_eq!(opts.clamped_copies(), 99);
    assert_eq!(opts.clamped_scale_percent(), 100);
    assert_eq!(opts.color_mode, PrintColorMode::Color);
    assert_eq!(opts.margin_preset, PrintMarginPreset::Normal);
    assert_eq!(opts.grid_layout, PrintGridLayout::One);
    assert_eq!(opts.alignment, PrintAlignment::Center);
    assert_eq!(opts.quality, PrintQuality::Standard);
    assert!(!opts.draw_tile_border);
    assert_eq!(opts.normalized_rotation(), 0);
    assert!(!opts.flip_horizontal);
    assert!(!opts.flip_vertical);

    let clamp_low = PrintOptions {
        scale_percent: 5,
        ..Default::default()
    };
    let clamp_high = PrintOptions {
        scale_percent: 999,
        ..Default::default()
    };
    assert_eq!(clamp_low.clamped_scale_percent(), 25);
    assert_eq!(clamp_high.clamped_scale_percent(), 200);
}

#[cfg(target_os = "windows")]
#[test]
fn windows_list_printers_returns_unique_valid_entries() {
    let printers = list_printers();
    let mut seen = std::collections::HashSet::new();
    let mut default_count = 0usize;
    for p in &printers {
        assert!(!p.name.trim().is_empty());
        assert!(seen.insert(p.name.to_ascii_lowercase()));
        if p.is_default {
            default_count += 1;
        }
    }
    assert!(default_count <= 1);
}
