use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, UNIX_EPOCH};

use parking_lot::RwLock;
use photodeck_core::sidecar::{FolderSidecar, PhotoSidecarEntry};
use photodeck_core::{classify_media_ext, edit_stack_hash, is_ignored_dir_name};
use photodeck_proto::{
    DuplicateGroup, EditOp, EditStack, FolderId, FolderInfo, ListPhotosParams, MediaKind, PhotoId,
    PhotoSummary, ScanProgress,
};
use rayon::prelude::*;

use crate::db::IndexDb;

pub const ORIGINALS_DIR_NAME: &str = ".photodeck-originals";

#[derive(Debug, Clone)]
pub struct PhotoRecord {
    pub id: PhotoId,
    pub folder_id: FolderId,
    pub folder_path: PathBuf,
    pub path: PathBuf,
    pub filename: String,
    pub kind: MediaKind,
    pub size_bytes: u64,
    pub mtime: i64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub starred: bool,
    pub caption: String,
    pub edits: EditStack,
    pub has_backup: bool,
    pub edit_hash: String,
    pub date_taken: Option<String>,
    pub content_hash: Option<String>,
}

impl PhotoRecord {
    pub fn to_summary(&self) -> PhotoSummary {
        PhotoSummary {
            id: self.id.clone(),
            folder_id: self.folder_id.clone(),
            filename: self.filename.clone(),
            path: self.path.to_string_lossy().to_string(),
            kind: self.kind,
            size_bytes: self.size_bytes,
            mtime: self.mtime,
            width: self.width,
            height: self.height,
            starred: self.starred,
            caption: self.caption.clone(),
            has_edits: !self.edits.is_empty(),
            has_backup: self.has_backup,
            edit_hash: self.edit_hash.clone(),
            date_taken: self.date_taken.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct FolderRecord {
    id: FolderId,
    name: String,
    path: PathBuf,
    photo_ids: Vec<PhotoId>,
    latest_mtime: i64,
}

#[derive(Default)]
struct LibraryInner {
    roots: Vec<PathBuf>,
    folders: HashMap<FolderId, FolderRecord>,
    photos: HashMap<PhotoId, PhotoRecord>,
    last_elapsed_ms: u64,
    scanning: bool,
}

pub struct Library {
    inner: RwLock<LibraryInner>,
    db: Arc<IndexDb>,
}

impl Library {
    pub fn new(db: Arc<IndexDb>) -> Self {
        Self {
            inner: RwLock::new(LibraryInner::default()),
            db,
        }
    }

    pub fn stable_id(path: &Path) -> String {
        let h = blake3::hash(path.to_string_lossy().as_bytes()).to_hex();
        h[..16].to_string()
    }

    pub fn add_root(&self, path: PathBuf) -> Result<PathBuf, String> {
        let canon = fs::canonicalize(&path)
            .map_err(|e| format!("cannot access '{}': {e}", path.display()))?;
        if !canon.is_dir() {
            return Err(format!("'{}' is not a directory", canon.display()));
        }
        let mut inner = self.inner.write();
        if !inner.roots.contains(&canon) {
            inner.roots.push(canon.clone());
        }
        Ok(canon)
    }

    pub fn remove_root(&self, path: &Path) {
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut inner = self.inner.write();
        inner.roots.retain(|r| r != &canon && r != path);
    }

    pub fn status(&self) -> ScanProgress {
        let inner = self.inner.read();
        ScanProgress {
            scanning: inner.scanning,
            roots: inner
                .roots
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect(),
            folders_found: inner.folders.len(),
            photos_found: inner.photos.len(),
            elapsed_ms: inner.last_elapsed_ms,
        }
    }

    /// Perform a fast parallel native scan across all configured root directories using `jwalk`,
    /// hydrating cached dimensions/EXIF dates/content hashes from SQLite for unchanged files.
    pub fn rescan_all(&self) -> ScanProgress {
        let roots = {
            let mut inner = self.inner.write();
            inner.scanning = true;
            inner.roots.clone()
        };

        let start = Instant::now();
        let db_cache = self.db.load_all();

        let mut by_folder: BTreeMap<PathBuf, Vec<(PathBuf, String, MediaKind, u64, i64)>> =
            BTreeMap::new();
        let mut seen_paths: HashSet<PathBuf> = HashSet::new();

        for root in &roots {
            let walker = jwalk::WalkDir::new(root)
                .skip_hidden(true)
                .process_read_dir(|_depth, _path, _state, children| {
                    children.retain(|res| match res {
                        Ok(entry) => {
                            if entry.file_type().is_dir() {
                                let name = entry.file_name().to_string_lossy();
                                !is_ignored_dir_name(&name)
                            } else {
                                true
                            }
                        }
                        Err(_) => false,
                    });
                });

            for entry in walker.into_iter().flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                let path = entry.path();
                let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                    continue;
                };
                let Some(kind) = classify_media_ext(ext) else {
                    continue;
                };
                if !seen_paths.insert(path.clone()) {
                    continue;
                }
                let Some(parent) = path.parent() else {
                    continue;
                };
                let filename = entry.file_name().to_string_lossy().to_string();
                let (size_bytes, mtime) = entry
                    .metadata()
                    .map(|m| {
                        let mt = m
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        (m.len(), mt)
                    })
                    .unwrap_or((0, 0));

                by_folder
                    .entry(parent.to_path_buf())
                    .or_default()
                    .push((path, filename, kind, size_bytes, mtime));
            }
        }

        let prev_mem: HashMap<PhotoId, (u64, i64, Option<u32>, Option<u32>, Option<String>, Option<String>)> = {
            let inner = self.inner.read();
            inner
                .photos
                .iter()
                .map(|(id, p)| {
                    (
                        id.clone(),
                        (
                            p.size_bytes,
                            p.mtime,
                            p.width,
                            p.height,
                            p.date_taken.clone(),
                            p.content_hash.clone(),
                        ),
                    )
                })
                .collect()
        };

        let mut folders = HashMap::new();
        let mut photos = HashMap::new();

        for (folder_path, mut items) in by_folder {
            items.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
            let folder_id = Self::stable_id(&folder_path);
            let folder_name = folder_path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| folder_path.to_string_lossy().to_string());

            let ini = read_folder_ini(&folder_path);
            let ini_entries = ini.photo_entries();
            let originals_dir = folder_path.join(ORIGINALS_DIR_NAME);
            let has_originals_dir = originals_dir.is_dir();

            let mut photo_ids = Vec::with_capacity(items.len());
            let mut latest_mtime = 0i64;

            for (path, filename, kind, size_bytes, mtime) in items {
                latest_mtime = latest_mtime.max(mtime);
                let id = Self::stable_id(&path);
                let ini_entry = ini_entries
                    .get(&filename)
                    .or_else(|| {
                        ini_entries
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(&filename))
                            .map(|(_, v)| v)
                    })
                    .cloned()
                    .unwrap_or_default();

                let edit_hash = edit_stack_hash(&ini_entry.edits);
                let has_backup = has_originals_dir && originals_dir.join(&filename).is_file();

                // Hydrate cached metadata if file size & mtime haven't changed
                let (width, height, date_taken, content_hash) =
                    if let Some((ps, pm, pw, ph, pd, phash)) = prev_mem.get(&id) {
                        if *ps == size_bytes && *pm == mtime {
                            (*pw, *ph, pd.clone(), phash.clone())
                        } else {
                            (None, None, None, None)
                        }
                    } else if let Some(cached) = db_cache.get(&id) {
                        if cached.size_bytes == size_bytes && cached.mtime == mtime {
                            (
                                cached.width,
                                cached.height,
                                cached.date_taken.clone(),
                                cached.content_hash.clone(),
                            )
                        } else {
                            (None, None, None, None)
                        }
                    } else {
                        (None, None, None, None)
                    };

                photo_ids.push(id.clone());
                photos.insert(
                    id.clone(),
                    PhotoRecord {
                        id,
                        folder_id: folder_id.clone(),
                        folder_path: folder_path.clone(),
                        path,
                        filename,
                        kind,
                        size_bytes,
                        mtime,
                        width,
                        height,
                        starred: ini_entry.starred,
                        caption: ini_entry.caption,
                        edits: ini_entry.edits,
                        has_backup,
                        edit_hash,
                        date_taken,
                        content_hash,
                    },
                );
            }

            folders.insert(
                folder_id.clone(),
                FolderRecord {
                    id: folder_id,
                    name: folder_name,
                    path: folder_path,
                    photo_ids,
                    latest_mtime,
                },
            );
        }

        let elapsed_ms = start.elapsed().as_millis() as u64;
        let mut inner = self.inner.write();
        inner.folders = folders;
        inner.photos = photos;
        inner.last_elapsed_ms = elapsed_ms;
        inner.scanning = false;

        ScanProgress {
            scanning: false,
            roots: inner
                .roots
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect(),
            folders_found: inner.folders.len(),
            photos_found: inner.photos.len(),
            elapsed_ms,
        }
    }

    pub fn list_folders(&self) -> Vec<FolderInfo> {
        let inner = self.inner.read();
        let mut list: Vec<FolderInfo> = inner
            .folders
            .values()
            .map(|f| FolderInfo {
                id: f.id.clone(),
                name: f.name.clone(),
                path: f.path.to_string_lossy().to_string(),
                photo_count: f.photo_ids.len(),
                latest_mtime: f.latest_mtime,
            })
            .collect();
        list.sort_by(|a, b| {
            b.latest_mtime
                .cmp(&a.latest_mtime)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        list
    }

    pub fn list_photos(&self, params: &ListPhotosParams) -> Vec<PhotoSummary> {
        let inner = self.inner.read();
        let query_lower = params
            .query
            .as_deref()
            .map(|q| q.trim().to_lowercase())
            .filter(|q| !q.is_empty());

        let iter: Box<dyn Iterator<Item = &PhotoRecord>> = if let Some(ref fid) = params.folder_id {
            if let Some(folder) = inner.folders.get(fid) {
                Box::new(folder.photo_ids.iter().filter_map(|pid| inner.photos.get(pid)))
            } else {
                return Vec::new();
            }
        } else {
            Box::new(inner.photos.values())
        };

        let mut results: Vec<PhotoSummary> = iter
            .filter(|p| {
                if params.starred_only && !p.starred {
                    return false;
                }
                if params.edited_only && p.edits.is_empty() {
                    return false;
                }
                if params.videos_only && p.kind != MediaKind::Video {
                    return false;
                }
                if params.raw_only && p.kind != MediaKind::Raw {
                    return false;
                }
                if let Some(ref q) = query_lower {
                    let in_name = p.filename.to_lowercase().contains(q);
                    let in_cap = p.caption.to_lowercase().contains(q);
                    let in_folder = p
                        .folder_path
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(q);
                    if !(in_name || in_cap || in_folder) {
                        return false;
                    }
                }
                true
            })
            .map(|p| p.to_summary())
            .collect();

        if params.folder_id.is_none() {
            results.sort_by(|a, b| {
                b.mtime
                    .cmp(&a.mtime)
                    .then_with(|| a.filename.to_lowercase().cmp(&b.filename.to_lowercase()))
            });
        }
        results
    }

    pub fn all_photo_records(&self) -> Vec<PhotoRecord> {
        let inner = self.inner.read();
        let mut recs: Vec<PhotoRecord> = inner.photos.values().cloned().collect();
        recs.sort_by(|a, b| b.mtime.cmp(&a.mtime));
        recs
    }

    pub fn get_photo(&self, photo_id: &str) -> Option<PhotoRecord> {
        self.inner.read().photos.get(photo_id).cloned()
    }

    pub fn update_dimensions(
        &self,
        photo_id: &str,
        width: u32,
        height: u32,
        date_taken: Option<String>,
    ) {
        let db_row = {
            let mut inner = self.inner.write();
            if let Some(p) = inner.photos.get_mut(photo_id) {
                p.width = Some(width);
                p.height = Some(height);
                if p.date_taken.is_none() && date_taken.is_some() {
                    p.date_taken = date_taken;
                }
                Some((
                    p.id.clone(),
                    p.path.to_string_lossy().to_string(),
                    p.size_bytes,
                    p.mtime,
                    p.width,
                    p.height,
                    p.date_taken.clone(),
                    p.content_hash.clone(),
                ))
            } else {
                None
            }
        };
        if let Some((id, path, size, mtime, w, h, dt, hash)) = db_row {
            self.db.upsert_photo(
                &id,
                &path,
                size,
                mtime,
                w,
                h,
                dt.as_deref(),
                hash.as_deref(),
            );
        }
    }

    pub fn set_star(&self, photo_id: &str, starred: bool) -> Result<PhotoSummary, String> {
        self.mutate_photo_ini(photo_id, |p| {
            p.starred = starred;
        })
    }

    pub fn set_caption(&self, photo_id: &str, caption: String) -> Result<PhotoSummary, String> {
        self.mutate_photo_ini(photo_id, |p| {
            p.caption = caption;
        })
    }

    pub fn set_edits(&self, photo_id: &str, ops: Vec<EditOp>) -> Result<PhotoSummary, String> {
        self.mutate_photo_ini(photo_id, |p| {
            p.edits = EditStack { ops };
            p.edit_hash = edit_stack_hash(&p.edits);
        })
    }

    pub fn revert_edits(&self, photo_id: &str) -> Result<PhotoSummary, String> {
        self.set_edits(photo_id, Vec::new())
    }

    /// Apply or merge a list of edits across multiple photos (Batch Edit / Paste All Effects).
    pub fn batch_edit(
        &self,
        photo_ids: &[PhotoId],
        ops: &[EditOp],
        replace: bool,
    ) -> Vec<PhotoSummary> {
        let mut updated = Vec::new();
        for pid in photo_ids {
            let res = self.mutate_photo_ini(pid, |p| {
                if replace {
                    p.edits = EditStack { ops: ops.to_vec() };
                } else {
                    for op in ops {
                        merge_op(&mut p.edits.ops, op.clone());
                    }
                }
                p.edit_hash = edit_stack_hash(&p.edits);
            });
            if let Ok(summary) = res {
                updated.push(summary);
            }
        }
        updated
    }

    /// Fast 2-stage exact duplicate finder:
    /// 1. Group by `size_bytes` (eliminates >99% of unique files with zero I/O).
    /// 2. Compute streaming BLAKE3 hashes in parallel only for size-collision candidates,
    ///    caching hashes in SQLite.
    pub fn find_duplicates(&self) -> Vec<DuplicateGroup> {
        let candidates: Vec<PhotoRecord> = {
            let inner = self.inner.read();
            let mut by_size: HashMap<u64, Vec<PhotoRecord>> = HashMap::new();
            for p in inner.photos.values() {
                if p.size_bytes > 0 {
                    by_size.entry(p.size_bytes).or_default().push(p.clone());
                }
            }
            by_size
                .into_values()
                .filter(|grp| grp.len() > 1)
                .flatten()
                .collect()
        };

        let hashed: Vec<(PhotoRecord, String)> = candidates
            .into_par_iter()
            .filter_map(|rec| {
                if let Some(ref h) = rec.content_hash {
                    return Some((rec.clone(), h.clone()));
                }
                let hash = hash_file_blake3(&rec.path).ok()?;
                Some((rec, hash))
            })
            .collect();

        // Persist newly computed hashes into memory & SQLite
        {
            let mut inner = self.inner.write();
            for (rec, h) in &hashed {
                if rec.content_hash.is_none() {
                    if let Some(p) = inner.photos.get_mut(&rec.id) {
                        p.content_hash = Some(h.clone());
                    }
                    self.db.upsert_photo(
                        &rec.id,
                        &rec.path.to_string_lossy(),
                        rec.size_bytes,
                        rec.mtime,
                        rec.width,
                        rec.height,
                        rec.date_taken.as_deref(),
                        Some(h),
                    );
                    self.db.update_hash(&rec.id, h);
                }
            }
        }

        let mut by_hash: HashMap<String, Vec<PhotoRecord>> = HashMap::new();
        for (rec, h) in hashed {
            by_hash.entry(h).or_default().push(rec);
        }

        let mut groups: Vec<DuplicateGroup> = by_hash
            .into_iter()
            .filter(|(_, recs)| recs.len() > 1)
            .map(|(hash, mut recs)| {
                recs.sort_by(|a, b| a.path.cmp(&b.path));
                let size_bytes = recs[0].size_bytes;
                DuplicateGroup {
                    hash,
                    size_bytes,
                    photos: recs.into_iter().map(|r| r.to_summary()).collect(),
                }
            })
            .collect();

        groups.sort_by(|a, b| {
            (b.size_bytes * b.photos.len() as u64).cmp(&(a.size_bytes * a.photos.len() as u64))
        });
        groups
    }

    pub fn refresh_single_file_meta(&self, photo_id: &str) -> Option<PhotoSummary> {
        let mut inner = self.inner.write();
        let rec = inner.photos.get_mut(photo_id)?;
        if let Ok(meta) = fs::metadata(&rec.path) {
            rec.size_bytes = meta.len();
            rec.mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(rec.mtime);
        }
        rec.has_backup = rec
            .folder_path
            .join(ORIGINALS_DIR_NAME)
            .join(&rec.filename)
            .is_file();
        rec.content_hash = None;
        Some(rec.to_summary())
    }

    fn mutate_photo_ini(
        &self,
        photo_id: &str,
        mutate: impl FnOnce(&mut PhotoRecord),
    ) -> Result<PhotoSummary, String> {
        let (folder_path, filename, ini_entry, summary) = {
            let mut inner = self.inner.write();
            let rec = inner
                .photos
                .get_mut(photo_id)
                .ok_or_else(|| format!("photo not found: {photo_id}"))?;
            mutate(rec);
            let entry = PhotoSidecarEntry {
                starred: rec.starred,
                caption: rec.caption.clone(),
                edits: rec.edits.clone(),
            };
            (
                rec.folder_path.clone(),
                rec.filename.clone(),
                entry,
                rec.to_summary(),
            )
        };

        write_folder_ini_entry(&folder_path, &filename, &ini_entry)?;
        Ok(summary)
    }
}

fn merge_op(existing: &mut Vec<EditOp>, op: EditOp) {
    let disc = std::mem::discriminant(&op);
    if let EditOp::Rotate { turns } = op {
        if let Some(pos) = existing
            .iter()
            .position(|o| matches!(o, EditOp::Rotate { .. }))
        {
            if let EditOp::Rotate { turns: cur } = existing[pos] {
                let next = (cur + turns) % 4;
                if next == 0 {
                    existing.remove(pos);
                } else {
                    existing[pos] = EditOp::Rotate { turns: next };
                }
                return;
            }
        }
        if turns % 4 != 0 {
            existing.insert(0, EditOp::Rotate { turns: turns % 4 });
        }
        return;
    }

    if let Some(pos) = existing
        .iter()
        .position(|o| std::mem::discriminant(o) == disc)
    {
        existing[pos] = op;
    } else {
        existing.push(op);
    }
}

fn hash_file_blake3(path: &Path) -> Result<String, std::io::Error> {
    let mut file = fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex()[..32].to_string())
}

fn find_ini_path(folder: &Path) -> PathBuf {
    folder.join(".photodeck.ini")
}

fn read_folder_ini(folder: &Path) -> FolderSidecar {
    let path = find_ini_path(folder);
    match fs::read_to_string(&path) {
        Ok(content) => FolderSidecar::parse(&content),
        Err(_) => FolderSidecar::default(),
    }
}

fn write_folder_ini_entry(
    folder: &Path,
    filename: &str,
    entry: &PhotoSidecarEntry,
) -> Result<(), String> {
    let path = find_ini_path(folder);
    let mut ini = read_folder_ini(folder);
    ini.set_photo(filename, entry);
    let content = ini.serialize();

    // Atomic write-then-rename so we never corrupt an existing `.photodeck.ini`.
    let tmp = folder.join(".photodeck.ini.tmp");
    fs::write(&tmp, content.as_bytes())
        .map_err(|e| format!("failed to write '{}': {e}", tmp.display()))?;
    fs::rename(&tmp, &path)
        .map_err(|e| format!("failed to replace '{}': {e}", path.display()))?;
    Ok(())
}
