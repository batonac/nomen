//! What the specifications of freedesktop.org have in common: where programs
//! are installed, the format of their files, and the types of files.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const FOLDER: &str = "inode/directory";
pub const TEXT: &str = "text/plain";
pub const ANYTHING: &str = "application/octet-stream";

/// Where programs install their data, the user's own first.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn data_dirs() -> Vec<PathBuf> {
    dirs_in("XDG_DATA_DIRS", dirs::data_dir(), "/usr/local/share:/usr/share")
}

/// Where settings are, the user's own first.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn config_dirs() -> Vec<PathBuf> {
    dirs_in("XDG_CONFIG_DIRS", dirs::config_dir(), "/etc/xdg")
}

#[cfg(not(any(windows, target_os = "macos")))]
fn dirs_in(variable: &str, own: Option<PathBuf>, fallback: &str) -> Vec<PathBuf> {
    let system = std::env::var_os(variable).filter(|dirs| !dirs.is_empty());
    let system = system.unwrap_or_else(|| fallback.into());
    let mut dirs: Vec<PathBuf> = Vec::new();
    for dir in own.into_iter().chain(std::env::split_paths(&system)) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The keys and values below a heading such as `[Desktop Entry]`.
pub fn section<'a>(text: &'a str, name: &str) -> HashMap<&'a str, &'a str> {
    let lines = text.lines().map(str::trim);
    lines
        .skip_while(|l| l.strip_prefix('[').and_then(|l| l.strip_suffix(']')) != Some(name))
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(key, value)| (key.trim(), value.trim()))
        .collect()
}

pub fn find_program(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        return Some(PathBuf::from(name)).filter(|p| p.is_file());
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|p| p.is_file())
}

/// Replace a file in one go, so that nobody reads half of it. It may be a link
/// to where it is really kept.
pub fn replace_file(file: &Path, text: &str) -> std::io::Result<()> {
    let file = fs::canonicalize(file).unwrap_or_else(|_| file.to_owned());
    let folder = file.parent().unwrap_or(Path::new("/"));
    fs::create_dir_all(folder)?;
    let mut temp = tempfile::NamedTempFile::new_in(folder)?;
    temp.write_all(text.as_bytes())?;
    if let Ok(meta) = fs::metadata(&file) {
        temp.as_file().set_permissions(meta.permissions())?;
    }
    temp.as_file().sync_all()?;
    temp.persist(&file)?;
    Ok(())
}

/// The types of files that are known, from the shared MIME database.
#[derive(Default)]
pub struct Types {
    extensions: HashMap<String, Vec<Glob>>,
    /// Files whose whole name says what they are, such as `Makefile`.
    names: HashMap<String, Vec<Glob>>,
    /// The proper name of types that have several.
    aliases: HashMap<String, String>,
    /// What else a file of a type is, such as plain text.
    parents: HashMap<String, Vec<String>>,
}

struct Glob {
    weight: u32,
    kind: String,
    /// The only way to write it, if that matters.
    exact: Option<String>,
}

impl Types {
    pub fn read(dirs: &[PathBuf]) -> Self {
        let mut types = Self::default();
        for dir in dirs {
            let read =
                |name: &str| fs::read_to_string(dir.join("mime").join(name)).unwrap_or_default();
            types.add_aliases(&read("aliases"));
            types.add_globs(&read("globs2"));
            types.add_parents(&read("subclasses"));
        }
        types
    }

    /// Lines such as `application/x-pdf application/pdf`.
    fn add_aliases(&mut self, text: &str) {
        for (alias, name) in text.lines().filter_map(|l| l.split_once(' ')) {
            self.aliases.entry(alias.to_owned()).or_insert_with(|| name.trim().to_owned());
        }
    }

    /// Lines such as `text/markdown text/plain`.
    fn add_parents(&mut self, text: &str) {
        for (kind, parent) in text.lines().filter_map(|l| l.split_once(' ')) {
            let parents = self.parents.entry(kind.to_owned()).or_default();
            if parents.iter().all(|p| p != parent.trim()) {
                parents.push(parent.trim().to_owned());
            }
        }
    }

    /// Lines such as `50:video/mp4:*.mp4`.
    fn add_globs(&mut self, text: &str) {
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let mut parts = line.split(':');
            let (Some(weight), Some(kind), Some(glob)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Ok(weight) = weight.parse() else { continue };
            let (map, name) = match glob.strip_prefix("*.") {
                Some(extension) => (&mut self.extensions, extension),
                None => (&mut self.names, glob),
            };
            if name.contains(['*', '?', '[']) {
                continue;
            }
            let exact = parts.next().is_some_and(|flags| flags.split(',').any(|f| f == "cs"));
            let exact = exact.then(|| name.to_owned());
            let globs = map.entry(name.to_lowercase()).or_default();
            if globs.iter().all(|known| known.kind != kind || known.exact != exact) {
                globs.push(Glob { weight, kind: kind.to_owned(), exact });
                // Stable, so that the user's own stay in front.
                globs.sort_by_key(|g| std::cmp::Reverse(g.weight));
            }
        }
    }

    pub fn proper_name<'a>(&'a self, kind: &'a str) -> &'a str {
        self.aliases.get(kind).map_or(kind, String::as_str)
    }

    /// What a file with this name can be, and how sure that is, best first.
    pub fn for_name(&self, name: &str) -> Vec<(u32, &str)> {
        let lower = name.to_lowercase();
        // The longest known extension counts, as in `.tar.gz`.
        let extensions = name.match_indices('.').map(|(i, _)| &name[i + 1..]);
        let whole = self.names.get(&lower).map(|globs| (globs, name));
        let candidates = whole
            .into_iter()
            .chain(extensions.filter_map(|e| Some((self.extensions.get(&e.to_lowercase())?, e))));
        for (globs, written) in candidates {
            let fits = |g: &&Glob| g.exact.as_deref().is_none_or(|exact| exact == written);
            let found: Vec<_> =
                globs.iter().filter(fits).map(|g| (g.weight, g.kind.as_str())).collect();
            if !found.is_empty() {
                return found;
            }
        }
        Vec::new()
    }

    /// What a file is, which takes reading some of it if its name doesn't say.
    pub fn for_file(&self, path: &Path) -> String {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut found = self.for_name(&name);
        if let Some((best, _)) = found.first().copied() {
            found.retain(|(weight, _)| *weight == best);
        }
        let kind = match found.as_slice() {
            [] => look_into(path).unwrap_or(ANYTHING),
            [(_, one)] => one,
            // For instance, `.ts` is for both TypeScript and video.
            [(_, first), ..] => {
                let text = look_into(path).is_some_and(|kind| self.is_text(kind));
                let fits = found.iter().find(|(_, kind)| self.is_text(kind) == text);
                fits.map_or(*first, |(_, kind)| *kind)
            }
        };
        self.proper_name(kind).to_owned()
    }

    fn is_text(&self, kind: &str) -> bool {
        self.ancestry(kind).iter().any(|k| k == TEXT)
    }

    /// The type itself and the more general ones, closest first.
    pub fn ancestry(&self, kind: &str) -> Vec<String> {
        let mut kinds = vec![self.proper_name(kind).to_owned()];
        let mut i = 0;
        while let Some(kind) = kinds.get(i).cloned() {
            for parent in self.parents.get(&kind).into_iter().flatten() {
                let parent = self.proper_name(parent);
                if kinds.iter().all(|k| k != parent) {
                    kinds.push(parent.to_owned());
                }
            }
            i += 1;
        }
        if kinds[0].starts_with("text/") && kinds.iter().all(|k| k != TEXT) {
            kinds.push(TEXT.to_owned());
        }
        kinds
    }
}

/// Tell the most common types by how a file begins.
fn look_into(path: &Path) -> Option<&'static str> {
    // Reading from a pipe would wait forever.
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut start = Vec::new();
    fs::File::open(path).ok()?.take(4096).read_to_end(&mut start).ok()?;
    if start.starts_with(b"%PDF-") {
        return Some("application/pdf");
    }
    if let Ok(format) = image::guess_format(&start) {
        return Some(format.to_mime_type());
    }
    if start.starts_with(b"#!") {
        return Some("application/x-shellscript");
    }
    let text = match std::str::from_utf8(&start) {
        Ok(_) => true,
        // Cut off in the middle of a character.
        Err(e) => e.error_len().is_none(),
    };
    Some(if text && !start.contains(&0) { TEXT } else { ANYTHING })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types() -> Types {
        let mut types = Types::default();
        types.add_globs(
            "# Comment\n50:text/x-c++src:*.C:cs\n50:text/x-csrc:*.c:cs\n50:text/markdown:*.md\n\
             50:video/mp2t:*.ts\n50:text/vnd.trolltech.linguist:*.ts\n50:application/gzip:*.gz\n\
             50:application/x-compressed-tar:*.tar.gz\n50:text/x-makefile:makefile\n\
             10:text/x-readme:readme*\n50:application/x-pdf:*.pdf\n",
        );
        types.add_aliases("application/x-pdf application/pdf\n");
        types.add_parents("text/markdown text/plain\ntext/x-csrc text/plain\n");
        types
    }

    #[test]
    fn names_tell_what_files_are() {
        let types = types();
        let first = |name: &str| types.for_name(name).first().map(|(_, kind)| *kind);
        assert_eq!(first("a.c"), Some("text/x-csrc"));
        assert_eq!(first("a.C"), Some("text/x-c++src"));
        assert_eq!(first("A.MD"), Some("text/markdown"));
        assert_eq!(first("a.b.tar.gz"), Some("application/x-compressed-tar"));
        assert_eq!(first("a.b.gz"), Some("application/gzip"));
        assert_eq!(first("Makefile"), Some("text/x-makefile"));
        assert_eq!(first("gz"), None);
        assert_eq!(types.ancestry("text/markdown"), ["text/markdown", TEXT]);
        assert_eq!(types.ancestry("text/unheard-of"), ["text/unheard-of", TEXT]);
        assert_eq!(types.ancestry("application/x-pdf"), ["application/pdf"]);
    }

    #[test]
    fn contents_tell_when_names_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let types = types();
        let kind = |name: &str, contents: &[u8]| {
            let file = dir.path().join(name);
            fs::write(&file, contents).unwrap();
            types.for_file(&file)
        };
        assert_eq!(kind("code.ts", b"let a = 1;"), "text/vnd.trolltech.linguist");
        assert_eq!(kind("film.ts", b"G\0\x11\xff"), "video/mp2t");
        assert_eq!(kind("notes", "Grüße".as_bytes()), TEXT);
        assert_eq!(kind("paper", b"%PDF-1.7"), "application/pdf");
        assert_eq!(kind("a.pdf", b""), "application/pdf");
        assert_eq!(kind("script", b"#!/bin/sh"), "application/x-shellscript");
        assert_eq!(kind("data", b"\0\x01"), ANYTHING);
        assert_eq!(types.for_file(&dir.path().join("gone")), ANYTHING);
    }
}
