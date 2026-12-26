use serde::{Deserialize, Serialize};

/// Stable content/path identifier for a media item inside a headless session.
pub type PhotoId = String;
/// Stable identifier for an indexed folder.
pub type FolderId = String;

/// CDP-style JSON-RPC request sent by any UI (web tab, native app, or CLI).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// JSON-RPC response corresponding to an `RpcRequest`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcResponse {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

impl RpcResponse {
    pub fn ok(id: u64, value: impl Serialize) -> Self {
        match serde_json::to_value(value) {
            Ok(v) => Self {
                id,
                result: Some(v),
                error: None,
            },
            Err(e) => Self::err(id, -32603, format!("serialization error: {e}")),
        }
    }

    pub fn err(id: u64, code: i32, message: impl Into<String>) -> Self {
        Self {
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

/// Server-pushed event sent over WebSocket to connected UIs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcEvent {
    pub event: String,
    pub params: serde_json::Value,
}

impl RpcEvent {
    pub fn new(event: impl Into<String>, params: impl Serialize) -> Self {
        Self {
            event: event.into(),
            params: serde_json::to_value(params).unwrap_or(serde_json::Value::Null),
        }
    }
}

/// Media item kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    #[default]
    Photo,
    Raw,
    Video,
}

/// Non-destructive photo/video edit operations stored in per-folder `.photodeck.ini` sidecars.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EditOp {
    /// Quarter-turn rotation in clockwise 90° steps (1 = 90°, 2 = 180°, 3 = 270°).
    Rotate { turns: u8 },
    /// Normalized crop rectangle (0.0..=1.0 in source/rotated image space).
    Crop {
        left: f32,
        top: f32,
        right: f32,
        bottom: f32,
    },
    /// Horizon straighten in degrees (-10.0..=10.0), automatically cropped to inscribed rect.
    Straighten { angle_deg: f32 },
    /// One-click combined auto color, contrast, and saturation boost.
    FeelingLucky,
    /// One-click auto contrast stretch.
    AutoContrast,
    /// One-click auto white-balance / color cast removal.
    AutoColor,
    /// Tone & color temperature tuning.
    Tuning {
        /// 0.0..=1.0
        fill_light: f32,
        /// 0.0..=1.0
        highlights: f32,
        /// 0.0..=1.0
        shadows: f32,
        /// -1.0 (cool) ..= 1.0 (warm)
        color_temp: f32,
    },
    /// Classic B&W (`bw`).
    Bw,
    /// Classic Sepia (`sepia`).
    Sepia,
    /// Warmify (`warm`).
    Warmify,
    /// Saturation (`sat`): -1.0 (grayscale) ..= 1.0 (2x vivid).
    Saturation { amount: f32 },
    /// Unsharp mask sharpen (`unsharp2`): 0.0..=3.0.
    Sharpen { amount: f32 },
    /// Vignette: strength 0.0..=1.0, radius 0.1..=1.0.
    Vignette { strength: f32, radius: f32 },
    /// Invert colors.
    Invert,
    /// Local contrast / micro-contrast pop (`clarity`): 0.0..=1.0.
    Clarity { amount: f32 },
    /// Color-filtered Black & White (`filteredbw`): hue_deg 0.0..=360.0 (0=Red, 60=Yellow, 120=Green, 240=Blue).
    FilteredBw { hue_deg: f32 },
    /// Top-down graduated color tint (`gradtint`).
    GraduatedTint {
        hue_deg: f32,
        strength: f32,
        horizon: f32,
    },
    /// Radial selective-color B&W (`focalbw`).
    FocalBw {
        center_x: f32,
        center_y: f32,
        radius: f32,
        softness: f32,
    },
    /// Radial soft-focus / dreamy glow (`softfocus`).
    SoftFocus {
        center_x: f32,
        center_y: f32,
        radius: f32,
        amount: f32,
    },
    /// Non-destructive text overlay (`text`).
    TextOverlay {
        text: String,
        x: f32,
        y: f32,
        size: f32,
        color: String,
    },
    /// Healing / clone retouch brush strokes (`retouch`).
    Retouch { strokes: Vec<RetouchStroke> },
    /// Red-eye correction spots (`redeye`).
    RedEye { spots: Vec<RedEyeSpot> },
    /// Non-destructive video trim points in seconds.
    VideoTrim {
        start_sec: f32,
        end_sec: Option<f32>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetouchStroke {
    pub dst_x: f32,
    pub dst_y: f32,
    pub src_x: f32,
    pub src_y: f32,
    pub radius: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RedEyeSpot {
    pub x: f32,
    pub y: f32,
    pub radius: f32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EditStack {
    pub ops: Vec<EditOp>,
}

impl EditStack {
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderInfo {
    pub id: FolderId,
    pub name: String,
    pub path: String,
    pub photo_count: usize,
    pub latest_mtime: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhotoSummary {
    pub id: PhotoId,
    pub folder_id: FolderId,
    pub filename: String,
    pub path: String,
    pub kind: MediaKind,
    pub size_bytes: u64,
    pub mtime: i64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub starred: bool,
    pub caption: String,
    pub has_edits: bool,
    pub has_backup: bool,
    pub edit_hash: String,
    pub date_taken: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExifMetadata {
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    pub date_taken: Option<String>,
    pub focal_length: Option<String>,
    pub aperture: Option<String>,
    pub exposure_time: Option<String>,
    pub iso: Option<String>,
    pub orientation: Option<u32>,
    pub gps_lat: Option<f64>,
    pub gps_lon: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhotoDetails {
    pub summary: PhotoSummary,
    pub edits: EditStack,
    pub exif: ExifMetadata,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Histogram {
    pub r: Vec<u32>,
    pub g: Vec<u32>,
    pub b: Vec<u32>,
    pub luma: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanProgress {
    pub scanning: bool,
    pub roots: Vec<String>,
    pub folders_found: usize,
    pub photos_found: usize,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DuplicateGroup {
    pub hash: String,
    pub size_bytes: u64,
    pub photos: Vec<PhotoSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportResult {
    pub exported: usize,
    pub failed: usize,
    pub dest_dir: String,
    pub files: Vec<String>,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorruptFileInfo {
    pub photo_id: PhotoId,
    pub filename: String,
    pub path: String,
    pub error: String,
}

/// Library health report distinguishing isolated unreadable/corrupt files (quietly ignored)
/// from widespread decode failures (flagged as a potential bug or broken storage).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HealthReport {
    pub attempted: usize,
    pub failed_count: usize,
    /// True when failures exceed the systemic threshold (>= 5 and >= 25% of attempted, or >= 15).
    pub possible_bug: bool,
    pub summary: Option<String>,
    /// Up to 20 sample failing files for diagnostics.
    pub samples: Vec<CorruptFileInfo>,
}

// --- RPC Parameter Structs ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddRootParams {
    pub path: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListPhotosParams {
    pub folder_id: Option<FolderId>,
    pub query: Option<String>,
    #[serde(default)]
    pub starred_only: bool,
    #[serde(default)]
    pub edited_only: bool,
    #[serde(default)]
    pub videos_only: bool,
    #[serde(default)]
    pub raw_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhotoIdParams {
    pub photo_id: PhotoId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetStarParams {
    pub photo_id: PhotoId,
    pub starred: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetCaptionParams {
    pub photo_id: PhotoId,
    pub caption: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetEditsParams {
    pub photo_id: PhotoId,
    pub ops: Vec<EditOp>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchEditParams {
    pub photo_ids: Vec<PhotoId>,
    pub ops: Vec<EditOp>,
    /// If true, replaces each photo's edit stack; if false, merges/appends ops.
    #[serde(default)]
    pub replace: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportToFolderParams {
    pub photo_ids: Vec<PhotoId>,
    pub dest_dir: String,
    /// Optional longest edge resize in pixels (`None` keeps original resolution).
    pub max_dim: Option<u32>,
    /// Output format: `"jpeg"`, `"png"`, or `"webp"` (defaults to `"jpeg"`).
    #[serde(default = "default_format")]
    pub format: String,
    /// Quality 40..=100 (used for JPEG).
    #[serde(default = "default_quality")]
    pub quality: u8,
    /// Prefix exported filenames with `0001_`, `0002_`, ...
    #[serde(default)]
    pub rename_sequential: bool,
    /// Optional subtle bottom-right text watermark.
    pub watermark: Option<String>,
}

fn default_format() -> String {
    "jpeg".to_string()
}

fn default_quality() -> u8 {
    92
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveBakedParams {
    pub photo_id: PhotoId,
    #[serde(default = "default_quality")]
    pub quality: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoSnapshotParams {
    pub photo_id: PhotoId,
    pub time_sec: f32,
}
