//! Finder's sidebar: the favourites, and volumes.
//!
//! The functions for reading the favourites have been deprecated since OS X
//! 10.11 without a replacement. Should they stop working, or give nothing,
//! the standard folders take their place.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr;

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::error::CFErrorRef;
use core_foundation::string::{CFString, CFStringRef};
use core_foundation::url::{CFURL, CFURLRef};

use super::{Group, Kind, Place, kind_of, standard_folders};

/// Neither ask the user anything nor mount what an entry leads to.
const QUIETLY: u32 = 1 | 2;

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    static kLSSharedFileListFavoriteItems: CFStringRef;
    fn LSSharedFileListCreate(
        allocator: *const c_void,
        list_type: CFStringRef,
        options: CFTypeRef,
    ) -> CFTypeRef;
    fn LSSharedFileListCopySnapshot(list: CFTypeRef, seed: *mut u32) -> CFArrayRef;
    fn LSSharedFileListItemCopyDisplayName(item: CFTypeRef) -> CFStringRef;
    fn LSSharedFileListItemCopyResolvedURL(
        item: CFTypeRef,
        flags: u32,
        error: *mut CFErrorRef,
    ) -> CFURLRef;
}

pub fn load() -> Vec<Place> {
    let mut places = favorites();
    if places.is_empty() {
        places = standard_folders();
    }
    places.extend(volumes());
    places
}

/// Where Finder stores the favourites, if Nomen may look there, and volumes.
pub fn folders() -> Vec<PathBuf> {
    let lists = dirs::data_dir().map(|dir| dir.join("com.apple.sharedfilelist"));
    lists.into_iter().chain([PathBuf::from("/Volumes")]).collect()
}

fn favorites() -> Vec<Place> {
    // SAFETY: what the functions create or copy is ours to release, which the
    // wrappers do, and none of it is used after that.
    unsafe {
        let list = LSSharedFileListCreate(ptr::null(), kLSSharedFileListFavoriteItems, ptr::null());
        if list.is_null() {
            return Vec::new();
        }
        let list = CFType::wrap_under_create_rule(list);
        let mut seed = 0;
        let items = LSSharedFileListCopySnapshot(list.as_CFTypeRef(), &raw mut seed);
        if items.is_null() {
            return Vec::new();
        }
        let items = CFArray::<CFType>::wrap_under_create_rule(items);
        items.iter().filter_map(|item| favorite(item.as_CFTypeRef())).collect()
    }
}

/// # Safety
/// `item` has to be an item of a shared file list.
unsafe fn favorite(item: CFTypeRef) -> Option<Place> {
    // SAFETY: as in `favorites`.
    let (url, name) = unsafe {
        let url = LSSharedFileListItemCopyResolvedURL(item, QUIETLY, ptr::null_mut());
        // AirDrop and the like don't have any.
        let url = (!url.is_null()).then(|| CFURL::wrap_under_create_rule(url))?;
        let name = LSSharedFileListItemCopyDisplayName(item);
        (url, (!name.is_null()).then(|| CFString::wrap_under_create_rule(name).to_string()))
    };
    let path = url.to_path()?;
    // "All My Files" and "Recents" are saved searches.
    let is_search = path.extension().is_some_and(|e| e == "cannedSearch" || e == "savedSearch");
    if is_search {
        return None;
    }
    Place::new(&path, name.as_deref(), kind_of(&path), Group::Favorites)
}

fn volumes() -> Vec<Place> {
    let Ok(entries) = std::fs::read_dir("/Volumes") else { return Vec::new() };
    let mut places: Vec<_> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            // The startup disk is a link to the root.
            let is_link = entry.file_type().ok()?.is_symlink();
            let path = if is_link { PathBuf::from("/") } else { entry.path() };
            let kind = if is_link { Kind::Computer } else { Kind::Drive };
            (!name.starts_with('.'))
                .then(|| Place::new(Path::new(&path), Some(&name), kind, Group::Locations))?
        })
        .collect();
    places.sort_by_cached_key(|p| (p.kind != Kind::Computer, p.name.to_lowercase()));
    places
}
