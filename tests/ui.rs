//! Drives the real window, controller and engine without a display.

use std::path::Path;
use std::time::{Duration, Instant};

use nomen::apps::Apps;
use nomen::engine::Engine;
use nomen::places::Places;
use nomen::places::xdg::Xdg;
use nomen::preview::Previews;
use nomen::ui::{AppWindow, Controller, Drag, FieldData, Info, Openers, PlaceList, ViewMode};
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

fn press_control(window: &AppWindow, key: &str) {
    assert!(window.invoke_key(key.into(), true, false, false));
}

/// The text in the last column of a row.
fn last_cell(window: &AppWindow, row: usize) -> String {
    let cells = window.get_rows().row_data(row).unwrap().cells;
    cells.row_data(cells.row_count() - 1).unwrap().to_string()
}

fn row_of(window: &AppWindow, name: &str) -> i32 {
    let row = names(window).iter().position(|n| n == name);
    i32::try_from(row.unwrap_or_else(|| panic!("{name} is not shown"))).unwrap()
}

fn click(window: &AppWindow, name: &str) {
    let row = row_of(window, name);
    window.invoke_row_pressed(row, 1, false, false, false);
    window.invoke_row_clicked(row);
}

/// A field of the sidebar and its index.
fn field(window: &AppWindow, label: &str) -> Option<(i32, FieldData)> {
    let fields = window.global::<Info>().get_fields();
    let (i, field) = fields.iter().enumerate().find(|(_, f)| f.label == label)?;
    Some((i32::try_from(i).unwrap(), field))
}

fn value(window: &AppWindow, label: &str) -> String {
    field(window, label).map(|(_, f)| f.value.to_string()).unwrap_or_default()
}

async fn until_inspected(window: &AppWindow, name: &str) {
    until(&format!("the sidebar shows {name}"), || {
        window.global::<Info>().get_name() == name && field(window, "Title").is_some()
    })
    .await;
}

fn contains(file: &Path, text: &str) -> bool {
    let bytes = std::fs::read(file).unwrap();
    bytes.windows(text.len()).any(|w| w == text.as_bytes())
}

/// Files are described in the sidebar, whatever the view.
async fn sidebar_scenario(window: &AppWindow, files: &Path) {
    let info = window.global::<Info>();
    click(window, "photo.jpg");
    until_inspected(window, "photo.jpg").await;
    until("there is a preview", || window.get_preview_image().size().width > 0).await;

    // What is typed for one file must not end up in the next one, even if
    // that is clicked without finishing first.
    let (title, _) = field(window, "Title").unwrap();
    info.invoke_draft(title, "Dunes".into());
    click(window, "document.pdf");
    until_inspected(window, "document.pdf").await;
    until("the photo is written", || contains(&files.join("photo.jpg"), "Dunes")).await;
    assert!(!contains(&files.join("document.pdf"), "Dunes"));
    assert_eq!(value(window, "Title"), "");

    // Something unacceptable is refused, and Escape forgets it.
    let (rating, _) = field(window, "Rating").unwrap();
    info.invoke_draft(rating, "9".into());
    assert!(!info.invoke_commit(rating));
    assert!(window.get_error().contains("rating"));
    window.set_error("".into());
    info.invoke_draft(title, "Never mind".into());
    info.invoke_cancel();
    assert!(info.invoke_commit(title));
    assert_eq!(value(window, "Title"), "");

    // Two kinds of files at once, one of which has no room for tags.
    click(window, "photo.jpg");
    let other = row_of(window, "plain.txt");
    window.invoke_row_pressed(other, 1, true, false, false);
    until("both are shown", || info.get_count() == 2).await;
    assert!(field(window, "Title").unwrap().1.mixed);
    info.invoke_draft(field(window, "Title").unwrap().0, "".into());
    assert!(info.invoke_commit(0));
    assert!(field(window, "Title").unwrap().1.mixed, "different values were wiped");
    let (tags, _) = field(window, "Tags").unwrap();
    info.invoke_draft(tags, "sea, sun".into());
    assert!(info.invoke_commit(tags));
    let chips = |window: &AppWindow| {
        let chips = field(window, "Tags").unwrap().1.chips;
        chips.iter().map(|c| c.text.to_string()).collect::<Vec<_>>()
    };
    assert_eq!(chips(window), ["sea", "sun"], "shown at once");
    let attribute = || xattr::get(files.join("plain.txt"), "user.nomen.subject").unwrap();
    until("both are written", || {
        contains(&files.join("photo.jpg"), "sun") && attribute().as_deref() == Some(b"sea, sun")
    })
    .await;
    assert!(!files.join("plain.txt.xmp").exists());

    // One undo takes back both.
    press_control(window, "z");
    until("the tags are gone", || chips(window).is_empty()).await;

    // Fields of one's own, for files that have nowhere to put them too.
    click(window, "plain.txt");
    until_inspected(window, "plain.txt").await;
    assert!(!info.invoke_add_field("nonsense".into()));
    assert!(!info.invoke_add_field("Composite:Duration".into()));
    window.set_error("".into());
    assert!(info.invoke_add_field("user:project".into()));
    assert!(field(window, "project").unwrap().1.removable);
    info.invoke_remove_field(field(window, "project").unwrap().0);
    assert!(field(window, "project").is_none());

    // Renaming keeps the file selected.
    info.invoke_draft(-1, "story.txt".into());
    assert!(info.invoke_commit(-1));
    until("it is renamed", || files.join("story.txt").exists()).await;
    until_inspected(window, "story.txt").await;
    until("the list follows", || {
        usize::try_from(window.get_current_row()).is_ok_and(|i| names(window)[i] == "story.txt")
    })
    .await;
    info.invoke_draft(-1, "plain.txt".into());
    assert!(info.invoke_commit(-1));
    until("it has its name back", || names(window).contains(&"plain.txt".to_owned())).await;
    until_inspected(window, "plain.txt").await;

    // Without a selection it is about the folder.
    window.invoke_deselect();
    until("the folder is shown", || info.get_name() == "files").await;
    assert!(!info.get_can_rename());
}

/// The same files in each of the other views.
async fn views_scenario(window: &AppWindow) {
    assert_eq!(window.get_mode(), ViewMode::Icons, "the default");
    until("there are thumbnails", || {
        let photo = window.get_rows().row_data(row_of(window, "photo.jpg") as usize).unwrap();
        photo.thumbnail.size().width > 0
    })
    .await;

    // A list that folders can be expanded in.
    press_control(window, "2");
    assert_eq!(window.get_columns().row_count(), 3);
    assert!(window.get_rows().row_data(0).unwrap().expandable);
    click(window, "subfolder");
    press(window, Key::RightArrow);
    until("the folder is expanded", || names(window).len() == 6).await;
    assert_eq!(names(window)[..2], ["subfolder", "nested.jpg"]);
    let nested = window.get_rows().row_data(1).unwrap();
    assert!(nested.depth == 1 && !nested.expandable);
    press(window, Key::DownArrow);
    assert_eq!(window.get_current_row(), 1);
    press(window, Key::LeftArrow);
    assert_eq!(window.get_current_row(), 0, "to the parent");
    press(window, Key::DownArrow);
    window.invoke_toggle_expanded(0);
    assert_eq!(names(window).len(), 5);
    assert_eq!(window.get_current_row(), 0, "not on a file that is hidden");

    // Columns, with what is in the folder beside it.
    press_control(window, "3");
    click(window, "subfolder");
    until("the folder can be looked into", || {
        let peek = window.get_peek().row_data(0);
        peek.is_some_and(|p| p.rows.iter().map(|r| r.name).eq(["nested.jpg"]))
    })
    .await;
    press(window, Key::RightArrow);
    until("it is entered", || names(window) == ["nested.jpg"]).await;
    assert_eq!(window.get_current_row(), 0);
    until("its parent is to the left", || {
        let panes = window.get_ancestors();
        let parent = panes.row_count().checked_sub(1).and_then(|i| panes.row_data(i));
        parent.is_some_and(|p| {
            usize::try_from(p.current)
                .is_ok_and(|i| p.rows.row_data(i).unwrap().name == "subfolder")
        })
    })
    .await;
    press(window, Key::LeftArrow);
    until("the parent is shown", || names(window).len() == 5).await;

    // A gallery always has something to look at.
    press_control(window, "4");
    window.invoke_deselect();
    press(window, Key::End);
    press(window, Key::LeftArrow);
    assert_eq!(names(window)[window.get_current_row() as usize], "photo.jpg");
    until("there is a large picture", || window.get_preview_image().size().width > 0).await;

    // Typing goes to a file, and Space looks at it.
    press_control(window, "1");
    for letter in ["p", "l"] {
        window.invoke_key(letter.into(), false, false, false);
    }
    assert_eq!(names(window)[window.get_current_row() as usize], "plain.txt");
    window.invoke_menu_look();
    until("the text is shown", || window.get_quick_look() && !window.get_preview_text().is_empty())
        .await;
    press(window, Key::Escape);
    assert!(!window.get_quick_look());
}

fn places(window: &AppWindow) -> Vec<String> {
    window.global::<PlaceList>().get_places().iter().map(|p| p.name.to_string()).collect()
}

fn place(window: &AppWindow, name: &str) -> i32 {
    i32::try_from(places(window).iter().position(|n| n == name).unwrap()).unwrap()
}

/// The folders on the left.
async fn places_scenario(window: &AppWindow, files: &Path) {
    let list = window.global::<PlaceList>();
    let bookmarks = files.parent().unwrap().join("config/gtk-3.0/bookmarks");
    let initial = ["Favorites", "Home", "Locations", "File System"];
    until("there are places", || places(window) == initial).await;
    assert_eq!(list.get_folder(), files.to_str().unwrap(), "the open one is marked");

    // Pin the selected folder, and another one in another program.
    click(window, "subfolder");
    press_control(window, "d");
    until("it is pinned", || places(window).contains(&"subfolder".to_owned())).await;
    let uri = format!("file://{}/subfolder", files.display());
    assert_eq!(std::fs::read_to_string(&bookmarks).unwrap(), format!("{uri}\n"));
    std::fs::write(&bookmarks, format!("{uri}\nfile:///usr The System\n")).unwrap();
    until("the other one is shown", || places(window)[3] == "The System").await;

    // Drag it to the front, and the first one to the end.
    list.invoke_move(3, 1);
    until("it is first", || places(window)[2] == "The System").await;
    list.invoke_move(2, 4);
    until("it is last", || places(window)[3] == "The System").await;

    list.invoke_open(place(window, "subfolder"));
    until("the pin is opened", || names(window) == ["nested.jpg"]).await;
    assert_eq!(window.get_activity(), "");
    for name in ["subfolder", "The System"] {
        list.invoke_remove(place(window, name));
        until("it is no longer pinned", || !places(window).contains(&name.to_owned())).await;
    }
    assert_eq!(std::fs::read_to_string(&bookmarks).unwrap(), "");

    // The others can only be hidden.
    list.invoke_remove(place(window, "File System"));
    assert_eq!(places(window), ["Favorites", "Home", "Locations"]);
    assert!(list.get_has_hidden());
    list.invoke_remove(place(window, "Home"));
    assert_eq!(places(window), ["Favorites", "Locations"], "to be able to bring them back");
    list.invoke_show_hidden();
    assert_eq!(places(window), initial);
    list.invoke_toggle_group(0);
    assert_eq!(places(window), ["Favorites", "Locations", "File System"]);
    list.invoke_toggle_group(0);
    list.invoke_open(place(window, "Home"));
    until("the folder is back", || names(window).len() == 5).await;

    click(window, "plain.txt");
    window.invoke_menu_pin();
    assert!(window.get_error().contains("Only folders"));
    window.set_error("".into());

    press(window, Key::F9);
    assert!(!window.get_places_open());
    press(window, Key::F9);
}

/// Programs that write down what they are given.
fn install_apps(dir: &Path) -> Apps {
    let applications = dir.join("data/applications");
    std::fs::create_dir_all(&applications).unwrap();
    std::fs::create_dir_all(dir.join("data/mime")).unwrap();
    std::fs::write(dir.join("data/mime/globs2"), "50:text/plain:*.txt\n").unwrap();
    for (name, kinds) in [("Editor", "text/plain;"), ("Notes", "text/plain;"), ("Player", "")] {
        let script = format!("echo {name} \\\"\\$1\\\" >> '{}'", dir.join("opened").display());
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName={name}\nExec=sh -c \"{script}\" sh %f\n\
             MimeType={kinds}\n"
        );
        std::fs::write(applications.join(format!("{name}.desktop")), entry).unwrap();
    }
    let (data, config) = (vec![dir.join("data")], vec![dir.join("config")]);
    Apps::xdg(nomen::apps::xdg::Xdg::new(data, config, "", ""))
}

async fn open_with_scenario(window: &AppWindow, files: &Path, dir: &Path) {
    let openers = window.global::<Openers>();
    let opened = || std::fs::read_to_string(dir.join("opened")).unwrap_or_default();
    let file = files.join("plain.txt").display().to_string();
    let found = || openers.get_found().iter().map(|a| a.name.to_string()).collect::<Vec<_>>();

    // A right click is about the file below the pointer, not the one before.
    click(window, "photo.jpg");
    window.invoke_row_pressed(row_of(window, "plain.txt"), 1, false, false, true);
    until("the menu has programs", || {
        openers.get_suitable().iter().map(|a| a.name).eq(["Editor (default)", "Notes"])
    })
    .await;
    assert!(window.get_menu_for_files());
    openers.invoke_open_with("Notes.desktop".into());
    until("it is opened", || opened() == format!("Notes {file}\n")).await;

    // Another program, and from now on.
    press_control(window, "o");
    until("there is a choice", || openers.get_choosing()).await;
    assert_eq!(found(), ["Editor", "Notes", "Player"]);
    openers.invoke_search("play".into());
    assert_eq!(found(), ["Player"]);
    openers.set_always(true);
    openers.invoke_choose();
    assert!(!openers.get_choosing());
    until("it is opened", || opened().ends_with(&format!("Player {file}\n"))).await;
    press(window, Key::Return);
    until("it is the default", || opened().matches("Player").count() == 2).await;

    // Nothing is known about this one.
    click(window, "photo.jpg");
    press(window, Key::Return);
    until("there is a choice", || openers.get_choosing()).await;
    assert_eq!(openers.get_title(), "Open “photo.jpg” with");
    openers.invoke_cancel();
    assert!(!openers.get_choosing());

    // Beside the files, the menu is about the folder.
    window.invoke_background_menu();
    until("there is a menu", || !window.get_menu_for_files()).await;
    assert_eq!(openers.get_suitable().row_count(), 0);
    assert_eq!(window.get_error(), "");
}

async fn scenario(window: AppWindow, files: &Path) {
    until("the folder is shown", || names(&window).len() == 5).await;
    assert_eq!(
        names(&window),
        ["subfolder", "audio.mp3", "document.pdf", "photo.jpg", "plain.txt"]
    );

    places_scenario(&window, files).await;
    views_scenario(&window).await;
    sidebar_scenario(&window, files).await;
    open_with_scenario(&window, files, files.parent().unwrap()).await;
    press_control(&window, "5");
    assert_eq!(window.get_mode(), ViewMode::Spreadsheet);

    // Add a column, edit a cell in it, and find the value in the file.
    assert!(!window.invoke_add_column("X".into(), "nonsense".into(), "text".into()));
    assert!(window.invoke_add_column("Title".into(), "XMP:Title".into(), "text".into()));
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

    // Copy and paste, which is without the system here.
    click(&window, "notes.txt");
    press_control(&window, "c");
    press_control(&window, "v");
    until("there is a copy", || names(&window).contains(&"notes copy.txt".to_owned())).await;
    until("it is selected", || {
        let row = row_of(&window, "notes copy.txt");
        window.get_current_row() == row
            && window.get_rows().row_data(row as usize).unwrap().selected
    })
    .await;
    press_control(&window, "x");
    window.invoke_row_activated(0, 0);
    until("the subfolder is shown", || names(&window) == ["nested.jpg"]).await;
    press_control(&window, "v");
    until("the copy is there", || names(&window).contains(&"notes copy.txt".to_owned())).await;
    assert!(!files.join("notes copy.txt").exists());
    press(&window, Key::Backspace);
    until("the parent is shown", || names(&window).len() == 5).await;

    // Drop a file on a folder, where there is one of the same name.
    std::fs::write(files.join("subfolder/notes.txt"), "other").unwrap();
    let drop_on = |row: i32| {
        window.global::<Drag>().set_row(row);
        window.invoke_drop_dragged();
    };
    click(&window, "notes.txt");
    let row = row_of(&window, "notes.txt");
    window.global::<Drag>().invoke_begin(row);
    assert!(window.global::<Drag>().get_active());
    drop_on(row_of(&window, "subfolder"));
    until("it asks", || window.get_question().contains("already in")).await;
    assert!(!window.global::<Drag>().get_active());
    assert!(files.join("notes.txt").exists());
    assert_eq!(window.get_question_other(), "Replace");
    window.invoke_confirm();
    until("it is moved", || !files.join("notes.txt").exists()).await;
    assert!(files.join("subfolder/notes copy 2.txt").exists());
    assert_eq!(std::fs::read(files.join("subfolder/notes.txt")).unwrap(), b"other");
    press_control(&window, "z");
    until("it is back", || names(&window).contains(&"notes.txt".to_owned())).await;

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
    let (data, cache) = (dir.path().join("data"), dir.path().join("cache"));
    let (engine, events) =
        runtime.block_on(Engine::open(&data, Previews::new(Some(cache)))).unwrap();
    let window = AppWindow::new().unwrap();
    let folder = files.to_str().unwrap().to_owned();
    let controller = Controller::start(window.clone_strong(), engine, events, Some(folder));

    controller.use_apps(install_apps(dir.path()));
    std::fs::create_dir_all(dir.path().join("config/gtk-3.0")).unwrap();
    controller.follow_places(Places::xdg(Xdg {
        home: files.clone(),
        config: dir.path().join("config"),
        data: dir.path().join("share"),
        mounts: "/dev/null".into(),
        kde: false,
    }));

    slint::spawn_local(async move {
        scenario(window, &files).await;
        slint::quit_event_loop().unwrap();
    })
    .unwrap();
    slint::run_event_loop_until_quit().unwrap();
}
