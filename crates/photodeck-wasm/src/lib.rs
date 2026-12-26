use photodeck_core::exif::read_exif_from_bytes;
use photodeck_core::pipeline::{
    apply_edit_stack, compute_histogram, decode_base_from_bytes, encode_jpeg, resize_fit_fast,
    resize_fit_lanczos3,
};
use photodeck_core::sidecar::{FolderSidecar, PhotoSidecarEntry};
use photodeck_proto::EditOp;
use wasm_bindgen::prelude::*;

/// Stateful WASM handle holding one decoded, EXIF-oriented working image in linear memory
/// so repeated slider / filter edits take milliseconds with zero re-decoding.
#[wasm_bindgen]
pub struct WasmPhoto {
    base: image::RgbaImage,
    orig_w: u32,
    orig_h: u32,
}

#[wasm_bindgen]
impl WasmPhoto {
    /// Decode raw image bytes (JPEG/PNG/WebP/GIF/BMP/TIFF) into a bounded working buffer.
    #[wasm_bindgen(constructor)]
    pub fn from_bytes(bytes: &[u8], max_dim: u32) -> Result<WasmPhoto, JsValue> {
        let (base, orig_w, orig_h) = decode_base_from_bytes(bytes, max_dim.clamp(256, 4096))
            .map_err(|e| JsValue::from_str(&format!("decode error: {e}")))?;
        Ok(WasmPhoto {
            base,
            orig_w,
            orig_h,
        })
    }

    pub fn orig_width(&self) -> u32 {
        self.orig_w
    }

    pub fn orig_height(&self) -> u32 {
        self.orig_h
    }

    /// Apply a JSON-serialized `Vec<EditOp>` and return edited JPEG bytes.
    pub fn render_jpeg(&self, ops_json: &str, max_dim: u32, quality: u8) -> Result<Vec<u8>, JsValue> {
        let ops: Vec<EditOp> = serde_json::from_str(ops_json)
            .map_err(|e| JsValue::from_str(&format!("invalid ops json: {e}")))?;
        let edited = if ops.is_empty() {
            self.base.clone()
        } else {
            apply_edit_stack(self.base.clone(), &ops)
        };
        let sized = if max_dim > 0 && edited.width().max(edited.height()) > max_dim {
            resize_fit_lanczos3(&edited, max_dim)
        } else {
            edited
        };
        encode_jpeg(&sized, quality.clamp(40, 98))
            .map_err(|e| JsValue::from_str(&format!("encode error: {e}")))
    }

    /// Compute 256-bin RGB + Luma histogram JSON after applying `ops_json`.
    pub fn histogram_json(&self, ops_json: &str) -> Result<String, JsValue> {
        let ops: Vec<EditOp> = serde_json::from_str(ops_json)
            .map_err(|e| JsValue::from_str(&format!("invalid ops json: {e}")))?;
        let small = resize_fit_fast(&self.base, 384);
        let edited = if ops.is_empty() {
            small
        } else {
            apply_edit_stack(small, &ops)
        };
        let hist = compute_histogram(&edited);
        serde_json::to_string(&hist).map_err(|e| JsValue::from_str(&e.to_string()))
    }
}

/// Fast one-shot thumbnail generator from raw file bytes (for browser FSA / drag-and-drop).
#[wasm_bindgen]
pub fn render_thumb_jpeg(bytes: &[u8], ops_json: &str, max_dim: u32, quality: u8) -> Result<Vec<u8>, JsValue> {
    let ops: Vec<EditOp> = if ops_json.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(ops_json)
            .map_err(|e| JsValue::from_str(&format!("invalid ops json: {e}")))?
    };
    let pre_dim = if ops.is_empty() { max_dim } else { max_dim * 2 };
    let (base, _, _) = decode_base_from_bytes(bytes, pre_dim.clamp(64, 1024))
        .map_err(|e| JsValue::from_str(&format!("decode error: {e}")))?;
    let edited = if ops.is_empty() {
        base
    } else {
        apply_edit_stack(base, &ops)
    };
    let sized = if edited.width().max(edited.height()) > max_dim {
        resize_fit_fast(&edited, max_dim)
    } else {
        edited
    };
    encode_jpeg(&sized, quality.clamp(40, 95))
        .map_err(|e| JsValue::from_str(&format!("encode error: {e}")))
}

/// Parse EXIF metadata from raw image bytes and return `ExifMetadata` as JSON.
#[wasm_bindgen]
pub fn read_exif_json(bytes: &[u8]) -> Result<String, JsValue> {
    let meta = read_exif_from_bytes(bytes);
    serde_json::to_string(&meta).map_err(|e| JsValue::from_str(&e.to_string()))
}

/// Parse a `.photodeck.ini` string into JSON map `{ filename: { starred, caption, ops } }`.
#[wasm_bindgen]
pub fn parse_sidecar_json(ini_text: &str) -> Result<String, JsValue> {
    let ini = FolderSidecar::parse(ini_text);
    let mut out = serde_json::Map::new();
    for (name, entry) in ini.photo_entries() {
        out.insert(
            name,
            serde_json::json!({
                "starred": entry.starred,
                "caption": entry.caption,
                "ops": entry.edits.ops,
            }),
        );
    }
    Ok(serde_json::Value::Object(out).to_string())
}

/// Update one photo entry inside an existing `.photodeck.ini` string while preserving unknown keys.
#[wasm_bindgen]
pub fn update_sidecar_entry(
    existing_ini: &str,
    filename: &str,
    starred: bool,
    caption: &str,
    ops_json: &str,
) -> Result<String, JsValue> {
    let ops: Vec<EditOp> = serde_json::from_str(ops_json)
        .map_err(|e| JsValue::from_str(&format!("invalid ops json: {e}")))?;
    let mut ini = FolderSidecar::parse(existing_ini);
    ini.set_photo(
        filename,
        &PhotoSidecarEntry {
            starred,
            caption: caption.to_string(),
            edits: photodeck_proto::EditStack { ops },
        },
    );
    Ok(ini.serialize())
}
