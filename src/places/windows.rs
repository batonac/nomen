//! Explorer's navigation pane: the pinned folders of Quick access, and drives.

use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::Win32::Storage::EnhancedStorage::PKEY_Home_IsPinned;
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::{
    BHID_EnumItems, IEnumShellItems, IShellItem, IShellItem2, SHCreateItemFromParsingName, SIGDN,
    SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY,
};
use windows::core::{HSTRING, Interface, Result, w};

use super::{Group, Kind, Place, kind_of, standard_folders};

/// How often to look for drives that have come or gone.
const DRIVES_INTERVAL: Duration = Duration::from_secs(3);

// The results of GetDriveTypeW.
const REMOVABLE: u32 = 2;
const FIXED: u32 = 3;
const REMOTE: u32 = 4;

pub fn load() -> Vec<Place> {
    let mut places = match pinned() {
        Ok(places) if !places.is_empty() => places,
        _ => standard_folders(),
    };
    places.extend(drives());
    places
}

/// Explorer stores the pins here, in a format of its own.
pub fn folders() -> Vec<PathBuf> {
    let recent = r"Microsoft\Windows\Recent\AutomaticDestinations";
    dirs::config_dir().map(|dir| dir.join(recent)).into_iter().collect()
}

pub fn watch_drives(changed: impl Fn() + Send + 'static) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        // SAFETY: no preconditions.
        let mut before = unsafe { GetLogicalDrives() };
        loop {
            tokio::time::sleep(DRIVES_INTERVAL).await;
            // SAFETY: as above.
            let now = unsafe { GetLogicalDrives() };
            if std::mem::replace(&mut before, now) != now {
                changed();
            }
        }
    })
}

/// COM for the current thread, which the shell's objects need.
pub(crate) struct Com;

impl Com {
    pub(crate) fn start() -> Result<Self> {
        // SAFETY: undone by the destructor, on the same thread.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok()?;
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: only reached after CoInitializeEx succeeded.
        unsafe { CoUninitialize() }
    }
}

fn pinned() -> Result<Vec<Place>> {
    let _com = Com::start()?;
    let mut places = Vec::new();
    // SAFETY: COM is initialised, and `item` is large enough for one.
    unsafe {
        let quick_access = w!("shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}");
        let folder: IShellItem = SHCreateItemFromParsingName(quick_access, None)?;
        let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
        loop {
            let mut item = [None];
            if items.Next(&mut item, None).is_err() {
                break;
            }
            let [Some(item)] = item else { break };
            // It also lists folders that were merely used often.
            let is_pinned = item.cast::<IShellItem2>().and_then(|i| i.GetBool(&PKEY_Home_IsPinned));
            if !is_pinned.is_ok_and(|pinned| pinned.as_bool()) {
                continue;
            }
            // Some, such as the recycle bin, are not in the file system.
            let Ok(path) = name(&item, SIGDN_FILESYSPATH) else { continue };
            let title = name(&item, SIGDN_NORMALDISPLAY).ok();
            let path = Path::new(&path);
            places.extend(Place::new(path, title.as_deref(), kind_of(path), Group::Favorites));
        }
    }
    Ok(places)
}

fn name(item: &IShellItem, form: SIGDN) -> Result<String> {
    // SAFETY: the string is ours, and freed once it has been copied.
    unsafe {
        let text = item.GetDisplayName(form)?;
        let copy = text.to_string();
        CoTaskMemFree(Some(text.0.cast()));
        Ok(copy?)
    }
}

fn drives() -> Vec<Place> {
    // SAFETY: no preconditions.
    let present = unsafe { GetLogicalDrives() };
    let letters = (b'A'..=b'Z').enumerate().filter(|(i, _)| present & (1 << i) != 0);
    let drive = |(_, letter): (usize, u8)| {
        let letter = char::from(letter);
        let root = format!(r"{letter}:\");
        // SAFETY: the path is a valid string that outlives the call.
        let (kind, fallback) = match unsafe { GetDriveTypeW(&HSTRING::from(&root)) } {
            REMOTE => (Kind::Network, "Network Drive"),
            REMOVABLE => (Kind::Drive, "Removable Drive"),
            _ => (Kind::Drive, "Local Disk"),
        };
        // Asking other drives can take long, or make them ask for a disc.
        let label = (kind == Kind::Drive).then(|| label(&root)).flatten();
        let name = format!("{} ({letter}:)", label.as_deref().unwrap_or(fallback));
        Place::new(Path::new(&root), Some(&name), kind, Group::Locations)
    };
    letters.filter_map(drive).collect()
}

fn label(root: &str) -> Option<String> {
    let root = HSTRING::from(root);
    let mut buffer = [0; 261];
    // SAFETY: the arguments outlive the calls.
    unsafe {
        if GetDriveTypeW(&root) != FIXED {
            return None;
        }
        GetVolumeInformationW(&root, Some(&mut buffer), None, None, None, None).ok()?;
    }
    let end = buffer.iter().position(|c| *c == 0)?;
    String::from_utf16(&buffer[..end]).ok().filter(|label| !label.is_empty())
}
