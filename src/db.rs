//! The local index: a Turso database running in MVCC mode, with a full-text
//! index over file names and metadata.
//!
//! There is no write lock. Every task takes its own connection and writes in
//! a `BEGIN CONCURRENT` transaction; if two transactions touch the same row
//! the later one fails with a conflict and [`write_tx!`] runs it again.
//!
//! Everything except `columns`, `views`, `settings` and unfinished
//! `write_queue` rows is a cache that can be rebuilt from the files.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use turso::transaction::{Transaction, TransactionBehavior};
use turso::{Builder, Connection, Error, IntoParams, Result, Row, params};

use crate::model::*;

const SCHEMA_VERSION: i64 = 4;
const DB_FILE: &str = "index.db";
/// Where the pre-Slint (WAL, schema 1 to 3) database is kept after an upgrade.
const LEGACY_FILE: &str = "index.v3.db";
const MAX_ATTEMPTS: u32 = 40;
pub const SEARCH_LIMIT: usize = 500;

const SCHEMA: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS files (
        id         INTEGER PRIMARY KEY,
        path       TEXT    NOT NULL UNIQUE,
        parent     TEXT    NOT NULL,
        filename   TEXT    NOT NULL,
        file_kind  TEXT    NOT NULL,
        size_bytes INTEGER,
        mtime      INTEGER NOT NULL,
        signature  TEXT,
        indexed_at INTEGER NOT NULL
    ) STRICT",
    "CREATE INDEX IF NOT EXISTS files_parent_idx ON files(parent)",
    "CREATE TABLE IF NOT EXISTS metadata (
        id         INTEGER PRIMARY KEY,
        file_id    INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
        namespace  TEXT    NOT NULL,
        key        TEXT    NOT NULL,
        value      TEXT    NOT NULL,
        updated_at INTEGER NOT NULL
    ) STRICT",
    "CREATE UNIQUE INDEX IF NOT EXISTS metadata_file_ns_key_idx
        ON metadata(file_id, namespace, key)",
    "CREATE TABLE IF NOT EXISTS search (
        file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
        name    TEXT NOT NULL,
        body    TEXT NOT NULL
    ) STRICT",
    "CREATE INDEX IF NOT EXISTS search_fts ON search USING fts (name, body)
        WITH (tokenizer = 'ngram', weights = 'name=4.0,body=1.0')",
    "CREATE TABLE IF NOT EXISTS columns (
        id         INTEGER PRIMARY KEY,
        label      TEXT    NOT NULL,
        namespace  TEXT    NOT NULL,
        key        TEXT    NOT NULL,
        data_type  TEXT    NOT NULL,
        write_dest TEXT    NOT NULL,
        width_px   INTEGER NOT NULL,
        created_at INTEGER NOT NULL
    ) STRICT",
    "CREATE UNIQUE INDEX IF NOT EXISTS columns_ns_key_idx ON columns(namespace, key)",
    "CREATE TABLE IF NOT EXISTS folder_columns (
        path       TEXT NOT NULL PRIMARY KEY,
        column_ids TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS views (
        name       TEXT    NOT NULL PRIMARY KEY,
        column_ids TEXT    NOT NULL,
        updated_at INTEGER NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS settings (
        key   TEXT NOT NULL PRIMARY KEY,
        value TEXT NOT NULL
    ) STRICT",
    "CREATE TABLE IF NOT EXISTS write_queue (
        id         INTEGER PRIMARY KEY,
        batch      INTEGER NOT NULL,
        file_id    INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
        namespace  TEXT    NOT NULL,
        key        TEXT    NOT NULL,
        is_list    INTEGER NOT NULL,
        write_dest TEXT    NOT NULL,
        old_value  TEXT,
        new_value  TEXT,
        status     TEXT    NOT NULL DEFAULT 'pending',
        error_msg  TEXT,
        created_at INTEGER NOT NULL
    ) STRICT",
    "CREATE INDEX IF NOT EXISTS write_queue_status_idx ON write_queue(status)",
    "CREATE INDEX IF NOT EXISTS write_queue_file_idx ON write_queue(file_id)",
];

/// Run `$body` in a `BEGIN CONCURRENT` transaction bound to `$tx` and commit
/// it, starting over if another transaction got there first. The body may
/// run several times, so it must not consume what it captures.
macro_rules! write_tx {
    ($db:expr, |$tx:ident| $body:block) => {{
        let mut attempt = 0;
        loop {
            let result = async {
                let mut conn = $db.connection().await?;
                let value = {
                    let $tx = conn.begin().await?;
                    let value = $body;
                    $tx.commit().await?;
                    value
                };
                conn.release();
                Ok::<_, Error>(value)
            }
            .await;
            match result {
                Err(error) if attempt < MAX_ATTEMPTS && is_conflict(&error) => {
                    attempt += 1;
                    tokio::time::sleep(backoff(attempt)).await;
                }
                other => break other,
            }
        }
    }};
}

fn is_conflict(error: &Error) -> bool {
    match error {
        Error::Busy(_) | Error::BusySnapshot(_) => true,
        // Turso reports the remaining MVCC conflicts as plain messages.
        Error::Error(message) => message.to_lowercase().contains("conflict"),
        _ => false,
    }
}

fn backoff(attempt: u32) -> Duration {
    // Spread retries out so that tasks which collided once don't do so again.
    let jitter = u64::from(jiff::Timestamp::now().subsec_nanosecond().unsigned_abs() % 7);
    Duration::from_millis(u64::from(attempt.min(10)) * 2 + jitter)
}

/// A handle to the index. Clones share the database.
#[derive(Clone)]
pub struct Db {
    inner: Arc<Inner>,
}

struct Inner {
    database: turso::Database,
    idle: Mutex<Vec<Connection>>,
}

/// A connection borrowed from the pool. It only goes back when
/// [`Pooled::release`] is called, so one that failed midway is thrown away.
struct Pooled {
    conn: Option<Connection>,
    inner: Arc<Inner>,
}

impl Pooled {
    async fn begin(&mut self) -> Result<Transaction<'_>> {
        let conn = self.conn.as_mut().expect("connection in use after release");
        conn.transaction_with_behavior(TransactionBehavior::Concurrent).await
    }

    fn release(mut self) {
        if let Some(conn) = self.conn.take() {
            self.inner.idle.lock().unwrap().push(conn);
        }
    }
}

impl Deref for Pooled {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("connection in use after release")
    }
}

/// An edit waiting to be written to its file.
#[derive(Clone, Debug)]
pub struct PendingWrite {
    pub id: i64,
    pub path: String,
    pub dest: WriteDest,
    pub write: TagWrite,
}

/// What the index knows about a file's last extraction.
pub type Signatures = HashMap<String, Option<String>>;

impl Db {
    /// Open the index in `dir`, creating or upgrading it as needed.
    pub async fn open(dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("Cannot create {}", dir.display()))?;
        let path = dir.join(DB_FILE);
        set_aside_legacy(&path, &dir.join(LEGACY_FILE)).await?;

        let database = build(&path).await.with_context(|| {
            format!("Cannot open {} (is Nomen already running?)", path.display())
        })?;
        let db = Self { inner: Arc::new(Inner { database, idle: Mutex::default() }) };
        db.initialise(&dir.join(LEGACY_FILE)).await?;
        Ok(db)
    }

    async fn initialise(&self, legacy: &Path) -> anyhow::Result<()> {
        let conn = self.connection().await?;
        let mode: String =
            scalar(&conn, "PRAGMA journal_mode = 'mvcc'", ()).await?.unwrap_or_default();
        if mode != "mvcc" {
            bail!("The index could not be switched to MVCC (journal mode is {mode:?})");
        }
        let version: i64 = scalar(&conn, "PRAGMA user_version", ()).await?.unwrap_or(0);
        if version > SCHEMA_VERSION {
            bail!("The index was created by a newer version of Nomen");
        }
        if version < SCHEMA_VERSION {
            for statement in SCHEMA {
                conn.execute(statement, ()).await?;
            }
            if legacy.exists() {
                let imported = read_legacy(legacy).await.context("Cannot read the old index")?;
                self.import(&imported).await?;
            }
            conn.execute(&format!("PRAGMA user_version = {SCHEMA_VERSION}"), ()).await?;
        }
        conn.execute("DELETE FROM write_queue WHERE status <> 'pending'", ()).await?;
        conn.release();
        Ok(())
    }

    async fn connection(&self) -> Result<Pooled> {
        let idle = self.inner.idle.lock().unwrap().pop();
        let conn = match idle {
            Some(conn) => conn,
            None => {
                let conn = self.inner.database.connect()?;
                conn.busy_timeout(Duration::from_secs(5))?;
                conn.execute("PRAGMA foreign_keys = ON", ()).await?;
                conn
            }
        };
        Ok(Pooled { conn: Some(conn), inner: Arc::clone(&self.inner) })
    }

    // ─── Files and metadata ─────────────────────────────────────────────────

    /// The signature recorded for each indexed file directly in `folder`.
    pub async fn signatures(&self, folder: &str) -> Result<Signatures> {
        let conn = self.connection().await?;
        let found =
            collect(&conn, "SELECT path, signature FROM files WHERE parent = ?1", [folder], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .await?;
        conn.release();
        Ok(found.into_iter().collect())
    }

    /// The indexed values of `columns` for the files directly in `folder`.
    pub async fn folder_values(
        &self,
        folder: &str,
        columns: &[Column],
    ) -> Result<HashMap<String, Vec<Option<String>>>> {
        let mut values: HashMap<String, Vec<Option<String>>> = HashMap::new();
        let mut conn = self.connection().await?;
        {
            // One snapshot for all columns, whatever is being written meanwhile.
            let tx = conn.begin().await?;
            for (i, column) in columns.iter().enumerate() {
                let found: Vec<(String, String)> = collect(
                    &tx,
                    "SELECT f.path, m.value FROM files f
                     JOIN metadata m ON m.file_id = f.id AND m.namespace = ?2 AND m.key = ?3
                     WHERE f.parent = ?1",
                    params![folder, column.namespace.as_str(), column.key.as_str()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .await?;
                for (path, value) in found {
                    values.entry(path).or_insert_with(|| vec![None; columns.len()])[i] =
                        Some(value);
                }
            }
            tx.commit().await?;
        }
        conn.release();
        Ok(values)
    }

    /// All indexed tags of one file.
    pub async fn tags(&self, path: &str) -> Result<Vec<Tag>> {
        let conn = self.connection().await?;
        let tags = collect(
            &conn,
            "SELECT m.namespace, m.key, m.value FROM metadata m
             JOIN files f ON f.id = m.file_id WHERE f.path = ?1 ORDER BY m.namespace, m.key",
            [path],
            |r| Ok(Tag { namespace: r.get(0)?, key: r.get(1)?, value: r.get(2)? }),
        )
        .await?;
        conn.release();
        Ok(tags)
    }

    /// Record freshly extracted files, replacing what was known about them.
    /// Edits that are still queued stay visible on top of the file's values.
    pub async fn store(&self, files: &[(FileEntry, Vec<Tag>)]) -> Result<()> {
        self.store_if(files, |_| true).await
    }

    /// Like [`Self::store`], except for files that are no longer as they were
    /// when `tags` were read, going by `is_current`.
    pub async fn store_if(
        &self,
        files: &[(FileEntry, Vec<Tag>)],
        is_current: impl Fn(&FileEntry) -> bool,
    ) -> Result<()> {
        let now = now_ms();
        write_tx!(self, |tx| {
            for (entry, tags) in files {
                let known = file_id(&tx, &entry.path).await?;
                let mut wanted: HashMap<(&str, &str), &str> = tags
                    .iter()
                    .map(|t| ((t.namespace.as_str(), t.key.as_str()), t.value.as_str()))
                    .collect();
                let queued = collect(
                    &tx,
                    "SELECT namespace, key, new_value FROM write_queue
                     WHERE file_id = ?1 AND status = 'pending' ORDER BY id",
                    [known],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .await?;
                // Only now: an edit that isn't among the queued ones any more
                // has changed the file by this time, and its value must not
                // be replaced with the one from before.
                if !is_current(entry) {
                    continue;
                }
                let id = upsert_file(&tx, entry, Some(&entry.signature), now).await?;
                for (namespace, key, value) in &queued {
                    let (namespace, key): (&String, &String) = (namespace, key);
                    let value: &Option<String> = value;
                    match value {
                        Some(v) => wanted.insert((namespace, key), v),
                        None => wanted.remove(&(namespace.as_str(), key.as_str())),
                    };
                }
                replace_metadata(&tx, id, &wanted, now).await?;
                refresh_search(&tx, id).await?;
            }
        })
    }

    /// Forget files, and everything below them if they were folders. Column
    /// choices are kept, since an unmounted drive looks just like a deletion.
    pub async fn remove(&self, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        write_tx!(self, |tx| {
            for path in paths {
                let (from, to) = subtree(path);
                tx.execute(
                    "DELETE FROM files WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
                    params![path.as_str(), from, to],
                )
                .await?;
            }
        })
    }

    /// Follow a rename or move on disk, including everything below a folder.
    pub async fn rename(&self, old: &str, new: &str) -> Result<()> {
        let (from, to) = subtree(old);
        let (parent, filename) = split_path(new);
        write_tx!(self, |tx| {
            // Whatever was indexed at the destination is gone from disk.
            let (stale_from, stale_to) = subtree(new);
            tx.execute(
                "DELETE FROM files WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
                params![new, stale_from, stale_to],
            )
            .await?;
            tx.execute(
                "UPDATE files SET path = ?2, parent = ?3, filename = ?4 WHERE path = ?1",
                params![old, new, parent, filename],
            )
            .await?;
            tx.execute(
                "UPDATE search SET name = ?2
                 WHERE file_id IN (SELECT id FROM files WHERE path = ?1)",
                params![new, filename],
            )
            .await?;
            for sql in [
                "UPDATE files SET path = ?2 || substr(path, length(?1) + 1),
                                  parent = ?2 || substr(parent, length(?1) + 1)
                 WHERE path >= ?3 AND path < ?4",
                "UPDATE folder_columns SET path = ?2 || substr(path, length(?1) + 1)
                 WHERE path = ?1 OR (path >= ?3 AND path < ?4)",
            ] {
                tx.execute(sql, params![old, new, from.as_str(), to.as_str()]).await?;
            }
        })
    }

    // ─── Search ─────────────────────────────────────────────────────────────

    /// Files whose name or metadata contain every word of `query`, best match
    /// first, optionally only those somewhere below `folder`.
    pub async fn search(
        &self,
        query: &str,
        folder: Option<&str>,
        columns: &[Column],
    ) -> Result<Vec<FileRow>> {
        let terms = search_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let (from, to) = folder.map(subtree).unwrap_or_default();
        let mut conn = self.connection().await?;
        let rows = {
            let tx = conn.begin().await?;
            let sql = "SELECT f.id, f.path, f.filename, f.file_kind, f.size_bytes, f.mtime, s.name, s.body
                 FROM search s JOIN files f ON f.id = s.file_id
                 WHERE fts_match(s.name, s.body, ?1)
                 ORDER BY fts_score(s.name, s.body, ?1) DESC";
            let mut hits = tx.query(sql, [fts_query(&terms)]).await?;
            let mut rows: Vec<(i64, FileRow)> = Vec::new();
            while let Some(r) = hits.next().await? {
                let path: String = r.get(1)?;
                if folder.is_some() && !(path >= from && path < to) {
                    continue;
                }
                // n-grams over-match slightly ("setsun" for "sunset").
                let text =
                    format!("{}\n{}", r.get::<String>(6)?, r.get::<String>(7)?).to_lowercase();
                if !terms.iter().all(|t| text.contains(t.as_str())) {
                    continue;
                }
                rows.push((
                    r.get(0)?,
                    FileRow {
                        path,
                        filename: r.get(2)?,
                        kind: FileKind::parse(&r.get::<String>(3)?),
                        size_bytes: r.get(4)?,
                        mtime: r.get(5)?,
                        values: vec![None; columns.len()],
                    },
                ));
                if rows.len() == SEARCH_LIMIT {
                    break;
                }
            }
            drop(hits);
            for (id, row) in &mut rows {
                for (column, value) in columns.iter().zip(&mut row.values) {
                    *value = metadata_value(&tx, *id, &column.namespace, &column.key).await?;
                }
            }
            tx.commit().await?;
            rows
        };
        conn.release();
        Ok(rows.into_iter().map(|(_, row)| row).collect())
    }

    // ─── Edits ──────────────────────────────────────────────────────────────

    /// Show an edit in the index right away and queue it for its files.
    /// Returns the batch to pass to [`Db::undo`].
    pub async fn queue_edits(
        &self,
        edits: &[(FileEntry, ColumnSpec, Option<String>)],
    ) -> Result<i64> {
        let now = now_ms();
        write_tx!(self, |tx| {
            let batch = next_batch(&tx).await?;
            for (file, column, value) in edits {
                let id = match file_id(&tx, &file.path).await? {
                    Some(id) => id,
                    None => upsert_file(&tx, file, None, now).await?,
                };
                let write = TagWrite {
                    namespace: column.namespace.clone(),
                    key: column.key.clone(),
                    value: value.clone(),
                    is_list: column.data_type == DataType::Tags,
                };
                queue_write(&tx, id, batch, column.write_dest, &write, now).await?;
            }
            batch
        })
    }

    /// Queue writes putting back the values a batch replaced. Returns how
    /// many files are affected; edits that failed have nothing to undo.
    pub async fn undo(&self, batch: i64) -> Result<usize> {
        let now = now_ms();
        write_tx!(self, |tx| {
            let edits = collect(
                &tx,
                "SELECT file_id, write_dest, namespace, key, old_value, is_list
                 FROM write_queue WHERE batch = ?1 AND status <> 'failed' ORDER BY id",
                [batch],
                |r| {
                    let write = TagWrite {
                        namespace: r.get(2)?,
                        key: r.get(3)?,
                        value: r.get(4)?,
                        is_list: r.get::<i64>(5)? != 0,
                    };
                    Ok((r.get::<i64>(0)?, WriteDest::parse(&r.get::<String>(1)?), write))
                },
            )
            .await?;
            let batch = next_batch(&tx).await?;
            for (file_id, dest, write) in &edits {
                queue_write(&tx, *file_id, batch, *dest, write, now).await?;
            }
            edits.len()
        })
    }

    /// Edits not yet written to their files, oldest first.
    pub async fn pending_writes(&self) -> Result<Vec<PendingWrite>> {
        let conn = self.connection().await?;
        let writes = collect(
            &conn,
            "SELECT q.id, f.path, q.write_dest, q.namespace, q.key, q.new_value, q.is_list
             FROM write_queue q JOIN files f ON f.id = q.file_id
             WHERE q.status = 'pending' ORDER BY q.id",
            (),
            |r| {
                Ok(PendingWrite {
                    id: r.get(0)?,
                    path: r.get(1)?,
                    dest: WriteDest::parse(&r.get::<String>(2)?),
                    write: TagWrite {
                        namespace: r.get(3)?,
                        key: r.get(4)?,
                        value: r.get(5)?,
                        is_list: r.get::<i64>(6)? != 0,
                    },
                })
            },
        )
        .await?;
        conn.release();
        Ok(writes)
    }

    /// Record the outcome of a write. A failed one puts the previous value
    /// back in the index, unless the user has edited the field again since.
    pub async fn finish_write(&self, id: i64, error: Option<&str>) -> Result<()> {
        write_tx!(self, |tx| {
            let status = if error.is_some() { "failed" } else { "complete" };
            tx.execute(
                "UPDATE write_queue SET status = ?2, error_msg = ?3 WHERE id = ?1",
                params![id, status, error],
            )
            .await?;
            if error.is_some() {
                let failed = collect(
                    &tx,
                    "SELECT file_id, namespace, key, old_value FROM write_queue q WHERE id = ?1
                       AND NOT EXISTS (SELECT 1 FROM write_queue n
                           WHERE n.file_id = q.file_id AND n.namespace = q.namespace
                             AND n.key = q.key AND n.id > q.id)",
                    [id],
                    |r| {
                        Ok((
                            r.get::<i64>(0)?,
                            r.get::<String>(1)?,
                            r.get::<String>(2)?,
                            r.get::<Option<String>>(3)?,
                        ))
                    },
                )
                .await?;
                for (file_id, namespace, key, old) in &failed {
                    set_metadata(&tx, *file_id, namespace, key, old.as_deref(), now_ms()).await?;
                    refresh_search(&tx, *file_id).await?;
                }
            }
        })
    }

    // ─── Columns, views and settings ────────────────────────────────────────

    pub async fn columns(&self) -> Result<Vec<Column>> {
        let conn = self.connection().await?;
        let columns = load_columns(&conn).await?;
        conn.release();
        Ok(columns)
    }

    /// Save column definitions, updating those that exist for the same tag.
    pub async fn save_columns(&self, specs: &[ColumnSpec]) -> Result<Vec<Column>> {
        let now = now_ms();
        write_tx!(self, |tx| {
            for spec in specs {
                insert_column(&tx, spec, now).await?;
            }
            let all = load_columns(&tx).await?;
            specs
                .iter()
                .filter_map(|s| {
                    all.iter().find(|c| c.namespace == s.namespace && c.key == s.key).cloned()
                })
                .collect::<Vec<_>>()
        })
    }

    pub async fn set_column_width(&self, id: i64, width_px: i64) -> Result<()> {
        write_tx!(self, |tx| {
            tx.execute("UPDATE columns SET width_px = ?2 WHERE id = ?1", [id, width_px]).await?;
        })
    }

    pub async fn folder_columns(&self, folder: &str) -> Result<Vec<Column>> {
        let conn = self.connection().await?;
        let ids: Option<String> =
            scalar(&conn, "SELECT column_ids FROM folder_columns WHERE path = ?1", [folder])
                .await?;
        let columns = match ids {
            Some(ids) => pick_columns(&load_columns(&conn).await?, &parse_ids(&ids)),
            None => Vec::new(),
        };
        conn.release();
        Ok(columns)
    }

    pub async fn set_folder_columns(&self, folder: &str, ids: &[i64]) -> Result<()> {
        let ids = format_ids(ids);
        write_tx!(self, |tx| {
            tx.execute(
                "INSERT INTO folder_columns (path, column_ids) VALUES (?1, ?2)
                 ON CONFLICT(path) DO UPDATE SET column_ids = excluded.column_ids",
                [folder, ids.as_str()],
            )
            .await?;
        })
    }

    pub async fn views(&self) -> Result<Vec<View>> {
        let conn = self.connection().await?;
        let views = collect(&conn, "SELECT name, column_ids FROM views ORDER BY name", (), |r| {
            Ok(View { name: r.get(0)?, column_ids: parse_ids(&r.get::<String>(1)?) })
        })
        .await?;
        conn.release();
        Ok(views)
    }

    pub async fn save_view(&self, view: &View) -> Result<()> {
        let (now, ids) = (now_ms(), format_ids(&view.column_ids));
        write_tx!(self, |tx| {
            tx.execute(
                "INSERT INTO views (name, column_ids, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(name) DO UPDATE SET
                   column_ids = excluded.column_ids, updated_at = excluded.updated_at",
                params![view.name.as_str(), ids.as_str(), now],
            )
            .await?;
        })
    }

    pub async fn delete_view(&self, name: &str) -> Result<()> {
        write_tx!(self, |tx| {
            tx.execute("DELETE FROM views WHERE name = ?1", [name]).await?;
        })
    }

    pub async fn setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.connection().await?;
        let value = scalar(&conn, "SELECT value FROM settings WHERE key = ?1", [key]).await?;
        conn.release();
        Ok(value)
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        write_tx!(self, |tx| {
            tx.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [key, value],
            )
            .await?;
        })
    }

    async fn import(&self, legacy: &Legacy) -> Result<()> {
        let now = now_ms();
        write_tx!(self, |tx| {
            // Old ids are remapped: two old columns may now be the same one.
            let mut ids: HashMap<i64, i64> = HashMap::new();
            for (old_id, spec) in &legacy.columns {
                insert_column(&tx, spec, now).await?;
                let id = scalar(
                    &tx,
                    "SELECT id FROM columns WHERE namespace = ?1 AND key = ?2",
                    [spec.namespace.as_str(), spec.key.as_str()],
                )
                .await?;
                ids.extend(id.map(|id: i64| (*old_id, id)));
            }
            let remap = |old: &[i64]| {
                let new: Vec<i64> = old.iter().filter_map(|id| ids.get(id).copied()).collect();
                format_ids(&new)
            };
            for (path, columns) in &legacy.folder_columns {
                tx.execute(
                    "INSERT OR REPLACE INTO folder_columns (path, column_ids) VALUES (?1, ?2)",
                    [path.as_str(), remap(columns).as_str()],
                )
                .await?;
            }
            for view in &legacy.views {
                tx.execute(
                    "INSERT OR REPLACE INTO views (name, column_ids, updated_at)
                     VALUES (?1, ?2, ?3)",
                    params![view.name.as_str(), remap(&view.column_ids), now],
                )
                .await?;
            }
            for (file, write) in &legacy.pending {
                let id = upsert_file(&tx, file, None, now).await?;
                let batch = next_batch(&tx).await?;
                queue_write(&tx, id, batch, WriteDest::Embedded, write, now).await?;
            }
        })
    }
}

async fn build(path: &Path) -> Result<turso::Database> {
    let path = path
        .to_str()
        .ok_or_else(|| Error::Misuse("the index path is not valid UTF-8".to_owned()))?;
    // Index methods are how Turso implements `USING fts`.
    Builder::new_local(path).experimental_index_method(true).build().await
}

// ─── Query helpers ──────────────────────────────────────────────────────────

async fn collect<T>(
    conn: &Connection,
    sql: &str,
    params: impl IntoParams,
    map: impl Fn(&Row) -> Result<T>,
) -> Result<Vec<T>> {
    let mut rows = conn.prepare_cached(sql).await?.query(params).await?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        out.push(map(&row)?);
    }
    Ok(out)
}

/// The first column of the first row; `None` if there is no row or it is NULL.
async fn scalar<T>(conn: &Connection, sql: &str, params: impl IntoParams) -> Result<Option<T>>
where
    Option<T>: turso::core::types::FromValue,
{
    let rows = collect(conn, sql, params, |r| r.get::<Option<T>>(0)).await?;
    Ok(rows.into_iter().next().flatten())
}

async fn run(conn: &Connection, sql: &str, params: impl IntoParams) -> Result<u64> {
    conn.prepare_cached(sql).await?.execute(params).await
}

// ─── Statements shared by several transactions ──────────────────────────────

async fn file_id(conn: &Connection, path: &str) -> Result<Option<i64>> {
    scalar(conn, "SELECT id FROM files WHERE path = ?1", [path]).await
}

async fn upsert_file(
    conn: &Connection,
    file: &FileEntry,
    signature: Option<&str>,
    now: i64,
) -> Result<i64> {
    run(
        conn,
        "INSERT INTO files
            (path, parent, filename, file_kind, size_bytes, mtime, signature, indexed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(path) DO UPDATE SET
            file_kind = excluded.file_kind, size_bytes = excluded.size_bytes,
            mtime = excluded.mtime, signature = excluded.signature,
            indexed_at = excluded.indexed_at",
        params![
            file.path.as_str(),
            file.parent.as_str(),
            file.filename.as_str(),
            file.kind.as_str(),
            file.size_bytes,
            file.mtime,
            signature,
            now
        ],
    )
    .await?;
    file_id(conn, &file.path).await?.ok_or(Error::QueryReturnedNoRows)
}

async fn metadata_value(
    conn: &Connection,
    file_id: i64,
    namespace: &str,
    key: &str,
) -> Result<Option<String>> {
    scalar(
        conn,
        "SELECT value FROM metadata WHERE file_id = ?1 AND namespace = ?2 AND key = ?3",
        params![file_id, namespace, key],
    )
    .await
}

async fn set_metadata(
    conn: &Connection,
    file_id: i64,
    namespace: &str,
    key: &str,
    value: Option<&str>,
    now: i64,
) -> Result<()> {
    match value {
        Some(value) => {
            run(
                conn,
                "INSERT INTO metadata (file_id, namespace, key, value, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(file_id, namespace, key) DO UPDATE SET
                   value = excluded.value, updated_at = excluded.updated_at",
                params![file_id, namespace, key, value, now],
            )
            .await?
        }
        None => {
            run(
                conn,
                "DELETE FROM metadata WHERE file_id = ?1 AND namespace = ?2 AND key = ?3",
                params![file_id, namespace, key],
            )
            .await?
        }
    };
    Ok(())
}

/// Make a file's metadata match `wanted`, touching only what differs.
async fn replace_metadata(
    conn: &Connection,
    file_id: i64,
    wanted: &HashMap<(&str, &str), &str>,
    now: i64,
) -> Result<()> {
    let current: Vec<(String, String, String)> = collect(
        conn,
        "SELECT namespace, key, value FROM metadata WHERE file_id = ?1",
        [file_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .await?;
    let mut unchanged = HashSet::new();
    for (namespace, key, value) in &current {
        match wanted.get(&(namespace.as_str(), key.as_str())) {
            Some(v) if v == value => {
                unchanged.insert((namespace.as_str(), key.as_str()));
            }
            Some(_) => {}
            None => set_metadata(conn, file_id, namespace, key, None, now).await?,
        }
    }
    for (&(namespace, key), &value) in wanted {
        if !unchanged.contains(&(namespace, key)) {
            set_metadata(conn, file_id, namespace, key, Some(value), now).await?;
        }
    }
    Ok(())
}

/// Bring a file's full-text entry in line with its name and metadata.
async fn refresh_search(conn: &Connection, file_id: i64) -> Result<()> {
    // Descriptive tags are worth searching; technical readings like
    // thumbnail offsets and colour matrices only add noise.
    const SKIPPED: [&str; 4] = ["File", "ICC_Profile", "Composite", "MakerNotes"];
    const MAX_VALUE: usize = 1000;
    const MAX_BODY: usize = 8000;

    let Some(name): Option<String> =
        scalar(conn, "SELECT filename FROM files WHERE id = ?1", [file_id]).await?
    else {
        return Ok(());
    };
    let tags: Vec<(String, String)> = collect(
        conn,
        "SELECT namespace, value FROM metadata WHERE file_id = ?1 ORDER BY namespace, key",
        [file_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .await?;
    let mut body = String::new();
    let mut seen = HashSet::new();
    for (namespace, value) in &tags {
        let searchable = value.chars().any(char::is_alphabetic) && value.len() <= MAX_VALUE;
        if SKIPPED.contains(&namespace.as_str()) || !searchable || !seen.insert(value) {
            continue;
        }
        if body.len() + value.len() > MAX_BODY {
            break;
        }
        body.push_str(value);
        body.push('\n');
    }
    // The WHERE keeps an unchanged entry from being reindexed.
    run(
        conn,
        "INSERT INTO search (file_id, name, body) VALUES (?1, ?2, ?3)
         ON CONFLICT(file_id) DO UPDATE SET name = excluded.name, body = excluded.body
         WHERE name <> excluded.name OR body <> excluded.body",
        params![file_id, name, body],
    )
    .await?;
    Ok(())
}

async fn next_batch(conn: &Connection) -> Result<i64> {
    Ok(scalar::<i64>(conn, "SELECT max(batch) FROM write_queue", ()).await?.unwrap_or(0) + 1)
}

async fn queue_write(
    conn: &Connection,
    file_id: i64,
    batch: i64,
    dest: WriteDest,
    write: &TagWrite,
    now: i64,
) -> Result<()> {
    let old = metadata_value(conn, file_id, &write.namespace, &write.key).await?;
    run(
        conn,
        "INSERT INTO write_queue
            (batch, file_id, namespace, key, is_list, write_dest, old_value, new_value, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            batch,
            file_id,
            write.namespace.as_str(),
            write.key.as_str(),
            i64::from(write.is_list),
            dest.as_str(),
            old,
            write.value.as_deref(),
            now
        ],
    )
    .await?;
    set_metadata(conn, file_id, &write.namespace, &write.key, write.value.as_deref(), now).await?;
    refresh_search(conn, file_id).await
}

async fn insert_column(conn: &Connection, spec: &ColumnSpec, now: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO columns (label, namespace, key, data_type, write_dest, width_px, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(namespace, key) DO UPDATE SET
           label = excluded.label, data_type = excluded.data_type,
           write_dest = excluded.write_dest, width_px = excluded.width_px",
        params![
            spec.label.as_str(),
            spec.namespace.as_str(),
            spec.key.as_str(),
            spec.data_type.as_str(),
            spec.write_dest.as_str(),
            spec.width_px,
            now
        ],
    )
    .await?;
    Ok(())
}

async fn load_columns(conn: &Connection) -> Result<Vec<Column>> {
    collect(
        conn,
        "SELECT id, label, namespace, key, data_type, write_dest, width_px
         FROM columns ORDER BY id",
        (),
        |r| Ok(Column { id: r.get(0)?, spec: column_spec(r)? }),
    )
    .await
}

/// Read a column definition from fields 1 to 6 of a row.
fn column_spec(r: &Row) -> Result<ColumnSpec> {
    Ok(ColumnSpec {
        label: r.get(1)?,
        namespace: r.get(2)?,
        key: r.get(3)?,
        data_type: DataType::parse(&r.get::<String>(4)?),
        write_dest: WriteDest::parse(&r.get::<String>(5)?),
        width_px: r.get(6)?,
    })
}

fn pick_columns(all: &[Column], ids: &[i64]) -> Vec<Column> {
    ids.iter().filter_map(|id| all.iter().find(|c| c.id == *id).cloned()).collect()
}

fn parse_ids(json: &str) -> Vec<i64> {
    serde_json::from_str(json).unwrap_or_default()
}

fn format_ids(ids: &[i64]) -> String {
    serde_json::json!(ids).to_string()
}

/// The half-open range of paths strictly below `folder`.
fn subtree(folder: &str) -> (String, String) {
    let base = folder.trim_end_matches('/');
    // '0' is the character after '/'.
    (format!("{base}/"), format!("{base}0"))
}

/// Split an absolute path into its parent folder and file name.
pub fn split_path(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some(("", name)) => ("/", name),
        Some((parent, name)) => (parent, name),
        None => ("", path),
    }
}

/// Lower-cased words to look for. Single characters are below the size of an
/// n-gram and would match nothing, so they are left out.
fn search_terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|t| t.replace(['"', '\\'], "").to_lowercase())
        .filter(|t| t.chars().count() >= 2)
        .collect()
}

/// Quoting each term keeps characters like `:` and `-` from being read as
/// query syntax.
fn fts_query(terms: &[String]) -> String {
    terms.iter().map(|t| format!("\"{t}\"")).collect::<Vec<_>>().join(" AND ")
}

// ─── Upgrading from the Tauri version ───────────────────────────────────────

/// What is worth keeping from an old index. Its `files` and `metadata` are
/// rebuilt instead: the old indexer stored tags without their namespaces.
struct Legacy {
    columns: Vec<(i64, ColumnSpec)>,
    folder_columns: Vec<(String, Vec<i64>)>,
    views: Vec<View>,
    pending: Vec<(FileEntry, TagWrite)>,
}

/// If `path` holds an index from before schema 4, move it out of the way.
async fn set_aside_legacy(path: &Path, legacy: &Path) -> anyhow::Result<()> {
    // A database that has been in MVCC mode says so in its header. Checking
    // there saves opening the index twice on every start.
    const MVCC_FORMAT: u8 = 255;
    let mut header = [0; 20];
    let read = std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut header));
    if read.is_err() || header[18] == MVCC_FORMAT {
        return Ok(());
    }
    let database = build(path)
        .await
        .with_context(|| format!("Cannot open {} (is Nomen already running?)", path.display()))?;
    let conn = database.connect()?;
    let version: i64 = scalar(&conn, "PRAGMA user_version", ()).await?.unwrap_or(0);
    drop((conn, database));
    if !(1..SCHEMA_VERSION).contains(&version) {
        return Ok(());
    }
    if legacy.exists() {
        bail!("Cannot upgrade the index: {} already exists", legacy.display());
    }
    let wal = |p: &Path| PathBuf::from(format!("{}-wal", p.display()));
    if wal(path).exists() {
        std::fs::rename(wal(path), wal(legacy))?;
    }
    std::fs::rename(path, legacy)?;
    Ok(())
}

async fn read_legacy(path: &Path) -> Result<Legacy> {
    let database = build(path).await?;
    let conn = database.connect()?;
    let has_folder_columns: Option<i64> = scalar(
        &conn,
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'folder_columns'",
        (),
    )
    .await?;
    Ok(Legacy {
        columns: collect(
            &conn,
            "SELECT id, label, namespace, key, data_type, write_dest, width_px FROM columns",
            (),
            |r| Ok((r.get(0)?, column_spec(r)?)),
        )
        .await?,
        folder_columns: match has_folder_columns {
            Some(_) => {
                collect(&conn, "SELECT path, column_ids FROM folder_columns", (), |r| {
                    Ok((r.get(0)?, parse_ids(&r.get::<String>(1)?)))
                })
                .await?
            }
            None => Vec::new(),
        },
        views: collect(&conn, "SELECT name, columns_json FROM views", (), |r| {
            let json: serde_json::Value =
                serde_json::from_str(&r.get::<String>(1)?).unwrap_or_default();
            let ids = json.as_array().into_iter().flatten();
            Ok(View {
                name: r.get(0)?,
                column_ids: ids
                    .filter_map(|c| c.as_i64().or_else(|| c["columnId"].as_i64()))
                    .collect(),
            })
        })
        .await?,
        pending: collect(
            &conn,
            "SELECT f.path, f.filename, f.file_kind, f.size_bytes, f.mtime,
                    q.namespace, q.key, q.new_value
             FROM write_queue q JOIN files f ON f.id = q.file_id
             WHERE q.status = 'pending' ORDER BY q.id",
            (),
            |r| {
                let path: String = r.get(0)?;
                let file = FileEntry {
                    parent: split_path(&path).0.to_owned(),
                    path,
                    filename: r.get(1)?,
                    kind: FileKind::parse(&r.get::<String>(2)?),
                    size_bytes: r.get(3)?,
                    mtime: r.get(4)?,
                    signature: String::new(),
                };
                let write = TagWrite {
                    namespace: r.get(5)?,
                    key: r.get(6)?,
                    value: r.get(7)?,
                    is_list: false,
                };
                Ok((file, write))
            },
        )
        .await?,
    })
}

#[cfg(test)]
mod tests;
