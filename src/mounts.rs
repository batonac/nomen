//! What is mounted where, and which of it is better not looked at.
//!
//! Merely looking at a folder can mount it, when it is set up to be mounted on
//! use, or hang, when it is on a server that is gone. The system's own table
//! tells which folders these are. It only exists on Linux; elsewhere nothing
//! is known, and everything is looked at.

use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const TABLE: &str = "/proc/self/mountinfo";
/// Where drives are mounted by desktops and administrators.
const DRIVES: [&str; 3] = ["/run/media", "/media", "/mnt"];
const REMOTE: [&str; 11] =
    ["nfs", "nfs4", "cifs", "smb3", "smbfs", "9p", "afs", "ceph", "davfs", "glusterfs", "autofs"];

pub struct Mount {
    pub point: PathBuf,
    /// Whether it is on a server, or may be.
    pub remote: bool,
    /// Whether there is only a placeholder so far.
    on_use: bool,
}

#[derive(Default)]
pub struct Mounts {
    all: Vec<Mount>,
    pub drives: Vec<Mount>,
}

impl Mounts {
    /// As they are now.
    pub fn load() -> Self {
        Self::parse(&fs::read_to_string(TABLE).unwrap_or_default())
    }

    pub fn parse(table: &str) -> Self {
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
            let on_use = kind == "autofs";
            let remote = remote || all.iter().any(|m| m.point == point && m.remote);
            if is_drive {
                drives.retain(|m: &Mount| m.point != point);
                drives.push(Mount { point: point.clone(), remote, on_use });
            }
            all.push(Mount { point, remote, on_use });
        }
        drives.sort_by_cached_key(|m| m.point.to_string_lossy().to_lowercase());
        Self { all, drives }
    }

    pub fn drive(&self, path: &Path) -> Option<&Mount> {
        self.drives.iter().find(|m| m.point == path)
    }

    /// Whether looking at a path can take long or have side effects.
    pub fn is_remote(&self, path: &Path) -> bool {
        let under = self.all.iter().filter(|m| path.starts_with(&m.point));
        // Of several mounted in one place, the last one counts.
        under.max_by_key(|m| m.point.components().count()).is_some_and(|m| m.remote)
    }

    /// Whether a drive is mounted right here that can take long to look at, or
    /// that looking would mount.
    pub fn is_remote_drive(&self, path: &Path) -> bool {
        self.all.iter().rev().find(|m| m.point == path).is_some_and(|m| m.remote)
    }

    /// Whether anything is mounted on this folder or below it.
    pub fn has_drive_in(&self, folder: &Path) -> bool {
        self.all.iter().any(|m| m.point.starts_with(folder))
    }

    /// Whether looking at a path would mount something.
    fn is_dormant(&self, path: &Path) -> bool {
        let under = self.all.iter().filter(|m| path.starts_with(&m.point));
        under.max_by_key(|m| m.point.components().count()).is_some_and(|m| m.on_use)
    }

    /// What can be said about a file without looking, if it is or leads to
    /// something that had better be left alone: whether it is a folder.
    pub fn is_far_folder(&self, path: &Path, is_link: bool) -> Option<bool> {
        if self.is_remote_drive(path) {
            return Some(true);
        }
        if !is_link || !self.all.iter().any(|m| m.remote) {
            return None;
        }
        let target = self.follow(path)?;
        // There is no way to know, but few files have no extension.
        (self.is_remote_drive(&target) || self.is_dormant(&target))
            .then(|| self.is_remote_drive(&target) || target.extension().is_none())
    }

    /// Where a path leads, as far as that can be told without looking at
    /// any drive that would be mounted by it.
    fn follow(&self, path: &Path) -> Option<PathBuf> {
        let parts = |path: &Path| -> Vec<OsString> {
            path.components().rev().map(|c| c.as_os_str().to_owned()).collect()
        };
        let (mut so_far, mut left) = (PathBuf::new(), parts(path));
        // As many as the system allows.
        let mut links = 40;
        while let Some(part) = left.pop() {
            if part == ".." {
                so_far.pop();
                continue;
            }
            so_far.push(part);
            if self.is_remote_drive(&so_far) || self.is_dormant(&so_far) {
                so_far.extend(left.iter().rev());
                return Some(so_far);
            }
            if let Ok(target) = fs::read_link(&so_far) {
                links -= 1;
                if links == 0 {
                    return None;
                }
                // An absolute one replaces all of it.
                so_far.pop();
                left.extend(parts(&target));
            }
        }
        Some(so_far)
    }

    /// Whether there is a folder, if that can be told without touching any
    /// remote file system.
    pub fn may_exist(&self, path: &Path) -> bool {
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
pub mod tests {
    use super::*;

    pub const MOUNTS: &str = "\
1 0 0:1 / / rw - btrfs /dev/sda rw
2 1 0:2 / /proc rw - proc proc rw
3 1 0:3 / /run/media/me/Far rw shared:1 - autofs systemd-1 rw
4 3 0:4 / /run/media/me/Far rw - cifs //server/far rw
5 1 0:5 / /run/media/me/USB\\040Stick rw - vfat /dev/sdb1 rw
6 1 0:6 / /run/user/1000/gvfs rw - fuse.gvfsd-fuse gvfsd rw
7 1 0:7 / /home/me/cloud rw - fuse.rclone cloud: rw
";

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

    #[cfg(unix)]
    #[test]
    fn links_are_followed_up_to_the_drive() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        for name in ["asleep", "awake", "near"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        let at = |name: &str| root.join(name).to_str().unwrap().to_owned();
        let table = format!(
            "1 0 0:1 / / rw - btrfs /dev/sda rw\n\
             2 1 0:2 / {asleep} rw - autofs systemd-1 rw\n\
             3 1 0:3 / {awake} rw - autofs systemd-1 rw\n\
             4 3 0:4 / {awake} rw - cifs //server/x rw\n",
            asleep = at("asleep"),
            awake = at("awake")
        );
        let mounts = Mounts::parse(&table);
        for (name, target, expected) in [
            ("a", at("asleep"), Some(true)),
            ("b", "asleep/Some folder".to_owned(), Some(true)),
            ("c", "near/../asleep/song.mp3".to_owned(), Some(false)),
            ("d", at("a"), Some(true)),
            ("e", "a/x/y.txt".to_owned(), Some(false)),
            ("f", at("awake"), Some(true)),
            // Here it can be seen what it is.
            ("g", "awake/folder".to_owned(), None),
            ("h", at("near"), None),
            ("i", "i".to_owned(), None),
            ("j", "gone".to_owned(), None),
        ] {
            symlink(target, root.join(name)).unwrap();
            assert_eq!(mounts.is_far_folder(&root.join(name), true), expected, "{name}");
        }
        assert_eq!(mounts.is_far_folder(&root.join("asleep"), false), Some(true));
        assert_eq!(mounts.is_far_folder(&root.join("near"), false), None);
    }
}
