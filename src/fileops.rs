//! File operations. All of them refuse to overwrite anything, and block.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(unix)]
use crate::metadata::XATTR_PREFIX;
use crate::mounts::Mounts;

pub type OpResult<T> = Result<T, String>;

fn explain(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{}: {error}", path.display())
}

pub fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// Rename `path` within its folder and return the new path.
pub fn rename(path: &Path, name: &str) -> OpResult<PathBuf> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
        return Err(format!("“{name}” is not a valid file name"));
    }
    let target = path.with_file_name(name);
    relocate(path, &target, |from, to| fs::rename(from, to))?;
    Ok(target)
}

/// What a long copy tells others, and what they can tell it.
#[derive(Default)]
pub struct Job {
    /// Bytes copied so far.
    pub copied: AtomicU64,
    pub stop: AtomicBool,
}

impl Job {
    fn check(&self) -> io::Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        Ok(())
    }
}

/// Copy `from`, recursively, to the path `to`, which has to be free. Returns
/// whether user-defined fields have been lost, for which there is no room on
/// some drives.
pub fn copy(from: &Path, to: &Path, job: &Job) -> OpResult<bool> {
    let lost = AtomicBool::new(false);
    relocate(from, to, |from, to| copy_all(from, to, job, &lost))?;
    Ok(lost.into_inner())
}

/// Move `from` to the path `to`, which has to be free.
pub fn relocate_to(from: &Path, to: &Path, job: &Job) -> OpResult<()> {
    refuse_mounts(from)?;
    relocate(from, to, |from, to| match fs::rename(from, to) {
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            let lost = AtomicBool::new(false);
            copy_all(from, to, job, &lost)?;
            if lost.into_inner() {
                remove_all(to)?;
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "the destination cannot store its user-defined fields; copy it instead",
                ));
            }
            remove_all(from)
        }
        other => other,
    })
}

/// Moving a drive would copy all of it and then empty it.
fn refuse_mounts(path: &Path) -> OpResult<()> {
    if Mounts::load().has_drive_in(path) {
        return Err(explain(path, "a drive is mounted there"));
    }
    Ok(())
}

/// Whether two folders are on the same drive, so that moving is quick.
pub fn on_same_drive(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let drive = |path: &Path| fs::metadata(path).map(|m| m.dev()).ok();
        drive(a).is_some() && drive(a) == drive(b)
    }
    #[cfg(not(unix))]
    {
        a.components().next() == b.components().next()
    }
}

/// A name like `to` that isn't taken: "a copy.txt", "a copy 2.txt".
pub fn free_name(to: &Path) -> PathBuf {
    let whole = to.file_name().unwrap_or_default().to_string_lossy().into_owned();
    // A folder can have a dot anywhere.
    let (stem, extension) = match whole.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !to.is_dir() => {
            (stem.to_owned(), format!(".{extension}"))
        }
        _ => (whole, String::new()),
    };
    let numbered = (1..).map(|n| match n {
        1 => format!("{stem} copy{extension}"),
        n => format!("{stem} copy {n}{extension}"),
    });
    numbered.map(|name| to.with_file_name(name)).find(|path| !exists(path)).unwrap()
}

/// Move files to the desktop's trash.
pub fn trash(paths: &[PathBuf]) -> OpResult<()> {
    paths.iter().try_for_each(|path| refuse_mounts(path))?;
    trash::delete_all(paths).map_err(|e| format!("Cannot move to the trash: {e}"))
}

pub fn open(path: &Path) -> OpResult<()> {
    open::that_detached(path).map_err(|e| explain(path, e))
}

/// Show `path` in the desktop's file manager.
pub fn reveal(path: &Path) -> OpResult<()> {
    // There is no portable way to select the file, so open its folder.
    open(path.parent().unwrap_or(path))
}

/// Files that were cut in another program can be gone by now.
pub fn expect(path: &Path) -> OpResult<()> {
    if exists(path) { Ok(()) } else { Err(explain(path, "is no longer there")) }
}

/// Where `path` ends up in `folder`.
pub fn destination(path: &Path, folder: &Path) -> OpResult<PathBuf> {
    let name = path.file_name().ok_or_else(|| explain(path, "cannot be moved or copied"))?;
    // Resolve links so that a folder can't be put inside itself by way of one.
    let real = |p: &Path| fs::canonicalize(p).map_err(|e| explain(p, e));
    if path.is_dir() && real(folder)?.starts_with(real(path)?) {
        return Err(explain(path, "a folder cannot be put inside itself"));
    }
    Ok(folder.join(name))
}

/// Apply `op` to a file, if the target is not taken.
fn relocate(from: &Path, to: &Path, op: impl Fn(&Path, &Path) -> io::Result<()>) -> OpResult<()> {
    if exists(to) {
        return Err(explain(to, "already exists"));
    }
    op(from, to).map_err(|e| explain(from, e))?;
    Ok(())
}

/// Copy a file, link or folder with its extended attributes. On failure the
/// incomplete copy is removed.
fn copy_all(from: &Path, to: &Path, job: &Job, lost: &AtomicBool) -> io::Result<()> {
    let result = copy_tree(from, to, job, lost);
    if result.is_err() {
        let _ = remove_all(to);
    }
    result
}

fn copy_tree(from: &Path, to: &Path, job: &Job, lost: &AtomicBool) -> io::Result<()> {
    job.check()?;
    let meta = fs::symlink_metadata(from)?;
    if meta.is_symlink() {
        #[cfg(unix)]
        return std::os::unix::fs::symlink(fs::read_link(from)?, to);
        // Windows wants to know what kind of link, and for permission.
        #[cfg(not(unix))]
        return Err(io::ErrorKind::Unsupported.into());
    }
    if meta.is_dir() {
        fs::create_dir(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()), job, lost)?;
        }
    } else if meta.is_file() {
        copy_contents(from, to, &meta, job)?;
    } else {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("{} is not a regular file", from.display()),
        ));
    }
    #[cfg(unix)]
    copy_attributes(from, to, lost);
    if meta.is_file() {
        // Nothing may be written after this.
        let file = fs::File::options().write(true).open(to)?;
        file.set_modified(meta.modified()?)?;
        fs::set_permissions(to, meta.permissions())?;
    }
    Ok(())
}

/// Piece by piece, so that it can be stopped.
fn copy_contents(from: &Path, to: &Path, meta: &fs::Metadata, job: &Job) -> io::Result<()> {
    const PIECE: u64 = 64 * 1024 * 1024;
    if cfg!(target_os = "macos") && meta.len() <= PIECE {
        // Which shares the contents there.
        fs::copy(from, to)?;
        job.copied.fetch_add(meta.len(), Ordering::Relaxed);
        // Or it could not be given its time.
        let mut permissions = meta.permissions();
        #[allow(clippy::permissions_set_readonly_false, reason = "for a moment only")]
        permissions.set_readonly(false);
        return fs::set_permissions(to, permissions);
    }
    let source = fs::File::open(from)?;
    let mut options = fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // From the start nobody else can read what they couldn't before.
        options.mode(meta.permissions().mode() & 0o700 | 0o200);
    }
    let mut target = options.open(to)?;
    loop {
        // Takes no time and space where the file system can share the contents.
        let copied = io::copy(&mut (&source).take(PIECE), &mut target)?;
        if copied == 0 {
            return Ok(());
        }
        job.copied.fetch_add(copied, Ordering::Relaxed);
        job.check()?;
    }
}

/// Not all drives can store them. That is only worth a mention for those that
/// the user has made: others say where a file was downloaded from and such.
#[cfg(unix)]
fn copy_attributes(from: &Path, to: &Path, lost: &AtomicBool) {
    for name in xattr::list(from).into_iter().flatten() {
        let text = name.to_string_lossy();
        // Others, such as security labels, are assigned by the system.
        if cfg!(target_os = "linux") && !text.starts_with("user.") {
            continue;
        }
        let Ok(Some(value)) = xattr::get(from, &name) else { continue };
        if xattr::set(to, &name, &value).is_err() && text.starts_with(XATTR_PREFIX) {
            lost.store(true, Ordering::Relaxed);
        }
    }
}

fn remove_all(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy_into(path: &Path, folder: &Path) -> OpResult<bool> {
        copy(path, &destination(path, folder)?, &Job::default())
    }

    fn move_into(path: &Path, folder: &Path) -> OpResult<()> {
        relocate_to(path, &destination(path, folder)?, &Job::default())
    }

    fn setup() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "a").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let root = dir.path().to_owned();
        (dir, root)
    }

    #[test]
    fn renamed_files_stay_in_their_folder() {
        let (_dir, root) = setup();
        let new = rename(&root.join("a.txt"), "b.txt").unwrap();
        assert_eq!(new, root.join("b.txt"));
        assert!(new.exists() && !root.join("a.txt").exists());
    }

    #[test]
    fn nothing_is_overwritten() {
        let (_dir, root) = setup();
        fs::write(root.join("b.txt"), "b").unwrap();
        fs::write(root.join("sub/a.txt"), "other").unwrap();
        let file = root.join("a.txt");
        assert!(rename(&file, "b.txt").is_err());
        assert!(move_into(&file, &root.join("sub")).is_err());
        assert!(copy_into(&file, &root.join("sub")).is_err());
        assert!(copy_into(&file, &root).is_err());
        assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "b");
        assert_eq!(fs::read_to_string(root.join("sub/a.txt")).unwrap(), "other");
        assert!(file.exists());
    }

    #[test]
    fn names_cannot_escape_the_folder() {
        let (_dir, root) = setup();
        for name in ["", ".", "..", "sub/a.txt", "../a.txt"] {
            assert!(rename(&root.join("a.txt"), name).is_err(), "{name:?} was accepted");
        }
    }

    #[test]
    fn folders_are_copied_recursively_with_attributes() {
        let (_dir, root) = setup();
        fs::write(root.join("sub/inner.txt"), "x").unwrap();
        xattr::set(root.join("sub/inner.txt"), "user.nomen.project", b"p").unwrap();
        fs::create_dir(root.join("dest")).unwrap();
        copy_into(&root.join("sub"), &root.join("dest")).unwrap();
        let copy = root.join("dest/sub/inner.txt");
        assert_eq!(xattr::get(copy, "user.nomen.project").unwrap().unwrap(), b"p");
        assert!(copy_into(&root.join("sub"), &root.join("sub")).is_err());
        assert!(move_into(&root.join("dest"), &root.join("dest/sub")).is_err());
    }

    #[test]
    fn copies_get_names_of_their_own() {
        let (_dir, root) = setup();
        let name = |path: &str| {
            let path = free_name(&root.join(path));
            fs::write(&path, "").unwrap();
            path.file_name().unwrap().to_str().unwrap().to_owned()
        };
        assert_eq!(name("a.txt"), "a copy.txt");
        assert_eq!(name("a.txt"), "a copy 2.txt");
        assert_eq!(name(".hidden"), ".hidden copy");
        fs::create_dir(root.join("v1.2")).unwrap();
        assert_eq!(name("v1.2"), "v1.2 copy");
    }

    #[test]
    fn copies_keep_time_and_permissions_and_can_be_stopped() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, root) = setup();
        let (file, new) = (root.join("a.txt"), root.join("b.txt"));
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
        fs::File::options().write(true).open(&file).unwrap().set_modified(old).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
        let job = Job::default();
        assert_eq!(copy(&file, &new, &job), Ok(false));
        let meta = fs::metadata(&new).unwrap();
        assert_eq!((meta.modified().unwrap(), meta.permissions().mode() & 0o777), (old, 0o400));
        assert_eq!(job.copied.into_inner(), 1);

        let job = Job { stop: true.into(), ..Job::default() };
        assert!(copy(&root.join("sub"), &root.join("new"), &job).is_err());
        assert!(!root.join("new").exists(), "nothing is left of it");
    }
}
