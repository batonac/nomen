//! Notices changes made to the open folder by other programs.

use std::path::Path;
use std::time::Duration;

use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;
use tokio::time::timeout;

/// How long a folder has to be quiet before a burst of changes is reported.
const SETTLE: Duration = Duration::from_millis(250);
/// A file being written continuously should not hold up the report forever.
const MAX_EVENTS_PER_REPORT: usize = 2000;

/// Watches a folder until dropped.
pub struct FolderWatch {
    _watcher: RecommendedWatcher,
}

impl FolderWatch {
    /// Call `on_change` after each burst of changes directly in `folder`.
    /// Must be called from within a Tokio runtime.
    pub fn new(folder: &Path, on_change: impl Fn() + Send + 'static) -> notify::Result<Self> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                // Reading files is reported too, and indexing does a lot of it.
                if event.is_ok_and(|e| !matches!(e.kind, EventKind::Access(_))) {
                    let _ = tx.send(());
                }
            })?;
        watcher.watch(folder, RecursiveMode::NonRecursive)?;
        tokio::spawn(async move {
            while rx.recv().await.is_some() {
                let mut seen = 1;
                while seen < MAX_EVENTS_PER_REPORT
                    && matches!(timeout(SETTLE, rx.recv()).await, Ok(Some(())))
                {
                    seen += 1;
                }
                on_change();
            }
        });
        Ok(Self { _watcher: watcher })
    }
}
