//! The application behind the UI. Everything here is asynchronous and safe
//! to call from any thread; changes that happen in the background are
//! announced as [`Event`]s.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::spawn_blocking;

use crate::db::Db;
use crate::fileops::{self, Job};
use crate::index::watcher::FolderWatch;
use crate::index::{FAR, index_folder, is_far, scan, stat, writer};
use crate::metadata::Metadata;
use crate::model::*;
use crate::mounts::Mounts;
use crate::preview::{self, Picture, Previews, Size};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// The index has news about the files directly in this folder.
    FolderChanged(String),
    /// Metadata is being read. `done == total` means it is finished.
    Indexing { folder: String, done: usize, total: usize },
    /// An edit could not be written and was reverted.
    WriteFailed { path: String, message: String },
    /// Files are being copied, so much of them by now.
    Transferring { bytes: u64 },
    /// Something else went wrong in the background.
    Error(String),
}

/// What to do with files that are put into another folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    Copy,
    Move,
    /// Move them on the same drive, and copy them to another.
    Usual,
}

/// What to do if there is a file of the same name already.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clash {
    /// Nothing, for any of the files, but tell which ones.
    Ask,
    KeepBoth,
    /// Move the other one to the trash.
    Replace,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Transferred {
    /// Where the files are now.
    pub paths: Vec<String>,
    /// What is in the way. If there is any, nothing has been done.
    pub clashes: Vec<String>,
    /// Some copies lack their user-defined fields.
    pub fields_lost: bool,
    /// What stopped it.
    pub error: Option<String>,
}

enum Undo {
    Edits(i64),
    Files {
        /// Where they are and where they were.
        moved: Vec<(PathBuf, PathBuf)>,
        made: Vec<PathBuf>,
    },
}

/// For one file or folder.
struct Step {
    from: PathBuf,
    to: PathBuf,
    moving: bool,
    /// Whether something else has the name.
    taken: bool,
    /// Whether it is a copy next to the original.
    duplicate: bool,
}

fn plan(paths: &[String], folder: &Path, how: Transfer) -> fileops::OpResult<Vec<Step>> {
    let mut plan: Vec<Step> = Vec::new();
    for path in paths {
        let from = PathBuf::from(path);
        fileops::expect(&from)?;
        let parent = from.parent().unwrap_or(&from);
        let in_place = parent == folder;
        let moving = match how {
            Transfer::Copy => false,
            Transfer::Move => true,
            Transfer::Usual => fileops::on_same_drive(parent, folder),
        };
        // It is there already.
        if in_place && moving {
            continue;
        }
        let to = fileops::destination(&from, folder)?;
        let duplicate = in_place || plan.iter().any(|other| other.to == to);
        let taken = !duplicate && fileops::exists(&to);
        plan.push(Step { from, to, moving, taken, duplicate });
    }
    Ok(plan)
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

const PROGRESS_INTERVAL: Duration = Duration::from_millis(300);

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
    /// Folders shown inside the open one. The watch is `None` where the
    /// system doesn't support it.
    expanded: Mutex<HashMap<String, Option<FolderWatch>>>,
    previews: Arc<Previews>,
    queue_changed: Notify,
    moves: writer::Moves,
    /// Batches that can be undone. Only this session's: undoing something
    /// from last week by accident would be a nasty surprise.
    undo: Mutex<Vec<Undo>>,
    /// Copies under way.
    jobs: Mutex<Vec<Weak<Job>>>,
}

impl Engine {
    /// Open the index in `data_dir` and resume any edits that had not been
    /// written when Nomen last exited.
    pub async fn open(
        data_dir: &Path,
        previews: Previews,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Event>)> {
        let (events, receiver) = mpsc::unbounded_channel();
        let engine = Self {
            inner: Arc::new(Inner {
                db: Db::open(data_dir).await?,
                metadata: Arc::default(),
                events,
                folder_job: AtomicU64::new(0),
                tree_job: AtomicU64::new(0),
                watch: Mutex::default(),
                expanded: Mutex::default(),
                previews: Arc::new(previews),
                queue_changed: Notify::new(),
                moves: writer::Moves::default(),
                undo: Mutex::default(),
                jobs: Mutex::default(),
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
        self.inner.expanded.lock().unwrap().clear();
        self.index_in_background(folder.to_owned());
        Ok(listing)
    }

    /// The files in `folder` with what the index knows about them so far.
    pub async fn list(&self, folder: &str) -> Result<Listing> {
        let columns = self.db().folder_columns(folder).await?;
        let rows = self.contents(folder, &columns).await?;
        Ok(Listing { folder: folder.to_owned(), columns, rows })
    }

    /// Like [`Self::list`], with the given columns instead of the folder's.
    pub async fn contents(&self, folder: &str, columns: &[Column]) -> Result<Vec<FileRow>> {
        let path = PathBuf::from(folder);
        let files = spawn_blocking(move || scan(&path))
            .await?
            .with_context(|| format!("Cannot open {folder}"))?;
        let mut values = self.db().folder_values(folder, columns).await?;
        Ok(files
            .into_iter()
            .map(|f| FileRow {
                values: values.remove(&f.path).unwrap_or_else(|| vec![None; columns.len()]),
                path: f.path,
                filename: f.filename,
                kind: f.kind,
                size_bytes: f.size_bytes,
                mtime: f.mtime,
            })
            .collect())
    }

    /// Index and watch a folder that is shown inside the open one, until
    /// [`Self::collapse`] or [`Self::open_folder`] is called.
    pub fn expand(&self, folder: &str) {
        let (changed, changes) = watch::channel(());
        let watch = FolderWatch::new(Path::new(folder), move || {
            let _ = changed.send(());
        });
        // Dropped along with the watch, which also ends the task.
        self.inner.expanded.lock().unwrap().insert(folder.to_owned(), watch.ok());
        let (engine, folder, mut changes) = (self.clone(), folder.to_owned(), changes);
        tokio::spawn(async move {
            loop {
                let wanted = || engine.inner.expanded.lock().unwrap().contains_key(&folder);
                if engine.index(&folder, wanted).await.is_err() || changes.changed().await.is_err()
                {
                    return;
                }
            }
        });
    }

    pub fn collapse(&self, folder: &str) {
        self.inner.expanded.lock().unwrap().remove(folder);
    }

    /// What the index knows about each of `paths`.
    pub async fn tags(&self, paths: &[String]) -> Result<Vec<Vec<Tag>>> {
        let mut tags = Vec::with_capacity(paths.len());
        for path in paths {
            tags.push(self.db().tags(path).await?);
        }
        Ok(tags)
    }

    /// A picture of a file, if it has one.
    pub async fn picture(&self, path: &str, kind: FileKind, size: Size) -> Option<Picture> {
        let (previews, path) = (Arc::clone(&self.inner.previews), PathBuf::from(path));
        let draw = move || if is_far(&path) { None } else { previews.picture(&path, kind, size) };
        spawn_blocking(draw).await.ok()?
    }

    /// The beginning of a text file, or `None` if it is something else.
    pub async fn text(&self, path: &str) -> Option<String> {
        let path = PathBuf::from(path);
        spawn_blocking(move || if is_far(&path) { None } else { preview::text(&path) })
            .await
            .ok()?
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
            // Drives far away only if the walk starts there.
            let found = spawn_blocking(move || {
                let (mut found, mounts) = (subfolders(&path), Mounts::load());
                found.retain(|folder| !mounts.is_remote_drive(folder));
                found
            });
            queue.extend(found.await?);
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
            let mounts = Mounts::load();
            rows.retain(|r| {
                mounts.is_remote(Path::new(&r.path)) || std::fs::symlink_metadata(&r.path).is_ok()
            });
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
    pub async fn edit(&self, paths: Vec<String>, column: &ColumnSpec, input: &str) -> Result<()> {
        let edit = |path| Edit { path, column: column.clone(), input: input.to_owned() };
        self.edit_each(paths.into_iter().map(edit).collect()).await
    }

    /// Make all of `edits`, which are undone together. The index changes at
    /// once; the files follow in the background.
    pub async fn edit_each(&self, edits: Vec<Edit>) -> Result<()> {
        if edits.is_empty() {
            return Ok(());
        }
        let edits = spawn_blocking(move || {
            edits
                .into_iter()
                .map(|e| {
                    let value = e.column.data_type.normalise(&e.input).map_err(|e| anyhow!(e))?;
                    let Some(file) = stat(Path::new(&e.path)) else {
                        bail!("{} no longer exists", e.path)
                    };
                    if file.signature == FAR {
                        bail!("{} is on another drive and can only be changed there", e.path)
                    }
                    Ok((file, e.column, value))
                })
                .collect::<Result<Vec<_>>>()
        })
        .await??;
        let batch = self.db().queue_edits(&edits).await?;
        self.inner.undo.lock().unwrap().push(Undo::Edits(batch));
        self.inner.queue_changed.notify_one();
        Ok(())
    }

    /// Revert the last edit, returning how many files that affects, or
    /// `None` if there is nothing to undo.
    pub async fn undo(&self) -> Result<Option<usize>> {
        loop {
            let Some(last) = self.inner.undo.lock().unwrap().pop() else { return Ok(None) };
            let batch = match last {
                Undo::Edits(batch) => batch,
                Undo::Files { moved, made } => return self.undo_files(moved, made).await.map(Some),
            };
            let files = match self.db().undo(batch).await {
                Ok(files) => files,
                Err(e) => {
                    self.inner.undo.lock().unwrap().push(Undo::Edits(batch));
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

    /// Move files back to where they were, and copies to the trash.
    async fn undo_files(
        &self,
        moved: Vec<(PathBuf, PathBuf)>,
        made: Vec<PathBuf>,
    ) -> Result<usize> {
        let count = moved.len() + made.len();
        // The last one first, as they could depend on each other.
        for (now, before) in moved.into_iter().rev() {
            let step = Step { from: now, to: before, moving: true, taken: false, duplicate: false };
            self.take_step(step, Clash::Ask, Arc::default()).await?;
        }
        if !made.is_empty() {
            let paths: Vec<_> = made.iter().map(|p| p.to_string_lossy().into_owned()).collect();
            self.trash(&paths).await?;
        }
        Ok(count)
    }

    /// Runs for as long as the application does.
    async fn write_back(self) {
        loop {
            let result =
                writer::drain(self.db(), &self.inner.metadata, &self.inner.moves, |written| {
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
        let mut moves = self.inner.moves.lock().await;
        *moves += 1;
        let new = blocking(move || fileops::rename(&from, &name)).await?;
        let new = new.to_string_lossy().into_owned();
        self.db().rename(path, &new).await?;
        Ok(new)
    }

    /// Copy or move `paths` into `folder`, up to the first failure.
    pub async fn transfer(
        &self,
        paths: &[String],
        folder: &str,
        how: Transfer,
        clash: Clash,
    ) -> Result<Transferred> {
        let (from, to) = (paths.to_vec(), PathBuf::from(folder));
        let plan = blocking(move || plan(&from, &to, how)).await?;
        let taken: Vec<&Step> = plan.iter().filter(|s| s.taken).collect();
        if clash == Clash::Ask && !taken.is_empty() {
            let names = taken.iter().map(|s| s.to.to_string_lossy().into_owned()).collect();
            return Ok(Transferred { clashes: names, ..Transferred::default() });
        }

        let job = Arc::new(Job::default());
        self.inner.jobs.lock().unwrap().push(Arc::downgrade(&job));
        // Ends along with this function, however that happens.
        let reporter = AbortOnDrop(tokio::spawn({
            let (engine, job) = (self.clone(), Arc::clone(&job));
            async move {
                loop {
                    tokio::time::sleep(PROGRESS_INTERVAL).await;
                    let copied = job.copied.load(Ordering::Relaxed);
                    engine.emit(Event::Transferring { bytes: copied });
                }
            }
        }));
        let mut done = Transferred::default();
        let (mut moved, mut made) = (Vec::new(), Vec::new());
        for step in plan {
            let (old, moving) = (step.from.clone(), step.moving);
            let result = self.take_step(step, clash, Arc::clone(&job)).await;
            let (new, lost) = match result {
                Ok(result) => result,
                Err(_) if job.stop.load(Ordering::Relaxed) => break,
                Err(e) => {
                    done.error = Some(format!("{e:#}"));
                    break;
                }
            };
            done.fields_lost |= lost;
            done.paths.push(new.to_string_lossy().into_owned());
            if moving {
                moved.push((new, old));
            } else {
                made.push(new);
            }
        }
        drop(reporter);
        if !moved.is_empty() || !made.is_empty() {
            self.inner.undo.lock().unwrap().push(Undo::Files { moved, made });
        }
        Ok(done)
    }

    async fn take_step(&self, step: Step, clash: Clash, job: Arc<Job>) -> Result<(PathBuf, bool)> {
        // Nothing else has to wait for a copy, which can take long.
        let mut moves = None;
        if step.moving {
            **moves.insert(self.inner.moves.lock().await) += 1;
        }
        let (old, moving) = (step.from.to_string_lossy().into_owned(), step.moving);
        let (new, lost) = blocking(move || {
            let mut to = step.to;
            // Before anything makes room for it.
            fileops::expect(&step.from)?;
            // Looked at again, as things may have changed since the plan.
            if fileops::exists(&to) {
                match clash {
                    Clash::Replace if step.from.starts_with(&to) => {
                        return Err(format!(
                            "{} is inside of what it would replace",
                            step.from.display()
                        ));
                    }
                    Clash::Replace if step.taken => fileops::trash(std::slice::from_ref(&to))?,
                    Clash::KeepBoth => to = fileops::free_name(&to),
                    // A duplicate in the same folder needs no question.
                    _ if step.duplicate => to = fileops::free_name(&to),
                    _ => {}
                }
            }
            let lost = if moving {
                fileops::relocate_to(&step.from, &to, &job)?;
                false
            } else {
                fileops::copy(&step.from, &to, &job)?
            };
            Ok((to, lost))
        })
        .await?;
        if moving {
            self.db().rename(&old, &new.to_string_lossy()).await?;
        }
        Ok((new, lost))
    }

    /// Stop all copies. What is complete stays.
    pub fn stop_transfers(&self) {
        for job in self.inner.jobs.lock().unwrap().drain(..).filter_map(|job| job.upgrade()) {
            job.stop.store(true, Ordering::Relaxed);
        }
    }

    pub async fn trash(&self, paths: &[String]) -> Result<()> {
        let files: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        let mut moves = self.inner.moves.lock().await;
        *moves += 1;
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
