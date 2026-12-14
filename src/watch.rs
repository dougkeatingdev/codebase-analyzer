use crate::Workspace;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::{
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

/// Coalesce changes into a single pending refresh. A timeout reconciles missed
/// events and checkouts even on platforms with unreliable recursive watches.
pub struct Changes {
    watcher: Option<RecommendedWatcher>,
    pending: Receiver<()>,
}

impl Changes {
    pub fn subscribe(ws: &Workspace) -> Self {
        let (tx, pending) = mpsc::sync_channel(1);
        let watcher = notify::recommended_watcher(move |event: notify::Result<Event>| {
            if let Ok(e) = event {
                if matches!(e.kind, EventKind::Access(_)) {
                    return;
                }
                if !e.paths.is_empty()
                    && e.paths.iter().all(|p| {
                        p.components().any(|part| {
                            matches!(
                                part.as_os_str().to_str(),
                                Some(".codegraph" | "node_modules" | "target" | "dist")
                            )
                        })
                    })
                {
                    return;
                }
            }
            let _ = tx.try_send(());
        })
        .and_then(|mut watcher| {
            watcher.watch(&ws.root, RecursiveMode::Recursive)?;
            Ok(watcher)
        })
        .map_err(|e| eprintln!("file watcher unavailable, polling instead: {e}"))
        .ok();
        Self { watcher, pending }
    }
    pub fn wait(&self, retry: bool) {
        if self.watcher.is_none() {
            thread::sleep(Duration::from_secs(2));
        } else if self
            .pending
            .recv_timeout(if retry {
                Duration::from_millis(250)
            } else {
                Duration::from_secs(30)
            })
            .is_ok()
        {
            thread::sleep(Duration::from_millis(75));
            let _ = self.pending.try_recv();
        }
    }
}
