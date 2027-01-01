//! The application behind the UI. Everything here is asynchronous and safe
//! to call from any thread; changes that happen in the background are
//! announced as [`Event`]s.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use tokio::sync::{Notify, mpsc};
use tokio::task::spawn_blocking;

use crate::db::Db;
use crate::fileops;
use crate::index::watcher::FolderWatch;
use crate::index::{index_folder, scan, stat, writer};
use crate::metadata::Metadata;
use crate::model::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The index has news about the files directly in this folder.
    FolderChanged(String),
    /// Metadata is being read. `done == total` means it is finished.
    Indexing { folder: String, done: usize, total: usize },
    /// An edit could not be written and was reverted.
    WriteFailed { path: String, message: String },
    /// Something else went wrong in the background.
    Error(String),
}

/// A folder's columns and files.
#[derive(Clone, Debug)]
pub struct Listing {
    pub folder: String,
    pub columns: Vec<Column>,
    pub rows: Vec<FileRow>,
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

struct Inner {
    db: Db,
    metadata: Arc<Metadata>,
    events: mpsc::UnboundedSender<Event>,
    /// Bumped to cancel indexing of the previously open folder.
    folder_job: AtomicU64,
    /// Likewise for indexing a whole tree.
    tree_job: AtomicU64,
    watch: Mutex<Option<FolderWatch>>,
    queue_changed: Notify,
    /// Batches that can be undone. Only this session's: undoing something
    /// from last week by accident would be a nasty surprise.
    undo: Mutex<Vec<i64>>,
}

impl Engine {
    /// Open the index in `data_dir` and resume any edits that had not been
    /// written when Nomen last exited.
    pub async fn open(data_dir: &Path) -> Result<(Self, mpsc::UnboundedReceiver<Event>)> {
        let (events, receiver) = mpsc::unbounded_channel();
        let engine = Self {
            inner: Arc::new(Inner {
                db: Db::open(data_dir).await?,
                metadata: Arc::default(),
                events,
                folder_job: AtomicU64::new(0),
                tree_job: AtomicU64::new(0),
                watch: Mutex::default(),
                queue_changed: Notify::new(),
                undo: Mutex::default(),
            }),
        };
        tokio::spawn(engine.clone().write_back());
        Ok((engine, receiver))
    }

    /// Where the index lives unless `NOMEN_DATA_DIR` says otherwise.
    pub fn default_data_dir() -> Result<PathBuf> {
        if let Some(dir) = std::env::var_os("NOMEN_DATA_DIR") {
            return Ok(dir.into());
        }
        Ok(dirs::home_dir().context("Cannot find your home folder")?.join(".nomen"))
    }

    pub fn db(&self) -> &Db {
        &self.inner.db
    }

    fn emit(&self, event: Event) {
        // Fails only once the UI is gone.
        let _ = self.inner.events.send(event);
    }

    // ─── Browsing ───────────────────────────────────────────────────────────

    /// List `folder`, then index and watch it in the background.
    pub async fn open_folder(&self, folder: &str) -> Result<Listing> {
        let listing = self.list(folder).await?;
        let on_change = {
            let (engine, folder) = (self.clone(), folder.to_owned());
            move || engine.index_in_background(folder.clone())
        };
        // Replaced first, so that changes during the initial scan are caught.
        let watch = FolderWatch::new(Path::new(folder), on_change).ok();
        *self.inner.watch.lock().unwrap() = watch;
        self.index_in_background(folder.to_owned());
        Ok(listing)
    }

    /// The files in `folder` with what the index knows about them so far.
    pub async fn list(&self, folder: &str) -> Result<Listing> {
        let path = PathBuf::from(folder);
        let files = spawn_blocking(move || scan(&path))
            .await?
            .with_context(|| format!("Cannot open {folder}"))?;
        let columns = self.db().folder_columns(folder).await?;
        let mut values = self.db().folder_values(folder, &columns).await?;
        let rows = files
            .into_iter()
            .map(|f| FileRow {
                values: values.remove(&f.path).unwrap_or_else(|| vec![None; columns.len()]),
                path: f.path,
                filename: f.filename,
                kind: f.kind,
                size_bytes: f.size_bytes,
                mtime: f.mtime,
            })
            .collect();
        Ok(Listing { folder: folder.to_owned(), columns, rows })
    }

    fn index_in_background(&self, folder: String) {
        let job = self.inner.folder_job.fetch_add(1, Ordering::Relaxed) + 1;
        let engine = self.clone();
        tokio::spawn(async move {
            let current = || engine.inner.folder_job.load(Ordering::Relaxed) == job;
            let result = engine.index(&folder, current).await;
            if let Err(e) = result
                && current()
            {
                engine.emit(Event::Error(format!("Cannot index {folder}: {e:#}")));
            }
        });
    }

    async fn index(&self, folder: &str, keep_going: impl Fn() -> bool) -> Result<()> {
        index_folder(self.db(), &self.inner.metadata, folder, |done, total| {
            if !keep_going() {
                return false;
            }
            self.emit(Event::FolderChanged(folder.to_owned()));
            self.emit(Event::Indexing { folder: folder.to_owned(), done, total });
            true
        })
        .await
    }

    /// Index `folder` and everything below it, so that all of it can be
    /// searched. Returns the number of folders visited.
    pub async fn index_tree(&self, folder: &str) -> Result<usize> {
        let job = self.inner.tree_job.fetch_add(1, Ordering::Relaxed) + 1;
        let current = || self.inner.tree_job.load(Ordering::Relaxed) == job;
        let mut queue = VecDeque::from([PathBuf::from(folder)]);
        let mut visited = 0;
        while let Some(path) = queue.pop_front() {
            if !current() {
                break;
            }
            let Some(text) = path.to_str() else { continue };
            // A folder that can't be read shouldn't end the whole walk.
            if self.index(text, current).await.is_ok() {
                visited += 1;
            }
            let found = spawn_blocking(move || subfolders(&path)).await?;
            queue.extend(found);
        }
        Ok(visited)
    }

    pub fn stop_indexing_tree(&self) {
        self.inner.tree_job.fetch_add(1, Ordering::Relaxed);
    }

    pub async fn search(
        &self,
        query: &str,
        folder: Option<&str>,
        columns: &[Column],
    ) -> Result<Vec<FileRow>> {
        let mut rows = self.db().search(query, folder, columns).await?;
        rows = spawn_blocking(move || {
            // The index may lag behind folders that aren't open.
            rows.retain(|r| std::fs::symlink_metadata(&r.path).is_ok());
            rows
        })
        .await?;
        Ok(rows)
    }

    /// Folders next to `folder`, for the breadcrumb menu.
    pub async fn children(&self, folder: &str) -> Result<Vec<String>> {
        let path = PathBuf::from(folder);
        let mut names: Vec<String> = spawn_blocking(move || subfolders(&path))
            .await?
            .iter()
            .filter_map(|p| Some(p.file_name()?.to_str()?.to_owned()))
            .collect();
        names.sort_by_key(|n| n.to_lowercase());
        Ok(names)
    }

    // ─── Editing ────────────────────────────────────────────────────────────

    /// Set `column` to `input`, as typed by the user, for all of `paths`.
    /// The index changes at once; the files follow in the background.
    pub async fn edit(&self, paths: Vec<String>, column: &ColumnSpec, input: &str) -> Result<()> {
        let value = column.data_type.normalise(input).map_err(|e| anyhow!(e))?;
        let wanted = paths.len();
        let files: Vec<FileEntry> =
            spawn_blocking(move || paths.iter().filter_map(|p| stat(Path::new(p))).collect())
                .await?;
        if files.len() != wanted {
            bail!("Some of these files no longer exist");
        }
        let batch = self.db().queue_edit(&files, column, value.as_deref()).await?;
        self.inner.undo.lock().unwrap().push(batch);
        self.inner.queue_changed.notify_one();
        Ok(())
    }

    /// Revert the last edit, returning how many files that affects, or
    /// `None` if there is nothing to undo.
    pub async fn undo(&self) -> Result<Option<usize>> {
        loop {
            let Some(batch) = self.inner.undo.lock().unwrap().pop() else { return Ok(None) };
            let files = match self.db().undo(batch).await {
                Ok(files) => files,
                Err(e) => {
                    self.inner.undo.lock().unwrap().push(batch);
                    return Err(e.into());
                }
            };
            // An edit that failed has already been reverted; go to the next.
            if files > 0 {
                self.inner.queue_changed.notify_one();
                return Ok(Some(files));
            }
        }
    }

    /// Runs for as long as the application does.
    async fn write_back(self) {
        loop {
            let result = writer::drain(self.db(), &self.inner.metadata, |written| {
                for message in written.errors {
                    self.emit(Event::WriteFailed { path: written.path.clone(), message });
                }
                let (parent, _) = crate::db::split_path(&written.path);
                self.emit(Event::FolderChanged(parent.to_owned()));
            })
            .await;
            if let Err(e) = result {
                self.emit(Event::Error(format!("Cannot save edits: {e:#}")));
            }
            self.inner.queue_changed.notified().await;
        }
    }

    /// Wait until every queued edit has been dealt with.
    pub async fn settle(&self) -> Result<()> {
        while !self.db().pending_writes().await?.is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Ok(())
    }

    // ─── File operations ────────────────────────────────────────────────────

    pub async fn rename(&self, path: &str, name: &str) -> Result<String> {
        let (from, name) = (PathBuf::from(path), name.to_owned());
        let new = blocking(move || fileops::rename(&from, &name)).await?;
        let new = new.to_string_lossy().into_owned();
        self.db().rename(path, &new).await?;
        Ok(new)
    }

    /// Move `paths` into `folder`. Stops at the first failure.
    pub async fn move_to(&self, paths: &[String], folder: &str) -> Result<()> {
        for path in paths {
            let (from, to) = (PathBuf::from(path), PathBuf::from(folder));
            let new = blocking(move || fileops::move_into(&from, &to)).await?;
            self.db().rename(path, &new.to_string_lossy()).await?;
        }
        Ok(())
    }

    /// Copy `paths` into `folder`. Stops at the first failure.
    pub async fn copy_to(&self, paths: &[String], folder: &str) -> Result<()> {
        for path in paths {
            let (from, to) = (PathBuf::from(path), PathBuf::from(folder));
            blocking(move || fileops::copy_into(&from, &to)).await?;
        }
        Ok(())
    }

    pub async fn trash(&self, paths: &[String]) -> Result<()> {
        let files: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        blocking(move || fileops::trash(&files)).await?;
        self.db().remove(paths).await?;
        Ok(())
    }
}

fn subfolders(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    entries
        .flatten()
        // `file_type` doesn't follow links, so a walk can't go in circles.
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter(|e| !e.file_name().as_encoded_bytes().starts_with(b"."))
        .map(|e| e.path())
        .collect()
}

async fn blocking<T: Send + 'static>(
    op: impl FnOnce() -> fileops::OpResult<T> + Send + 'static,
) -> Result<T> {
    spawn_blocking(op).await?.map_err(|e| anyhow!(e))
}
