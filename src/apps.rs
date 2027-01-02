//! The programs that files can be opened with. The system knows which there
//! are and which one is the default, and is told when that changes: the desktop
//! entries and `mimeapps.list` on Linux, the associations of the shell on
//! Windows, and Launch Services on macOS.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;
pub mod xdg;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use image::RgbaImage;

/// Twice as large as shown, for sharp screens.
const ICON_SIDE: u32 = 48;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct App {
    /// What the system calls it.
    pub id: String,
    pub name: String,
}

/// Something to be opened.
#[derive(Clone, Debug)]
pub struct Target {
    pub path: PathBuf,
    /// Known already, and looking again could take long.
    pub folder: bool,
}

/// What can open some files.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Suitable {
    /// The default comes first.
    pub apps: Vec<App>,
    pub has_default: bool,
}

pub struct Apps {
    source: Source,
    icons: Mutex<HashMap<String, Option<RgbaImage>>>,
}

enum Source {
    /// For tests, which should not start what is installed.
    Nothing,
    Xdg(xdg::Xdg),
    #[cfg(windows)]
    Shell,
    #[cfg(target_os = "macos")]
    LaunchServices,
}

impl Apps {
    /// Those of the system that Nomen is running on.
    pub fn detect() -> Self {
        #[cfg(windows)]
        let source = Source::Shell;
        #[cfg(target_os = "macos")]
        let source = Source::LaunchServices;
        #[cfg(not(any(windows, target_os = "macos")))]
        let source = Source::Xdg(xdg::Xdg::detect());
        Self::new(source)
    }

    pub fn nothing() -> Self {
        Self::new(Source::Nothing)
    }

    pub fn xdg(xdg: xdg::Xdg) -> Self {
        Self::new(Source::Xdg(xdg))
    }

    fn new(source: Source) -> Self {
        Self { source, icons: Mutex::default() }
    }

    /// The programs that can open all of these. Blocks.
    pub fn suitable(&self, targets: &[Target]) -> Suitable {
        match &self.source {
            Source::Nothing => Suitable::default(),
            Source::Xdg(xdg) => xdg.suitable(targets),
            #[cfg(windows)]
            Source::Shell => common(targets, windows::suitable),
            #[cfg(target_os = "macos")]
            Source::LaunchServices => common(targets, macos::suitable),
        }
    }

    /// Every program that can open files, by name. Blocks.
    pub fn all(&self) -> Vec<App> {
        let mut apps = match &self.source {
            Source::Nothing => Vec::new(),
            Source::Xdg(xdg) => xdg.all(),
            // Its own dialog has them.
            #[cfg(windows)]
            Source::Shell => Vec::new(),
            #[cfg(target_os = "macos")]
            Source::LaunchServices => macos::all(),
        };
        apps.sort_by_cached_key(|app| app.name.to_lowercase());
        apps
    }

    /// Blocks.
    pub fn icon(&self, id: &str) -> Option<RgbaImage> {
        let icons = || self.icons.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(icon) = icons().get(id) {
            return icon.clone();
        }
        let icon = match &self.source {
            Source::Nothing => None,
            Source::Xdg(xdg) => xdg.icon(id, ICON_SIDE),
            #[cfg(windows)]
            Source::Shell => windows::icon(id, ICON_SIDE),
            #[cfg(target_os = "macos")]
            Source::LaunchServices => macos::icon(id, ICON_SIDE),
        };
        icons().insert(id.to_owned(), icon.clone());
        icon
    }

    /// Open all of these with one program. Blocks.
    pub fn open_with(&self, id: &str, targets: &[Target]) -> Result<(), String> {
        let paths: Vec<PathBuf> = targets.iter().map(|t| t.path.clone()).collect();
        match &self.source {
            Source::Nothing => Err("There is no such program".to_owned()),
            Source::Xdg(xdg) => xdg.open(id, &paths),
            #[cfg(windows)]
            Source::Shell => windows::open(id, &paths),
            #[cfg(target_os = "macos")]
            Source::LaunchServices => macos::open(id, &paths),
        }
    }

    /// Open a file as usual. Returns whether there is a program for it. Blocks.
    pub fn open(&self, target: &Target) -> Result<bool, String> {
        // The same way as the menu, where the default has to be the one that
        // really opens the file.
        if let Source::Xdg(xdg) = &self.source {
            return match xdg.default_for(target) {
                Some(id) => xdg.open(&id, std::slice::from_ref(&target.path)).map(|()| true),
                None => Ok(false),
            };
        }
        crate::fileops::open(&target.path).map(|()| true)
    }

    /// Which files [`Self::set_default`] would be about, such as ".md files", if
    /// the default for these can be changed at all. Blocks.
    pub fn alike(&self, targets: &[Target]) -> Option<String> {
        // What opens folders is for the settings of the system.
        if targets.iter().any(|t| t.folder) {
            return None;
        }
        let (kinds, plain) = match &self.source {
            Source::Nothing => return None,
            Source::Xdg(xdg) => xdg.alike(targets)?,
            #[cfg(windows)]
            Source::Shell => return None,
            #[cfg(target_os = "macos")]
            Source::LaunchServices => (one_of_each(targets).len(), false),
        };
        let mut extensions = targets.iter().map(|t| Some(t.path.extension()?.to_ascii_lowercase()));
        let first = extensions.next()?;
        Some(match first {
            _ if plain => "all plain text files".to_owned(),
            Some(one) if extensions.all(|e| e.as_ref() == Some(&one)) => {
                format!(".{} files", one.to_string_lossy())
            }
            _ if kinds == 1 => "files of this type".to_owned(),
            _ => "files of these types".to_owned(),
        })
    }

    /// Have files like these opened with this program from now on, everywhere
    /// on the system. Blocks.
    pub fn set_default(&self, id: &str, targets: &[Target]) -> Result<(), String> {
        match &self.source {
            Source::Nothing => Err("There is no such program".to_owned()),
            Source::Xdg(xdg) => xdg.set_default(id, targets),
            // Programs may not do that; only the user in the system's dialog.
            #[cfg(windows)]
            Source::Shell => Err("Windows doesn't let programs change this".to_owned()),
            #[cfg(target_os = "macos")]
            Source::LaunchServices => {
                one_of_each(targets).into_iter().try_for_each(|t| macos::set_default(id, &t.path))
            }
        }
    }

    /// Let the user choose in the dialog of the system, which also opens the
    /// file. Returns whether there is one. Blocks until it is closed.
    pub fn ask(&self, path: &Path) -> Result<bool, String> {
        #[cfg(windows)]
        if matches!(self.source, Source::Shell) {
            return windows::ask(path).map(|()| true);
        }
        let _ = path;
        Ok(false)
    }
}

/// Files with the same extension are taken to be the same type.
#[cfg(any(windows, target_os = "macos"))]
fn one_of_each(targets: &[Target]) -> Vec<&Target> {
    let mut seen = std::collections::HashSet::new();
    let kind = |t: &Target| (t.folder, t.path.extension().map(std::ffi::OsStr::to_ascii_lowercase));
    targets.iter().filter(|t| seen.insert(kind(t))).collect()
}

#[cfg(any(windows, target_os = "macos"))]
fn common(targets: &[Target], suitable: impl Fn(&Target) -> Suitable) -> Suitable {
    in_common(one_of_each(targets).into_iter().map(suitable))
}

/// What is suitable for everything.
fn in_common(mut each: impl Iterator<Item = Suitable>) -> Suitable {
    let Some(mut result) = each.next() else { return Suitable::default() };
    for other in each {
        let default = |s: &Suitable| s.apps.first().filter(|_| s.has_default).map(|a| a.id.clone());
        let same = default(&result) == default(&other);
        result.apps.retain(|app| other.apps.iter().any(|a| a.id == app.id));
        result.has_default &= same;
    }
    result.has_default &= !result.apps.is_empty();
    result
}
