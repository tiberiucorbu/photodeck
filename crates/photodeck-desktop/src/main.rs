mod app;
mod backend;
mod textures;

use std::path::PathBuf;

use clap::Parser;
use eframe::egui;

use crate::app::PhotoDeckApp;
use crate::backend::LocalConfig;

#[derive(Parser, Debug)]
#[command(
    name = "photodeck-desktop",
    about = "Native GPU desktop photo viewer & non-destructive editor (local engine + optional remote PhotoDeck server)"
)]
struct Cli {
    /// Connect to a remote photodeck-headless server instead of starting local mode (e.g. http://192.168.1.10:4390)
    #[arg(long)]
    connect: Option<String>,

    /// Optional bearer auth token when connecting to a remote server (or set PHOTODECK_TOKEN env var)
    #[arg(long)]
    token: Option<String>,

    /// Directory for cached thumbnails & previews in local mode
    #[arg(long)]
    cache_dir: Option<PathBuf>,

    /// Path to persistent SQLite index database in local mode
    #[arg(long)]
    db_path: Option<PathBuf>,

    /// Max decoded editor base images kept in RAM LRU
    #[arg(long, default_value_t = 12)]
    max_ram_bases: usize,

    /// Max preview long edge in pixels
    #[arg(long, default_value_t = 1600)]
    preview_px: u32,

    /// Disable low-priority background thumbnail pre-warming
    #[arg(long, default_value_t = false)]
    no_prewarm: bool,

    /// Local photo folder(s) to open immediately on startup
    roots: Vec<PathBuf>,
}

fn default_cache_base() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        return PathBuf::from(xdg).join("photodeck");
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local).join("PhotoDeck").join("cache");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".cache").join("photodeck");
    }
    std::env::temp_dir().join("photodeck-cache")
}

fn generate_app_icon() -> egui::IconData {
    // 32x32 procedural teal->blue rounded badge with crisp white "P"
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let idx = (y * size + x) * 4;
            let t = (x + y) as f32 / (2.0 * (size - 1) as f32);
            let r = (0.0 + t * 0.0) as u8;
            let g = (201.0 * (1.0 - t) + 136.0 * t) as u8;
            let b = (167.0 * (1.0 - t) + 255.0 * t) as u8;
            // Rounded corners mask
            let cx = if x < 6 { 6.0 - x as f32 } else if x > 25 { x as f32 - 25.0 } else { 0.0 };
            let cy = if y < 6 { 6.0 - y as f32 } else if y > 25 { y as f32 - 25.0 } else { 0.0 };
            let inside = cx * cx + cy * cy <= 36.0;
            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = if inside { 255 } else { 0 };
        }
    }
    // Draw bold dark "P" glyph
    let dark = [7u8, 19, 24, 255];
    for y in 7..25 {
        for x in 9..13 {
            let i = (y * size + x) * 4;
            rgba[i..i + 4].copy_from_slice(&dark);
        }
    }
    for y in [7..11, 15..18] {
        for yy in y {
            for x in 13..21 {
                let i = (yy * size + x) * 4;
                rgba[i..i + 4].copy_from_slice(&dark);
            }
        }
    }
    for y in 8..17 {
        for x in 19..23 {
            let i = (y * size + x) * 4;
            rgba[i..i + 4].copy_from_slice(&dark);
        }
    }
    egui::IconData {
        rgba,
        width: size as u32,
        height: size as u32,
    }
}

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "photodeck_desktop=info,photodeck_headless=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let cache_base = default_cache_base();
    let cache_dir = cli.cache_dir.unwrap_or_else(|| cache_base.join("thumbs"));
    let db_path = cli.db_path.unwrap_or_else(|| cache_base.join("index.db"));
    let token = cli
        .token
        .or_else(|| std::env::var("PHOTODECK_TOKEN").ok())
        .unwrap_or_default();

    let mut roots = cli.roots;
    if roots.is_empty() && cli.connect.is_none() {
        // Auto-detect ~/Pictures on first launch if it exists
        if let Ok(home) = std::env::var("HOME") {
            let pics = PathBuf::from(home).join("Pictures");
            if pics.is_dir() {
                roots.push(pics);
            }
        }
    }

    let local_cfg = LocalConfig {
        roots,
        cache_dir,
        db_path,
        max_ram_bases: cli.max_ram_bases,
        preview_px: cli.preview_px,
        prewarm: !cli.no_prewarm,
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PhotoDeck")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([720.0, 520.0])
            .with_icon(generate_app_icon()),
        ..Default::default()
    };

    let connect_url = cli.connect;
    eframe::run_native(
        "PhotoDeck",
        options,
        Box::new(move |cc| {
            let app = PhotoDeckApp::new(cc, local_cfg, connect_url, token)
                .map_err(|e| Box::<dyn std::error::Error + Send + Sync>::from(e))?;
            Ok(Box::new(app))
        }),
    )
}
