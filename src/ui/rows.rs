//! The grid's row model. Rows are formatted when Slint asks for them, which
//! it only does for those in view, so large folders cost next to nothing.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use slint::{Model, ModelNotify, ModelTracker, SharedString};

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
    notify: ModelNotify,
}

impl RowModel {
    pub fn new(rows: Rc<RefCell<Vec<FileRow>>>) -> Self {
        Self {
            rows,
            fields: RefCell::default(),
            types: RefCell::default(),
            selection: RefCell::default(),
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

    /// The rows were replaced and used to be `old`.
    pub fn update_from(&self, old: &[FileRow]) {
        let changed: Option<Vec<usize>> = {
            let rows = self.rows.borrow();
            let same_files = rows.len() == old.len()
                && rows.iter().zip(old).all(|(new, old)| new.path == old.path);
            same_files.then(|| (0..rows.len()).filter(|&i| rows[i] != old[i]).collect())
        };
        // Updating rows in place keeps the scroll position and avoids flicker.
        match changed {
            Some(changed) => changed.into_iter().for_each(|i| self.notify.row_changed(i)),
            None => self.notify.reset(),
        }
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
        let cells: Vec<_> = self.fields.borrow().iter().map(|&f| self.cell(row, f)).collect();
        Some(RowData {
            name: row.filename.as_str().into(),
            kind: row.kind.as_str().into(),
            cells: strings(cells.iter().map(SharedString::as_str)),
            selected: self.selection.borrow().contains(&row.path),
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn format_size(bytes: i64) -> String {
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

fn format_time(ms: i64) -> String {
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
