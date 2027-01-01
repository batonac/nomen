//! PDF and PostScript have two places for the same properties: XMP, and an
//! older one of their own that many programs still go by. Both are written,
//! and where there is no XMP the older ones are shown in its place.

use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use crate::model::{Tag, TagWrite, split_tags};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Pdf,
    PostScript,
}

/// Keys in XMP and in the older place.
const PDF: [(&str, &str); 4] = [
    ("Title", "Title"),
    ("Creator", "Author"),
    ("Description", "Subject"),
    ("Subject", "Keywords"),
];
/// "Creator" there is the program.
const POSTSCRIPT: [(&str, &str); 3] =
    [("Title", "Title"), ("Creator", "Author"), ("Subject", "Keywords")];

/// Lines of PostScript comments may have 255 characters with their name.
const MAX_COMMENT: usize = 200;

impl Format {
    fn namespace(self) -> &'static str {
        match self {
            Self::Pdf => "PDF",
            Self::PostScript => "PostScript",
        }
    }

    fn twins(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Pdf => &PDF,
            Self::PostScript => &POSTSCRIPT,
        }
    }

    /// A signature says which bytes it covers, in the clear.
    pub fn is_signed(self, path: &Path) -> bool {
        let signature = b"/ByteRange";
        self == Self::Pdf
            && fs::read(path).is_ok_and(|b| b.windows(signature.len()).any(|w| w == signature))
    }
}

/// Going by the contents, as the names don't always tell.
pub fn format(path: &Path) -> Option<Format> {
    let mut start = Vec::new();
    File::open(path).ok()?.take(1024).read_to_end(&mut start).ok()?;
    if start.windows(5).any(|w| w == b"%PDF-") {
        Some(Format::Pdf)
    } else if start.starts_with(b"%!") || start.starts_with(&[0xc5, 0xd0, 0xd3, 0xc6]) {
        // The latter has a preview for Windows added to it.
        Some(Format::PostScript)
    } else {
        None
    }
}

/// Add the XMP tags that a file only has in the older place.
pub fn fill_in(tags: &mut Vec<Tag>) {
    for format in [Format::Pdf, Format::PostScript] {
        for (key, older) in format.twins() {
            if tags.iter().any(|t| t.namespace == "XMP" && t.key == *key) {
                continue;
            }
            let found = tags.iter().find(|t| t.namespace == format.namespace() && t.key == *older);
            let Some(found) = found else { continue };
            let value = match *key {
                "Subject" => split_tags(&found.value).join(", "),
                _ => found.value.clone(),
            };
            tags.push(Tag { namespace: "XMP".into(), key: (*key).into(), value });
        }
    }
}

/// `writes`, and the same for the older place.
pub fn with_twins(format: Option<Format>, writes: &[TagWrite]) -> Vec<TagWrite> {
    let mut all = writes.to_vec();
    let Some(format) = format else { return all };
    for write in writes.iter().filter(|w| w.namespace == "XMP") {
        let Some((_, older)) = format.twins().iter().find(|(key, _)| *key == write.key) else {
            continue;
        };
        if writes.iter().any(|w| w.namespace == format.namespace() && w.key == *older) {
            continue;
        }
        let value = write.value.as_ref().map(|value| match format {
            Format::Pdf => value.clone(),
            // A new line would be run as a program.
            Format::PostScript => {
                value.replace(char::is_control, " ").chars().take(MAX_COMMENT).collect()
            }
        });
        all.push(TagWrite {
            namespace: format.namespace().into(),
            key: (*older).into(),
            value,
            is_list: false,
        });
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::Metadata;
    use crate::model::WriteDest;

    const POSTSCRIPT_FILE: &str = "%!PS-Adobe-3.0\n%%Title: Old\n%%Creator: Some Program\n\
                                   %%EndComments\nshowpage\n%%EOF\n";

    fn get(path: &Path, namespace: &str, key: &str) -> Option<String> {
        let tags = Metadata::default().read(path);
        tags.into_iter().find(|t| t.namespace == namespace && t.key == key).map(|t| t.value)
    }

    fn save(path: &Path, key: &str, value: &str) -> Result<(), String> {
        let write = TagWrite {
            namespace: "XMP".into(),
            key: key.into(),
            value: (!value.is_empty()).then(|| value.into()),
            is_list: key == "Subject",
        };
        Metadata::default().write(path, WriteDest::Embedded, &[write]).remove(0)
    }

    #[test]
    fn both_places_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("nomen-test-fixtures");
        let (pdf, ps) = (dir.path().join("a.pdf"), dir.path().join("a.ps"));
        fs::copy(fixtures.join("document.pdf"), &pdf).unwrap();
        fs::write(&ps, POSTSCRIPT_FILE).unwrap();
        for (path, format) in [(&pdf, Format::Pdf), (&ps, Format::PostScript)] {
            for (key, older) in format.twins() {
                for value in ["Björk, (sea)", "New", ""] {
                    save(path, key, value).unwrap();
                    let wanted = (!value.is_empty()).then_some(value);
                    assert_eq!(get(path, "XMP", key).as_deref(), wanted, "{key}");
                    let found = get(path, format.namespace(), older);
                    assert_eq!(found.as_deref(), wanted, "{older}");
                }
            }
        }
        assert_eq!(get(&ps, "PostScript", "Creator").as_deref(), Some("Some Program"));
    }

    #[test]
    fn the_older_place_is_read_if_there_is_no_xmp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ps");
        fs::write(&path, POSTSCRIPT_FILE).unwrap();
        assert_eq!(get(&path, "XMP", "Title").as_deref(), Some("Old"));
        assert_eq!(get(&path, "XMP", "Creator"), None, "that is a program");
    }

    #[test]
    fn values_do_not_become_part_of_the_program() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.ps");
        fs::write(&path, POSTSCRIPT_FILE).unwrap();
        save(&path, "Title", "a\nquit").unwrap();
        let text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
        assert!(text.contains("a quit"), "{text}");
    }

    #[test]
    fn signed_files_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.pdf");
        fs::write(&path, "%PDF-1.7\n1 0 obj <</Type/Sig/ByteRange[0 1 2 3]>> endobj").unwrap();
        assert!(save(&path, "Title", "New").unwrap_err().contains("signed"));
    }
}
