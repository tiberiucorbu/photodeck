use fast_image_resize::{images::{Image, ImageRef}, FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use image::{imageops, DynamicImage, Rgba, RgbaImage};
use photodeck_proto::{EditOp, Histogram};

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
    match *op {
        EditOp::Rotate { turns } => match turns % 4 {
            1 => imageops::rotate90(&img),
            2 => imageops::rotate180(&img),
            3 => imageops::rotate270(&img),
            _ => img,
        },
        EditOp::Crop {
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
        EditOp::Straighten { angle_deg } => {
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
        EditOp::Tuning {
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
        EditOp::Saturation { amount } => {
            apply_saturation(&mut img, amount.clamp(-1.0, 1.0));
            img
        }
        EditOp::Sharpen { amount } => {
            if amount <= 0.01 {
                return img;
            }
            apply_unsharp_mask(&img, amount.clamp(0.0, 3.0))
        }
        EditOp::Vignette { strength, radius } => {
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
    fn bw_makes_channels_equal() {
        let out = apply_edit_stack(sample_img(), &[EditOp::Bw]);
        for p in out.pixels() {
            assert_eq!(p.0[0], p.0[1]);
            assert_eq!(p.0[1], p.0[2]);
        }
    }
}
