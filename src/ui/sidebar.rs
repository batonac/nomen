//! The parts of the [`Controller`] behind the sidebar and the preview.

use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use anyhow::Result;
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, TimerMode, VecModel};

use super::generated::{ChipData, DetailData, FieldData, Info, ViewMode};
use super::inspector::{Inspector, Shown, Target};
use super::rows::{format_size, format_time};
use super::thumbnails::to_image;
use super::{Controller, to_int};
use crate::model::*;
use crate::preview::Size;

pub const SIDEBAR_FIELDS: &str = "sidebar_fields";
/// Long enough to skip the files that are passed by holding an arrow key.
const DELAY: Duration = Duration::from_millis(40);
const SIDEBAR_PICTURE: u32 = 640;
const LARGE_PICTURE: u32 = 1600;

/// The line of the name, which is not one of the fields.
const NAME: i32 = -1;

/// Something typed into the sidebar that isn't saved yet.
pub struct Draft {
    line: i32,
    text: String,
}

impl Controller {
    fn info(&self) -> Info<'_> {
        self.window.global::<Info>()
    }

    // ─── What is selected ───────────────────────────────────────────────────

    /// The files the sidebar is about: the selected ones or else the folder.
    fn inspected(&self) -> Vec<(String, FileKind)> {
        let state = self.state.borrow();
        let rows = state.rows.borrow();
        let selected = rows.iter().filter(|r| state.selection.contains(&r.path));
        let selected: Vec<_> = selected.map(|r| (r.path.clone(), r.kind)).collect();
        if selected.is_empty() && !state.searching && !state.folder.is_empty() {
            return vec![(state.folder.clone(), FileKind::Folder)];
        }
        selected
    }

    pub(super) fn single_selection(&self) -> Option<FileRow> {
        let state = self.state.borrow();
        if state.selection.len() != 1 {
            return None;
        }
        let rows = state.rows.borrow();
        rows.iter().find(|r| state.selection.contains(&r.path)).cloned()
    }

    /// Bring everything that depends on the selection up to date.
    pub(super) fn selection_changed(self: &Rc<Self>) {
        let paths: Vec<String> = self.inspected().into_iter().map(|(path, _)| path).collect();
        if !self.inspector.borrow().is_for(&paths) {
            // Typed while the previous files were selected and meant for them.
            self.commit_draft();
            self.inspect_soon();
            self.peek();
        }
        self.preview_soon();
    }

    // ─── Fields ─────────────────────────────────────────────────────────────

    pub(super) fn inspect_soon(self: &Rc<Self>) {
        if !self.window.get_sidebar_open() || self.inspect_timer.running() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.inspect_timer.start(TimerMode::SingleShot, DELAY, move || {
            if let Some(this) = weak.upgrade() {
                this.inspect();
            }
        });
    }

    fn inspect(self: &Rc<Self>) {
        if self.inspecting.get() {
            self.inspect_again.set(true);
            return;
        }
        self.inspecting.set(true);
        self.inspect_again.set(false);
        let files = self.inspected();
        let paths: Vec<String> = files.iter().map(|(path, _)| path.clone()).collect();
        let (engine, edits) = (self.engine.clone(), self.edits.get());
        let wanted = paths.clone();
        let work = async move { engine.tags(&wanted).await };
        self.spawn(work, move |this, tags: Result<_>| {
            this.inspecting.set(false);
            let current: Vec<String> = this.inspected().into_iter().map(|(path, _)| path).collect();
            if current != paths || this.is_outdated(edits) || this.inspect_again.get() {
                // Overtaken by another selection or edit.
                this.inspect_soon();
                return;
            }
            match tags {
                Ok(tags) => {
                    let targets = files.into_iter().zip(tags).map(|((path, kind), tags)| Target {
                        path,
                        kind,
                        tags,
                    });
                    this.show_info(targets.collect());
                }
                Err(e) => this.fail(format!("{e:#}")),
            }
        });
    }

    fn show_info(self: &Rc<Self>, targets: Vec<Target>) {
        let paths: Vec<String> = targets.iter().map(|t| t.path.clone()).collect();
        let same_files = self.inspector.borrow().is_for(&paths);
        if !same_files {
            self.commit_draft();
        } else if self.draft.borrow().is_some() {
            // Not under the user's hands; saving the draft leads back here.
            return;
        }
        let extra: Vec<ColumnSpec> = {
            let state = self.state.borrow();
            let columns = state.columns.iter().map(|c| c.spec.clone());
            self.own_fields.borrow().iter().cloned().chain(columns).collect()
        };
        self.inspector.replace(Inspector::new(targets, &extra));
        self.sync_info();
        self.sync_fields();
        if !same_files {
            self.info().set_epoch(self.info().get_epoch() + 1);
        }
    }

    /// The part above the fields.
    fn sync_info(&self) {
        let inspector = self.inspector.borrow();
        let info = self.info();
        info.set_count(to_int(inspector.targets.len()));
        let details = inspector.details();
        let state = self.state.borrow();
        let rows = state.rows.borrow();
        if let [target] = &inspector.targets[..] {
            let row = rows.iter().find(|r| r.path == target.path);
            let name = crate::db::split_path(&target.path).1;
            info.set_name(if name.is_empty() { "/" } else { name }.into());
            info.set_kind(target.kind.as_str().into());
            info.set_can_rename(row.is_some());
            let tag = |key: &str| target.tags.iter().find(|t| t.key == key).map(|t| &*t.value);
            let size = tag("ImageWidth").zip(tag("ImageHeight"));
            let size = size.map(|(width, height)| format!("{width} × {height}"));
            let mut about = vec![capitalise(target.kind.as_str())];
            about.extend(row.and_then(|r| r.size_bytes).map(format_size));
            about.extend(size);
            about.extend(tag("Duration").map(str::to_owned));
            let mut summary = about.join(" · ");
            if let Some(row) = row.filter(|r| r.mtime != 0) {
                summary += &format!("\nModified {}", format_time(row.mtime));
            }
            info.set_summary(summary.into());
        } else {
            let selected = rows.iter().filter(|r| state.selection.contains(&r.path));
            let size: i64 = selected.filter_map(|r| r.size_bytes).sum();
            info.set_name(format!("Editing {} files", inspector.targets.len()).into());
            info.set_can_rename(false);
            info.set_summary(
                format!("{} · changes apply to all of them", format_size(size)).into(),
            );
        }
        let details: Vec<DetailData> = details
            .into_iter()
            .map(|(name, value)| DetailData {
                editable: inspector.column_for_detail(&name).is_some(),
                name: name.into(),
                value: shorten(&value).into(),
            })
            .collect();
        update(&info.get_details(), details, |_, _| true, |model| info.set_details(model));
    }

    pub(super) fn sync_fields(&self) {
        let inspector = self.inspector.borrow();
        let own = self.own_fields.borrow();
        let fields: Vec<FieldData> = (0..inspector.lines.len())
            .map(|i| {
                let line = &inspector.lines[i];
                let (value, mixed) = match inspector.shown(i) {
                    Shown::Same(value) => (value, false),
                    Shown::Mixed => (String::new(), true),
                };
                let is_tags = line.data_type == DataType::Tags;
                let chips = if is_tags { inspector.chips(i) } else { Vec::new() };
                let chip = |c: super::inspector::Chip| ChipData {
                    text: c.text.into(),
                    partial: c.partial,
                };
                FieldData {
                    label: line.label.as_str().into(),
                    kind: line.data_type.as_str().into(),
                    value: value.into(),
                    mixed,
                    outside: line.outside,
                    chips: ModelRc::new(VecModel::from_iter(chips.into_iter().map(chip))),
                    removable: own.iter().any(|f| line.is_about(f)),
                }
            })
            .collect();
        drop(own);
        drop(inspector);
        let info = self.info();
        // Fields that stay the same ones keep the focus.
        let same = |a: &FieldData, b: &FieldData| a.label == b.label && a.kind == b.kind;
        let model = info.get_fields();
        let fits = model.row_count() == fields.len()
            && model.iter().zip(&fields).all(|(a, b)| same(&a, b));
        update(&model, fields, same, |model| info.set_fields(model));
        if !fits && !self.window.get_editing() && self.stepping.take() {
            self.window.invoke_focus_grid();
        }
        self.stepping.set(false);
    }

    pub(super) fn draft(&self, line: i32, text: &str) {
        self.draft.replace(Some(Draft { line, text: text.to_owned() }));
    }

    pub(super) fn cancel_draft(self: &Rc<Self>) {
        self.draft.replace(None);
        self.info().set_epoch(self.info().get_epoch() + 1);
        self.inspect_soon();
    }

    /// Save what was typed, if anything, for the files it was typed for.
    /// Returns whether it was acceptable.
    pub(super) fn commit_draft(self: &Rc<Self>) -> bool {
        let Some(draft) = self.draft.take() else { return true };
        let Ok(line) = usize::try_from(draft.line) else {
            return self.rename_inspected(&draft.text);
        };
        match self.edits_for(line, &draft.text) {
            Ok(edits) => {
                self.save_edits(edits);
                true
            }
            Err(e) => {
                self.fail(e);
                false
            }
        }
    }

    /// The last chance to save, when the window has closed.
    pub(super) fn finish(&self) {
        let Some(draft) = self.draft.take().filter(|d| d.line != NAME) else { return };
        let Ok(line) = usize::try_from(draft.line) else { return };
        if let Ok(edits) = self.edits_for(line, &draft.text) {
            let saved = self.engine.edit_each(edits);
            let _ = tokio::runtime::Handle::current().block_on(saved);
        }
    }

    fn edits_for(&self, line: usize, input: &str) -> Result<Vec<Edit>, String> {
        let mut inspector = self.inspector.borrow_mut();
        match inspector.lines.get(line).map(|l| l.data_type) {
            Some(DataType::Tags) => Ok(inspector.add_tags(line, input)),
            // Something typed and deleted again, not a wish to clear them all.
            Some(_) if input.trim().is_empty() && inspector.shown(line) == Shown::Mixed => {
                Ok(Vec::new())
            }
            Some(_) => inspector.set(line, input),
            None => Ok(Vec::new()),
        }
    }

    fn save_edits(self: &Rc<Self>, edits: Vec<Edit>) {
        self.sync_fields();
        if edits.is_empty() {
            return;
        }
        let engine = self.engine.clone();
        self.change(async move { engine.edit_each(edits).await }, |_, ()| {});
    }

    pub(super) fn set_field(self: &Rc<Self>, line: i32, value: &str) {
        self.commit_draft();
        let Ok(line) = usize::try_from(line) else { return };
        match self.edits_for(line, value) {
            Ok(edits) => self.save_edits(edits),
            Err(e) => self.fail(e),
        }
    }

    pub(super) fn remove_chip(self: &Rc<Self>, line: i32, tag: &str) {
        self.commit_draft();
        let Ok(line) = usize::try_from(line) else { return };
        let edits = self.inspector.borrow_mut().remove_tag(line, tag);
        self.save_edits(edits);
    }

    fn rename_inspected(self: &Rc<Self>, name: &str) -> bool {
        let path = match &self.inspector.borrow().targets[..] {
            [target] => target.path.clone(),
            _ => return true,
        };
        let name = name.trim();
        if name.is_empty() {
            self.fail("A file needs a name".to_owned());
            return false;
        }
        if name != crate::db::split_path(&path).1 {
            self.rename(path, name.to_owned());
        }
        true
    }

    /// Save, and go to the next file while staying in the same field.
    pub(super) fn step(self: &Rc<Self>, by: i32) {
        self.stepping.set(true);
        self.move_by(by, 0, false);
    }

    // ─── Which fields there are ─────────────────────────────────────────────

    pub(super) fn restore_own_fields(&self, json: &str) {
        let tags: Vec<String> = serde_json::from_str(json).unwrap_or_default();
        let fields = tags.iter().filter_map(|t| own_field(t).ok()).collect();
        self.own_fields.replace(fields);
    }

    pub(super) fn add_field(self: &Rc<Self>, tag: &str) -> bool {
        self.commit_draft();
        let field = match own_field(tag) {
            Ok(field) => field,
            Err(e) => {
                self.fail(e);
                return false;
            }
        };
        let shown = self.inspector.borrow().lines.iter().any(|l| l.is_about(&field));
        if !shown {
            self.own_fields.borrow_mut().push(field);
            self.own_fields_changed();
        }
        true
    }

    pub(super) fn remove_field(self: &Rc<Self>, line: i32) {
        self.commit_draft();
        let Ok(line) = usize::try_from(line) else { return };
        if let Some(line) = self.inspector.borrow().lines.get(line) {
            self.own_fields.borrow_mut().retain(|f| !line.is_about(f));
        }
        self.own_fields_changed();
    }

    fn own_fields_changed(self: &Rc<Self>) {
        let tag = |f: &ColumnSpec| format!("{}:{}", f.namespace, f.key);
        let tags: Vec<String> = self.own_fields.borrow().iter().map(tag).collect();
        let (db, json) = (self.engine.db().clone(), serde_json::json!(tags).to_string());
        self.attempt(async move { db.set_setting(SIDEBAR_FIELDS, &json).await }, |_, ()| {});
        let targets = self.inspector.borrow().targets.clone();
        self.show_info(targets);
    }

    // ─── Preview ────────────────────────────────────────────────────────────

    pub(super) fn preview_soon(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.preview_timer.start(TimerMode::SingleShot, DELAY, move || {
            if let Some(this) = weak.upgrade() {
                this.preview();
            }
        });
    }

    fn preview(self: &Rc<Self>) {
        let window = &self.window;
        let large = window.get_mode() == ViewMode::Gallery || window.get_quick_look();
        let file = if large { self.current() } else { self.single_selection() };
        let Some(file) = file.filter(|_| large || window.get_sidebar_open()) else {
            self.previewed.take();
            window.set_preview_image(Image::default());
            window.set_preview_text(SharedString::new());
            window.set_preview_kind(FileKind::Folder.as_str().into());
            return;
        };
        let side = if large { LARGE_PICTURE } else { SIDEBAR_PICTURE };
        let wanted = (file.path.clone(), file.mtime, side);
        let same_file = match &*self.previewed.borrow() {
            Some(shown) if *shown == wanted => return,
            Some((path, ..)) => *path == file.path,
            None => false,
        };
        self.previewed.replace(Some(wanted.clone()));
        if !same_file {
            // The thumbnail will do until the real thing is there.
            let thumbnail = self.thumbnails.get(&file.path, file.kind, file.mtime);
            window.set_preview_image(thumbnail.unwrap_or_default());
            window.set_preview_text(SharedString::new());
            window.set_preview_kind(file.kind.as_str().into());
            window.set_preview_name(file.filename.as_str().into());
        }
        let engine = self.engine.clone();
        let work = async move {
            let may_be_text = matches!(file.kind, FileKind::Document | FileKind::Other);
            if may_be_text && let Some(text) = engine.text(&file.path).await {
                return (None, Some(text));
            }
            (engine.picture(&file.path, file.kind, Size::Fit(side)).await, None)
        };
        self.spawn(work, move |this, (picture, text)| {
            if this.previewed.borrow().as_ref() != Some(&wanted) {
                return;
            }
            this.window.set_preview_text(text.unwrap_or_default().into());
            if let Some(picture) = picture {
                this.window.set_preview_image(to_image(&picture));
            }
        });
    }

    pub(super) fn toggle_quick_look(self: &Rc<Self>) {
        let open = !self.window.get_quick_look() && self.current().is_some();
        self.window.set_quick_look(open);
        self.window.invoke_focus_grid();
        self.preview_soon();
    }
}

fn own_field(tag: &str) -> Result<ColumnSpec, String> {
    let label = tag.trim().rsplit(':').next().unwrap_or_default();
    let field = ColumnSpec::from_tag(label, tag, DataType::Text)?;
    let probe =
        Tag { namespace: field.namespace.clone(), key: field.key.clone(), value: String::new() };
    // Any file can have most of them, but some are only for notes.
    let editable = |name| crate::fields::column_for_tag(&probe, Path::new(name)).is_some();
    match editable("a.jpg") || editable("a.md") {
        true => Ok(field),
        false => Err(format!("{} describes the contents and can't be edited", tag.trim())),
    }
}

/// Change a list in place as far as `same` allows, or else replace it.
fn update<T: Clone + PartialEq + 'static>(
    model: &ModelRc<T>,
    new: Vec<T>,
    same: impl Fn(&T, &T) -> bool,
    replace: impl FnOnce(ModelRc<T>),
) {
    let fits = model.row_count() == new.len() && model.iter().zip(&new).all(|(a, b)| same(&a, b));
    if !fits {
        replace(ModelRc::new(VecModel::from(new)));
        return;
    }
    for (i, item) in new.into_iter().enumerate() {
        if model.row_data(i).as_ref() != Some(&item) {
            model.set_row_data(i, item);
        }
    }
}

fn capitalise(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or(String::new(), |c| c.to_uppercase().collect::<String>() + chars.as_str())
}

/// Some formats contain whole colour profiles or edit histories.
fn shorten(value: &str) -> String {
    const MAX: usize = 400;
    if value.chars().count() <= MAX {
        return value.to_owned();
    }
    value.chars().take(MAX).chain(['…']).collect()
}
