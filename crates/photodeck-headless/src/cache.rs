use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use image::RgbaImage;
use parking_lot::Mutex;
use photodeck_core::exif::read_exif_from_bytes;
use photodeck_core::pipeline::{
    apply_edit_stack, compute_histogram, decode_any_from_bytes, encode_format, encode_jpeg,
    render_export_image, resize_fit_fast, resize_fit_lanczos3,
};
use photodeck_proto::{EditOp, ExportResult, ExportToFolderParams, Histogram, MediaKind, PhotoSummary};
use rayon::prelude::*;
use tokio::sync::Semaphore;

use crate::library::{Library, PhotoRecord, ORIGINALS_DIR_NAME};
use crate::video;

struct CachedBase {
    key: String,
    img: Arc<RgbaImage>,
}

pub struct MediaCache {
    cache_dir: PathBuf,
    /// Small in-memory LRU of already-decoded, EXIF-oriented working bitmaps
    /// so applying Sepia / Tuning / Straighten / Histogram takes ~5-35ms with zero disk re-decode.
    base_lru: Mutex<VecDeque<CachedBase>>,
    max_cached_bases: usize,
    base_preview_dim: u32,
    /// Limits parallel full-res image decodes so thumbnail grids don't thrash CPU/RAM.
    decode_sem: Arc<Semaphore>,
}

impl MediaCache {
    pub fn new(
        cache_dir: PathBuf,
        max_cached_bases: usize,
        base_preview_dim: u32,
    ) -> Result<Self, String> {
        fs::create_dir_all(&cache_dir)
            .map_err(|e| format!("cannot create cache dir '{}': {e}", cache_dir.display()))?;
        let parallelism = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 8);
        let cap = max_cached_bases.clamp(1, 64);
        let dim = base_preview_dim.clamp(512, 4096);
        Ok(Self {
            cache_dir,
            base_lru: Mutex::new(VecDeque::with_capacity(cap)),
            max_cached_bases: cap,
            base_preview_dim: dim,
            decode_sem: Arc::new(Semaphore::new(parallelism)),
        })
    }

    pub fn decode_semaphore(&self) -> Arc<Semaphore> {
        self.decode_sem.clone()
    }

    fn base_key(photo: &PhotoRecord) -> String {
        format!("{}-{}-{}", photo.id, photo.mtime, photo.size_bytes)
    }

    fn disk_cache_key(photo: &PhotoRecord, max_dim: u32, edited: bool) -> String {
        let mut h = blake3::Hasher::new();
        h.update(photo.id.as_bytes());
        h.update(&photo.mtime.to_le_bytes());
        h.update(&photo.size_bytes.to_le_bytes());
        h.update(&max_dim.to_le_bytes());
        if edited {
            h.update(photo.edit_hash.as_bytes());
        } else {
            h.update(b"raw_orig");
        }
        h.finalize().to_hex()[..24].to_string()
    }

    pub fn has_cached_thumb(&self, photo: &PhotoRecord, max_dim: u32) -> bool {
        let key = Self::disk_cache_key(photo, max_dim, true);
        self.cache_dir.join(format!("{key}.jpg")).is_file()
    }

    fn get_or_decode_base(
        &self,
        library: &Library,
        photo: &PhotoRecord,
    ) -> Result<Arc<RgbaImage>, String> {
        let bkey = Self::base_key(photo);
        {
            let mut lru = self.base_lru.lock();
            if let Some(pos) = lru.iter().position(|e| e.key == bkey) {
                let entry = lru.remove(pos).unwrap();
                let img = entry.img.clone();
                lru.push_front(entry);
                return Ok(img);
            }
        }

        let raw_bytes = fs::read(&photo.path)
            .map_err(|e| format!("failed to read '{}': {e}", photo.path.display()))?;
        let exif = read_exif_from_bytes(&raw_bytes);
        let is_raw = photo.kind == MediaKind::Raw;
        let (base_img, orig_w, orig_h) =
            decode_any_from_bytes(&raw_bytes, is_raw, Some(self.base_preview_dim))
                .map_err(|e| format!("decode failed for '{}': {e}", photo.filename))?;

        library.update_dimensions(&photo.id, orig_w, orig_h, exif.date_taken);

        let arc = Arc::new(base_img);
        let mut lru = self.base_lru.lock();
        if let Some(pos) = lru.iter().position(|e| e.key == bkey) {
            lru.remove(pos);
        }
        if lru.len() >= self.max_cached_bases {
            lru.pop_back();
        }
        lru.push_front(CachedBase {
            key: bkey,
            img: arc.clone(),
        });
        Ok(arc)
    }

    /// Return JPEG bytes for an edited (or original) thumbnail/preview.
    pub fn get_or_render_jpeg(
        &self,
        library: &Library,
        photo: &PhotoRecord,
        max_dim: u32,
        edited: bool,
        quality: u8,
        use_disk_cache: bool,
    ) -> Result<Vec<u8>, String> {
        let key = Self::disk_cache_key(photo, max_dim, edited);
        let cache_path = self.cache_dir.join(format!("{key}.jpg"));

        if use_disk_cache {
            if let Ok(cached) = fs::read(&cache_path) {
                return Ok(cached);
            }
        }

        // Video thumbnail path via ffmpeg (with placeholder fallback)
        if photo.kind == MediaKind::Video {
            let jpeg = video::extract_video_thumb_jpeg(&photo.path, max_dim)?;
            if use_disk_cache {
                let tmp = self.cache_dir.join(format!("{key}.tmp"));
                if fs::write(&tmp, &jpeg).is_ok() {
                    let _ = fs::rename(&tmp, &cache_path);
                }
            }
            return Ok(jpeg);
        }

        let ops: &[EditOp] = if edited { &photo.edits.ops } else { &[] };
        let is_raw = photo.kind == MediaKind::Raw;

        let rendered = if max_dim <= 480 {
            let raw_bytes = fs::read(&photo.path)
                .map_err(|e| format!("failed to read '{}': {e}", photo.path.display()))?;
            let exif = read_exif_from_bytes(&raw_bytes);
            let pre_dim = if ops.is_empty() { max_dim } else { max_dim * 2 };
            let (base, orig_w, orig_h) = decode_any_from_bytes(&raw_bytes, is_raw, Some(pre_dim))
                .map_err(|e| format!("decode failed for '{}': {e}", photo.filename))?;
            library.update_dimensions(&photo.id, orig_w, orig_h, exif.date_taken);
            let edited_img = if ops.is_empty() {
                base
            } else {
                apply_edit_stack(base, ops)
            };
            if edited_img.width().max(edited_img.height()) > max_dim {
                resize_fit_fast(&edited_img, max_dim)
            } else {
                edited_img
            }
        } else {
            let base = self.get_or_decode_base(library, photo)?;
            let working = (*base).clone();
            let edited_img = if ops.is_empty() {
                working
            } else {
                apply_edit_stack(working, ops)
            };
            if edited_img.width().max(edited_img.height()) > max_dim {
                resize_fit_lanczos3(&edited_img, max_dim)
            } else {
                edited_img
            }
        };

        let jpeg = encode_jpeg(&rendered, quality)
            .map_err(|e| format!("jpeg encode failed: {e}"))?;

        if use_disk_cache {
            let tmp = self.cache_dir.join(format!("{key}.tmp"));
            if fs::write(&tmp, &jpeg).is_ok() {
                let _ = fs::rename(&tmp, &cache_path);
            }
        }

        Ok(jpeg)
    }

    /// Return a decoded RGBA image directly for native GPU upload (zero JPEG round-trip for previews).
    /// When `use_disk_cache` is true, checks and populates the shared JPEG thumbnail cache on disk.
    pub fn get_or_render_rgba(
        &self,
        library: &Library,
        photo: &PhotoRecord,
        max_dim: u32,
        edited: bool,
        use_disk_cache: bool,
    ) -> Result<RgbaImage, String> {
        let key = Self::disk_cache_key(photo, max_dim, edited);
        let cache_path = self.cache_dir.join(format!("{key}.jpg"));

        if use_disk_cache {
            if let Ok(cached_bytes) = fs::read(&cache_path) {
                if let Ok(img) = image::load_from_memory(&cached_bytes) {
                    return Ok(img.to_rgba8());
                }
            }
        }

        if photo.kind == MediaKind::Video {
            let jpeg = video::extract_video_thumb_jpeg(&photo.path, max_dim)?;
            if use_disk_cache {
                let tmp = self.cache_dir.join(format!("{key}.tmp"));
                if fs::write(&tmp, &jpeg).is_ok() {
                    let _ = fs::rename(&tmp, &cache_path);
                }
            }
            return image::load_from_memory(&jpeg)
                .map(|img| img.to_rgba8())
                .map_err(|e| format!("video thumb decode failed: {e}"));
        }

        let ops: &[EditOp] = if edited { &photo.edits.ops } else { &[] };
        let is_raw = photo.kind == MediaKind::Raw;

        let rendered = if max_dim <= 480 {
            let raw_bytes = fs::read(&photo.path)
                .map_err(|e| format!("failed to read '{}': {e}", photo.path.display()))?;
            let exif = read_exif_from_bytes(&raw_bytes);
            let pre_dim = if ops.is_empty() { max_dim } else { max_dim * 2 };
            let (base, orig_w, orig_h) = decode_any_from_bytes(&raw_bytes, is_raw, Some(pre_dim))
                .map_err(|e| format!("decode failed for '{}': {e}", photo.filename))?;
            library.update_dimensions(&photo.id, orig_w, orig_h, exif.date_taken);
            let edited_img = if ops.is_empty() {
                base
            } else {
                apply_edit_stack(base, ops)
            };
            if edited_img.width().max(edited_img.height()) > max_dim {
                resize_fit_fast(&edited_img, max_dim)
            } else {
                edited_img
            }
        } else {
            let base = self.get_or_decode_base(library, photo)?;
            let working = (*base).clone();
            let edited_img = if ops.is_empty() {
                working
            } else {
                apply_edit_stack(working, ops)
            };
            if edited_img.width().max(edited_img.height()) > max_dim {
                resize_fit_lanczos3(&edited_img, max_dim)
            } else {
                edited_img
            }
        };

        if use_disk_cache {
            if let Ok(jpeg) = encode_jpeg(&rendered, 82) {
                let tmp = self.cache_dir.join(format!("{key}.tmp"));
                if fs::write(&tmp, &jpeg).is_ok() {
                    let _ = fs::rename(&tmp, &cache_path);
                }
            }
        }

        Ok(rendered)
    }

    pub fn compute_photo_histogram(
        &self,
        library: &Library,
        photo: &PhotoRecord,
    ) -> Result<Histogram, String> {
        if photo.kind == MediaKind::Video {
            return Ok(Histogram {
                r: vec![0; 256],
                g: vec![0; 256],
                b: vec![0; 256],
                luma: vec![0; 256],
            });
        }
        let base = self.get_or_decode_base(library, photo)?;
        let small = resize_fit_fast(&base, 384);
        let edited = if photo.edits.is_empty() {
            small
        } else {
            apply_edit_stack(small, &photo.edits.ops)
        };
        Ok(compute_histogram(&edited))
    }

    /// Low-priority background thumbnail pre-warming so first-time grid scrolls feel instant.
    /// Per-file decode failures are isolated and reported into `HealthTracker`.
    pub fn spawn_prewarm(
        self: &Arc<Self>,
        library: Arc<Library>,
        health: Arc<crate::health::HealthTracker>,
        events: tokio::sync::broadcast::Sender<photodeck_proto::RpcEvent>,
    ) {
        let cache = Arc::clone(self);
        tokio::spawn(async move {
            let records = library.all_photo_records();
            let missing: Vec<PhotoRecord> = records
                .into_iter()
                .filter(|r| !cache.has_cached_thumb(r, 360))
                .collect();
            if missing.is_empty() {
                return;
            }
            tracing::info!("background pre-warming {} thumbnails...", missing.len());
            let mut warmed = 0usize;
            let mut failed = 0usize;
            for rec in missing {
                let _permit = match cache.decode_sem.clone().acquire_owned().await {
                    Ok(p) => p,
                    Err(_) => break,
                };
                let c = cache.clone();
                let l = library.clone();
                let pid = rec.id.clone();
                let fname = rec.filename.clone();
                let pstr = rec.path.to_string_lossy().to_string();
                let res = tokio::task::spawn_blocking(move || {
                    c.get_or_render_jpeg(&l, &rec, 360, true, 80, true)
                })
                .await;
                match res {
                    Ok(Ok(_)) => {
                        health.record_ok(&pid);
                        warmed += 1;
                    }
                    Ok(Err(err)) => {
                        failed += 1;
                        tracing::debug!("skipping unreadable file '{}': {err}", fname);
                        if let Some(report) = health.record_failure(&pid, &fname, &pstr, &err) {
                            let _ = events.send(photodeck_proto::RpcEvent::new("Library.health", report));
                        }
                    }
                    Err(e) => {
                        failed += 1;
                        if let Some(report) = health.record_failure(&pid, &fname, &pstr, &e.to_string()) {
                            let _ = events.send(photodeck_proto::RpcEvent::new("Library.health", report));
                        }
                    }
                }
                tokio::task::yield_now().await;
            }
            tracing::info!("background pre-warm finished ({warmed} cached, {failed} unreadable)");
        });
    }

    /// Export a batch of photos at full (or resized) resolution in parallel using `rayon`.
    pub fn export_to_folder(
        &self,
        library: &Library,
        params: &ExportToFolderParams,
    ) -> Result<ExportResult, String> {
        let dest = PathBuf::from(&params.dest_dir);
        fs::create_dir_all(&dest)
            .map_err(|e| format!("cannot create export dir '{}': {e}", dest.display()))?;

        let items: Vec<(usize, PhotoRecord)> = params
            .photo_ids
            .iter()
            .enumerate()
            .filter_map(|(idx, id)| library.get_photo(id).map(|rec| (idx, rec)))
            .collect();

        let results: Vec<Result<String, String>> = items
            .into_par_iter()
            .map(|(idx, rec)| {
                if rec.kind == MediaKind::Video {
                    let target = dest.join(&rec.filename);
                    fs::copy(&rec.path, &target)
                        .map_err(|e| format!("{}: copy failed: {e}", rec.filename))?;
                    return Ok(target.to_string_lossy().to_string());
                }

                let raw_bytes = fs::read(&rec.path)
                    .map_err(|e| format!("{}: read failed: {e}", rec.filename))?;
                let rendered = render_export_image(
                    &raw_bytes,
                    rec.kind == MediaKind::Raw,
                    &rec.edits.ops,
                    params.max_dim,
                    params.watermark.as_deref(),
                )
                .map_err(|e| format!("{}: {e}", rec.filename))?;

                let (encoded, ext) = encode_format(&rendered, &params.format, params.quality)
                    .map_err(|e| format!("{}: encode failed: {e}", rec.filename))?;

                let stem = rec
                    .path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("photo");
                let out_name = if params.rename_sequential {
                    format!("{:04}_{stem}.{ext}", idx + 1)
                } else {
                    format!("{stem}.{ext}")
                };
                let target = dest.join(out_name);
                fs::write(&target, &encoded)
                    .map_err(|e| format!("{}: write failed: {e}", rec.filename))?;
                Ok(target.to_string_lossy().to_string())
            })
            .collect();

        let mut files = Vec::new();
        let mut errors = Vec::new();
        for r in results {
            match r {
                Ok(f) => files.push(f),
                Err(e) => errors.push(e),
            }
        }

        Ok(ExportResult {
            exported: files.len(),
            failed: errors.len(),
            dest_dir: dest.to_string_lossy().to_string(),
            files,
            errors,
        })
    }

    /// Safe Baked Save: backs up untouched original into `.photodeck-originals/` (first time only),
    /// writes the baked edited image to disk, and clears the sidecar edit stack.
    pub fn save_baked(
        &self,
        library: &Library,
        photo_id: &str,
        quality: u8,
    ) -> Result<PhotoSummary, String> {
        let rec = library
            .get_photo(photo_id)
            .ok_or_else(|| format!("photo not found: {photo_id}"))?;
        if rec.kind != MediaKind::Photo {
            return Err("safe baked save is only supported for raster photos (use Export for RAW/Video)".to_string());
        }
        if rec.edits.is_empty() {
            return Ok(rec.to_summary());
        }

        let originals_dir = rec.folder_path.join(ORIGINALS_DIR_NAME);
        fs::create_dir_all(&originals_dir)
            .map_err(|e| format!("cannot create backup dir: {e}"))?;
        let backup_path = originals_dir.join(&rec.filename);
        if !backup_path.exists() {
            fs::copy(&rec.path, &backup_path)
                .map_err(|e| format!("failed to back up original: {e}"))?;
        }

        let raw_bytes = fs::read(&rec.path).map_err(|e| format!("read failed: {e}"))?;
        let rendered = render_export_image(&raw_bytes, false, &rec.edits.ops, None, None)?;
        let ext = rec
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("jpg");
        let fmt = if ext.eq_ignore_ascii_case("png") {
            "png"
        } else if ext.eq_ignore_ascii_case("webp") {
            "webp"
        } else {
            "jpeg"
        };
        let (encoded, _) =
            encode_format(&rendered, fmt, quality).map_err(|e| format!("encode failed: {e}"))?;

        let tmp = rec.folder_path.join(format!(".{}.save.tmp", rec.filename));
        fs::write(&tmp, &encoded).map_err(|e| format!("write failed: {e}"))?;
        fs::rename(&tmp, &rec.path).map_err(|e| format!("replace failed: {e}"))?;

        // Clear edits in sidecar (now baked into file) & refresh metadata/backup flag
        library.revert_edits(photo_id)?;
        library
            .refresh_single_file_meta(photo_id)
            .ok_or_else(|| "failed to refresh saved photo metadata".to_string())
    }

    /// Restore untouched original from `.photodeck-originals/` and clear sidecar edits.
    pub fn restore_original(
        &self,
        library: &Library,
        photo_id: &str,
    ) -> Result<PhotoSummary, String> {
        let rec = library
            .get_photo(photo_id)
            .ok_or_else(|| format!("photo not found: {photo_id}"))?;
        let backup_path = rec.folder_path.join(ORIGINALS_DIR_NAME).join(&rec.filename);
        if !backup_path.is_file() {
            return Err("no backed-up original found in .photodeck-originals/".to_string());
        }
        fs::copy(&backup_path, &rec.path)
            .map_err(|e| format!("failed to restore original: {e}"))?;
        let _ = fs::remove_file(&backup_path);
        library.revert_edits(photo_id)?;
        library
            .refresh_single_file_meta(photo_id)
            .ok_or_else(|| "failed to refresh restored photo metadata".to_string())
    }
}
