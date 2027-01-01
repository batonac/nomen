//! Files on their way between programs: on the clipboard, or being dragged.
//!
//! On Wayland both are done here in full, as Slint only knows about text. For
//! the clipboards of other systems there is a library. Dragging to other
//! programs doesn't work there; inside the window it does.

#[cfg(all(unix, not(target_os = "macos")))]
mod wayland;

use std::cell::RefCell;
use std::path::{Path, PathBuf};

#[cfg(all(unix, not(target_os = "macos")))]
use slint::winit_030::WinitWindowAccessor;
#[cfg(all(unix, not(target_os = "macos")))]
use slint::winit_030::winit::raw_window_handle::{
    HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::preview::file_uri;

/// Files to be pasted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Clip {
    pub paths: Vec<PathBuf>,
    /// Whether they are to be moved.
    pub cut: bool,
}

/// What happens to files that are dragged, as told by the system.
#[derive(Clone, Debug, PartialEq)]
pub enum DragEvent {
    /// They are above this point of the window.
    Over { x: f32, y: f32 },
    /// They left it.
    Left,
    /// They were let go above the window. `own` if they came from here, and
    /// `copy` and `move` if that has been asked for.
    Dropped { paths: Vec<PathBuf>, own: bool, copy: bool, shift: bool },
    /// A drag that started here is over, wherever that was.
    Ended,
}

/// Gets what is on the clipboard, which can take a while.
pub type Read = Box<dyn FnOnce() -> Option<Clip> + Send>;

pub struct Exchange {
    system: System,
    /// What we put on the clipboard last, as most of them can't tell whether
    /// it is to be moved.
    last: RefCell<Option<Clip>>,
}

enum System {
    /// Only inside Nomen.
    None,
    Library(RefCell<arboard::Clipboard>),
    #[cfg(all(unix, not(target_os = "macos")))]
    Wayland(wayland::Connection),
}

impl Default for Exchange {
    fn default() -> Self {
        Self { system: System::None, last: RefCell::default() }
    }
}

impl Exchange {
    /// That of the system that the window is on, which has to be there already.
    pub fn connect(window: &slint::Window, drags: UnboundedSender<DragEvent>) -> Self {
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(Some((display, surface))) = window.with_winit_window(|window| {
            let display = match window.display_handle().ok()?.as_raw() {
                RawDisplayHandle::Wayland(handle) => handle.display,
                _ => return None,
            };
            match window.window_handle().ok()?.as_raw() {
                RawWindowHandle::Wayland(handle) => Some((display, handle.surface)),
                _ => None,
            }
        }) {
            // SAFETY: the connection is there until the event loop ends, and
            // the surface for as long as there are clicks to drag from.
            let system = unsafe { wayland::Connection::new(display, surface, drags) };
            let system = system.map_or(System::None, System::Wayland);
            return Self { system, last: RefCell::default() };
        }
        let _ = (window, drags);
        let library = arboard::Clipboard::new().ok();
        let system = library.map_or(System::None, |l| System::Library(RefCell::new(l)));
        Self { system, last: RefCell::default() }
    }

    /// Put files on the clipboard.
    pub fn offer(&self, clip: Clip) -> Result<(), String> {
        match &self.system {
            System::None => {}
            System::Library(library) => {
                let result = library.borrow_mut().set().file_list(&clip.paths);
                result.map_err(|e| format!("Cannot copy to the clipboard: {e}"))?;
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            System::Wayland(connection) => connection.offer(&clip)?,
        }
        *self.last.borrow_mut() = Some(clip);
        Ok(())
    }

    pub fn read(&self) -> Read {
        let last = self.last.borrow().clone();
        match &self.system {
            System::None => Box::new(|| last),
            System::Library(library) => {
                let paths = library.borrow_mut().get().file_list().unwrap_or_default();
                let same = last.filter(|last| last.paths == paths);
                let clip = same.unwrap_or(Clip { paths, cut: false });
                Box::new(|| Some(clip).filter(|c| !c.paths.is_empty()))
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            System::Wayland(connection) => connection.read(),
        }
    }

    /// Forget files that have been moved, unless there are others by now.
    pub fn clear(&self, moved: &[PathBuf]) {
        if self.last.borrow_mut().take_if(|last| last.cut && last.paths == moved).is_none() {
            return;
        }
        match &self.system {
            System::None => {}
            System::Library(library) => {
                let _ = library.borrow_mut().clear();
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            System::Wayland(connection) => connection.clear(),
        }
    }

    /// Have the system drag files. Returns `false` if it can't, and the window
    /// has to do it.
    pub fn drag(&self, paths: &[PathBuf]) -> bool {
        match &self.system {
            #[cfg(all(unix, not(target_os = "macos")))]
            System::Wayland(connection) => connection.drag(paths),
            _ => {
                let _ = paths;
                false
            }
        }
    }
}

// ─── Formats ────────────────────────────────────────────────────────────────

const URI_LIST: &str = "text/uri-list";
/// Of GNOME and most others: whether to copy or cut, and a list.
const GNOME: &str = "x-special/gnome-copied-files";
/// Of KDE, next to the plain list.
const KDE_CUT: &str = "application/x-kde-cutselection";
const TEXT: [&str; 3] = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];

/// Files in all formats that other programs might ask for.
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn encode(clip: &Clip) -> Vec<(&'static str, Vec<u8>)> {
    let uris: Vec<String> = clip.paths.iter().map(|p| file_uri(p)).collect();
    let names: Vec<_> = clip.paths.iter().map(|p| p.to_string_lossy()).collect();
    let action = if clip.cut { "cut" } else { "copy" };
    let list: String = uris.iter().map(|uri| format!("{uri}\r\n")).collect();
    let mut formats = vec![
        (URI_LIST, list.into_bytes()),
        (GNOME, format!("{action}\n{}", uris.join("\n")).into_bytes()),
        (KDE_CUT, if clip.cut { b"1".to_vec() } else { b"0".to_vec() }),
    ];
    let text = names.join("\n").into_bytes();
    formats.extend(TEXT.map(|format| (format, text.clone())));
    formats
}

/// The files in one of these formats. `get` asks for the contents of one.
#[cfg_attr(any(windows, target_os = "macos"), allow(dead_code))]
fn decode(formats: &[String], get: impl Fn(&str) -> Option<Vec<u8>>) -> Option<Clip> {
    let has = |format: &str| formats.iter().any(|f| f == format);
    let text = |format: &str| {
        let bytes = has(format).then(|| get(format)).flatten()?;
        Some(String::from_utf8_lossy(&bytes).trim_matches('\0').to_owned())
    };
    let clip = if let Some(list) = text(GNOME) {
        let (action, list) = list.split_once('\n').unwrap_or((&list, ""));
        Clip { paths: paths_in(list), cut: action.trim() == "cut" }
    } else {
        let paths = paths_in(&text(URI_LIST)?);
        Clip { paths, cut: text(KDE_CUT).is_some_and(|cut| cut.trim() == "1") }
    };
    (!clip.paths.is_empty()).then_some(clip)
}

/// Those of files on this computer.
fn paths_in(list: &str) -> Vec<PathBuf> {
    list.lines().map(str::trim).filter(|l| !l.starts_with('#')).filter_map(path_of).collect()
}

fn path_of(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    // Some name the computer.
    let path = &rest[rest.find('/')?..];
    let bytes: Vec<u8> = percent_encoding::percent_decode_str(path).collect();
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(bytes))
    };
    #[cfg(not(unix))]
    let path = PathBuf::from(String::from_utf8(bytes).ok()?);
    // Without what could make it another one than it looks like.
    let plain = path.components().all(|c| c != std::path::Component::ParentDir);
    (plain && path != Path::new("/")).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_come_back_from_every_format() {
        let paths = vec![PathBuf::from("/a b/ü#%.txt"), PathBuf::from("/c")];
        for cut in [false, true] {
            let clip = Clip { paths: paths.clone(), cut };
            let all = encode(&clip);
            for left_out in ["", GNOME] {
                let formats: Vec<String> =
                    all.iter().map(|(f, _)| (*f).to_owned()).filter(|f| f != left_out).collect();
                let get =
                    |format: &str| all.iter().find(|(f, _)| *f == format).map(|f| f.1.clone());
                assert_eq!(decode(&formats, get), Some(clip.clone()));
            }
        }
        let list = "# by someone\r\nfile://host/x%20y\r\nhttps://a/b\r\nfile:///a/../b\r\n";
        assert_eq!(paths_in(list), [PathBuf::from("/x y")]);
        assert_eq!(decode(&["text/plain".to_owned()], |_| Some(b"/x".to_vec())), None);
    }
}
