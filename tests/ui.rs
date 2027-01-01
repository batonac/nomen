//! Drives the real window, controller and engine without a display.

use std::path::Path;
use std::time::{Duration, Instant};

use nomen::engine::Engine;
use nomen::ui::{AppWindow, Controller};
use slint::platform::Key;
use slint::{ComponentHandle, Model, SharedString};

/// Wait for the background work to reach the window.
async fn until(what: &str, condition: impl Fn() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn names(window: &AppWindow) -> Vec<String> {
    window.get_rows().iter().map(|r| r.name.to_string()).collect()
}

fn press(window: &AppWindow, key: Key) {
    assert!(window.invoke_key(SharedString::from(key), false, false, false));
}

/// The text in the last column of a row.
fn last_cell(window: &AppWindow, row: usize) -> String {
    let cells = window.get_rows().row_data(row).unwrap().cells;
    cells.row_data(cells.row_count() - 1).unwrap().to_string()
}

async fn scenario(window: AppWindow, files: &Path) {
    until("the folder is shown", || names(&window).len() == 5).await;
    assert_eq!(
        names(&window),
        ["subfolder", "audio.mp3", "document.pdf", "photo.jpg", "plain.txt"]
    );

    // Add a column, edit a cell in it, and find the value in the file.
    assert!(!window.invoke_add_column("X".into(), "nonsense".into(), "text".into(), false));
    assert!(window.invoke_add_column("Title".into(), "XMP:Title".into(), "text".into(), false));
    until("the column is shown", || window.get_columns().row_count() == 4).await;
    window.invoke_row_pressed(3, 5, false, false, false);
    press(&window, Key::F2);
    assert!(window.get_editing());
    window.set_edit_text("Sunset".into());
    window.invoke_commit_edit(1, 0);
    assert_eq!(last_cell(&window, 3), "Sunset", "an edit must show at once");
    assert_eq!(window.get_current_row(), 4);
    let photo = files.join("photo.jpg");
    let in_file = |text: &str| {
        let bytes = std::fs::read(&photo).unwrap();
        bytes.windows(text.len()).any(|w| w == text.as_bytes())
    };
    until("the file is written", || in_file("Sunset")).await;

    // Fill it into the PDF above, which takes a confirmation, and undo that.
    window.invoke_row_pressed(3, 5, false, false, false);
    window.invoke_fill(3, 2);
    assert!(window.get_question().contains("1 file"), "{}", window.get_question());
    assert_eq!(last_cell(&window, 2), "");
    window.invoke_confirm();
    assert_eq!(last_cell(&window, 2), "Sunset");
    until("the fill is undone", || {
        window.invoke_key("z".into(), true, false, false);
        last_cell(&window, 2).is_empty()
    })
    .await;

    // A value that the format cannot hold is reported and taken back.
    window.invoke_row_pressed(1, 5, false, false, false);
    press(&window, Key::F2);
    window.set_edit_text("Song".into());
    window.invoke_commit_edit(0, 0);
    until("the error is shown", || window.get_error().contains("audio.mp3")).await;
    until("the value is reverted", || last_cell(&window, 1).is_empty()).await;

    // Rename.
    window.invoke_row_pressed(4, 1, false, false, false);
    press(&window, Key::F2);
    assert_eq!(window.get_edit_text(), "plain.txt");
    window.set_edit_text("notes.txt".into());
    window.invoke_commit_edit(1, 0);
    until("the new name is shown", || names(&window).contains(&"notes.txt".to_owned())).await;
    assert!(files.join("notes.txt").exists() && !files.join("plain.txt").exists());

    // Into a folder and back up, which selects it.
    window.invoke_row_activated(0, 0);
    until("the subfolder is shown", || names(&window) == ["nested.jpg"]).await;
    press(&window, Key::Backspace);
    until("the parent is shown", || names(&window).len() == 5).await;
    assert_eq!(window.get_current_row(), 0);

    // Search, and leave it with Escape.
    window.set_query("notes".into());
    window.invoke_search_edited();
    until("the results are shown", || names(&window) == ["notes.txt"]).await;
    press(&window, Key::Escape);
    until("the folder is back", || names(&window).len() == 5).await;

    // Sort by name, descending; folders stay on top.
    window.invoke_sort(1);
    assert_eq!(names(&window)[..2], ["subfolder", "photo.jpg"]);

    // Files made by other programs appear by themselves.
    std::fs::write(files.join("new.txt"), "x").unwrap();
    until("the new file is shown", || names(&window).contains(&"new.txt".to_owned())).await;
}

#[test]
fn the_window_works_end_to_end() {
    i_slint_backend_testing::init_integration_test_with_system_time();
    let dir = tempfile::tempdir().unwrap();
    let files = dir.path().join("files");
    std::fs::create_dir_all(files.join("subfolder")).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("nomen-test-fixtures");
    for name in ["audio.mp3", "document.pdf", "photo.jpg", "plain.txt", "subfolder/nested.jpg"] {
        std::fs::copy(fixtures.join(name), files.join(name)).unwrap();
    }

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let (engine, events) = runtime.block_on(Engine::open(&dir.path().join("data"))).unwrap();
    let window = AppWindow::new().unwrap();
    let folder = files.to_str().unwrap().to_owned();
    let _controller = Controller::start(window.clone_strong(), engine, events, Some(folder));

    slint::spawn_local(async move {
        scenario(window, &files).await;
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}
