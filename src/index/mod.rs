//! Keeping the index in step with the filesystem.

pub mod watcher;
pub mod writer;

use std::collections::HashSet;
use std::fs;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;

use tokio::task::{JoinSet, spawn_blocking};

use crate::db::{Db, split_path};
use crate::metadata::Metadata;
use crate::model::{FileEntry, FileKind};
use crate::mounts::Mounts;

/// Files extracted and committed together.
const BATCH: usize = 24;
/// Batches in flight at once, each in its own concurrent transaction.
const WORKERS: usize = 4;

/// Part of the signatures. Change it to have all files read again, when that
/// gives other tags than before.
const READER: &str = "r6";

/// Instead of a signature, for a drive that is not looked at.
pub const FAR: &str = "far";

/// Describe one file. `None` if it is gone, or its name is not valid Unicode.
pub fn stat(path: &Path) -> Option<FileEntry> {
    let mounts = Mounts::load();
    let is_link = !mounts.is_remote_drive(path) && fs::read_link(path).is_ok();
    describe(path, is_link, &mounts)
}

/// Whether looking at a file would also have a drive mounted, or have to wait for
/// one.
pub fn is_far(path: &Path) -> bool {
    let mounts = Mounts::load();
    let is_link = !mounts.is_remote_drive(path) && fs::read_link(path).is_ok();
    mounts.is_far_folder(path, is_link).is_some()
}

fn describe(path: &Path, is_link: bool, mounts: &Mounts) -> Option<FileEntry> {
    if let Some(is_folder) = mounts.is_far_folder(path, is_link) {
        let (parent, filename) = split_path(path.to_str()?);
        return Some(FileEntry {
            path: path.to_str()?.to_owned(),
            parent: parent.to_owned(),
            filename: filename.to_owned(),
            kind: FileKind::classify(path, is_folder),
            size_bytes: None,
            mtime: 0,
            signature: FAR.to_owned(),
        });
    }
    let text = path.to_str()?;
    let meta = fs::metadata(path).or_else(|_| fs::symlink_metadata(path)).ok()?;
    let (parent, filename) = split_path(text);
    let [seconds, nanoseconds] = change_time(&meta);
    Some(FileEntry {
        path: text.to_owned(),
        parent: parent.to_owned(),
        filename: filename.to_owned(),
        kind: FileKind::classify(path, meta.is_dir()),
        size_bytes: (!meta.is_dir()).then(|| meta.len().cast_signed()),
        mtime: modified(&meta),
        // ctime moves with the content but also with extended attributes,
        // which leave mtime alone.
        signature: format!(
            "{}:{seconds}.{nanoseconds}:{}:{READER}",
            file_number(&meta),
            meta.len()
        ),
    })
}

/// In milliseconds since 1970.
#[cfg(unix)]
fn modified(meta: &fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    meta.mtime() * 1000 + meta.mtime_nsec() / 1_000_000
}

/// When the content or the attributes last changed, in seconds and
/// nanoseconds.
#[cfg(unix)]
fn change_time(meta: &fs::Metadata) -> [i64; 2] {
    use std::os::unix::fs::MetadataExt;
    [meta.ctime(), meta.ctime_nsec()]
}

/// Different for a file that took the place of another.
#[cfg(unix)]
fn file_number(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
fn modified(meta: &fs::Metadata) -> i64 {
    let [seconds, nanoseconds] = change_time(meta);
    seconds * 1000 + nanoseconds / 1_000_000
}

/// Only the content counts: there are no extended attributes.
#[cfg(not(unix))]
fn change_time(meta: &fs::Metadata) -> [i64; 2] {
    let since = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    let since = since.unwrap_or_default();
    [since.as_secs().cast_signed(), since.subsec_nanos().into()]
}

/// The time of creation does as well.
#[cfg(not(unix))]
fn file_number(meta: &fs::Metadata) -> u64 {
    let since = meta.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    since.unwrap_or_default().as_secs()
}

/// The visible files directly in `folder`.
pub fn scan(folder: &Path) -> io::Result<Vec<FileEntry>> {
    scan_with(folder, &Mounts::load())
}

fn scan_with(folder: &Path, mounts: &Mounts) -> io::Result<Vec<FileEntry>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(folder)? {
        let Ok(entry) = entry else { continue };
        if !entry.file_name().as_encoded_bytes().starts_with(b".") {
            // That comes with the list, without looking at the file itself.
            let is_link = entry.file_type().is_ok_and(|t| t.is_symlink());
            files.extend(describe(&entry.path(), is_link, mounts));
        }
    }
    Ok(files)
}

/// Update the index for the files directly in `folder`, reading metadata
/// only from those that are new or changed. `progress` is called with the
/// number done and the total, and can stop the work by returning `false`.
pub async fn index_folder(
    db: &Db,
    metadata: &Arc<Metadata>,
    folder: &str,
    mut progress: impl FnMut(usize, usize) -> bool,
) -> anyhow::Result<()> {
    let path = folder.to_owned();
    let files = spawn_blocking(move || scan(Path::new(&path))).await??;
    let known = db.signatures(folder).await?;

    let present: HashSet<&str> = files.iter().map(|f| f.path.as_str()).collect();
    let gone: Vec<String> =
        known.keys().filter(|p| !present.contains(p.as_str())).cloned().collect();
    db.remove(&gone).await?;

    let changed: Vec<FileEntry> = files
        .into_iter()
        .filter(|f| known.get(&f.path).and_then(Option::as_ref) != Some(&f.signature))
        .collect();
    let total = changed.len();
    let mut done = 0;
    if !gone.is_empty() && !progress(0, total) {
        return Ok(());
    }

    let mut batches = changed.chunks(BATCH).map(<[_]>::to_vec);
    let mut running = JoinSet::new();
    loop {
        while running.len() < WORKERS {
            let Some(batch) = batches.next() else { break };
            running.spawn(extract_and_store(db.clone(), Arc::clone(metadata), batch));
        }
        let Some(finished) = running.join_next().await else { return Ok(()) };
        done += finished??;
        if !progress(done, total) {
            return Ok(());
        }
    }
}

/// Read and record the metadata of `files`, returning how many there were.
/// Those that change meanwhile are left out: what was read is out of date, and
/// whoever changed them, or else the folder's watcher, has them read again.
pub async fn extract_and_store(
    db: Db,
    metadata: Arc<Metadata>,
    files: Vec<FileEntry>,
) -> anyhow::Result<usize> {
    let read = spawn_blocking(move || {
        files
            .into_iter()
            .map(|file| {
                if file.signature == FAR {
                    return (file, Vec::new());
                }
                // One malformed file must not cost the rest of the batch.
                let tags = catch_unwind(AssertUnwindSafe(|| metadata.read(Path::new(&file.path))));
                (file, tags.unwrap_or_default())
            })
            .collect::<Vec<_>>()
    })
    .await?;
    let unchanged = |file: &FileEntry| {
        stat(Path::new(&file.path)).is_some_and(|now| now.signature == file.signature)
    };
    db.store_if(&read, unchanged).await?;
    Ok(read.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drives_far_away_are_listed_without_a_look() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for name in ["Far", "near"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        let table = format!("2 1 0:2 / {}/Far rw - autofs systemd-1 rw\n", root.display());
        let mut files = scan_with(&root, &Mounts::parse(&table)).unwrap();
        files.sort_by(|a, b| a.filename.cmp(&b.filename));
        let found: Vec<_> =
            files.iter().map(|f| (f.filename.as_str(), f.kind, f.signature == FAR)).collect();
        let folder = FileKind::Folder;
        assert_eq!(found, [("Far", folder, true), ("near", folder, false)]);
    }
}
