//! The Slint front end. [`Controller`] lives on the UI thread and holds all
//! state the window shows; slow work goes to the [`Engine`] on Tokio's
//! threads and comes back through [`Controller::spawn`].

mod frame;
mod inspector;
mod openers;
mod places;
mod rows;
mod sidebar;
mod theme;
mod thumbnails;
mod transfers;
mod views;

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Context, Result};
use slint::platform::Key;
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::apps::Apps;
use crate::engine::{Clash, Engine, Event, Listing, Transfer};
use crate::exchange::Exchange;
use crate::model::*;
use crate::places::Places;
use crate::presets::PRESETS;
use inspector::Inspector;
use rows::{Field, RowModel};
use thumbnails::Thumbnails;

mod generated {
    #![allow(clippy::all, clippy::pedantic)]
    slint::include_modules!();
}
pub use generated::{AppWindow, Drag, FieldData, Info, Openers, PlaceList, ViewMode};
use generated::{ColumnData, RowData, Segment};

const LAST_FOLDER: &str = "last_folder";
const COLUMN_WIDTHS: &str = "column_widths";
/// Indexing reports progress many times a second; refresh less often.
const REFRESH_INTERVAL: Duration = Duration::from_millis(150);
const SEARCH_DELAY: Duration = Duration::from_millis(150);
const SAVE_DELAY: Duration = Duration::from_millis(500);

/// Show the window and run until it is closed.
pub fn run(engine: Engine, events: UnboundedReceiver<Event>, folder: Option<String>) -> Result<()> {
    frame::prepare().context("Cannot set up the window")?;
    let window = AppWindow::new().context("Cannot create the window")?;
    // Lets desktops match the window to assets/nomen.desktop and its icon.
    slint::set_xdg_app_id("nomen").context("Cannot set the application ID")?;
    let controller = Controller::start(window.clone_strong(), engine, events, folder);
    controller.follow_places(Places::detect());
    controller.use_apps(Apps::detect());
    let _frame = frame::WindowFrame::follow(&window);
    let _theme = theme::SystemTheme::follow(&window);
    let result = window.run().context("The user interface failed");
    controller.finish();
    result
}

/// Something that needs the user's consent.
enum Question {
    /// Files with the same names are in the way.
    Replace(transfers::Request, usize),
    Trash(Vec<String>),
    Fill {
        paths: Vec<String>,
        column: Column,
        value: String,
    },
}

struct State {
    folder: String,
    rows: Rc<RefCell<Vec<FileRow>>>,
    /// The metadata columns.
    columns: Vec<Column>,
    /// Widths of the name column and the built-in ones, by title.
    widths: serde_json::Map<String, serde_json::Value>,
    /// What to sort by, and whether descending. Search results start out
    /// unsorted, with the best match first.
    sort: Option<(Field, bool)>,
    selection: HashSet<String>,
    /// Folders whose contents are shown below them.
    expanded: HashSet<String>,
    /// Where a range selection started.
    anchor: usize,
    searching: bool,
    question: Option<Question>,
}

pub struct Controller {
    window: AppWindow,
    engine: Engine,
    state: RefCell<State>,
    model: Rc<RowModel>,
    /// Identifies the latest navigation or search; results of older ones
    /// that arrive late are ignored.
    request: Cell<u64>,
    /// The folder changed while it could not be refreshed.
    stale: Cell<bool>,
    refreshing: Cell<bool>,
    /// Counts edits, to recognise a refresh that predates one.
    edits: Cell<u64>,
    /// How many changes are under way.
    changing: Cell<usize>,
    refresh_timer: Timer,
    search_timer: Timer,
    save_timer: Timer,
    settings_timer: Timer,
    /// Select the first file of the folder that is being opened.
    enter_first: Cell<bool>,
    typed: RefCell<String>,
    typing_timer: Timer,

    thumbnails: Rc<Thumbnails>,
    /// The file in the preview, its time of modification, and the size.
    previewed: RefCell<Option<(String, i64, u32)>>,
    preview_timer: Timer,

    /// The files and fields that the sidebar shows, which can lag behind the
    /// selection for a moment.
    inspector: RefCell<Inspector>,
    draft: RefCell<Option<sidebar::Draft>>,
    own_fields: RefCell<Vec<ColumnSpec>>,
    inspecting: Cell<bool>,
    inspect_again: Cell<bool>,
    inspect_timer: Timer,
    /// Going from file to file within a field of the sidebar.
    stepping: Cell<bool>,

    /// The selected row that was clicked on, and whether with Ctrl. If it turns
    /// out that it isn't dragged, only it will be selected, or no longer.
    pressed_again: Cell<Option<(usize, bool)>>,
    exchange: RefCell<Exchange>,
    /// The files that are being dragged from here.
    dragged: RefCell<Vec<PathBuf>>,
    /// Those that are dropped by another program, one after the other.
    dropped: RefCell<Vec<PathBuf>>,
    drop_timer: Timer,
    /// Whether Ctrl and Shift are held, for drags without the system.
    held: Cell<(bool, bool)>,
    copies: Cell<usize>,
    /// To be selected as soon as they are listed.
    arriving: RefCell<HashSet<String>>,

    openers: openers::OpenersState,
    places: RefCell<places::PlacesState>,
    /// Identifies the latest attempt at loading them.
    places_request: Cell<u64>,
}

impl Controller {
    pub fn start(
        window: AppWindow,
        engine: Engine,
        events: UnboundedReceiver<Event>,
        folder: Option<String>,
    ) -> Rc<Self> {
        let rows = Rc::<RefCell<Vec<FileRow>>>::default();
        let model = Rc::new(RowModel::new(Rc::clone(&rows)));
        window.set_rows(ModelRc::from(Rc::clone(&model)));
        window.set_presets(strings(PRESETS.iter().map(|p| p.name)));
        window.set_data_types(strings(DataType::ALL.iter().map(|t| t.as_str())));

        window.set_sort_fields(strings(views::SORT_FIELDS.iter().map(|f| f.title())));
        let weak = Rc::downgrade(&model);
        let thumbnails = Thumbnails::new(engine.clone(), move |path| {
            if let Some(model) = weak.upgrade() {
                model.touch(path);
            }
        });
        model.set_thumbnails(Rc::clone(&thumbnails));

        let this = Rc::new(Self {
            window,
            engine,
            state: RefCell::new(State {
                folder: String::new(),
                rows,
                columns: Vec::new(),
                widths: serde_json::Map::new(),
                sort: Some((Field::Name, false)),
                selection: HashSet::new(),
                expanded: HashSet::new(),
                anchor: 0,
                searching: false,
                question: None,
            }),
            model,
            request: Cell::new(0),
            stale: Cell::new(false),
            refreshing: Cell::new(false),
            edits: Cell::new(0),
            changing: Cell::new(0),
            refresh_timer: Timer::default(),
            search_timer: Timer::default(),
            save_timer: Timer::default(),
            settings_timer: Timer::default(),
            enter_first: Cell::default(),
            typed: RefCell::default(),
            typing_timer: Timer::default(),
            thumbnails,
            previewed: RefCell::default(),
            preview_timer: Timer::default(),
            inspector: RefCell::default(),
            draft: RefCell::default(),
            own_fields: RefCell::default(),
            inspecting: Cell::default(),
            inspect_again: Cell::default(),
            inspect_timer: Timer::default(),
            stepping: Cell::default(),
            pressed_again: Cell::default(),
            exchange: RefCell::default(),
            dragged: RefCell::default(),
            dropped: RefCell::default(),
            drop_timer: Timer::default(),
            held: Cell::default(),
            copies: Cell::default(),
            arriving: RefCell::default(),
            openers: openers::OpenersState::default(),
            places: RefCell::default(),
            places_request: Cell::default(),
        });
        this.connect();
        this.connect_system();
        this.listen(events);
        this.load_views();
        this.restore(folder);
        this
    }

    /// Open the folder asked for on the command line, or else the last one.
    fn restore(self: &Rc<Self>, folder: Option<String>) {
        let db = self.engine.db().clone();
        let load = async move {
            let (widths, last) = (db.setting(COLUMN_WIDTHS).await, db.setting(LAST_FOLDER).await);
            let view = db.setting(views::VIEW_SETTINGS).await;
            let last = last.ok().flatten();
            let last = tokio::task::spawn_blocking(|| last.filter(|f| Path::new(f).is_dir()));
            let last = last.await.ok().flatten();
            (widths, last, view, db.setting(sidebar::SIDEBAR_FIELDS).await)
        };
        self.spawn(load, move |this, (widths, last, view, fields)| {
            if let Ok(Some(view)) = view {
                this.restore_view_settings(&view);
            }
            if let Ok(Some(fields)) = fields {
                this.restore_own_fields(&fields);
            }
            this.sync_mode();
            if let Ok(Some(widths)) = widths {
                this.state.borrow_mut().widths = serde_json::from_str(&widths).unwrap_or_default();
            }
            match folder.or(last) {
                Some(folder) => this.go_to(&folder),
                None => this.go_to("~"),
            }
        });
    }

    fn connect(self: &Rc<Self>) {
        // Callbacks are stored in the window, which the controller owns, so
        // they hold weak references to avoid keeping each other alive.
        macro_rules! on {
            ($global:ident, $register:ident, |$this:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                self.window.global::<$global>().$register(move |$($arg),*| {
                    let Some($this) = weak.upgrade() else { return Default::default() };
                    $body
                });
            }};
            ($register:ident, |$this:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                self.window.$register(move |$($arg),*| {
                    let Some($this) = weak.upgrade() else { return Default::default() };
                    $body
                });
            }};
        }
        on!(on_navigate, |this, path| this.go_to(&path));
        on!(on_go_up, |this| this.go_up());
        on!(on_list_children, |this, path| this.list_children(&path));
        on!(on_key, |this, text, control, shift, alt| this.key(&text, control, shift, alt));

        on!(on_row_pressed, |this, row, column, toggle, extend, secondary| {
            this.press(row, column, toggle, extend, secondary)
        });
        on!(on_row_activated, |this, row, column| this.activate(row, column));
        on!(on_row_clicked, |this, row| this.click(row));
        on!(Drag, on_begin, |this, row| this.begin_drag(row));
        on!(on_drop_dragged, |this| this.drop_own());
        on!(on_commit_edit, |this, rows, columns| this.commit_edit(rows, columns));
        on!(on_cancel_edit, |this| this.end_edit());
        on!(on_fill, |this, from, to| this.ask_to_fill(from, to));
        on!(on_sort, |this, column| this.sort_by(column));
        on!(on_resize_column, |this, column, width| this.resize_column(column, width));
        on!(on_move_column, |this, column, by| this.move_column(column, by));
        on!(on_remove_column, |this, column| this.remove_column(column));
        on!(on_column_at, |this, x| this.column_at(x));

        on!(on_set_mode, |this, mode| this.set_mode(mode));
        on!(on_deselect, |this| this.deselect());
        on!(on_toggle_expanded, |this, row| this.toggle_expanded(row));
        on!(on_sort_by, |this, index| this.sort_by_menu(index));
        on!(on_resize_icons, |this, size| this.resize_icons(size));
        on!(on_choose, |this, path| this.choose(&path));
        on!(on_toggle_quick_look, |this| this.toggle_quick_look());
        on!(on_toggle_sidebar, |this| this.toggle_sidebar());
        on!(on_resize_sidebar, |this, width| this.resize_sidebar(width));

        on!(on_toggle_places, |this| this.toggle_places());
        on!(on_resize_places, |this, width| this.resize_places(width));
        on!(PlaceList, on_open, |this, index| this.open_place(index));
        on!(PlaceList, on_toggle_group, |this, index| this.toggle_group(index));
        on!(PlaceList, on_remove, |this, index| this.remove_place(index));
        on!(PlaceList, on_show_hidden, |this| this.show_hidden_places());
        on!(PlaceList, on_move, |this, index, to| this.move_place(index, to));

        on!(Info, on_draft, |this, line, text| this.draft(line, &text));
        on!(Info, on_commit, |this, _line| this.commit_draft());
        on!(Info, on_cancel, |this| this.cancel_draft());
        on!(Info, on_set, |this, line, value| this.set_field(line, &value));
        on!(Info, on_remove_chip, |this, line, tag| this.remove_chip(line, &tag));
        on!(Info, on_add_field, |this, tag| this.add_field(&tag));
        on!(Info, on_remove_field, |this, line| this.remove_field(line));
        on!(Info, on_step, |this, by| this.step(by));
        on!(Info, on_leave, |this| this.window.invoke_focus_grid());

        on!(on_background_menu, |this| {
            this.deselect();
            this.show_menu(false);
        });
        on!(Openers, on_open_with, |this, id| this.open_with(id.into()));
        on!(Openers, on_ask, |this| this.ask_for_app());
        on!(Openers, on_search, |this, text| this.search_apps(&text));
        on!(Openers, on_choose, |this| this.choose_found());
        on!(Openers, on_cancel, |this| this.close_chooser());

        on!(on_menu_open, |this| this.open_current());
        on!(on_menu_look, |this| this.toggle_quick_look());
        on!(on_menu_edit, |this| this.begin_edit());
        on!(on_menu_rename, |this| this.begin_rename());
        on!(on_menu_fill, |this| this.ask_to_fill_selection());
        on!(on_menu_clip, |this, cut| this.copy_files(cut));
        on!(on_menu_paste, |this| this.paste());
        on!(on_menu_duplicate, |this| this.duplicate());
        on!(on_menu_copy, |this| this.transfer_elsewhere(Transfer::Copy));
        on!(on_menu_move, |this| this.transfer_elsewhere(Transfer::Move));
        on!(on_menu_reveal, |this| this.reveal());
        on!(on_menu_pin, |this| this.pin_selected());
        on!(on_menu_trash, |this| this.ask_to_trash());

        on!(on_search_edited, |this| this.search_soon());
        on!(on_apply_preset, |this, index| this.apply_preset(index));
        on!(on_add_column, |this, label, tag, data_type| {
            this.add_column(&label, &tag, &data_type)
        });
        on!(on_apply_view, |this, name| this.apply_view(name.into()));
        on!(on_save_view, |this, name| this.save_view(&name));
        on!(on_delete_view, |this, name| this.delete_view(name.into()));

        on!(on_confirm, |this| this.confirm(false));
        on!(on_confirm_other, |this| this.confirm(true));
        on!(on_stop_copying, |this| this.engine.stop_transfers());
        on!(on_dismiss, |this| this.dismiss());
        on!(on_toggle_tree_indexing, |this| this.toggle_tree_indexing());
    }

    // ─── Plumbing ───────────────────────────────────────────────────────────

    /// Run `work` in the background, then hand its result to `then` on the
    /// UI thread.
    fn spawn<T: Send + 'static>(
        self: &Rc<Self>,
        work: impl Future<Output = T> + Send + 'static,
        then: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        let weak = Rc::downgrade(self);
        let task = tokio::spawn(work);
        let result = slint::spawn_local(async move {
            let result = task.await;
            let Some(this) = weak.upgrade() else { return };
            match result {
                Ok(value) => then(&this, value),
                Err(e) => this.fail(format!("Internal error: {e}")),
            }
        });
        // Only fails when the event loop has ended, and the window with it.
        let _ = result;
    }

    /// Like [`Self::spawn`] for work that may fail, showing the error if so.
    fn attempt<T: Send + 'static, E: Into<anyhow::Error> + Send + 'static>(
        self: &Rc<Self>,
        work: impl Future<Output = Result<T, E>> + Send + 'static,
        then: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        self.spawn(work, |this, result| match result {
            Ok(value) => then(this, value),
            Err(e) => {
                this.fail(format!("{:#}", e.into()));
                // What is on screen may be ahead of what really happened.
                this.refresh_soon();
            }
        });
    }

    fn fail(&self, message: String) {
        // Whatever was going on, such as opening a folder.
        self.window.set_activity(SharedString::new());
        self.window.set_error(message.into());
    }

    fn listen(self: &Rc<Self>, mut events: UnboundedReceiver<Event>) {
        let weak = Rc::downgrade(self);
        let result = slint::spawn_local(async move {
            while let Some(event) = events.recv().await {
                let Some(this) = weak.upgrade() else { return };
                this.handle(event);
            }
        });
        let _ = result;
    }

    fn handle(self: &Rc<Self>, event: Event) {
        match event {
            Event::FolderChanged(folder) => {
                let state = self.state.borrow();
                if state.searching || folder == state.folder || state.expanded.contains(&folder) {
                    drop(state);
                    self.refresh_soon();
                }
            }
            Event::Indexing { folder, done, total } => {
                let here = folder == self.state.borrow().folder;
                if done < total && (here || self.window.get_indexing_tree()) {
                    let place = if here { String::new() } else { format!(" in {folder}") };
                    self.window
                        .set_activity(format!("Reading metadata{place}: {done} of {total}").into());
                } else if done >= total && !self.window.get_indexing_tree() {
                    self.window.set_activity(SharedString::new());
                }
            }
            Event::WriteFailed { path, message } => {
                let name = crate::db::split_path(&path).1;
                self.fail(format!("Could not save the change to {name}: {message}"));
            }
            Event::Transferring { bytes } => self.show_progress(bytes),
            Event::Error(message) => self.fail(message),
        }
    }

    // ─── Browsing ───────────────────────────────────────────────────────────

    /// Go to a path given by the user, which may be relative or a file.
    fn go_to(self: &Rc<Self>, input: &str) {
        let path = resolve(input.trim(), &self.state.borrow().folder);
        // On a slow drive even that can take long.
        let request = self.next_request();
        let look = tokio::task::spawn_blocking(move || (path.is_dir(), path.exists(), path));
        self.attempt(look, move |this, (is_folder, exists, path)| {
            if this.request.get() != request {
                return;
            }
            if is_folder {
                this.navigate(path.to_string_lossy().into_owned(), None);
            } else if let Some(parent) = path.parent().filter(|_| exists) {
                let select = path.to_string_lossy().into_owned();
                this.navigate(parent.to_string_lossy().into_owned(), Some(select));
            } else {
                this.fail(format!("There is no folder at {}", path.display()));
            }
        });
    }

    fn go_up(self: &Rc<Self>) {
        let folder = self.state.borrow().folder.clone();
        if let Some(parent) = Path::new(&folder).parent() {
            self.navigate(parent.to_string_lossy().into_owned(), Some(folder.clone()));
        }
    }

    fn navigate(self: &Rc<Self>, folder: String, select: Option<String>) {
        let request = self.next_request();
        self.window.set_error(SharedString::new());
        self.commit_draft();
        let engine = self.engine.clone();
        let panes = self.window.get_mode() == ViewMode::Columns;
        let panes = panes.then(|| self.ancestors_work(&folder));
        let work = async move {
            let listing = engine.open_folder(&folder).await?;
            // Together, so that the panes don't change one after the other.
            let ancestors = match panes {
                Some(panes) => Some(panes.await),
                None => None,
            };
            Ok::<_, anyhow::Error>((listing, ancestors))
        };
        self.attempt(work, move |this, (listing, ancestors)| {
            if this.request.get() == request {
                this.show_folder(listing, select);
                if let Some(ancestors) = ancestors {
                    this.show_ancestors(ancestors);
                }
            }
        });
    }

    fn next_request(&self) -> u64 {
        self.request.set(self.request.get() + 1);
        self.request.get()
    }

    fn show_folder(self: &Rc<Self>, listing: Listing, select: Option<String>) {
        let window = &self.window;
        window.set_editing(false);
        window.set_query(SharedString::new());
        window.set_activity(SharedString::new());
        window.set_folder(listing.folder.as_str().into());
        window.global::<PlaceList>().set_folder(listing.folder.as_str().into());
        let name = crate::db::split_path(&listing.folder).1;
        window.set_folder_name(if name.is_empty() { "/" } else { name }.into());
        window.set_segments(ModelRc::new(VecModel::from(segments(&listing.folder))));
        self.dismiss();
        {
            let mut state = self.state.borrow_mut();
            state.folder = listing.folder.clone();
            state.searching = false;
            state.selection.clear();
            state.expanded.clear();
            // Another folder's metadata columns may be different ones.
            if matches!(state.sort, None | Some((Field::Custom(_) | Field::Folder, _))) {
                state.sort = Some((Field::Name, false));
            }
        }
        window.set_current_column(1);
        window.set_current_row(-1);
        window.set_quick_look(false);
        window.set_peek(ModelRc::default());
        self.sync_expanded();
        self.set_columns(listing.columns);
        self.show_rows(listing.rows);

        let start = select
            .and_then(|path| self.state.borrow().rows.borrow().iter().position(|r| r.path == path));
        // The gallery is for looking at something.
        let first = self.enter_first.take() || window.get_mode() == ViewMode::Gallery;
        let any = !self.state.borrow().rows.borrow().is_empty();
        match start.or((first && any).then_some(0)) {
            Some(row) => self.select_only(row),
            None => window.invoke_scroll_to_top(),
        }
        let db = self.engine.db().clone();
        self.attempt(async move { db.set_setting(LAST_FOLDER, &listing.folder).await }, |_, ()| {});
    }

    /// Put `rows` in the grid in the current order, keeping the current row
    /// and selection on the same files.
    fn show_rows(self: &Rc<Self>, mut rows: Vec<FileRow>) {
        let mut state = self.state.borrow_mut();
        if state.expanded.is_empty() || state.searching {
            sort_rows(&mut rows, state.sort, &state.columns);
            if !state.searching {
                // What was in folders that are collapsed by now.
                let folder = state.folder.as_str();
                rows.retain(|r| crate::db::split_path(&r.path).0 == folder);
            }
        } else {
            rows = sort_tree(rows, &state.folder, &state.expanded, state.sort, &state.columns);
        }

        let old = state.rows.replace(rows);
        let current = usize::try_from(self.window.get_current_row()).ok();
        let current = current.and_then(|i| old.get(i)).map(|r| r.path.as_str());
        let rows = state.rows.borrow();
        let current = current.and_then(|path| rows.iter().position(|r| r.path == path));
        let present: HashSet<&str> = rows.iter().map(|r| r.path.as_str()).collect();
        let arrived: HashSet<String> =
            self.arriving.borrow_mut().extract_if(|p| present.contains(p.as_str())).collect();
        let first = rows.iter().position(|r| arrived.contains(&r.path));
        let current = first.or(current);
        let old_selection = if arrived.is_empty() { &state.selection } else { &arrived };
        let selection: HashSet<String> =
            old_selection.iter().filter(|p| present.contains(p.as_str())).cloned().collect();
        drop(rows);
        state.anchor = current.unwrap_or(0);
        state.selection = selection;
        drop(state);

        self.window.set_current_row(current.map_or(-1, to_int));
        self.model.update_from(&old);
        self.sync_selection();
        // The files may have changed even if the selection didn't.
        self.inspect_soon();
    }

    /// Bring the grid up to date with the index, unless the user is in the
    /// middle of an edit: then it happens when they are done.
    fn refresh_soon(self: &Rc<Self>) {
        self.stale.set(true);
        if self.refresh_timer.running() || self.refreshing.get() || self.window.get_editing() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.refresh_timer.start(TimerMode::SingleShot, REFRESH_INTERVAL, move || {
            if let Some(this) = weak.upgrade() {
                this.refresh();
            }
        });
    }

    fn refresh(self: &Rc<Self>) {
        if self.refreshing.get() || self.window.get_editing() {
            return;
        }
        self.stale.set(false);
        self.refreshing.set(true);
        let (request, edits) = (self.request.get(), self.edits.get());
        let (searching, folder) = {
            let state = self.state.borrow();
            (state.searching, state.folder.clone())
        };
        let search = searching.then(|| self.search_work());
        let engine = self.engine.clone();
        let columns = self.state.borrow().columns.clone();
        let expanded = self.state.borrow().expanded.clone();
        let asked_for = columns.clone();
        let work = async move {
            if let Some(search) = search {
                return search.await.map(Some);
            }
            let mut listing = engine.list(&folder).await?;
            for folder in &expanded {
                // It may be gone, and then its parent's listing says so.
                listing.rows.extend(engine.contents(folder, &columns).await.unwrap_or_default());
            }
            // If the columns are just being changed the values don't line up
            // with those on screen, and it takes another try.
            Ok((listing.columns == columns).then_some(listing.rows))
        };
        self.spawn(work, move |this, rows: Result<Option<Vec<FileRow>>>| {
            this.refreshing.set(false);
            // An edit made since this refresh began would vanish from view.
            // Likewise, its rows would not fit columns chosen since.
            let outdated = this.is_outdated(edits)
                || this.window.get_editing()
                || this.state.borrow().columns != asked_for;
            if this.request.get() == request {
                match rows {
                    Ok(Some(rows)) if !outdated => this.show_rows(rows),
                    Ok(_) => this.stale.set(true),
                    Err(e) => this.fail(format!("{e:#}")),
                }
            }
            if this.stale.get() {
                this.refresh_soon();
            }
        });
    }

    fn list_children(self: &Rc<Self>, path: &str) {
        let (engine, path) = (self.engine.clone(), path.to_owned());
        self.attempt(async move { engine.children(&path).await }, |this, names| {
            this.window.set_child_folders(strings(names.iter().map(String::as_str)));
            if !names.is_empty() {
                this.window.invoke_show_child_folders();
            }
        });
    }

    // ─── Searching ──────────────────────────────────────────────────────────

    fn search_soon(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.search_timer.start(TimerMode::SingleShot, SEARCH_DELAY, move || {
            if let Some(this) = weak.upgrade() {
                this.search();
            }
        });
    }

    fn search_work(&self) -> impl Future<Output = Result<Vec<FileRow>>> + Send + use<> {
        let engine = self.engine.clone();
        let query = self.window.get_query().to_string();
        let state = self.state.borrow();
        let folder = (!self.window.get_search_everywhere()).then(|| state.folder.clone());
        let columns = state.columns.clone();
        async move { engine.search(&query, folder.as_deref(), &columns).await }
    }

    fn search(self: &Rc<Self>) {
        if self.window.get_query().trim().is_empty() {
            if self.state.borrow().searching {
                let folder = self.state.borrow().folder.clone();
                self.navigate(folder, None);
            }
            return;
        }
        let request = self.next_request();
        let columns = self.state.borrow().columns.clone();
        self.attempt(self.search_work(), move |this, rows| {
            if this.request.get() != request {
                return;
            }
            if this.state.borrow().columns != columns {
                // The results would not fit the columns chosen since.
                this.search();
                return;
            }
            {
                let mut state = this.state.borrow_mut();
                state.searching = true;
                state.sort = None;
                state.selection.clear();
                state.expanded.drain().for_each(|folder| this.engine.collapse(&folder));
            }
            this.sync_expanded();
            this.window.set_ancestors(ModelRc::default());
            this.window.set_editing(false);
            this.window.set_current_row(-1);
            this.sync_columns();
            this.show_rows(rows);
            this.window.invoke_scroll_to_top();
        });
    }

    fn end_search(self: &Rc<Self>) {
        self.search_timer.stop();
        self.window.set_query(SharedString::new());
        self.search();
        self.window.invoke_focus_grid();
    }

    fn toggle_tree_indexing(self: &Rc<Self>) {
        if self.window.get_indexing_tree() {
            self.engine.stop_indexing_tree();
            return;
        }
        self.window.set_indexing_tree(true);
        self.window.set_activity("Looking for changes…".into());
        let (engine, folder) = (self.engine.clone(), self.state.borrow().folder.clone());
        self.spawn(async move { engine.index_tree(&folder).await }, |this, result| {
            this.window.set_indexing_tree(false);
            this.window.set_activity(match result {
                Ok(count) => format!("Indexed {count} folders").into(),
                Err(e) => {
                    this.fail(format!("{e:#}"));
                    SharedString::new()
                }
            });
        });
    }

    // ─── Selection and keyboard ─────────────────────────────────────────────

    fn press(self: &Rc<Self>, row: i32, column: i32, toggle: bool, extend: bool, secondary: bool) {
        if self.window.get_editing() {
            self.commit_edit(0, 0);
        }
        self.window.invoke_focus_grid();
        let Ok(index) = usize::try_from(row) else { return };
        let Some(path) = self.path_at(index) else { return };
        self.window.set_current_row(row);
        self.window.set_current_column(if self.is_spreadsheet() { column } else { 1 });
        let selected = {
            let state = self.state.borrow();
            state.selection.contains(&path) && (toggle || state.selection.len() > 1)
        };
        self.pressed_again.set(None);
        self.arriving.borrow_mut().clear();
        if selected && !extend {
            // A menu for the whole selection, or it is about to be dragged.
            self.pressed_again.set((!secondary).then_some((index, toggle)));
        } else if extend {
            self.extend_to(index);
        } else {
            let mut state = self.state.borrow_mut();
            state.anchor = index;
            if !toggle || secondary {
                state.selection = HashSet::from([path]);
            } else {
                state.selection.insert(path);
            }
        }
        self.sync_selection();
        if secondary {
            self.show_menu(true);
        }
    }

    /// The button was released above the row where it was pressed.
    fn click(self: &Rc<Self>, row: i32) {
        let Some((index, toggle)) = self.pressed_again.take() else { return };
        if to_int(index) != row || self.is_dragging() {
            return;
        }
        if !toggle {
            return self.select_only(index);
        }
        if let Some(path) = self.path_at(index) {
            self.state.borrow_mut().selection.remove(&path);
            self.sync_selection();
        }
    }

    fn path_at(&self, row: usize) -> Option<String> {
        self.state.borrow().rows.borrow().get(row).map(|r| r.path.clone())
    }

    fn select_only(self: &Rc<Self>, row: usize) {
        let Some(path) = self.path_at(row) else { return };
        {
            let mut state = self.state.borrow_mut();
            state.selection = HashSet::from([path]);
            state.anchor = row;
        }
        self.window.set_current_row(to_int(row));
        self.sync_selection();
        self.window.invoke_reveal_current();
    }

    fn extend_to(&self, row: usize) {
        let mut state = self.state.borrow_mut();
        let range = state.anchor.min(row)..=state.anchor.max(row);
        let paths = state
            .rows
            .borrow()
            .get(range)
            .unwrap_or_default()
            .iter()
            .map(|r| r.path.clone())
            .collect();
        state.selection = paths;
    }

    fn sync_selection(self: &Rc<Self>) {
        let state = self.state.borrow();
        self.model.select(&state.selection);
        let count = state.rows.borrow().len();
        let kind = match (state.searching, count) {
            (true, 1) => "result",
            (true, _) => "results",
            (false, 1) => "item",
            (false, _) => "items",
        };
        let more = if state.searching && count == crate::db::SEARCH_LIMIT { "first " } else { "" };
        let selected = match state.selection.len() {
            0 => String::new(),
            n => format!(", {n} selected"),
        };
        self.window.set_status(format!("{more}{count} {kind}{selected}").into());
        drop(state);
        self.selection_changed();
    }

    /// The selected files in the order shown, and nothing if none are.
    fn selected(&self) -> Vec<String> {
        let state = self.state.borrow();
        let rows = state.rows.borrow();
        rows.iter().map(|r| &r.path).filter(|p| state.selection.contains(*p)).cloned().collect()
    }

    fn current(&self) -> Option<FileRow> {
        let row = usize::try_from(self.window.get_current_row()).ok()?;
        self.state.borrow().rows.borrow().get(row).cloned()
    }

    fn move_by(self: &Rc<Self>, rows: i32, columns: i32, extend: bool) {
        let count = self.state.borrow().rows.borrow().len();
        if count == 0 {
            return;
        }
        let last_column = to_int(self.fields().len()) + 1;
        let column = self.window.get_current_column().saturating_add(columns).clamp(0, last_column);
        self.window.set_current_column(column);
        let current = self.window.get_current_row();
        let row = match current {
            // Nothing is current yet: start at the top, or at the end.
            -1 if rows != i32::MAX => 0,
            row => row.saturating_add(rows).clamp(0, to_int(count) - 1),
        };
        let index = usize::try_from(row).unwrap_or(0);
        if extend {
            self.extend_to(index);
            self.window.set_current_row(row);
            self.sync_selection();
            self.window.invoke_reveal_current();
        } else if row != current {
            self.select_only(index);
        } else {
            self.window.invoke_reveal_current();
        }
    }

    /// Handle a key that the focused element did not want.
    fn key(self: &Rc<Self>, text: &str, control: bool, shift: bool, alt: bool) -> bool {
        let is = |key: Key| text == SharedString::from(key).as_str();
        let window = &self.window;
        if control {
            match text.to_lowercase().as_str() {
                "a" => {
                    let all = {
                        let state = self.state.borrow();
                        state.rows.borrow().iter().map(|r| r.path.clone()).collect()
                    };
                    self.state.borrow_mut().selection = all;
                    self.sync_selection();
                }
                "f" => window.invoke_focus_search(),
                "l" => window.set_editing_path(true),
                "i" => {
                    if !window.get_sidebar_open() {
                        self.toggle_sidebar();
                    }
                    window.invoke_focus_sidebar();
                }
                "d" => self.pin_folders(),
                "c" => self.copy_files(false),
                "x" => self.copy_files(true),
                "v" => self.paste(),
                "o" => self.ask_for_app(),
                "r" => self.reload(),
                "z" => self.undo(),
                key => match Self::mode_for_key(key) {
                    Some(mode) => self.set_mode(mode),
                    None => return false,
                },
            }
            return true;
        }
        if alt {
            if is(Key::LeftArrow) || is(Key::UpArrow) {
                self.go_up();
                return true;
            }
            return false;
        }
        let page = window.get_rows_per_page();
        let sideways = matches!(window.get_mode(), ViewMode::Icons | ViewMode::Gallery);
        if is(Key::UpArrow) {
            self.move_lines(-1, shift);
        } else if is(Key::DownArrow) {
            self.move_lines(1, shift);
        } else if is(Key::PageUp) {
            self.move_by(-page, 0, shift);
        } else if is(Key::PageDown) {
            self.move_by(page, 0, shift);
        } else if is(Key::Home) {
            self.move_by(i32::MIN, 0, shift);
        } else if is(Key::End) {
            self.move_by(i32::MAX, 0, shift);
        } else if is(Key::LeftArrow) || is(Key::RightArrow) {
            let right = is(Key::RightArrow);
            let by = if right { 1 } else { -1 };
            if sideways {
                self.move_by(by, 0, shift);
            } else if self.is_spreadsheet() {
                self.move_by(0, by, shift);
            } else {
                self.step_sideways(right);
            }
        } else if is(Key::Return) {
            self.open_current();
        } else if is(Key::Backspace) {
            self.go_up();
        } else if is(Key::Delete) {
            self.ask_to_trash();
        } else if is(Key::F2) {
            self.begin_edit();
        } else if is(Key::F5) {
            self.reload();
        } else if is(Key::F6) {
            window.set_editing_path(true);
        } else if is(Key::F9) {
            self.toggle_places();
        } else if is(Key::F11) {
            self.toggle_sidebar();
        } else if is(Key::Escape) {
            self.escape();
        } else if text == " " && !self.is_typing() {
            self.toggle_quick_look();
        } else {
            return self.type_ahead(text);
        }
        true
    }

    fn escape(self: &Rc<Self>) {
        let window = &self.window;
        if self.is_dragging() {
            self.end_drag();
        } else if self.state.borrow().question.is_some() {
            self.dismiss();
        } else if window.get_quick_look() {
            self.toggle_quick_look();
        } else if !window.get_query().is_empty() {
            self.end_search();
        } else if !window.get_error().is_empty() {
            window.set_error(SharedString::new());
        } else {
            window.set_show_column_form(false);
            window.set_show_view_form(false);
            self.deselect();
        }
        window.invoke_focus_grid();
    }

    fn deselect(self: &Rc<Self>) {
        if self.window.get_editing() {
            self.commit_edit(0, 0);
        }
        self.state.borrow_mut().selection.clear();
        self.sync_selection();
        self.window.invoke_focus_grid();
    }

    fn reload(self: &Rc<Self>) {
        let (searching, folder) = {
            let state = self.state.borrow();
            (state.searching, state.folder.clone())
        };
        if searching {
            self.search();
        } else {
            let current = self.current().map(|r| r.path);
            self.navigate(folder, current);
        }
    }

    // ─── Opening and editing ────────────────────────────────────────────────

    fn activate(self: &Rc<Self>, row: i32, column: i32) {
        self.window.set_current_row(row);
        self.window.set_current_column(column);
        if column == 0 || !self.is_spreadsheet() { self.open_current() } else { self.begin_edit() }
    }

    fn open_current(self: &Rc<Self>) {
        let Some(row) = self.current() else { return };
        if row.is_folder() {
            self.navigate(row.path, None);
        } else {
            self.open_file(row.path.into());
        }
    }

    fn reveal(&self) {
        if let Some(row) = self.current()
            && let Err(e) = crate::fileops::reveal(Path::new(&row.path))
        {
            self.fail(e);
        }
    }

    fn begin_rename(self: &Rc<Self>) {
        self.window.set_current_column(1);
        self.begin_edit();
    }

    /// Edit the current cell, or the name if that is an icon.
    fn begin_edit(self: &Rc<Self>) {
        let Some(row) = self.current() else { return };
        if self.window.get_current_column() == 0 {
            self.window.set_current_column(1);
        }
        // Of a file's name, most often only the part before the dot changes.
        let stem = match self.current_field() {
            Some(Field::Name) if !row.is_folder() => row.filename.rfind('.').filter(|i| *i > 0),
            _ => None,
        };
        self.window.set_edit_select(stem.map_or(-1, to_int));
        self.window.set_quick_look(false);
        let text = match self.current_field() {
            Some(Field::Name) => row.filename,
            Some(Field::Custom(i)) => row.values[i].clone().unwrap_or_default(),
            _ => return,
        };
        self.window.invoke_reveal_current();
        self.window.set_edit_text(text.into());
        self.window.set_editing(true);
    }

    fn end_edit(self: &Rc<Self>) {
        self.window.set_editing(false);
        self.window.invoke_focus_grid();
        if self.stale.get() {
            self.refresh_soon();
        }
    }

    /// Save the cell being edited and move on by so many rows and columns.
    fn commit_edit(self: &Rc<Self>, rows: i32, columns: i32) {
        if !self.window.get_editing() {
            return;
        }
        let input = self.window.get_edit_text().to_string();
        let (row, field) = (self.current(), self.current_field());
        self.end_edit();
        match (row, field) {
            (Some(row), Some(Field::Name)) if input != row.filename => {
                self.rename(row.path, input);
                return;
            }
            (Some(row), Some(Field::Custom(i)))
                if input.trim() != row.values[i].as_deref().unwrap_or_default() =>
            {
                let column = self.state.borrow().columns[i].clone();
                if !self.save(vec![row.path], i, &column, input) {
                    return;
                }
            }
            _ => {}
        }
        if (rows, columns) != (0, 0) && self.is_spreadsheet() {
            self.move_by(rows, columns, false);
        }
    }

    fn rename(self: &Rc<Self>, path: String, name: String) {
        let engine = self.engine.clone();
        let old = path.clone();
        let was_selected = self.state.borrow().selection.contains(&path);
        let was_current = self.current().is_some_and(|r| r.path == path);
        self.change(async move { engine.rename(&path, &name).await }, move |this, new| {
            let row = {
                let mut state = this.state.borrow_mut();
                // Unless the user went on to something else. A listing with
                // the new name may have come first and emptied the selection.
                let untouched = state.selection.remove(&old) || state.selection.is_empty();
                if was_selected && untouched {
                    state.selection.insert(new.clone());
                }
                let mut rows = state.rows.borrow_mut();
                if let Some(row) = rows.iter_mut().find(|r| r.path == old) {
                    crate::db::split_path(&new).1.clone_into(&mut row.filename);
                    row.path.clone_from(&new);
                }
                rows.iter().position(|r| r.path == new)
            };
            if was_current && this.window.get_current_row() < 0 {
                this.window.set_current_row(row.map_or(-1, to_int));
            }
            this.model.touch(&new);
            this.sync_selection();
        });
    }

    /// Like [`Self::attempt`] for work that changes files. What is read from
    /// the index meanwhile may or may not have the change, so it isn't shown.
    fn change<T: Send + 'static>(
        self: &Rc<Self>,
        work: impl Future<Output = Result<T>> + Send + 'static,
        then: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        self.changing.set(self.changing.get() + 1);
        // On its own, so that even a crash is reported back here.
        let task = tokio::spawn(work);
        let work = async move { task.await.unwrap_or_else(|e| Err(e.into())) };
        self.spawn(work, |this, result| {
            this.changing.set(this.changing.get() - 1);
            this.edits.set(this.edits.get() + 1);
            match result {
                Ok(value) => then(this, value),
                Err(e) => this.fail(format!("{e:#}")),
            }
            this.refresh_soon();
            this.inspect_soon();
        });
    }

    /// Whether the files have been changed from here since `edits` was noted,
    /// or are just being changed.
    fn is_outdated(&self, edits: u64) -> bool {
        self.changing.get() > 0 || self.edits.get() != edits
    }

    /// Set column `i` of `paths`, in the grid straight away and in the files
    /// as soon as possible. Returns whether the value was acceptable.
    fn save(self: &Rc<Self>, paths: Vec<String>, i: usize, column: &Column, input: String) -> bool {
        let value = match column.data_type.normalise(&input) {
            Ok(value) => value,
            Err(e) => {
                self.fail(e);
                return false;
            }
        };
        let targets: HashSet<&str> = paths.iter().map(String::as_str).collect();
        {
            let state = self.state.borrow();
            let mut rows = state.rows.borrow_mut();
            for row in rows.iter_mut().filter(|r| targets.contains(r.path.as_str())) {
                row.values[i].clone_from(&value);
            }
        }
        self.model.refresh();
        let (engine, column) = (self.engine.clone(), column.spec.clone());
        self.change(async move { engine.edit(paths, &column, &input).await }, |_, ()| {});
        true
    }

    fn undo(self: &Rc<Self>) {
        let engine = self.engine.clone();
        self.change(async move { engine.undo().await }, |this, files| {
            this.window.set_activity(match files {
                Some(1) => "Reverted 1 file".into(),
                Some(n) => format!("Reverted {n} files").into(),
                None => "Nothing to undo".into(),
            });
        });
    }

    // ─── Bulk edits and file operations ─────────────────────────────────────

    fn ask(&self, question: Question) {
        let files = |n: usize| if n == 1 { "1 file".to_owned() } else { format!("{n} files") };
        let (text, action) = match &question {
            Question::Trash(paths) if paths.len() == 1 => {
                let name = crate::db::split_path(&paths[0]).1;
                (format!("Move “{name}” to the trash?"), "Move to Trash")
            }
            Question::Trash(paths) => {
                (format!("Move {} to the trash?", files(paths.len())), "Move to Trash")
            }
            Question::Fill { paths, column, value } => {
                let n = files(paths.len());
                let change = match value.as_str() {
                    "" => format!("clear {}", column.label),
                    value => format!("set {} to “{value}”", column.label),
                };
                (format!("Editing {n}: {change}?"), "Apply")
            }
            Question::Replace(request, count) => {
                let what = match (count, request.paths.as_slice()) {
                    (1, [one]) => format!("“{}” is", crate::db::split_path(one).1),
                    (1, _) => "1 file is".to_owned(),
                    (n, _) => format!("{n} files are"),
                };
                let folder = crate::db::split_path(&request.folder).1;
                (format!("{what} already in “{folder}”."), "Keep Both")
            }
        };
        let other = if matches!(question, Question::Replace(..)) { "Replace" } else { "" };
        self.window.set_question_other(other.into());
        self.state.borrow_mut().question = Some(question);
        self.window.set_question(text.into());
        self.window.set_question_action(action.into());
    }

    fn dismiss(&self) {
        self.state.borrow_mut().question = None;
        self.window.set_question(SharedString::new());
    }

    fn confirm(self: &Rc<Self>, other: bool) {
        let question = self.state.borrow_mut().question.take();
        self.dismiss();
        self.window.invoke_focus_grid();
        match question {
            Some(Question::Trash(paths)) => {
                let engine = self.engine.clone();
                self.attempt(async move { engine.trash(&paths).await }, |this, ()| {
                    this.refresh_soon();
                });
            }
            Some(Question::Fill { paths, column, value }) => {
                // The column may have moved since the question was asked.
                let index = self.state.borrow().columns.iter().position(|c| c.id == column.id);
                if let Some(i) = index {
                    self.save(paths, i, &column, value);
                }
            }
            Some(Question::Replace(request, _)) => {
                self.transfer(request, if other { Clash::Replace } else { Clash::KeepBoth });
            }
            None => {}
        }
    }

    fn ask_to_trash(&self) {
        let paths = self.selected();
        if !paths.is_empty() {
            self.ask(Question::Trash(paths));
        }
    }

    /// Repeat the value in row `from` in all rows up to and including `to`.
    fn ask_to_fill(&self, from: i32, to: i32) {
        let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) else { return };
        let paths = {
            let state = self.state.borrow();
            let rows = state.rows.borrow();
            let range = from.min(to)..=from.max(to);
            let range = rows.iter().enumerate().filter(|(i, _)| range.contains(i) && *i != from);
            range.map(|(_, r)| r.path.clone()).collect()
        };
        self.ask_to_apply(from, paths);
    }

    fn ask_to_fill_selection(&self) {
        let Some(current) = self.current() else { return };
        let Ok(row) = usize::try_from(self.window.get_current_row()) else { return };
        let others = self.selected().into_iter().filter(|p| *p != current.path).collect();
        self.ask_to_apply(row, others);
    }

    fn ask_to_apply(&self, from: usize, paths: Vec<String>) {
        let Some(Field::Custom(i)) = self.current_field() else {
            self.fail("Choose a cell in a metadata column first".to_owned());
            return;
        };
        if paths.is_empty() {
            self.fail("Select the other files to apply this value to as well".to_owned());
            return;
        }
        let (column, value) = {
            let state = self.state.borrow();
            let value = state.rows.borrow().get(from).and_then(|r| r.values[i].clone());
            (state.columns[i].clone(), value.unwrap_or_default())
        };
        self.ask(Question::Fill { paths, column, value });
    }

    // ─── Columns and views ──────────────────────────────────────────────────

    /// What the columns right of the name show.
    fn fields(&self) -> Vec<Field> {
        let state = self.state.borrow();
        let mut fields = Vec::from_iter(state.searching.then_some(Field::Folder));
        if self.is_spreadsheet() {
            fields.extend([Field::Kind, Field::Size, Field::Modified]);
            fields.extend((0..state.columns.len()).map(Field::Custom));
        } else {
            fields.extend([Field::Modified, Field::Size, Field::Kind]);
        }
        fields
    }

    fn field_at(&self, column: i32) -> Option<Field> {
        match column {
            1 => Some(Field::Name),
            _ => self.fields().get(usize::try_from(column).ok()?.checked_sub(2)?).copied(),
        }
    }

    fn current_field(&self) -> Option<Field> {
        self.field_at(self.window.get_current_column())
    }

    fn width_of(&self, field: Field) -> f32 {
        let state = self.state.borrow();
        if let Field::Custom(i) = field {
            return state.columns[i].width_px as f32;
        }
        let saved = state.widths.get(field.title()).and_then(serde_json::Value::as_f64);
        saved.map_or(field.default_width(), |w| w as f32)
    }

    /// Show a different set of metadata columns. The rows have to follow.
    fn set_columns(&self, columns: Vec<Column>) {
        self.state.borrow_mut().columns = columns;
        self.sync_columns();
    }

    fn sync_columns(&self) {
        let fields = self.fields();
        let state = self.state.borrow();
        let direction = |field| match state.sort {
            Some((f, descending)) if f == field => {
                if descending {
                    -1
                } else {
                    1
                }
            }
            _ => 0,
        };
        let mut x = 0.0;
        let columns: Vec<ColumnData> = fields
            .iter()
            .map(|&field| {
                let width = self.width_of(field);
                let (title, custom) = match field {
                    Field::Custom(i) => (state.columns[i].label.as_str(), true),
                    _ => (field.title(), false),
                };
                let data =
                    ColumnData { title: title.into(), x, width, sort: direction(field), custom };
                x += width;
                data
            })
            .collect();
        let sorted = views::SORT_FIELDS.iter().position(|f| direction(*f) != 0);
        self.window.set_sort_field(sorted.map_or(-1, to_int));
        self.window.set_sort_descending(state.sort.is_some_and(|(_, descending)| descending));
        self.window.set_columns(ModelRc::new(VecModel::from(columns)));
        self.window.set_columns_width(x);
        self.window.set_name_width(self.width_of(Field::Name));
        self.window.set_name_sort(direction(Field::Name));
        self.model.set_layout(fields, state.columns.iter().map(|c| c.data_type).collect());
    }

    fn column_at(&self, x: f32) -> i32 {
        let mut end = 0.0;
        let fields = self.fields();
        let index = fields.iter().position(|&f| {
            end += self.width_of(f);
            x < end
        });
        to_int(index.unwrap_or(fields.len().saturating_sub(1))) + 2
    }

    fn sort_by(self: &Rc<Self>, column: i32) {
        if let Some(field) = self.field_at(column) {
            self.sort_by_field(field);
        }
    }

    fn sort_by_field(self: &Rc<Self>, field: Field) {
        {
            let mut state = self.state.borrow_mut();
            let descending = matches!(state.sort, Some((f, false)) if f == field);
            state.sort = Some((field, descending));
        }
        self.sync_columns();
        let rows = self.state.borrow().rows.borrow().clone();
        self.show_rows(rows);
    }

    fn resize_column(self: &Rc<Self>, column: i32, width: f32) {
        let Some(field) = self.field_at(column) else { return };
        let width = width.round();
        let custom = {
            let mut state = self.state.borrow_mut();
            if let Field::Custom(i) = field {
                state.columns[i].spec.width_px = width as i64;
                Some((state.columns[i].id, width as i64))
            } else {
                state.widths.insert(field.title().to_owned(), width.into());
                None
            }
        };
        self.update_widths();

        // Dragging calls this for every pixel; save when it stops.
        let weak = Rc::downgrade(self);
        self.save_timer.start(TimerMode::SingleShot, SAVE_DELAY, move || {
            let Some(this) = weak.upgrade() else { return };
            let db = this.engine.db().clone();
            let widths = serde_json::Value::from(this.state.borrow().widths.clone()).to_string();
            let work = async move {
                match custom {
                    Some((id, width)) => db.set_column_width(id, width).await,
                    None => db.set_setting(COLUMN_WIDTHS, &widths).await,
                }
            };
            this.attempt(work, |_, ()| {});
        });
    }

    /// Change widths within the existing model. Replacing the model would
    /// destroy the handle being dragged.
    fn update_widths(&self) {
        use slint::Model;
        let model = self.window.get_columns();
        let mut x = 0.0;
        for (i, field) in self.fields().into_iter().enumerate() {
            let width = self.width_of(field);
            if let Some(data) = model.row_data(i) {
                model.set_row_data(i, ColumnData { x, width, ..data });
            }
            x += width;
        }
        self.window.set_columns_width(x);
        self.window.set_name_width(self.width_of(Field::Name));
    }

    /// Switch the open folder to these columns and remember that.
    fn use_columns(self: &Rc<Self>, columns: Vec<Column>) {
        let ids: Vec<i64> = columns.iter().map(|c| c.id).collect();
        let keep: Vec<Option<usize>> = {
            let state = self.state.borrow();
            columns.iter().map(|c| state.columns.iter().position(|old| old.id == c.id)).collect()
        };
        {
            // Carry over the values of columns that stay; the refresh below
            // fills in the rest.
            let mut state = self.state.borrow_mut();
            for row in state.rows.borrow_mut().iter_mut() {
                row.values = keep.iter().map(|k| k.and_then(|i| row.values[i].clone())).collect();
            }
            if let Some((Field::Custom(i), descending)) = state.sort {
                let moved = keep.iter().position(|k| *k == Some(i));
                state.sort = moved.map(|i| (Field::Custom(i), descending));
            }
        }
        self.set_columns(columns);
        self.model.refresh();
        let last = to_int(self.fields().len()) + 1;
        self.window.set_current_column(self.window.get_current_column().min(last));

        let (db, folder) = (self.engine.db().clone(), self.state.borrow().folder.clone());
        self.attempt(async move { db.set_folder_columns(&folder, &ids).await }, |this, ()| {
            this.refresh_soon();
        });
    }

    fn apply_preset(self: &Rc<Self>, index: i32) {
        let Some(preset) = usize::try_from(index).ok().and_then(|i| PRESETS.get(i)) else { return };
        self.window.set_show_column_form(false);
        self.window.invoke_focus_grid();
        let (db, wanted) = (self.engine.db().clone(), preset.columns());
        let work = async move {
            // Leave columns that exist already the way the user has them.
            let existing = db.columns().await?;
            let same = |s: &ColumnSpec, c: &Column| c.namespace == s.namespace && c.key == s.key;
            let specs: Vec<ColumnSpec> = wanted
                .into_iter()
                .map(|s| match existing.iter().find(|c| same(&s, c)) {
                    Some(column) => column.spec.clone(),
                    None => s,
                })
                .collect();
            db.save_columns(&specs).await
        };
        self.attempt(work, |this, columns| this.use_columns(columns));
    }

    fn add_column(self: &Rc<Self>, label: &str, tag: &str, kind: &str) -> bool {
        let spec = match ColumnSpec::from_tag(label, tag, DataType::parse(kind)) {
            Ok(spec) => spec,
            Err(e) => {
                self.fail(e);
                return false;
            }
        };
        self.window.set_error(SharedString::new());
        let db = self.engine.db().clone();
        self.attempt(async move { db.save_columns(&[spec]).await }, |this, added| {
            let mut columns = this.state.borrow().columns.clone();
            for column in added {
                match columns.iter_mut().find(|c| c.id == column.id) {
                    Some(existing) => *existing = column,
                    None => columns.push(column),
                }
            }
            this.use_columns(columns);
        });
        true
    }

    fn move_column(self: &Rc<Self>, column: i32, by: i32) {
        let Some(Field::Custom(from)) = self.field_at(column) else { return };
        let mut columns = self.state.borrow().columns.clone();
        let Some(to) = from.checked_add_signed(by as isize).filter(|i| *i < columns.len()) else {
            return;
        };
        columns.swap(from, to);
        self.use_columns(columns);
    }

    fn remove_column(self: &Rc<Self>, column: i32) {
        let Some(Field::Custom(index)) = self.field_at(column) else { return };
        let mut columns = self.state.borrow().columns.clone();
        columns.remove(index);
        self.use_columns(columns);
    }

    fn load_views(self: &Rc<Self>) {
        let db = self.engine.db().clone();
        self.attempt(async move { db.views().await }, |this, views| {
            this.window.set_views(strings(views.iter().map(|v| v.name.as_str())));
        });
    }

    fn apply_view(self: &Rc<Self>, name: String) {
        let db = self.engine.db().clone();
        let work = async move {
            let (views, columns) = (db.views().await?, db.columns().await?);
            let ids = views.into_iter().find(|v| v.name == name).map(|v| v.column_ids);
            let ids = ids.unwrap_or_default();
            let find = |id: i64| columns.iter().find(|c| c.id == id).cloned();
            Ok::<_, anyhow::Error>(ids.into_iter().filter_map(find).collect())
        };
        self.attempt(work, |this, columns: Vec<Column>| this.use_columns(columns));
    }

    fn save_view(self: &Rc<Self>, name: &str) {
        let name = name.trim().to_owned();
        if name.is_empty() {
            return;
        }
        self.window.set_show_view_form(false);
        self.window.invoke_focus_grid();
        let column_ids = self.state.borrow().columns.iter().map(|c| c.id).collect();
        let (db, view) = (self.engine.db().clone(), View { name, column_ids });
        self.attempt(async move { db.save_view(&view).await }, |this, ()| this.load_views());
    }

    fn delete_view(self: &Rc<Self>, name: String) {
        let db = self.engine.db().clone();
        self.attempt(async move { db.delete_view(&name).await }, |this, ()| this.load_views());
    }
}

// ─── Helpers ────────────────────────────────────────────────────────────────

fn to_int(n: usize) -> i32 {
    i32::try_from(n).unwrap_or(i32::MAX)
}

fn strings<'a>(items: impl Iterator<Item = &'a str>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(items.map(SharedString::from).collect::<Vec<_>>()))
}

/// Make a path typed by the user absolute, resolving `~`, `.` and `..`.
fn resolve(input: &str, folder: &str) -> PathBuf {
    let home = || dirs::home_dir().unwrap_or_else(|| "/".into());
    let path = match input.strip_prefix('~') {
        Some("") => home(),
        Some(rest) if rest.starts_with('/') => home().join(rest.trim_start_matches('/')),
        _ => Path::new(folder).join(input),
    };
    let path = std::path::absolute(&path).unwrap_or(path);
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                clean.pop();
            }
            part => clean.push(part),
        }
    }
    clean
}

fn segments(folder: &str) -> Vec<Segment> {
    let mut path = String::new();
    let mut out = vec![Segment { label: "/".into(), path: "/".into() }];
    for part in folder.split('/').filter(|p| !p.is_empty()) {
        path.push('/');
        path.push_str(part);
        out.push(Segment { label: part.into(), path: path.as_str().into() });
    }
    out
}

/// Folders first, then by `sort`, with files lacking a value at the end
/// whichever the direction. Without `sort` the order is left alone.
fn sort_rows(rows: &mut [FileRow], sort: Option<(Field, bool)>, columns: &[Column]) {
    let Some((field, descending)) = sort else { return };
    let text = |s: &str| s.to_lowercase();
    rows.sort_by_cached_key(|r| text(&r.filename));
    let compare = |a: &FileRow, b: &FileRow| match field {
        // Sorted above.
        Field::Name => text(&a.filename).cmp(&text(&b.filename)),
        Field::Folder => text(&a.path).cmp(&text(&b.path)),
        Field::Kind => a.kind.cmp(&b.kind),
        Field::Size => a.size_bytes.cmp(&b.size_bytes),
        Field::Modified => a.mtime.cmp(&b.mtime),
        Field::Custom(i) if i < columns.len() => {
            let (Some(a), Some(b)) = (&a.values[i], &b.values[i]) else { return Ordering::Equal };
            match (a.parse::<f64>(), b.parse::<f64>()) {
                (Ok(a), Ok(b)) => a.total_cmp(&b),
                (Ok(_), Err(_)) => Ordering::Less,
                (Err(_), Ok(_)) => Ordering::Greater,
                (Err(_), Err(_)) => text(a).cmp(&text(b)),
            }
        }
        Field::Custom(_) => Ordering::Equal,
    };
    let lacks_value = |r: &FileRow| match field {
        Field::Custom(i) => r.values.get(i).is_none_or(Option::is_none),
        _ => false,
    };
    rows.sort_by(|a, b| {
        (!a.is_folder(), lacks_value(a)).cmp(&(!b.is_folder(), lacks_value(b))).then_with(|| {
            let order = compare(a, b);
            if descending { order.reverse() } else { order }
        })
    });
}

/// The files in `folder`, each expanded folder followed by what is in it.
fn sort_tree(
    rows: Vec<FileRow>,
    folder: &str,
    expanded: &HashSet<String>,
    sort: Option<(Field, bool)>,
    columns: &[Column],
) -> Vec<FileRow> {
    let mut by_folder: HashMap<String, Vec<FileRow>> = HashMap::new();
    for row in rows {
        let parent = crate::db::split_path(&row.path).0.to_owned();
        by_folder.entry(parent).or_default().push(row);
    }
    let mut sorted = Vec::new();
    // Still to come, in reverse.
    let mut waiting = Vec::new();
    let mut take = |folder: &str| {
        let mut rows = by_folder.remove(folder).unwrap_or_default();
        sort_rows(&mut rows, sort, columns);
        rows.reverse();
        rows
    };
    waiting.extend(take(folder));
    while let Some(row) = waiting.pop() {
        if expanded.contains(&row.path) {
            let inside = take(&row.path);
            sorted.push(row);
            waiting.extend(inside);
        } else {
            sorted.push(row);
        }
    }
    sorted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_paths_are_resolved() {
        assert_eq!(resolve("/a/./b/../c/", "/x"), Path::new("/a/c"));
        assert_eq!(resolve("sub", "/x"), Path::new("/x/sub"));
        assert_eq!(resolve("../..", "/x"), Path::new("/"));
        assert_eq!(resolve("~", "/x"), dirs::home_dir().unwrap());
        assert_eq!(resolve("~/a", "/x"), dirs::home_dir().unwrap().join("a"));
    }

    #[test]
    fn expanded_folders_are_followed_by_their_contents() {
        let row = |path: &str, kind| FileRow {
            path: path.into(),
            filename: crate::db::split_path(path).1.into(),
            kind,
            size_bytes: None,
            mtime: 0,
            values: Vec::new(),
        };
        let rows = vec![
            row("/d/z.txt", FileKind::Document),
            row("/d/b", FileKind::Folder),
            row("/d/b/c/deep.txt", FileKind::Document),
            row("/d/b/c", FileKind::Folder),
            row("/d/b/a.txt", FileKind::Document),
            row("/d/a", FileKind::Folder),
            row("/d/a/hidden.txt", FileKind::Document),
        ];
        let expanded = HashSet::from(["/d/b".to_owned(), "/d/b/c".to_owned()]);
        let sorted = sort_tree(rows, "/d", &expanded, Some((Field::Name, false)), &[]);
        let paths: Vec<&str> = sorted.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, ["/d/a", "/d/b", "/d/b/c", "/d/b/c/deep.txt", "/d/b/a.txt", "/d/z.txt"]);
    }

    #[test]
    fn sorting_keeps_folders_first_and_missing_values_last() {
        let row = |name: &str, kind, value: Option<&str>| FileRow {
            path: format!("/{name}"),
            filename: name.into(),
            kind,
            size_bytes: None,
            mtime: 0,
            values: vec![value.map(str::to_owned)],
        };
        let spec = ColumnSpec::from_tag("", "EXIF:ISO", DataType::Text).unwrap();
        let columns = [Column { id: 1, spec }];
        let mut rows = vec![
            row("b", FileKind::Image, Some("100")),
            row("none", FileKind::Image, None),
            row("A", FileKind::Image, Some("20")),
            row("z", FileKind::Folder, None),
        ];
        let mut order = |sort| {
            sort_rows(&mut rows, Some(sort), &columns);
            rows.iter().map(|r| r.filename.clone()).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(order((Field::Name, false)), "z A b none");
        assert_eq!(order((Field::Name, true)), "z none b A");
        assert_eq!(order((Field::Custom(0), false)), "z A b none");
        assert_eq!(order((Field::Custom(0), true)), "z b A none");
    }
}
