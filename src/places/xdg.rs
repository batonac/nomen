//! Linux and the like. The standard folders are in `user-dirs.dirs`. Pins are
//! in the bookmarks that GTK's file dialogs, Nautilus, Nemo and Thunar share,
//! or, on KDE, in the places of Dolphin. Drives are in the table of mounts.
//!
//! Merely looking at a folder can mount it, when it is set up to be mounted on
//! use, or hang, when it is on a server that is gone. Hence nothing here
//! touches a path on such a file system: it is assumed to exist.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

use super::{Group, Kind, Place};
use crate::preview::file_uri;

#[cfg(not(any(windows, target_os = "macos")))]
const MOUNTS: &str = "/proc/self/mountinfo";
/// Where drives are mounted by desktops and administrators.
const DRIVES: [&str; 3] = ["/run/media", "/media", "/mnt"];
const NEW_KDE: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE xbel>\n\
    <xbel xmlns:bookmark=\"http://www.freedesktop.org/standards/desktop-bookmarks\">\n</xbel>\n";
const REMOTE: [&str; 11] =
    ["nfs", "nfs4", "cifs", "smb3", "smbfs", "9p", "afs", "ceph", "davfs", "glusterfs", "autofs"];

pub struct Xdg {
    pub home: PathBuf,
    pub config: PathBuf,
    pub data: PathBuf,
    /// A file like `/proc/self/mountinfo`.
    pub mounts: PathBuf,
    pub kde: bool,
}

impl Xdg {
    #[cfg(not(any(windows, target_os = "macos")))]
    pub(super) fn detect() -> Self {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        let home = dirs::home_dir().unwrap_or_else(|| "/".into());
        Self {
            config: dirs::config_dir().unwrap_or_else(|| home.join(".config")),
            data: dirs::data_dir().unwrap_or_else(|| home.join(".local/share")),
            home,
            mounts: MOUNTS.into(),
            kde: desktop.split(':').any(|d| d.eq_ignore_ascii_case("KDE")),
        }
    }

    fn pins(&self) -> Pins {
        if self.kde {
            Pins { file: self.data.join("user-places.xbel"), xml: true }
        } else {
            Pins { file: self.config.join("gtk-3.0/bookmarks"), xml: false }
        }
    }

    /// The folders with the files that all this is read from.
    pub(super) fn folders(&self) -> Vec<PathBuf> {
        let pins = self.pins().file;
        let mut folders = vec![self.config.clone()];
        folders.extend(pins.parent().map(Path::to_owned));
        // Where the real file is, if it is managed elsewhere and linked to.
        folders.extend(fs::canonicalize(&pins).ok().and_then(|p| Some(p.parent()?.to_owned())));
        folders.sort_unstable();
        folders.dedup();
        folders
    }

    pub(super) fn load(&self) -> Vec<Place> {
        let mounts = Mounts::parse(&fs::read_to_string(&self.mounts).unwrap_or_default());
        let standard = self.standard_folders();
        let kinds: HashMap<&Path, Kind> = standard.iter().map(|(p, k)| (p.as_path(), *k)).collect();

        let mut places = Vec::new();
        for (path, kind) in &standard {
            if mounts.may_exist(path) {
                let name = (*kind == Kind::Home).then_some("Home");
                places.extend(Place::new(path, name, *kind, Group::Favorites));
            }
        }
        for pin in self.pins().read() {
            // One of the standard folders, which are there already.
            if kinds.contains_key(pin.path.as_path()) || !mounts.may_exist(&pin.path) {
                continue;
            }
            let kind = mounts.drive(&pin.path).map_or(Kind::Folder, Mount::kind);
            let place = Place::new(&pin.path, pin.name.as_deref(), kind, Group::Favorites);
            places.extend(place.map(|p| Place { pinned: true, ..p }));
        }
        let root = Path::new("/");
        places.extend(Place::new(root, Some("File System"), Kind::Computer, Group::Locations));
        let drives = mounts.drives.iter();
        places
            .extend(drives.filter_map(|m| Place::new(&m.point, None, m.kind(), Group::Locations)));
        places
    }

    /// Home, and the folders in `user-dirs.dirs` that are in use: those that
    /// are not are set to the home folder.
    fn standard_folders(&self) -> Vec<(PathBuf, Kind)> {
        let text = fs::read_to_string(self.config.join("user-dirs.dirs")).unwrap_or_default();
        let folders: HashMap<_, _> = text
            .lines()
            .filter_map(|line| {
                let (name, value) = line.trim().split_once('=')?;
                let value = value.trim().trim_matches('"').replace('\\', "");
                let path = match value.strip_prefix("$HOME") {
                    Some(rest) => self.home.join(rest.trim_start_matches('/')),
                    None => value.into(),
                };
                // Without any slash at the end.
                Some((name.trim(), path.components().collect::<PathBuf>()))
            })
            .collect();
        let mut standard = vec![(self.home.clone(), Kind::Home)];
        // Like other file managers, without Public and Templates.
        for (name, kind) in [
            ("XDG_DESKTOP_DIR", Kind::Desktop),
            ("XDG_DOCUMENTS_DIR", Kind::Documents),
            ("XDG_DOWNLOAD_DIR", Kind::Downloads),
            ("XDG_MUSIC_DIR", Kind::Music),
            ("XDG_PICTURES_DIR", Kind::Pictures),
            ("XDG_VIDEOS_DIR", Kind::Videos),
            ("XDG_PROJECTS_DIR", Kind::Folder),
        ] {
            if let Some(path) = folders.get(name)
                && path.is_absolute()
                && standard.iter().all(|(p, _)| p != path)
            {
                standard.push((path.clone(), kind));
            }
        }
        standard
    }

    // ─── Changing the pins ──────────────────────────────────────────────────

    pub(super) fn pin(&self, folder: &Path) -> Result<(), String> {
        if self.standard_folders().iter().any(|(path, _)| path == folder) {
            return Ok(());
        }
        self.pins().edit(|pins, text| pins.add(text, folder))
    }

    pub(super) fn unpin(&self, folder: &Path) -> Result<(), String> {
        self.pins().edit(|pins, text| pins.remove(text, folder))
    }

    pub(super) fn move_pin(&self, folder: &Path, before: Option<&Path>) -> Result<(), String> {
        self.pins().edit(|pins, text| pins.relocate(text, folder, before))
    }

    /// Notice drives coming and going.
    pub(super) fn watch_drives(
        &self,
        changed: impl Fn() + Send + 'static,
    ) -> Option<tokio::task::JoinHandle<()>> {
        #[cfg(target_os = "linux")]
        {
            use tokio::io::Interest;
            use tokio::io::unix::AsyncFd;

            // The kernel marks the table as urgent when it changes. Ordinary
            // files can't be waited for, and never change like that.
            let table = fs::File::open(&self.mounts).ok()?;
            // SAFETY: a file returns the same open descriptor until dropped.
            let table =
                unsafe { AsyncFd::register_with_interest(table, Interest::PRIORITY) }.ok()?;
            Some(tokio::spawn(async move {
                while let Ok(mut ready) = table.ready(Interest::PRIORITY).await {
                    ready.clear_ready();
                    changed();
                    // Mounting one drive can take several changes.
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
            }))
        }
        #[cfg(not(target_os = "linux"))]
        {
            drop(changed);
            None
        }
    }
}

// ─── Pins ───────────────────────────────────────────────────────────────────

struct Pin {
    path: PathBuf,
    name: Option<String>,
    /// The part of the file that it is described by.
    range: Range<usize>,
}

/// A file of pins. Changes leave everything else in it as it is, such as
/// servers, which Nomen can't open.
struct Pins {
    file: PathBuf,
    /// KDE's format rather than GTK's.
    xml: bool,
}

impl Pins {
    fn read(&self) -> Vec<Pin> {
        fs::read_to_string(&self.file).ok().and_then(|text| self.parse(&text)).unwrap_or_default()
    }

    fn parse(&self, text: &str) -> Option<Vec<Pin>> {
        if self.xml {
            return parse_kde(text);
        }
        let mut start = 0;
        let lines = text.split_inclusive('\n').filter_map(|line| {
            let range = start..start + line.len();
            start = range.end;
            let (uri, name) = match line.trim_end().split_once(' ') {
                Some((uri, name)) => (uri, Some(name.to_owned())),
                None => (line.trim_end(), None),
            };
            Some(Pin { path: file_path(uri)?, name, range })
        });
        Some(lines.collect())
    }

    fn add(&self, text: &str, folder: &Path) -> Option<String> {
        if self.parse(text)?.iter().any(|p| p.path == folder) {
            return Some(text.to_owned());
        }
        let uri = file_uri(folder);
        if !self.xml {
            let separator = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
            return Some(format!("{text}{separator}{uri}\n"));
        }
        let name = folder.file_name().unwrap_or(folder.as_os_str()).to_string_lossy();
        // Only where the prefix is known, or the file would be broken.
        let icon = if text.contains("xmlns:bookmark=") {
            "  <info>\n   <metadata owner=\"http://freedesktop.org\">\n    \
             <bookmark:icon name=\"inode-directory\"/>\n   </metadata>\n  </info>\n"
        } else {
            ""
        };
        let (uri, name) = (escape(&uri), escape(&name));
        let pin =
            format!(" <bookmark href=\"{uri}\">\n  <title>{name}</title>\n{icon} </bookmark>\n");
        let end = text.rfind("</xbel>")?;
        Some(format!("{}{pin}{}", &text[..end], &text[end..]))
    }

    fn remove(&self, text: &str, folder: &Path) -> Option<String> {
        let mut result = text.to_owned();
        for pin in self.parse(text)?.into_iter().rev().filter(|p| p.path == folder) {
            result.replace_range(pin.range, "");
        }
        Some(result)
    }

    fn relocate(&self, text: &str, folder: &Path, before: Option<&Path>) -> Option<String> {
        let pins = self.parse(text)?;
        let moved = pins.iter().find(|p| p.path == folder)?.range.clone();
        let target = match before {
            Some(before) => pins.iter().find(|p| p.path == before)?.range.start,
            None => pins.last()?.range.end,
        };
        if (moved.start..=moved.end).contains(&target) {
            return Some(text.to_owned());
        }
        let mut pin = text[moved.clone()].to_owned();
        let mut rest = text.to_owned();
        rest.replace_range(moved.clone(), "");
        let mut target = if target > moved.start { target - moved.len() } else { target };
        // The last line may lack its end.
        if !self.xml && !pin.ends_with('\n') {
            pin.push('\n');
        }
        if !self.xml && target > 0 && !rest[..target].ends_with('\n') {
            rest.insert(target, '\n');
            target += 1;
        }
        rest.insert_str(target, &pin);
        Some(rest)
    }

    fn edit(&self, change: impl Fn(&Self, &str) -> Option<String>) -> Result<(), String> {
        let fail = |e: &dyn std::fmt::Display| format!("{}: {e}", self.file.display());
        // The file may be a link to where it is really kept.
        let file = fs::canonicalize(&self.file).unwrap_or_else(|_| self.file.clone());
        let old = match fs::read_to_string(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.xml {
                    NEW_KDE.into()
                } else {
                    String::new()
                }
            }
            Err(e) => return Err(fail(&e)),
        };
        let new = change(self, &old).ok_or_else(|| fail(&"this file could not be understood"))?;
        if new == old {
            return Ok(());
        }
        // Replaced in one go, so that nobody reads half of it.
        let folder = file.parent().unwrap_or(Path::new("/"));
        let write = || {
            fs::create_dir_all(folder)?;
            let mut temp = tempfile::NamedTempFile::new_in(folder)?;
            temp.write_all(new.as_bytes())?;
            if let Ok(meta) = fs::metadata(&file) {
                temp.as_file().set_permissions(meta.permissions())?;
            }
            temp.as_file().sync_all()?;
            temp.persist(&file)?;
            Ok::<_, std::io::Error>(())
        };
        write().map_err(|e| fail(&e))
    }
}

fn parse_kde(text: &str) -> Option<Vec<Pin>> {
    let options = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    let document = roxmltree::Document::parse_with_options(text, options).ok()?;
    let pins = document.descendants().filter(|n| n.has_tag_name("bookmark")).filter_map(|node| {
        let hidden = node
            .descendants()
            .any(|n| n.tag_name().name() == "IsHidden" && n.text() == Some("true"));
        let path = file_path(node.attribute("href")?).filter(|_| !hidden)?;
        let title = node.children().find(|n| n.has_tag_name("title"));
        // With the line that it is on.
        let mut range = node.range();
        range.start = text[..range.start].trim_end_matches([' ', '\t']).len();
        if text[range.end..].starts_with('\n') {
            range.end += 1;
        }
        Some(Pin { path, name: title.and_then(|t| t.text()).map(str::to_owned), range })
    });
    Some(pins.collect())
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// The path in a `file:` URI of this computer.
fn file_path(uri: &str) -> Option<PathBuf> {
    let path = uri.strip_prefix("file://")?;
    let path = path.strip_prefix("localhost").unwrap_or(path);
    let path = percent_encoding::percent_decode_str(path).decode_utf8().ok()?;
    // Without any slash at the end.
    path.starts_with('/').then(|| Path::new(path.as_ref()).components().collect())
}

// ─── Drives ─────────────────────────────────────────────────────────────────

struct Mount {
    point: PathBuf,
    /// Whether it is on a server, or may be.
    remote: bool,
}

impl Mount {
    fn kind(&self) -> Kind {
        if self.remote { Kind::Network } else { Kind::Drive }
    }
}

#[derive(Default)]
struct Mounts {
    all: Vec<Mount>,
    drives: Vec<Mount>,
}

impl Mounts {
    fn parse(table: &str) -> Self {
        let mut all: Vec<Mount> = Vec::new();
        let mut drives = Vec::new();
        for line in table.lines() {
            // See proc_pid_mountinfo(5).
            let Some((left, right)) = line.split_once(" - ") else { continue };
            let (Some(point), Some(kind)) = (left.split(' ').nth(4), right.split(' ').next())
            else {
                continue;
            };
            let point = PathBuf::from(unescape(point));
            let remote = REMOTE.contains(&kind) || kind.starts_with("fuse.");
            let in_place = DRIVES.iter().any(|d| point.starts_with(d) && point != Path::new(d));
            let is_drive = in_place
                || (remote
                    && kind != "autofs"
                    && !["/proc", "/sys", "/dev", "/run", "/tmp"]
                        .iter()
                        .any(|d| point.starts_with(d)));
            // What is mounted on use is mounted on top of a placeholder.
            let remote = remote || all.iter().any(|m| m.point == point && m.remote);
            if is_drive {
                drives.retain(|m: &Mount| m.point != point);
                drives.push(Mount { point: point.clone(), remote });
            }
            all.push(Mount { point, remote });
        }
        drives.sort_by_cached_key(|m| m.point.to_string_lossy().to_lowercase());
        Self { all, drives }
    }

    fn drive(&self, path: &Path) -> Option<&Mount> {
        self.drives.iter().find(|m| m.point == path)
    }

    /// Whether looking at a path can take long or have side effects.
    fn is_remote(&self, path: &Path) -> bool {
        let under = self.all.iter().filter(|m| path.starts_with(&m.point));
        // Of several mounted in one place, the last one counts.
        under.max_by_key(|m| m.point.components().count()).is_some_and(|m| m.remote)
    }

    /// Whether there is a folder, if that can be told without touching any
    /// remote file system.
    fn may_exist(&self, path: &Path) -> bool {
        if self.is_remote(path) {
            return true;
        }
        let mut so_far = PathBuf::new();
        for part in path.components() {
            so_far.push(part);
            if part == Component::RootDir {
                continue;
            }
            match fs::symlink_metadata(&so_far) {
                // It could lead anywhere.
                Ok(meta) if meta.is_symlink() => return true,
                Ok(meta) if meta.is_dir() => {}
                _ => return false,
            }
        }
        true
    }
}

/// Undo the octal escapes of spaces and the like.
fn unescape(text: &str) -> String {
    let mut out = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        let code = (byte == b'\\').then(|| after.get(..3)).flatten();
        let code = code.and_then(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 8).ok());
        out.push(code.unwrap_or(byte));
        rest = if code.is_some() { &after[3..] } else { after };
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    const GTK: &str = "file:///home/me/Downloads\nsftp://server/ A server\n\
                       file:///home/me/Some%20Work Work\nfile:///run/media/me/Far/Away";
    const KDE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE xbel>
<xbel xmlns:bookmark="http://www.freedesktop.org/standards/desktop-bookmarks">
 <bookmark href="remote:/">
  <title>Network</title>
 </bookmark>
 <bookmark href="file:///home/me/a%20&amp;%20b">
  <title>A &amp; B</title>
 </bookmark>
 <bookmark href="file:///home/me/old">
  <title>Old</title>
  <info><metadata owner="http://www.kde.org"><IsHidden>true</IsHidden></metadata></info>
 </bookmark>
 <bookmark href="file:///home/me/c">
  <title>C</title>
 </bookmark>
</xbel>
"#;
    const MOUNTS: &str = "\
1 0 0:1 / / rw - btrfs /dev/sda rw
2 1 0:2 / /proc rw - proc proc rw
3 1 0:3 / /run/media/me/Far rw shared:1 - autofs systemd-1 rw
4 3 0:4 / /run/media/me/Far rw - cifs //server/far rw
5 1 0:5 / /run/media/me/USB\\040Stick rw - vfat /dev/sdb1 rw
6 1 0:6 / /run/user/1000/gvfs rw - fuse.gvfsd-fuse gvfsd rw
7 1 0:7 / /home/me/cloud rw - fuse.rclone cloud: rw
";

    fn names(pins: &Pins, text: &str) -> Vec<String> {
        let name = |p: Pin| p.path.file_name().unwrap().to_str().unwrap().to_owned();
        pins.parse(text).unwrap().into_iter().map(name).collect()
    }

    #[test]
    fn both_kinds_of_pins_can_be_changed() {
        let home = Path::new("/home/me");
        for (xml, text) in [(false, GTK), (true, KDE)] {
            let pins = Pins { file: PathBuf::new(), xml };
            let before = names(&pins, text);
            let first = pins.parse(text).unwrap().remove(0).path;
            let other = if xml { "remote:/" } else { "sftp://server/ A server\n" };

            let added = pins.add(text, &home.join("x & <y>")).unwrap();
            assert_eq!(names(&pins, &added), [before.clone(), vec!["x & <y>".into()]].concat());
            assert_eq!(pins.add(&added, &home.join("x & <y>")).unwrap(), added, "only once");
            assert_eq!(names(&pins, &pins.remove(&added, &first).unwrap())[0], before[1]);

            let last = pins.relocate(&added, &first, None).unwrap();
            assert_eq!(names(&pins, &last).last(), Some(&before[0]));
            let back = pins.relocate(&last, &first, Some(&pins.parse(&last).unwrap()[0].path));
            assert_eq!(names(&pins, &back.unwrap()), names(&pins, &added));
            // Only the last line of GTK's file, which had no end.
            let removed = pins.remove(&added, &home.join("x & <y>")).unwrap();
            assert_eq!(removed.trim_end(), text.trim_end());
            assert!(last.contains(other));

            // The very last one, to the front.
            let end = pins.parse(text).unwrap().pop().unwrap().path;
            let front = pins.relocate(text, &end, Some(&first)).unwrap();
            assert_eq!(names(&pins, &front)[0], *before.last().unwrap());
            assert_eq!(names(&pins, &front).len(), before.len());
        }
        let broken = Pins { file: PathBuf::new(), xml: true };
        assert_eq!(broken.add("<xbel>", home), None);
    }

    #[test]
    fn drives_are_told_from_other_mounts() {
        let mounts = Mounts::parse(MOUNTS);
        let drives: Vec<_> =
            mounts.drives.iter().map(|m| (m.point.to_str().unwrap(), m.remote)).collect();
        assert_eq!(
            drives,
            [
                ("/home/me/cloud", true),
                ("/run/media/me/Far", true),
                ("/run/media/me/USB Stick", false)
            ]
        );
        assert!(mounts.may_exist(Path::new("/run/media/me/Far/anything")), "must not be tried");
        assert!(!mounts.may_exist(Path::new("/run/media/me/USB Stick/anything")));
    }

    #[test]
    fn places_are_read_and_changed() {
        let dir = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(dir.path()).unwrap();
        for folder in ["Desktop", "Downloads", "Work", "config/gtk-3.0"] {
            fs::create_dir_all(home.join(folder)).unwrap();
        }
        let xdg = Xdg {
            config: home.join("config"),
            data: home.join("data"),
            mounts: home.join("mounts"),
            home: home.clone(),
            kde: false,
        };
        fs::write(&xdg.mounts, MOUNTS).unwrap();
        let dirs = "# Written by a tool\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\n\
                    XDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\nXDG_MUSIC_DIR=\"$HOME/\"\n\
                    XDG_VIDEOS_DIR=\"$HOME/Gone\"\n";
        fs::write(home.join("config/user-dirs.dirs"), dirs).unwrap();
        let bookmarks = home.join("config/gtk-3.0/bookmarks");
        let uri = |name: &str| file_uri(&home.join(name));
        let text = format!("{} Mine\n{}\n{}\n", uri("Work"), uri("Downloads"), uri("Gone"));
        fs::write(&bookmarks, text).unwrap();

        let show = |xdg: &Xdg| {
            let places = xdg.load();
            places.iter().map(|p| (p.name.clone(), p.kind, p.pinned)).collect::<Vec<_>>()
        };
        let mut expected = vec![
            ("Home".to_owned(), Kind::Home, false),
            ("Desktop".to_owned(), Kind::Desktop, false),
            ("Downloads".to_owned(), Kind::Downloads, false),
            ("Mine".to_owned(), Kind::Folder, true),
            ("File System".to_owned(), Kind::Computer, false),
            ("cloud".to_owned(), Kind::Network, false),
            ("Far".to_owned(), Kind::Network, false),
            ("USB Stick".to_owned(), Kind::Drive, false),
        ];
        assert_eq!(show(&xdg), expected);

        let far = "/run/media/me/Far";
        xdg.pin(Path::new(far)).unwrap();
        xdg.pin(&home.join("Desktop")).unwrap();
        let added: Vec<_> = xdg.load().into_iter().filter(|p| p.pinned).collect();
        let added: HashSet<_> = added.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(added, HashSet::from([home.join("Work").to_str().unwrap(), far]));
        xdg.unpin(&home.join("Work")).unwrap();
        xdg.unpin(Path::new(far)).unwrap();
        expected.remove(3);
        assert_eq!(show(&xdg), expected);
        assert_eq!(
            fs::read_to_string(bookmarks).unwrap(),
            format!("{}\n{}\n", uri("Downloads"), uri("Gone"))
        );

        // The first pin of all, on the other desktop.
        let kde = Xdg { kde: true, ..xdg };
        kde.pin(&home.join("Work")).unwrap();
        expected.insert(3, ("Work".to_owned(), Kind::Folder, true));
        assert_eq!(show(&kde), expected);
    }
}
