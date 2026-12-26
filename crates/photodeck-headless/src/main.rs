mod cache;
mod db;
mod health;
mod library;
mod rpc;
mod video;
mod watcher;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{Path, Query, Request, State, WebSocketUpgrade};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use photodeck_proto::RpcRequest;
use serde::Deserialize;
use tokio::sync::broadcast;
use tower::ServiceExt;
use tower_http::cors::CorsLayer;
use tower_http::services::{ServeDir, ServeFile};

use crate::cache::MediaCache;
use crate::db::IndexDb;
use crate::health::HealthTracker;
use crate::library::Library;
use crate::rpc::{dispatch_rpc, AppState};
use crate::watcher::WatcherHandle;

const EMBEDDED_INDEX_HTML: &str = include_str!("../../../ui/web/index.html");
const EMBEDDED_PHOTODECK_MJS: &str = include_str!("../../../ui/web/photodeck.mjs");
const EMBEDDED_TRANSPORT_MJS: &str = include_str!("../../../ui/web/transport.mjs");
const EMBEDDED_WEB_ENGINE_MJS: &str = include_str!("../../../ui/web/web-engine.mjs");
const VENDOR_LIT_INDEX: &str = include_str!("../../../ui/web/vendor/lit/index.js");
const VENDOR_LIT_HTML: &str = include_str!("../../../ui/web/vendor/lit-html/lit-html.js");
const VENDOR_LIT_IS_SERVER: &str = include_str!("../../../ui/web/vendor/lit-html/is-server.js");
const VENDOR_LIT_ELEMENT: &str = include_str!("../../../ui/web/vendor/lit-element/lit-element.js");
const VENDOR_REACTIVE_EL: &str =
    include_str!("../../../ui/web/vendor/reactive-element/reactive-element.js");
const VENDOR_CSS_TAG: &str = include_str!("../../../ui/web/vendor/reactive-element/css-tag.js");

#[derive(Parser, Debug)]
#[command(
    name = "photodeck-headless",
    about = "Headless photo library & non-destructive editing engine with JSON-RPC/WebSocket API and embedded browser-tab UI"
)]
struct Cli {
    /// Interface address to bind (use 0.0.0.0 on a LAN media server)
    #[arg(long, default_value = "127.0.0.1")]
    bind: String,

    /// Port to listen on
    #[arg(short, long, default_value_t = 4390)]
    port: u16,

    /// Directory for cached thumbnails & previews
    #[arg(long)]
    cache_dir: Option<PathBuf>,

    /// Path to persistent SQLite index database
    #[arg(long)]
    db_path: Option<PathBuf>,

    /// Optional external UI assets directory override (defaults to embedded single-binary UI)
    #[arg(long)]
    ui_dir: Option<PathBuf>,

    /// Max decoded editor base images kept in RAM LRU (use 2-4 on low-RAM potato servers)
    #[arg(long, default_value_t = 12)]
    max_ram_bases: usize,

    /// Max preview long edge in pixels (use 1280 on low-RAM devices, 1600-2048 on desktop)
    #[arg(long, default_value_t = 1600)]
    preview_px: u32,

    /// Disable low-priority background thumbnail pre-warming
    #[arg(long, default_value_t = false)]
    no_prewarm: bool,

    /// Root photo folders to scan and watch on startup
    roots: Vec<PathBuf>,
}

#[derive(Deserialize)]
struct SizeQuery {
    w: Option<u32>,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "photodeck_headless=info,warn".into()),
        )
        .init();

    let cli = Cli::parse();

    let base_cache_root = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("photodeck");

    let cache_dir = cli.cache_dir.unwrap_or_else(|| base_cache_root.join("thumbs"));
    let db_path = cli.db_path.unwrap_or_else(|| base_cache_root.join("index.db"));

    let db = Arc::new(IndexDb::open(&db_path).expect("failed to open sqlite index"));
    let library = Arc::new(Library::new(db));
    let health = Arc::new(HealthTracker::new());
    let cache = Arc::new(
        MediaCache::new(cache_dir.clone(), cli.max_ram_bases, cli.preview_px)
            .expect("failed to init cache dir"),
    );
    let (events_tx, _) = broadcast::channel(256);
    let watcher = Arc::new(WatcherHandle::start(library.clone(), events_tx.clone()));

    for root in &cli.roots {
        match library.add_root(root.clone()) {
            Ok(canon) => {
                if let Err(e) = watcher.watch_dir(&canon) {
                    tracing::warn!("failed to watch {}: {e}", canon.display());
                }
            }
            Err(e) => tracing::error!("{e}"),
        }
    }

    if !cli.roots.is_empty() {
        let lib = library.clone();
        let progress = tokio::task::spawn_blocking(move || lib.rescan_all())
            .await
            .unwrap();
        tracing::info!(
            "initial scan: {} items in {} folders ({} ms)",
            progress.photos_found,
            progress.folders_found,
            progress.elapsed_ms
        );
        if !cli.no_prewarm {
            cache.spawn_prewarm(library.clone(), health.clone(), events_tx.clone());
        }
    }

    let state = Arc::new(AppState {
        library,
        cache,
        health,
        events: events_tx,
        watcher,
        prewarm_enabled: !cli.no_prewarm,
    });

    let mut app = Router::new()
        .route("/ws", get(ws_handler))
        .route("/api/rpc", post(http_rpc_handler))
        .route("/api/thumb/{id}", get(thumb_handler))
        .route("/api/preview/{id}", get(preview_handler))
        .route("/api/original/{id}", get(original_handler))
        .route("/api/media/{id}", get(raw_media_handler))
        .route("/api/histogram/{id}", get(histogram_handler))
        .layer(CorsLayer::permissive())
        .with_state(state);

    if let Some(ui_dir) = cli.ui_dir.filter(|p| p.is_dir()) {
        tracing::info!("serving browser-tab UI from disk: {}", ui_dir.display());
        app = app.fallback_service(ServeDir::new(ui_dir));
    } else {
        tracing::info!("serving embedded single-binary Lit browser-tab UI");
        app = app
            .route("/", get(|| serve_static("text/html; charset=utf-8", EMBEDDED_INDEX_HTML)))
            .route("/index.html", get(|| serve_static("text/html; charset=utf-8", EMBEDDED_INDEX_HTML)))
            .route("/photodeck.mjs", get(|| serve_static("text/javascript; charset=utf-8", EMBEDDED_PHOTODECK_MJS)))
            .route("/transport.mjs", get(|| serve_static("text/javascript; charset=utf-8", EMBEDDED_TRANSPORT_MJS)))
            .route("/web-engine.mjs", get(|| serve_static("text/javascript; charset=utf-8", EMBEDDED_WEB_ENGINE_MJS)))
            .route("/vendor/lit/index.js", get(|| serve_static("text/javascript; charset=utf-8", VENDOR_LIT_INDEX)))
            .route("/vendor/lit-html/lit-html.js", get(|| serve_static("text/javascript; charset=utf-8", VENDOR_LIT_HTML)))
            .route("/vendor/lit-html/is-server.js", get(|| serve_static("text/javascript; charset=utf-8", VENDOR_LIT_IS_SERVER)))
            .route("/vendor/lit-element/lit-element.js", get(|| serve_static("text/javascript; charset=utf-8", VENDOR_LIT_ELEMENT)))
            .route("/vendor/reactive-element/reactive-element.js", get(|| serve_static("text/javascript; charset=utf-8", VENDOR_REACTIVE_EL)))
            .route("/vendor/reactive-element/css-tag.js", get(|| serve_static("text/javascript; charset=utf-8", VENDOR_CSS_TAG)));
    }

    let addr: SocketAddr = format!("{}:{}", cli.bind, cli.port)
        .parse()
        .expect("invalid bind address");
    tracing::info!("photodeck-headless listening on http://{addr}");
    tracing::info!("  RPC WebSocket : ws://{addr}/ws");
    tracing::info!("  RPC HTTP POST : http://{addr}/api/rpc");
    tracing::info!("  SQLite Index  : {}", db_path.display());
    tracing::info!("  Thumb Cache   : {}", cache_dir.display());

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("failed to bind TCP listener");
    axum::serve(listener, app).await.expect("server error");
}

async fn serve_static(content_type: &'static str, body: &'static str) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, content_type)], body)
}

async fn http_rpc_handler(
    State(state): State<Arc<AppState>>,
    Json(req): Json<RpcRequest>,
) -> impl IntoResponse {
    let resp = dispatch_rpc(state, req).await;
    Json(resp)
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: Arc<AppState>) {
    let (mut sender, mut receiver) = socket.split();
    let mut events_rx = state.events.subscribe();
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<String>(128);

    let writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(msg) = out_rx.recv() => {
                    if sender.send(Message::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
                Ok(ev) = events_rx.recv() => {
                    if let Ok(txt) = serde_json::to_string(&ev) {
                        if sender.send(Message::Text(txt.into())).await.is_err() {
                            break;
                        }
                    }
                }
                else => break,
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        if let Message::Text(text) = msg {
            let parsed: Result<RpcRequest, _> = serde_json::from_str(&text);
            match parsed {
                Ok(req) => {
                    let st = state.clone();
                    let tx = out_tx.clone();
                    tokio::spawn(async move {
                        let resp = dispatch_rpc(st, req).await;
                        if let Ok(json) = serde_json::to_string(&resp) {
                            let _ = tx.send(json).await;
                        }
                    });
                }
                Err(e) => {
                    let err_resp =
                        photodeck_proto::RpcResponse::err(0, -32700, format!("parse error: {e}"));
                    if let Ok(json) = serde_json::to_string(&err_resp) {
                        let _ = out_tx.send(json).await;
                    }
                }
            }
        }
    }

    writer.abort();
}

/// Stream original media files with full HTTP Range (206 Partial Content) support for `<video>`.
async fn raw_media_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    req: Request,
) -> impl IntoResponse {
    let Some(photo) = state.library.get_photo(&id) else {
        return (StatusCode::NOT_FOUND, "media not found").into_response();
    };
    match ServeFile::new(&photo.path).oneshot(req).await {
        Ok(resp) => resp.into_response(),
        Err(never) => match never {},
    }
}

async fn thumb_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<SizeQuery>,
) -> impl IntoResponse {
    let max_dim = q.w.unwrap_or(320).clamp(64, 1024);
    serve_rendered(state, id, max_dim, true, 80, true, true).await
}

async fn preview_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<SizeQuery>,
) -> impl IntoResponse {
    let max_dim = q.w.unwrap_or(1600).clamp(256, 4096);
    serve_rendered(state, id, max_dim, true, 88, false, false).await
}

async fn original_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Query(q): Query<SizeQuery>,
) -> impl IntoResponse {
    let max_dim = q.w.unwrap_or(1600).clamp(256, 4096);
    serve_rendered(state, id, max_dim, false, 88, false, false).await
}

async fn serve_rendered(
    state: Arc<AppState>,
    id: String,
    max_dim: u32,
    edited: bool,
    quality: u8,
    use_disk_cache: bool,
    fallback_placeholder: bool,
) -> impl IntoResponse {
    let Some(photo) = state.library.get_photo(&id) else {
        return (StatusCode::NOT_FOUND, "photo not found").into_response();
    };
    let etag = format!(
        "\"{}-{}-{}-{}\"",
        photo.id, photo.mtime, photo.edit_hash, max_dim
    );
    let pid = photo.id.clone();
    let fname = photo.filename.clone();
    let pstr = photo.path.to_string_lossy().to_string();
    let cache = state.cache.clone();
    let lib = state.library.clone();
    let sem = cache.decode_semaphore();
    let _permit = sem.acquire_owned().await.ok();

    let res = tokio::task::spawn_blocking(move || {
        cache.get_or_render_jpeg(&lib, &photo, max_dim, edited, quality, use_disk_cache)
    })
    .await;

    match res {
        Ok(Ok(bytes)) => {
            state.health.record_ok(&pid);
            (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "image/jpeg".to_string()),
                    (header::ETAG, etag),
                    (
                        header::CACHE_CONTROL,
                        "public, max-age=31536000, immutable".to_string(),
                    ),
                ],
                bytes,
            )
                .into_response()
        }
        Ok(Err(e)) => {
            tracing::debug!("cannot read '{}': {e}", fname);
            if let Some(report) = state.health.record_failure(&pid, &fname, &pstr, &e) {
                state.emit("Library.health", report);
            }
            if fallback_placeholder {
                let ph = photodeck_core::pipeline::render_unreadable_placeholder_jpeg(max_dim);
                (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, "image/jpeg".to_string()),
                        (header::CACHE_CONTROL, "no-store".to_string()),
                    ],
                    ph,
                )
                    .into_response()
            } else {
                (StatusCode::UNPROCESSABLE_ENTITY, format!("Cannot read file: {e}")).into_response()
            }
        }
        Err(e) => {
            let msg = e.to_string();
            if let Some(report) = state.health.record_failure(&pid, &fname, &pstr, &msg) {
                state.emit("Library.health", report);
            }
            (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response()
        }
    }
}

async fn histogram_handler(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let Some(photo) = state.library.get_photo(&id) else {
        return (StatusCode::NOT_FOUND, "photo not found").into_response();
    };
    let cache = state.cache.clone();
    let lib = state.library.clone();
    match tokio::task::spawn_blocking(move || cache.compute_photo_histogram(&lib, &photo)).await {
        Ok(Ok(hist)) => Json(hist).into_response(),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}
