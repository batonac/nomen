//! What the sidebar shows of the selected files, and what editing it means.
//! Nothing in here touches the window or the disk.

use std::collections::HashMap;
use std::path::Path;

use crate::fields::{column_for, column_for_tag, fields_for};
use crate::model::*;

/// A selected file.
#[derive(Clone, Debug)]
pub struct Target {
    pub path: String,
    pub kind: FileKind,
    pub tags: Vec<Tag>,
    pub has_sidecar: bool,
}

impl Target {
    fn get(&self, column: &ColumnSpec) -> Option<&str> {
        let tag = self.tags.iter().find(|t| t.namespace == column.namespace && t.key == column.key);
        tag.map(|t| t.value.as_str())
    }

    fn set(&mut self, column: &ColumnSpec, value: Option<String>) {
        self.tags.retain(|t| t.namespace != column.namespace || t.key != column.key);
        if let Some(value) = value {
            let (namespace, key) = (column.namespace.clone(), column.key.clone());
            self.tags.push(Tag { namespace, key, value });
        }
    }
}

/// An editable line of the sidebar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldLine {
    pub label: String,
    pub data_type: DataType,
    /// Where the value is kept, for each of the targets.
    columns: Vec<ColumnSpec>,
}

impl FieldLine {
    /// Whether this is where the tag of `column` is shown.
    pub fn is_about(&self, column: &ColumnSpec) -> bool {
        self.columns.iter().any(|c| c.namespace == column.namespace && c.key == column.key)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shown {
    Same(String),
    /// The files differ.
    Mixed,
}

/// A tag, and whether only some of the files have it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chip {
    pub text: String,
    pub partial: bool,
}

#[derive(Default)]
pub struct Inspector {
    pub targets: Vec<Target>,
    pub lines: Vec<FieldLine>,
}

impl Inspector {
    /// `extra` are fields to offer beyond the usual ones: the folder's
    /// columns and those the user has added by hand.
    pub fn new(targets: Vec<Target>, extra: &[ColumnSpec]) -> Self {
        let Some(first) = targets.first() else { return Self::default() };
        let same_kind = targets.iter().all(|t| t.kind == first.kind);
        let mut lines: Vec<FieldLine> = fields_for(first.kind)
            .iter()
            .filter(|f| targets.iter().all(|t| fields_for(t.kind).contains(f)))
            .map(|&field| FieldLine {
                label: field.label(if same_kind { first.kind } else { FileKind::Other }).to_owned(),
                data_type: field.data_type(),
                columns: targets
                    .iter()
                    .map(|t| column_for(field, Path::new(&t.path), t.kind, t.has_sidecar))
                    .collect(),
            })
            .collect();
        for column in extra {
            // Computed tags, like a PDF's page count, are among the details.
            let tag = Tag {
                namespace: column.namespace.clone(),
                key: column.key.clone(),
                value: String::new(),
            };
            let editable = column_for_tag(&tag, Path::new(""), false).is_some();
            let shown = lines.iter().any(|l| l.is_about(column));
            // Folders have room for nothing but attributes of their own.
            let folders = targets.iter().any(|t| t.kind == FileKind::Folder);
            if editable && !shown && (!folders || column.namespace == USER_NAMESPACE) {
                let place = |t: &Target| {
                    let here = column_for_tag(&tag, Path::new(&t.path), t.has_sidecar);
                    let dest = here.map_or(column.write_dest, |c| c.write_dest);
                    // Whoever chose a sidecar meant it.
                    let dest = if column.write_dest == WriteDest::Embedded {
                        dest
                    } else {
                        column.write_dest
                    };
                    ColumnSpec { write_dest: dest, ..column.clone() }
                };
                lines.push(FieldLine {
                    label: column.label.clone(),
                    data_type: column.data_type,
                    columns: targets.iter().map(place).collect(),
                });
            }
        }
        Self { targets, lines }
    }

    pub fn is_for(&self, paths: &[String]) -> bool {
        self.targets.iter().map(|t| &t.path).eq(paths)
    }

    pub fn shown(&self, line: usize) -> Shown {
        let line = &self.lines[line];
        let mut values =
            self.targets.iter().zip(&line.columns).map(|(t, c)| t.get(c).unwrap_or_default());
        let first = values.next().unwrap_or_default();
        if values.all(|v| v == first) { Shown::Same(first.to_owned()) } else { Shown::Mixed }
    }

    /// The tags in a line of that type, those that all files have first.
    pub fn chips(&self, line: usize) -> Vec<Chip> {
        let line = &self.lines[line];
        let mut counts: HashMap<&str, usize> = HashMap::new();
        let mut order = Vec::new();
        for (target, column) in self.targets.iter().zip(&line.columns) {
            for tag in split_tags(target.get(column).unwrap_or_default()) {
                let count = counts.entry(tag).or_default();
                if *count == 0 {
                    order.push(tag);
                }
                *count += 1;
            }
        }
        order.sort_by_key(|t| counts[t] < self.targets.len());
        let chip = |t: &str| Chip { text: t.to_owned(), partial: counts[t] < self.targets.len() };
        order.into_iter().map(chip).collect()
    }

    /// Set a line to `input` for all files, returning the edits that takes.
    pub fn set(&mut self, line: usize, input: &str) -> Result<Vec<Edit>, String> {
        let value = self.lines[line].data_type.normalise(input)?;
        Ok(self.change(line, |_| value.clone()))
    }

    /// Add to what each file has, rather than making them all the same.
    pub fn add_tags(&mut self, line: usize, input: &str) -> Vec<Edit> {
        let new = split_tags(input);
        self.change(line, |old| {
            let mut tags = split_tags(old);
            for tag in &new {
                if !tags.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
                    tags.push(tag);
                }
            }
            (!tags.is_empty()).then(|| tags.join(", "))
        })
    }

    pub fn remove_tag(&mut self, line: usize, tag: &str) -> Vec<Edit> {
        self.change(line, |old| {
            let tags: Vec<&str> = split_tags(old).into_iter().filter(|t| *t != tag).collect();
            (!tags.is_empty()).then(|| tags.join(", "))
        })
    }

    fn change(&mut self, line: usize, new: impl Fn(&str) -> Option<String>) -> Vec<Edit> {
        let mut edits = Vec::new();
        for (target, column) in self.targets.iter_mut().zip(&self.lines[line].columns) {
            let old = target.get(column).unwrap_or_default();
            let value = new(old);
            if value.as_deref().unwrap_or_default() == old {
                continue;
            }
            edits.push(Edit {
                path: target.path.clone(),
                column: column.clone(),
                input: value.clone().unwrap_or_default(),
            });
            target.set(column, value);
        }
        edits
    }

    /// Everything known about the file, if it is only one.
    pub fn details(&self) -> Vec<(String, String)> {
        let [target] = &self.targets[..] else { return Vec::new() };
        let detail = |t: &Tag| (format!("{}:{}", t.namespace, t.key), t.value.clone());
        let mut details: Vec<_> = target.tags.iter().map(detail).collect();
        details.sort();
        details
    }

    /// How to edit one of the [`Self::details`].
    pub fn column_for_detail(&self, name: &str) -> Option<ColumnSpec> {
        let target = self.targets.first()?;
        let tag = target
            .tags
            .iter()
            .find(|t| name.split_once(':').is_some_and(|(n, k)| t.namespace == n && t.key == k))?;
        column_for_tag(tag, Path::new(&target.path), target.has_sidecar)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(path: &str, kind: FileKind, tags: &[(&str, &str, &str)]) -> Target {
        let tag = |&(n, k, v): &(&str, &str, &str)| Tag {
            namespace: n.into(),
            key: k.into(),
            value: v.into(),
        };
        let tags = tags.iter().map(tag).collect();
        Target { path: path.into(), kind, tags, has_sidecar: false }
    }

    fn line(inspector: &Inspector, label: &str) -> usize {
        inspector.lines.iter().position(|l| l.label == label).expect(label)
    }

    #[test]
    fn files_of_different_kinds_share_fields_kept_in_different_tags() {
        let photo = target("/a.jpg", FileKind::Image, &[("XMP", "Title", "Same")]);
        let song = target("/b.mp3", FileKind::Audio, &[("ID3", "Title", "Same")]);
        let mut both = Inspector::new(vec![photo, song], &[]);
        let title = line(&both, "Title");
        assert_eq!(both.shown(title), Shown::Same("Same".into()));
        assert!(!both.lines.iter().any(|l| l.label == "Album"), "photos have no album");

        let edits = both.set(title, " New ").unwrap();
        let written: Vec<_> =
            edits.iter().map(|e| (e.column.namespace.as_str(), e.input.as_str())).collect();
        assert_eq!(written, [("XMP", "New"), ("ID3", "New")]);
        assert_eq!(both.shown(title), Shown::Same("New".into()), "shown before it is saved");
        assert!(both.set(title, "New").unwrap().is_empty(), "nothing changed");
    }

    #[test]
    fn tags_are_added_to_and_removed_from_what_each_file_has() {
        let a = target("/a.jpg", FileKind::Image, &[("XMP", "Subject", "sea, sun")]);
        let b = target("/b.jpg", FileKind::Image, &[("XMP", "Subject", "sun")]);
        let mut both = Inspector::new(vec![a, b], &[]);
        let tags = line(&both, "Tags");
        let chip = |text: &str, partial| Chip { text: text.into(), partial };
        assert_eq!(both.shown(tags), Shown::Mixed);
        assert_eq!(both.chips(tags), [chip("sun", false), chip("sea", true)]);

        let inputs = |edits: Vec<Edit>| edits.into_iter().map(|e| e.input).collect::<Vec<_>>();
        assert_eq!(inputs(both.add_tags(tags, "Sea; sky")), ["sea, sun, sky", "sun, Sea, sky"]);
        assert_eq!(inputs(both.remove_tag(tags, "sea")), ["sun, sky"]);
        assert_eq!(inputs(both.add_tags(tags, "sky")), [""; 0]);
    }

    #[test]
    fn extra_columns_are_offered_once_and_only_if_editable() {
        let spec = |tag| ColumnSpec::from_tag("", tag, DataType::Text, false).unwrap();
        let photo = target("/a.jpg", FileKind::Image, &[]);
        let extra = [spec("XMP:Title"), spec("user:project"), spec("Composite:Duration")];
        let one = Inspector::new(vec![photo], &extra);
        let usual = fields_for(FileKind::Image).len();
        assert_eq!(one.lines.len(), usual + 1);
        assert_eq!(one.lines[usual].label, "project");
    }

    #[test]
    fn bad_input_changes_nothing() {
        let mut one = Inspector::new(vec![target("/a.jpg", FileKind::Image, &[])], &[]);
        let rating = line(&one, "Rating");
        assert!(one.set(rating, "9").is_err());
        assert_eq!(one.shown(rating), Shown::Same(String::new()));
    }
}
