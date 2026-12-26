use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};

use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use image::RgbaImage;
use parking_lot::Mutex;
use photodeck_proto::{Histogram, MediaKind, PhotoSummary};

use crate::backend::DesktopBackend;

pub const THUMB_PX: u32 = 360;
pub const PREVIEW_PX: u32 = 1600;
const MAX_GPU_THUMBS: usize = 420;
const MAX_GPU_PREVIEWS: usize = 16;

pub fn rgba_to_color_image(img: RgbaImage) -> ColorImage {
    let size = [img.width() as usize, img.height() as usize];
    ColorImage::from_rgba_unmultiplied(size, img.as_raw())
}

pub fn thumb_cache_key(p: &PhotoSummary) -> String {
    format!("{}:{}:{}", p.id, p.edit_hash, p.mtime)
}

pub fn preview_cache_key(p: &PhotoSummary, original: bool) -> String {
    format!(
        "{}:{}:{}:{}",
        p.id,
        p.edit_hash,
        p.mtime,
        if original { "o" } else { "e" }
    )
}

struct ThumbJob {
    key: String,
    photo: PhotoSummary,
}

enum ThumbResult {
    Ready { key: String, image: ColorImage },
    Failed { key: String },
}

/// Bounded-concurrency, viewport-first (top-to-bottom) GPU thumbnail loader + VRAM LRU.
pub struct ThumbManager {
    textures: HashMap<String, TextureHandle>,
    lru: VecDeque<String>,
    failed: HashSet<String>,
    inflight: HashSet<String>,
    queue: Arc<Mutex<Vec<ThumbJob>>>,
    tx: mpsc::Sender<ThumbResult>,
    rx: mpsc::Receiver<ThumbResult>,
    active_workers: Arc<AtomicU64>,
    max_workers: u64,
}

impl ThumbManager {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let workers = std::thread::available_parallelism()
            .map(|n| n.get() as u64)
            .unwrap_or(4)
            .clamp(2, 4);
        Self {
            textures: HashMap::new(),
            lru: VecDeque::new(),
            failed: HashSet::new(),
            inflight: HashSet::new(),
            queue: Arc::new(Mutex::new(Vec::new())),
            tx,
            rx,
            active_workers: Arc::new(AtomicU64::new(0)),
            max_workers: workers,
        }
    }

    pub fn clear(&mut self) {
        self.textures.clear();
        self.lru.clear();
        self.failed.clear();
        self.inflight.clear();
        self.queue.lock().clear();
    }

    pub fn invalidate_photo(&mut self, photo_id: &str) {
        let prefix = format!("{photo_id}:");
        self.textures.retain(|k, _| !k.starts_with(&prefix));
        self.lru.retain(|k| !k.starts_with(&prefix));
        self.failed.retain(|k| !k.starts_with(&prefix));
        self.inflight.retain(|k| !k.starts_with(&prefix));
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        for _ in 0..12 {
            match self.rx.try_recv() {
                Ok(ThumbResult::Ready { key, image }) => {
                    self.inflight.remove(&key);
                    self.failed.remove(&key);
                    let tex = ctx.load_texture(&key, image, TextureOptions::LINEAR);
                    self.textures.insert(key.clone(), tex);
                    self.lru.push_front(key);
                    while self.lru.len() > MAX_GPU_THUMBS {
                        if let Some(old) = self.lru.pop_back() {
                            self.textures.remove(&old);
                        }
                    }
                }
                Ok(ThumbResult::Failed { key }) => {
                    self.inflight.remove(&key);
                    self.failed.insert(key);
                }
                Err(_) => break,
            }
        }
    }

    pub fn get(&self, p: &PhotoSummary) -> Option<&TextureHandle> {
        self.textures.get(&thumb_cache_key(p))
    }

    pub fn is_failed(&self, p: &PhotoSummary) -> bool {
        self.failed.contains(&thumb_cache_key(p))
    }

    /// Queue visible tiles in reverse order onto a LIFO stack so the latest scroll viewport
    /// renders top-to-bottom, left-to-right!
    pub fn ensure_visible(
        &mut self,
        visible: &[&PhotoSummary],
        backend: &DesktopBackend,
        ctx: &egui::Context,
    ) {
        let mut added = false;
        {
            let mut q = self.queue.lock();
            for p in visible.iter().rev() {
                let key = thumb_cache_key(p);
                if self.textures.contains_key(&key)
                    || self.failed.contains(&key)
                    || self.inflight.contains(&key)
                {
                    continue;
                }
                self.inflight.insert(key.clone());
                q.push(ThumbJob {
                    key,
                    photo: (*p).clone(),
                });
                added = true;
            }
            if q.len() > 160 {
                let drop_n = q.len() - 120;
                for dropped in q.drain(0..drop_n) {
                    self.inflight.remove(&dropped.key);
                }
            }
        }
        if added {
            self.pump(backend, ctx);
        }
    }

    fn pump(&self, backend: &DesktopBackend, ctx: &egui::Context) {
        loop {
            let cur = self.active_workers.load(Ordering::Relaxed);
            if cur >= self.max_workers {
                break;
            }
            if self.queue.lock().is_empty() {
                break;
            }
            if self
                .active_workers
                .compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::Relaxed)
                .is_err()
            {
                continue;
            }
            let queue = self.queue.clone();
            let active = self.active_workers.clone();
            let tx = self.tx.clone();
            let backend = backend.clone();
            let ctx = ctx.clone();
            rayon::spawn(move || {
                while let Some(job) = {
                    let mut q = queue.lock();
                    q.pop()
                } {
                    match backend.load_thumb_rgba(&job.photo, THUMB_PX) {
                        Ok(rgba) => {
                            let _ = tx.send(ThumbResult::Ready {
                                key: job.key,
                                image: rgba_to_color_image(rgba),
                            });
                        }
                        Err(_) => {
                            let _ = tx.send(ThumbResult::Failed { key: job.key });
                        }
                    }
                    ctx.request_repaint();
                }
                active.fetch_sub(1, Ordering::SeqCst);
            });
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewSlot {
    Main,
    CompareLeft,
    CompareRight,
}

pub enum EditorLoadMsg {
    Image {
        req_id: u64,
        slot: PreviewSlot,
        cache_key: String,
        result: Result<ColorImage, String>,
    },
    Prefetch {
        cache_key: String,
        image: Option<ColorImage>,
    },
    Histogram {
        req_id: u64,
        histogram: Option<Histogram>,
    },
}

/// Priority latest-wins loader for the 1-up studio editor & Quick Viewer with a GPU Preview LRU
/// and automatic background neighbor prefetching so Left/Right navigation is instant (0ms).
pub struct EditorMediaLoader {
    pub req_id: u64,
    pub main_tex: Option<TextureHandle>,
    pub left_tex: Option<TextureHandle>,
    pub right_tex: Option<TextureHandle>,
    pub histogram: Option<Histogram>,
    pub error: Option<String>,
    pub loading: bool,

    preview_cache: HashMap<String, TextureHandle>,
    preview_lru: VecDeque<String>,
    prefetch_inflight: HashSet<String>,

    tx: mpsc::Sender<EditorLoadMsg>,
    rx: mpsc::Receiver<EditorLoadMsg>,
}

impl EditorMediaLoader {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            req_id: 0,
            main_tex: None,
            left_tex: None,
            right_tex: None,
            histogram: None,
            error: None,
            loading: false,
            preview_cache: HashMap::new(),
            preview_lru: VecDeque::new(),
            prefetch_inflight: HashSet::new(),
            tx,
            rx,
        }
    }

    pub fn cancel_and_clear(&mut self) {
        self.req_id = self.req_id.wrapping_add(1);
        self.main_tex = None;
        self.left_tex = None;
        self.right_tex = None;
        self.histogram = None;
        self.error = None;
        self.loading = false;
    }

    pub fn clear_all_cache(&mut self) {
        self.cancel_and_clear();
        self.preview_cache.clear();
        self.preview_lru.clear();
        self.prefetch_inflight.clear();
    }

    pub fn invalidate_photo(&mut self, photo_id: &str) {
        let prefix = format!("{photo_id}:");
        self.preview_cache.retain(|k, _| !k.starts_with(&prefix));
        self.preview_lru.retain(|k| !k.starts_with(&prefix));
        self.prefetch_inflight.retain(|k| !k.starts_with(&prefix));
    }

    pub fn insert_cached_preview(&mut self, key: String, tex: TextureHandle) {
        self.preview_cache.insert(key.clone(), tex);
        self.preview_lru.retain(|k| k != &key);
        self.preview_lru.push_front(key);
        while self.preview_lru.len() > MAX_GPU_PREVIEWS {
            if let Some(old) = self.preview_lru.pop_back() {
                self.preview_cache.remove(&old);
            }
        }
    }

    pub fn request_single(
        &mut self,
        photo: PhotoSummary,
        original: bool,
        fallback_thumb: Option<TextureHandle>,
        want_histogram: bool,
        backend: &DesktopBackend,
        ctx: &egui::Context,
    ) {
        self.req_id = self.req_id.wrapping_add(1);
        let rid = self.req_id;
        let key = preview_cache_key(&photo, original);

        self.left_tex = None;
        self.right_tex = None;
        self.error = None;

        if want_histogram {
            self.spawn_histogram(rid, photo.clone(), backend, ctx);
        }

        // 0ms instant hit from GPU Preview LRU (prefetched neighbor or recently visited photo!)
        if let Some(tex) = self.preview_cache.get(&key).cloned() {
            self.main_tex = Some(tex);
            self.loading = false;
            self.preview_lru.retain(|k| k != &key);
            self.preview_lru.push_front(key);
            return;
        }

        // Show cached thumbnail immediately if available (no jarring blank "Loading…" flash!)
        if let Some(thumb) = fallback_thumb {
            self.main_tex = Some(thumb);
        } else {
            self.main_tex = None;
        }
        self.loading = true;
        self.spawn_image(rid, PreviewSlot::Main, key, photo, original, backend, ctx);
    }

    /// Background-prefetch neighbor photos (next, prev, next+1) into the GPU Preview LRU so
    /// Left/Right navigation is instant with zero "Loading…" screen.
    pub fn prefetch_neighbors(
        &mut self,
        neighbors: &[PhotoSummary],
        backend: &DesktopBackend,
        ctx: &egui::Context,
    ) {
        for p in neighbors {
            if p.kind == MediaKind::Video {
                continue;
            }
            let key = preview_cache_key(p, false);
            if self.preview_cache.contains_key(&key) || self.prefetch_inflight.contains(&key) {
                continue;
            }
            self.prefetch_inflight.insert(key.clone());
            let photo = p.clone();
            let tx = self.tx.clone();
            let backend = backend.clone();
            let ctx = ctx.clone();
            rayon::spawn(move || {
                let image = backend
                    .load_preview_rgba(&photo, false, PREVIEW_PX)
                    .ok()
                    .map(rgba_to_color_image);
                let _ = tx.send(EditorLoadMsg::Prefetch {
                    cache_key: key,
                    image,
                });
                ctx.request_repaint();
            });
        }
    }

    pub fn request_compare(
        &mut self,
        left_photo: PhotoSummary,
        left_orig: bool,
        right_photo: PhotoSummary,
        right_orig: bool,
        backend: &DesktopBackend,
        ctx: &egui::Context,
    ) {
        self.req_id = self.req_id.wrapping_add(1);
        let rid = self.req_id;
        self.main_tex = None;
        self.left_tex = None;
        self.right_tex = None;
        self.error = None;
        self.loading = true;

        let lkey = preview_cache_key(&left_photo, left_orig);
        let rkey = preview_cache_key(&right_photo, right_orig);
        if let Some(t) = self.preview_cache.get(&lkey).cloned() {
            self.left_tex = Some(t);
        } else {
            self.spawn_image(
                rid,
                PreviewSlot::CompareLeft,
                lkey,
                left_photo.clone(),
                left_orig,
                backend,
                ctx,
            );
        }
        if let Some(t) = self.preview_cache.get(&rkey).cloned() {
            self.right_tex = Some(t);
        } else {
            self.spawn_image(
                rid,
                PreviewSlot::CompareRight,
                rkey,
                right_photo,
                right_orig,
                backend,
                ctx,
            );
        }
        self.spawn_histogram(rid, left_photo, backend, ctx);
    }

    fn spawn_image(
        &self,
        rid: u64,
        slot: PreviewSlot,
        cache_key: String,
        photo: PhotoSummary,
        original: bool,
        backend: &DesktopBackend,
        ctx: &egui::Context,
    ) {
        let tx = self.tx.clone();
        let backend = backend.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = backend
                .load_preview_rgba(&photo, original, PREVIEW_PX)
                .map(rgba_to_color_image);
            let _ = tx.send(EditorLoadMsg::Image {
                req_id: rid,
                slot,
                cache_key,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn spawn_histogram(
        &self,
        rid: u64,
        photo: PhotoSummary,
        backend: &DesktopBackend,
        ctx: &egui::Context,
    ) {
        let tx = self.tx.clone();
        let backend = backend.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let histogram = backend.load_histogram(&photo);
            let _ = tx.send(EditorLoadMsg::Histogram {
                req_id: rid,
                histogram,
            });
            ctx.request_repaint();
        });
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                EditorLoadMsg::Image {
                    req_id,
                    slot,
                    cache_key,
                    result,
                } => {
                    if let Ok(img) = result {
                        let tex = ctx.load_texture(&cache_key, img, TextureOptions::LINEAR);
                        self.insert_cached_preview(cache_key, tex.clone());
                        if req_id == self.req_id {
                            self.loading = false;
                            match slot {
                                PreviewSlot::Main => self.main_tex = Some(tex),
                                PreviewSlot::CompareLeft => self.left_tex = Some(tex),
                                PreviewSlot::CompareRight => self.right_tex = Some(tex),
                            }
                        }
                    } else if let Err(e) = result {
                        if req_id == self.req_id {
                            self.loading = false;
                            if slot == PreviewSlot::Main {
                                self.error = Some(e);
                            }
                        }
                    }
                }
                EditorLoadMsg::Prefetch { cache_key, image } => {
                    self.prefetch_inflight.remove(&cache_key);
                    if let Some(img) = image {
                        let tex = ctx.load_texture(&cache_key, img, TextureOptions::LINEAR);
                        self.insert_cached_preview(cache_key, tex);
                    }
                }
                EditorLoadMsg::Histogram { req_id, histogram } => {
                    if req_id != self.req_id {
                        continue;
                    }
                    self.histogram = histogram;
                }
            }
        }
    }
}
