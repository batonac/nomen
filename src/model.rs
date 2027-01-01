//! Types shared by the index, the engine and the UI.

use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileKind {
    Folder,
    Image,
    Audio,
    Video,
    Document,
    Other,
}

impl FileKind {
    pub fn classify(path: &Path, is_dir: bool) -> Self {
        if is_dir {
            return Self::Folder;
        }
        let ext = path.extension().and_then(|e| e.to_str()).map(str::to_lowercase);
        match ext.as_deref().unwrap_or_default() {
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "tiff" | "tif" | "svg" | "heic"
            | "heif" | "avif" | "jxl" | "jp2" | "ico" | "icns" | "tga" | "qoi" | "exr" | "psd"
            | "xcf" | "kra" | "ora" | "raw" | "cr2" | "cr3" | "nef" | "arw" | "dng" | "orf"
            | "rw2" => Self::Image,
            "mp3" | "flac" | "wav" | "aac" | "ogg" | "opus" | "m4a" | "wma" | "aiff" | "aif"
            | "ape" | "alac" => Self::Audio,
            "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" | "ts" | "mts"
            | "m2ts" | "mpg" | "mpeg" | "3gp" | "ogv" | "vob" => Self::Video,
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp"
            | "txt" | "md" | "rtf" | "csv" | "json" | "xml" | "html" | "htm" | "tex" | "epub"
            | "odg" | "mobi" | "cbz" | "cbr" | "djvu" | "eps" | "ps" | "pages" | "numbers" => {
                Self::Document
            }
            _ => Self::Other,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Folder => "folder",
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Document => "document",
            Self::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "folder" => Self::Folder,
            "image" => Self::Image,
            "audio" => Self::Audio,
            "video" => Self::Video,
            "document" => Self::Document,
            _ => Self::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DataType {
    #[default]
    Text,
    Number,
    Date,
    Rating,
    Tags,
    Boolean,
}

impl DataType {
    pub const ALL: [Self; 6] =
        [Self::Text, Self::Number, Self::Date, Self::Rating, Self::Tags, Self::Boolean];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Number => "number",
            Self::Date => "date",
            Self::Rating => "rating",
            Self::Tags => "tags",
            Self::Boolean => "boolean",
        }
    }

    pub fn parse(s: &str) -> Self {
        Self::ALL.into_iter().find(|t| t.as_str() == s).unwrap_or_default()
    }

    /// Check a value typed by the user, returning it in the form to store.
    /// `Ok(None)` clears the field.
    pub fn normalise(self, input: &str) -> Result<Option<String>, String> {
        let input = input.trim();
        if input.is_empty() {
            return Ok(None);
        }
        let value = match self {
            Self::Text => input.to_owned(),
            Self::Number => {
                input.parse::<f64>().map_err(|_| format!("“{input}” is not a number"))?;
                input.to_owned()
            }
            Self::Rating => match input.parse::<u8>() {
                Ok(n @ 0..=5) => n.to_string(),
                _ => return Err("A rating is a whole number from 0 to 5".to_owned()),
            },
            Self::Boolean => match input.to_lowercase().as_str() {
                "true" | "yes" | "y" | "1" => "True".to_owned(),
                "false" | "no" | "n" | "0" => "False".to_owned(),
                _ => return Err("Enter yes or no".to_owned()),
            },
            Self::Date => normalise_date(input)
                .ok_or("Enter a date as YYYY-MM-DD, optionally followed by HH:MM:SS")?,
            Self::Tags => split_tags(input).join(", "),
        };
        Ok(Some(value))
    }

    /// How a stored value is shown in the grid.
    pub fn display(self, value: &str) -> String {
        match (self, value.parse::<usize>()) {
            (Self::Rating, Ok(n @ 0..=5)) => "★".repeat(n) + &"☆".repeat(5 - n),
            _ => value.to_owned(),
        }
    }
}

/// Split a tag list as shown in a cell ("a, b; c") into its items.
pub fn split_tags(value: &str) -> Vec<&str> {
    value.split([',', ';']).map(str::trim).filter(|t| !t.is_empty()).collect()
}

/// Accept ISO or EXIF style dates and return EXIF's `YYYY:MM:DD HH:MM:SS`.
fn normalise_date(input: &str) -> Option<String> {
    let (date, time) = match input.split_once([' ', 'T']) {
        Some((d, t)) => (d, t.trim()),
        None => (input, "00:00:00"),
    };
    let parts: Vec<i16> =
        date.split([':', '-', '/']).map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let [year, month, day] = parts[..] else { return None };
    jiff::civil::Date::new(year, month.try_into().ok()?, day.try_into().ok()?).ok()?;

    // Anything after the seconds (fractions, a UTC offset) is kept verbatim.
    let clock_len = time.find(['.', '+', '-', 'Z']).unwrap_or(time.len());
    let (clock, suffix) = time.split_at(clock_len);
    let mut fields = clock.split(':').map(|p| p.parse::<i8>().ok());
    let hour = fields.next()??;
    let minute = fields.next()??;
    let second = fields.next().unwrap_or(Some(0))?;
    if fields.next().is_some() {
        return None;
    }
    jiff::civil::Time::new(hour, minute, second, 0).ok()?;
    Some(format!("{year:04}:{month:02}:{day:02} {hour:02}:{minute:02}:{second:02}{suffix}"))
}

/// Where edits to a column are written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WriteDest {
    /// Into the file itself.
    #[default]
    Embedded,
    /// Into `<file>.xmp` next to it.
    Sidecar,
    /// Into a `user.nomen.*` extended attribute.
    Xattr,
}

impl WriteDest {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Embedded => "embedded_xmp",
            Self::Sidecar => "xmp_sidecar",
            Self::Xattr => "xattr",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "xmp_sidecar" => Self::Sidecar,
            "xattr" => Self::Xattr,
            _ => Self::Embedded,
        }
    }
}

/// Namespace of the fields Nomen keeps in extended attributes.
pub const USER_NAMESPACE: &str = "user";

/// A metadata column as the user defined it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnSpec {
    pub label: String,
    pub namespace: String,
    pub key: String,
    pub data_type: DataType,
    pub write_dest: WriteDest,
    pub width_px: i64,
}

impl ColumnSpec {
    /// Build a column from a `Namespace:Key` tag name, checking that its
    /// values can be written where asked.
    pub fn from_tag(
        label: &str,
        tag: &str,
        data_type: DataType,
        sidecar: bool,
    ) -> Result<Self, String> {
        let (namespace, key) = tag
            .trim()
            .split_once(':')
            .map(|(n, k)| (n.trim(), k.trim()))
            .filter(|(n, k)| !n.is_empty() && !k.is_empty())
            .ok_or("Use the form Namespace:Key, for example XMP:Description")?;
        let valid = |s: &str| s.chars().all(|c| c.is_alphanumeric() || "-_.".contains(c));
        if !valid(namespace) || !valid(key) {
            return Err("Tag names may only contain letters, digits, “-”, “_” and “.”".to_owned());
        }
        let is_user = namespace.eq_ignore_ascii_case(USER_NAMESPACE);
        let write_dest = match (is_user, sidecar) {
            (true, _) => WriteDest::Xattr,
            (false, true) if namespace.eq_ignore_ascii_case("XMP") => WriteDest::Sidecar,
            (false, true) => return Err("Only XMP tags can be written to a sidecar".to_owned()),
            (false, false) => WriteDest::Embedded,
        };
        let label = label.trim();
        Ok(Self {
            label: if label.is_empty() { key } else { label }.to_owned(),
            namespace: if is_user { USER_NAMESPACE.to_owned() } else { namespace.to_owned() },
            key: key.to_owned(),
            data_type,
            write_dest,
            width_px: 160,
        })
    }
}

/// A [`ColumnSpec`] saved in the index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub id: i64,
    pub spec: ColumnSpec,
}

impl std::ops::Deref for Column {
    type Target = ColumnSpec;
    fn deref(&self) -> &ColumnSpec {
        &self.spec
    }
}

/// A file as the filesystem reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub parent: String,
    pub filename: String,
    pub kind: FileKind,
    pub size_bytes: Option<i64>,
    /// Milliseconds since the Unix epoch.
    pub mtime: i64,
    /// Changes whenever the file's metadata may have; see [`crate::index`].
    pub signature: String,
}

/// A row of the grid: a file and its value for each active column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRow {
    pub path: String,
    pub filename: String,
    pub kind: FileKind,
    pub size_bytes: Option<i64>,
    pub mtime: i64,
    pub values: Vec<Option<String>>,
}

impl FileRow {
    pub fn is_folder(&self) -> bool {
        self.kind == FileKind::Folder
    }
}

/// One tag of a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub namespace: String,
    pub key: String,
    pub value: String,
}

/// A change to one tag; `None` removes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagWrite {
    pub namespace: String,
    pub key: String,
    pub value: Option<String>,
    pub is_list: bool,
}

/// A value, as typed by the user, for one field of one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub path: String,
    pub column: ColumnSpec,
    pub input: String,
}

/// A saved set of columns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub name: String,
    pub column_ids: Vec<i64>,
}

pub fn now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_stored_the_way_exif_writes_them() {
        let ok = |s: &str| DataType::Date.normalise(s).unwrap().unwrap();
        assert_eq!(ok("2026-03-09"), "2026:03:09 00:00:00");
        assert_eq!(ok("2026:03:09 14:05:06"), "2026:03:09 14:05:06");
        assert_eq!(ok("2026-03-09T14:05"), "2026:03:09 14:05:00");
        assert_eq!(ok("2026:03:09 14:05:06.25-08:00"), "2026:03:09 14:05:06.25-08:00");
        for bad in ["2026-02-30", "yesterday", "2026-03", "2026-03-09 25:00"] {
            assert!(DataType::Date.normalise(bad).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn values_are_checked_against_the_column_type() {
        assert_eq!(DataType::Rating.normalise("4"), Ok(Some("4".into())));
        assert!(DataType::Rating.normalise("6").is_err());
        assert_eq!(DataType::Tags.normalise("a,b ;  c,"), Ok(Some("a, b, c".into())));
        assert_eq!(DataType::Text.normalise("  "), Ok(None));
        assert_eq!(DataType::Rating.display("3"), "★★★☆☆");
    }

    #[test]
    fn columns_are_parsed_from_tag_names() {
        let col = |tag, sidecar| ColumnSpec::from_tag("", tag, DataType::Text, sidecar);
        assert_eq!(col("XMP:Title", false).unwrap().label, "Title");
        assert_eq!(col("XMP:Title", true).unwrap().write_dest, WriteDest::Sidecar);
        assert_eq!(col("User:project", false).unwrap().write_dest, WriteDest::Xattr);
        assert!(col("EXIF:Make", true).is_err());
        assert!(col("Title", false).is_err());
        assert!(col("XMP:", false).is_err());
        assert!(col("XMP:Title=x", false).is_err());
    }
}
