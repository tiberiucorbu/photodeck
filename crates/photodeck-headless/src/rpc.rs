use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use photodeck_core::exif::read_exif_from_bytes;
use photodeck_proto::{
    AddRootParams, BatchEditParams, ExportToFolderParams, ListPhotosParams, MediaKind,
    PhotoDetails, PhotoIdParams, RpcEvent, RpcRequest, RpcResponse, SaveBakedParams,
    SetCaptionParams, SetEditsParams, SetStarParams, VideoSnapshotParams,
};
use tokio::sync::broadcast;

use crate::cache::MediaCache;
use crate::health::HealthTracker;
use crate::library::Library;
use crate::video;
use crate::watcher::WatcherHandle;

pub struct AppState {
    pub library: Arc<Library>,
    pub cache: Arc<MediaCache>,
    pub health: Arc<HealthTracker>,
    pub events: broadcast::Sender<RpcEvent>,
    pub watcher: Arc<WatcherHandle>,
    pub prewarm_enabled: bool,
}

impl AppState {
    pub fn emit(&self, event: &str, params: impl serde::Serialize) {
        let _ = self.events.send(RpcEvent::new(event, params));
    }
}

pub async fn dispatch_rpc(state: Arc<AppState>, req: RpcRequest) -> RpcResponse {
    let id = req.id;
    match req.method.as_str() {
        "Library.getStatus" => RpcResponse::ok(id, state.library.status()),

        "Library.getHealth" => RpcResponse::ok(id, state.health.report()),

        "Library.addRoot" => {
            let params: AddRootParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            let canon = match state.library.add_root(PathBuf::from(&params.path)) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32000, e),
            };
            if let Err(e) = state.watcher.watch_dir(&canon) {
                tracing::warn!("watcher failed on {}: {e}", canon.display());
            }
            state.health.reset();
            let lib = state.library.clone();
            let progress = tokio::task::spawn_blocking(move || lib.rescan_all())
                .await
                .unwrap_or_else(|_| state.library.status());
            if state.prewarm_enabled {
                state.cache.spawn_prewarm(
                    state.library.clone(),
                    state.health.clone(),
                    state.events.clone(),
                );
            }
            state.emit("Library.changed", &progress);
            RpcResponse::ok(id, progress)
        }

        "Library.removeRoot" => {
            let params: AddRootParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            state.library.remove_root(std::path::Path::new(&params.path));
            let lib = state.library.clone();
            let progress = tokio::task::spawn_blocking(move || lib.rescan_all())
                .await
                .unwrap_or_else(|_| state.library.status());
            state.emit("Library.changed", &progress);
            RpcResponse::ok(id, progress)
        }

        "Library.scan" => {
            state.health.reset();
            let lib = state.library.clone();
            let progress = tokio::task::spawn_blocking(move || lib.rescan_all())
                .await
                .unwrap_or_else(|_| state.library.status());
            if state.prewarm_enabled {
                state.cache.spawn_prewarm(
                    state.library.clone(),
                    state.health.clone(),
                    state.events.clone(),
                );
            }
            state.emit("Library.changed", &progress);
            RpcResponse::ok(id, progress)
        }

        "Library.listFolders" => RpcResponse::ok(id, state.library.list_folders()),

        "Library.listPhotos" => {
            let params: ListPhotosParams = if req.params.is_null() {
                ListPhotosParams::default()
            } else {
                match serde_json::from_value(req.params) {
                    Ok(p) => p,
                    Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
                }
            };
            RpcResponse::ok(id, state.library.list_photos(&params))
        }

        "Library.findDuplicates" => {
            let lib = state.library.clone();
            match tokio::task::spawn_blocking(move || lib.find_duplicates()).await {
                Ok(groups) => RpcResponse::ok(id, groups),
                Err(e) => RpcResponse::err(id, -32603, format!("duplicate scan error: {e}")),
            }
        }

        "Metadata.getDetails" => {
            let params: PhotoIdParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            let Some(photo) = state.library.get_photo(&params.photo_id) else {
                return RpcResponse::err(id, -32004, "photo not found");
            };
            let lib = state.library.clone();
            let details = tokio::task::spawn_blocking(move || {
                let exif = if photo.kind != MediaKind::Video {
                    fs::read(&photo.path)
                        .map(|b| read_exif_from_bytes(&b))
                        .unwrap_or_default()
                } else {
                    Default::default()
                };
                let (w, h) = match (photo.width, photo.height) {
                    (Some(w), Some(h)) => (Some(w), Some(h)),
                    _ if photo.kind == MediaKind::Photo => image::image_dimensions(&photo.path)
                        .map(|(w, h)| {
                            lib.update_dimensions(&photo.id, w, h, exif.date_taken.clone());
                            (Some(w), Some(h))
                        })
                        .unwrap_or((None, None)),
                    _ => (None, None),
                };
                let mut summary = photo.to_summary();
                summary.width = w;
                summary.height = h;
                if summary.date_taken.is_none() {
                    summary.date_taken = exif.date_taken.clone();
                }
                PhotoDetails {
                    summary,
                    edits: photo.edits,
                    exif,
                }
            })
            .await;

            match details {
                Ok(d) => RpcResponse::ok(id, d),
                Err(e) => RpcResponse::err(id, -32603, format!("task error: {e}")),
            }
        }

        "Metadata.setStar" => {
            let params: SetStarParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            match state.library.set_star(&params.photo_id, params.starred) {
                Ok(summary) => {
                    state.emit("Photo.updated", &summary);
                    RpcResponse::ok(id, summary)
                }
                Err(e) => RpcResponse::err(id, -32000, e),
            }
        }

        "Metadata.setCaption" => {
            let params: SetCaptionParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            match state.library.set_caption(&params.photo_id, params.caption) {
                Ok(summary) => {
                    state.emit("Photo.updated", &summary);
                    RpcResponse::ok(id, summary)
                }
                Err(e) => RpcResponse::err(id, -32000, e),
            }
        }

        "Edit.getStack" => {
            let params: PhotoIdParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            match state.library.get_photo(&params.photo_id) {
                Some(p) => RpcResponse::ok(id, p.edits),
                None => RpcResponse::err(id, -32004, "photo not found"),
            }
        }

        "Edit.setStack" => {
            let params: SetEditsParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            match state.library.set_edits(&params.photo_id, params.ops) {
                Ok(summary) => {
                    state.emit("Photo.updated", &summary);
                    RpcResponse::ok(id, summary)
                }
                Err(e) => RpcResponse::err(id, -32000, e),
            }
        }

        "Edit.batchApply" => {
            let params: BatchEditParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            let lib = state.library.clone();
            let updated = tokio::task::spawn_blocking(move || {
                lib.batch_edit(&params.photo_ids, &params.ops, params.replace)
            })
            .await
            .unwrap_or_default();
            for s in &updated {
                state.emit("Photo.updated", s);
            }
            RpcResponse::ok(id, updated)
        }

        "Edit.revert" => {
            let params: PhotoIdParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            match state.library.revert_edits(&params.photo_id) {
                Ok(summary) => {
                    state.emit("Photo.updated", &summary);
                    RpcResponse::ok(id, summary)
                }
                Err(e) => RpcResponse::err(id, -32000, e),
            }
        }

        "Export.toFolder" => {
            let params: ExportToFolderParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            let cache = state.cache.clone();
            let lib = state.library.clone();
            match tokio::task::spawn_blocking(move || cache.export_to_folder(&lib, &params)).await {
                Ok(Ok(res)) => RpcResponse::ok(id, res),
                Ok(Err(e)) => RpcResponse::err(id, -32000, e),
                Err(e) => RpcResponse::err(id, -32603, format!("export task error: {e}")),
            }
        }

        "Export.saveBaked" => {
            let params: SaveBakedParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            let cache = state.cache.clone();
            let lib = state.library.clone();
            match tokio::task::spawn_blocking(move || {
                cache.save_baked(&lib, &params.photo_id, params.quality)
            })
            .await
            {
                Ok(Ok(summary)) => {
                    state.emit("Photo.updated", &summary);
                    RpcResponse::ok(id, summary)
                }
                Ok(Err(e)) => RpcResponse::err(id, -32000, e),
                Err(e) => RpcResponse::err(id, -32603, format!("save task error: {e}")),
            }
        }

        "Export.restoreOriginal" => {
            let params: PhotoIdParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            let cache = state.cache.clone();
            let lib = state.library.clone();
            match tokio::task::spawn_blocking(move || {
                cache.restore_original(&lib, &params.photo_id)
            })
            .await
            {
                Ok(Ok(summary)) => {
                    state.emit("Photo.updated", &summary);
                    RpcResponse::ok(id, summary)
                }
                Ok(Err(e)) => RpcResponse::err(id, -32000, e),
                Err(e) => RpcResponse::err(id, -32603, format!("restore task error: {e}")),
            }
        }

        "Video.snapshot" => {
            let params: VideoSnapshotParams = match serde_json::from_value(req.params) {
                Ok(p) => p,
                Err(e) => return RpcResponse::err(id, -32602, format!("invalid params: {e}")),
            };
            let Some(photo) = state.library.get_photo(&params.photo_id) else {
                return RpcResponse::err(id, -32004, "video not found");
            };
            if photo.kind != MediaKind::Video {
                return RpcResponse::err(id, -32000, "item is not a video");
            }
            let stem = photo
                .path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("video");
            let ts_ms = (params.time_sec.max(0.0) * 1000.0).round() as u64;
            let dest_path = photo
                .folder_path
                .join(format!("{stem}_frame_{ts_ms}ms.jpg"));
            let src_path = photo.path.clone();
            let dest_clone = dest_path.clone();
            let lib = state.library.clone();
            let res = tokio::task::spawn_blocking(move || {
                video::capture_video_snapshot(&src_path, params.time_sec, &dest_clone)?;
                let progress = lib.rescan_all();
                Ok::<_, String>((dest_clone.to_string_lossy().to_string(), progress))
            })
            .await;

            match res {
                Ok(Ok((saved_path, progress))) => {
                    state.emit("Library.changed", &progress);
                    RpcResponse::ok(id, serde_json::json!({ "saved_path": saved_path }))
                }
                Ok(Err(e)) => RpcResponse::err(id, -32000, e),
                Err(e) => RpcResponse::err(id, -32603, format!("snapshot task error: {e}")),
            }
        }

        other => RpcResponse::err(id, -32601, format!("method not found: {other}")),
    }
}
