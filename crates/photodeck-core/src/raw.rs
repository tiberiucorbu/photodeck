use std::io::Cursor;

use image::{DynamicImage, RgbaImage};
use rawler::decoders::RawDecodeParams;
use rawler::imgop::develop::RawDevelop;
use rawler::rawsource::RawSource;

/// Decode a camera RAW image from bytes into an upright `RgbaImage`.
/// Fast path: extracts the embedded full-size/preview JPEG when present (10-30ms);
/// fallback: full `rawler` demosaic + develop pipeline.
pub fn decode_raw_bytes(bytes: &[u8]) -> Result<RgbaImage, String> {
    let rawsource = RawSource::new_from_slice(bytes);
    let decoder = rawler::get_decoder(&rawsource).map_err(|e| format!("raw decoder error: {e}"))?;
    let params = RawDecodeParams::default();

    // Fast path 1: full-size embedded JPEG preview
    if let Ok(Some(img)) = decoder.full_image(&rawsource, &params) {
        return Ok(img.to_rgba8());
    }
    // Fast path 2: medium embedded JPEG preview
    if let Ok(Some(img)) = decoder.preview_image(&rawsource, &params) {
        return Ok(img.to_rgba8());
    }

    // Fallback: full RAW sensor demosaic + sRGB development
    let raw_image = decoder
        .raw_image(&rawsource, &params, false)
        .map_err(|e| format!("raw image decode error: {e}"))?;
    let developer = RawDevelop::default();
    let developed = developer
        .develop_intermediate(&raw_image)
        .map_err(|e| format!("raw develop error: {e}"))?;
    let dyn_img: DynamicImage = developed
        .to_dynamic_image()
        .ok_or_else(|| "failed to convert developed raw image".to_string())?;
    let _ = Cursor::new(bytes);
    Ok(dyn_img.to_rgba8())
}
