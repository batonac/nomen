//! The model of the files shown. Rows are formatted when Slint asks for them, which
//! it only does for those in view, so large folders cost next to nothing.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use slint::{Model, ModelNotify, ModelTracker, SharedString};

use super::thumbnails::Thumbnails;
use super::{RowData, strings};
use crate::model::*;

/// What a column shows. `Custom` holds an index into the metadata columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Name,
    Folder,
    Kind,
    Size,
    Modified,
    Custom(usize),
}

impl Field {
    pub fn title(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Folder => "Folder",
            Self::Kind => "Kind",
            Self::Size => "Size",
            Self::Modified => "Modified",
            Self::Custom(_) => "",
        }
    }

    pub fn default_width(self) -> f32 {
        match self {
            Self::Name | Self::Folder => 280.0,
            Self::Kind | Self::Size => 90.0,
            Self::Modified | Self::Custom(_) => 160.0,
        }
    }
}

pub struct RowModel {
    rows: Rc<RefCell<Vec<FileRow>>>,
    fields: RefCell<Vec<Field>>,
    types: RefCell<Vec<DataType>>,
    selection: RefCell<HashSet<String>>,
    /// The open folder if others can be expanded inside it, and which are.
    root: RefCell<Option<String>>,
    expanded: RefCell<HashSet<String>>,
    thumbnails: RefCell<Option<Rc<Thumbnails>>>,
    show_thumbnails: Cell<bool>,
    notify: ModelNotify,
}

impl RowModel {
    pub fn new(rows: Rc<RefCell<Vec<FileRow>>>) -> Self {
        Self {
            rows,
            fields: RefCell::default(),
            types: RefCell::default(),
            selection: RefCell::default(),
            root: RefCell::default(),
            expanded: RefCell::default(),
            thumbnails: RefCell::default(),
            show_thumbnails: Cell::default(),
            notify: ModelNotify::default(),
        }
    }

    /// Say what to put in `RowData::cells`. Takes effect with the next update.
    pub fn set_layout(&self, fields: Vec<Field>, types: Vec<DataType>) {
        self.fields.replace(fields);
        self.types.replace(types);
    }

    pub fn select(&self, selection: &HashSet<String>) {
        if *self.selection.borrow() == *selection {
            return;
        }
        let old = self.selection.replace(selection.clone());
        let changed: Vec<usize> = {
            let rows = self.rows.borrow();
            let changed = |r: &FileRow| old.contains(&r.path) != selection.contains(&r.path);
            rows.iter().enumerate().filter(|(_, r)| changed(r)).map(|(i, _)| i).collect()
        };
        for row in changed {
            self.notify.row_changed(row);
        }
    }

    pub fn set_tree(&self, root: Option<String>, expanded: HashSet<String>) {
        let before = self.expanded.replace(expanded);
        self.root.replace(root);
        let changed: Vec<usize> = {
            let expanded = self.expanded.borrow();
            let changed = |r: &FileRow| before.contains(&r.path) != expanded.contains(&r.path);
            let rows = self.rows.borrow();
            rows.iter().enumerate().filter(|(_, r)| changed(r)).map(|(i, _)| i).collect()
        };
        changed.into_iter().for_each(|i| self.notify.row_changed(i));
    }

    pub fn set_thumbnails(&self, thumbnails: Rc<Thumbnails>) {
        self.thumbnails.replace(Some(thumbnails));
    }

    /// Takes effect with the next update.
    pub fn show_thumbnails(&self, show: bool) {
        self.show_thumbnails.set(show);
    }

    /// Something about a single file changed that isn't in its row.
    pub fn touch(&self, path: &str) {
        let row = self.rows.borrow().iter().position(|r| r.path == path);
        if let Some(row) = row {
            self.notify.row_changed(row);
        }
    }

    /// The rows were replaced and used to be `old`. Only says what really
    /// changed, which keeps the scroll position and avoids flicker.
    pub fn update_from(&self, old: &[FileRow]) {
        let (start, removed, added, changed) = {
            let new = self.rows.borrow();
            let same = |(a, b): &(&FileRow, &FileRow)| a.path == b.path;
            let start = new.iter().zip(old).take_while(same).count();
            let end =
                new[start..].iter().rev().zip(old[start..].iter().rev()).take_while(same).count();
            let (removed, added) = (old.len() - start - end, new.len() - start - end);
            let before = (0..start).filter(|&i| new[i] != old[i]);
            let after = (1..=end)
                .filter(|i| new[new.len() - i] != old[old.len() - i])
                .map(|i| new.len() - i);
            (start, removed, added, before.chain(after).collect::<Vec<_>>())
        };
        if removed > 0 {
            self.notify.row_removed(start, removed);
        }
        if added > 0 {
            self.notify.row_added(start, added);
        }
        changed.into_iter().for_each(|i| self.notify.row_changed(i));
    }

    /// Anything about the rows but their number and order may have changed.
    pub fn refresh(&self) {
        let count = self.rows.borrow().len();
        for row in 0..count {
            self.notify.row_changed(row);
        }
    }

    fn cell(&self, row: &FileRow, field: Field) -> SharedString {
        match field {
            Field::Name => row.filename.as_str().into(),
            Field::Folder => crate::db::split_path(&row.path).0.into(),
            Field::Kind => row.kind.as_str().into(),
            Field::Size => row.size_bytes.map_or("—".into(), |n| format_size(n).into()),
            Field::Modified => format_time(row.mtime).into(),
            Field::Custom(i) => match (row.values.get(i), self.types.borrow().get(i)) {
                // Line breaks would push the text out of the cell.
                (Some(Some(value)), Some(kind)) => {
                    kind.display(value).replace(['\n', '\r'], " ").into()
                }
                _ => SharedString::new(),
            },
        }
    }
}

impl Model for RowModel {
    type Data = RowData;

    fn row_count(&self) -> usize {
        self.rows.borrow().len()
    }

    fn row_data(&self, index: usize) -> Option<RowData> {
        let rows = self.rows.borrow();
        let row = rows.get(index)?;
        let root = self.root.borrow();
        let inside = root.as_deref().and_then(|root| row.path.strip_prefix(root));
        let depth = inside.map_or(0, |p| p.trim_start_matches('/').matches('/').count());
        let thumbnails = self.thumbnails.borrow();
        let thumbnails = thumbnails.as_ref().filter(|_| self.show_thumbnails.get());
        let cells: Vec<_> = self.fields.borrow().iter().map(|&f| self.cell(row, f)).collect();
        Some(RowData {
            name: row.filename.as_str().into(),
            kind: row.kind.as_str().into(),
            cells: strings(cells.iter().map(SharedString::as_str)),
            selected: self.selection.borrow().contains(&row.path),
            thumbnail: thumbnails
                .and_then(|t| t.get(&row.path, row.kind, row.mtime))
                .unwrap_or_default(),
            depth: super::to_int(depth),
            expandable: root.is_some() && row.is_folder(),
            expanded: self.expanded.borrow().contains(&row.path),
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

pub fn format_size(bytes: i64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// A dash if it isn't known.
pub fn format_time(ms: i64) -> String {
    if ms == 0 {
        return "—".to_owned();
    }
    let Ok(time) = jiff::Timestamp::from_millisecond(ms) else { return String::new() };
    time.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime("%b %-d, %Y %H:%M").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_readable() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_size(3 << 50), "3072.0 TB");
    }
}
