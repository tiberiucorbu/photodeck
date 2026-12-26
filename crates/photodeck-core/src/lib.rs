pub mod exif;
pub mod pipeline;
#[cfg(feature = "raw")]
pub mod raw;
pub mod sidecar;

use photodeck_proto::{EditStack, MediaKind};

/// Supported standard raster image extensions (lowercase, without leading dot).
pub const SUPPORTED_IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "jpe", "png", "gif", "bmp", "tif", "tiff", "webp", "tga",
];

/// Supported camera RAW extensions (decoded via `rawler` when `raw` feature is enabled).
pub const SUPPORTED_RAW_EXTENSIONS: &[&str] = &[
    "cr2", "cr3", "crw", "nef", "nrw", "arw", "dng", "orf", "raf", "rw2", "pef", "srw", "sr2",
    "srf", "3fr", "mrw", "x3f", "dcr", "kdc", "erf", "mef", "mos",
];

/// Supported video extensions.
pub const SUPPORTED_VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "webm", "mkv", "avi", "mts", "m2ts", "mpg", "mpeg", "3gp", "ogv",
];

/// Default directory names skipped during recursive folder scans.
pub const DEFAULT_IGNORED_DIRS: &[&str] = &[
    "windows",
    "winnt",
    "temp",
    "program files",
    "originals",
    ".photodeck-originals",
    ".git",
    "node_modules",
    "target",
];

pub fn classify_media_ext(ext: &str) -> Option<MediaKind> {
    let lower = ext.to_ascii_lowercase();
    let s = lower.as_str();
    if SUPPORTED_IMAGE_EXTENSIONS.contains(&s) {
        Some(MediaKind::Photo)
    } else if SUPPORTED_RAW_EXTENSIONS.contains(&s) {
        Some(MediaKind::Raw)
    } else if SUPPORTED_VIDEO_EXTENSIONS.contains(&s) {
        Some(MediaKind::Video)
    } else {
        None
    }
}

pub fn is_supported_image_ext(ext: &str) -> bool {
    matches!(classify_media_ext(ext), Some(MediaKind::Photo))
}

pub fn is_ignored_dir_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    DEFAULT_IGNORED_DIRS.contains(&lower.as_str())
}

/// Deterministic short hash of an `EditStack` for thumbnail/preview cache invalidation.
pub fn edit_stack_hash(stack: &EditStack) -> String {
    if stack.is_empty() {
        return "orig".to_string();
    }
    let serialized = sidecar::serialize_filters(&stack.ops);
    let mut hasher = blake3::Hasher::new();
    hasher.update(serialized.as_bytes());
    for op in &stack.ops {
        if let photodeck_proto::EditOp::Rotate { turns } = op {
            hasher.update(&[*turns]);
        }
    }
    let hex = hasher.finalize().to_hex();
    hex[..12].to_string()
}
