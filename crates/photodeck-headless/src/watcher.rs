use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use photodeck_proto::RpcEvent;
use tokio::sync::{broadcast, mpsc};

use crate::library::Library;

pub struct WatcherHandle {
    watcher: Mutex<Option<RecommendedWatcher>>,
}

impl WatcherHandle {
    pub fn start(library: Arc<Library>, events: broadcast::Sender<RpcEvent>) -> Self {
        let (tx, mut rx) = mpsc::channel::<()>(16);

        let watcher = notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
            if let Ok(ev) = res {
                // Ignore temp files from our own atomic `.photodeck.ini.tmp` writes
                let is_tmp = ev.paths.iter().all(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.ends_with(".tmp") || n.eq_ignore_ascii_case(".photodeck.ini"))
                        .unwrap_or(false)
                });
                if is_tmp {
                    return;
                }
                match ev.kind {
                    EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(_) => {
                        let _ = tx.try_send(());
                    }
                    _ => {}
                }
            }
        })
        .ok();

        // Debounced background rescan task
        tokio::spawn(async move {
            while rx.recv().await.is_some() {
                tokio::time::sleep(Duration::from_millis(600)).await;
                while rx.try_recv().is_ok() {}
                let lib = library.clone();
                if let Ok(progress) = tokio::task::spawn_blocking(move || lib.rescan_all()).await {
                    let _ = events.send(RpcEvent::new("Library.changed", progress));
                }
            }
        });

        Self {
            watcher: Mutex::new(watcher),
        }
    }

    pub fn watch_dir(&self, path: &Path) -> Result<(), String> {
        let mut guard = self.watcher.lock();
        if let Some(ref mut w) = *guard {
            w.watch(path, RecursiveMode::Recursive)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}
