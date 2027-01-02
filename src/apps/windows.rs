//! The associations of the shell, which Explorer has in its menu as well.

use std::path::{Path, PathBuf};

use image::RgbaImage;
use windows::Win32::System::Com::{CoTaskMemFree, IDataObject};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    ASSOC_FILTER_RECOMMENDED, ASSOCF_NONE, ASSOCSTR_EXECUTABLE, AssocQueryStringW, BHID_DataObject,
    IAssocHandler, ILCreateFromPathW, ILFree, OAIF_ALLOW_REGISTRATION, OAIF_EXEC,
    OAIF_REGISTER_EXT, OPENASINFO, SHAssocEnumHandlers, SHCreateShellItemArrayFromIDLists,
    SHOpenWithDialog, SIIGBF_ICONONLY,
};
use windows::core::{HSTRING, PCWSTR, PWSTR, Result};

use super::{App, Suitable, Target};
use crate::places::Com;
use crate::thumbnailer::windows::shell_picture;

/// The shell doesn't understand any other slashes.
fn shell_path(path: &Path) -> HSTRING {
    HSTRING::from(path.to_string_lossy().replace('/', "\\"))
}

/// With the dot, as the shell wants it.
fn extension(path: &Path) -> Option<HSTRING> {
    Some(HSTRING::from(format!(".{}", path.extension()?.to_str()?)))
}

fn text(result: Result<PWSTR>) -> Option<String> {
    let text = result.ok()?;
    // SAFETY: the string is ours, and freed once it has been copied.
    unsafe {
        let copy = text.to_string();
        CoTaskMemFree(Some(text.0.cast()));
        copy.ok()
    }
}

/// COM has to be started already.
fn handlers(extension: &HSTRING) -> Result<Vec<IAssocHandler>> {
    let mut handlers = Vec::new();
    // SAFETY: COM is started, and there is room for one handler.
    unsafe {
        let all = SHAssocEnumHandlers(extension, ASSOC_FILTER_RECOMMENDED)?;
        loop {
            let mut handler = [None];
            if all.Next(&mut handler, None).is_err() {
                break;
            }
            let [Some(handler)] = handler else { break };
            handlers.push(handler);
        }
    }
    Ok(handlers)
}

fn id(handler: &IAssocHandler) -> Option<String> {
    // SAFETY: no preconditions.
    text(unsafe { handler.GetName() })
}

/// The program that opens such files now.
fn default_program(extension: &HSTRING) -> Option<String> {
    let mut buffer = [0_u16; 1024];
    let mut length = u32::try_from(buffer.len()).ok()?;
    // SAFETY: the length is the one of the buffer.
    unsafe {
        let buffer = PWSTR(buffer.as_mut_ptr());
        let text = Some(buffer);
        AssocQueryStringW(ASSOCF_NONE, ASSOCSTR_EXECUTABLE, extension, None, text, &raw mut length)
            .ok()
            .ok()?;
        buffer.to_string().ok()
    }
}

pub fn suitable(target: &Target) -> Suitable {
    let found = || {
        let extension = extension(&target.path).filter(|_| !target.folder)?;
        let _com = Com::start().ok()?;
        let handlers = handlers(&extension).ok()?;
        let app = |handler: &IAssocHandler| {
            // SAFETY: no preconditions.
            Some(App { id: id(handler)?, name: text(unsafe { handler.GetUIName() })? })
        };
        let mut apps: Vec<App> = handlers.iter().filter_map(app).collect();
        let default = default_program(&extension);
        let default = default
            .and_then(|program| apps.iter().position(|a| a.id.eq_ignore_ascii_case(&program)));
        if let Some(i) = default {
            apps[..=i].rotate_right(1);
        }
        Some(Suitable { apps, has_default: default.is_some() })
    };
    found().unwrap_or_default()
}

pub fn icon(id: &str, side: u32) -> Option<RgbaImage> {
    // Programs from the store have no path, but are in this folder.
    shell_picture(id, side, SIIGBF_ICONONLY)
        .or_else(|| shell_picture(&format!(r"shell:AppsFolder\{id}"), side, SIIGBF_ICONONLY))
}

/// Freed when dropped.
struct Item(*mut ITEMIDLIST);

impl Drop for Item {
    fn drop(&mut self) {
        // SAFETY: it is ours.
        unsafe { ILFree(Some(self.0)) }
    }
}

pub fn open(program: &str, paths: &[PathBuf]) -> std::result::Result<(), String> {
    let run = || -> Result<bool> {
        let _com = Com::start()?;
        let Some(extension) = paths.first().and_then(|p| extension(p)) else { return Ok(false) };
        let handlers = handlers(&extension)?;
        let handler = handlers.iter().find(|h| id(h).as_deref() == Some(program));
        let Some(handler) = handler else { return Ok(false) };
        // SAFETY: COM is started, and the items outlive their use.
        unsafe {
            let items: Vec<Item> =
                paths.iter().map(|p| Item(ILCreateFromPathW(&shell_path(p)))).collect();
            let items: Vec<&Item> = items.iter().filter(|item| !item.0.is_null()).collect();
            let pointers: Vec<*const ITEMIDLIST> =
                items.iter().map(|item| item.0.cast_const()).collect();
            let files = SHCreateShellItemArrayFromIDLists(&pointers)?;
            let data: IDataObject = files.BindToHandler(None, &BHID_DataObject)?;
            handler.Invoke(&data)?;
        }
        Ok(true)
    };
    match run() {
        Ok(true) => Ok(()),
        Ok(false) => Err("This program is no longer installed".to_owned()),
        Err(e) => Err(e.message()),
    }
}

pub fn ask(path: &Path) -> std::result::Result<(), String> {
    let path = shell_path(path);
    let question = OPENASINFO {
        pcszFile: PCWSTR(path.as_ptr()),
        pcszClass: PCWSTR::null(),
        oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_REGISTER_EXT | OAIF_EXEC,
    };
    // Cancelled by the user.
    const CANCELLED: windows::core::HRESULT = windows::core::HRESULT(0x8007_04C7_u32.cast_signed());
    let _com = Com::start().map_err(|e| e.message())?;
    // SAFETY: COM is started, and the path outlives the call.
    match unsafe { SHOpenWithDialog(None, &raw const question) } {
        Err(e) if e.code() != CANCELLED => Err(e.message()),
        _ => Ok(()),
    }
}
