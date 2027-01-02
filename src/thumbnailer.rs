//! Thumbnails made by the system, which knows far more formats than Nomen, and
//! more still when other programs are installed: by Quick Look on macOS, the
//! shell on Windows, and the thumbnailers of desktops on Linux.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
pub(crate) mod windows;
pub mod xdg;

use std::path::Path;

use image::RgbaImage;

/// Whether the system is asked first even for what Nomen can draw. Quick Look
/// and the shell cover everything and keep a cache. On Linux each thumbnail
/// takes starting a program, so that is left for what Nomen can't draw well.
pub const PREFERRED: bool = cfg!(any(windows, target_os = "macos"));

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Picture(RgbaImage),
    /// It should be able to handle the file, but not this one.
    Failed,
    /// It has nothing for this kind of file, or could not be asked.
    Nothing,
}

pub struct Thumbnailer {
    source: Source,
}

enum Source {
    /// For tests, which should not depend on what is installed.
    Nothing,
    Xdg(Box<xdg::Xdg>),
    #[cfg(windows)]
    Shell,
    #[cfg(target_os = "macos")]
    QuickLook,
}

impl Thumbnailer {
    /// The one of the system that Nomen is running on.
    pub fn detect() -> Self {
        #[cfg(windows)]
        let source = Source::Shell;
        #[cfg(target_os = "macos")]
        let source = Source::QuickLook;
        #[cfg(not(any(windows, target_os = "macos")))]
        let source = Source::Xdg(Box::new(xdg::Xdg::new(crate::desktop::data_dirs())));
        Self { source }
    }

    pub fn nothing() -> Self {
        Self { source: Source::Nothing }
    }

    pub fn xdg(xdg: xdg::Xdg) -> Self {
        Self { source: Source::Xdg(Box::new(xdg)) }
    }

    /// A picture of the file that fits a square of this size. Blocks.
    pub fn picture(&self, path: &Path, side: u32) -> Outcome {
        match &self.source {
            Source::Nothing => Outcome::Nothing,
            Source::Xdg(xdg) => xdg.picture(path, side),
            #[cfg(windows)]
            Source::Shell => {
                windows::picture(path, side).map_or(Outcome::Nothing, Outcome::Picture)
            }
            #[cfg(target_os = "macos")]
            Source::QuickLook => {
                macos::picture(path, side).map_or(Outcome::Nothing, Outcome::Picture)
            }
        }
    }
}

/// Turn blue, green, red and alpha, which the others were multiplied by, into
/// straight red, green, blue and alpha.
#[cfg(any(windows, test))]
fn straighten(data: &mut [u8]) {
    // Formats without transparency leave it at zero.
    let opaque = data.as_chunks::<4>().0.iter().all(|p| p[3] == 0);
    for pixel in data.as_chunks_mut::<4>().0 {
        let [b, g, r, a] = *pixel;
        let undo = |c: u8| match a {
            0 | 255 => c,
            _ => u8::try_from(u32::from(c) * 255 / u32::from(a)).unwrap_or(255),
        };
        *pixel = [undo(r), undo(g), undo(b), if opaque { 255 } else { a }];
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_bitmaps_become_ordinary_pixels() {
        let mut data = [10, 20, 30, 255, 64, 0, 128, 128, 0, 0, 0, 0];
        super::straighten(&mut data);
        assert_eq!(data, [30, 20, 10, 255, 255, 0, 127, 128, 0, 0, 0, 0]);
        let mut opaque = [1, 2, 3, 0];
        super::straighten(&mut opaque);
        assert_eq!(opaque, [3, 2, 1, 255]);
    }
}
