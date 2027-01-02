//! The engine against real files: indexing, write-back, undo and watching.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use nomen::engine::{Clash, Engine, Event, Transfer, Transferred};
use nomen::model::*;
use nomen::preview::Previews;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{sleep, timeout};

struct App {
    engine: Engine,
    events: UnboundedReceiver<Event>,
    folder: String,
    _dir: tempfile::TempDir,
}

fn copy_fixtures(to: &Path) {
    fs::create_dir_all(to.join("subfolder")).unwrap();
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("nomen-test-fixtures");
    for name in ["audio.mp3", "document.pdf", "photo.jpg", "plain.txt", "subfolder/nested.jpg"] {
        fs::copy(from.join(name), to.join(name)).unwrap();
    }
}

impl App {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let files = dir.path().join("files");
        copy_fixtures(&files);
        let (engine, events) =
            Engine::open(&dir.path().join("data"), Previews::new(None)).await.unwrap();
        Self { engine, events, folder: files.to_str().unwrap().into(), _dir: dir }
    }

    fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.folder)
    }

    async fn add_columns(&self, tags: &[(&str, DataType)]) -> Vec<Column> {
        let specs: Vec<_> =
            tags.iter().map(|(tag, kind)| ColumnSpec::from_tag("", tag, *kind).unwrap()).collect();
        let columns = self.engine.db().save_columns(&specs).await.unwrap();
        let ids: Vec<_> = columns.iter().map(|c| c.id).collect();
        self.engine.db().set_folder_columns(&self.folder, &ids).await.unwrap();
        columns
    }

    async fn rows(&self) -> HashMap<String, FileRow> {
        let listing = self.engine.list(&self.folder).await.unwrap();
        listing.rows.into_iter().map(|r| (r.filename.clone(), r)).collect()
    }

    async fn value(&self, name: &str) -> Option<String> {
        self.rows().await[name].values[0].clone()
    }

    async fn wait_for(&mut self, wanted: impl Fn(&Event) -> bool) -> Event {
        timeout(Duration::from_secs(20), async {
            loop {
                let event = self.events.recv().await.unwrap();
                if wanted(&event) {
                    return event;
                }
            }
        })
        .await
        .expect("the expected event never came")
    }

    async fn open_and_index(&mut self) {
        let folder = self.folder.clone();
        self.engine.open_folder(&folder).await.unwrap();
        self.wait_for(|e| matches!(e, Event::Indexing { done, total, .. } if done == total)).await;
    }
}

/// Read a tag straight from the file, bypassing the index.
fn on_disk(path: &str, key: &str) -> Option<String> {
    let tags = nomen::metadata::Metadata::default().read(Path::new(path));
    tags.into_iter().find(|t| t.key == key).map(|t| t.value)
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_a_folder_lists_it_at_once_and_then_fills_in_metadata() {
    let mut app = App::start().await;
    app.add_columns(&[("XMP:Creator", DataType::Text), ("PDF:PageCount", DataType::Text)]).await;
    let folder = app.folder.clone();
    let listing = app.engine.open_folder(&folder).await.unwrap();
    assert_eq!(listing.rows.len(), 5);
    app.wait_for(|e| matches!(e, Event::Indexing { done: 5, total: 5, .. })).await;

    let rows = app.rows().await;
    assert_eq!(rows["document.pdf"].values, [Some("Charles Clogg".into()), Some("1".into())]);
    assert_eq!(rows["plain.txt"].values, [None, None]);
    assert!(rows["subfolder"].is_folder());

    let hits = app.engine.search("clogg", None, &[]).await.unwrap();
    assert_eq!(hits[0].filename, "document.pdf");
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_show_immediately_reach_the_file_and_can_be_undone() {
    let mut app = App::start().await;
    let columns = app.add_columns(&[("XMP:Title", DataType::Text)]).await;
    app.open_and_index().await;
    let paths = vec![app.path("photo.jpg"), app.path("document.pdf")];

    app.engine.edit(vec![paths[0].clone()], &columns[0], "First").await.unwrap();
    assert_eq!(app.value("photo.jpg").await.as_deref(), Some("First"));
    app.engine.edit(paths.clone(), &columns[0], "Both").await.unwrap();
    app.engine.settle().await.unwrap();
    for path in &paths {
        assert_eq!(on_disk(path, "Title").as_deref(), Some("Both"));
    }

    assert_eq!(app.engine.undo().await.unwrap(), Some(2));
    app.engine.settle().await.unwrap();
    assert_eq!(on_disk(&paths[0], "Title").as_deref(), Some("First"));
    assert_eq!(on_disk(&paths[1], "Title"), None);
    assert_eq!(app.engine.undo().await.unwrap(), Some(1));
    app.engine.settle().await.unwrap();
    assert_eq!(on_disk(&paths[0], "Title"), None);
    assert_eq!(app.engine.undo().await.unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn impossible_edits_are_reported_and_reverted() {
    let mut app = App::start().await;
    let columns = app.add_columns(&[("XMP:Title", DataType::Text)]).await;
    app.open_and_index().await;
    let path = app.path("plain.txt");
    app.engine.edit(vec![path.clone()], &columns[0], "x").await.unwrap();
    let event = app.wait_for(|e| matches!(e, Event::WriteFailed { .. })).await;
    assert!(matches!(event, Event::WriteFailed { path: p, .. } if p == path));
    app.engine.settle().await.unwrap();
    assert_eq!(app.value("plain.txt").await, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn renaming_waits_for_edits_being_written() {
    let mut app = App::start().await;
    app.open_and_index().await;
    let folder = app.folder.clone();
    let title = ColumnSpec::from_tag("", "XMP:Title", DataType::Text).unwrap();
    let mut path = app.path("photo.jpg");
    let count = || fs::read_dir(&folder).unwrap().count();
    let before = count();
    for i in 0..30 {
        app.engine.edit(vec![path.clone()], &title, &format!("Title {i}")).await.unwrap();
        // At a different point of the write each time.
        sleep(Duration::from_millis(i % 6)).await;
        path = app.engine.rename(&path, &format!("name {i}.jpg")).await.unwrap();
    }
    app.engine.settle().await.unwrap();
    assert_eq!(on_disk(&path, "Title").as_deref(), Some("Title 29"));
    assert_eq!(count(), before, "one was left behind");
}

#[tokio::test(flavor = "multi_thread")]
async fn unfinished_edits_resume_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let files = dir.path().join("files");
    copy_fixtures(&files);
    let path = files.join("photo.jpg");
    {
        // Queue an edit without an engine running to carry it out.
        let db = nomen::db::Db::open(&dir.path().join("data")).await.unwrap();
        let column = ColumnSpec::from_tag("", "XMP:Title", DataType::Text).unwrap();
        let file = nomen::index::stat(&path).unwrap();
        db.queue_edits(&[(file, column.clone(), Some("Survivor".into()))]).await.unwrap();
    }
    let (engine, _events) =
        Engine::open(&dir.path().join("data"), Previews::new(None)).await.unwrap();
    engine.settle().await.unwrap();
    assert_eq!(on_disk(path.to_str().unwrap(), "Title").as_deref(), Some("Survivor"));
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_by_other_programs_are_picked_up() {
    let mut app = App::start().await;
    app.add_columns(&[("user:project", DataType::Text)]).await;
    app.open_and_index().await;
    fs::write(app.path("new.txt"), "hello").unwrap();
    fs::remove_file(app.path("audio.mp3")).unwrap();
    // Extended attributes change neither content nor mtime.
    xattr::set(app.path("photo.jpg"), "user.nomen.project", b"Nomen").unwrap();

    timeout(Duration::from_secs(20), async {
        loop {
            let known = app.engine.db().signatures(&app.folder).await.unwrap();
            if known.contains_key(&app.path("new.txt"))
                && !known.contains_key(&app.path("audio.mp3"))
                && app.value("photo.jpg").await.as_deref() == Some("Nomen")
            {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the index did not catch up");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_idle_folder_is_not_reindexed_forever() {
    let mut app = App::start().await;
    app.open_and_index().await;
    sleep(Duration::from_millis(800)).await;
    while app.events.try_recv().is_ok() {}
    sleep(Duration::from_millis(1200)).await;
    assert!(app.events.try_recv().is_err(), "indexing triggers itself");
}

#[tokio::test(flavor = "multi_thread")]
async fn file_operations_keep_metadata_attached() {
    let mut app = App::start().await;
    let columns = app.add_columns(&[("user:project", DataType::Text)]).await;
    app.open_and_index().await;
    app.engine.edit(vec![app.path("plain.txt")], &columns[0], "P").await.unwrap();
    app.engine.settle().await.unwrap();

    let new = app.engine.rename(&app.path("plain.txt"), "notes.txt").await.unwrap();
    assert_eq!(app.value("notes.txt").await.as_deref(), Some("P"));
    assert!(app.engine.rename(&new, "photo.jpg").await.is_err());

    let sub = app.path("subfolder");
    let copied =
        app.engine.transfer(std::slice::from_ref(&new), &sub, Transfer::Copy, Clash::Ask).await;
    assert_eq!(copied.unwrap().paths, [format!("{sub}/notes.txt")]);
    assert_eq!(on_disk(&format!("{sub}/notes.txt"), "project").as_deref(), Some("P"));

    // Nothing is overwritten without asking, and then it is in the trash.
    let moved =
        app.engine.transfer(std::slice::from_ref(&new), &sub, Transfer::Move, Clash::Ask).await;
    assert_eq!(moved.unwrap().clashes, [format!("{sub}/notes.txt")]);
    assert!(Path::new(&new).exists());
    let moved = app
        .engine
        .transfer(std::slice::from_ref(&new), &sub, Transfer::Move, Clash::KeepBoth)
        .await;
    assert_eq!(moved.unwrap().paths, [format!("{sub}/notes copy.txt")]);
    assert!(!Path::new(&new).exists());
    assert_eq!(app.engine.undo().await.unwrap(), Some(1));
    assert!(Path::new(&new).exists() && !Path::new(&format!("{sub}/notes copy.txt")).exists());
    assert_eq!(app.value("notes.txt").await.as_deref(), Some("P"));

    // Next to the original there is no need to ask, and nothing to move.
    let copied = app
        .engine
        .transfer(std::slice::from_ref(&new), &app.folder, Transfer::Copy, Clash::Ask)
        .await;
    assert_eq!(copied.unwrap().paths, [app.path("notes copy.txt")]);
    let moved = app
        .engine
        .transfer(std::slice::from_ref(&new), &app.folder, Transfer::Move, Clash::Ask)
        .await;
    assert_eq!(moved.unwrap(), Transferred::default());

    // What is gone replaces nothing.
    let gone = [app.path("gone/notes.txt")];
    assert!(app.engine.transfer(&gone, &sub, Transfer::Move, Clash::Replace).await.is_err());
    assert!(Path::new(&format!("{sub}/notes.txt")).exists());

    // A folder is not thrown away along with what should replace it.
    fs::create_dir_all(format!("{sub}/a/a")).unwrap();
    let inner = [format!("{sub}/a/a")];
    let moved = app.engine.transfer(&inner, &sub, Transfer::Move, Clash::Replace).await.unwrap();
    assert!(moved.error.is_some() && moved.paths.is_empty());
    assert!(Path::new(&inner[0]).exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn whole_trees_can_be_indexed_for_search() {
    let app = App::start().await;
    assert!(app.engine.search("nested", None, &[]).await.unwrap().is_empty());
    assert_eq!(app.engine.index_tree(&app.folder).await.unwrap(), 2);
    let hits = app.engine.search("nested", Some(&app.folder), &[]).await.unwrap();
    assert_eq!(hits.len(), 1);
    fs::remove_file(app.path("subfolder/nested.jpg")).unwrap();
    assert!(app.engine.search("nested", None, &[]).await.unwrap().is_empty());
}
