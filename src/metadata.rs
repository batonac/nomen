//! Reading and writing the metadata stored with files: embedded tags, XMP
//! sidecars and extended attributes.
//!
//! Embedded tags are handled by `exiftool-rs`, a Rust port of ExifTool that
//! runs in-process. All functions here block.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use exiftool_rs::{ExifTool, Options};

use crate::model::{Tag, TagWrite, USER_NAMESPACE, WriteDest, split_tags};

/// Prefix of the extended attributes that hold user-defined fields.
const XATTR_PREFIX: &str = "user.nomen.";

const EMPTY_XMP: &str = "<?xpacket begin='\u{feff}' id='W5M0MpCehiHzreSzNTczkc9d'?>
<x:xmpmeta xmlns:x='adobe:ns:meta/'>
<rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'>
</rdf:RDF>
</x:xmpmeta>
<?xpacket end='w'?>
";

/// `photo.jpg` keeps its sidecar metadata in `photo.jpg.xmp`.
pub fn sidecar_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".xmp");
    name.into()
}

/// A pool of metadata engines. Each one is used by a single thread at a time
/// and keeps its parsed tag tables between files, which makes reuse cheap.
#[derive(Default)]
pub struct Metadata {
    idle: Mutex<Vec<ExifTool>>,
}

impl Metadata {
    /// Run `f` with an engine. If `f` panics the engine is not reused.
    fn with_engine<T>(&self, f: impl FnOnce(&mut ExifTool) -> T) -> T {
        let idle = self.idle.lock().unwrap().pop();
        let mut engine = idle.unwrap_or_else(|| {
            // Without `duplicates`, a title present in both XMP and IPTC
            // would only be reported for one of them.
            ExifTool::with_options(Options { duplicates: true, ..Options::default() })
        });
        let result = f(&mut engine);
        engine.clear_new_values();
        self.idle.lock().unwrap().push(engine);
        result
    }

    /// Every tag of `path`, from all three places. A file whose format is
    /// damaged or unknown simply has fewer tags.
    pub fn read(&self, path: &Path) -> Vec<Tag> {
        let mut tags = Vec::new();
        let sidecar = sidecar_path(path);
        if sidecar.is_file() {
            // A sidecar that cannot be parsed should not hide the file's own
            // tags.
            let found = self.extract(&sidecar).unwrap_or_default();
            tags.extend(found.into_iter().filter(|t| t.namespace == "XMP"));
        }
        tags.extend(read_user_fields(path));
        // Reading a pipe or device could block forever.
        if fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0) {
            tags.extend(self.extract(path).unwrap_or_default());
        }

        // The first value of a tag wins: the sidecar's over the embedded one,
        // and the main image's over its thumbnail's.
        let mut seen = HashSet::new();
        tags.retain(|t| seen.insert((t.namespace.clone(), t.key.clone())));
        tags
    }

    fn extract(&self, path: &Path) -> Result<Vec<Tag>, String> {
        let found =
            self.with_engine(|engine| engine.extract_info(path)).map_err(|e| e.to_string())?;
        Ok(found
            .into_iter()
            .filter(|t| t.group.family0 != "ExifTool" && t.group.family1 != "System")
            .filter(|t| !t.print_value.starts_with("(Binary data"))
            .map(|t| Tag { namespace: t.group.family0, key: t.name, value: t.print_value })
            .filter(|t| !t.value.is_empty())
            .collect())
    }

    /// Apply `writes` to `path` and return an error, if any, for each.
    pub fn write(
        &self,
        path: &Path,
        dest: WriteDest,
        writes: &[TagWrite],
    ) -> Vec<Result<(), String>> {
        if dest == WriteDest::Xattr {
            return writes.iter().map(|w| write_user_field(path, w)).collect();
        }
        let apply = |writes: &[TagWrite]| match dest {
            WriteDest::Sidecar => self.write_sidecar(path, writes),
            _ => self.write_embedded(path, writes),
        };
        // Usually everything fits in one rewrite of the file. Otherwise go
        // one by one to find out which of the writes is at fault.
        match apply(writes) {
            Ok(()) => vec![Ok(()); writes.len()],
            Err(error) if writes.len() == 1 => vec![Err(error)],
            Err(_) => writes.iter().map(|w| apply(std::slice::from_ref(w))).collect(),
        }
    }

    fn write_sidecar(&self, path: &Path, writes: &[TagWrite]) -> Result<(), String> {
        let sidecar = sidecar_path(path);
        let existed = sidecar.exists();
        if !existed {
            fs::write(&sidecar, EMPTY_XMP).map_err(|e| describe(&sidecar, &e))?;
        }
        let result = self.write_embedded(&sidecar, writes);
        if result.is_err() && !existed {
            let _ = fs::remove_file(&sidecar);
        }
        result
    }

    /// Rewrite `path` with the new tags. The new version is completed next to
    /// the original before it takes its place, so a failure at any point
    /// leaves the original as it was.
    fn write_embedded(&self, path: &Path, writes: &[TagWrite]) -> Result<(), String> {
        // Edit what a symlink points to rather than replacing the link.
        let target = fs::canonicalize(path).map_err(|e| describe(path, &e))?;
        let parent = target.parent().ok_or("The file has no parent folder")?;
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let temp = TempFile(parent.join(format!(".nomen-{}-{name}", std::process::id())));
        // Left over from a crash, if it exists at all.
        let _ = fs::remove_file(&temp.0);

        let (written, warnings) = self.with_engine(|engine| {
            for write in writes {
                let tag = format!("{}:{}", write.namespace, write.key);
                match &write.value {
                    Some(value) if write.is_list => {
                        for item in split_tags(value) {
                            engine.set_new_value(&tag, Some(item));
                        }
                    }
                    value => engine.set_new_value(&tag, value.as_deref()),
                }
            }
            (engine.write_info(&target, &temp.0), engine.write_warnings())
        });
        let changed = written.map_err(|e| e.to_string())?;
        if let Some(warning) = warnings.iter().find(|w| !w.starts_with("[minor]")) {
            return Err(warning.clone());
        }
        // Tags that a format has no room for are skipped without a warning.
        let before = self.extract(&target).unwrap_or_default();
        let after = if changed == 0 { before.clone() } else { self.extract(&temp.0)? };
        if let Some(lost) = writes.iter().find(|w| !took_effect(w, &before, &after)) {
            let hint = match lost.namespace.as_str() {
                "XMP" => "; use a column that keeps it in a sidecar file instead",
                _ => "",
            };
            return Err(format!(
                "{}:{} cannot be changed in this kind of file{hint}",
                lost.namespace, lost.key
            ));
        }
        if changed == 0 {
            return Ok(());
        }
        let keep = || -> io::Result<()> {
            let original = fs::metadata(&target)?;
            copy_xattrs(&target, &temp.0)?;
            fs::set_permissions(&temp.0, original.permissions())?;
            fs::File::options()
                .write(true)
                .open(&temp.0)
                .and_then(|f| f.set_modified(original.modified()?))?;
            fs::rename(&temp.0, &target)
        };
        keep().map_err(|e| describe(path, &e))
    }
}

/// Whether `write` shows in the tags of the new version of a file. Values may
/// be reformatted, so a different one than asked for is fine if it is new.
fn took_effect(write: &TagWrite, before: &[Tag], after: &[Tag]) -> bool {
    let find = |tags: &[Tag]| {
        let tag = tags.iter().find(|t| t.namespace == write.namespace && t.key == write.key);
        tag.map(|t| t.value.clone())
    };
    let after = find(after);
    match &write.value {
        None => after.is_none(),
        Some(value) => after.is_some() && (after.as_ref() == Some(value) || after != find(before)),
    }
}

/// Removes the file, if it is still there, when dropped.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn describe(path: &Path, error: &io::Error) -> String {
    format!("{}: {error}", path.display())
}

fn read_user_fields(path: &Path) -> Vec<Tag> {
    let Ok(names) = xattr::list(path) else { return Vec::new() };
    names
        .filter_map(|name| {
            let key = name.to_str()?.strip_prefix(XATTR_PREFIX)?.to_owned();
            let value = String::from_utf8(xattr::get(path, &name).ok()??).ok()?;
            Some(Tag { namespace: USER_NAMESPACE.to_owned(), key, value })
        })
        .collect()
}

fn write_user_field(path: &Path, write: &TagWrite) -> Result<(), String> {
    let name = format!("{XATTR_PREFIX}{}", write.key);
    let result = match &write.value {
        Some(value) => xattr::set(path, &name, value.as_bytes()),
        None => match xattr::get(path, &name) {
            Ok(Some(_)) => xattr::remove(path, &name),
            other => other.map(|_| ()),
        },
    };
    result.map_err(|e| match e.kind() {
        io::ErrorKind::Unsupported => {
            "This filesystem does not support extended attributes; use an XMP column instead"
                .to_owned()
        }
        _ => describe(path, &e),
    })
}

/// Windows has no extended attributes, as if no file system supported them.
#[cfg(not(unix))]
mod xattr {
    use std::ffi::{OsStr, OsString};
    use std::io::{ErrorKind, Result};
    use std::path::Path;

    pub fn list(_: &Path) -> Result<std::iter::Empty<OsString>> {
        Err(ErrorKind::Unsupported.into())
    }
    pub fn get(_: &Path, _: impl AsRef<OsStr>) -> Result<Option<Vec<u8>>> {
        Err(ErrorKind::Unsupported.into())
    }
    pub fn set(_: &Path, _: impl AsRef<OsStr>, _: &[u8]) -> Result<()> {
        Err(ErrorKind::Unsupported.into())
    }
    pub fn remove(_: &Path, _: impl AsRef<OsStr>) -> Result<()> {
        Err(ErrorKind::Unsupported.into())
    }
}

/// Copy the extended attributes a user can set from one file to another.
pub fn copy_xattrs(from: &Path, to: &Path) -> io::Result<()> {
    let names = match xattr::list(from) {
        Ok(names) => names,
        Err(e) if e.kind() == io::ErrorKind::Unsupported => return Ok(()),
        Err(e) => return Err(e),
    };
    for name in names {
        // Others, such as security labels, are assigned by the system.
        if cfg!(target_os = "linux") && !name.to_string_lossy().starts_with("user.") {
            continue;
        }
        if let Some(value) = xattr::get(from, &name)? {
            xattr::set(to, &name, &value)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::DataType;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, SystemTime};

    fn fixture(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("nomen-test-fixtures").join(name);
        let path = dir.path().join(name);
        fs::copy(source, &path).unwrap();
        (dir, path)
    }

    fn set(tag: &str, value: &str) -> TagWrite {
        let (namespace, key) = tag.split_once(':').unwrap();
        TagWrite {
            namespace: namespace.into(),
            key: key.into(),
            value: (!value.is_empty()).then(|| value.into()),
            is_list: false,
        }
    }

    fn get(path: &Path, tag: &str) -> Option<String> {
        let (namespace, key) = tag.split_once(':').unwrap();
        let tags = Metadata::default().read(path);
        tags.into_iter().find(|t| t.namespace == namespace && t.key == key).map(|t| t.value)
    }

    fn files_in(dir: &tempfile::TempDir) -> usize {
        fs::read_dir(dir.path()).unwrap().count()
    }

    #[test]
    fn embedded_tags_round_trip() {
        let (dir, path) = fixture("photo.jpg");
        let writes = [set("XMP:Title", "Sunset"), set("IPTC:CopyrightNotice", "© 2026 Björk")];
        let results = Metadata::default().write(&path, WriteDest::Embedded, &writes);
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        assert_eq!(get(&path, "XMP:Title").as_deref(), Some("Sunset"));
        assert_eq!(get(&path, "IPTC:CopyrightNotice").as_deref(), Some("© 2026 Björk"));

        Metadata::default().write(&path, WriteDest::Embedded, &[set("XMP:Title", "")]);
        assert_eq!(get(&path, "XMP:Title"), None);
        assert_eq!(files_in(&dir), 1, "temporary files were left behind");
    }

    #[test]
    fn mp3_and_pdf_are_writable() {
        for (file, tag) in [("audio.mp3", "ID3:Artist"), ("document.pdf", "XMP:Title")] {
            let (_dir, path) = fixture(file);
            let result = Metadata::default().write(&path, WriteDest::Embedded, &[set(tag, "New")]);
            assert_eq!(result, [Ok(())], "{file}");
            assert_eq!(get(&path, tag).as_deref(), Some("New"), "{file}");
        }
    }

    #[test]
    fn writing_keeps_attributes_permissions_and_mtime() {
        let (_dir, path) = fixture("photo.jpg");
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
        xattr::set(&path, "user.other", b"keep me").unwrap();
        fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        let engine = Metadata::default();
        assert_eq!(
            engine.write(&path, WriteDest::Xattr, &[set("user:project", "Nomen")]),
            [Ok(())]
        );
        assert_eq!(engine.write(&path, WriteDest::Embedded, &[set("XMP:Title", "T")]), [Ok(())]);

        assert_eq!(get(&path, "XMP:Title").as_deref(), Some("T"));
        assert_eq!(get(&path, "user:project").as_deref(), Some("Nomen"));
        assert_eq!(xattr::get(&path, "user.nomen.project").unwrap().unwrap(), b"Nomen");
        assert_eq!(xattr::get(&path, "user.other").unwrap().unwrap(), b"keep me");
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.modified().unwrap(), mtime);
        assert_eq!(meta.permissions().mode() & 0o777, 0o640);
    }

    #[test]
    fn symlinks_are_written_through() {
        let (dir, path) = fixture("photo.jpg");
        let link = dir.path().join("link.jpg");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        Metadata::default().write(&link, WriteDest::Embedded, &[set("XMP:Title", "T")]);
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(get(&path, "XMP:Title").as_deref(), Some("T"));
    }

    #[test]
    fn sidecars_leave_the_file_alone_and_take_precedence() {
        let (_dir, path) = fixture("plain.txt");
        let before = fs::read(&path).unwrap();
        let engine = Metadata::default();
        for title in ["First", "Second"] {
            let result = engine.write(&path, WriteDest::Sidecar, &[set("XMP:Title", title)]);
            assert_eq!(result, [Ok(())]);
            assert_eq!(get(&path, "XMP:Title").as_deref(), Some(title));
        }
        assert_eq!(fs::read(&path).unwrap(), before);
        let sidecar = fs::read_to_string(sidecar_path(&path)).unwrap();
        assert!(sidecar.starts_with("<?xpacket") && sidecar.contains("Second"));
    }

    #[test]
    fn lists_are_written_item_by_item() {
        let (_dir, path) = fixture("photo.jpg");
        let write = TagWrite { is_list: true, ..set("XMP:Subject", "sea, sun") };
        assert_eq!(Metadata::default().write(&path, WriteDest::Embedded, &[write]), [Ok(())]);
        assert_eq!(get(&path, "XMP:Subject").as_deref(), Some("sea, sun"));
        let raw = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
        assert!(raw.contains("<rdf:li>sea</rdf:li>"), "not stored as separate items");
    }

    #[test]
    fn only_the_impossible_writes_fail() {
        let (dir, path) = fixture("photo.jpg");
        let before = fs::read(&path).unwrap();
        let engine = Metadata::default();
        let bad = set("EXIF:NoSuchTag", "x");
        assert!(engine.write(&path, WriteDest::Embedded, std::slice::from_ref(&bad))[0].is_err());
        assert_eq!(fs::read(&path).unwrap(), before, "a failed write changed the file");

        let results = engine.write(&path, WriteDest::Embedded, &[set("XMP:Title", "ok"), bad]);
        assert!(results[0].is_ok() && results[1].is_err(), "{results:?}");
        assert_eq!(get(&path, "XMP:Title").as_deref(), Some("ok"));
        assert_eq!(files_in(&dir), 1);
    }

    #[test]
    fn tags_the_format_cannot_hold_are_not_lost_silently() {
        let (dir, path) = fixture("audio.mp3");
        let before = fs::read(&path).unwrap();
        let engine = Metadata::default();
        let writes = [set("XMP:Title", "x"), set("ID3:Artist", "Someone")];
        assert!(engine.write(&path, WriteDest::Embedded, &writes[..1])[0].is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        // One that can be stored still is.
        let results = engine.write(&path, WriteDest::Embedded, &writes);
        assert!(results[0].is_err() && results[1].is_ok(), "{results:?}");
        assert_eq!(get(&path, "ID3:Artist").as_deref(), Some("Someone"));
        // Nothing to do is not a failure.
        assert_eq!(engine.write(&path, WriteDest::Embedded, &writes[1..]), [Ok(())]);
        assert_eq!(engine.write(&path, WriteDest::Embedded, &[set("XMP:Title", "")]), [Ok(())]);
        assert_eq!(files_in(&dir), 1);
    }

    #[test]
    fn preset_columns_can_be_written_to_their_kind_of_file() {
        let engine = Metadata::default();
        for (preset, file) in [(0, "photo.jpg"), (1, "document.pdf"), (2, "audio.mp3")] {
            for column in crate::presets::PRESETS[preset].columns() {
                let (_dir, path) = fixture(file);
                let value = match column.data_type {
                    DataType::Rating => "4",
                    DataType::Date => "2024:05:06 07:08:09",
                    _ if column.key == "ExposureTime" => "1/250",
                    _ if ["FNumber", "ISO", "FocalLength", "Track", "Year"]
                        .contains(&column.key.as_str()) =>
                    {
                        "100"
                    }
                    _ => "Rock",
                };
                let write = TagWrite {
                    namespace: column.namespace.clone(),
                    key: column.key.clone(),
                    value: Some(value.into()),
                    is_list: column.data_type == DataType::Tags,
                };
                let result = engine.write(&path, column.write_dest, &[write]);
                // These describe the contents and are not for editing.
                let computed = ["PageCount", "Duration", "AudioBitrate", "CompressorName"]
                    .contains(&column.key.as_str());
                assert_eq!(result[0].is_err(), computed, "{file} {}: {result:?}", column.key);
            }
        }
    }

    #[test]
    fn unwritable_formats_report_an_error() {
        let (dir, path) = fixture("plain.txt");
        let result =
            Metadata::default().write(&path, WriteDest::Embedded, &[set("XMP:Title", "x")]);
        assert!(result[0].is_err());
        assert_eq!(files_in(&dir), 1);
    }
}
