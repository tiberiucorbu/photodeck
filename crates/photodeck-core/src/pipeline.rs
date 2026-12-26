use fast_image_resize::{images::{Image, ImageRef}, FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{imageops, DynamicImage, Rgba, RgbaImage};
use photodeck_proto::{EditOp, Histogram, RedEyeSpot, RetouchStroke};

/// Apply EXIF orientation tag (1..=8) to bring raw pixels upright.
pub fn apply_exif_orientation(img: RgbaImage, orientation: Option<u32>) -> RgbaImage {
    match orientation.unwrap_or(1) {
        2 => imageops::flip_horizontal(&img),
        3 => imageops::rotate180(&img),
        4 => imageops::flip_vertical(&img),
        5 => imageops::flip_horizontal(&imageops::rotate90(&img)),
        6 => imageops::rotate90(&img),
        7 => imageops::flip_horizontal(&imageops::rotate270(&img)),
        8 => imageops::rotate270(&img),
        _ => img,
    }
}

/// High-quality Lanczos-3 downscale using SIMD-accelerated `fast_image_resize`.
/// Never upscales beyond the original image dimensions.
pub fn resize_fit_lanczos3(img: &RgbaImage, max_dim: u32) -> RgbaImage {
    resize_fit(img, max_dim, FilterType::Lanczos3)
}

/// Fast SIMD-accelerated downscale for thumbnails (Bilinear is ~3x faster than Lanczos3 on 24MP inputs).
pub fn resize_fit_fast(img: &RgbaImage, max_dim: u32) -> RgbaImage {
    resize_fit(img, max_dim, FilterType::Bilinear)
}

fn resize_fit(img: &RgbaImage, max_dim: u32, filter: FilterType) -> RgbaImage {
    let (w, h) = img.dimensions();
    if max_dim == 0 || (w <= max_dim && h <= max_dim) {
        return img.clone();
    }
    let scale = max_dim as f32 / w.max(h) as f32;
    let dst_w = ((w as f32 * scale).round() as u32).max(1);
    let dst_h = ((h as f32 * scale).round() as u32).max(1);

    let Ok(src) = ImageRef::new(w, h, img.as_raw(), PixelType::U8x4) else {
        return imageops::resize(img, dst_w, dst_h, imageops::FilterType::Triangle);
    };
    let mut dst = Image::new(dst_w, dst_h, PixelType::U8x4);
    let mut resizer = Resizer::new();
    let opts = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(filter));
    if resizer.resize(&src, &mut dst, Some(&opts)).is_ok() {
        if let Some(out) = RgbaImage::from_raw(dst_w, dst_h, dst.into_vec()) {
            return out;
        }
    }
    imageops::resize(img, dst_w, dst_h, imageops::FilterType::Triangle)
}

/// Decode raw image bytes once, apply EXIF orientation, and return a screen-sized working base
/// (`max_dim`) alongside the original `(width, height)` for instant in-memory interactive editing.
pub fn decode_base_from_bytes(
    bytes: &[u8],
    max_dim: u32,
) -> Result<(RgbaImage, u32, u32), image::ImageError> {
    let exif_meta = crate::exif::read_exif_from_bytes(bytes);
    let decoded = image::load_from_memory(bytes)?;
    let oriented = apply_exif_orientation(decoded.to_rgba8(), exif_meta.orientation);
    let (orig_w, orig_h) = oriented.dimensions();
    let base = if orig_w.max(orig_h) > max_dim {
        resize_fit_fast(&oriented, max_dim)
    } else {
        oriented
    };
    Ok((base, orig_w, orig_h))
}

/// Apply the complete non-destructive edit stack to an RGBA image.
pub fn apply_edit_stack(mut img: RgbaImage, ops: &[EditOp]) -> RgbaImage {
    for op in ops {
        img = apply_single_op(img, op);
    }
    img
}

/// Decode raw bytes, orient via EXIF, apply edits, and optionally fit within `max_dim`.
pub fn render_from_bytes(
    bytes: &[u8],
    ops: &[EditOp],
    max_dim: Option<u32>,
) -> Result<(RgbaImage, u32, u32), image::ImageError> {
    let exif_meta = crate::exif::read_exif_from_bytes(bytes);
    let decoded = image::load_from_memory(bytes)?;
    let oriented = apply_exif_orientation(decoded.to_rgba8(), exif_meta.orientation);
    let (orig_w, orig_h) = oriented.dimensions();

    // Optimization: if no spatial crop/straighten depends on full pixel grid, we can pre-scale
    // huge images (e.g. 24MP) to 2x target before running pixel filters so thumbnails stay <20ms.
    let working = if let Some(max_d) = max_dim {
        let pre_limit = (max_d * 2).max(512);
        if orig_w.max(orig_h) > pre_limit {
            resize_fit_lanczos3(&oriented, pre_limit)
        } else {
            oriented
        }
    } else {
        oriented
    };

    let edited = apply_edit_stack(working, ops);
    let final_img = match max_dim {
        Some(max_d) => resize_fit_lanczos3(&edited, max_d),
        None => edited,
    };
    Ok((final_img, orig_w, orig_h))
}

/// Encode an `RgbaImage` as JPEG bytes at the given quality (1..=100).
pub fn encode_jpeg(img: &RgbaImage, quality: u8) -> Result<Vec<u8>, image::ImageError> {
    let rgb = DynamicImage::ImageRgba8(img.clone()).to_rgb8();
    let mut buf = Vec::new();
    let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
    encoder.encode_image(&rgb)?;
    Ok(buf)
}

/// Encode an `RgbaImage` in `"jpeg"`, `"png"`, or `"webp"` format for Export to Folder.
pub fn encode_format(
    img: &RgbaImage,
    format: &str,
    quality: u8,
) -> Result<(Vec<u8>, &'static str), image::ImageError> {
    match format.to_ascii_lowercase().as_str() {
        "png" => {
            let mut buf = Vec::new();
            DynamicImage::ImageRgba8(img.clone())
                .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)?;
            Ok((buf, "png"))
        }
        "webp" => {
            let mut buf = Vec::new();
            DynamicImage::ImageRgba8(img.clone())
                .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::WebP)?;
            Ok((buf, "webp"))
        }
        _ => Ok((encode_jpeg(img, quality.clamp(40, 100))?, "jpg")),
    }
}

/// Decode either a standard image or (when `raw` feature is enabled) a camera RAW image into RGBA.
/// Wraps decoder internals in `catch_unwind` so malformed/corrupted files can never crash a worker.
pub fn decode_any_from_bytes(
    bytes: &[u8],
    is_raw: bool,
    max_dim: Option<u32>,
) -> Result<(RgbaImage, u32, u32), String> {
    let decoded_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if is_raw {
            #[cfg(feature = "raw")]
            {
                crate::raw::decode_raw_bytes(bytes)
            }
            #[cfg(not(feature = "raw"))]
            {
                Err("RAW decoding requires the `raw` feature".to_string())
            }
        } else {
            let exif_meta = crate::exif::read_exif_from_bytes(bytes);
            let decoded = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
            Ok(apply_exif_orientation(decoded.to_rgba8(), exif_meta.orientation))
        }
    }));

    let oriented = match decoded_res {
        Ok(Ok(img)) => img,
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err("decoder panicked on malformed file".to_string()),
    };

    let (orig_w, orig_h) = oriented.dimensions();
    let out = match max_dim {
        Some(d) if orig_w.max(orig_h) > d => resize_fit_fast(&oriented, d),
        _ => oriented,
    };
    Ok((out, orig_w, orig_h))
}

/// Generate a clean dark-studio placeholder JPEG when an individual file is corrupted/unreadable
/// so the grid never breaks.
pub fn render_unreadable_placeholder_jpeg(max_dim: u32) -> Vec<u8> {
    let w = max_dim.clamp(96, 480);
    let h = ((w * 3) / 4).max(72);
    let mut img = RgbaImage::from_pixel(w, h, Rgba([24, 28, 36, 255]));
    // Subtle diagonal muted cross inside center box
    let cx = w / 2;
    let cy = h / 2;
    let r = (h / 6).max(12);
    for d in -(r as i32)..=(r as i32) {
        for thick in -1i32..=1 {
            let x1 = (cx as i32 + d + thick).clamp(0, w as i32 - 1) as u32;
            let y1 = (cy as i32 + d).clamp(0, h as i32 - 1) as u32;
            let x2 = (cx as i32 + d + thick).clamp(0, w as i32 - 1) as u32;
            let y2 = (cy as i32 - d).clamp(0, h as i32 - 1) as u32;
            img.put_pixel(x1, y1, Rgba([130, 140, 158, 255]));
            img.put_pixel(x2, y2, Rgba([130, 140, 158, 255]));
        }
    }
    draw_watermark(&mut img, "CANNOT READ");
    encode_jpeg(&img, 78).unwrap_or_default()
}

/// Render a full-quality edited image for Export / Safe Baked Save, with optional bottom-right watermark.
pub fn render_export_image(
    bytes: &[u8],
    is_raw: bool,
    ops: &[EditOp],
    max_dim: Option<u32>,
    watermark: Option<&str>,
) -> Result<RgbaImage, String> {
    let (base, _, _) = decode_any_from_bytes(bytes, is_raw, None)?;
    let mut edited = if ops.is_empty() {
        base
    } else {
        apply_edit_stack(base, ops)
    };
    if let Some(d) = max_dim {
        if d > 0 && edited.width().max(edited.height()) > d {
            edited = resize_fit_lanczos3(&edited, d);
        }
    }
    if let Some(wm) = watermark.map(str::trim).filter(|s| !s.is_empty()) {
        draw_watermark(&mut edited, wm);
    }
    Ok(edited)
}

/// Subtle bottom-right text watermark using a tiny built-in 5x7 ASCII bitmap font (zero font deps).
pub fn draw_watermark(img: &mut RgbaImage, text: &str) {
    let (w, h) = img.dimensions();
    if w < 60 || h < 40 {
        return;
    }
    let scale = ((w.min(h) / 360).max(1)).min(6);
    let chars: Vec<char> = text.chars().take(48).collect();
    let char_w = 6 * scale;
    let text_w = chars.len() as u32 * char_w;
    let text_h = 7 * scale;
    let pad_x = 6 * scale;
    let pad_y = 4 * scale;
    let margin = 10 * scale;

    let box_w = text_w + pad_x * 2;
    let box_h = text_h + pad_y * 2;
    if box_w + margin >= w || box_h + margin >= h {
        return;
    }
    let bx0 = w - margin - box_w;
    let by0 = h - margin - box_h;

    // Translucent dark backdrop pill
    for y in by0..(by0 + box_h).min(h) {
        for x in bx0..(bx0 + box_w).min(w) {
            let p = img.get_pixel_mut(x, y);
            p.0[0] = (p.0[0] as f32 * 0.52) as u8;
            p.0[1] = (p.0[1] as f32 * 0.52) as u8;
            p.0[2] = (p.0[2] as f32 * 0.52) as u8;
        }
    }

    // Crisp white glyph pixels
    for (ci, ch) in chars.iter().enumerate() {
        let rows = glyph_5x7(*ch);
        let gx0 = bx0 + pad_x + ci as u32 * char_w;
        let gy0 = by0 + pad_y;
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5u32 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = gx0 + rx * scale + sx;
                            let py = gy0 + ry as u32 * scale + sy;
                            if px < w && py < h {
                                let p = img.get_pixel_mut(px, py);
                                p.0[0] = ((p.0[0] as u16 * 20 + 255 * 80) / 100) as u8;
                                p.0[1] = ((p.0[1] as u16 * 20 + 255 * 80) / 100) as u8;
                                p.0[2] = ((p.0[2] as u16 * 20 + 255 * 80) / 100) as u8;
                            }
                        }
                    }
                }
            }
        }
    }
}

fn glyph_5x7(c: char) -> [u8; 7] {
    match c.to_ascii_uppercase() {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10001, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0' => [0b01110, 0b10011, 0b10101, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        '@' => [0b01110, 0b10001, 0b10111, 0b10101, 0b10110, 0b10000, 0b01110],
        '©' => [0b01110, 0b10001, 0b10110, 0b10100, 0b10110, 0b10001, 0b01110],
        ':' => [0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000],
        _ => [0b00000; 7],
    }
}

/// Compute 256-bin RGB + Luma histogram for the live inspector panel.
pub fn compute_histogram(img: &RgbaImage) -> Histogram {
    let mut r = vec![0u32; 256];
    let mut g = vec![0u32; 256];
    let mut b = vec![0u32; 256];
    let mut luma = vec![0u32; 256];

    for p in img.pixels() {
        let [pr, pg, pb, _] = p.0;
        r[pr as usize] += 1;
        g[pg as usize] += 1;
        b[pb as usize] += 1;
        let y = ((pr as u32 * 54 + pg as u32 * 183 + pb as u32 * 19) >> 8).min(255) as usize;
        luma[y] += 1;
    }

    Histogram { r, g, b, luma }
}

fn apply_single_op(mut img: RgbaImage, op: &EditOp) -> RgbaImage {
    match op {
        &EditOp::Rotate { turns } => match turns % 4 {
            1 => imageops::rotate90(&img),
            2 => imageops::rotate180(&img),
            3 => imageops::rotate270(&img),
            _ => img,
        },
        &EditOp::Crop {
            left,
            top,
            right,
            bottom,
        } => {
            let (w, h) = img.dimensions();
            let x0 = (left.clamp(0.0, 1.0) * w as f32).round() as u32;
            let y0 = (top.clamp(0.0, 1.0) * h as f32).round() as u32;
            let x1 = (right.clamp(0.0, 1.0) * w as f32).round() as u32;
            let y1 = (bottom.clamp(0.0, 1.0) * h as f32).round() as u32;
            let cw = x1.saturating_sub(x0).max(1).min(w.saturating_sub(x0));
            let ch = y1.saturating_sub(y0).max(1).min(h.saturating_sub(y0));
            if cw > 0 && ch > 0 {
                imageops::crop_imm(&img, x0, y0, cw, ch).to_image()
            } else {
                img
            }
        }
        &EditOp::Straighten { angle_deg } => {
            if angle_deg.abs() < 0.05 {
                return img;
            }
            apply_straighten(&img, angle_deg.clamp(-15.0, 15.0))
        }
        EditOp::AutoContrast => {
            apply_auto_contrast(&mut img, 0.005, 0.995);
            img
        }
        EditOp::AutoColor => {
            apply_auto_color(&mut img, 0.005, 0.995, 0.72);
            img
        }
        EditOp::FeelingLucky => {
            apply_auto_color(&mut img, 0.005, 0.995, 0.65);
            apply_auto_contrast(&mut img, 0.006, 0.994);
            apply_saturation(&mut img, 0.14);
            img
        }
        &EditOp::Tuning {
            fill_light,
            highlights,
            shadows,
            color_temp,
        } => {
            apply_tuning(&mut img, fill_light, highlights, shadows, color_temp);
            img
        }
        EditOp::Bw => {
            for p in img.pixels_mut() {
                let y = (0.2126 * p.0[0] as f32 + 0.7152 * p.0[1] as f32 + 0.0722 * p.0[2] as f32)
                    .clamp(0.0, 255.0) as u8;
                p.0[0] = y;
                p.0[1] = y;
                p.0[2] = y;
            }
            img
        }
        EditOp::Sepia => {
            for p in img.pixels_mut() {
                let (r, g, b) = (p.0[0] as f32, p.0[1] as f32, p.0[2] as f32);
                p.0[0] = (0.393 * r + 0.769 * g + 0.189 * b).clamp(0.0, 255.0) as u8;
                p.0[1] = (0.349 * r + 0.686 * g + 0.168 * b).clamp(0.0, 255.0) as u8;
                p.0[2] = (0.272 * r + 0.534 * g + 0.131 * b).clamp(0.0, 255.0) as u8;
            }
            img
        }
        EditOp::Warmify => {
            apply_tuning(&mut img, 0.05, 0.0, 0.05, 0.28);
            apply_saturation(&mut img, 0.08);
            img
        }
        &EditOp::Saturation { amount } => {
            apply_saturation(&mut img, amount.clamp(-1.0, 1.0));
            img
        }
        &EditOp::Sharpen { amount } => {
            if amount <= 0.01 {
                return img;
            }
            apply_unsharp_mask(&img, amount.clamp(0.0, 3.0))
        }
        &EditOp::Vignette { strength, radius } => {
            apply_vignette(&mut img, strength.clamp(0.0, 1.0), radius.clamp(0.1, 1.0));
            img
        }
        EditOp::Invert => {
            for p in img.pixels_mut() {
                p.0[0] = 255 - p.0[0];
                p.0[1] = 255 - p.0[1];
                p.0[2] = 255 - p.0[2];
            }
            img
        }
        &EditOp::Clarity { amount } => {
            if amount <= 0.01 {
                return img;
            }
            apply_clarity(&img, amount.clamp(0.0, 1.0))
        }
        &EditOp::FilteredBw { hue_deg } => {
            apply_filtered_bw(&mut img, hue_deg);
            img
        }
        &EditOp::GraduatedTint {
            hue_deg,
            strength,
            horizon,
        } => {
            apply_graduated_tint(&mut img, hue_deg, strength.clamp(0.0, 1.0), horizon.clamp(0.1, 0.95));
            img
        }
        &EditOp::FocalBw {
            center_x,
            center_y,
            radius,
            softness,
        } => {
            apply_focal_bw(
                &mut img,
                center_x.clamp(0.0, 1.0),
                center_y.clamp(0.0, 1.0),
                radius.clamp(0.05, 0.95),
                softness.clamp(0.02, 0.8),
            );
            img
        }
        &EditOp::SoftFocus {
            center_x,
            center_y,
            radius,
            amount,
        } => {
            if amount <= 0.01 {
                return img;
            }
            apply_soft_focus(
                &img,
                center_x.clamp(0.0, 1.0),
                center_y.clamp(0.0, 1.0),
                radius.clamp(0.05, 0.95),
                amount.clamp(0.0, 1.0),
            )
        }
        EditOp::TextOverlay {
            text,
            x,
            y,
            size,
            color,
        } => {
            apply_text_overlay(&mut img, text, *x, *y, *size, color);
            img
        }
        EditOp::Retouch { strokes } => {
            apply_retouch(&mut img, strokes);
            img
        }
        EditOp::RedEye { spots } => {
            apply_red_eye(&mut img, spots);
            img
        }
        EditOp::VideoTrim { .. } => img,
    }
}

/// Rotate by `angle_deg` using bilinear sampling and automatically crop to the largest
/// inscribed same-aspect rectangle to avoid empty corner triangles.
fn apply_straighten(img: &RgbaImage, angle_deg: f32) -> RgbaImage {
    let (w, h) = img.dimensions();
    let rad = angle_deg.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();
    let abs_cos = cos_a.abs();
    let abs_sin = sin_a.abs();

    let wf = w as f32;
    let hf = h as f32;
    // Inscribed rectangle preserving aspect ratio inside rotated bounds:
    let scale = (wf / (wf * abs_cos + hf * abs_sin)).min(hf / (hf * abs_cos + wf * abs_sin));
    let out_w = ((wf * scale).floor() as u32).max(1);
    let out_h = ((hf * scale).floor() as u32).max(1);

    let cx_src = (wf - 1.0) * 0.5;
    let cy_src = (hf - 1.0) * 0.5;
    let cx_dst = (out_w as f32 - 1.0) * 0.5;
    let cy_dst = (out_h as f32 - 1.0) * 0.5;

    let mut out = RgbaImage::new(out_w, out_h);
    for y in 0..out_h {
        let dy = y as f32 - cy_dst;
        for x in 0..out_w {
            let dx = x as f32 - cx_dst;
            let sx = dx * cos_a + dy * sin_a + cx_src;
            let sy = -dx * sin_a + dy * cos_a + cy_src;
            out.put_pixel(x, y, sample_bilinear(img, sx, sy));
        }
    }
    out
}

#[inline]
fn sample_bilinear(img: &RgbaImage, x: f32, y: f32) -> Rgba<u8> {
    let (w, h) = img.dimensions();
    let x = x.clamp(0.0, (w - 1) as f32);
    let y = y.clamp(0.0, (h - 1) as f32);
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;

    let p00 = img.get_pixel(x0, y0).0;
    let p10 = img.get_pixel(x1, y0).0;
    let p01 = img.get_pixel(x0, y1).0;
    let p11 = img.get_pixel(x1, y1).0;

    let mut out = [0u8; 4];
    for c in 0..4 {
        let top = p00[c] as f32 * (1.0 - fx) + p10[c] as f32 * fx;
        let bot = p01[c] as f32 * (1.0 - fx) + p11[c] as f32 * fx;
        out[c] = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
    }
    Rgba(out)
}

fn percentile_bounds(hist: &[u32; 256], total: u32, low_p: f32, high_p: f32) -> (u8, u8) {
    let low_target = (total as f32 * low_p) as u32;
    let high_target = (total as f32 * high_p) as u32;
    let mut acc = 0u32;
    let mut lo = 0u8;
    let mut hi = 255u8;
    let mut found_lo = false;
    for (i, &cnt) in hist.iter().enumerate() {
        acc += cnt;
        if !found_lo && acc >= low_target {
            lo = i as u8;
            found_lo = true;
        }
        if acc >= high_target {
            hi = i as u8;
            break;
        }
    }
    (lo, hi)
}

fn apply_auto_contrast(img: &mut RgbaImage, low_p: f32, high_p: f32) {
    let total = img.width() * img.height();
    if total == 0 {
        return;
    }
    let mut luma_hist = [0u32; 256];
    for p in img.pixels() {
        let y = ((p.0[0] as u32 * 54 + p.0[1] as u32 * 183 + p.0[2] as u32 * 19) >> 8).min(255);
        luma_hist[y as usize] += 1;
    }
    let (lo, hi) = percentile_bounds(&luma_hist, total, low_p, high_p);
    if hi <= lo + 4 {
        return;
    }
    let scale = 255.0 / (hi - lo) as f32;
    let mut lut = [0u8; 256];
    for i in 0..256 {
        lut[i] = ((i as f32 - lo as f32) * scale).round().clamp(0.0, 255.0) as u8;
    }
    for p in img.pixels_mut() {
        p.0[0] = lut[p.0[0] as usize];
        p.0[1] = lut[p.0[1] as usize];
        p.0[2] = lut[p.0[2] as usize];
    }
}

fn apply_auto_color(img: &mut RgbaImage, low_p: f32, high_p: f32, blend: f32) {
    let total = img.width() * img.height();
    if total == 0 {
        return;
    }
    let mut hists = [[0u32; 256]; 3];
    for p in img.pixels() {
        hists[0][p.0[0] as usize] += 1;
        hists[1][p.0[1] as usize] += 1;
        hists[2][p.0[2] as usize] += 1;
    }
    let mut luts = [[0u8; 256]; 3];
    for c in 0..3 {
        let (lo, hi) = percentile_bounds(&hists[c], total, low_p, high_p);
        let scale = if hi > lo + 4 {
            255.0 / (hi - lo) as f32
        } else {
            1.0
        };
        for i in 0..256 {
            let stretched = ((i as f32 - lo as f32) * scale).clamp(0.0, 255.0);
            let mixed = i as f32 * (1.0 - blend) + stretched * blend;
            luts[c][i] = mixed.round().clamp(0.0, 255.0) as u8;
        }
    }
    for p in img.pixels_mut() {
        p.0[0] = luts[0][p.0[0] as usize];
        p.0[1] = luts[1][p.0[1] as usize];
        p.0[2] = luts[2][p.0[2] as usize];
    }
}

/// Tone & color temperature tuning: Fill Light, Highlights, Shadows, Color Temperature.
fn apply_tuning(
    img: &mut RgbaImage,
    fill_light: f32,
    highlights: f32,
    shadows: f32,
    color_temp: f32,
) {
    let fill = fill_light.clamp(0.0, 1.0);
    let hi = highlights.clamp(0.0, 1.0);
    let sh = shadows.clamp(0.0, 1.0);
    let temp = color_temp.clamp(-1.0, 1.0);

    // Precompute 256-entry tone curve LUT for speed
    let mut tone_lut = [0.0f32; 256];
    for i in 0..256 {
        let mut x = i as f32 / 255.0;
        // Fill light: smooth gamma lift weighted toward shadows/midtones
        if fill > 0.001 {
            let lifted = x.powf(1.0 / (1.0 + fill * 1.4));
            let shadow_weight = (1.0 - x).powf(1.2);
            x = x + (lifted - x) * (0.35 + 0.65 * shadow_weight);
        }
        // Highlights: boost upper tones gently
        if hi > 0.001 {
            let hi_w = x * x;
            x += hi * 0.45 * hi_w * (1.0 - x * 0.4);
        }
        // Shadows: deepen dark tones
        if sh > 0.001 {
            let sh_w = (1.0 - x) * (1.0 - x);
            x -= sh * 0.45 * sh_w * x.sqrt();
        }
        tone_lut[i] = x.clamp(0.0, 1.0);
    }

    // Color temperature channel multipliers
    let r_mul = 1.0 + temp * 0.22;
    let g_mul = 1.0 + temp * 0.03;
    let b_mul = 1.0 - temp * 0.22;

    for p in img.pixels_mut() {
        let r = (tone_lut[p.0[0] as usize] * r_mul * 255.0).clamp(0.0, 255.0) as u8;
        let g = (tone_lut[p.0[1] as usize] * g_mul * 255.0).clamp(0.0, 255.0) as u8;
        let b = (tone_lut[p.0[2] as usize] * b_mul * 255.0).clamp(0.0, 255.0) as u8;
        p.0[0] = r;
        p.0[1] = g;
        p.0[2] = b;
    }
}

fn apply_saturation(img: &mut RgbaImage, amount: f32) {
    let factor = 1.0 + amount;
    for p in img.pixels_mut() {
        let (r, g, b) = (p.0[0] as f32, p.0[1] as f32, p.0[2] as f32);
        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        p.0[0] = (luma + (r - luma) * factor).clamp(0.0, 255.0) as u8;
        p.0[1] = (luma + (g - luma) * factor).clamp(0.0, 255.0) as u8;
        p.0[2] = (luma + (b - luma) * factor).clamp(0.0, 255.0) as u8;
    }
}

fn apply_unsharp_mask(img: &RgbaImage, amount: f32) -> RgbaImage {
    let sigma = 1.1;
    let blurred = imageops::blur(img, sigma);
    let mut out = img.clone();
    for (dst, (orig, blur)) in out
        .pixels_mut()
        .zip(img.pixels().zip(blurred.pixels()))
    {
        for c in 0..3 {
            let diff = orig.0[c] as f32 - blur.0[c] as f32;
            dst.0[c] = (orig.0[c] as f32 + diff * amount).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

fn apply_vignette(img: &mut RgbaImage, strength: f32, radius: f32) {
    let (w, h) = img.dimensions();
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let max_r = (cx * cx + cy * cy).sqrt().max(1.0);
    let inner = radius * 0.55;

    for (x, y, p) in img.enumerate_pixels_mut() {
        let dx = x as f32 - cx;
        let dy = y as f32 - cy;
        let d = (dx * dx + dy * dy).sqrt() / max_r;
        let t = ((d - inner) / (1.0 - inner).max(0.01)).clamp(0.0, 1.0);
        // Smoothstep falloff
        let falloff = t * t * (3.0 - 2.0 * t);
        let mul = 1.0 - falloff * strength * 0.85;
        p.0[0] = (p.0[0] as f32 * mul).clamp(0.0, 255.0) as u8;
        p.0[1] = (p.0[1] as f32 * mul).clamp(0.0, 255.0) as u8;
        p.0[2] = (p.0[2] as f32 * mul).clamp(0.0, 255.0) as u8;
    }
}

/// Fast O(W*H) separable box blur (2 passes approximates Gaussian cleanly in ~5-10ms at 1600px).
fn fast_box_blur(img: &RgbaImage, radius: usize) -> RgbaImage {
    let (w, h) = img.dimensions();
    if w < 2 || h < 2 || radius == 0 {
        return img.clone();
    }
    let w = w as usize;
    let h = h as usize;
    let r = radius.min(w.max(h) / 2).max(1);
    let src = img.as_raw();
    let mut tmp = vec![0u8; src.len()];
    let mut dst = vec![0u8; src.len()];

    // Horizontal pass
    let win = (2 * r + 1) as f32;
    for y in 0..h {
        let row = y * w * 4;
        let mut sr = 0i32;
        let mut sg = 0i32;
        let mut sb = 0i32;
        for dx in -(r as isize)..=(r as isize) {
            let sx = dx.clamp(0, w as isize - 1) as usize;
            let i = row + sx * 4;
            sr += src[i] as i32;
            sg += src[i + 1] as i32;
            sb += src[i + 2] as i32;
        }
        for x in 0..w {
            let o = row + x * 4;
            tmp[o] = (sr as f32 / win).clamp(0.0, 255.0) as u8;
            tmp[o + 1] = (sg as f32 / win).clamp(0.0, 255.0) as u8;
            tmp[o + 2] = (sb as f32 / win).clamp(0.0, 255.0) as u8;
            tmp[o + 3] = src[o + 3];

            let rem_x = (x as isize - r as isize).clamp(0, w as isize - 1) as usize;
            let add_x = (x as isize + r as isize + 1).clamp(0, w as isize - 1) as usize;
            let ir = row + rem_x * 4;
            let ia = row + add_x * 4;
            sr += src[ia] as i32 - src[ir] as i32;
            sg += src[ia + 1] as i32 - src[ir + 1] as i32;
            sb += src[ia + 2] as i32 - src[ir + 2] as i32;
        }
    }

    // Vertical pass
    for x in 0..w {
        let mut sr = 0i32;
        let mut sg = 0i32;
        let mut sb = 0i32;
        for dy in -(r as isize)..=(r as isize) {
            let sy = dy.clamp(0, h as isize - 1) as usize;
            let i = (sy * w + x) * 4;
            sr += tmp[i] as i32;
            sg += tmp[i + 1] as i32;
            sb += tmp[i + 2] as i32;
        }
        for y in 0..h {
            let o = (y * w + x) * 4;
            dst[o] = (sr as f32 / win).clamp(0.0, 255.0) as u8;
            dst[o + 1] = (sg as f32 / win).clamp(0.0, 255.0) as u8;
            dst[o + 2] = (sb as f32 / win).clamp(0.0, 255.0) as u8;
            dst[o + 3] = tmp[o + 3];

            let rem_y = (y as isize - r as isize).clamp(0, h as isize - 1) as usize;
            let add_y = (y as isize + r as isize + 1).clamp(0, h as isize - 1) as usize;
            let ir = (rem_y * w + x) * 4;
            let ia = (add_y * w + x) * 4;
            sr += tmp[ia] as i32 - tmp[ir] as i32;
            sg += tmp[ia + 1] as i32 - tmp[ir + 1] as i32;
            sb += tmp[ia + 2] as i32 - tmp[ir + 2] as i32;
        }
    }

    RgbaImage::from_raw(w as u32, h as u32, dst).unwrap_or_else(|| img.clone())
}

fn hue_to_rgb(hue_deg: f32) -> (f32, f32, f32) {
    let h = (hue_deg.rem_euclid(360.0)) / 60.0;
    let x = 1.0 - (h % 2.0 - 1.0).abs();
    match h as i32 {
        0 => (1.0, x, 0.0),
        1 => (x, 1.0, 0.0),
        2 => (0.0, 1.0, x),
        3 => (0.0, x, 1.0),
        4 => (x, 0.0, 1.0),
        _ => (1.0, 0.0, x),
    }
}

fn parse_hex_color(hex: &str) -> [u8; 3] {
    let s = hex.trim().trim_start_matches('#');
    if s.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&s[0..2], 16),
            u8::from_str_radix(&s[2..4], 16),
            u8::from_str_radix(&s[4..6], 16),
        ) {
            return [r, g, b];
        }
    }
    [255, 255, 255]
}

/// Wide-radius local contrast / micro-contrast pop on midtone luminance.
fn apply_clarity(img: &RgbaImage, amount: f32) -> RgbaImage {
    let (w, h) = img.dimensions();
    let rad = ((w.min(h) / 60) as usize).clamp(4, 28);
    let blur1 = fast_box_blur(img, rad);
    let blurred = fast_box_blur(&blur1, rad);
    let mut out = img.clone();
    let boost = amount * 1.15;

    for (dst, (orig, blur)) in out.pixels_mut().zip(img.pixels().zip(blurred.pixels())) {
        let orig_l = 0.2126 * orig.0[0] as f32 + 0.7152 * orig.0[1] as f32 + 0.0722 * orig.0[2] as f32;
        let blur_l = 0.2126 * blur.0[0] as f32 + 0.7152 * blur.0[1] as f32 + 0.0722 * blur.0[2] as f32;
        // Midtone bell mask protects pure blacks & blown highlights from clipping
        let norm = orig_l / 255.0;
        let mid_weight = 4.0 * norm * (1.0 - norm);
        let delta = (orig_l - blur_l) * boost * (0.35 + 0.65 * mid_weight);
        for c in 0..3 {
            dst.0[c] = (orig.0[c] as f32 + delta).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// Photographic lens-filter monochrome (simulates Red/Orange/Yellow/Green/Blue glass filters).
fn apply_filtered_bw(img: &mut RgbaImage, hue_deg: f32) {
    let (fr, fg, fb) = hue_to_rgb(hue_deg);
    let wr = 0.2126 + fr * 0.9;
    let wg = 0.7152 + fg * 0.9;
    let wb = 0.0722 + fb * 0.9;
    let sum = (wr + wg + wb).max(0.001);
    let (wr, wg, wb) = (wr / sum, wg / sum, wb / sum);

    for p in img.pixels_mut() {
        let y = (wr * p.0[0] as f32 + wg * p.0[1] as f32 + wb * p.0[2] as f32)
            .round()
            .clamp(0.0, 255.0) as u8;
        p.0[0] = y;
        p.0[1] = y;
        p.0[2] = y;
    }
}

/// Top-down graduated color filter (warm sunset, cool sky blue, emerald, etc.).
fn apply_graduated_tint(img: &mut RgbaImage, hue_deg: f32, strength: f32, horizon: f32) {
    let (_w, h) = img.dimensions();
    if h == 0 || strength <= 0.005 {
        return;
    }
    let (tr, tg, tb) = hue_to_rgb(hue_deg);
    let tint = [tr * 255.0, tg * 255.0, tb * 255.0];
    let hf = h as f32;
    let fade_end = (horizon + 0.18).min(1.0);

    for (_x, y, p) in img.enumerate_pixels_mut() {
        let ny = y as f32 / hf;
        if ny >= fade_end {
            continue;
        }
        let u = (1.0 - (ny / fade_end)).clamp(0.0, 1.0);
        let t = u * u * (3.0 - 2.0 * u) * strength * 0.72;
        for c in 0..3 {
            let src = p.0[c] as f32;
            // Blend between soft-multiply tint and direct tint so highlights retain sky color
            let mul = (src * (0.45 + 0.55 * (tint[c] / 255.0))).clamp(0.0, 255.0);
            let tinted = mul * 0.65 + tint[c] * 0.35;
            p.0[c] = (src * (1.0 - t) + tinted * t).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// Radial selective-color B&W (color subject inside radius, smooth B&W transition outside).
fn apply_focal_bw(img: &mut RgbaImage, cx_n: f32, cy_n: f32, radius: f32, softness: f32) {
    let (w, h) = img.dimensions();
    let cx = cx_n * w as f32;
    let cy = cy_n * h as f32;
    let max_d = ((w as f32).hypot(h as f32) * 0.5).max(1.0);
    let inner = radius;
    let outer = (radius + softness).min(1.5);

    for (x, y, p) in img.enumerate_pixels_mut() {
        let d = (x as f32 - cx).hypot(y as f32 - cy) / max_d;
        if d <= inner {
            continue;
        }
        let u = ((d - inner) / (outer - inner).max(0.01)).clamp(0.0, 1.0);
        let t = u * u * (3.0 - 2.0 * u);
        let luma = 0.2126 * p.0[0] as f32 + 0.7152 * p.0[1] as f32 + 0.0722 * p.0[2] as f32;
        for c in 0..3 {
            let orig = p.0[c] as f32;
            p.0[c] = (orig * (1.0 - t) + luma * t).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// Radial soft-focus / dreamy glow keeping the focal center sharp.
fn apply_soft_focus(img: &RgbaImage, cx_n: f32, cy_n: f32, radius: f32, amount: f32) -> RgbaImage {
    let (w, h) = img.dimensions();
    let blur_rad = (((w.min(h) as f32) * 0.012 * (0.4 + amount)).round() as usize).clamp(2, 26);
    let b1 = fast_box_blur(img, blur_rad);
    let blurred = fast_box_blur(&b1, blur_rad);
    let mut out = img.clone();

    let cx = cx_n * w as f32;
    let cy = cy_n * h as f32;
    let max_d = ((w as f32).hypot(h as f32) * 0.5).max(1.0);
    let inner = radius;
    let outer = (radius + 0.35).min(1.4);

    for (x, y, dst) in out.enumerate_pixels_mut() {
        let d = (x as f32 - cx).hypot(y as f32 - cy) / max_d;
        if d <= inner {
            continue;
        }
        let u = ((d - inner) / (outer - inner).max(0.01)).clamp(0.0, 1.0);
        let t = u * u * (3.0 - 2.0 * u) * amount;
        let orig = img.get_pixel(x, y).0;
        let blur = blurred.get_pixel(x, y).0;
        for c in 0..3 {
            dst.0[c] = (orig[c] as f32 * (1.0 - t) + blur[c] as f32 * t)
                .round()
                .clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// Non-destructive scalable text overlay using built-in 5x7 glyphs with subtle shadow.
fn apply_text_overlay(img: &mut RgbaImage, text: &str, x_n: f32, y_n: f32, size_n: f32, color_hex: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let (w, h) = img.dimensions();
    if w < 24 || h < 24 {
        return;
    }
    let rgb = parse_hex_color(color_hex);
    let target_h = (h as f32 * size_n.clamp(0.015, 0.2)).max(7.0);
    let scale = ((target_h / 7.0).round() as u32).clamp(1, 20);
    let chars: Vec<char> = trimmed.chars().take(64).collect();
    let char_w = 6 * scale;
    let total_w = chars.len() as u32 * char_w;
    let total_h = 7 * scale;

    let cx = (x_n.clamp(0.0, 1.0) * w as f32).round() as i32;
    let cy = (y_n.clamp(0.0, 1.0) * h as f32).round() as i32;
    let x0 = (cx - total_w as i32 / 2).clamp(4, (w as i32 - total_w as i32 - 4).max(4));
    let y0 = (cy - total_h as i32 / 2).clamp(4, (h as i32 - total_h as i32 - 4).max(4));
    let shadow_off = (scale / 2).max(1) as i32;

    for (ci, ch) in chars.iter().enumerate() {
        let rows = glyph_5x7(*ch);
        let gx0 = x0 + (ci as u32 * char_w) as i32;
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5u32 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = gx0 + (rx * scale + sx) as i32;
                            let py = y0 + (ry as u32 * scale + sy) as i32;
                            // Drop shadow
                            let spx = px + shadow_off;
                            let spy = py + shadow_off;
                            if spx >= 0 && spy >= 0 && (spx as u32) < w && (spy as u32) < h {
                                let sp = img.get_pixel_mut(spx as u32, spy as u32);
                                sp.0[0] = (sp.0[0] as f32 * 0.35) as u8;
                                sp.0[1] = (sp.0[1] as f32 * 0.35) as u8;
                                sp.0[2] = (sp.0[2] as f32 * 0.35) as u8;
                            }
                            if px >= 0 && py >= 0 && (px as u32) < w && (py as u32) < h {
                                let p = img.get_pixel_mut(px as u32, py as u32);
                                p.0[0] = rgb[0];
                                p.0[1] = rgb[1];
                                p.0[2] = rgb[2];
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Seamless feathered healing / clone brush strokes (exposure-matched radial blend).
fn apply_retouch(img: &mut RgbaImage, strokes: &[RetouchStroke]) {
    let (w, h) = img.dimensions();
    if w < 4 || h < 4 {
        return;
    }
    let wf = w as f32;
    let hf = h as f32;
    let min_dim = wf.min(hf);

    for st in strokes {
        let r_px = (st.radius.clamp(0.005, 0.2) * min_dim).max(2.0);
        let r_i = r_px.ceil() as i32;
        let dx_c = st.dst_x * wf;
        let dy_c = st.dst_y * hf;
        let sx_c = st.src_x * wf;
        let sy_c = st.src_y * hf;

        let snapshot = img.clone();

        // Estimate boundary luminance ratio for seamless exposure healing
        let mut dst_lum_sum = 0.0f32;
        let mut src_lum_sum = 0.0f32;
        let mut ring_cnt = 0u32;
        for step in 0..24 {
            let ang = (step as f32 / 24.0) * std::f32::consts::TAU;
            let ox = ang.cos() * r_px * 1.08;
            let oy = ang.sin() * r_px * 1.08;
            let dpx = (dx_c + ox).round() as i32;
            let dpy = (dy_c + oy).round() as i32;
            let spx = (sx_c + ox).round() as i32;
            let spy = (sy_c + oy).round() as i32;
            if dpx >= 0
                && dpy >= 0
                && spx >= 0
                && spy >= 0
                && (dpx as u32) < w
                && (dpy as u32) < h
                && (spx as u32) < w
                && (spy as u32) < h
            {
                let dp = snapshot.get_pixel(dpx as u32, dpy as u32).0;
                let sp = snapshot.get_pixel(spx as u32, spy as u32).0;
                dst_lum_sum += 0.2126 * dp[0] as f32 + 0.7152 * dp[1] as f32 + 0.0722 * dp[2] as f32;
                src_lum_sum += 0.2126 * sp[0] as f32 + 0.7152 * sp[1] as f32 + 0.0722 * sp[2] as f32;
                ring_cnt += 1;
            }
        }
        let lum_gain = if ring_cnt > 4 && src_lum_sum > 10.0 {
            (dst_lum_sum / src_lum_sum).clamp(0.75, 1.35)
        } else {
            1.0
        };

        let y0 = (dy_c as i32 - r_i).max(0);
        let y1 = (dy_c as i32 + r_i).min(h as i32 - 1);
        let x0 = (dx_c as i32 - r_i).max(0);
        let x1 = (dx_c as i32 + r_i).min(w as i32 - 1);

        for py in y0..=y1 {
            for px in x0..=x1 {
                let ox = px as f32 - dx_c;
                let oy = py as f32 - dy_c;
                let d = ox.hypot(oy) / r_px;
                if d >= 1.0 {
                    continue;
                }
                // Smooth cosine feathering
                let alpha = (0.5 * (1.0 + (d * std::f32::consts::PI).cos())).clamp(0.0, 1.0);
                let spx = (sx_c + ox).round().clamp(0.0, wf - 1.0) as u32;
                let spy = (sy_c + oy).round().clamp(0.0, hf - 1.0) as u32;
                let sp = snapshot.get_pixel(spx, spy).0;
                let dp = img.get_pixel_mut(px as u32, py as u32);
                for c in 0..3 {
                    let healed = (sp[c] as f32 * lum_gain).clamp(0.0, 255.0);
                    dp.0[c] = (dp.0[c] as f32 * (1.0 - alpha) + healed * alpha)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
}

/// Automatic red-eye pixel correction inside user-clicked spots (preserves specular catchlights).
fn apply_red_eye(img: &mut RgbaImage, spots: &[RedEyeSpot]) {
    let (w, h) = img.dimensions();
    if w < 4 || h < 4 {
        return;
    }
    let wf = w as f32;
    let hf = h as f32;
    let min_dim = wf.min(hf);

    for spot in spots {
        let r_px = (spot.radius.clamp(0.005, 0.15) * min_dim).max(2.0);
        let r_i = r_px.ceil() as i32;
        let cx = spot.x * wf;
        let cy = spot.y * hf;

        let y0 = (cy as i32 - r_i).max(0);
        let y1 = (cy as i32 + r_i).min(h as i32 - 1);
        let x0 = (cx as i32 - r_i).max(0);
        let x1 = (cx as i32 + r_i).min(w as i32 - 1);

        for py in y0..=y1 {
            for px in x0..=x1 {
                let d = (px as f32 - cx).hypot(py as f32 - cy) / r_px;
                if d >= 1.0 {
                    continue;
                }
                let p = img.get_pixel_mut(px as u32, py as u32);
                let (r, g, b) = (p.0[0] as f32, p.0[1] as f32, p.0[2] as f32);
                // Preserve bright white catchlights
                if g > 180.0 && b > 180.0 {
                    continue;
                }
                let gb = (g + b) * 0.5;
                let red_ratio = r / (gb + 8.0);
                if red_ratio > 1.35 && r > 55.0 {
                    let radial = (1.0 - d * d).clamp(0.0, 1.0);
                    let intensity = ((red_ratio - 1.35) * 1.4).clamp(0.0, 1.0) * radial;
                    let target_r = (gb * 0.85).min(r);
                    let darken = 1.0 - 0.45 * intensity;
                    p.0[0] = ((r * (1.0 - intensity) + target_r * intensity) * darken)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    p.0[1] = (g * darken).round().clamp(0.0, 255.0) as u8;
                    p.0[2] = (b * darken).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_img() -> RgbaImage {
        let mut img = RgbaImage::new(64, 48);
        for (x, y, p) in img.enumerate_pixels_mut() {
            *p = Rgba([(x * 4) as u8, (y * 5) as u8, 120, 255]);
        }
        img
    }

    #[test]
    fn pipeline_ops_run_and_preserve_valid_dimensions() {
        let img = sample_img();
        let ops = vec![
            EditOp::Rotate { turns: 1 },
            EditOp::Crop {
                left: 0.1,
                top: 0.1,
                right: 0.9,
                bottom: 0.9,
            },
            EditOp::Straighten { angle_deg: 3.5 },
            EditOp::FeelingLucky,
            EditOp::Tuning {
                fill_light: 0.25,
                highlights: 0.1,
                shadows: 0.1,
                color_temp: 0.15,
            },
            EditOp::Clarity { amount: 0.5 },
            EditOp::GraduatedTint {
                hue_deg: 210.0,
                strength: 0.4,
                horizon: 0.55,
            },
            EditOp::SoftFocus {
                center_x: 0.5,
                center_y: 0.5,
                radius: 0.3,
                amount: 0.5,
            },
            EditOp::FocalBw {
                center_x: 0.5,
                center_y: 0.5,
                radius: 0.3,
                softness: 0.2,
            },
            EditOp::Retouch {
                strokes: vec![RetouchStroke {
                    dst_x: 0.5,
                    dst_y: 0.5,
                    src_x: 0.3,
                    src_y: 0.3,
                    radius: 0.08,
                }],
            },
            EditOp::RedEye {
                spots: vec![RedEyeSpot {
                    x: 0.4,
                    y: 0.4,
                    radius: 0.08,
                }],
            },
            EditOp::TextOverlay {
                text: "SUMMER 2026".into(),
                x: 0.5,
                y: 0.85,
                size: 0.08,
                color: "#FFFFFF".into(),
            },
            EditOp::Sharpen { amount: 0.6 },
            EditOp::Vignette {
                strength: 0.4,
                radius: 0.7,
            },
        ];
        let out = apply_edit_stack(img, &ops);
        assert!(out.width() > 10 && out.height() > 10);
        let hist = compute_histogram(&out);
        assert_eq!(hist.r.len(), 256);
        assert_eq!(hist.luma.iter().sum::<u32>(), out.width() * out.height());
    }

    #[test]
    fn bw_and_filtered_bw_make_channels_equal() {
        for op in [EditOp::Bw, EditOp::FilteredBw { hue_deg: 0.0 }] {
            let out = apply_edit_stack(sample_img(), &[op]);
            for p in out.pixels() {
                assert_eq!(p.0[0], p.0[1]);
                assert_eq!(p.0[1], p.0[2]);
            }
        }
    }

    #[test]
    fn red_eye_reduces_red_dominance_and_keeps_catchlight() {
        let mut img = RgbaImage::from_pixel(40, 40, Rgba([220, 40, 40, 255]));
        img.put_pixel(20, 20, Rgba([250, 245, 245, 255])); // catchlight
        let out = apply_edit_stack(
            img,
            &[EditOp::RedEye {
                spots: vec![RedEyeSpot {
                    x: 0.5,
                    y: 0.5,
                    radius: 0.25,
                }],
            }],
        );
        let fixed = out.get_pixel(18, 20).0;
        assert!(fixed[0] < 120, "expected red pixel darkened, got {:?}", fixed);
        let catchlight = out.get_pixel(20, 20).0;
        assert!(catchlight[1] > 200, "catchlight must be preserved");
    }
}
