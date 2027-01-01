//! File operations. All of them refuse to overwrite anything, and take a
//! file's XMP sidecar along. These functions block.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::metadata::{copy_xattrs, sidecar_path};

pub type OpResult<T> = Result<T, String>;

fn explain(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{}: {error}", path.display())
}

fn exists(path: &Path) -> bool {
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

/// Move `path` into `folder` and return the new path.
pub fn move_into(path: &Path, folder: &Path) -> OpResult<PathBuf> {
    let target = destination(path, folder)?;
    relocate(path, &target, |from, to| match fs::rename(from, to) {
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            copy_all(from, to)?;
            remove_all(from)
        }
        other => other,
    })?;
    Ok(target)
}

/// Copy `path`, recursively, into `folder` and return the new path.
pub fn copy_into(path: &Path, folder: &Path) -> OpResult<PathBuf> {
    let target = destination(path, folder)?;
    relocate(path, &target, copy_all)?;
    Ok(target)
}

/// Move files to the desktop's trash.
pub fn trash(paths: &[PathBuf]) -> OpResult<()> {
    let mut all = Vec::new();
    for path in paths {
        all.push(path.clone());
        let sidecar = sidecar_path(path);
        if exists(&sidecar) && !paths.contains(&sidecar) {
            all.push(sidecar);
        }
    }
    trash::delete_all(&all).map_err(|e| format!("Cannot move to the trash: {e}"))
}

pub fn open(path: &Path) -> OpResult<()> {
    open::that_detached(path).map_err(|e| explain(path, e))
}

/// Show `path` in the desktop's file manager.
pub fn reveal(path: &Path) -> OpResult<()> {
    // There is no portable way to select the file, so open its folder.
    open(path.parent().unwrap_or(path))
}

fn destination(path: &Path, folder: &Path) -> OpResult<PathBuf> {
    let name = path.file_name().ok_or_else(|| explain(path, "cannot be moved or copied"))?;
    // Resolve links so that a folder can't be put inside itself by way of one.
    let real = |p: &Path| fs::canonicalize(p).map_err(|e| explain(p, e));
    if path.is_dir() && real(folder)?.starts_with(real(path)?) {
        return Err(explain(path, "a folder cannot be put inside itself"));
    }
    Ok(folder.join(name))
}

/// Apply `op` to a file and its sidecar, if neither target is taken.
fn relocate(from: &Path, to: &Path, op: impl Fn(&Path, &Path) -> io::Result<()>) -> OpResult<()> {
    let sidecar = sidecar_path(from);
    let has_sidecar = sidecar.is_file();
    for target in [Some(to.to_owned()), has_sidecar.then(|| sidecar_path(to))].iter().flatten() {
        if exists(target) {
            return Err(explain(target, "already exists"));
        }
    }
    op(from, to).map_err(|e| explain(from, e))?;
    if has_sidecar {
        op(&sidecar, &sidecar_path(to)).map_err(|e| explain(&sidecar, e))?;
    }
    Ok(())
}

/// Copy a file, link or folder with its extended attributes. On failure the
/// incomplete copy is removed.
fn copy_all(from: &Path, to: &Path) -> io::Result<()> {
    let result = copy_tree(from, to);
    if result.is_err() {
        let _ = remove_all(to);
    }
    result
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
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
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
    } else if meta.is_file() {
        fs::copy(from, to)?;
        fs::File::options().write(true).open(to)?.set_modified(meta.modified()?)?;
    } else {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("{} is not a regular file", from.display()),
        ));
    }
    copy_xattrs(from, to).map_err(|e| match e.kind() {
        io::ErrorKind::Unsupported => io::Error::new(
            e.kind(),
            "the destination cannot store this file's extended attributes, \
             which hold its user-defined metadata",
        ),
        _ => e,
    })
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

    fn setup() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "a").unwrap();
        fs::write(dir.path().join("a.txt.xmp"), "sidecar").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let root = dir.path().to_owned();
        (dir, root)
    }

    #[test]
    fn rename_takes_the_sidecar_along() {
        let (_dir, root) = setup();
        let new = rename(&root.join("a.txt"), "b.txt").unwrap();
        assert_eq!(new, root.join("b.txt"));
        assert!(root.join("b.txt.xmp").exists() && !root.join("a.txt.xmp").exists());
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
}
