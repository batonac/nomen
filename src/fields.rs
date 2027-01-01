//! The fields that the sidebar offers for a file without being asked, and
//! where each of them is kept.
//!
//! "Title" is a different tag in a photo than in a song, and some formats
//! have no room for it at all. Working that out is the application's job:
//! [`column_for`] picks the tag that other programs are most likely to read,
//! and only falls back to extended attributes where there is none.

use std::path::Path;

use crate::metadata::{documents, front_matter, matroska, svg};
use crate::model::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Title,
    Description,
    Tags,
    Rating,
    Creator,
    Copyright,
    DateTaken,
    Album,
    Track,
    Genre,
    Year,
}

use Field::*;

/// The fields worth showing for a kind of file, in order.
pub fn fields_for(kind: FileKind) -> &'static [Field] {
    match kind {
        FileKind::Folder => &[Description, Tags, Rating],
        FileKind::Image => &[Title, Description, Tags, Rating, Creator, Copyright, DateTaken],
        FileKind::Audio => &[Title, Creator, Album, Track, Genre, Year, Tags, Rating],
        FileKind::Video => &[Title, Description, Creator, Genre, Tags, Rating],
        FileKind::Document | FileKind::Other => &[Title, Creator, Description, Tags, Rating],
    }
}

impl Field {
    pub fn label(self, kind: FileKind) -> &'static str {
        match self {
            Title => "Title",
            Description => "Description",
            Tags => "Tags",
            Rating => "Rating",
            Creator => match kind {
                FileKind::Audio => "Artist",
                FileKind::Document => "Author",
                _ => "Creator",
            },
            Copyright => "Copyright",
            DateTaken => "Date Taken",
            Album => "Album",
            Track => "Track",
            Genre => "Genre",
            Year => "Year",
        }
    }

    pub fn data_type(self) -> DataType {
        match self {
            Tags => DataType::Tags,
            Rating => DataType::Rating,
            DateTaken => DataType::Date,
            _ => DataType::Text,
        }
    }

    fn xmp_key(self) -> &'static str {
        match self {
            Title => "Title",
            Description => "Description",
            Tags => "Subject",
            Rating => "Rating",
            Creator => "Creator",
            Copyright => "Rights",
            DateTaken => "DateTimeOriginal",
            Album => "Album",
            Track => "TrackNumber",
            Genre => "Genre",
            Year => "ReleaseDate",
        }
    }
}

/// How a family of formats keeps its metadata, going by extension.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    /// XMP and, with a camera's details, EXIF.
    Exif,
    Xmp,
    Id3,
    Vorbis,
    QuickTime,
    Matroska,
    /// Has properties for some fields, which are known by their XMP names.
    Office,
    /// The same for a drawing.
    Svg,
    /// Properties at the top of the text.
    Markdown,
    /// Nothing can be written into these. Raw photos could be, but every
    /// photo editor treats them as negatives and leaves them alone.
    Opaque,
}

fn family(path: &Path) -> Family {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
    match extension.as_str() {
        "jpg" | "jpeg" | "png" | "webp" | "tif" | "tiff" => Family::Exif,
        "gif" | "avif" | "heic" | "heif" | "jp2" | "psd" | "psb" | "pdf" | "ai" | "ps" | "eps"
        | "epsf" | "epsi" => Family::Xmp,
        "mp3" | "aiff" | "aif" | "wav" => Family::Id3,
        "flac" | "ogg" | "oga" | "opus" => Family::Vorbis,
        "mp4" | "m4v" | "m4a" | "mov" | "3gp" => Family::QuickTime,
        "mkv" | "mka" | "webm" => Family::Matroska,
        _ if svg::is_svg(path) => Family::Svg,
        _ if front_matter::is_markdown(path) => Family::Markdown,
        _ if documents::is_document(path) => Family::Office,
        _ => Family::Opaque,
    }
}

/// Whether there is room for this XMP tag.
fn holds_xmp(path: &Path, key: &str) -> bool {
    match family(path) {
        Family::Exif | Family::Xmp | Family::QuickTime => true,
        Family::Office => documents::has_room(path, key),
        Family::Svg => svg::is_key(key),
        Family::Markdown => front_matter::is_key(key),
        _ => false,
    }
}

/// The tag that `field` of the file at `path` is kept in.
pub fn column_for(field: Field, path: &Path, kind: FileKind) -> ColumnSpec {
    let spec = |namespace: &str, key: &str, write_dest| ColumnSpec {
        label: field.label(kind).to_owned(),
        namespace: namespace.to_owned(),
        key: key.to_owned(),
        data_type: field.data_type(),
        write_dest,
        width_px: 160,
    };
    let attribute = spec(USER_NAMESPACE, &field.xmp_key().to_lowercase(), WriteDest::Xattr);
    if kind == FileKind::Folder {
        return attribute;
    }
    let native = match (family(path), field) {
        (Family::Exif, DateTaken) => Some(("EXIF", "DateTimeOriginal")),
        (Family::Id3, Title) => Some(("ID3", "Title")),
        (Family::Id3, Creator) => Some(("ID3", "Artist")),
        (Family::Id3, Album) => Some(("ID3", "Album")),
        (Family::Id3, Track) => Some(("ID3", "Track")),
        (Family::Id3, Genre) => Some(("ID3", "Genre")),
        (Family::Id3, Year) => Some(("ID3", "Year")),
        (Family::Id3, Tags) => Some(("ID3", "Keywords")),
        (Family::Id3, Rating) => Some(("ID3", "Rating")),
        (Family::Vorbis, Tags) => Some(("Vorbis", "Keywords")),
        (Family::Vorbis, Rating) => Some(("Vorbis", "Rating")),
        (Family::Vorbis, Title) => Some(("Vorbis", "Title")),
        (Family::Vorbis, Creator) => Some(("Vorbis", "Artist")),
        (Family::Vorbis, Album) => Some(("Vorbis", "Album")),
        (Family::Vorbis, Track) => Some(("Vorbis", "TrackNumber")),
        (Family::Vorbis, Genre) => Some(("Vorbis", "Genre")),
        (Family::Vorbis, Year) => Some(("Vorbis", "Date")),
        (Family::Matroska, Title) => Some(("Matroska", "Title")),
        (Family::Matroska, Creator) => Some(("Matroska", "Artist")),
        (Family::Matroska, Album) => Some(("Matroska", "Album")),
        (Family::Matroska, Track) => Some(("Matroska", "PartNumber")),
        (Family::Matroska, Genre) => Some(("Matroska", "Genre")),
        (Family::Matroska, Year) => Some(("Matroska", "DateReleased")),
        (Family::Matroska, Description) => Some(("Matroska", "Description")),
        (Family::Matroska, Tags) => Some(("Matroska", "Keywords")),
        (Family::Matroska, Rating) => Some(("Matroska", "Rating")),
        (Family::QuickTime, Title) => Some(("QuickTime", "Title")),
        (Family::QuickTime, Creator) => Some(("QuickTime", "Artist")),
        (Family::QuickTime, Album) => Some(("QuickTime", "Album")),
        (Family::QuickTime, Genre) => Some(("QuickTime", "Genre")),
        _ => None,
    };
    if let Some((namespace, key)) = native {
        return spec(namespace, key, WriteDest::Embedded);
    }
    if holds_xmp(path, field.xmp_key()) {
        return spec("XMP", field.xmp_key(), WriteDest::Embedded);
    }
    attribute
}

/// How to edit a tag that was found in the file at `path`, or `None` if it
/// describes the contents and can't sensibly be changed.
pub fn column_for_tag(tag: &Tag, path: &Path) -> Option<ColumnSpec> {
    let dest = match tag.namespace.as_str() {
        USER_NAMESPACE => WriteDest::Xattr,
        "XMP" if !holds_xmp(path, &tag.key) => return None,
        "XMP" | "EXIF" | "IPTC" | "ID3" | "Vorbis" | "PDF" => WriteDest::Embedded,
        "Matroska" if matroska::is_key(&tag.key) => WriteDest::Embedded,
        front_matter::NAMESPACE if family(path) == Family::Markdown => WriteDest::Embedded,
        // Mostly the structure of the video itself.
        "QuickTime" if ["Title", "Artist", "Album", "Genre", "Comment"].contains(&&*tag.key) => {
            WriteDest::Embedded
        }
        _ => return None,
    };
    Some(ColumnSpec {
        label: tag.key.clone(),
        namespace: tag.namespace.clone(),
        key: tag.key.clone(),
        data_type: DataType::Text,
        write_dest: dest,
        width_px: 160,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::{Metadata, mp4};

    /// The point of this module: whatever it offers can be saved and is then
    /// found in the same place.
    #[test]
    fn every_field_of_every_kind_of_file_can_be_written() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("nomen-test-fixtures");
        let engine = Metadata::default();
        for (name, kind) in [
            ("photo.jpg", FileKind::Image),
            ("audio.mp3", FileKind::Audio),
            ("document.pdf", FileKind::Document),
            ("letter.odt", FileKind::Document),
            ("letter.docx", FileKind::Document),
            ("book.epub", FileKind::Document),
            ("note.md", FileKind::Document),
            ("drawing.svg", FileKind::Image),
            ("drawing.eps", FileKind::Image),
            ("print.ps", FileKind::Document),
            ("plain.txt", FileKind::Document),
            ("clip.mkv", FileKind::Video),
            ("film.mp4", FileKind::Video),
            ("song.m4a", FileKind::Audio),
            ("song.mka", FileKind::Audio),
            ("song.wav", FileKind::Audio),
            ("clip.avi", FileKind::Video),
            ("raw.nef", FileKind::Image),
            ("subfolder", FileKind::Folder),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            if kind == FileKind::Folder {
                std::fs::create_dir(&path).unwrap();
            } else if documents::is_document(&path) {
                documents::samples::create(&path);
            } else if name.contains(".m4") || name.contains(".mp4") {
                std::fs::write(&path, mp4::samples::film(&["moov", "mdat"])).unwrap();
            } else if svg::is_svg(&path) {
                std::fs::write(&path, r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#).unwrap();
            } else if name.contains(".mk") {
                matroska::samples::create(&path);
            } else if name == "song.wav" {
                crate::metadata::wav::samples::create(&path);
            } else if name.ends_with("ps") {
                std::fs::write(&path, "%!PS-Adobe-3.0\n%%EndComments\nshowpage\n%%EOF\n").unwrap();
            } else if fixtures.join(name).exists() {
                std::fs::copy(fixtures.join(name), &path).unwrap();
            } else {
                std::fs::write(&path, "stands in for a format nothing can be written to").unwrap();
            }
            for &field in fields_for(kind) {
                let column = column_for(field, &path, kind);
                let input = match field {
                    Tags => "sea, sun",
                    Rating => "4",
                    DateTaken => "2024-05-06 07:08:09",
                    Track => "7",
                    Year => "1999",
                    Genre => "Rock",
                    _ => "Some text",
                };
                let value = column.data_type.normalise(input).unwrap();
                let write = TagWrite {
                    namespace: column.namespace.clone(),
                    key: column.key.clone(),
                    value: value.clone(),
                    is_list: column.data_type == DataType::Tags,
                };
                let result = engine.write(&path, column.write_dest, &[write]);
                assert_eq!(result, [Ok(())], "{name} {field:?}");
                let tags = engine.read(&path);
                let found = tags
                    .iter()
                    .find(|t| t.namespace == column.namespace && t.key == column.key)
                    .unwrap_or_else(|| panic!("{name} {field:?} was not read back"));
                assert_eq!(Some(&found.value), value.as_ref(), "{name} {field:?}");
            }
        }
    }
}
