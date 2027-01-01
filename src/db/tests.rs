use super::*;

async fn open() -> (tempfile::TempDir, Db) {
    let dir = tempfile::tempdir().unwrap();
    let db = Db::open(dir.path()).await.unwrap();
    (dir, db)
}

fn file(path: &str) -> FileEntry {
    let (parent, filename) = split_path(path);
    FileEntry {
        path: path.into(),
        parent: parent.into(),
        filename: filename.into(),
        kind: FileKind::classify(Path::new(path), false),
        size_bytes: Some(1),
        mtime: 1,
        signature: "1".into(),
    }
}

async fn queue_edit(
    db: &Db,
    files: &[FileEntry],
    column: &ColumnSpec,
    value: Option<&str>,
) -> Result<i64> {
    let edit = |f: &FileEntry| (f.clone(), column.clone(), value.map(str::to_owned));
    db.queue_edits(&files.iter().map(edit).collect::<Vec<_>>()).await
}

fn tag(name: &str, value: &str) -> Tag {
    let (namespace, key) = name.split_once(':').unwrap();
    Tag { namespace: namespace.into(), key: key.into(), value: value.into() }
}

fn title() -> ColumnSpec {
    ColumnSpec::from_tag("Title", "XMP:Title", DataType::Text, false).unwrap()
}

async fn title_of(db: &Db, path: &str) -> Option<String> {
    db.tags(path).await.unwrap().into_iter().find(|t| t.key == "Title").map(|t| t.value)
}

async fn names(db: &Db, query: &str) -> Vec<String> {
    let rows = db.search(query, None, &[]).await.unwrap();
    rows.into_iter().map(|r| r.filename).collect()
}

#[tokio::test]
async fn database_is_in_mvcc_mode_and_stays_so() {
    let (dir, db) = open().await;
    db.store(&[(file("/d/a.jpg"), vec![tag("XMP:Title", "Sunset")])]).await.unwrap();
    drop(db);
    let db = Db::open(dir.path()).await.unwrap();
    let conn = db.connection().await.unwrap();
    let mode: Option<String> = scalar(&conn, "PRAGMA journal_mode", ()).await.unwrap();
    assert_eq!(mode.as_deref(), Some("mvcc"));
    assert_eq!(names(&db, "sunset").await, ["a.jpg"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn writers_run_concurrently_without_losing_anything() {
    let (_dir, db) = open().await;
    let mut tasks = tokio::task::JoinSet::new();
    for writer in 0..8 {
        let db = db.clone();
        tasks.spawn(async move {
            for batch in 0..5 {
                let files: Vec<_> = (0..10)
                    .map(|i| {
                        let path = format!("/d{writer}/{batch}-{i}.jpg");
                        (file(&path), vec![tag("XMP:Title", &format!("writer{writer}"))])
                    })
                    .collect();
                db.store(&files).await.unwrap();
                // Every writer also fights over one and the same row.
                db.set_setting("contended", &format!("{writer}")).await.unwrap();
            }
        });
    }
    tasks.join_all().await;
    for writer in 0..8 {
        assert_eq!(db.signatures(&format!("/d{writer}")).await.unwrap().len(), 50);
        assert_eq!(names(&db, &format!("writer{writer}")).await.len(), 50);
    }
}

#[tokio::test]
async fn open_transactions_do_not_block_and_keep_their_snapshot() {
    let (_dir, db) = open().await;
    db.set_setting("k", "before").await.unwrap();
    let mut conn = db.connection().await.unwrap();
    let tx = conn.begin().await.unwrap();
    let read = "SELECT value FROM settings WHERE key = 'k'";
    assert_eq!(scalar(&tx, read, ()).await.unwrap(), Some("before".to_owned()));

    // Both a write and a read go ahead while the transaction is open.
    db.set_setting("k", "after").await.unwrap();
    assert_eq!(db.setting("k").await.unwrap().as_deref(), Some("after"));
    assert_eq!(scalar(&tx, read, ()).await.unwrap(), Some("before".to_owned()));
}

#[tokio::test]
async fn conflicting_transactions_are_detected() {
    let (_dir, db) = open().await;
    db.set_setting("k", "0").await.unwrap();
    let (mut a, mut b) = (db.connection().await.unwrap(), db.connection().await.unwrap());
    let (ta, tb) = (a.begin().await.unwrap(), b.begin().await.unwrap());
    let sql = "UPDATE settings SET value = ?1 WHERE key = 'k'";
    ta.execute(sql, ["a"]).await.unwrap();
    let second = async {
        tb.execute(sql, ["b"]).await?;
        ta.commit().await?;
        tb.commit().await
    };
    let error = second.await.expect_err("both transactions wrote the same row");
    assert!(is_conflict(&error), "not recognised as a conflict: {error:?}");
}

#[tokio::test]
async fn search_matches_parts_of_names_and_values() {
    let (_dir, db) = open().await;
    db.store(&[
        (
            file("/d/IMG_1234.jpg"),
            vec![tag("XMP:Title", "Golden sunset"), tag("EXIF:Model", "EOS R5")],
        ),
        (file("/d/sunset_beach.png"), vec![]),
        (file("/d/sub/setsun.txt"), vec![]),
        (file("/dx/Björk.mp3"), vec![tag("ID3:Album", "Début: a-side")]),
    ])
    .await
    .unwrap();

    assert_eq!(names(&db, "sunset").await, ["sunset_beach.png", "IMG_1234.jpg"]);
    assert_eq!(names(&db, "suns gold").await, ["IMG_1234.jpg"]);
    assert_eq!(names(&db, "img_12").await, ["IMG_1234.jpg"]);
    assert_eq!(names(&db, "BJÖ").await, ["Björk.mp3"]);
    assert_eq!(names(&db, "eos png").await, [""; 0]);
    // Query syntax is taken literally, and never an error.
    assert_eq!(names(&db, "début: a-side").await, ["Björk.mp3"]);
    for odd in ["\"", "a:b", "*", "(", "AND", "x OR", "\\", "+-"] {
        names(&db, odd).await;
    }

    let below = db.search("set", Some("/d"), &[]).await.unwrap();
    assert!(below.len() == 3 && below.iter().all(|r| r.path.starts_with("/d/")));
}

#[tokio::test]
async fn search_follows_changes() {
    let (_dir, db) = open().await;
    db.store(&[(file("/d/a.jpg"), vec![tag("XMP:Title", "zebra")])]).await.unwrap();
    queue_edit(&db, &[file("/d/a.jpg")], &title(), Some("giraffe")).await.unwrap();
    assert!(names(&db, "zebra").await.is_empty());
    assert_eq!(names(&db, "giraffe").await, ["a.jpg"]);
    db.rename("/d/a.jpg", "/d/renamed.jpg").await.unwrap();
    assert_eq!(names(&db, "renamed").await, ["renamed.jpg"]);
    db.remove(&["/d/renamed.jpg".into()]).await.unwrap();
    assert!(names(&db, "giraffe").await.is_empty());
}

#[tokio::test]
async fn folder_renames_reach_everything_below() {
    let (_dir, db) = open().await;
    for path in ["/r/old/a.jpg", "/r/old/deep/b.jpg", "/r/older/c.jpg", "/r/o%/d.jpg"] {
        db.store(&[(file(path), vec![])]).await.unwrap();
    }
    let columns = db.save_columns(&[title()]).await.unwrap();
    db.set_folder_columns("/r/old/deep", &[columns[0].id]).await.unwrap();
    db.rename("/r/old", "/r/Übung").await.unwrap();

    assert!(db.signatures("/r/old").await.unwrap().is_empty());
    assert!(db.signatures("/r/Übung").await.unwrap().contains_key("/r/Übung/a.jpg"));
    assert!(db.signatures("/r/Übung/deep").await.unwrap().contains_key("/r/Übung/deep/b.jpg"));
    assert_eq!(db.folder_columns("/r/Übung/deep").await.unwrap(), columns);
    assert_eq!(db.signatures("/r/older").await.unwrap().len(), 1);

    db.remove(&["/r/o%".into()]).await.unwrap();
    assert_eq!(db.signatures("/r/older").await.unwrap().len(), 1);
}

#[tokio::test]
async fn queued_edits_survive_reindexing() {
    let (_dir, db) = open().await;
    let f = file("/d/a.jpg");
    let stored = [(f.clone(), vec![tag("XMP:Title", "old")])];
    db.store(&stored).await.unwrap();
    queue_edit(&db, std::slice::from_ref(&f), &title(), Some("new")).await.unwrap();
    db.store(&stored).await.unwrap();
    assert_eq!(title_of(&db, &f.path).await.as_deref(), Some("new"));
    assert_eq!(db.pending_writes().await.unwrap().len(), 1);
}

#[tokio::test]
async fn failed_edits_are_reverted_unless_superseded() {
    let (_dir, db) = open().await;
    let f = [file("/d/a.jpg")];
    db.store(&[(f[0].clone(), vec![tag("XMP:Title", "old")])]).await.unwrap();

    queue_edit(&db, &f, &title(), Some("first")).await.unwrap();
    queue_edit(&db, &f, &title(), Some("second")).await.unwrap();
    let pending = db.pending_writes().await.unwrap();
    db.finish_write(pending[0].id, Some("disk full")).await.unwrap();
    assert_eq!(title_of(&db, "/d/a.jpg").await.as_deref(), Some("second"));
    db.finish_write(pending[1].id, Some("disk full")).await.unwrap();
    assert_eq!(title_of(&db, "/d/a.jpg").await.as_deref(), Some("first"));
}

#[tokio::test]
async fn undo_restores_each_files_own_value() {
    let (_dir, db) = open().await;
    let files = [file("/d/a.jpg"), file("/d/b.jpg")];
    db.store(&[(files[0].clone(), vec![tag("XMP:Title", "A")]), (files[1].clone(), vec![])])
        .await
        .unwrap();
    let batch = queue_edit(&db, &files, &title(), Some("same")).await.unwrap();
    assert_eq!(title_of(&db, "/d/b.jpg").await.as_deref(), Some("same"));
    assert_eq!(db.undo(batch).await.unwrap(), 2);
    assert_eq!(title_of(&db, "/d/a.jpg").await.as_deref(), Some("A"));
    assert_eq!(title_of(&db, "/d/b.jpg").await, None);
}

/// Build a database the way the Tauri version did.
async fn legacy_database(dir: &Path) {
    let db = Builder::new_local(dir.join(DB_FILE).to_str().unwrap()).build().await.unwrap();
    let conn = db.connect().unwrap();
    for sql in [
        "CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, filename TEXT NOT NULL,
            extension TEXT, size_bytes INTEGER, mtime INTEGER NOT NULL, file_kind TEXT NOT NULL)",
        "CREATE TABLE columns (id INTEGER PRIMARY KEY, label TEXT, namespace TEXT, key TEXT,
            data_type TEXT, write_dest TEXT, width_px INTEGER)",
        "CREATE TABLE folder_columns (path TEXT NOT NULL PRIMARY KEY, column_ids TEXT NOT NULL)",
        "CREATE TABLE views (id INTEGER PRIMARY KEY, name TEXT, columns_json TEXT)",
        "CREATE TABLE write_queue (id INTEGER PRIMARY KEY, file_id INTEGER, namespace TEXT, key TEXT,
            new_value TEXT, status TEXT)",
        "INSERT INTO files VALUES (7, '/d/a.jpg', 'a.jpg', 'jpg', 5, 1, 'image')",
        "INSERT INTO columns VALUES (4, 'Title', 'XMP', 'Title', 'text', 'embedded_xmp', 222),
                                    (9, 'Make', 'EXIF', 'Make', 'text', 'embedded_xmp', 90)",
        "INSERT INTO folder_columns VALUES ('/d', '[9,4]')",
        "INSERT INTO views VALUES (1, 'Mine', '[{\"columnId\":4,\"widthPx\":1}]')",
        "INSERT INTO write_queue VALUES (1, 7, 'XMP', 'Title', 'unsaved', 'pending'),
                                        (2, 7, 'XMP', 'Title', 'done', 'complete')",
        "PRAGMA user_version = 3",
    ] {
        conn.execute(sql, ()).await.unwrap();
    }
}

#[tokio::test]
async fn old_index_is_imported_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    legacy_database(dir.path()).await;
    for _ in 0..2 {
        let db = Db::open(dir.path()).await.unwrap();
        let columns = db.folder_columns("/d").await.unwrap();
        let labels: Vec<_> = columns.iter().map(|c| (c.label.as_str(), c.width_px)).collect();
        assert_eq!(labels, [("Make", 90), ("Title", 222)]);
        assert_eq!(db.views().await.unwrap()[0].column_ids, [columns[1].id]);
        let pending = db.pending_writes().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].write.value.as_deref(), Some("unsaved"));
    }
    assert!(dir.path().join(LEGACY_FILE).exists());
}
