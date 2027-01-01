//! Reading and writing the metadata stored in files and, for what a format has
//! no room for, in their extended attributes.
//!
//! Embedded tags are handled by `exiftool-rs`, a Rust port of ExifTool that
//! runs in-process. It can't write to office documents, which [`documents`]
//! does. All functions here block.

pub mod documents;
mod epub;
pub mod front_matter;
mod id3;
pub mod matroska;
pub mod mp4;
mod music;
mod pages;
pub mod svg;
pub mod wav;
mod xml;

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use exiftool_rs::{ExifTool, Options};

use crate::model::{Tag, TagWrite, USER_NAMESPACE, WriteDest, split_tags};

/// Prefix of the extended attributes that hold user-defined fields.
const XATTR_PREFIX: &str = "user.nomen.";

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

    /// Every tag of `path`, from both places. A file whose format is
    /// damaged or unknown simply has fewer tags.
    pub fn read(&self, path: &Path) -> Vec<Tag> {
        let mut tags = Vec::new();
        tags.extend(read_user_fields(path));
        // Reading a pipe or device could block forever.
        if fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0) {
            let found = self.extract(path).unwrap_or_default();
            match documents::read(path) {
                Some(properties) => {
                    tags.extend(properties);
                    tags.extend(found.into_iter().filter_map(|t| other_property(t, path)));
                }
                None => tags.extend(found),
            }
            if front_matter::is_markdown(path) {
                tags.extend(front_matter::read(path));
            }
        }

        // The first value of a tag wins: the main image's over its
        // thumbnail's.
        let mut seen = HashSet::new();
        tags.retain(|t| seen.insert((t.namespace.clone(), t.key.clone())));
        pages::fill_in(&mut tags);
        tags
    }

    fn extract(&self, path: &Path) -> Result<Vec<Tag>, String> {
        let found =
            self.with_engine(|engine| engine.extract_info(path)).map_err(|e| e.to_string())?;
        let mut tags = found
            .into_iter()
            .filter(|t| t.group.family0 != "ExifTool" && t.group.family1 != "System")
            .filter(|t| !t.print_value.starts_with("(Binary data"))
            .map(|t| Tag { namespace: t.group.family0, key: t.name, value: t.print_value })
            .filter(|t| !t.value.is_empty())
            .collect();
        music::normalise(&mut tags);
        if wav::is_wav(path) {
            wav::fill_in(path, &mut tags);
        } else if matroska::is_matroska(path)
            && let Some(known) = matroska::read(path)
        {
            // ExifTool doesn't tell apart what they are about.
            tags.retain(|t| t.namespace != matroska::NAMESPACE || !matroska::is_key(&t.key));
            tags.extend(known);
        } else if svg::is_svg(path)
            && let Some(known) = svg::read(path)
        {
            tags.retain(|t| t.namespace != "XMP" || !(svg::is_key(&t.key) || svg::is_twin(&t.key)));
            tags.extend(known);
        }
        Ok(tags)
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
        if documents::is_document(path) {
            return write_document(path, writes);
        }
        if front_matter::is_markdown(path) {
            return write_front_matter(path, writes);
        }
        if matroska::is_matroska(path) {
            let possible =
                |w: &TagWrite| w.namespace == matroska::NAMESPACE && matroska::is_key(&w.key);
            return self.write_to_copy(path, writes, possible, matroska::write);
        }
        if svg::is_svg(path) {
            let possible = |w: &TagWrite| w.namespace == "XMP" && svg::is_key(&w.key);
            return self.write_to_copy(path, writes, possible, svg::write);
        }
        if wav::is_wav(path) {
            let possible = |w: &TagWrite| w.namespace == "ID3" && wav::is_key(&w.key);
            return self.write_to_copy(path, writes, possible, wav::write);
        }
        // Usually everything fits in one rewrite of the file. Otherwise go
        // one by one to find out which of the writes is at fault.
        match self.write_embedded(path, writes) {
            Ok(()) => vec![Ok(()); writes.len()],
            Err(error) if writes.len() == 1 => vec![Err(error)],
            Err(_) => {
                writes.iter().map(|w| self.write_embedded(path, std::slice::from_ref(w))).collect()
            }
        }
    }

    /// Have `write` change a copy of the file, which then takes its place. That
    /// is for files that can be too large to be loaded.
    fn write_to_copy(
        &self,
        path: &Path,
        writes: &[TagWrite],
        possible: impl Fn(&TagWrite) -> bool,
        write: impl Fn(&Path, &[TagWrite]) -> Result<(), String>,
    ) -> Vec<Result<(), String>> {
        let all: Vec<TagWrite> = writes.iter().filter(|w| possible(w)).cloned().collect();
        let rewrite = || {
            let target = fs::canonicalize(path).map_err(|e| describe(path, &e))?;
            let temp = TempFile::beside(&target);
            // Without the permissions, which could forbid changing it. Takes no
            // time and space where the file system can share the contents.
            let copy = || {
                let mut new = fs::File::create(&temp.0)?;
                io::copy(&mut fs::File::open(&target)?, &mut new)
            };
            copy().map_err(|e| describe(path, &e))?;
            write(&temp.0, &all)?;
            let (before, after) = (self.extract(&target)?, self.extract(&temp.0)?);
            if let Some(lost) = all.iter().find(|w| !took_effect(w, &before, &after)) {
                return Err(no_room(lost));
            }
            keep_time(&target, &temp.0)
                .and_then(|()| temp.replace(&target))
                .map_err(|e| describe(path, &e))
        };
        let outcome = if all.is_empty() { Ok(()) } else { rewrite() };
        let result = |w: &TagWrite| if possible(w) { outcome.clone() } else { Err(no_room(w)) };
        writes.iter().map(result).collect()
    }

    /// Rewrite `path` with the new tags. The new version is completed next to
    /// the original before it takes its place, so a failure at any point
    /// leaves the original as it was.
    fn write_embedded(&self, path: &Path, writes: &[TagWrite]) -> Result<(), String> {
        // Edit what a symlink points to rather than replacing the link.
        let target = fs::canonicalize(path).map_err(|e| describe(path, &e))?;
        let (temp, first) = (TempFile::beside(&target), TempFile::named(&target, "id3-"));
        let pages = pages::format(&target);
        let writes = &pages::with_twins(pages, writes)[..];
        if pages.is_some_and(|format| format.is_signed(&target)) {
            return Err(SIGNED.into());
        }

        let (ours, others): (Vec<&TagWrite>, Vec<&TagWrite>) =
            writes.iter().partition(|w| music::is_ours(w));
        let mut changed = false;
        let in_id3 = writes.iter().any(|w| w.namespace == "ID3");
        if in_id3 {
            let file = fs::read(&target).map_err(|e| describe(path, &e))?;
            if !ours.is_empty() || id3::is_unsynchronised(&file) {
                let new = id3::write(&file, &ours)?;
                fs::write(&first.0, new).map_err(|e| describe(path, &e))?;
                changed = true;
            }
        }
        let movie = mp4::Movie::read(&target)?;
        if let Some(movie) = &movie {
            fs::write(&first.0, movie.without_video()?).map_err(|e| describe(path, &e))?;
        }
        let source = if changed || movie.is_some() { &first.0 } else { &target };
        if !others.is_empty() && self.write_tags(source, &temp.0, &others)? {
            changed = true;
            if let Some(movie) = movie {
                let parts = fs::read(&temp.0).map_err(|e| describe(path, &e))?;
                movie.merge(&parts, &target, &temp.0)?;
            }
        } else if changed {
            fs::rename(&first.0, &temp.0).map_err(|e| describe(path, &e))?;
        }
        // Tags that a format has no room for are skipped without a warning.
        let before = self.extract(&target).unwrap_or_default();
        let after = if changed { self.extract(&temp.0)? } else { before.clone() };
        if let Some(lost) = writes.iter().find(|w| !took_effect(w, &before, &after)) {
            return Err(no_room(lost));
        }
        if !changed {
            return Ok(());
        }
        // A picture or song itself is the same as before, and often sorted by
        // its date. Documents get a new one from every program.
        let keep = if pages.is_some() { Ok(()) } else { keep_time(&target, &temp.0) };
        keep.and_then(|()| temp.replace(&target)).map_err(|e| describe(path, &e))
    }

    /// Have ExifTool write a changed copy of `from`. Returns whether there was
    /// anything to change; if not there may be no copy.
    fn write_tags(&self, from: &Path, to: &Path, writes: &[&TagWrite]) -> Result<bool, String> {
        let (written, warnings) = self.with_engine(|engine| {
            for write in writes {
                let tag = format!("{}:{}", write.namespace, write.key);
                match music::stored(write) {
                    Some(value) if write.is_list && write.namespace != "Vorbis" => {
                        for item in split_tags(&value) {
                            engine.set_new_value(&tag, Some(item));
                        }
                    }
                    value => engine.set_new_value(&tag, value.as_deref()),
                }
            }
            (engine.write_info(from, to), engine.write_warnings())
        });
        let changed = written.map_err(|e| e.to_string())?;
        match warnings.into_iter().find(|w| !w.starts_with("[minor]")) {
            Some(warning) => Err(warning),
            None if changed > 0 => Ok(true),
            // Removing the year from a tag of version 2.4 isn't counted.
            None if writes.iter().any(|w| w.namespace == "ID3") => {
                Ok(to.is_file() && fs::read(from).ok() != fs::read(to).ok())
            }
            None => Ok(false),
        }
    }
}

const SIGNED: &str = "The document is signed, and changing it would break the signature";

fn no_room(write: &TagWrite) -> String {
    format!(
        "{}:{} cannot be changed in this kind of file; a user:{} column can describe any file",
        write.namespace,
        write.key,
        write.key.to_lowercase()
    )
}

fn write_document(path: &Path, writes: &[TagWrite]) -> Vec<Result<(), String>> {
    let possible = |w: &TagWrite| w.namespace == "XMP" && documents::has_room(path, &w.key);
    let all: Vec<TagWrite> = writes.iter().filter(|w| possible(w)).cloned().collect();
    let outcome = if all.is_empty() { Ok(()) } else { rewrite_document(path, &all) };
    let result = |w: &TagWrite| if possible(w) { outcome.clone() } else { Err(no_room(w)) };
    writes.iter().map(result).collect()
}

/// As with any program that saves a document, its time of modification changes.
fn rewrite_document(path: &Path, writes: &[TagWrite]) -> Result<(), String> {
    let target = fs::canonicalize(path).map_err(|e| describe(path, &e))?;
    if let Some(lock) = lock_file(&target) {
        return Err(format!(
            "The document is open in another program. Close it first, or if it isn't open, \
             delete {}",
            lock.display()
        ));
    }
    let temp = TempFile::beside(&target);
    documents::write(&target, &temp.0, writes)?;
    let after = documents::read(&temp.0).ok_or("The new version of the document is damaged")?;
    for write in writes {
        let found = after.iter().any(|t| t.key == write.key);
        if found != write.value.as_ref().is_some_and(|v| !v.trim().is_empty()) {
            return Err(format!("{} could not be written to the document", write.key));
        }
    }
    temp.replace(&target).map_err(|e| describe(path, &e))
}

/// The text itself changes, and so does its time of modification.
fn write_front_matter(path: &Path, writes: &[TagWrite]) -> Vec<Result<(), String>> {
    let possible = |w: &TagWrite| match w.namespace.as_str() {
        "XMP" => front_matter::is_key(&w.key),
        namespace => namespace == front_matter::NAMESPACE,
    };
    let all: Vec<TagWrite> = writes.iter().filter(|w| possible(w)).cloned().collect();
    let rewrite = || {
        let target = fs::canonicalize(path).map_err(|e| describe(path, &e))?;
        let temp = TempFile::beside(&target);
        front_matter::write(&target, &temp.0, &all)?;
        temp.replace(&target).map_err(|e| describe(path, &e))
    };
    let outcome = if all.is_empty() { Ok(()) } else { rewrite() };
    let result = |w: &TagWrite| if possible(w) { outcome.clone() } else { Err(no_room(w)) };
    writes.iter().map(result).collect()
}

/// What LibreOffice or Microsoft Office leave next to a document while it is
/// open. Saving it there would undo our changes.
fn lock_file(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    // Word replaces the start of longer names.
    let cut: String = name.chars().skip(2).collect();
    [format!(".~lock.{name}#"), format!("~${name}"), format!("~${cut}")]
        .into_iter()
        .map(|lock| path.with_file_name(lock))
        .find(|lock| lock.exists())
}

/// A tag of an office document that isn't one of its [`documents::KEYS`],
/// under a name that can't be confused with them.
fn other_property(mut tag: Tag, path: &Path) -> Option<Tag> {
    if !matches!(tag.namespace.as_str(), "XMP" | "XML") {
        return Some(tag);
    }
    match tag.key.as_str() {
        "Title" | "Description" | "Initial-creator" | "Keyword" | "Keywords" => return None,
        "Creator" | "Subject" if documents::is_book(path) => return None,
        // In OpenDocument; the other format has the author here.
        "Creator" => tag.key = "LastSavedBy".into(),
        "Subject" => tag.key = "Topic".into(),
        _ => {}
    }
    Some(tag)
}

fn keep_time(from: &Path, to: &Path) -> io::Result<()> {
    let modified = fs::metadata(from)?.modified()?;
    fs::File::options().write(true).open(to)?.set_modified(modified)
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

impl TempFile {
    fn beside(target: &Path) -> Self {
        Self::named(target, "")
    }

    fn named(target: &Path, prefix: &str) -> Self {
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let temp = target.with_file_name(format!(".nomen-{prefix}{}-{name}", std::process::id()));
        // Left over from a crash, if it exists at all.
        let _ = fs::remove_file(&temp);
        Self(temp)
    }

    /// Take the place of `target`, with its attributes and permissions.
    fn replace(&self, target: &Path) -> io::Result<()> {
        copy_xattrs(target, &self.0)?;
        fs::set_permissions(&self.0, fs::metadata(target)?.permissions())?;
        fs::rename(&self.0, target)
    }
}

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
            "There is no room for this in the file, and the filesystem does not support extended \
             attributes"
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
    fn music_has_ratings_and_keywords() {
        let mut flac = b"fLaC\x80\0\0\x22\x10\0\x10\0\0\0\0\0\0\0\x0a\xc4\x40\xf0\0\0\0\0".to_vec();
        flac.resize(42, 0);
        let (dir, mp3) = fixture("audio.mp3");
        let path = dir.path().join("song.flac");
        fs::write(&path, flac).unwrap();
        for (path, namespace) in [(&mp3, "ID3"), (&path, "Vorbis")] {
            let (rating, keywords) =
                (format!("{namespace}:Rating"), format!("{namespace}:Keywords"));
            for (stars, words) in [("4", "sea, sün"), ("2", "sky"), ("", "")] {
                // At once with one that is written in another way.
                let title = set(&format!("{namespace}:Title"), "T");
                let writes = [set(&rating, stars), set(&keywords, words), title];
                let results = Metadata::default().write(path, WriteDest::Embedded, &writes);
                assert_eq!(results, [Ok(()), Ok(()), Ok(())], "{namespace} {stars}");
                assert_eq!(get(path, &rating).unwrap_or_default(), stars);
                assert_eq!(get(path, &keywords).unwrap_or_default(), words);
                assert_eq!(get(path, &format!("{namespace}:Title")).as_deref(), Some("T"));
            }
        }
        assert_eq!(files_in(&dir), 2, "temporary files were left behind");
    }

    #[test]
    fn the_year_is_found_in_every_version_of_id3() {
        let (_dir, path) = fixture("audio.mp3");
        for version in [3, 4] {
            let date = b"\x001999-05-06";
            let name = if version == 3 { b"TYER" } else { b"TDRC" };
            let date = if version == 3 { &date[..5] } else { &date[..] };
            let size = u8::try_from(date.len()).unwrap();
            let head = [b"ID3".as_slice(), &[version, 0, 0, 0, 0, 0, size + 10]].concat();
            let tag = [&head, &name[..], &[0, 0, 0, size, 0, 0], date, b"\xff\xfb\x90\0"].concat();
            fs::write(&path, [tag, vec![0; 413]].concat()).unwrap();
            assert_eq!(get(&path, "ID3:Year").as_deref(), Some("1999"), "2.{version}");
            for year in ["2001", ""] {
                let result =
                    Metadata::default().write(&path, WriteDest::Embedded, &[set("ID3:Year", year)]);
                assert_eq!(result, [Ok(())], "2.{version}");
                assert_eq!(get(&path, "ID3:Year").unwrap_or_default(), year, "2.{version}");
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
