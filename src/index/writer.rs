//! Carries queued edits over to the files they were made to.

use std::path::Path;
use std::sync::Arc;

use tokio::task::spawn_blocking;

use super::{extract_and_store, stat};
use crate::db::{Db, PendingWrite};
use crate::metadata::Metadata;
use crate::model::{TagWrite, WriteDest};

/// What happened to the edits queued for one file.
pub struct Written {
    pub path: String,
    pub errors: Vec<String>,
}

/// Held while files are written to or moved, never both at once: a file that
/// moved halfway through would be left behind in its old place. Counts the moves.
pub type Moves = tokio::sync::Mutex<u64>;

/// Write everything in the queue, one file at a time, reporting on each.
/// Returns once the queue is empty.
pub async fn drain(
    db: &Db,
    metadata: &Arc<Metadata>,
    moves: &Moves,
    mut report: impl FnMut(Written),
) -> anyhow::Result<()> {
    loop {
        let listed_at = *moves.lock().await;
        let pending = db.pending_writes().await?;
        if pending.is_empty() {
            return Ok(());
        }
        for group in group_by_file(pending) {
            let moved = moves.lock().await;
            if *moved != listed_at {
                // The paths may be out of date.
                break;
            }
            report(write_group(db, metadata, group).await?);
        }
    }
}

struct Group {
    path: String,
    dest: WriteDest,
    edits: Vec<PendingWrite>,
}

/// Collect the edits that can share one rewrite of a file, in queue order.
fn group_by_file(pending: Vec<PendingWrite>) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    let mut position = std::collections::HashMap::new();
    for edit in pending {
        let i = *position.entry((edit.path.clone(), edit.dest)).or_insert_with(|| {
            groups.push(Group { path: edit.path.clone(), dest: edit.dest, edits: Vec::new() });
            groups.len() - 1
        });
        groups[i].edits.push(edit);
    }
    groups
}

async fn write_group(db: &Db, metadata: &Arc<Metadata>, group: Group) -> anyhow::Result<Written> {
    // When a field was edited repeatedly only the last edit matters.
    let mut writes: Vec<TagWrite> = Vec::new();
    let mut slots = Vec::new();
    for edit in &group.edits {
        let same = |w: &TagWrite| w.namespace == edit.write.namespace && w.key == edit.write.key;
        let slot = writes.iter().position(same).unwrap_or_else(|| {
            writes.push(edit.write.clone());
            writes.len() - 1
        });
        writes[slot] = edit.write.clone();
        slots.push(slot);
    }

    let (path, dest, engine) = (group.path.clone(), group.dest, Arc::clone(metadata));
    let count = writes.len();
    let results = spawn_blocking(move || engine.write(Path::new(&path), dest, &writes))
        .await
        .unwrap_or_else(|_| vec![Err("The metadata writer crashed on this file".into()); count]);

    for (edit, &slot) in group.edits.iter().zip(&slots) {
        db.finish_write(edit.id, results[slot].as_ref().err().map(String::as_str)).await?;
    }
    // The file has the last word on what its metadata now is: values may
    // have been reformatted, and related tags updated along with them.
    if let Some(file) = stat(Path::new(&group.path)) {
        extract_and_store(db.clone(), Arc::clone(metadata), vec![file]).await?;
    }
    Ok(Written { path: group.path, errors: results.into_iter().filter_map(Result::err).collect() })
}
