//! The parts of the [`Controller`] that deal with how files are laid out:
//! the view modes, folders expanded in place, and the panes of the column
//! view.

use std::collections::HashSet;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use slint::{Model, ModelRc, SharedString, TimerMode, VecModel};

use super::generated::{PaneData, PaneRow, ViewMode};
use super::rows::Field;
use super::{Controller, SAVE_DELAY, sort_rows, to_int};
use crate::model::*;

pub const VIEW_SETTINGS: &str = "view_settings";
/// What the sort menu offers.
pub const SORT_FIELDS: [Field; 4] = [Field::Name, Field::Kind, Field::Size, Field::Modified];
/// In the order of their keyboard shortcuts.
const MODES: [(ViewMode, &str); 5] = [
    (ViewMode::Icons, "icons"),
    (ViewMode::List, "list"),
    (ViewMode::Columns, "columns"),
    (ViewMode::Gallery, "gallery"),
    (ViewMode::Spreadsheet, "spreadsheet"),
];
const ICON_SIZES: std::ops::RangeInclusive<f32> = 48.0..=256.0;
const SIDEBAR_WIDTHS: std::ops::RangeInclusive<f32> = 220.0..=640.0;
pub const PLACES_WIDTHS: std::ops::RangeInclusive<f32> = 140.0..=400.0;
/// Letters typed within this time of each other belong to one name.
const TYPING_PAUSE: Duration = Duration::from_millis(900);

/// The folders shown next to the open one: those above it, from the top.
pub type Ancestors = Vec<(String, Vec<FileRow>)>;

pub fn clamp(value: f32, range: &std::ops::RangeInclusive<f32>) -> f32 {
    value.clamp(*range.start(), *range.end())
}

impl Controller {
    // ─── Settings ───────────────────────────────────────────────────────────

    pub(super) fn restore_view_settings(&self, json: &str) {
        let Ok(settings) = serde_json::from_str::<serde_json::Value>(json) else { return };
        let name = settings["mode"].as_str().unwrap_or_default();
        if let Some((mode, _)) = MODES.iter().find(|(_, n)| *n == name) {
            self.window.set_mode(*mode);
        }
        let size = |key: &str| settings[key].as_f64().map(|n| n as f32);
        if let Some(size) = size("icon_size") {
            self.window.set_icon_size(clamp(size, &ICON_SIZES));
        }
        if let Some(width) = size("sidebar_width") {
            self.window.set_sidebar_width(clamp(width, &SIDEBAR_WIDTHS));
        }
        self.window.set_sidebar_open(settings["sidebar_open"].as_bool().unwrap_or(true));
        if let Some(width) = size("places_width") {
            self.window.set_places_width(clamp(width, &PLACES_WIDTHS));
        }
        self.window.set_places_open(settings["places_open"].as_bool().unwrap_or(true));
        let texts = |key: &str| {
            let list = settings[key].as_array().into_iter().flatten();
            list.filter_map(|v| v.as_str().map(str::to_owned)).collect()
        };
        {
            let mut places = self.places.borrow_mut();
            places.hidden = texts("places_hidden");
            places.collapsed = texts("places_collapsed");
        }
        self.sync_places();
    }

    pub(super) fn save_view_settings_soon(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.settings_timer.start(TimerMode::SingleShot, SAVE_DELAY, move || {
            let Some(this) = weak.upgrade() else { return };
            let mode = this.window.get_mode();
            let settings = serde_json::json!({
                "mode": MODES.iter().find(|(m, _)| *m == mode).map(|(_, name)| name),
                "icon_size": this.window.get_icon_size(),
                "sidebar_open": this.window.get_sidebar_open(),
                "sidebar_width": this.window.get_sidebar_width(),
                "places_open": this.window.get_places_open(),
                "places_width": this.window.get_places_width(),
                "places_hidden": this.places.borrow().hidden,
                "places_collapsed": this.places.borrow().collapsed,
            });
            let (db, settings) = (this.engine.db().clone(), settings.to_string());
            this.attempt(async move { db.set_setting(VIEW_SETTINGS, &settings).await }, |_, ()| {});
        });
    }

    pub(super) fn resize_icons(self: &Rc<Self>, size: f32) {
        self.window.set_icon_size(clamp(size.round(), &ICON_SIZES));
        self.save_view_settings_soon();
    }

    pub(super) fn resize_sidebar(self: &Rc<Self>, width: f32) {
        self.window.set_sidebar_width(clamp(width.round(), &SIDEBAR_WIDTHS));
        self.save_view_settings_soon();
    }

    pub(super) fn toggle_sidebar(self: &Rc<Self>) {
        self.commit_draft();
        let open = !self.window.get_sidebar_open();
        self.window.set_sidebar_open(open);
        self.window.invoke_focus_grid();
        self.save_view_settings_soon();
        self.inspect_soon();
        self.preview_soon();
    }

    // ─── Modes ──────────────────────────────────────────────────────────────

    pub(super) fn is_spreadsheet(&self) -> bool {
        self.window.get_mode() == ViewMode::Spreadsheet
    }

    fn shows_trees(&self) -> bool {
        matches!(self.window.get_mode(), ViewMode::List | ViewMode::Spreadsheet)
    }

    pub(super) fn mode_for_key(key: &str) -> Option<ViewMode> {
        let index = key.parse::<usize>().ok()?.checked_sub(1)?;
        MODES.get(index).map(|(mode, _)| *mode)
    }

    pub(super) fn set_mode(self: &Rc<Self>, mode: ViewMode) {
        self.commit_edit(0, 0);
        self.window.set_mode(mode);
        self.window.set_show_column_form(false);
        self.window.set_show_view_form(false);
        self.window.set_current_column(1);
        if !self.shows_trees() {
            self.collapse_all();
        }
        self.window.set_ancestors(ModelRc::default());
        self.window.set_peek(ModelRc::default());
        self.sync_mode();
        if mode == ViewMode::Gallery && self.window.get_current_row() < 0 {
            self.select_only(0);
        }
        if mode == ViewMode::Columns {
            let (request, folder) = (self.request.get(), self.state.borrow().folder.clone());
            let work = self.ancestors_work(&folder);
            self.spawn(work, move |this, ancestors| {
                if this.request.get() == request {
                    this.show_ancestors(ancestors);
                }
            });
            self.peek();
        }
        self.preview_soon();
        self.window.invoke_focus_grid();
        self.reveal_soon();
        self.save_view_settings_soon();
    }

    /// Have the rows contain what the current mode shows of them.
    pub(super) fn sync_mode(self: &Rc<Self>) {
        let mode = self.window.get_mode();
        self.model.show_thumbnails(matches!(mode, ViewMode::Icons | ViewMode::Gallery));
        self.sync_expanded();
        self.sync_columns();
        self.model.refresh();
    }

    /// Once the view has got its size and contents.
    fn reveal_soon(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(this) = weak.upgrade() {
                this.window.invoke_reveal_current();
            }
        });
    }

    pub(super) fn sort_by_menu(self: &Rc<Self>, index: i32) {
        if let Some(field) = usize::try_from(index).ok().and_then(|i| SORT_FIELDS.get(i)) {
            self.sort_by_field(*field);
        }
    }

    // ─── Folders expanded in place ──────────────────────────────────────────

    pub(super) fn toggle_expanded(self: &Rc<Self>, row: i32) {
        let Some(path) = usize::try_from(row).ok().and_then(|i| self.path_at(i)) else { return };
        let expanded = self.state.borrow().expanded.contains(&path);
        self.window.invoke_focus_grid();
        if expanded { self.collapse(&path) } else { self.expand(path) }
    }

    /// Show what is in a folder below it.
    fn expand(self: &Rc<Self>, path: String) {
        if self.state.borrow().searching {
            return;
        }
        self.engine.expand(&path);
        self.state.borrow_mut().expanded.insert(path);
        self.sync_expanded();
        self.stale.set(true);
        self.refresh();
    }

    fn collapse(self: &Rc<Self>, folder: &str) {
        let inside = format!("{folder}/");
        {
            let mut state = self.state.borrow_mut();
            let (gone, kept): (HashSet<_>, HashSet<_>) =
                state.expanded.drain().partition(|p| p == folder || p.starts_with(&inside));
            gone.iter().for_each(|p| self.engine.collapse(p));
            state.expanded = kept;
        }
        self.sync_expanded();
        let current = self.current().is_some_and(|r| r.path.starts_with(&inside));
        let rows = self.state.borrow().rows.borrow().clone();
        self.show_rows(rows);
        if current {
            let row = self.state.borrow().rows.borrow().iter().position(|r| r.path == folder);
            if let Some(row) = row {
                self.select_only(row);
            }
        }
    }

    pub(super) fn collapse_all(self: &Rc<Self>) {
        let expanded = std::mem::take(&mut self.state.borrow_mut().expanded);
        if expanded.is_empty() {
            return;
        }
        expanded.iter().for_each(|p| self.engine.collapse(p));
        self.sync_expanded();
        let rows = self.state.borrow().rows.borrow().clone();
        self.show_rows(rows);
    }

    pub(super) fn sync_expanded(&self) {
        let state = self.state.borrow();
        let root = (!state.searching && self.shows_trees()).then(|| state.folder.clone());
        self.model.set_tree(root, state.expanded.clone());
    }

    /// Left and Right, where they don't move between files or cells.
    pub(super) fn step_sideways(self: &Rc<Self>, right: bool) {
        match (self.window.get_mode(), self.current()) {
            (ViewMode::Columns, Some(row)) if right => {
                if row.is_folder() {
                    self.enter(row.path);
                }
            }
            (ViewMode::Columns, _) if !right => self.go_up(),
            (ViewMode::List, Some(row)) => {
                let expanded = self.state.borrow().expanded.contains(&row.path);
                if right && row.is_folder() && !expanded {
                    self.expand(row.path);
                } else if right && expanded {
                    self.move_by(1, 0, false);
                } else if !right && expanded {
                    self.collapse(&row.path);
                } else if !right {
                    let parent = crate::db::split_path(&row.path).0;
                    let state = self.state.borrow();
                    let parent = state.rows.borrow().iter().position(|r| r.path == parent);
                    drop(state);
                    if let Some(parent) = parent {
                        self.select_only(parent);
                    }
                }
            }
            _ => {}
        }
    }

    // ─── Column view ────────────────────────────────────────────────────────

    /// List the folders above `folder`, starting at the home folder if it is
    /// in there, in the order that the files are sorted in.
    pub(super) fn ancestors_work(
        &self,
        folder: &str,
    ) -> impl Future<Output = Ancestors> + Send + use<> {
        let home = dirs::home_dir().filter(|h| Path::new(folder).starts_with(h));
        let mut paths: Vec<String> = Path::new(folder)
            .ancestors()
            .skip(1)
            .take_while(|p| home.as_ref().is_none_or(|h| p.starts_with(h)))
            .filter_map(|p| Some(p.to_str()?.to_owned()))
            .collect();
        paths.reverse();
        let (engine, sort) = (self.engine.clone(), self.pane_sort());
        async move {
            let mut ancestors = Vec::with_capacity(paths.len());
            for path in paths {
                // One that can't be read still has its place.
                let mut rows = engine.contents(&path, &[]).await.unwrap_or_default();
                sort_rows(&mut rows, sort, &[]);
                ancestors.push((path, rows));
            }
            ancestors
        }
    }

    fn pane_sort(&self) -> Option<(Field, bool)> {
        match self.state.borrow().sort {
            Some((field, descending)) if SORT_FIELDS.contains(&field) => Some((field, descending)),
            _ => Some((Field::Name, false)),
        }
    }

    pub(super) fn show_ancestors(&self, ancestors: Ancestors) {
        let folder = self.state.borrow().folder.clone();
        let next: Vec<String> =
            ancestors.iter().skip(1).map(|(p, _)| p.clone()).chain([folder]).collect();
        let panes: Vec<PaneData> = ancestors
            .into_iter()
            .zip(next)
            .map(|((path, rows), next)| pane(&path, &rows, Some(&next)))
            .collect();

        // Keep the panes that stay, along with how far they are scrolled.
        let model = self.window.get_ancestors();
        match model.as_any().downcast_ref::<VecModel<PaneData>>() {
            Some(model) => {
                let same = |(i, pane): (usize, &PaneData)| {
                    model.row_data(i).is_some_and(|old| old.path == pane.path)
                };
                let kept = panes.iter().enumerate().take_while(|p| same((p.0, p.1))).count();
                while model.row_count() > kept {
                    model.remove(model.row_count() - 1);
                }
                for (i, pane) in panes.into_iter().enumerate() {
                    if i >= kept {
                        model.push(pane);
                    } else if model.row_data(i).is_none_or(|old| !same_pane(&old, &pane)) {
                        model.set_row_data(i, pane);
                    }
                }
            }
            None => self.window.set_ancestors(ModelRc::new(VecModel::from(panes))),
        }
    }

    /// Show what is in the selected folder next to it.
    pub(super) fn peek(self: &Rc<Self>) {
        if self.window.get_mode() != ViewMode::Columns {
            return;
        }
        let folder = self.single_selection().filter(FileRow::is_folder).map(|r| r.path);
        let Some(folder) = folder.filter(|_| !self.state.borrow().searching) else {
            self.window.set_peek(ModelRc::default());
            return;
        };
        let (engine, sort) = (self.engine.clone(), self.pane_sort());
        let path = folder.clone();
        let work = async move {
            let mut rows = engine.contents(&path, &[]).await.unwrap_or_default();
            sort_rows(&mut rows, sort, &[]);
            rows
        };
        self.spawn(work, move |this, rows| {
            let wanted = this.single_selection().is_some_and(|r| r.path == folder);
            if !wanted || this.window.get_mode() != ViewMode::Columns {
                return;
            }
            let new = pane(&folder, &rows, None);
            let shown = this.window.get_peek();
            match shown.row_data(0) {
                Some(old) if same_pane(&old, &new) => {}
                Some(old) if old.path == new.path => shown.set_row_data(0, new),
                _ => this.window.set_peek(ModelRc::new(VecModel::from(vec![new]))),
            }
        });
    }

    /// Open a folder with its first file selected.
    fn enter(self: &Rc<Self>, folder: String) {
        self.enter_first.set(true);
        self.navigate(folder, None);
    }

    /// Open the folder that a file in another pane is in.
    pub(super) fn choose(self: &Rc<Self>, path: &str) {
        let folder = crate::db::split_path(path).0.to_owned();
        self.navigate(folder, Some(path.to_owned()));
    }

    // ─── Moving around ──────────────────────────────────────────────────────

    /// Go a number of lines up or down where files are side by side.
    pub(super) fn move_lines(self: &Rc<Self>, lines: i32, extend: bool) {
        let per_line = self.window.get_files_per_line().max(1);
        let count = to_int(self.state.borrow().rows.borrow().len());
        let current = self.window.get_current_row();
        let target = current + lines * per_line;
        if current < 0 || (0..count).contains(&target) {
            self.move_by(lines * per_line, 0, extend);
        } else if lines > 0 && current / per_line < (count - 1) / per_line {
            // The last line is too short to have a file right below.
            self.move_by(i32::MAX, 0, extend);
        }
    }

    /// Select the next file whose name starts with what is being typed.
    pub(super) fn type_ahead(self: &Rc<Self>, text: &str) -> bool {
        let printable =
            text.chars().all(|c| !c.is_control() && !('\u{F700}'..='\u{F8FF}').contains(&c));
        if text.is_empty() || !printable {
            return false;
        }
        let typed = {
            let mut typed = self.typed.borrow_mut();
            typed.push_str(&text.to_lowercase());
            typed.clone()
        };
        let weak = Rc::downgrade(self);
        self.typing_timer.start(TimerMode::SingleShot, TYPING_PAUSE, move || {
            if let Some(this) = weak.upgrade() {
                this.typed.borrow_mut().clear();
            }
        });
        // The same letter again goes on to the next one.
        let first = typed.chars().next().unwrap_or_default();
        let repeated = typed.chars().count() > 1 && typed.chars().all(|c| c == first);
        let prefix = if repeated { first.to_string() } else { typed.clone() };
        let skip = usize::from(repeated || typed.chars().count() == 1);
        let found = {
            let state = self.state.borrow();
            let rows = state.rows.borrow();
            let start = usize::try_from(self.window.get_current_row()).map_or(0, |i| i + skip);
            (0..rows.len())
                .map(|i| (start + i) % rows.len())
                .find(|&i| rows[i].filename.to_lowercase().starts_with(&prefix))
        };
        if let Some(row) = found {
            self.select_only(row);
        }
        true
    }

    pub(super) fn is_typing(&self) -> bool {
        !self.typed.borrow().is_empty()
    }
}

fn pane(path: &str, rows: &[FileRow], next: Option<&str>) -> PaneData {
    let current = next.and_then(|next| rows.iter().position(|r| r.path == next));
    let rows: Vec<PaneRow> = rows
        .iter()
        .map(|r| PaneRow {
            name: r.filename.as_str().into(),
            kind: r.kind.as_str().into(),
            path: r.path.as_str().into(),
        })
        .collect();
    PaneData {
        path: SharedString::from(path),
        rows: ModelRc::new(VecModel::from(rows)),
        current: current.map_or(-1, to_int),
    }
}

fn same_pane(a: &PaneData, b: &PaneData) -> bool {
    a.path == b.path && a.current == b.current && a.rows.iter().eq(b.rows.iter())
}
