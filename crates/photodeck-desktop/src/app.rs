use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Frame, Key, Layout, Margin, Pos2, Rect, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, Vec2,
};
use photodeck_proto::{
    AddRootParams, BatchEditParams, DuplicateGroup, EditOp, ExifMetadata, ExportResult,
    ExportToFolderParams, FolderInfo, HealthReport, ListPhotosParams, MediaKind, PhotoDetails,
    PhotoIdParams, PhotoSummary, RedEyeSpot, RetouchStroke, SaveBakedParams, ScanProgress,
    SetCaptionParams, SetEditsParams, SetStarParams,
};

use crate::backend::{BackendEvent, DesktopBackend, LocalConfig};
use crate::textures::{preview_cache_key, EditorMediaLoader, ThumbManager};
use crate::video_player::{format_timecode, InlineVideoPlayer};

const BG_DARK: Color32 = Color32::from_rgb(13, 16, 22);
const SURFACE: Color32 = Color32::from_rgb(20, 25, 35);
const ELEVATED: Color32 = Color32::from_rgb(28, 35, 49);
const BORDER: Color32 = Color32::from_rgb(37, 46, 63);
const TEXT: Color32 = Color32::from_rgb(230, 237, 243);
const MUTED: Color32 = Color32::from_rgb(139, 148, 158);
const ACCENT: Color32 = Color32::from_rgb(0, 201, 167);
const STAR: Color32 = Color32::from_rgb(245, 185, 66);
const DANGER: Color32 = Color32::from_rgb(255, 84, 112);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Library,
    Editor,
    QuickView,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompareMode {
    None,
    Original,
    AA,
    AB,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InspectorTab {
    Basic,
    Tone,
    Effects,
    Creative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CanvasTool {
    None,
    Retouch,
    RedEye,
    FocalPoint,
}

struct ExportModalState {
    open: bool,
    target_ids: Vec<String>,
    dest_dir: String,
    format: String,
    max_dim: u32,
    quality: u8,
    watermark: String,
    sequential: bool,
}

struct ConnectModalState {
    open: bool,
    url: String,
    token: String,
}

struct CropState {
    active: bool,
    ratio: f32, // 0.0 = free
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    drag_start: Option<(f32, f32)>,
}

pub struct PhotoDeckApp {
    backend: DesktopBackend,
    local_cfg: LocalConfig,
    event_rx: mpsc::Receiver<BackendEvent>,
    event_tx: mpsc::Sender<BackendEvent>,

    mode: ViewMode,
    sidebar_open: bool,
    status_text: String,
    roots: Vec<String>,
    folders: Vec<FolderInfo>,
    photos: Vec<PhotoSummary>,
    photo_by_id: HashMap<String, PhotoSummary>,

    active_folder_id: Option<String>,
    query: String,
    starred_only: bool,
    edited_only: bool,
    videos_only: bool,
    raw_only: bool,
    duplicates_mode: bool,
    duplicates: Vec<DuplicateGroup>,

    selected_id: Option<String>,
    held_ids: HashSet<String>,
    thumb_size: f32,

    // Editor state
    current_photo: Option<PhotoSummary>,
    current_exif: ExifMetadata,
    current_ops: Vec<EditOp>,
    caption_buf: String,
    inspector_tab: InspectorTab,
    compare_mode: CompareMode,
    compare_partner_id: Option<String>,
    space_holding_orig: bool,
    zoom_1to1: bool,
    crop: CropState,
    canvas_tool: CanvasTool,
    retouch_radius: f32,
    retouch_drag_dst: Option<(f32, f32)>,
    redeye_radius: f32,
    text_draft: String,
    text_x: f32,
    text_y: f32,
    text_size: f32,
    text_color: String,
    undo_stack: Vec<Vec<EditOp>>,
    redo_stack: Vec<Vec<EditOp>>,
    clipboard_ops: Option<Vec<EditOp>>,

    // Media loaders
    thumbs: ThumbManager,
    editor_media: EditorMediaLoader,
    video_player: InlineVideoPlayer,
    os_clipboard: Option<arboard::Clipboard>,
    editor_zoom: f32,
    editor_pan: Vec2,

    // Health & modals & toast
    health: Option<HealthReport>,
    health_dismissed: bool,
    health_expanded: bool,
    export_modal: ExportModalState,
    connect_modal: ConnectModalState,
    toast: Option<(String, Instant)>,
    pending_open_photo: Option<PathBuf>,

    // Frameless tinted Quick Viewer state
    quick_preload_rx: Option<mpsc::Receiver<Result<egui::ColorImage, String>>>,
    quick_filename: String,
    quick_zoom: f32,
    quick_pan: Vec2,
}

impl PhotoDeckApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        local_cfg: LocalConfig,
        remote_url: Option<String>,
        remote_token: String,
        initial_photo: Option<PathBuf>,
        quick_mode: bool,
        quick_preload_rx: Option<mpsc::Receiver<Result<egui::ColorImage, String>>>,
    ) -> Result<Self, String> {
        apply_studio_visuals(&cc.egui_ctx);

        let (event_tx, event_rx) = mpsc::channel();
        let backend = if let Some(url) = remote_url {
            DesktopBackend::new_remote(url, remote_token.clone(), event_tx.clone(), cc.egui_ctx.clone())
        } else {
            let cfg_clone = LocalConfig {
                roots: local_cfg.roots.clone(),
                cache_dir: local_cfg.cache_dir.clone(),
                db_path: local_cfg.db_path.clone(),
                max_ram_bases: local_cfg.max_ram_bases,
                preview_px: local_cfg.preview_px,
                prewarm: local_cfg.prewarm,
            };
            DesktopBackend::new_local(cfg_clone, event_tx.clone(), cc.egui_ctx.clone())?
        };

        let quick_filename = initial_photo
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        let mut app = Self {
            backend,
            local_cfg,
            event_rx,
            event_tx,
            mode: if quick_mode {
                ViewMode::QuickView
            } else {
                ViewMode::Library
            },
            sidebar_open: true,
            status_text: "Ready".into(),
            roots: Vec::new(),
            folders: Vec::new(),
            photos: Vec::new(),
            photo_by_id: HashMap::new(),
            active_folder_id: None,
            query: String::new(),
            starred_only: false,
            edited_only: false,
            videos_only: false,
            raw_only: false,
            duplicates_mode: false,
            duplicates: Vec::new(),
            selected_id: None,
            held_ids: HashSet::new(),
            thumb_size: 190.0,
            current_photo: None,
            current_exif: ExifMetadata::default(),
            current_ops: Vec::new(),
            caption_buf: String::new(),
            inspector_tab: InspectorTab::Basic,
            compare_mode: CompareMode::None,
            compare_partner_id: None,
            space_holding_orig: false,
            zoom_1to1: false,
            crop: CropState {
                active: false,
                ratio: 0.0,
                left: 0.1,
                top: 0.1,
                right: 0.9,
                bottom: 0.9,
                drag_start: None,
            },
            canvas_tool: CanvasTool::None,
            retouch_radius: 0.035,
            retouch_drag_dst: None,
            redeye_radius: 0.028,
            text_draft: String::new(),
            text_x: 0.5,
            text_y: 0.88,
            text_size: 0.055,
            text_color: "#FFFFFF".into(),
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            clipboard_ops: None,
            thumbs: ThumbManager::new(),
            editor_media: EditorMediaLoader::new(),
            video_player: InlineVideoPlayer::new(),
            os_clipboard: None,
            editor_zoom: 1.0,
            editor_pan: Vec2::ZERO,
            health: None,
            health_dismissed: false,
            health_expanded: false,
            export_modal: ExportModalState {
                open: false,
                target_ids: Vec::new(),
                dest_dir: default_export_dir(),
                format: "jpeg".into(),
                max_dim: 0,
                quality: 92,
                watermark: String::new(),
                sequential: false,
            },
            connect_modal: ConnectModalState {
                open: false,
                url: "http://127.0.0.1:4390".into(),
                token: remote_token,
            },
            toast: None,
            pending_open_photo: initial_photo,
            quick_preload_rx,
            quick_filename,
            quick_zoom: 1.0,
            quick_pan: Vec2::ZERO,
        };

        app.refresh_all();
        app.try_open_pending_photo(&cc.egui_ctx);
        Ok(app)
    }

    fn notify(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now() + Duration::from_secs(3)));
    }

    fn refresh_all(&mut self) {
        match self
            .backend
            .rpc_call::<_, ScanProgress>("Library.getStatus", &serde_json::json!({}))
        {
            Ok(st) => {
                self.roots = st.roots;
                self.status_text = format!(
                    "{} items · {} folders ({} ms)",
                    st.photos_found, st.folders_found, st.elapsed_ms
                );
            }
            Err(e) => {
                self.status_text = format!("Disconnected ({e})");
                return;
            }
        }
        if let Ok(folders) = self
            .backend
            .rpc_call::<_, Vec<FolderInfo>>("Library.listFolders", &serde_json::json!({}))
        {
            self.folders = folders;
        }
        if let Ok(health) = self
            .backend
            .rpc_call::<_, HealthReport>("Library.getHealth", &serde_json::json!({}))
        {
            if health.possible_bug {
                self.health_dismissed = false;
            }
            self.health = Some(health);
        }
        if self.duplicates_mode {
            self.load_duplicates();
        } else {
            self.refresh_photos();
        }
    }

    fn refresh_photos(&mut self) {
        let params = ListPhotosParams {
            folder_id: self.active_folder_id.clone(),
            query: if self.query.trim().is_empty() {
                None
            } else {
                Some(self.query.trim().to_string())
            },
            starred_only: self.starred_only,
            edited_only: self.edited_only,
            videos_only: self.videos_only,
            raw_only: self.raw_only,
        };
        if let Ok(photos) = self
            .backend
            .rpc_call::<_, Vec<PhotoSummary>>("Library.listPhotos", &params)
        {
            for p in &photos {
                self.photo_by_id.insert(p.id.clone(), p.clone());
            }
            self.photos = photos;
        }
    }

    fn load_duplicates(&mut self) {
        match self
            .backend
            .rpc_call::<_, Vec<DuplicateGroup>>("Library.findDuplicates", &serde_json::json!({}))
        {
            Ok(groups) => {
                for g in &groups {
                    for p in &g.photos {
                        self.photo_by_id.insert(p.id.clone(), p.clone());
                    }
                }
                self.duplicates = groups;
            }
            Err(e) => self.notify(format!("Duplicate scan failed: {e}")),
        }
    }

    fn add_folder_dialog(&mut self) {
        if let Some(dir) = rfd::FileDialog::new().set_title("Add Photo Folder").pick_folder() {
            let path_str = dir.to_string_lossy().to_string();
            match self.backend.rpc_call::<_, ScanProgress>(
                "Library.addRoot",
                &AddRootParams { path: path_str },
            ) {
                Ok(st) => {
                    self.notify(format!(
                        "Indexed {} items in {} ms",
                        st.photos_found, st.elapsed_ms
                    ));
                    self.refresh_all();
                }
                Err(e) => self.notify(format!("Add folder failed: {e}")),
            }
        }
    }

    fn switch_to_local(&mut self, ctx: &egui::Context) {
        self.backend.shutdown();
        self.thumbs.clear();
        self.editor_media.clear_all_cache();
        self.video_player.clear();
        let cfg_clone = LocalConfig {
            roots: self.local_cfg.roots.clone(),
            cache_dir: self.local_cfg.cache_dir.clone(),
            db_path: self.local_cfg.db_path.clone(),
            max_ram_bases: self.local_cfg.max_ram_bases,
            preview_px: self.local_cfg.preview_px,
            prewarm: self.local_cfg.prewarm,
        };
        match DesktopBackend::new_local(cfg_clone, self.event_tx.clone(), ctx.clone()) {
            Ok(b) => {
                self.backend = b;
                self.mode = ViewMode::Library;
                self.active_folder_id = None;
                self.refresh_all();
                self.notify("Switched to Local Native engine");
            }
            Err(e) => self.notify(format!("Failed to start local engine: {e}")),
        }
    }

    fn switch_to_remote(&mut self, url: String, token: String, ctx: &egui::Context) {
        let trimmed = url.trim().to_string();
        if trimmed.is_empty() {
            self.notify("Enter a server URL");
            return;
        }
        self.backend.shutdown();
        self.thumbs.clear();
        self.editor_media.clear_all_cache();
        self.video_player.clear();
        self.backend =
            DesktopBackend::new_remote(trimmed.clone(), token, self.event_tx.clone(), ctx.clone());
        self.mode = ViewMode::Library;
        self.active_folder_id = None;
        self.refresh_all();
        self.notify(format!("Connected to {trimmed}"));
    }

    fn copy_photo_to_clipboard(&mut self, photo: &PhotoSummary) {
        if photo.kind == MediaKind::Video {
            if let Some(src) = self.backend.media_source(photo) {
                if self.os_clipboard.is_none() {
                    self.os_clipboard = arboard::Clipboard::new().ok();
                }
                if let Some(cb) = &mut self.os_clipboard {
                    if cb.set_text(src).is_ok() {
                        self.notify("Copied video path to clipboard");
                        return;
                    }
                }
            }
            self.notify("Could not access system clipboard");
            return;
        }
        match self.backend.load_preview_rgba(photo, false, 4096) {
            Ok(rgba) => {
                let (w, h) = (rgba.width() as usize, rgba.height() as usize);
                if self.os_clipboard.is_none() {
                    self.os_clipboard = arboard::Clipboard::new().ok();
                }
                if let Some(cb) = &mut self.os_clipboard {
                    let img_data = arboard::ImageData {
                        width: w,
                        height: h,
                        bytes: std::borrow::Cow::Owned(rgba.into_raw()),
                    };
                    match cb.set_image(img_data) {
                        Ok(()) => self.notify(format!("Copied image to clipboard ({w}×{h})")),
                        Err(e) => self.notify(format!("Clipboard copy failed: {e}")),
                    }
                } else {
                    self.notify("System clipboard unavailable");
                }
            }
            Err(e) => self.notify(format!("Copy failed: {e}")),
        }
    }

    fn prefetch_around(&mut self, photo_id: &str, ctx: &egui::Context) {
        if self.photos.len() <= 1 {
            return;
        }
        let Some(idx) = self.photos.iter().position(|x| x.id == photo_id) else {
            return;
        };
        let len = self.photos.len();
        let mut neighbors = Vec::with_capacity(3);
        let next1 = (idx + 1) % len;
        let prev1 = (idx + len - 1) % len;
        if next1 != idx {
            neighbors.push(self.photos[next1].clone());
        }
        if prev1 != idx && prev1 != next1 {
            neighbors.push(self.photos[prev1].clone());
        }
        if len > 3 {
            let next2 = (idx + 2) % len;
            if next2 != idx && next2 != prev1 {
                neighbors.push(self.photos[next2].clone());
            }
        }
        self.editor_media
            .prefetch_neighbors(&neighbors, &self.backend, ctx);
    }

    fn open_editor(
        &mut self,
        photo_id: &str,
        compare: CompareMode,
        partner_id: Option<String>,
        ctx: &egui::Context,
    ) {
        self.mode = ViewMode::Editor;
        self.selected_id = Some(photo_id.to_string());
        self.compare_mode = compare;
        self.compare_partner_id = partner_id;
        self.crop.active = false;
        self.canvas_tool = CanvasTool::None;
        self.retouch_drag_dst = None;
        self.zoom_1to1 = false;
        self.editor_zoom = 1.0;
        self.editor_pan = Vec2::ZERO;
        self.undo_stack.clear();
        self.redo_stack.clear();

        match self.backend.rpc_call::<_, PhotoDetails>(
            "Metadata.getDetails",
            &PhotoIdParams {
                photo_id: photo_id.to_string(),
            },
        ) {
            Ok(details) => {
                self.caption_buf = details.summary.caption.clone();
                self.photo_by_id
                    .insert(details.summary.id.clone(), details.summary.clone());
                let summary_id = details.summary.id.clone();
                self.current_photo = Some(details.summary);
                self.current_exif = details.exif;
                self.current_ops = details.edits.ops;
                if let Some(EditOp::TextOverlay { text, x, y, size, color }) = self
                    .current_ops
                    .iter()
                    .find(|o| matches!(o, EditOp::TextOverlay { .. }))
                    .cloned()
                {
                    self.text_draft = text;
                    self.text_x = x;
                    self.text_y = y;
                    self.text_size = size;
                    self.text_color = color;
                } else {
                    self.text_draft.clear();
                }
                self.refresh_editor_media(ctx);
                self.prefetch_around(&summary_id, ctx);
            }
            Err(e) => {
                self.notify(format!("Cannot open photo: {e}"));
                self.mode = ViewMode::Library;
            }
        }
    }

    fn close_editor(&mut self) {
        self.editor_media.cancel_and_clear();
        self.video_player.clear();
        self.mode = ViewMode::Library;
        self.crop.active = false;
        self.canvas_tool = CanvasTool::None;
        self.retouch_drag_dst = None;
        self.space_holding_orig = false;
        self.editor_zoom = 1.0;
        self.editor_pan = Vec2::ZERO;
    }

    fn refresh_editor_media(&mut self, ctx: &egui::Context) {
        let Some(p) = self.current_photo.clone() else {
            return;
        };
        if p.kind == MediaKind::Video {
            self.editor_media.cancel_and_clear();
            if let Some(src) = self.backend.media_source(&p) {
                self.video_player.open(&p.id, src, ctx);
            }
            return;
        }
        self.video_player.clear();

        let show_orig = self.space_holding_orig || self.compare_mode == CompareMode::Original;
        let want_hist = self.mode == ViewMode::Editor;
        match self.compare_mode {
            CompareMode::AA if !self.space_holding_orig => {
                self.editor_media
                    .request_compare(p.clone(), true, p, false, &self.backend, ctx);
            }
            CompareMode::AB if !self.space_holding_orig => {
                let partner = self.pick_compare_partner(&p).unwrap_or_else(|| p.clone());
                self.editor_media
                    .request_compare(p, false, partner, false, &self.backend, ctx);
            }
            _ => {
                let fallback = self.thumbs.get(&p).cloned();
                self.editor_media.request_single(
                    p,
                    show_orig,
                    fallback,
                    want_hist,
                    &self.backend,
                    ctx,
                );
            }
        }
    }

    fn pick_compare_partner(&self, current: &PhotoSummary) -> Option<PhotoSummary> {
        if let Some(pid) = &self.compare_partner_id {
            if pid != &current.id {
                if let Some(p) = self.photo_by_id.get(pid) {
                    return Some(p.clone());
                }
            }
        }
        for hid in &self.held_ids {
            if hid != &current.id {
                if let Some(p) = self.photo_by_id.get(hid) {
                    return Some(p.clone());
                }
            }
        }
        if let Some(idx) = self.photos.iter().position(|x| x.id == current.id) {
            if self.photos.len() > 1 {
                return Some(self.photos[(idx + 1) % self.photos.len()].clone());
            }
        }
        None
    }

    fn enter_studio_from_quick(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Title("PhotoDeck".into()));
        self.quick_zoom = 1.0;
        self.quick_pan = Vec2::ZERO;
        if let Some(cur) = self.current_photo.clone() {
            self.mode = ViewMode::Editor;
            self.open_editor(&cur.id, CompareMode::None, None, ctx);
        } else {
            self.mode = ViewMode::Library;
            self.refresh_all();
        }
    }

    fn open_quick_photo(&mut self, photo_id: &str, ctx: &egui::Context) {
        self.selected_id = Some(photo_id.to_string());
        self.quick_zoom = 1.0;
        self.quick_pan = Vec2::ZERO;
        self.space_holding_orig = false;
        self.compare_mode = CompareMode::None;

        if let Ok(details) = self.backend.rpc_call::<_, PhotoDetails>(
            "Metadata.getDetails",
            &PhotoIdParams {
                photo_id: photo_id.to_string(),
            },
        ) {
            self.quick_filename = details.summary.filename.clone();
            self.caption_buf = details.summary.caption.clone();
            self.photo_by_id
                .insert(details.summary.id.clone(), details.summary.clone());
            let pid = details.summary.id.clone();
            self.current_photo = Some(details.summary);
            self.current_exif = details.exif;
            self.current_ops = details.edits.ops;
            self.refresh_editor_media(ctx);
            self.prefetch_around(&pid, ctx);
        }
    }

    fn poll_quick_preload(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.quick_preload_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(img)) => {
                if self.editor_media.main_tex.is_none() {
                    let tex = ctx.load_texture(
                        "quick-instant-0",
                        img,
                        egui::TextureOptions::LINEAR,
                    );
                    if let Some(p) = &self.current_photo {
                        self.editor_media
                            .insert_cached_preview(preview_cache_key(p, false), tex.clone());
                    }
                    self.editor_media.main_tex = Some(tex);
                    self.editor_media.loading = false;
                    self.editor_media.error = None;
                }
                self.quick_preload_rx = None;
            }
            Ok(Err(e)) => {
                if e == "__VIDEO__" {
                    // Video file opened directly in QuickView: start inline player as soon as path is known
                    if let Some(path) = self.pending_open_photo.clone() {
                        self.video_player.open(
                            "quick-initial-video",
                            path.to_string_lossy().to_string(),
                            ctx,
                        );
                    }
                } else if self.editor_media.main_tex.is_none() {
                    self.editor_media.error = Some(e);
                    self.editor_media.loading = false;
                }
                self.quick_preload_rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint();
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.quick_preload_rx = None;
            }
        }
    }

    fn navigate(&mut self, delta: isize, ctx: &egui::Context) {
        let Some(cur) = &self.current_photo else {
            return;
        };
        if self.photos.is_empty() {
            return;
        }
        if let Some(idx) = self.photos.iter().position(|x| x.id == cur.id) {
            let len = self.photos.len() as isize;
            let next_idx = ((idx as isize + delta).rem_euclid(len)) as usize;
            let next_id = self.photos[next_idx].id.clone();
            if self.mode == ViewMode::QuickView {
                self.open_quick_photo(&next_id, ctx);
            } else {
                let cmp = if self.compare_mode == CompareMode::AB {
                    CompareMode::AB
                } else {
                    CompareMode::None
                };
                self.open_editor(&next_id, cmp, self.compare_partner_id.clone(), ctx);
            }
        }
    }

    fn commit_ops(&mut self, next_ops: Vec<EditOp>, push_undo: bool, ctx: &egui::Context) {
        let Some(cur) = self.current_photo.clone() else {
            return;
        };
        if push_undo {
            self.undo_stack.push(self.current_ops.clone());
            self.redo_stack.clear();
        }
        self.current_ops = next_ops.clone();
        match self.backend.rpc_call::<_, PhotoSummary>(
            "Edit.setStack",
            &SetEditsParams {
                photo_id: cur.id.clone(),
                ops: next_ops,
            },
        ) {
            Ok(updated) => {
                self.on_photo_updated(updated, false, ctx);
                self.refresh_editor_media(ctx);
            }
            Err(e) => self.notify(format!("Edit failed: {e}")),
        }
    }

    fn on_photo_updated(&mut self, summary: PhotoSummary, refresh_media: bool, ctx: &egui::Context) {
        self.thumbs.invalidate_photo(&summary.id);
        self.editor_media.invalidate_photo(&summary.id);
        self.photo_by_id
            .insert(summary.id.clone(), summary.clone());
        if let Some(slot) = self.photos.iter_mut().find(|p| p.id == summary.id) {
            *slot = summary.clone();
        }
        if let Some(cur) = &self.current_photo {
            if cur.id == summary.id {
                let changed = cur.edit_hash != summary.edit_hash || cur.mtime != summary.mtime;
                self.current_photo = Some(summary);
                if refresh_media && changed {
                    self.refresh_editor_media(ctx);
                }
            }
        }
    }

    fn toggle_star(&mut self, ctx: &egui::Context) {
        let Some(cur) = self.current_photo.clone() else {
            return;
        };
        if let Ok(updated) = self.backend.rpc_call::<_, PhotoSummary>(
            "Metadata.setStar",
            &SetStarParams {
                photo_id: cur.id,
                starred: !cur.starred,
            },
        ) {
            self.on_photo_updated(updated, false, ctx);
        }
    }

    fn rotate(&mut self, delta: u8, ctx: &egui::Context) {
        let mut next = self.current_ops.clone();
        if let Some(pos) = next.iter().position(|o| matches!(o, EditOp::Rotate { .. })) {
            let cur_turns = match next[pos] {
                EditOp::Rotate { turns } => turns,
                _ => 0,
            };
            let new_turns = (cur_turns + delta) % 4;
            if new_turns == 0 {
                next.remove(pos);
            } else {
                next[pos] = EditOp::Rotate { turns: new_turns };
            }
        } else {
            next.insert(0, EditOp::Rotate { turns: delta % 4 });
        }
        self.commit_ops(next, true, ctx);
    }

    fn toggle_simple_op(&mut self, target: EditOp, ctx: &egui::Context) {
        let mut next = self.current_ops.clone();
        let disc = std::mem::discriminant(&target);
        if let Some(pos) = next
            .iter()
            .position(|o| std::mem::discriminant(o) == disc)
        {
            next.remove(pos);
        } else {
            next.push(target);
        }
        self.commit_ops(next, true, ctx);
    }

    fn upsert_op(&mut self, op: EditOp, is_zero: bool, ctx: &egui::Context) {
        let mut next = self.current_ops.clone();
        let disc = std::mem::discriminant(&op);
        let pos = next
            .iter()
            .position(|o| std::mem::discriminant(o) == disc);
        if is_zero {
            if let Some(i) = pos {
                next.remove(i);
            }
        } else if let Some(i) = pos {
            next[i] = op;
        } else {
            next.push(op);
        }
        self.commit_ops(next, true, ctx);
    }

    fn poll_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.event_rx.try_recv() {
            match ev {
                BackendEvent::LibraryChanged => {
                    self.refresh_all();
                    self.try_open_pending_photo(ctx);
                }
                BackendEvent::PhotoUpdated(summary) => self.on_photo_updated(summary, true, ctx),
                BackendEvent::Health(report) => {
                    if report.possible_bug {
                        self.health_dismissed = false;
                    }
                    self.health = Some(report);
                }
                BackendEvent::Connection(ok) => {
                    if ok {
                        self.refresh_all();
                        self.try_open_pending_photo(ctx);
                    } else {
                        self.status_text = "Reconnecting…".into();
                    }
                }
            }
        }
    }

    fn try_open_pending_photo(&mut self, ctx: &egui::Context) {
        let Some(target) = self.pending_open_photo.clone() else {
            return;
        };
        let target_str = target.to_string_lossy();
        let target_id = photodeck_headless::library::Library::stable_id(&target);
        if let Some(found) = self
            .photos
            .iter()
            .find(|p| p.id == target_id || p.path == target_str.as_ref())
            .cloned()
        {
            self.pending_open_photo = None;
            self.active_folder_id = Some(found.folder_id.clone());
            self.refresh_photos();
            if self.mode == ViewMode::QuickView {
                // Hydrate metadata/details without wiping the already-painted instant Frame-1 texture!
                self.selected_id = Some(found.id.clone());
                self.quick_filename = found.filename.clone();
                if let Ok(details) = self.backend.rpc_call::<_, PhotoDetails>(
                    "Metadata.getDetails",
                    &PhotoIdParams {
                        photo_id: found.id.clone(),
                    },
                ) {
                    self.caption_buf = details.summary.caption.clone();
                    let pid = details.summary.id.clone();
                    let is_vid = details.summary.kind == MediaKind::Video;
                    self.current_photo = Some(details.summary.clone());
                    self.current_exif = details.exif;
                    self.current_ops = details.edits.ops;
                    if is_vid {
                        if let Some(src) = self.backend.media_source(&details.summary) {
                            self.video_player.open(&pid, src, ctx);
                        }
                    } else if let Some(tex) = self.editor_media.main_tex.clone() {
                        // Store the already-loaded instant texture into LRU so going back is 0ms!
                        self.editor_media
                            .insert_cached_preview(preview_cache_key(&details.summary, false), tex);
                    } else if self.quick_preload_rx.is_none() {
                        self.editor_media.request_single(
                            details.summary,
                            false,
                            None,
                            false,
                            &self.backend,
                            ctx,
                        );
                    }
                    // Immediately warm neighbors (next & prev) so Left/Right is instant!
                    self.prefetch_around(&pid, ctx);
                }
            } else {
                self.open_editor(&found.id, CompareMode::None, None, ctx);
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let (esc, left, right, s_key, enter, ctrl_z, ctrl_shift_z, ctrl_c, ctrl_v, ctrl_h, ctrl_o, space_down) =
            ctx.input(|i| {
                (
                    i.key_pressed(Key::Escape),
                    i.key_pressed(Key::ArrowLeft),
                    i.key_pressed(Key::ArrowRight),
                    i.key_pressed(Key::S) && !i.modifiers.ctrl && !i.modifiers.command,
                    i.key_pressed(Key::Enter),
                    i.key_pressed(Key::Z) && (i.modifiers.ctrl || i.modifiers.command) && !i.modifiers.shift,
                    (i.key_pressed(Key::Z) && (i.modifiers.ctrl || i.modifiers.command) && i.modifiers.shift)
                        || (i.key_pressed(Key::Y) && (i.modifiers.ctrl || i.modifiers.command)),
                    i.key_pressed(Key::C) && (i.modifiers.ctrl || i.modifiers.command),
                    i.key_pressed(Key::V) && (i.modifiers.ctrl || i.modifiers.command),
                    i.key_pressed(Key::H) && (i.modifiers.ctrl || i.modifiers.command),
                    i.key_pressed(Key::O) && (i.modifiers.ctrl || i.modifiers.command),
                    i.key_down(Key::Space),
                )
            });

        if ctrl_o {
            self.add_folder_dialog();
        }

        match self.mode {
            ViewMode::QuickView => {
                let (e_key, plus_key, minus_key, zero_key, space_pressed) = ctx.input(|i| {
                    (
                        i.key_pressed(Key::E) && !i.modifiers.ctrl && !i.modifiers.command,
                        i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals),
                        i.key_pressed(Key::Minus),
                        i.key_pressed(Key::Num0),
                        i.key_pressed(Key::Space),
                    )
                });
                let is_video = self
                    .current_photo
                    .as_ref()
                    .is_some_and(|p| p.kind == MediaKind::Video)
                    || self.video_player.meta.is_some();
                if esc {
                    self.video_player.clear();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                if e_key || enter {
                    self.enter_studio_from_quick(ctx);
                    return;
                }
                if left {
                    self.navigate(-1, ctx);
                } else if right {
                    self.navigate(1, ctx);
                }
                if s_key {
                    self.toggle_star(ctx);
                }
                if ctrl_c {
                    if let Some(cur) = self.current_photo.clone() {
                        self.copy_photo_to_clipboard(&cur);
                    }
                }
                if plus_key {
                    self.quick_zoom = (self.quick_zoom * 1.25).max(0.05);
                } else if minus_key {
                    self.quick_zoom = (self.quick_zoom / 1.25).max(0.05);
                    if self.quick_zoom <= 1.0 {
                        self.quick_pan = Vec2::ZERO;
                    }
                } else if zero_key {
                    self.quick_zoom = 1.0;
                    self.quick_pan = Vec2::ZERO;
                }
                if is_video {
                    if space_pressed {
                        self.video_player.toggle_play(ctx);
                    }
                } else if space_down != self.space_holding_orig {
                    self.space_holding_orig = space_down;
                    self.refresh_editor_media(ctx);
                }
            }
            ViewMode::Library => {
                if ctrl_c {
                    if let Some(id) = self.selected_id.clone() {
                        if let Some(p) = self.photo_by_id.get(&id).cloned() {
                            self.copy_photo_to_clipboard(&p);
                        }
                    }
                }
                if enter {
                    if let Some(id) = self.selected_id.clone() {
                        self.open_editor(&id, CompareMode::None, None, ctx);
                    }
                }
                if ctrl_h {
                    if let Some(id) = self.selected_id.clone() {
                        if !self.held_ids.remove(&id) {
                            self.held_ids.insert(id);
                        }
                    }
                }
            }
            ViewMode::Editor => {
                if esc {
                    if self.crop.active {
                        self.crop.active = false;
                    } else {
                        self.close_editor();
                        return;
                    }
                }
                if left {
                    self.navigate(-1, ctx);
                } else if right {
                    self.navigate(1, ctx);
                }
                if s_key {
                    self.toggle_star(ctx);
                }
                if ctrl_h {
                    if let Some(cur) = &self.current_photo {
                        let id = cur.id.clone();
                        if !self.held_ids.remove(&id) {
                            self.held_ids.insert(id);
                        }
                    }
                }
                if ctrl_z {
                    if let Some(prev) = self.undo_stack.pop() {
                        self.redo_stack.push(self.current_ops.clone());
                        self.commit_ops(prev, false, ctx);
                    }
                }
                if ctrl_shift_z {
                    if let Some(next) = self.redo_stack.pop() {
                        self.undo_stack.push(self.current_ops.clone());
                        self.commit_ops(next, false, ctx);
                    }
                }
                if ctrl_c {
                    if let Some(cur) = self.current_photo.clone() {
                        self.copy_photo_to_clipboard(&cur);
                    }
                }
                if ctrl_v {
                    if let Some(clip) = self.clipboard_ops.clone() {
                        let mut merged = self.current_ops.clone();
                        merged.extend(clip);
                        self.commit_ops(merged, true, ctx);
                        self.notify("Pasted effects");
                    }
                }
                let is_video = self
                    .current_photo
                    .as_ref()
                    .is_some_and(|p| p.kind == MediaKind::Video);
                if is_video {
                    if ctx.input(|i| i.key_pressed(Key::Space)) {
                        self.video_player.toggle_play(ctx);
                    }
                } else if space_down != self.space_holding_orig {
                    self.space_holding_orig = space_down;
                    self.refresh_editor_media(ctx);
                }
            }
        }
    }

    fn draw_topbar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("topbar")
            .frame(
                Frame::new()
                    .fill(SURFACE)
                    .inner_margin(Margin::symmetric(12, 8))
                    .stroke(Stroke::new(1.0_f32, BORDER)),
            )
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);

                    if self.mode == ViewMode::Editor {
                        if accent_button(ui, "← Library").clicked() {
                            self.close_editor();
                        }
                    } else if ui.button("☰").on_hover_text("Toggle folders").clicked() {
                        self.sidebar_open = !self.sidebar_open;
                    }

                    ui.label(
                        RichText::new("PhotoDeck")
                            .strong()
                            .size(15.0)
                            .color(Color32::WHITE),
                    );

                    let mode_lbl = format!("● {}", self.backend.mode_label());
                    let pill = egui::Button::new(RichText::new(mode_lbl).size(11.5).color(ACCENT))
                        .fill(Color32::from_rgba_unmultiplied(0, 201, 167, 28))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(0, 201, 167, 90)))
                        .corner_radius(CornerRadius::same(12));
                    if ui
                        .add(pill)
                        .on_hover_text("Switch Local Native / Remote Server")
                        .clicked()
                    {
                        self.connect_modal.open = true;
                    }

                    ui.label(RichText::new(&self.status_text).size(11.5).color(MUTED));

                    if self.mode == ViewMode::Library {
                        ui.separator();
                        let search = ui.add(
                            egui::TextEdit::singleline(&mut self.query)
                                .hint_text("Search filename / caption…")
                                .desired_width(170.0),
                        );
                        if search.changed() {
                            self.refresh_photos();
                        }

                        if toggle_chip(ui, "★", self.starred_only, "Starred only").clicked() {
                            self.starred_only = !self.starred_only;
                            self.refresh_photos();
                        }
                        if toggle_chip(ui, "✎", self.edited_only, "Edited only").clicked() {
                            self.edited_only = !self.edited_only;
                            self.refresh_photos();
                        }
                        if toggle_chip(ui, "Video", self.videos_only, "Videos only").clicked() {
                            self.videos_only = !self.videos_only;
                            self.refresh_photos();
                        }
                        if toggle_chip(ui, "RAW", self.raw_only, "RAW only").clicked() {
                            self.raw_only = !self.raw_only;
                            self.refresh_photos();
                        }
                        if toggle_chip(ui, "Dupes", self.duplicates_mode, "Exact BLAKE3 duplicates")
                            .clicked()
                        {
                            self.duplicates_mode = !self.duplicates_mode;
                            if self.duplicates_mode {
                                self.load_duplicates();
                            } else {
                                self.refresh_photos();
                            }
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if accent_button(ui, "+ Folder").clicked() {
                                self.add_folder_dialog();
                            }
                            if ui.button("↻").on_hover_text("Rescan folders").clicked() {
                                let _ = self.backend.rpc_call::<_, ScanProgress>(
                                    "Library.scan",
                                    &serde_json::json!({}),
                                );
                                self.refresh_all();
                            }
                            ui.add(
                                egui::Slider::new(&mut self.thumb_size, 110.0..=320.0)
                                    .show_value(false),
                            )
                            .on_hover_text("Thumbnail size");
                        });
                    }
                });
            });
    }

    fn draw_health_banner(&mut self, ctx: &egui::Context) {
        let Some(h) = self.health.clone() else {
            return;
        };
        if !h.possible_bug || self.health_dismissed {
            return;
        }
        egui::TopBottomPanel::top("health_banner")
            .frame(
                Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(255, 84, 112, 34))
                    .inner_margin(Margin::symmetric(12, 6))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 84, 112, 110))),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "⚠ Possible decoder/storage issue: {}",
                            h.summary.as_deref().unwrap_or("many files failed to decode")
                        ))
                        .color(Color32::WHITE)
                        .size(12.0),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("✕").clicked() {
                            self.health_dismissed = true;
                        }
                        let btn = if self.health_expanded {
                            "Hide details"
                        } else {
                            "Details"
                        };
                        if ui.small_button(btn).clicked() {
                            self.health_expanded = !self.health_expanded;
                        }
                    });
                });
                if self.health_expanded && !h.samples.is_empty() {
                    ScrollArea::vertical().max_height(100.0).show(ui, |ui| {
                        for s in &h.samples {
                            ui.label(
                                RichText::new(format!("{}: {}", s.filename, s.error))
                                    .monospace()
                                    .size(11.0)
                                    .color(MUTED),
                            );
                        }
                    });
                }
            });
    }

    fn draw_library(&mut self, ctx: &egui::Context) {
        if self.sidebar_open {
            egui::SidePanel::left("folders_sidebar")
                .default_width(230.0)
                .resizable(true)
                .frame(
                    Frame::new()
                        .fill(SURFACE)
                        .inner_margin(Margin::same(10))
                        .stroke(Stroke::new(1.0_f32, BORDER)),
                )
                .show(ctx, |ui| {
                    ui.label(RichText::new("LIBRARY").size(10.5).strong().color(MUTED));
                    ui.add_space(4.0);
                    let total_all: usize = self.folders.iter().map(|f| f.photo_count).sum();
                    let all_active = !self.duplicates_mode && self.active_folder_id.is_none();
                    if folder_row(ui, "All Media", total_all, all_active).clicked() {
                        self.duplicates_mode = false;
                        self.active_folder_id = None;
                        self.refresh_photos();
                    }

                    ui.add_space(10.0);
                    ui.label(RichText::new("FOLDERS").size(10.5).strong().color(MUTED));
                    ui.add_space(4.0);

                    let folders_snapshot = self.folders.clone();
                    let mut clicked_folder: Option<String> = None;
                    ScrollArea::vertical().id_salt("sidebar_folders").show(ui, |ui| {
                        for f in &folders_snapshot {
                            let active = !self.duplicates_mode
                                && self.active_folder_id.as_deref() == Some(f.id.as_str());
                            if folder_row(ui, &f.name, f.photo_count, active)
                                .on_hover_text(&f.path)
                                .clicked()
                            {
                                clicked_folder = Some(f.id.clone());
                            }
                        }
                    });
                    if let Some(fid) = clicked_folder {
                        self.duplicates_mode = false;
                        self.active_folder_id = Some(fid);
                        self.refresh_photos();
                    }

                    ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                        let footer = if self.roots.is_empty() {
                            "No watched folders yet".to_string()
                        } else {
                            self.roots.join(", ")
                        };
                        ui.label(RichText::new(footer).size(10.5).color(MUTED));
                        ui.separator();
                    });
                });
        }

        // Photo Tray bottom dock if items are held
        if !self.held_ids.is_empty() {
            self.draw_photo_tray(ctx);
        }

        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG_DARK).inner_margin(Margin::same(12)))
            .show(ctx, |ui| {
                if self.duplicates_mode {
                    self.draw_duplicates(ui, ctx);
                    return;
                }
                if self.photos.is_empty() {
                    ui.centered_and_justified(|ui| {
                        Frame::new()
                            .fill(SURFACE)
                            .stroke(Stroke::new(1.0_f32, BORDER))
                            .corner_radius(CornerRadius::same(16))
                            .inner_margin(Margin::same(28))
                            .show(ui, |ui| {
                                ui.set_max_width(440.0);
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        RichText::new("Fast, native photo studio")
                                            .size(20.0)
                                            .strong()
                                            .color(Color32::WHITE),
                                    );
                                    ui.add_space(6.0);
                                    ui.label(
                                        RichText::new(
                                            "Add a local photo folder for instant native disk scanning, or connect to a remote PhotoDeck headless server.",
                                        )
                                        .color(MUTED),
                                    );
                                    ui.add_space(16.0);
                                    ui.horizontal(|ui| {
                                        if accent_button(ui, "+ Add Photo Folder").clicked() {
                                            self.add_folder_dialog();
                                        }
                                        if ui.button("Connect Remote Server").clicked() {
                                            self.connect_modal.open = true;
                                        }
                                    });
                                });
                            });
                    });
                    return;
                }

                // True Virtualized GPU Photo Grid
                let gap = 10.0;
                let avail_w = ui.available_width().max(200.0);
                let cols = ((avail_w + gap) / (self.thumb_size + gap)).floor().max(1.0) as usize;
                let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
                let card_h = (card_w * 0.78).round();
                let total_rows = self.photos.len().div_ceil(cols);

                let mut open_id: Option<String> = None;
                let mut toggle_hold_id: Option<String> = None;
                let mut visible_indices: Vec<usize> = Vec::new();

                ScrollArea::vertical()
                    .id_salt("photo_grid")
                    .auto_shrink([false, false])
                    .show_rows(ui, card_h + gap, total_rows, |ui, row_range| {
                        let start_idx = row_range.start * cols;
                        let end_idx = (row_range.end * cols).min(self.photos.len());
                        visible_indices.extend(start_idx..end_idx);

                        for row in row_range {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = gap;
                                for col in 0..cols {
                                    let idx = row * cols + col;
                                    if idx >= self.photos.len() {
                                        break;
                                    }
                                    let p = &self.photos[idx];
                                    let selected = self.selected_id.as_deref() == Some(&p.id);
                                    let held = self.held_ids.contains(&p.id);
                                    let (rect, resp) = ui.allocate_exact_size(
                                        Vec2::new(card_w, card_h),
                                        Sense::click(),
                                    );

                                    let painter = ui.painter_at(rect);
                                    painter.rect_filled(rect, CornerRadius::same(8), SURFACE);

                                    if let Some(tex) = self.thumbs.get(p) {
                                        draw_cover_image(&painter, rect, tex, 8.0);
                                    } else if self.thumbs.is_failed(p) {
                                        painter.text(
                                            rect.center(),
                                            Align2::CENTER_CENTER,
                                            "Cannot read",
                                            egui::FontId::proportional(12.0),
                                            MUTED,
                                        );
                                    } else {
                                        painter.text(
                                            rect.center(),
                                            Align2::CENTER_CENTER,
                                            "…",
                                            egui::FontId::proportional(14.0),
                                            MUTED,
                                        );
                                    }

                                    // Outline for selection / held state
                                    if selected {
                                        painter.rect_stroke(
                                            rect,
                                            CornerRadius::same(8),
                                            Stroke::new(2.5_f32, ACCENT),
                                            StrokeKind::Inside,
                                        );
                                    } else if held {
                                        painter.rect_stroke(
                                            rect,
                                            CornerRadius::same(8),
                                            Stroke::new(2.0_f32, Color32::from_rgb(56, 189, 248)),
                                            StrokeKind::Inside,
                                        );
                                    }

                                    // Top-right status badges
                                    let mut bx = rect.right() - 6.0;
                                    let by = rect.top() + 6.0;
                                    if p.has_edits {
                                        bx = draw_badge(&painter, bx, by, "●", ACCENT, Color32::from_black_alpha(180));
                                    }
                                    if p.starred {
                                        bx = draw_badge(&painter, bx, by, "★", STAR, Color32::from_black_alpha(180));
                                    }
                                    if p.kind == MediaKind::Raw {
                                        bx = draw_badge(&painter, bx, by, "RAW", Color32::WHITE, Color32::from_rgb(142, 68, 173));
                                    }
                                    if p.kind == MediaKind::Video {
                                        let _ = draw_badge(&painter, bx, by, "▶ VID", Color32::WHITE, Color32::from_rgb(231, 76, 60));
                                    }

                                    // Top-left Hold button (visible on hover or when held)
                                    let hold_rect = Rect::from_min_size(
                                        Pos2::new(rect.left() + 6.0, rect.top() + 6.0),
                                        Vec2::new(22.0, 22.0),
                                    );
                                    let pointer_in_hold = resp
                                        .interact_pointer_pos()
                                        .is_some_and(|pos| hold_rect.contains(pos));
                                    if held || resp.hovered() {
                                        let bg = if held { ACCENT } else { Color32::from_black_alpha(150) };
                                        let fg = if held { Color32::BLACK } else { Color32::WHITE };
                                        painter.rect_filled(hold_rect, CornerRadius::same(6), bg);
                                        painter.text(
                                            hold_rect.center(),
                                            Align2::CENTER_CENTER,
                                            if held { "✓" } else { "+" },
                                            egui::FontId::proportional(13.0),
                                            fg,
                                        );
                                    }

                                    // Filename footer on hover/selection
                                    if resp.hovered() || selected {
                                        let foot = Rect::from_min_max(
                                            Pos2::new(rect.left(), rect.bottom() - 22.0),
                                            rect.max,
                                        );
                                        painter.rect_filled(
                                            foot,
                                            CornerRadius {
                                                nw: 0,
                                                ne: 0,
                                                sw: 8,
                                                se: 8,
                                            },
                                            Color32::from_black_alpha(185),
                                        );
                                        let lbl = if p.caption.is_empty() {
                                            p.filename.clone()
                                        } else {
                                            format!("{} · {}", p.caption, p.filename)
                                        };
                                        painter.text(
                                            Pos2::new(foot.left() + 7.0, foot.center().y),
                                            Align2::LEFT_CENTER,
                                            lbl,
                                            egui::FontId::proportional(11.0),
                                            Color32::WHITE,
                                        );
                                    }

                                    if resp.double_clicked() {
                                        open_id = Some(p.id.clone());
                                    } else if resp.clicked() {
                                        if pointer_in_hold {
                                            toggle_hold_id = Some(p.id.clone());
                                        } else {
                                            self.selected_id = Some(p.id.clone());
                                        }
                                    }
                                }
                            });
                            ui.add_space(gap);
                        }
                    });

                // Queue visible thumbnails top-to-bottom on background thread pool
                if !visible_indices.is_empty() {
                    let visible_refs: Vec<&PhotoSummary> =
                        visible_indices.iter().map(|&i| &self.photos[i]).collect();
                    self.thumbs.ensure_visible(&visible_refs, &self.backend, ctx);
                }

                if let Some(id) = toggle_hold_id {
                    if !self.held_ids.remove(&id) {
                        self.held_ids.insert(id);
                    }
                }
                if let Some(id) = open_id {
                    self.open_editor(&id, CompareMode::None, None, ctx);
                }
            });
    }

    fn draw_photo_tray(&mut self, ctx: &egui::Context) {
        let held_list: Vec<String> = self.held_ids.iter().cloned().collect();
        egui::TopBottomPanel::bottom("photo_tray")
            .frame(
                Frame::new()
                    .fill(SURFACE)
                    .inner_margin(Margin::symmetric(12, 8))
                    .stroke(Stroke::new(1.0_f32, BORDER)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{} held", held_list.len()))
                            .strong()
                            .color(ACCENT),
                    );
                    if ui
                        .add_enabled(held_list.len() >= 2, egui::Button::new("A/B Compare"))
                        .clicked()
                    {
                        self.open_editor(
                            &held_list[0],
                            CompareMode::AB,
                            Some(held_list[1].clone()),
                            ctx,
                        );
                    }
                    if ui.button("Paste FX").clicked() {
                        if let Some(clip) = self.clipboard_ops.clone() {
                            self.batch_apply(held_list.clone(), clip, ctx);
                        } else {
                            self.notify("Copy FX from a photo first (Ctrl+C)");
                        }
                    }
                    if ui.button("✨ Lucky").clicked() {
                        self.batch_apply(held_list.clone(), vec![EditOp::FeelingLucky], ctx);
                    }
                    if ui.button("B&W").clicked() {
                        self.batch_apply(held_list.clone(), vec![EditOp::Bw], ctx);
                    }
                    if ui.button("↻ Rotate").clicked() {
                        self.batch_apply(held_list.clone(), vec![EditOp::Rotate { turns: 1 }], ctx);
                    }
                    if accent_button(ui, "Export").clicked() {
                        self.export_modal.target_ids = held_list.clone();
                        self.export_modal.open = true;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Clear").clicked() {
                            self.held_ids.clear();
                        }
                    });
                });
            });
    }

    fn batch_apply(&mut self, ids: Vec<String>, ops: Vec<EditOp>, ctx: &egui::Context) {
        match self.backend.rpc_call::<_, Vec<PhotoSummary>>(
            "Edit.batchApply",
            &BatchEditParams {
                photo_ids: ids.clone(),
                ops,
                replace: false,
            },
        ) {
            Ok(updated) => {
                for s in updated {
                    self.on_photo_updated(s, false, ctx);
                }
                self.notify(format!("Applied edits to {} item(s)", ids.len()));
            }
            Err(e) => self.notify(format!("Batch edit failed: {e}")),
        }
    }

    fn draw_duplicates(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.duplicates.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("No exact duplicate files found.")
                        .size(16.0)
                        .color(MUTED),
                );
            });
            return;
        }
        let wasted: u64 = self
            .duplicates
            .iter()
            .map(|g| g.size_bytes * (g.photos.len().saturating_sub(1) as u64))
            .sum();
        ui.label(
            RichText::new(format!(
                "Found {} duplicate group(s) · ~{} reclaimable",
                self.duplicates.len(),
                format_bytes(wasted)
            ))
            .color(ACCENT)
            .strong(),
        );
        ui.add_space(8.0);

        let mut open_id = None;
        let groups = self.duplicates.clone();
        ScrollArea::vertical().id_salt("dupes_scroll").show(ui, |ui| {
            for g in &groups {
                Frame::new()
                    .fill(SURFACE)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{} identical files · {} each",
                                    g.photos.len(),
                                    format_bytes(g.size_bytes)
                                ))
                                .strong(),
                            );
                            ui.label(RichText::new(&g.hash[..g.hash.len().min(12)]).monospace().color(MUTED));
                        });
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            for p in &g.photos {
                                if ui.button(&p.path).clicked() {
                                    open_id = Some(p.id.clone());
                                }
                            }
                        });
                    });
                ui.add_space(8.0);
            }
        });
        if let Some(id) = open_id {
            self.open_editor(&id, CompareMode::None, None, ctx);
        }
    }

    fn draw_editor(&mut self, ctx: &egui::Context) {
        let Some(p) = self.current_photo.clone() else {
            return;
        };
        let is_video = p.kind == MediaKind::Video;

        // Right Studio Inspector
        egui::SidePanel::right("editor_inspector")
            .default_width(305.0)
            .resizable(true)
            .frame(
                Frame::new()
                    .fill(SURFACE)
                    .inner_margin(Margin::same(12))
                    .stroke(Stroke::new(1.0_f32, BORDER)),
            )
            .show(ctx, |ui| {
                ScrollArea::vertical().id_salt("inspector_scroll").show(ui, |ui| {
                    if is_video {
                        ui.label(RichText::new("VIDEO").size(11.0).strong().color(MUTED));
                        ui.add_space(6.0);
                        if accent_button(ui, "▶ Play in System Player").clicked() {
                            if let Err(e) = self.backend.open_media_externally(&p) {
                                self.notify(e);
                            }
                        }
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("Native video preview thumbnail shown on stage. Click above to play with full audio in your OS media player.")
                                .size(11.5)
                                .color(MUTED),
                        );
                    } else {
                        // Segmented tabs: Basic / Tone / Effects / Creative
                        ui.horizontal(|ui| {
                            for (tab, label) in [
                                (InspectorTab::Basic, "Basic"),
                                (InspectorTab::Tone, "Tone"),
                                (InspectorTab::Effects, "Effects"),
                                (InspectorTab::Creative, "Creative"),
                            ] {
                                if toggle_chip(ui, label, self.inspector_tab == tab, label).clicked() {
                                    self.inspector_tab = tab;
                                }
                            }
                        });
                        ui.add_space(10.0);

                        match self.inspector_tab {
                            InspectorTab::Basic => self.draw_basic_tab(ui, ctx),
                            InspectorTab::Tone => self.draw_tone_tab(ui, ctx),
                            InspectorTab::Effects => self.draw_effects_tab(ui, ctx),
                            InspectorTab::Creative => self.draw_creative_tab(ui, ctx),
                        }
                    }

                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(8.0);

                    // Edit Stack + Undo / Redo / Revert
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("EDIT STACK").size(10.5).strong().color(MUTED));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add_enabled(!self.current_ops.is_empty(), egui::Button::new(RichText::new("Revert").color(DANGER)))
                                .clicked()
                            {
                                self.undo_stack.push(self.current_ops.clone());
                                self.redo_stack.clear();
                                if let Ok(updated) = self.backend.rpc_call::<_, PhotoSummary>(
                                    "Edit.revert",
                                    &PhotoIdParams {
                                        photo_id: p.id.clone(),
                                    },
                                ) {
                                    self.current_ops.clear();
                                    self.on_photo_updated(updated, false, ctx);
                                    self.refresh_editor_media(ctx);
                                }
                            }
                            if ui
                                .add_enabled(!self.redo_stack.is_empty(), egui::Button::new("↷"))
                                .on_hover_text("Redo (Ctrl+Shift+Z)")
                                .clicked()
                            {
                                if let Some(next) = self.redo_stack.pop() {
                                    self.undo_stack.push(self.current_ops.clone());
                                    self.commit_ops(next, false, ctx);
                                }
                            }
                            if ui
                                .add_enabled(!self.undo_stack.is_empty(), egui::Button::new("↶"))
                                .on_hover_text("Undo (Ctrl+Z)")
                                .clicked()
                            {
                                if let Some(prev) = self.undo_stack.pop() {
                                    self.redo_stack.push(self.current_ops.clone());
                                    self.commit_ops(prev, false, ctx);
                                }
                            }
                        });
                    });
                    ui.add_space(6.0);

                    if self.current_ops.is_empty() {
                        ui.label(RichText::new("No edits (original)").size(11.5).color(MUTED));
                    } else {
                        let mut remove_idx = None;
                        ui.horizontal_wrapped(|ui| {
                            for (i, op) in self.current_ops.iter().enumerate() {
                                if ui.small_button(format!("{} ×", format_op(op))).clicked() {
                                    remove_idx = Some(i);
                                }
                            }
                        });
                        if let Some(i) = remove_idx {
                            let mut next = self.current_ops.clone();
                            next.remove(i);
                            self.commit_ops(next, true, ctx);
                        }
                    }

                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("Copy FX").clicked() {
                            self.clipboard_ops = Some(self.current_ops.clone());
                            self.notify(format!("Copied {} effect(s)", self.current_ops.len()));
                        }
                        if ui
                            .add_enabled(self.clipboard_ops.is_some(), egui::Button::new("Paste FX"))
                            .clicked()
                        {
                            if let Some(clip) = self.clipboard_ops.clone() {
                                let mut next = self.current_ops.clone();
                                next.extend(clip);
                                self.commit_ops(next, true, ctx);
                            }
                        }
                    });

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);

                    // Export & Safe Save
                    ui.label(RichText::new("OUTPUT").size(10.5).strong().color(MUTED));
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if accent_button(ui, "Export…").clicked() {
                            self.export_modal.target_ids = vec![p.id.clone()];
                            self.export_modal.open = true;
                        }
                        if !is_video && ui.button("Save Baked").clicked() {
                            match self.backend.rpc_call::<_, PhotoSummary>(
                                "Export.saveBaked",
                                &SaveBakedParams {
                                    photo_id: p.id.clone(),
                                    quality: 94,
                                },
                            ) {
                                Ok(updated) => {
                                    self.current_ops.clear();
                                    self.on_photo_updated(updated, true, ctx);
                                    self.notify("Saved baked copy (original backed up)");
                                }
                                Err(e) => self.notify(format!("Save failed: {e}")),
                            }
                        }
                    });
                    if p.has_backup {
                        ui.add_space(4.0);
                        if ui.button("Restore Original from Backup").clicked() {
                            match self.backend.rpc_call::<_, PhotoSummary>(
                                "Export.restoreOriginal",
                                &PhotoIdParams {
                                    photo_id: p.id.clone(),
                                },
                            ) {
                                Ok(updated) => {
                                    self.on_photo_updated(updated, true, ctx);
                                    self.notify("Original restored");
                                }
                                Err(e) => self.notify(format!("Restore failed: {e}")),
                            }
                        }
                    }

                    // Live RGB Histogram
                    if let Some(hist) = &self.editor_media.histogram {
                        ui.add_space(12.0);
                        ui.separator();
                        ui.add_space(6.0);
                        ui.label(RichText::new("HISTOGRAM").size(10.5).strong().color(MUTED));
                        ui.add_space(4.0);
                        draw_histogram(ui, hist);
                    }

                    // EXIF Metadata
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.label(RichText::new("INFO & EXIF").size(10.5).strong().color(MUTED));
                    ui.add_space(4.0);
                    let dim_str = match (p.width, p.height) {
                        (Some(w), Some(h)) => format!("{w} × {h}"),
                        _ => "—".into(),
                    };
                    meta_row(ui, "Size", &format!("{} · {}", dim_str, format_bytes(p.size_bytes)));
                    if let Some(cam) = &self.current_exif.model {
                        meta_row(ui, "Camera", cam);
                    }
                    if let Some(lens) = &self.current_exif.lens {
                        meta_row(ui, "Lens", lens);
                    }
                    if let Some(iso) = &self.current_exif.iso {
                        meta_row(ui, "ISO", iso);
                    }
                    if let Some(exp) = &self.current_exif.exposure_time {
                        meta_row(ui, "Shutter", exp);
                    }
                    if let Some(ap) = &self.current_exif.aperture {
                        meta_row(ui, "Aperture", ap);
                    }
                    if let Some(fl) = &self.current_exif.focal_length {
                        meta_row(ui, "Focal", fl);
                    }
                    if let Some(dt) = &self.current_exif.date_taken {
                        meta_row(ui, "Date", dt);
                    }
                });
            });

        // Main Stage Panel
        egui::CentralPanel::default()
            .frame(Frame::new().fill(Color32::from_rgb(9, 11, 15)).inner_margin(Margin::same(0)))
            .show(ctx, |ui| {
                // Stage HUD
                Frame::new()
                    .fill(Color32::from_rgb(13, 16, 22))
                    .inner_margin(Margin::symmetric(12, 8))
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("◀").clicked() {
                                self.navigate(-1, ctx);
                            }
                            let idx_str = self
                                .photos
                                .iter()
                                .position(|x| x.id == p.id)
                                .map(|i| format!("{} / {}", i + 1, self.photos.len()))
                                .unwrap_or_else(|| "—".into());
                            ui.label(RichText::new(idx_str).size(11.5).color(MUTED));
                            if ui.button("▶").clicked() {
                                self.navigate(1, ctx);
                            }
                            ui.label(RichText::new(&p.filename).strong().color(Color32::WHITE));

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if !is_video {
                                    if ui.button("📋 Copy").on_hover_text("Copy image to clipboard (Ctrl+C)").clicked() {
                                        self.copy_photo_to_clipboard(&p);
                                    }
                                    if ui.small_button("+").on_hover_text("Zoom in (unlimited)").clicked() {
                                        self.zoom_1to1 = false;
                                        self.editor_zoom = (self.editor_zoom * 1.25).max(0.05);
                                    }
                                    let z_lbl = format!("{}%", (self.editor_zoom * 100.0).round());
                                    if ui.small_button(z_lbl).on_hover_text("Reset fit zoom").clicked() {
                                        self.zoom_1to1 = false;
                                        self.editor_zoom = 1.0;
                                        self.editor_pan = Vec2::ZERO;
                                    }
                                    if ui.small_button("−").on_hover_text("Zoom out").clicked() {
                                        self.zoom_1to1 = false;
                                        self.editor_zoom = (self.editor_zoom / 1.25).max(0.05);
                                        if self.editor_zoom <= 1.0 {
                                            self.editor_pan = Vec2::ZERO;
                                        }
                                    }
                                    if toggle_chip(ui, "1:1", self.zoom_1to1, "Toggle 1:1 native pixels").clicked() {
                                        self.zoom_1to1 = !self.zoom_1to1;
                                        self.editor_zoom = 1.0;
                                        self.editor_pan = Vec2::ZERO;
                                    }
                                    if toggle_chip(ui, "A/B", self.compare_mode == CompareMode::AB, "Side-by-side two photos").clicked() {
                                        self.compare_mode = if self.compare_mode == CompareMode::AB {
                                            CompareMode::None
                                        } else {
                                            CompareMode::AB
                                        };
                                        self.refresh_editor_media(ctx);
                                    }
                                    if toggle_chip(ui, "A/A", self.compare_mode == CompareMode::AA, "Original vs Edited").clicked() {
                                        self.compare_mode = if self.compare_mode == CompareMode::AA {
                                            CompareMode::None
                                        } else {
                                            CompareMode::AA
                                        };
                                        self.refresh_editor_media(ctx);
                                    }
                                    if toggle_chip(ui, "Original", self.compare_mode == CompareMode::Original, "Hold Space for original").clicked() {
                                        self.compare_mode = if self.compare_mode == CompareMode::Original {
                                            CompareMode::None
                                        } else {
                                            CompareMode::Original
                                        };
                                        self.refresh_editor_media(ctx);
                                    }
                                    if ui.button("↻").on_hover_text("Rotate CW").clicked() {
                                        self.rotate(1, ctx);
                                    }
                                    if ui.button("↺").on_hover_text("Rotate CCW").clicked() {
                                        self.rotate(3, ctx);
                                    }
                                }
                                let star_lbl = if p.starred { "★ Starred" } else { "☆ Star" };
                                if toggle_chip(ui, star_lbl, p.starred, "Toggle Star (S)").clicked() {
                                    self.toggle_star(ctx);
                                }
                                let is_held = self.held_ids.contains(&p.id);
                                if toggle_chip(ui, "📌 Hold", is_held, "Hold in Photo Tray (Ctrl+H)").clicked() {
                                    if !self.held_ids.remove(&p.id) {
                                        self.held_ids.insert(p.id.clone());
                                    }
                                }
                            });
                        });
                    });

                // Caption Dock at bottom
                let caption_h = 44.0;
                let stage_h = (ui.available_height() - caption_h).max(120.0);
                let (stage_rect, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), stage_h), Sense::hover());

                self.draw_stage_canvas(ui, stage_rect, &p, ctx);

                // Caption input bar
                Frame::new()
                    .fill(Color32::from_rgb(13, 16, 22))
                    .inner_margin(Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let ed = ui.add(
                                egui::TextEdit::singleline(&mut self.caption_buf)
                                    .hint_text("Add a caption… (press Enter to save)")
                                    .desired_width((ui.available_width() - 80.0).max(120.0)),
                            );
                            if (ed.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)))
                                || ui.button("Save").clicked()
                            {
                                if let Ok(updated) = self.backend.rpc_call::<_, PhotoSummary>(
                                    "Metadata.setCaption",
                                    &SetCaptionParams {
                                        photo_id: p.id.clone(),
                                        caption: self.caption_buf.clone(),
                                    },
                                ) {
                                    self.on_photo_updated(updated, false, ctx);
                                    self.notify("Caption saved");
                                }
                            }
                        });
                    });
            });
    }

    fn draw_stage_canvas(
        &mut self,
        ui: &mut egui::Ui,
        stage_rect: Rect,
        p: &PhotoSummary,
        ctx: &egui::Context,
    ) {
        let pad_rect = stage_rect.shrink(14.0);

        // Inline native GPU Video Playback inside Studio Editor
        if p.kind == MediaKind::Video {
            self.draw_inline_video_stage(ui, stage_rect, pad_rect, p, ctx);
            return;
        }

        if let Some(err) = &self.editor_media.error {
            let painter = ui.painter_at(stage_rect);
            painter.text(
                stage_rect.center() - Vec2::new(0.0, 12.0),
                Align2::CENTER_CENTER,
                "Cannot read file",
                egui::FontId::proportional(17.0),
                Color32::WHITE,
            );
            painter.text(
                stage_rect.center() + Vec2::new(0.0, 12.0),
                Align2::CENTER_CENTER,
                format!("{} — {}", p.filename, err),
                egui::FontId::proportional(12.0),
                MUTED,
            );
            return;
        }

        if matches!(self.compare_mode, CompareMode::AA | CompareMode::AB) && !self.space_holding_orig {
            let half_w = (pad_rect.width() - 12.0) * 0.5;
            let left_box = Rect::from_min_size(pad_rect.min, Vec2::new(half_w, pad_rect.height()));
            let right_box = Rect::from_min_size(
                Pos2::new(pad_rect.left() + half_w + 12.0, pad_rect.top()),
                Vec2::new(half_w, pad_rect.height()),
            );
            let painter = ui.painter_at(stage_rect);
            painter.rect_filled(left_box, CornerRadius::same(8), Color32::from_rgb(16, 20, 28));
            painter.rect_filled(right_box, CornerRadius::same(8), Color32::from_rgb(16, 20, 28));

            if let Some(tex) = &self.editor_media.left_tex {
                draw_fit_image(&painter, left_box.shrink(6.0), tex);
            }
            if let Some(tex) = &self.editor_media.right_tex {
                draw_fit_image(&painter, right_box.shrink(6.0), tex);
            }
            let (l_tag, r_tag) = if self.compare_mode == CompareMode::AA {
                ("ORIGINAL".to_string(), "EDITED".to_string())
            } else {
                let partner_name = self
                    .pick_compare_partner(p)
                    .map(|x| x.filename)
                    .unwrap_or_else(|| p.filename.clone());
                (format!("A · {}", p.filename), format!("B · {partner_name}"))
            };
            draw_tag(&painter, left_box.min + Vec2::new(10.0, 10.0), &l_tag);
            draw_tag(&painter, right_box.min + Vec2::new(10.0, 10.0), &r_tag);
            return;
        }

        if let Some(tex) = self.editor_media.main_tex.clone() {
            if self.zoom_1to1 {
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(pad_rect));
                ScrollArea::both().id_salt("zoom_1to1_scroll").show(&mut child, |ui| {
                    let sz = tex.size_vec2();
                    ui.image((tex.id(), sz));
                });
            } else {
                // Unlimited smooth wheel zoom + drag-to-pan in Studio Editor when no canvas tool is active
                if !self.crop.active && self.canvas_tool == CanvasTool::None {
                    if stage_rect.contains(ui.input(|i| i.pointer.hover_pos().unwrap_or(Pos2::new(-1.0, -1.0)))) {
                        let sy = ui.input(|i| i.smooth_scroll_delta.y);
                        if sy.abs() > 0.1 {
                            let factor = if sy > 0.0 { 1.15 } else { 1.0 / 1.15 };
                            self.editor_zoom = (self.editor_zoom * factor).max(0.05);
                            if self.editor_zoom <= 1.0 {
                                self.editor_pan = Vec2::ZERO;
                            }
                        }
                    }
                    let pan_resp = ui.interact(stage_rect, egui::Id::new("editor_pan"), Sense::click_and_drag());
                    if pan_resp.dragged() && self.editor_zoom > 1.01 {
                        self.editor_pan += pan_resp.drag_delta();
                    } else if pan_resp.double_clicked() {
                        if self.editor_zoom > 1.1 {
                            self.editor_zoom = 1.0;
                            self.editor_pan = Vec2::ZERO;
                        } else {
                            self.editor_zoom = 2.0;
                        }
                    }
                }
                let base_rect = fit_rect(pad_rect, tex.size_vec2());
                let img_rect = Rect::from_center_size(
                    pad_rect.center() + self.editor_pan,
                    base_rect.size() * self.editor_zoom,
                );
                let painter = ui.painter_at(stage_rect);
                painter.image(
                    tex.id(),
                    img_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );

                // Interactive drag-to-crop overlay
                if self.crop.active {
                    let resp = ui.interact(img_rect, egui::Id::new("crop_overlay"), Sense::drag());
                    if resp.drag_started() {
                        if let Some(pos) = resp.interact_pointer_pos() {
                            let nx = ((pos.x - img_rect.left()) / img_rect.width()).clamp(0.0, 1.0);
                            let ny = ((pos.y - img_rect.top()) / img_rect.height()).clamp(0.0, 1.0);
                            self.crop.drag_start = Some((nx, ny));
                            self.crop.left = nx;
                            self.crop.right = nx;
                            self.crop.top = ny;
                            self.crop.bottom = ny;
                        }
                    }
                    if resp.dragged() {
                        if let (Some((sx, sy)), Some(pos)) =
                            (self.crop.drag_start, resp.interact_pointer_pos())
                        {
                            let cx = ((pos.x - img_rect.left()) / img_rect.width()).clamp(0.0, 1.0);
                            let mut cy =
                                ((pos.y - img_rect.top()) / img_rect.height()).clamp(0.0, 1.0);
                            if self.crop.ratio > 0.0 {
                                let dx_px = (cx - sx) * img_rect.width();
                                let dy_px = (cy - sy).signum().max(-1.0)
                                    * (dx_px.abs() / self.crop.ratio);
                                let dir = if cy >= sy { 1.0 } else { -1.0 };
                                cy = (sy + dir * dy_px.abs() / img_rect.height()).clamp(0.0, 1.0);
                            }
                            self.crop.left = sx.min(cx);
                            self.crop.right = sx.max(cx);
                            self.crop.top = sy.min(cy);
                            self.crop.bottom = sy.max(cy);
                        }
                    }
                    if resp.drag_stopped() {
                        self.crop.drag_start = None;
                    }

                    let sel = Rect::from_min_max(
                        Pos2::new(
                            img_rect.left() + self.crop.left * img_rect.width(),
                            img_rect.top() + self.crop.top * img_rect.height(),
                        ),
                        Pos2::new(
                            img_rect.left() + self.crop.right * img_rect.width(),
                            img_rect.top() + self.crop.bottom * img_rect.height(),
                        ),
                    );
                    let dim = Color32::from_black_alpha(140);
                    painter.rect_filled(Rect::from_min_max(img_rect.min, Pos2::new(img_rect.right(), sel.top())), 0.0, dim);
                    painter.rect_filled(Rect::from_min_max(Pos2::new(img_rect.left(), sel.bottom()), img_rect.max), 0.0, dim);
                    painter.rect_filled(Rect::from_min_max(Pos2::new(img_rect.left(), sel.top()), Pos2::new(sel.left(), sel.bottom())), 0.0, dim);
                    painter.rect_filled(Rect::from_min_max(Pos2::new(sel.right(), sel.top()), Pos2::new(img_rect.right(), sel.bottom())), 0.0, dim);
                    painter.rect_stroke(sel, 0.0, Stroke::new(2.0_f32, ACCENT), StrokeKind::Outside);
                } else if self.canvas_tool != CanvasTool::None {
                    let resp = ui.interact(
                        img_rect,
                        egui::Id::new("canvas_tool_overlay"),
                        Sense::click_and_drag(),
                    );
                    let min_dim = img_rect.width().min(img_rect.height()).max(1.0);

                    match self.canvas_tool {
                        CanvasTool::Retouch => {
                            if let Some(pos) = resp.hover_pos() {
                                let r_px = self.retouch_radius * min_dim;
                                painter.circle_stroke(pos, r_px, Stroke::new(1.5_f32, ACCENT));
                            }
                            if resp.drag_started() {
                                if let Some(pos) = resp.interact_pointer_pos() {
                                    let nx = ((pos.x - img_rect.left()) / img_rect.width()).clamp(0.0, 1.0);
                                    let ny = ((pos.y - img_rect.top()) / img_rect.height()).clamp(0.0, 1.0);
                                    self.retouch_drag_dst = Some((nx, ny));
                                }
                            }
                            if let (Some((dx, dy)), Some(pos)) = (self.retouch_drag_dst, resp.interact_pointer_pos()) {
                                let d_pt = Pos2::new(
                                    img_rect.left() + dx * img_rect.width(),
                                    img_rect.top() + dy * img_rect.height(),
                                );
                                let r_px = self.retouch_radius * min_dim;
                                painter.circle_stroke(d_pt, r_px, Stroke::new(1.8_f32, ACCENT));
                                painter.line_segment([d_pt, pos], Stroke::new(1.2_f32, STAR));
                                painter.circle_stroke(pos, r_px, Stroke::new(1.5_f32, STAR));
                            }
                            if resp.drag_stopped() {
                                if let (Some((dx, dy)), Some(pos)) =
                                    (self.retouch_drag_dst.take(), resp.interact_pointer_pos())
                                {
                                    let mut sx = ((pos.x - img_rect.left()) / img_rect.width()).clamp(0.0, 1.0);
                                    let mut sy = ((pos.y - img_rect.top()) / img_rect.height()).clamp(0.0, 1.0);
                                    if (sx - dx).hypot(sy - dy) < 0.01 {
                                        sx = (dx + self.retouch_radius * 2.2).clamp(0.02, 0.98);
                                        sy = dy;
                                    }
                                    self.push_retouch_stroke(
                                        RetouchStroke {
                                            dst_x: dx,
                                            dst_y: dy,
                                            src_x: sx,
                                            src_y: sy,
                                            radius: self.retouch_radius,
                                        },
                                        ctx,
                                    );
                                }
                            } else if resp.clicked() {
                                if let Some(pos) = resp.interact_pointer_pos() {
                                    let dx = ((pos.x - img_rect.left()) / img_rect.width()).clamp(0.0, 1.0);
                                    let dy = ((pos.y - img_rect.top()) / img_rect.height()).clamp(0.0, 1.0);
                                    let sx = (dx + self.retouch_radius * 2.2).clamp(0.02, 0.98);
                                    self.push_retouch_stroke(
                                        RetouchStroke {
                                            dst_x: dx,
                                            dst_y: dy,
                                            src_x: sx,
                                            src_y: dy,
                                            radius: self.retouch_radius,
                                        },
                                        ctx,
                                    );
                                }
                            }
                            draw_tag(
                                &painter,
                                Pos2::new(stage_rect.center().x - 95.0, stage_rect.top() + 12.0),
                                "RETOUCH: CLICK OR DRAG TO SOURCE",
                            );
                        }
                        CanvasTool::RedEye => {
                            if let Some(pos) = resp.hover_pos() {
                                let r_px = self.redeye_radius * min_dim;
                                painter.circle_stroke(pos, r_px, Stroke::new(1.6_f32, DANGER));
                            }
                            if resp.clicked() {
                                if let Some(pos) = resp.interact_pointer_pos() {
                                    let x = ((pos.x - img_rect.left()) / img_rect.width()).clamp(0.0, 1.0);
                                    let y = ((pos.y - img_rect.top()) / img_rect.height()).clamp(0.0, 1.0);
                                    self.push_redeye_spot(
                                        RedEyeSpot {
                                            x,
                                            y,
                                            radius: self.redeye_radius,
                                        },
                                        ctx,
                                    );
                                }
                            }
                            draw_tag(
                                &painter,
                                Pos2::new(stage_rect.center().x - 75.0, stage_rect.top() + 12.0),
                                "RED EYE: CLICK EACH EYE",
                            );
                        }
                        CanvasTool::FocalPoint => {
                            if resp.clicked() {
                                if let Some(pos) = resp.interact_pointer_pos() {
                                    let x = ((pos.x - img_rect.left()) / img_rect.width()).clamp(0.0, 1.0);
                                    let y = ((pos.y - img_rect.top()) / img_rect.height()).clamp(0.0, 1.0);
                                    self.update_focal_center(x, y, ctx);
                                    self.canvas_tool = CanvasTool::None;
                                }
                            }
                            draw_tag(
                                &painter,
                                Pos2::new(stage_rect.center().x - 80.0, stage_rect.top() + 12.0),
                                "CLICK PHOTO TO SET FOCAL POINT",
                            );
                        }
                        CanvasTool::None => {}
                    }
                }

                if self.space_holding_orig || self.compare_mode == CompareMode::Original {
                    draw_tag(
                        &painter,
                        Pos2::new(stage_rect.center().x - 36.0, stage_rect.top() + 12.0),
                        "ORIGINAL",
                    );
                }
            }
        } else if self.editor_media.loading {
            let painter = ui.painter_at(stage_rect);
            painter.text(
                stage_rect.center(),
                Align2::CENTER_CENTER,
                format!("Loading {}…", p.filename),
                egui::FontId::proportional(14.0),
                MUTED,
            );
            ctx.request_repaint();
        }
    }

    fn draw_basic_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let has_lucky = self.current_ops.iter().any(|o| matches!(o, EditOp::FeelingLucky));
        let has_ac = self.current_ops.iter().any(|o| matches!(o, EditOp::AutoContrast));
        let has_acol = self.current_ops.iter().any(|o| matches!(o, EditOp::AutoColor));

        ui.horizontal_wrapped(|ui| {
            if toggle_chip(ui, "✨ Lucky", has_lucky, "Auto tone & color").clicked() {
                self.toggle_simple_op(EditOp::FeelingLucky, ctx);
            }
            if toggle_chip(ui, "◐ Contrast", has_ac, "Auto contrast").clicked() {
                self.toggle_simple_op(EditOp::AutoContrast, ctx);
            }
            if toggle_chip(ui, "🎨 Color", has_acol, "Auto color balance").clicked() {
                self.toggle_simple_op(EditOp::AutoColor, ctx);
            }
            if toggle_chip(ui, "✂ Crop", self.crop.active, "Drag on photo to crop").clicked() {
                self.crop.active = !self.crop.active;
                if self.crop.active {
                    self.crop.left = 0.1;
                    self.crop.top = 0.1;
                    self.crop.right = 0.9;
                    self.crop.bottom = 0.9;
                }
            }
        });

        if self.crop.active {
            ui.add_space(8.0);
            Frame::new()
                .fill(ELEVATED)
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(8))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        for (lbl, r) in [
                            ("Free", 0.0),
                            ("4×6", 1.5),
                            ("5×7", 1.4),
                            ("16:9", 16.0 / 9.0),
                            ("1:1", 1.0),
                        ] {
                            if toggle_chip(ui, lbl, (self.crop.ratio - r).abs() < 0.01, lbl).clicked() {
                                self.crop.ratio = r;
                            }
                        }
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        if accent_button(ui, "Apply Crop").clicked() {
                            if self.crop.right - self.crop.left > 0.02
                                && self.crop.bottom - self.crop.top > 0.02
                            {
                                let op = EditOp::Crop {
                                    left: self.crop.left,
                                    top: self.crop.top,
                                    right: self.crop.right,
                                    bottom: self.crop.bottom,
                                };
                                self.upsert_op(op, false, ctx);
                            }
                            self.crop.active = false;
                        }
                        if ui.button("Cancel").clicked() {
                            self.crop.active = false;
                        }
                    });
                });
        }

        ui.add_space(10.0);
        let mut angle = self
            .current_ops
            .iter()
            .find_map(|o| match o {
                EditOp::Straighten { angle_deg } => Some(*angle_deg),
                _ => None,
            })
            .unwrap_or(0.0);
        ui.label(RichText::new(format!("Straighten: {angle:.1}°")).size(12.0));
        let resp = ui.add(egui::Slider::new(&mut angle, -10.0..=10.0).show_value(false));
        if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
            self.upsert_op(
                EditOp::Straighten { angle_deg: angle },
                angle.abs() < 0.05,
                ctx,
            );
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(8.0);
        ui.label(RichText::new("RETOUCH & RED EYE").size(10.5).strong().color(MUTED));
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            let ret_on = self.canvas_tool == CanvasTool::Retouch;
            if toggle_chip(ui, "🩹 Retouch Brush", ret_on, "Click blemish or drag from blemish to clean patch").clicked() {
                self.crop.active = false;
                self.canvas_tool = if ret_on { CanvasTool::None } else { CanvasTool::Retouch };
            }
            let re_on = self.canvas_tool == CanvasTool::RedEye;
            if toggle_chip(ui, "👁 Red Eye", re_on, "Click directly on red eyes to correct").clicked() {
                self.crop.active = false;
                self.canvas_tool = if re_on { CanvasTool::None } else { CanvasTool::RedEye };
            }
        });
        if self.canvas_tool == CanvasTool::Retouch {
            ui.add_space(6.0);
            ui.label(RichText::new(format!("Brush Radius: {:.1}%", self.retouch_radius * 100.0)).size(11.5));
            ui.add(egui::Slider::new(&mut self.retouch_radius, 0.01..=0.12).show_value(false));
            let count = self.current_ops.iter().find_map(|o| match o {
                EditOp::Retouch { strokes } => Some(strokes.len()),
                _ => None,
            }).unwrap_or(0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{count} stroke(s)")).size(11.0).color(MUTED));
                if count > 0 && ui.small_button("Undo Stroke").clicked() {
                    self.pop_retouch_stroke(ctx);
                }
            });
        } else if self.canvas_tool == CanvasTool::RedEye {
            ui.add_space(6.0);
            ui.label(RichText::new(format!("Spot Radius: {:.1}%", self.redeye_radius * 100.0)).size(11.5));
            ui.add(egui::Slider::new(&mut self.redeye_radius, 0.008..=0.09).show_value(false));
            let count = self.current_ops.iter().find_map(|o| match o {
                EditOp::RedEye { spots } => Some(spots.len()),
                _ => None,
            }).unwrap_or(0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{count} spot(s)")).size(11.0).color(MUTED));
                if count > 0 && ui.small_button("Undo Spot").clicked() {
                    self.pop_redeye_spot(ctx);
                }
            });
        }
    }

    fn push_retouch_stroke(&mut self, stroke: RetouchStroke, ctx: &egui::Context) {
        let mut next = self.current_ops.clone();
        if let Some(EditOp::Retouch { strokes }) =
            next.iter_mut().find(|o| matches!(o, EditOp::Retouch { .. }))
        {
            strokes.push(stroke);
        } else {
            next.push(EditOp::Retouch { strokes: vec![stroke] });
        }
        self.commit_ops(next, true, ctx);
    }

    fn pop_retouch_stroke(&mut self, ctx: &egui::Context) {
        let mut next = self.current_ops.clone();
        if let Some(pos) = next.iter().position(|o| matches!(o, EditOp::Retouch { .. })) {
            let empty = if let EditOp::Retouch { strokes } = &mut next[pos] {
                strokes.pop();
                strokes.is_empty()
            } else {
                false
            };
            if empty {
                next.remove(pos);
            }
            self.commit_ops(next, true, ctx);
        }
    }

    fn push_redeye_spot(&mut self, spot: RedEyeSpot, ctx: &egui::Context) {
        let mut next = self.current_ops.clone();
        if let Some(EditOp::RedEye { spots }) =
            next.iter_mut().find(|o| matches!(o, EditOp::RedEye { .. }))
        {
            spots.push(spot);
        } else {
            next.push(EditOp::RedEye { spots: vec![spot] });
        }
        self.commit_ops(next, true, ctx);
    }

    fn pop_redeye_spot(&mut self, ctx: &egui::Context) {
        let mut next = self.current_ops.clone();
        if let Some(pos) = next.iter().position(|o| matches!(o, EditOp::RedEye { .. })) {
            let empty = if let EditOp::RedEye { spots } = &mut next[pos] {
                spots.pop();
                spots.is_empty()
            } else {
                false
            };
            if empty {
                next.remove(pos);
            }
            self.commit_ops(next, true, ctx);
        }
    }

    fn update_focal_center(&mut self, cx: f32, cy: f32, ctx: &egui::Context) {
        let mut next = self.current_ops.clone();
        let mut touched = false;
        for op in &mut next {
            match op {
                EditOp::FocalBw { center_x, center_y, .. } => {
                    *center_x = cx;
                    *center_y = cy;
                    touched = true;
                }
                EditOp::SoftFocus { center_x, center_y, .. } => {
                    *center_x = cx;
                    *center_y = cy;
                    touched = true;
                }
                _ => {}
            }
        }
        if touched {
            self.commit_ops(next, true, ctx);
        }
    }

    fn draw_tone_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (mut fill, mut hi, mut sh, mut temp) = self
            .current_ops
            .iter()
            .find_map(|o| match o {
                EditOp::Tuning {
                    fill_light,
                    highlights,
                    shadows,
                    color_temp,
                } => Some((*fill_light, *highlights, *shadows, *color_temp)),
                _ => None,
            })
            .unwrap_or((0.0, 0.0, 0.0, 0.0));

        let mut commit = false;
        ui.label(RichText::new(format!("Fill Light: {}%", (fill * 100.0).round())).size(12.0));
        let r1 = ui.add(egui::Slider::new(&mut fill, 0.0..=1.0).show_value(false));
        if r1.drag_stopped() || (r1.changed() && !r1.dragged()) {
            commit = true;
        }

        ui.add_space(6.0);
        ui.label(RichText::new(format!("Highlights: {}%", (hi * 100.0).round())).size(12.0));
        let r2 = ui.add(egui::Slider::new(&mut hi, 0.0..=1.0).show_value(false));
        if r2.drag_stopped() || (r2.changed() && !r2.dragged()) {
            commit = true;
        }

        ui.add_space(6.0);
        ui.label(RichText::new(format!("Shadows: {}%", (sh * 100.0).round())).size(12.0));
        let r3 = ui.add(egui::Slider::new(&mut sh, 0.0..=1.0).show_value(false));
        if r3.drag_stopped() || (r3.changed() && !r3.dragged()) {
            commit = true;
        }

        ui.add_space(6.0);
        ui.label(RichText::new(format!("Temperature: {}", (temp * 100.0).round())).size(12.0));
        let r4 = ui.add(egui::Slider::new(&mut temp, -1.0..=1.0).show_value(false));
        if r4.drag_stopped() || (r4.changed() && !r4.dragged()) {
            commit = true;
        }

        if commit {
            let zero = fill < 0.005 && hi < 0.005 && sh < 0.005 && temp.abs() < 0.005;
            self.upsert_op(
                EditOp::Tuning {
                    fill_light: fill,
                    highlights: hi,
                    shadows: sh,
                    color_temp: temp,
                },
                zero,
                ctx,
            );
        }

        ui.add_space(10.0);
        let mut clarity = self
            .current_ops
            .iter()
            .find_map(|o| match o {
                EditOp::Clarity { amount } => Some(*amount),
                _ => None,
            })
            .unwrap_or(0.0);
        ui.label(RichText::new(format!("Clarity (Local Contrast): {}%", (clarity * 100.0).round())).size(12.0));
        let rc = ui.add(egui::Slider::new(&mut clarity, 0.0..=1.0).show_value(false));
        if rc.drag_stopped() || (rc.changed() && !rc.dragged()) {
            self.upsert_op(EditOp::Clarity { amount: clarity }, clarity < 0.02, ctx);
        }
    }

    fn draw_effects_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let has_bw = self.current_ops.iter().any(|o| matches!(o, EditOp::Bw));
        let has_sep = self.current_ops.iter().any(|o| matches!(o, EditOp::Sepia));
        let has_warm = self.current_ops.iter().any(|o| matches!(o, EditOp::Warmify));
        let has_inv = self.current_ops.iter().any(|o| matches!(o, EditOp::Invert));

        ui.horizontal_wrapped(|ui| {
            if toggle_chip(ui, "B&W", has_bw, "Black & White").clicked() {
                self.toggle_simple_op(EditOp::Bw, ctx);
            }
            if toggle_chip(ui, "Sepia", has_sep, "Sepia tone").clicked() {
                self.toggle_simple_op(EditOp::Sepia, ctx);
            }
            if toggle_chip(ui, "Warmify", has_warm, "Warm glow").clicked() {
                self.toggle_simple_op(EditOp::Warmify, ctx);
            }
            if toggle_chip(ui, "Invert", has_inv, "Invert colors").clicked() {
                self.toggle_simple_op(EditOp::Invert, ctx);
            }
        });

        ui.add_space(10.0);
        let mut sat = self
            .current_ops
            .iter()
            .find_map(|o| match o {
                EditOp::Saturation { amount } => Some(*amount),
                _ => None,
            })
            .unwrap_or(0.0);
        ui.label(RichText::new(format!("Saturation: {}%", (sat * 100.0).round())).size(12.0));
        let rs = ui.add(egui::Slider::new(&mut sat, -1.0..=1.0).show_value(false));
        if rs.drag_stopped() || (rs.changed() && !rs.dragged()) {
            self.upsert_op(EditOp::Saturation { amount: sat }, sat.abs() < 0.01, ctx);
        }

        ui.add_space(6.0);
        let mut shp = self
            .current_ops
            .iter()
            .find_map(|o| match o {
                EditOp::Sharpen { amount } => Some(*amount),
                _ => None,
            })
            .unwrap_or(0.0);
        ui.label(RichText::new(format!("Sharpen: {shp:.1}")).size(12.0));
        let rsh = ui.add(egui::Slider::new(&mut shp, 0.0..=3.0).show_value(false));
        if rsh.drag_stopped() || (rsh.changed() && !rsh.dragged()) {
            self.upsert_op(EditOp::Sharpen { amount: shp }, shp < 0.05, ctx);
        }

        ui.add_space(6.0);
        let mut vig = self
            .current_ops
            .iter()
            .find_map(|o| match o {
                EditOp::Vignette { strength, .. } => Some(*strength),
                _ => None,
            })
            .unwrap_or(0.0);
        ui.label(RichText::new(format!("Vignette: {}%", (vig * 100.0).round())).size(12.0));
        let rv = ui.add(egui::Slider::new(&mut vig, 0.0..=1.0).show_value(false));
        if rv.drag_stopped() || (rv.changed() && !rv.dragged()) {
            self.upsert_op(
                EditOp::Vignette {
                    strength: vig,
                    radius: 0.65,
                },
                vig < 0.02,
                ctx,
            );
        }

        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);
        ui.label(RichText::new("FILTERED B&W").size(10.5).strong().color(MUTED));
        let fbw_hue = self.current_ops.iter().find_map(|o| match o {
            EditOp::FilteredBw { hue_deg } => Some(*hue_deg),
            _ => None,
        });
        ui.horizontal_wrapped(|ui| {
            for (lbl, h) in [
                ("Red", 0.0),
                ("Orange", 32.0),
                ("Yellow", 60.0),
                ("Green", 120.0),
                ("Blue", 240.0),
            ] {
                let active = fbw_hue.is_some_and(|v| (v - h).abs() < 5.0);
                if toggle_chip(ui, lbl, active, "Color-filtered monochrome").clicked() {
                    if active {
                        self.upsert_op(EditOp::FilteredBw { hue_deg: 0.0 }, true, ctx);
                    } else {
                        self.upsert_op(EditOp::FilteredBw { hue_deg: h }, false, ctx);
                    }
                }
            }
        });

        ui.add_space(10.0);
        ui.label(RichText::new("GRADUATED TINT").size(10.5).strong().color(MUTED));
        let (mut gt_hue, mut gt_str, mut gt_hor) = self
            .current_ops
            .iter()
            .find_map(|o| match o {
                EditOp::GraduatedTint { hue_deg, strength, horizon } => Some((*hue_deg, *strength, *horizon)),
                _ => None,
            })
            .unwrap_or((210.0, 0.0, 0.55));
        ui.horizontal_wrapped(|ui| {
            for (lbl, h) in [
                ("Sky Blue", 210.0),
                ("Sunset", 25.0),
                ("Gold", 48.0),
                ("Emerald", 155.0),
                ("Rose", 335.0),
            ] {
                let active = gt_str > 0.01 && (gt_hue - h).abs() < 10.0;
                if toggle_chip(ui, lbl, active, "Top-down graduated color filter").clicked() {
                    if active {
                        self.upsert_op(EditOp::GraduatedTint { hue_deg: h, strength: 0.0, horizon: gt_hor }, true, ctx);
                    } else {
                        let s = if gt_str > 0.05 { gt_str } else { 0.5 };
                        self.upsert_op(EditOp::GraduatedTint { hue_deg: h, strength: s, horizon: gt_hor }, false, ctx);
                    }
                }
            }
        });
        if gt_str > 0.01 {
            ui.label(RichText::new(format!("Strength: {}% · Horizon: {}%", (gt_str * 100.0).round(), (gt_hor * 100.0).round())).size(11.5));
            let rs1 = ui.add(egui::Slider::new(&mut gt_str, 0.0..=1.0).show_value(false));
            let rs2 = ui.add(egui::Slider::new(&mut gt_hor, 0.15..=0.9).show_value(false));
            if rs1.drag_stopped() || rs2.drag_stopped() || (rs1.changed() && !rs1.dragged()) || (rs2.changed() && !rs2.dragged()) {
                self.upsert_op(
                    EditOp::GraduatedTint { hue_deg: gt_hue, strength: gt_str, horizon: gt_hor },
                    gt_str < 0.02,
                    ctx,
                );
            }
            let _ = &mut gt_hue;
        }
    }

    fn draw_creative_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // Focal B&W
        let fbw = self.current_ops.iter().find_map(|o| match o {
            EditOp::FocalBw { center_x, center_y, radius, softness } => Some((*center_x, *center_y, *radius, *softness)),
            _ => None,
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("FOCAL B&W").size(10.5).strong().color(MUTED));
            if toggle_chip(ui, if fbw.is_some() { "On" } else { "Enable" }, fbw.is_some(), "Keep subject in color, background B&W").clicked() {
                if fbw.is_some() {
                    self.upsert_op(EditOp::FocalBw { center_x: 0.5, center_y: 0.5, radius: 0.3, softness: 0.25 }, true, ctx);
                } else {
                    self.upsert_op(EditOp::FocalBw { center_x: 0.5, center_y: 0.5, radius: 0.3, softness: 0.25 }, false, ctx);
                }
            }
        });
        if let Some((cx, cy, mut rad, mut soft)) = fbw {
            ui.label(RichText::new(format!("Radius: {}% · Softness: {}%", (rad * 100.0).round(), (soft * 100.0).round())).size(11.5));
            let r1 = ui.add(egui::Slider::new(&mut rad, 0.08..=0.85).show_value(false));
            let r2 = ui.add(egui::Slider::new(&mut soft, 0.04..=0.65).show_value(false));
            if r1.drag_stopped() || r2.drag_stopped() {
                self.upsert_op(EditOp::FocalBw { center_x: cx, center_y: cy, radius: rad, softness: soft }, false, ctx);
            }
        }

        ui.add_space(10.0);
        // Soft Focus
        let sf = self.current_ops.iter().find_map(|o| match o {
            EditOp::SoftFocus { center_x, center_y, radius, amount } => Some((*center_x, *center_y, *radius, *amount)),
            _ => None,
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("SOFT FOCUS").size(10.5).strong().color(MUTED));
            if toggle_chip(ui, if sf.is_some() { "On" } else { "Enable" }, sf.is_some(), "Dreamy radial soft-focus blur").clicked() {
                if sf.is_some() {
                    self.upsert_op(EditOp::SoftFocus { center_x: 0.5, center_y: 0.5, radius: 0.28, amount: 0.0 }, true, ctx);
                } else {
                    self.upsert_op(EditOp::SoftFocus { center_x: 0.5, center_y: 0.5, radius: 0.28, amount: 0.6 }, false, ctx);
                }
            }
        });
        if let Some((cx, cy, mut rad, mut amt)) = sf {
            ui.label(RichText::new(format!("Radius: {}% · Amount: {}%", (rad * 100.0).round(), (amt * 100.0).round())).size(11.5));
            let r1 = ui.add(egui::Slider::new(&mut rad, 0.08..=0.85).show_value(false));
            let r2 = ui.add(egui::Slider::new(&mut amt, 0.0..=1.0).show_value(false));
            if r1.drag_stopped() || r2.drag_stopped() {
                self.upsert_op(EditOp::SoftFocus { center_x: cx, center_y: cy, radius: rad, amount: amt }, amt < 0.02, ctx);
            }
        }

        if fbw.is_some() || sf.is_some() {
            ui.add_space(6.0);
            let fp_on = self.canvas_tool == CanvasTool::FocalPoint;
            if toggle_chip(ui, "🎯 Pick Focal Point on Photo", fp_on, "Click the subject on the photo").clicked() {
                self.crop.active = false;
                self.canvas_tool = if fp_on { CanvasTool::None } else { CanvasTool::FocalPoint };
            }
        }

        ui.add_space(12.0);
        ui.separator();
        ui.add_space(8.0);
        // Non-Destructive Text Overlay
        ui.label(RichText::new("TEXT OVERLAY").size(10.5).strong().color(MUTED));
        ui.add_space(4.0);
        ui.add(egui::TextEdit::singleline(&mut self.text_draft).hint_text("Type overlay text…"));
        ui.add_space(4.0);
        ui.label(RichText::new(format!("X: {}% · Y: {}% · Size: {}%", (self.text_x * 100.0).round(), (self.text_y * 100.0).round(), (self.text_size * 100.0).round())).size(11.5));
        ui.add(egui::Slider::new(&mut self.text_x, 0.05..=0.95).show_value(false));
        ui.add(egui::Slider::new(&mut self.text_y, 0.05..=0.95).show_value(false));
        ui.add(egui::Slider::new(&mut self.text_size, 0.02..=0.14).show_value(false));
        ui.horizontal_wrapped(|ui| {
            for (lbl, hex) in [
                ("White", "#FFFFFF"),
                ("Black", "#111111"),
                ("Teal", "#00C9A7"),
                ("Gold", "#F5B942"),
                ("Red", "#FF5470"),
            ] {
                if toggle_chip(ui, lbl, self.text_color.eq_ignore_ascii_case(hex), hex).clicked() {
                    self.text_color = hex.into();
                }
            }
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if accent_button(ui, "Apply Text").clicked() {
                let empty = self.text_draft.trim().is_empty();
                self.upsert_op(
                    EditOp::TextOverlay {
                        text: self.text_draft.trim().to_string(),
                        x: self.text_x,
                        y: self.text_y,
                        size: self.text_size,
                        color: self.text_color.clone(),
                    },
                    empty,
                    ctx,
                );
            }
            if ui.button("Remove").clicked() {
                self.text_draft.clear();
                self.upsert_op(
                    EditOp::TextOverlay {
                        text: String::new(),
                        x: 0.5,
                        y: 0.88,
                        size: 0.055,
                        color: "#FFFFFF".into(),
                    },
                    true,
                    ctx,
                );
            }
        });
    }

    fn draw_modals(&mut self, ctx: &egui::Context) {
        // Connect / Switch Engine Modal
        if self.connect_modal.open {
            let mut open = self.connect_modal.open;
            let mut switch_local = false;
            let mut switch_remote = None;
            egui::Window::new("Engine Mode & Remote Server")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.set_min_width(360.0);
                    ui.label("Run directly on local disk (native GPU + jwalk) or connect to a remote PhotoDeck headless server.");
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.label("Server URL:");
                        ui.text_edit_singleline(&mut self.connect_modal.url);
                    });
                    ui.horizontal(|ui| {
                        ui.label("Token (opt):");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.connect_modal.token)
                                .password(true)
                                .hint_text("Bearer token"),
                        );
                    });
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        if accent_button(ui, "Connect Remote").clicked() {
                            switch_remote = Some((
                                self.connect_modal.url.clone(),
                                self.connect_modal.token.clone(),
                            ));
                        }
                        if ui
                            .add_enabled(!self.backend.is_local(), egui::Button::new("Use Local Native"))
                            .clicked()
                        {
                            switch_local = true;
                        }
                    });
                });
            self.connect_modal.open = open;
            if switch_local {
                self.connect_modal.open = false;
                self.switch_to_local(ctx);
            } else if let Some((url, tok)) = switch_remote {
                self.connect_modal.open = false;
                self.switch_to_remote(url, tok, ctx);
            }
        }

        // Export Modal
        if self.export_modal.open {
            let mut open = self.export_modal.open;
            let mut run_export = false;
            let count = self.export_modal.target_ids.len();
            egui::Window::new(format!("Export {count} Photo(s)"))
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.set_min_width(380.0);
                    ui.horizontal(|ui| {
                        ui.label("Folder:");
                        ui.text_edit_singleline(&mut self.export_modal.dest_dir);
                        if ui.button("Browse…").clicked() {
                            if let Some(d) = rfd::FileDialog::new().pick_folder() {
                                self.export_modal.dest_dir = d.to_string_lossy().to_string();
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Format:");
                        for fmt in ["jpeg", "png", "webp"] {
                            ui.selectable_value(
                                &mut self.export_modal.format,
                                fmt.to_string(),
                                fmt.to_uppercase(),
                            );
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("Max px (0=orig):");
                        ui.add(egui::DragValue::new(&mut self.export_modal.max_dim).range(0..=8192));
                        ui.label("Quality:");
                        ui.add(egui::DragValue::new(&mut self.export_modal.quality).range(40..=100));
                    });
                    ui.horizontal(|ui| {
                        ui.label("Watermark:");
                        ui.text_edit_singleline(&mut self.export_modal.watermark);
                    });
                    ui.checkbox(&mut self.export_modal.sequential, "Sequential filenames (0001_...)");
                    ui.add_space(10.0);
                    if accent_button(ui, "Export Now").clicked() {
                        run_export = true;
                    }
                });
            self.export_modal.open = open;
            if run_export {
                self.export_modal.open = false;
                let params = ExportToFolderParams {
                    photo_ids: self.export_modal.target_ids.clone(),
                    dest_dir: self.export_modal.dest_dir.clone(),
                    format: self.export_modal.format.clone(),
                    max_dim: (self.export_modal.max_dim > 0).then_some(self.export_modal.max_dim),
                    quality: self.export_modal.quality,
                    watermark: if self.export_modal.watermark.trim().is_empty() {
                        None
                    } else {
                        Some(self.export_modal.watermark.trim().to_string())
                    },
                    rename_sequential: self.export_modal.sequential,
                };
                match self
                    .backend
                    .rpc_call::<_, ExportResult>("Export.toFolder", &params)
                {
                    Ok(res) => {
                        self.notify(format!(
                            "Exported {} file(s) ({} failed) to {}",
                            res.exported, res.failed, res.dest_dir
                        ));
                    }
                    Err(e) => self.notify(format!("Export failed: {e}")),
                }
            }
        }
    }

    fn draw_inline_video_stage(
        &mut self,
        ui: &mut egui::Ui,
        stage_rect: Rect,
        pad_rect: Rect,
        p: &PhotoSummary,
        ctx: &egui::Context,
    ) {
        let ctrl_h = 44.0;
        let vid_rect = Rect::from_min_max(
            pad_rect.min,
            Pos2::new(pad_rect.right(), (pad_rect.bottom() - ctrl_h).max(pad_rect.top() + 80.0)),
        );
        let painter = ui.painter_at(stage_rect);
        if let Some(err) = &self.video_player.error {
            painter.text(
                vid_rect.center() - Vec2::new(0.0, 10.0),
                Align2::CENTER_CENTER,
                format!("Inline playback error: {err}"),
                egui::FontId::proportional(13.5),
                Color32::WHITE,
            );
            painter.text(
                vid_rect.center() + Vec2::new(0.0, 12.0),
                Align2::CENTER_CENTER,
                "Use 'Play in System Player' on the right panel.",
                egui::FontId::proportional(12.0),
                MUTED,
            );
        } else if let Some(tex) = &self.video_player.texture {
            draw_fit_image(&painter, vid_rect, tex);
            let click_resp = ui.interact(vid_rect, egui::Id::new("vid_stage_click"), Sense::click());
            if click_resp.clicked() {
                self.video_player.toggle_play(ctx);
            }
        } else {
            painter.text(
                vid_rect.center(),
                Align2::CENTER_CENTER,
                format!("Starting video {}…", p.filename),
                egui::FontId::proportional(14.0),
                MUTED,
            );
        }

        // Inline playback control bar
        let bar_rect = Rect::from_min_max(
            Pos2::new(pad_rect.left(), vid_rect.bottom() + 6.0),
            pad_rect.max,
        );
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(bar_rect));
        Frame::new()
            .fill(Color32::from_rgba_unmultiplied(18, 23, 33, 235))
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(12, 6))
            .show(&mut child, |ui| {
                ui.horizontal(|ui| {
                    let play_lbl = if self.video_player.playing { "⏸ Pause" } else { "▶ Play" };
                    if accent_button(ui, play_lbl).clicked() {
                        self.video_player.toggle_play(ctx);
                    }
                    let mute_lbl = if self.video_player.muted { "🔇" } else { "🔊" };
                    if ui.button(mute_lbl).on_hover_text("Toggle audio").clicked() {
                        self.video_player.toggle_mute(ctx);
                    }
                    let dur = self
                        .video_player
                        .meta
                        .as_ref()
                        .map(|m| m.duration_sec)
                        .unwrap_or(0.0);
                    let mut pos = self.video_player.position_sec;
                    ui.label(
                        RichText::new(format!(
                            "{} / {}",
                            format_timecode(pos),
                            format_timecode(dur)
                        ))
                        .monospace()
                        .size(11.5)
                        .color(MUTED),
                    );
                    if dur > 0.1 {
                        let slider_w = (ui.available_width() - 16.0).max(80.0);
                        ui.spacing_mut().slider_width = slider_w;
                        let s = ui.add(egui::Slider::new(&mut pos, 0.0..=dur).show_value(false));
                        if s.drag_stopped() || (s.changed() && !s.dragged()) {
                            self.video_player.seek(pos, ctx);
                        }
                    }
                });
            });
    }

    fn draw_quick_view(&mut self, ctx: &egui::Context) {
        let mut close_requested = false;
        let mut open_studio_requested = false;
        let mut copy_requested = false;
        let mut nav_delta: isize = 0;

        let cur_photo = self.current_photo.clone();
        let is_video = cur_photo
            .as_ref()
            .is_some_and(|p| p.kind == MediaKind::Video)
            || self.video_player.meta.is_some()
            || self.video_player.texture.is_some();
        let filename = cur_photo
            .as_ref()
            .map(|p| p.filename.clone())
            .unwrap_or_else(|| self.quick_filename.clone());
        let idx_str = cur_photo
            .as_ref()
            .and_then(|p| self.photos.iter().position(|x| x.id == p.id))
            .map(|i| format!("{} / {}", i + 1, self.photos.len()))
            .unwrap_or_else(|| "1 / 1".into());
        let is_starred = cur_photo.as_ref().is_some_and(|p| p.starred);

        // Full-viewport dark tinted translucent backdrop
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(8, 10, 14, 214))
                    .inner_margin(Margin::same(0)),
            )
            .show(ctx, |ui| {
                let full_rect = ui.max_rect();
                let hud_safe_bottom = 88.0;
                let view_rect = Rect::from_min_max(
                    full_rect.min + Vec2::new(48.0, 28.0),
                    Pos2::new(full_rect.right() - 48.0, (full_rect.bottom() - hud_safe_bottom).max(120.0)),
                );

                // Unlimited smooth mouse-wheel zoom (no upper cap!)
                let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
                if scroll_y.abs() > 0.1 {
                    let factor = if scroll_y > 0.0 { 1.15 } else { 1.0 / 1.15 };
                    self.quick_zoom = (self.quick_zoom * factor).max(0.05);
                    if self.quick_zoom <= 1.0 {
                        self.quick_pan = Vec2::ZERO;
                    }
                }

                let mut img_rect_drawn: Option<Rect> = None;
                let active_tex = if is_video {
                    self.video_player.texture.clone()
                } else {
                    self.editor_media.main_tex.clone()
                };
                let active_err = if is_video {
                    self.video_player.error.clone()
                } else {
                    self.editor_media.error.clone()
                };

                if let Some(err) = active_err {
                    let painter = ui.painter_at(full_rect);
                    painter.text(
                        view_rect.center() - Vec2::new(0.0, 12.0),
                        Align2::CENTER_CENTER,
                        "Cannot display media",
                        egui::FontId::proportional(18.0),
                        Color32::WHITE,
                    );
                    painter.text(
                        view_rect.center() + Vec2::new(0.0, 14.0),
                        Align2::CENTER_CENTER,
                        err,
                        egui::FontId::proportional(12.5),
                        MUTED,
                    );
                } else if let Some(tex) = active_tex {
                    let base_rect = fit_rect(view_rect, tex.size_vec2());
                    let scaled_sz = base_rect.size() * self.quick_zoom;
                    let img_rect = Rect::from_center_size(
                        view_rect.center() + self.quick_pan,
                        scaled_sz,
                    );
                    img_rect_drawn = Some(img_rect);

                    let painter = ui.painter_at(full_rect);
                    painter.rect_filled(
                        img_rect.expand(4.0).translate(Vec2::new(0.0, 8.0)),
                        CornerRadius::same(6),
                        Color32::from_black_alpha(135),
                    );
                    painter.image(
                        tex.id(),
                        img_rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    painter.rect_stroke(
                        img_rect,
                        CornerRadius::same(2),
                        Stroke::new(1.0_f32, Color32::from_white_alpha(28)),
                        StrokeKind::Outside,
                    );

                    if !is_video && self.space_holding_orig {
                        draw_tag(
                            &painter,
                            Pos2::new(full_rect.center().x - 36.0, full_rect.top() + 18.0),
                            "ORIGINAL",
                        );
                    }
                } else {
                    let painter = ui.painter_at(full_rect);
                    painter.text(
                        view_rect.center(),
                        Align2::CENTER_CENTER,
                        format!("Loading {filename}…"),
                        egui::FontId::proportional(14.0),
                        Color32::from_white_alpha(200),
                    );
                    ctx.request_repaint();
                }

                let left_zone = Rect::from_center_size(
                    Pos2::new(full_rect.left() + 34.0, view_rect.center().y),
                    Vec2::new(44.0, 64.0),
                );
                let right_zone = Rect::from_center_size(
                    Pos2::new(full_rect.right() - 34.0, view_rect.center().y),
                    Vec2::new(44.0, 64.0),
                );

                let stage_sense = ui.interact(
                    Rect::from_min_max(full_rect.min, Pos2::new(full_rect.right(), full_rect.bottom() - hud_safe_bottom)),
                    egui::Id::new("qv_backdrop"),
                    Sense::click_and_drag(),
                );

                let mut hit_nav = false;
                if self.photos.len() > 1 {
                    let l_resp = ui.interact(left_zone, egui::Id::new("qv_prev"), Sense::click());
                    let r_resp = ui.interact(right_zone, egui::Id::new("qv_next"), Sense::click());
                    let painter = ui.painter_at(full_rect);
                    for (zone, resp, glyph, delta) in [
                        (left_zone, l_resp, "‹", -1isize),
                        (right_zone, r_resp, "›", 1isize),
                    ] {
                        let bg = if resp.hovered() {
                            Color32::from_rgba_unmultiplied(20, 25, 35, 220)
                        } else {
                            Color32::from_rgba_unmultiplied(20, 25, 35, 110)
                        };
                        painter.rect_filled(zone, CornerRadius::same(12), bg);
                        painter.text(
                            zone.center(),
                            Align2::CENTER_CENTER,
                            glyph,
                            egui::FontId::proportional(28.0),
                            Color32::WHITE,
                        );
                        if resp.clicked() {
                            nav_delta = delta;
                            hit_nav = true;
                        }
                    }
                }

                if stage_sense.dragged() && self.quick_zoom > 1.01 {
                    self.quick_pan += stage_sense.drag_delta();
                } else if stage_sense.double_clicked() {
                    if let Some(pos) = stage_sense.interact_pointer_pos() {
                        if img_rect_drawn.is_some_and(|r| r.contains(pos)) {
                            if self.quick_zoom > 1.1 {
                                self.quick_zoom = 1.0;
                                self.quick_pan = Vec2::ZERO;
                            } else {
                                self.quick_zoom = 2.0;
                            }
                        }
                    }
                } else if stage_sense.clicked() && !hit_nav {
                    if let Some(pos) = stage_sense.interact_pointer_pos() {
                        let on_photo = img_rect_drawn.is_some_and(|r| r.contains(pos));
                        let on_nav = self.photos.len() > 1
                            && (left_zone.contains(pos) || right_zone.contains(pos));
                        if on_photo && is_video {
                            self.video_player.toggle_play(ctx);
                        } else if !on_photo && !on_nav {
                            close_requested = true;
                        }
                    }
                }
            });

        // Floating Translucent Glass Pill HUD at bottom
        egui::Area::new(egui::Id::new("quick_view_hud"))
            .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -20.0))
            .show(ctx, |ui| {
                Frame::new()
                    .fill(Color32::from_rgba_unmultiplied(18, 23, 33, 232))
                    .stroke(Stroke::new(1.0_f32, Color32::from_white_alpha(38)))
                    .corner_radius(CornerRadius::same(14))
                    .inner_margin(Margin::symmetric(12, 7))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if ui
                                .add_enabled(self.photos.len() > 1, egui::Button::new("◀"))
                                .on_hover_text("Previous (←)")
                                .clicked()
                            {
                                nav_delta = -1;
                            }
                            ui.label(RichText::new(&idx_str).size(11.5).color(MUTED));
                            if ui
                                .add_enabled(self.photos.len() > 1, egui::Button::new("▶"))
                                .on_hover_text("Next (→)")
                                .clicked()
                            {
                                nav_delta = 1;
                            }
                            ui.separator();
                            ui.label(RichText::new(&filename).strong().size(12.5).color(Color32::WHITE));
                            ui.separator();

                            if is_video {
                                let play_lbl = if self.video_player.playing { "⏸" } else { "▶" };
                                if ui.small_button(play_lbl).on_hover_text("Play / Pause (Space)").clicked() {
                                    self.video_player.toggle_play(ctx);
                                }
                                let mute_lbl = if self.video_player.muted { "🔇" } else { "🔊" };
                                if ui.small_button(mute_lbl).on_hover_text("Mute / Unmute").clicked() {
                                    self.video_player.toggle_mute(ctx);
                                }
                                let dur = self.video_player.meta.as_ref().map(|m| m.duration_sec).unwrap_or(0.0);
                                let mut pos = self.video_player.position_sec;
                                ui.label(
                                    RichText::new(format!("{}/{}", format_timecode(pos), format_timecode(dur)))
                                        .monospace()
                                        .size(11.0)
                                        .color(MUTED),
                                );
                                if dur > 0.1 {
                                    ui.spacing_mut().slider_width = 110.0;
                                    let s = ui.add(egui::Slider::new(&mut pos, 0.0..=dur).show_value(false));
                                    if s.drag_stopped() || (s.changed() && !s.dragged()) {
                                        self.video_player.seek(pos, ctx);
                                    }
                                }
                            } else {
                                if ui.small_button("−").on_hover_text("Zoom out (-)").clicked() {
                                    self.quick_zoom = (self.quick_zoom / 1.25).max(0.05);
                                    if self.quick_zoom <= 1.0 {
                                        self.quick_pan = Vec2::ZERO;
                                    }
                                }
                                let zoom_lbl = format!("{}%", (self.quick_zoom * 100.0).round());
                                if ui.small_button(zoom_lbl).on_hover_text("Reset fit (0)").clicked() {
                                    self.quick_zoom = 1.0;
                                    self.quick_pan = Vec2::ZERO;
                                }
                                if ui.small_button("+").on_hover_text("Zoom in (unlimited)").clicked() {
                                    self.quick_zoom = (self.quick_zoom * 1.25).max(0.05);
                                }
                            }

                            if cur_photo.is_some() {
                                ui.separator();
                                if !is_video {
                                    if ui.small_button("📋 Copy").on_hover_text("Copy image to clipboard (Ctrl+C)").clicked() {
                                        copy_requested = true;
                                    }
                                    if ui.small_button("↺").on_hover_text("Rotate CCW").clicked() {
                                        self.rotate(3, ctx);
                                    }
                                    if ui.small_button("↻").on_hover_text("Rotate CW").clicked() {
                                        self.rotate(1, ctx);
                                    }
                                }
                                if toggle_chip(ui, if is_starred { "★" } else { "☆" }, is_starred, "Star (S)").clicked() {
                                    self.toggle_star(ctx);
                                }
                            }
                            ui.separator();
                            if accent_button(ui, "✎ Edit in Studio").on_hover_text("Open full PhotoDeck Studio (E)").clicked() {
                                open_studio_requested = true;
                            }
                            if ui.button("✕").on_hover_text("Close (Esc or click backdrop)").clicked() {
                                close_requested = true;
                            }
                        });
                    });
            });

        if copy_requested {
            if let Some(p) = cur_photo {
                self.copy_photo_to_clipboard(&p);
            }
        }
        if nav_delta != 0 {
            self.navigate(nav_delta, ctx);
        }
        if open_studio_requested {
            self.enter_studio_from_quick(ctx);
        } else if close_requested {
            self.video_player.clear();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn draw_toast(&mut self, ctx: &egui::Context) {
        if let Some((msg, until)) = &self.toast {
            if Instant::now() > *until {
                self.toast = None;
                return;
            }
            egui::Area::new(egui::Id::new("toast_overlay"))
                .anchor(Align2::CENTER_BOTTOM, Vec2::new(0.0, -24.0))
                .show(ctx, |ui| {
                    Frame::new()
                        .fill(ELEVATED)
                        .stroke(Stroke::new(1.0_f32, ACCENT))
                        .corner_radius(CornerRadius::same(10))
                        .inner_margin(Margin::symmetric(14, 8))
                        .show(ui, |ui| {
                            ui.label(RichText::new(msg).color(Color32::WHITE).size(12.5));
                        });
                });
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

impl eframe::App for PhotoDeckApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if self.mode == ViewMode::QuickView {
            [0.0, 0.0, 0.0, 0.0]
        } else {
            [13.0 / 255.0, 16.0 / 255.0, 22.0 / 255.0, 1.0]
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_quick_preload(ctx);
        self.poll_events(ctx);
        if self.mode != ViewMode::QuickView {
            self.thumbs.poll(ctx);
        }
        self.editor_media.poll(ctx);
        self.video_player.poll(ctx);
        self.handle_shortcuts(ctx);

        if self.mode == ViewMode::QuickView {
            self.draw_quick_view(ctx);
            self.draw_toast(ctx);
            return;
        }

        self.draw_topbar(ctx);
        self.draw_health_banner(ctx);
        match self.mode {
            ViewMode::Library => self.draw_library(ctx),
            ViewMode::Editor => self.draw_editor(ctx),
            ViewMode::QuickView => {}
        }
        self.draw_modals(ctx);
        self.draw_toast(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.video_player.clear();
        self.backend.shutdown();
    }
}

fn apply_studio_visuals(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = SURFACE;
    visuals.window_fill = SURFACE;
    visuals.extreme_bg_color = BG_DARK;
    visuals.faint_bg_color = ELEVATED;
    visuals.widgets.noninteractive.bg_fill = SURFACE;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    visuals.widgets.inactive.bg_fill = ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(7);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(38, 48, 66);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(7);
    visuals.widgets.active.bg_fill = Color32::from_rgba_unmultiplied(0, 201, 167, 45);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(0, 201, 167, 50);
    visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    ctx.set_visuals(visuals);
}

fn accent_button(ui: &mut egui::Ui, label: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(label).color(Color32::from_rgb(6, 21, 19)).strong())
            .fill(ACCENT)
            .stroke(Stroke::new(1.0_f32, ACCENT))
            .corner_radius(CornerRadius::same(7)),
    )
}

fn toggle_chip(ui: &mut egui::Ui, label: &str, active: bool, tip: &str) -> egui::Response {
    let btn = if active {
        egui::Button::new(RichText::new(label).color(ACCENT).strong())
            .fill(Color32::from_rgba_unmultiplied(0, 201, 167, 36))
            .stroke(Stroke::new(1.0_f32, ACCENT))
            .corner_radius(CornerRadius::same(7))
    } else {
        egui::Button::new(label)
            .fill(ELEVATED)
            .stroke(Stroke::new(1.0_f32, BORDER))
            .corner_radius(CornerRadius::same(7))
    };
    ui.add(btn).on_hover_text(tip)
}

fn folder_row(ui: &mut egui::Ui, name: &str, count: usize, active: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 28.0), Sense::click());
    let bg = if active {
        Color32::from_rgba_unmultiplied(0, 201, 167, 34)
    } else if resp.hovered() {
        Color32::from_rgba_unmultiplied(255, 255, 255, 14)
    } else {
        Color32::TRANSPARENT
    };
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, CornerRadius::same(7), bg);
    painter.text(
        Pos2::new(rect.left() + 8.0, rect.center().y),
        Align2::LEFT_CENTER,
        name,
        egui::FontId::proportional(12.5),
        if active { ACCENT } else { TEXT },
    );
    painter.text(
        Pos2::new(rect.right() - 8.0, rect.center().y),
        Align2::RIGHT_CENTER,
        count.to_string(),
        egui::FontId::proportional(11.0),
        MUTED,
    );
    resp
}

fn fit_rect(container: Rect, img_size: Vec2) -> Rect {
    if img_size.x <= 0.0 || img_size.y <= 0.0 {
        return container;
    }
    let scale = (container.width() / img_size.x)
        .min(container.height() / img_size.y)
        .min(1.0);
    let sz = img_size * scale;
    Rect::from_center_size(container.center(), sz)
}

fn draw_fit_image(painter: &egui::Painter, container: Rect, tex: &egui::TextureHandle) {
    let dst = fit_rect(container, tex.size_vec2());
    painter.image(
        tex.id(),
        dst,
        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
        Color32::WHITE,
    );
}

fn draw_cover_image(painter: &egui::Painter, dst: Rect, tex: &egui::TextureHandle, rounding: f32) {
    let ts = tex.size_vec2();
    if ts.x <= 0.0 || ts.y <= 0.0 {
        return;
    }
    let dst_aspect = dst.width() / dst.height().max(1.0);
    let src_aspect = ts.x / ts.y;
    let uv = if src_aspect > dst_aspect {
        let keep = dst_aspect / src_aspect;
        let pad = (1.0 - keep) * 0.5;
        Rect::from_min_max(Pos2::new(pad, 0.0), Pos2::new(1.0 - pad, 1.0))
    } else {
        let keep = src_aspect / dst_aspect;
        let pad = (1.0 - keep) * 0.5;
        Rect::from_min_max(Pos2::new(0.0, pad), Pos2::new(1.0, 1.0 - pad))
    };
    let _ = rounding;
    painter.image(tex.id(), dst, uv, Color32::WHITE);
}

fn draw_badge(
    painter: &egui::Painter,
    right_x: f32,
    top_y: f32,
    text: &str,
    fg: Color32,
    bg: Color32,
) -> f32 {
    let w = (text.len() as f32 * 6.8 + 10.0).max(20.0);
    let rect = Rect::from_min_size(Pos2::new(right_x - w, top_y), Vec2::new(w, 18.0));
    painter.rect_filled(rect, CornerRadius::same(5), bg);
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(10.0),
        fg,
    );
    rect.left() - 4.0
}

fn draw_tag(painter: &egui::Painter, pos: Pos2, text: &str) {
    let w = (text.len() as f32 * 7.0 + 18.0).max(60.0);
    let rect = Rect::from_min_size(pos, Vec2::new(w, 22.0));
    painter.rect_filled(rect, CornerRadius::same(11), Color32::from_black_alpha(190));
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional(11.0),
        STAR,
    );
}

fn draw_histogram(ui: &mut egui::Ui, hist: &photodeck_proto::Histogram) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 74.0), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, CornerRadius::same(6), BG_DARK);
    let max_v = (2..254)
        .flat_map(|i| [hist.r[i], hist.g[i], hist.b[i]])
        .max()
        .unwrap_or(1)
        .max(1) as f32;

    let draw_ch = |bins: &[u32], color: Color32| {
        let mut pts = Vec::with_capacity(256);
        for (i, &v) in bins.iter().enumerate() {
            let x = rect.left() + (i as f32 / 255.0) * rect.width();
            let h = ((v as f32 / max_v).min(1.0)) * (rect.height() - 6.0);
            pts.push(Pos2::new(x, rect.bottom() - h));
        }
        painter.add(egui::Shape::line(pts, Stroke::new(1.2_f32, color)));
    };
    draw_ch(&hist.r, Color32::from_rgba_unmultiplied(255, 84, 112, 190));
    draw_ch(&hist.g, Color32::from_rgba_unmultiplied(0, 201, 167, 190));
    draw_ch(&hist.b, Color32::from_rgba_unmultiplied(56, 189, 248, 190));
}

fn meta_row(ui: &mut egui::Ui, k: &str, v: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(k).size(11.5).color(MUTED));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new(v).size(11.5).color(TEXT));
        });
    });
}

fn format_op(op: &EditOp) -> String {
    match op {
        EditOp::Rotate { turns } => format!("Rotate {}°", turns * 90),
        EditOp::Crop { .. } => "Crop".into(),
        EditOp::Straighten { angle_deg } => format!("Tilt {angle_deg:.1}°"),
        EditOp::FeelingLucky => "Lucky".into(),
        EditOp::AutoContrast => "Contrast".into(),
        EditOp::AutoColor => "Color".into(),
        EditOp::Tuning { .. } => "Tone".into(),
        EditOp::Bw => "B&W".into(),
        EditOp::Sepia => "Sepia".into(),
        EditOp::Warmify => "Warmify".into(),
        EditOp::Saturation { amount } => format!("Sat {}%", (amount * 100.0).round()),
        EditOp::Sharpen { amount } => format!("Sharp {amount:.1}"),
        EditOp::Vignette { strength, .. } => format!("Vig {}%", (strength * 100.0).round()),
        EditOp::Invert => "Invert".into(),
        EditOp::Clarity { amount } => format!("Clarity {}%", (amount * 100.0).round()),
        EditOp::FilteredBw { hue_deg } => format!("Filter B&W {}°", hue_deg.round()),
        EditOp::GraduatedTint { strength, .. } => format!("Grad Tint {}%", (strength * 100.0).round()),
        EditOp::FocalBw { .. } => "Focal B&W".into(),
        EditOp::SoftFocus { amount, .. } => format!("Soft Focus {}%", (amount * 100.0).round()),
        EditOp::TextOverlay { .. } => "Text".into(),
        EditOp::Retouch { strokes } => format!("Retouch ({})", strokes.len()),
        EditOp::RedEye { spots } => format!("Red Eye ({})", spots.len()),
        EditOp::VideoTrim { start_sec, .. } => format!("Trim {start_sec:.1}s"),
    }
}

fn format_bytes(n: u64) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1_048_576 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{:.2} MB", n as f64 / 1_048_576.0)
    }
}

fn default_export_dir() -> String {
    let base = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."));
    base.join("Pictures")
        .join("PhotoDeck-Exports")
        .to_string_lossy()
        .to_string()
}
