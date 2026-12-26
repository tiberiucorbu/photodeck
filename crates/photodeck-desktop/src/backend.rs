use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use image::RgbaImage;
use photodeck_headless::cache::MediaCache;
use photodeck_headless::db::IndexDb;
use photodeck_headless::health::HealthTracker;
use photodeck_headless::library::Library;
use photodeck_headless::rpc::{dispatch_rpc, AppState};
use photodeck_headless::watcher::WatcherHandle;
use photodeck_proto::{
    HealthReport, Histogram, PhotoSummary, RpcEvent, RpcRequest, RpcResponse,
};
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::broadcast;

#[derive(Debug, Clone)]
pub enum BackendEvent {
    LibraryChanged,
    PhotoUpdated(PhotoSummary),
    Health(HealthReport),
    Connection(bool),
}

pub struct LocalConfig {
    pub roots: Vec<PathBuf>,
    pub cache_dir: PathBuf,
    pub db_path: PathBuf,
    pub max_ram_bases: usize,
    pub preview_px: u32,
    pub prewarm: bool,
}

#[derive(Clone)]
pub enum DesktopBackend {
    Local(Arc<LocalBackend>),
    Remote(Arc<RemoteBackend>),
}

pub struct LocalBackend {
    pub rt: Arc<tokio::runtime::Runtime>,
    pub state: Arc<AppState>,
    next_id: AtomicU64,
    shutdown: Arc<AtomicBool>,
}

pub struct RemoteBackend {
    pub base_url: String,
    pub token: String,
    agent: ureq::Agent,
    next_id: AtomicU64,
    shutdown: Arc<AtomicBool>,
}

impl DesktopBackend {
    pub fn new_local(
        cfg: LocalConfig,
        event_tx: mpsc::Sender<BackendEvent>,
        repaint_ctx: eframe::egui::Context,
    ) -> Result<Self, String> {
        let rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_name("photodeck-local")
                .build()
                .map_err(|e| format!("failed to start runtime: {e}"))?,
        );

        let db = Arc::new(IndexDb::open(&cfg.db_path)?);
        let library = Arc::new(Library::new(db));
        let cache = Arc::new(MediaCache::new(
            cfg.cache_dir,
            cfg.max_ram_bases,
            cfg.preview_px,
        )?);
        let health = Arc::new(HealthTracker::new());
        let (events, _) = broadcast::channel::<RpcEvent>(256);

        let _rt_guard = rt.enter();
        let watcher = Arc::new(WatcherHandle::start(library.clone(), events.clone()));

        for r in &cfg.roots {
            if let Ok(canon) = library.add_root(r.clone()) {
                let _ = watcher.watch_dir(&canon);
            }
        }

        let state = Arc::new(AppState {
            library: library.clone(),
            cache: cache.clone(),
            health: health.clone(),
            events: events.clone(),
            watcher,
            prewarm_enabled: cfg.prewarm,
        });

        let shutdown = Arc::new(AtomicBool::new(false));

        // Forward broadcast RpcEvents to UI mpsc channel
        let mut rx = events.subscribe();
        let ev_tx = event_tx.clone();
        let ctx_clone = repaint_ctx.clone();
        let shut_clone = shutdown.clone();
        rt.spawn(async move {
            while !shut_clone.load(Ordering::Relaxed) {
                match rx.recv().await {
                    Ok(ev) => {
                        let mapped = match ev.event.as_str() {
                            "Library.changed" => Some(BackendEvent::LibraryChanged),
                            "Photo.updated" => {
                                serde_json::from_value::<PhotoSummary>(ev.params)
                                    .ok()
                                    .map(BackendEvent::PhotoUpdated)
                            }
                            "Library.health" => {
                                serde_json::from_value::<HealthReport>(ev.params)
                                    .ok()
                                    .map(BackendEvent::Health)
                            }
                            _ => None,
                        };
                        if let Some(m) = mapped {
                            let _ = ev_tx.send(m);
                            ctx_clone.request_repaint();
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let _ = ev_tx.send(BackendEvent::LibraryChanged);
                        ctx_clone.request_repaint();
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        // Perform initial scan off the UI thread so window opens instantaneously
        if !cfg.roots.is_empty() {
            let st_scan = state.clone();
            let ev_tx_scan = event_tx;
            let ctx_scan = repaint_ctx;
            rt.spawn_blocking(move || {
                let progress = st_scan.library.rescan_all();
                tracing::info!(
                    "initial local scan: {} items in {} folders ({} ms)",
                    progress.photos_found,
                    progress.folders_found,
                    progress.elapsed_ms
                );
                let _ = ev_tx_scan.send(BackendEvent::LibraryChanged);
                ctx_scan.request_repaint();
                if st_scan.prewarm_enabled {
                    st_scan.cache.spawn_prewarm(
                        st_scan.library.clone(),
                        st_scan.health.clone(),
                        st_scan.events.clone(),
                    );
                }
            });
        }

        Ok(DesktopBackend::Local(Arc::new(LocalBackend {
            rt,
            state,
            next_id: AtomicU64::new(1),
            shutdown,
        })))
    }

    pub fn new_remote(
        base_url: String,
        token: String,
        event_tx: mpsc::Sender<BackendEvent>,
        repaint_ctx: eframe::egui::Context,
    ) -> Self {
        let base_url = base_url.trim().trim_end_matches('/').to_string();
        let token = token.trim().to_string();
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout_read(Duration::from_secs(30))
            .build();
        let shutdown = Arc::new(AtomicBool::new(false));

        // Background SSE subscriber thread for live remote events
        let sse_url = format!("{base_url}/api/events");
        let sse_tok = token.clone();
        let shut = shutdown.clone();
        std::thread::Builder::new()
            .name("photodeck-sse".into())
            .spawn(move || {
                let sse_agent = ureq::AgentBuilder::new()
                    .timeout_connect(Duration::from_secs(5))
                    .build();
                while !shut.load(Ordering::Relaxed) {
                    let mut req = sse_agent
                        .get(&sse_url)
                        .set("Accept", "text/event-stream");
                    if !sse_tok.is_empty() {
                        req = req.set("Authorization", &format!("Bearer {sse_tok}"));
                    }
                    match req.call() {
                        Ok(resp) => {
                            let _ = event_tx.send(BackendEvent::Connection(true));
                            repaint_ctx.request_repaint();
                            let reader = BufReader::new(resp.into_reader());
                            let mut cur_event = String::new();
                            for line in reader.lines() {
                                if shut.load(Ordering::Relaxed) {
                                    break;
                                }
                                let Ok(line) = line else { break };
                                if let Some(ev) = line.strip_prefix("event:") {
                                    cur_event = ev.trim().to_string();
                                } else if let Some(data) = line.strip_prefix("data:") {
                                    let payload = data.trim();
                                    let mapped = match cur_event.as_str() {
                                        "Library.changed" => Some(BackendEvent::LibraryChanged),
                                        "Photo.updated" => {
                                            serde_json::from_str::<PhotoSummary>(payload)
                                                .ok()
                                                .map(BackendEvent::PhotoUpdated)
                                        }
                                        "Library.health" => {
                                            serde_json::from_str::<HealthReport>(payload)
                                                .ok()
                                                .map(BackendEvent::Health)
                                        }
                                        _ => None,
                                    };
                                    if let Some(m) = mapped {
                                        let _ = event_tx.send(m);
                                        repaint_ctx.request_repaint();
                                    }
                                } else if line.is_empty() {
                                    cur_event.clear();
                                }
                            }
                        }
                        Err(_) => {
                            let _ = event_tx.send(BackendEvent::Connection(false));
                            repaint_ctx.request_repaint();
                        }
                    }
                    if !shut.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_secs(2));
                    }
                }
            })
            .ok();

        DesktopBackend::Remote(Arc::new(RemoteBackend {
            base_url,
            token,
            agent,
            next_id: AtomicU64::new(1),
            shutdown,
        }))
    }

    pub fn shutdown(&self) {
        match self {
            DesktopBackend::Local(l) => l.shutdown.store(true, Ordering::Relaxed),
            DesktopBackend::Remote(r) => r.shutdown.store(true, Ordering::Relaxed),
        }
    }

    pub fn mode_label(&self) -> String {
        match self {
            DesktopBackend::Local(_) => "Local Native".to_string(),
            DesktopBackend::Remote(r) => format!("Remote ({})", r.base_url),
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, DesktopBackend::Local(_))
    }

    pub fn rpc_call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<R, String> {
        let params_val =
            serde_json::to_value(params).map_err(|e| format!("serialize error: {e}"))?;
        let resp: RpcResponse = match self {
            DesktopBackend::Local(local) => {
                let id = local.next_id.fetch_add(1, Ordering::Relaxed);
                let req = RpcRequest {
                    id,
                    method: method.to_string(),
                    params: params_val,
                };
                local
                    .rt
                    .block_on(dispatch_rpc(local.state.clone(), req))
            }
            DesktopBackend::Remote(remote) => {
                let id = remote.next_id.fetch_add(1, Ordering::Relaxed);
                let url = format!("{}/api/rpc", remote.base_url);
                let mut req = remote
                    .agent
                    .post(&url)
                    .set("Content-Type", "application/json");
                if !remote.token.is_empty() {
                    req = req.set("Authorization", &format!("Bearer {}", remote.token));
                }
                let body = serde_json::json!({
                    "id": id,
                    "method": method,
                    "params": params_val,
                });
                let http_resp = req
                    .send_json(body)
                    .map_err(|e| format!("remote RPC failed: {e}"))?;
                http_resp
                    .into_json::<RpcResponse>()
                    .map_err(|e| format!("invalid RPC JSON: {e}"))?
            }
        };

        if let Some(err) = resp.error {
            return Err(err.message);
        }
        let val = resp.result.unwrap_or(serde_json::Value::Null);
        serde_json::from_value(val).map_err(|e| format!("RPC decode failed: {e}"))
    }

    pub fn load_thumb_rgba(&self, photo: &PhotoSummary, max_dim: u32) -> Result<RgbaImage, String> {
        match self {
            DesktopBackend::Local(local) => {
                let Some(rec) = local.state.library.get_photo(&photo.id) else {
                    return Err("photo not found".into());
                };
                let res = local.state.cache.get_or_render_rgba(
                    &local.state.library,
                    &rec,
                    max_dim,
                    true,
                    true,
                );
                match res {
                    Ok(img) => {
                        local.state.health.record_ok(&rec.id);
                        Ok(img)
                    }
                    Err(e) => {
                        if let Some(report) = local.state.health.record_failure(
                            &rec.id,
                            &rec.filename,
                            &rec.path.to_string_lossy(),
                            &e,
                        ) {
                            local.state.emit("Library.health", report);
                        }
                        Err(e)
                    }
                }
            }
            DesktopBackend::Remote(remote) => {
                let url = format!(
                    "{}/api/thumb/{}?w={}&h={}&m={}",
                    remote.base_url, photo.id, max_dim, photo.edit_hash, photo.mtime
                );
                remote.fetch_rgba(&url)
            }
        }
    }

    pub fn load_preview_rgba(
        &self,
        photo: &PhotoSummary,
        original: bool,
        max_dim: u32,
    ) -> Result<RgbaImage, String> {
        match self {
            DesktopBackend::Local(local) => {
                let Some(rec) = local.state.library.get_photo(&photo.id) else {
                    return Err("photo not found".into());
                };
                let res = local.state.cache.get_or_render_rgba(
                    &local.state.library,
                    &rec,
                    max_dim,
                    !original,
                    false,
                );
                match res {
                    Ok(img) => {
                        local.state.health.record_ok(&rec.id);
                        Ok(img)
                    }
                    Err(e) => {
                        if let Some(report) = local.state.health.record_failure(
                            &rec.id,
                            &rec.filename,
                            &rec.path.to_string_lossy(),
                            &e,
                        ) {
                            local.state.emit("Library.health", report);
                        }
                        Err(e)
                    }
                }
            }
            DesktopBackend::Remote(remote) => {
                let ep = if original { "original" } else { "preview" };
                let url = format!(
                    "{}/api/{}/{}?w={}&h={}&m={}",
                    remote.base_url, ep, photo.id, max_dim, photo.edit_hash, photo.mtime
                );
                remote.fetch_rgba(&url)
            }
        }
    }

    pub fn load_histogram(&self, photo: &PhotoSummary) -> Option<Histogram> {
        match self {
            DesktopBackend::Local(local) => {
                let rec = local.state.library.get_photo(&photo.id)?;
                local
                    .state
                    .cache
                    .compute_photo_histogram(&local.state.library, &rec)
                    .ok()
            }
            DesktopBackend::Remote(remote) => {
                let url = format!(
                    "{}/api/histogram/{}?h={}",
                    remote.base_url, photo.id, photo.edit_hash
                );
                let mut req = remote.agent.get(&url);
                if !remote.token.is_empty() {
                    req = req.set("Authorization", &format!("Bearer {}", remote.token));
                }
                req.call().ok()?.into_json::<Histogram>().ok()
            }
        }
    }

    /// Return a playable file path (local) or HTTP media URL (remote) for inline video playback.
    pub fn media_source(&self, photo: &PhotoSummary) -> Option<String> {
        match self {
            DesktopBackend::Local(local) => local
                .state
                .library
                .get_photo(&photo.id)
                .map(|rec| rec.path.to_string_lossy().to_string()),
            DesktopBackend::Remote(remote) => {
                Some(format!("{}/api/media/{}", remote.base_url, photo.id))
            }
        }
    }

    /// Open a local video file in the system's native media player (or print URL for remote).
    pub fn open_media_externally(&self, photo: &PhotoSummary) -> Result<(), String> {
        let target = self
            .media_source(photo)
            .ok_or_else(|| "file not found".to_string())?;
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("open")
                .arg(&target)
                .spawn()
                .map_err(|e| format!("failed to launch player: {e}"))?;
        }
        #[cfg(target_os = "windows")]
        {
            std::process::Command::new("cmd")
                .args(["/C", "start", "", &target])
                .spawn()
                .map_err(|e| format!("failed to launch player: {e}"))?;
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            std::process::Command::new("xdg-open")
                .arg(&target)
                .spawn()
                .map_err(|e| format!("failed to launch player: {e}"))?;
        }
        Ok(())
    }
}

impl RemoteBackend {
    fn fetch_rgba(&self, url: &str) -> Result<RgbaImage, String> {
        let mut req = self.agent.get(url);
        if !self.token.is_empty() {
            req = req.set("Authorization", &format!("Bearer {}", self.token));
        }
        let resp = req
            .call()
            .map_err(|e| format!("HTTP image fetch failed: {e}"))?;
        let mut bytes = Vec::with_capacity(65536);
        use std::io::Read;
        resp.into_reader()
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read image bytes failed: {e}"))?;
        image::load_from_memory(&bytes)
            .map(|img| img.to_rgba8())
            .map_err(|e| format!("decode image bytes failed: {e}"))
    }
}
