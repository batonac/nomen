//! The folders worth having at hand: the user's own, the ones they pinned in
//! their desktop's file manager, and drives.
//!
//! Pins belong to the desktop, so that they are the same everywhere. On Linux
//! they can also be changed from here; Explorer and Finder keep theirs to
//! themselves.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::Com;
pub mod xdg;

use std::path::{Path, PathBuf};

use crate::index::watcher::FolderWatch;
use xdg::Xdg;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Group {
    Favorites,
    Locations,
}

/// What kind of place it is, for choosing an icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Folder,
    Home,
    Desktop,
    Documents,
    Downloads,
    Music,
    Pictures,
    Videos,
    Computer,
    Drive,
    Network,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub path: String,
    pub name: String,
    pub kind: Kind,
    pub group: Group,
    /// Whether [`Places::unpin`] and [`Places::move_pin`] work on it.
    pub pinned: bool,
}

impl Place {
    fn new(path: &Path, name: Option<&str>, kind: Kind, group: Group) -> Option<Self> {
        let text = path.to_str()?;
        let own_name = || path.file_name().and_then(|n| n.to_str()).unwrap_or(text);
        let name = name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or_else(own_name);
        Some(Self { path: text.into(), name: name.into(), kind, group, pinned: false })
    }
}

/// Where the places come from. The functions block, some of them for long if
/// a network drive is slow.
pub struct Places {
    source: Source,
}

enum Source {
    Xdg(Xdg),
    #[cfg(windows)]
    Explorer,
    #[cfg(target_os = "macos")]
    Finder,
}

impl Places {
    /// Those of the system that Nomen is running on.
    pub fn detect() -> Self {
        #[cfg(windows)]
        let source = Source::Explorer;
        #[cfg(target_os = "macos")]
        let source = Source::Finder;
        #[cfg(not(any(windows, target_os = "macos")))]
        let source = Source::Xdg(Xdg::detect());
        Self { source }
    }

    pub fn xdg(xdg: Xdg) -> Self {
        Self { source: Source::Xdg(xdg) }
    }

    pub fn load(&self) -> Vec<Place> {
        let mut places = match &self.source {
            Source::Xdg(xdg) => xdg.load(),
            #[cfg(windows)]
            Source::Explorer => windows::load(),
            #[cfg(target_os = "macos")]
            Source::Finder => macos::load(),
        };
        // A favourite drive is still a drive, but no folder is there twice.
        let mut seen = std::collections::HashSet::new();
        places.retain(|p| seen.insert((p.group, p.path.clone())));
        places
    }

    pub fn can_pin(&self) -> bool {
        matches!(self.source, Source::Xdg(_))
    }

    /// Add a folder to the end of the favourites.
    pub fn pin(&self, folder: &str) -> Result<(), String> {
        self.editable()?.pin(Path::new(folder))
    }

    pub fn unpin(&self, folder: &str) -> Result<(), String> {
        self.editable()?.unpin(Path::new(folder))
    }

    /// Put a pin in front of another one, or last.
    pub fn move_pin(&self, folder: &str, before: Option<&str>) -> Result<(), String> {
        self.editable()?.move_pin(Path::new(folder), before.map(Path::new))
    }

    fn editable(&self) -> Result<&Xdg, String> {
        match &self.source {
            Source::Xdg(xdg) => Ok(xdg),
            #[cfg(any(windows, target_os = "macos"))]
            _ => Err("Folders are pinned in the file manager of the system".into()),
        }
    }

    /// Call `changed` whenever the places may have changed, until the result
    /// is dropped. Must be called from within a Tokio runtime.
    pub fn watch(&self, changed: impl Fn() + Clone + Send + 'static) -> Watch {
        let (folders, drives): (Vec<PathBuf>, _) = match &self.source {
            Source::Xdg(xdg) => (xdg.folders(), xdg.watch_drives(changed.clone())),
            #[cfg(windows)]
            Source::Explorer => (windows::folders(), Some(windows::watch_drives(changed.clone()))),
            #[cfg(target_os = "macos")]
            Source::Finder => (macos::folders(), None),
        };
        let watch = |folder: &PathBuf| FolderWatch::new(folder, changed.clone()).ok();
        Watch { _folders: folders.iter().filter_map(watch).collect(), drives }
    }
}

pub struct Watch {
    _folders: Vec<FolderWatch>,
    drives: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(task) = &self.drives {
            task.abort();
        }
    }
}

/// The kind of one of the system's standard folders.
#[cfg(any(windows, target_os = "macos"))]
fn kind_of(path: &Path) -> Kind {
    let standard = [
        (dirs::home_dir(), Kind::Home),
        (dirs::desktop_dir(), Kind::Desktop),
        (dirs::document_dir(), Kind::Documents),
        (dirs::download_dir(), Kind::Downloads),
        (dirs::audio_dir(), Kind::Music),
        (dirs::picture_dir(), Kind::Pictures),
        (dirs::video_dir(), Kind::Videos),
    ];
    let found = standard.into_iter().find(|(p, _)| p.as_deref() == Some(path));
    found.map_or(Kind::Folder, |(_, kind)| kind)
}

/// What a new user has in the sidebar, for when the real one can't be read.
#[cfg(any(windows, target_os = "macos"))]
fn standard_folders() -> Vec<Place> {
    [
        dirs::home_dir(),
        dirs::desktop_dir(),
        dirs::document_dir(),
        dirs::download_dir(),
        dirs::audio_dir(),
        dirs::picture_dir(),
        dirs::video_dir(),
    ]
    .into_iter()
    .flatten()
    .filter(|path| path.is_dir())
    .filter_map(|path| Place::new(&path, None, kind_of(&path), Group::Favorites))
    .collect()
}
