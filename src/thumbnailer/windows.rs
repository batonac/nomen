//! The shell, which shows the same thumbnails in Explorer, including those
//! that programs have installed handlers for.

use std::ffi::c_void;
use std::path::Path;

use image::RgbaImage;
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, ReleaseDC,
};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF, SIIGBF_THUMBNAILONLY,
};
use windows::core::HSTRING;

use crate::places::Com;

pub fn picture(path: &Path, side: u32) -> Option<RgbaImage> {
    // The shell doesn't understand any other slashes. And rather nothing than
    // the icon of its type.
    shell_picture(&path.to_str()?.replace('/', "\\"), side, SIIGBF_THUMBNAILONLY)
}

/// A picture of anything that the shell has a name for.
pub(crate) fn shell_picture(name: &str, side: u32, flags: SIIGBF) -> Option<RgbaImage> {
    let _com = Com::start().ok()?;
    let name = HSTRING::from(name);
    let side = i32::try_from(side).ok()?;
    // SAFETY: COM is initialised, and the bitmap is ours to delete.
    unsafe {
        let item: IShellItemImageFactory = SHCreateItemFromParsingName(&name, None).ok()?;
        let bitmap = item.GetImage(SIZE { cx: side, cy: side }, flags).ok()?;
        let picture = pixels(bitmap);
        let _ = DeleteObject(bitmap.into());
        picture
    }
}

/// # Safety
/// `bitmap` has to be a valid bitmap.
unsafe fn pixels(bitmap: HBITMAP) -> Option<RgbaImage> {
    let mut about = BITMAP::default();
    // SAFETY: there is room for what is written, as said by the sizes.
    let mut data = unsafe {
        let size = i32::try_from(size_of::<BITMAP>()).ok()?;
        if GetObjectW(bitmap.into(), size, Some((&raw mut about).cast::<c_void>())) == 0 {
            return None;
        }
        let (width, height) = (about.bmWidth, about.bmHeight);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).ok()?,
                biWidth: width,
                // From the top to the bottom.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut data = vec![0_u8; usize::try_from(i64::from(width) * i64::from(height) * 4).ok()?];
        let screen = GetDC(None);
        let lines = GetDIBits(
            screen,
            bitmap,
            0,
            u32::try_from(height).ok()?,
            Some(data.as_mut_ptr().cast()),
            &raw mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, screen);
        if lines != height {
            return None;
        }
        data
    };
    super::straighten(&mut data);
    RgbaImage::from_raw(about.bmWidth.try_into().ok()?, about.bmHeight.try_into().ok()?, data)
}
