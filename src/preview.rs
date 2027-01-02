//! Pictures of files: thumbnails, and larger ones to look at.
//!
//! Nomen draws images, SVG drawings, the first page of PDFs and the beginning
//! of text files itself, and finds the pictures that files contain, such as a
//! camera's preview, an album cover or the cover of a book. For the rest there
//! is the [`Thumbnailer`] of the system.
//!
//! Thumbnails are shared with other programs through the cache described by
//! <https://specifications.freedesktop.org/thumbnail-spec/>.

mod covers;

use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Cursor, Read, Seek};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::UNIX_EPOCH;

use exiftool_rs::{ExifTool, Options, Value};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::Pdf;
use hayro::vello_cpu::color::palette::css::WHITE;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageReader, RgbaImage};
use md5::{Digest, Md5};
use resvg::{tiny_skia, usvg};

use crate::model::FileKind;
use crate::thumbnailer::{self, Outcome, Thumbnailer};

/// The sizes in the shared cache, and the folders for them.
const CACHED: [(u32, &str); 3] = [(256, "large"), (512, "x-large"), (1024, "xx-large")];
const THUMBNAIL_SIDE: u32 = CACHED[0].0;
/// Where to remember which files the system can't make a thumbnail of.
const FAILED_DIR: &str = concat!("fail/nomen-", env!("CARGO_PKG_VERSION"));
/// Keeps a corrupt or hostile file from claiming all memory.
const MAX_DECODED_BYTES: u64 = 1 << 30;
const MAX_TEXT_BYTES: u64 = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    Thumbnail,
    /// No larger than this many pixels either way.
    Fit(u32),
}

/// Straight (not premultiplied) RGBA pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl From<RgbaImage> for Picture {
    fn from(image: RgbaImage) -> Self {
        Self { width: image.width(), height: image.height(), pixels: image.into_raw() }
    }
}

pub struct Previews {
    thumbnails: Option<PathBuf>,
    system: Thumbnailer,
}

impl Previews {
    /// With everything that the system offers.
    pub fn detect() -> Self {
        Self { system: Thumbnailer::detect(), ..Self::new(dirs::cache_dir()) }
    }

    /// Without any help of the system. `cache` is the user's cache folder,
    /// `None` if there isn't one.
    pub fn new(cache: Option<PathBuf>) -> Self {
        Self { thumbnails: cache.map(|c| c.join("thumbnails")), system: Thumbnailer::nothing() }
    }

    pub fn with_system(self, system: Thumbnailer) -> Self {
        Self { system, ..self }
    }

    /// Blocks. A file without a picture, or a damaged one, gives `None`.
    pub fn picture(&self, path: &Path, kind: FileKind, size: Size) -> Option<Picture> {
        if kind == FileKind::Folder || !fs::metadata(path).ok()?.is_file() {
            return None;
        }
        let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
        let extension = extension.to_lowercase();
        // Decoders meet all sorts of broken files; a bug in one of them must
        // not take the application down.
        let guard = |draw: &dyn Fn() -> Option<RgbaImage>| {
            catch_unwind(AssertUnwindSafe(draw)).ok().flatten()
        };
        let own = |side| guard(&|| draw(path, &extension, side));
        let is_text = || extension != "svg" && text(path).is_some();
        // What the system makes is limited in size, which matters for a photo,
        // but not for the small picture that a document contains.
        let limited = size == Size::Thumbnail || covers::may_have_cover(&extension);
        let own_first = draws_well(&extension, kind) && !(thumbnailer::PREFERRED && limited);
        match size {
            Size::Thumbnail => {
                if let Some(picture) = self.load_thumbnail(path, THUMBNAIL_SIDE) {
                    return Some(picture.into());
                }
                let side = THUMBNAIL_SIDE;
                // Videos and TypeScript share an extension.
                let system = || {
                    let mistaken = kind == FileKind::Video && is_text();
                    (!mistaken).then(|| self.ask_system(path, side)).flatten()
                };
                let picture = if own_first {
                    own(side).or_else(system)
                } else {
                    system().or_else(|| own(side))
                };
                if let Some(picture) = picture {
                    // Only a cache: failing to fill it does no harm.
                    let _ = self.save_thumbnail(path, &picture, THUMBNAIL_SIDE);
                    return Some(picture.into());
                }
                // Not for other programs, which may not expect one.
                guard(&|| draw_text(&text(path)?, side)).map(Picture::from)
            }
            Size::Fit(side) => {
                // There is a better way to show text than as a picture.
                let system = || (!is_text()).then(|| self.load_or_ask_system(path, side)).flatten();
                let picture = if own_first {
                    own(side).or_else(system)
                } else {
                    system().or_else(|| own(side))
                };
                // A small one is better than none.
                picture.or_else(|| self.load_thumbnail(path, 0)).map(Picture::from)
            }
        }
    }

    /// Like [`Self::ask_system`], keeping the result, which took a while.
    fn load_or_ask_system(&self, path: &Path, side: u32) -> Option<RgbaImage> {
        let sizes = CACHED.map(|(size, _)| size);
        let size = sizes.into_iter().find(|s| *s >= side).unwrap_or(sizes[sizes.len() - 1]);
        self.load_thumbnail(path, size).or_else(|| {
            let picture = self.ask_system(path, size)?;
            let _ = self.save_thumbnail(path, &picture, size);
            Some(picture)
        })
    }

    fn ask_system(&self, path: &Path, side: u32) -> Option<RgbaImage> {
        let failure = self.slot(path, FAILED_DIR);
        if failure.as_ref().is_some_and(|(slot, _)| read_cached(slot, path).is_some()) {
            return None;
        }
        match self.system.picture(path, side) {
            Outcome::Picture(picture) => Some(picture),
            Outcome::Failed => {
                // An empty picture, until the file changes.
                let _ = self.save(path, &RgbaImage::new(1, 1), FAILED_DIR);
                None
            }
            Outcome::Nothing => None,
        }
    }

    /// Where the thumbnail of `path` belongs, and the URI to label it with.
    fn slot(&self, path: &Path, folder: &str) -> Option<(PathBuf, String)> {
        let root = self.thumbnails.as_ref()?;
        if path.starts_with(root) {
            return None;
        }
        let uri = file_uri(path);
        let digest = Md5::digest(uri.as_bytes());
        let name: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Some((root.join(folder).join(name + ".png"), uri))
    }

    /// The smallest one made for at least this size, or the largest of all if
    /// that is zero. It has no more than that size if it isn't.
    fn load_thumbnail(&self, path: &Path, side: u32) -> Option<RgbaImage> {
        let load = |folder| read_cached(&self.slot(path, folder)?.0, path);
        if side == 0 {
            return CACHED.iter().rev().find_map(|(_, folder)| load(folder));
        }
        let image = CACHED.iter().filter(|(s, _)| *s >= side).find_map(|(_, folder)| load(folder));
        image.map(|image| shrink(image.into(), side).into_rgba8())
    }

    /// `side` is the one it was made for.
    fn save_thumbnail(&self, path: &Path, picture: &RgbaImage, side: u32) -> Option<()> {
        let (_, folder) = CACHED.iter().find(|(s, _)| *s == side)?;
        self.save(path, picture, folder)
    }

    fn save(&self, path: &Path, picture: &RgbaImage, folder: &str) -> Option<()> {
        let (slot, uri) = self.slot(path, folder)?;
        let folder = slot.parent()?;
        fs::create_dir_all(folder).ok()?;
        // Renamed into place, so that nobody reads half a file.
        let file = tempfile::Builder::new().prefix("nomen-").tempfile_in(folder).ok()?;
        let mut encoder =
            png::Encoder::new(BufWriter::new(file.as_file()), picture.width(), picture.height());
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.add_text_chunk("Thumb::URI".into(), uri).ok()?;
        encoder.add_text_chunk("Thumb::MTime".into(), mtime(path)?.to_string()).ok()?;
        encoder.add_text_chunk("Software".into(), "Nomen".into()).ok()?;
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(picture).ok()?;
        writer.finish().ok()?;
        file.persist(slot).ok()?;
        Some(())
    }
}

/// A file from the cache, unless it was made for an older version of `path`.
fn read_cached(slot: &Path, path: &Path) -> Option<RgbaImage> {
    let mut decoder = png::Decoder::new(BufReader::new(File::open(slot).ok()?));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let text = &reader.info().uncompressed_latin1_text;
    let made_for = text.iter().find(|t| t.keyword == "Thumb::MTime")?.text.clone();
    if made_for != mtime(path)?.to_string() {
        return None;
    }
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut pixels).ok()?;
    pixels.truncate(frame.buffer_size());
    let (width, height) = (frame.width, frame.height);
    match frame.color_type {
        png::ColorType::Rgba => RgbaImage::from_raw(width, height, pixels),
        png::ColorType::Rgb => {
            Some(DynamicImage::from(image::RgbImage::from_raw(width, height, pixels)?).into_rgba8())
        }
        _ => None,
    }
}

/// In seconds, as the thumbnail specification wants it.
fn mtime(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_secs())
}

/// Escaped exactly as GLib does it, or other programs would look for the
/// thumbnail under another name.
pub fn file_uri(path: &Path) -> String {
    let mut uri = "file://".to_owned();
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&byte) {
            uri.push(byte.into());
        } else {
            uri += &format!("%{byte:02X}");
        }
    }
    uri
}

/// Whether Nomen is as good at this as a program made for it.
fn draws_well(extension: &str, kind: FileKind) -> bool {
    // The cover is the only picture there is of a song.
    kind == FileKind::Audio
        || is_raw(extension)
        || covers::may_have_cover(extension)
        || matches!(
            extension,
            "pdf"
                | "svg"
                | "svgz"
                | "jpg"
                | "jpeg"
                | "png"
                | "gif"
                | "webp"
                | "bmp"
                | "tif"
                | "tiff"
                | "ico"
                | "tga"
                | "qoi"
                | "pbm"
                | "pgm"
                | "ppm"
                | "pnm"
        )
}

/// These contain a TIFF structure whose first image may be tiny.
fn is_raw(extension: &str) -> bool {
    matches!(extension, "cr2" | "cr3" | "nef" | "arw" | "dng" | "orf" | "rw2" | "raw")
}

fn draw(path: &Path, extension: &str, side: u32) -> Option<RgbaImage> {
    match extension {
        "pdf" => draw_pdf(path, side),
        "svg" | "svgz" => draw_svg(&fs::read(path).ok()?, path.parent(), side),
        _ if is_raw(extension) => draw_embedded(path, side),
        _ if covers::may_have_cover(extension) => covers::cover(path, extension, side),
        _ => decode(BufReader::new(File::open(path).ok()?), side)
            .or_else(|| draw_embedded(path, side)),
    }
}

/// Decode an image, turned the right way up and shrunk to fit `side`.
pub(crate) fn decode<R: BufRead + Seek>(data: R, side: u32) -> Option<RgbaImage> {
    let mut reader = ImageReader::new(data).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = shrink(DynamicImage::from_decoder(decoder).ok()?, side);
    image.apply_orientation(orientation);
    Some(image.into_rgba8())
}

/// The icon of a program.
pub(crate) fn icon(path: &Path, side: u32) -> Option<RgbaImage> {
    let data = fs::read(path).ok()?;
    if path.extension().is_some_and(|e| e == "svg" || e == "svgz") {
        return draw_svg(&data, path.parent(), side);
    }
    decode(Cursor::new(data), side)
}

fn shrink(image: DynamicImage, side: u32) -> DynamicImage {
    if image.width().max(image.height()) > side { image.thumbnail(side, side) } else { image }
}

/// The best picture contained in the file.
fn draw_embedded(path: &Path, side: u32) -> Option<RgbaImage> {
    let options = Options { binary: true, duplicates: true, ..Options::default() };
    let tags = ExifTool::with_options(options).extract_info(path).ok()?;
    let mut pictures: Vec<(u32, &[u8])> = tags
        .iter()
        .filter(|t| {
            ["ThumbnailImage", "PreviewImage", "JpgFromRaw", "OtherImage", "Picture", "CoverArt"]
                .iter()
                .any(|name| t.name.contains(name))
        })
        .filter_map(|t| match &t.raw_value {
            Value::Binary(data) => {
                let reader = ImageReader::new(Cursor::new(data.as_slice()));
                let (w, h) = reader.with_guessed_format().ok()?.into_dimensions().ok()?;
                Some((w.max(h), data.as_slice()))
            }
            _ => None,
        })
        .collect();
    // The smallest that is large enough, or else the largest.
    pictures.sort_by_key(|(size, _)| (*size < side, size.abs_diff(side)));
    let image = pictures.iter().find_map(|(_, data)| decode(Cursor::new(*data), side))?;

    let turned = tags.iter().find(|t| t.name == "Orientation" && t.group.family1 == "IFD0");
    let turned =
        turned.and_then(|t| Orientation::from_exif(t.raw_value.as_u64()?.try_into().ok()?));
    let mut image = DynamicImage::from(image);
    image.apply_orientation(turned.unwrap_or(Orientation::NoTransforms));
    Some(image.into_rgba8())
}

fn draw_pdf(path: &Path, side: u32) -> Option<RgbaImage> {
    let pdf = Pdf::new(fs::read(path).ok()?).ok()?;
    let page = pdf.pages().first()?;
    let (width, height) = page.render_dimensions();
    let scale = side as f32 / width.max(height).max(1.0);
    let pixmap = hayro::render(
        page,
        &hayro::RenderCache::new(),
        &InterpreterSettings::default(),
        &hayro::RenderSettings::default(),
        &hayro::PixmapSettings { x_scale: scale, y_scale: scale, bg_color: WHITE },
    );
    // Opaque, so that premultiplied and straight alpha are the same.
    let (width, height) = (pixmap.width().into(), pixmap.height().into());
    RgbaImage::from_raw(width, height, pixmap.data_as_u8_slice().to_vec())
}

/// The beginning of a text, as if it were printed.
fn draw_text(text: &str, side: u32) -> Option<RgbaImage> {
    const LINES: usize = 23;
    const COLUMNS: usize = 32;
    let mut page = String::from(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="300" height="400">
        <rect x="1" y="1" width="298" height="398" fill="#fff" stroke="#bbb" stroke-width="2"/>
        <g font-family="monospace" font-size="14" fill="#333" xml:space="preserve">"##,
    );
    for (i, line) in text.lines().take(LINES).enumerate() {
        page += &format!(r#"<text x="14" y="{}">"#, 28 + i * 16);
        for c in line
            .chars()
            .take(COLUMNS)
            .filter(|c| !c.is_control() && !matches!(c, '\u{fffe}' | '\u{ffff}'))
        {
            match c {
                '&' => page += "&amp;",
                '<' => page += "&lt;",
                '>' => page += "&gt;",
                c => page.push(c),
            }
        }
        page += "</text>";
    }
    page += "</g></svg>";
    draw_svg(page.as_bytes(), None, side)
}

fn draw_svg(data: &[u8], folder: Option<&Path>, side: u32) -> Option<RgbaImage> {
    static FONTS: LazyLock<Arc<usvg::fontdb::Database>> = LazyLock::new(|| {
        let mut fonts = usvg::fontdb::Database::new();
        fonts.load_system_fonts();
        Arc::new(fonts)
    });
    let options = usvg::Options {
        resources_dir: folder.map(Path::to_owned),
        fontdb: Arc::clone(&FONTS),
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_data(data, &options).ok()?;
    let size = tree.size();
    let scale = side as f32 / size.width().max(size.height());
    let (width, height) = ((size.width() * scale).ceil(), (size.height() * scale).ceil());
    let mut pixmap = tiny_skia::Pixmap::new(width as u32, height as u32)?;
    resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    let (width, height) = (pixmap.width(), pixmap.height());
    RgbaImage::from_raw(width, height, pixmap.take_demultiplied())
}

/// The beginning of a text file. Files that aren't text give `None`.
pub fn text(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path).ok()?.take(MAX_TEXT_BYTES).read_to_end(&mut bytes).ok()?;
    // The beginning of a PDF can pass for text.
    if bytes.contains(&0) || bytes.starts_with(b"%PDF") {
        return None;
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        // The limit may have cut a character in half.
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    Some(text.replace('\t', "    "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("nomen-test-fixtures").join(name)
    }

    fn sides(p: &Picture) -> u32 {
        assert_eq!(p.pixels.len(), (p.width * p.height * 4) as usize);
        p.width.max(p.height)
    }

    #[test]
    fn images_drawings_and_pdfs_are_drawn_to_size() {
        let dir = tempfile::tempdir().unwrap();
        let svg = dir.path().join("a.svg");
        let source = r#"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="10">
            <rect width="20" height="10" fill="red" fill-opacity="0.5"/></svg>"#;
        fs::write(&svg, source).unwrap();

        let previews = Previews::new(None);
        for (path, kind) in [
            (fixture("photo.jpg"), FileKind::Image),
            (fixture("document.pdf"), FileKind::Document),
            (svg.clone(), FileKind::Image),
        ] {
            let picture = previews.picture(&path, kind, Size::Fit(300)).unwrap();
            assert_eq!(sides(&picture), 300, "{}", path.display());
        }
        let picture = previews.picture(&svg, FileKind::Image, Size::Fit(40)).unwrap();
        assert_eq!((picture.width, picture.height), (40, 20));
        assert_eq!(picture.pixels[..3], [255, 0, 0], "the colour must not be premultiplied");
    }

    #[test]
    fn files_without_a_picture_have_none() {
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("broken.jpg");
        fs::write(&broken, b"\xff\xd8\xff\xe0 not really").unwrap();
        let previews = Previews::new(None);
        for path in [broken, dir.path().join("missing.png")] {
            assert_eq!(previews.picture(&path, FileKind::Image, Size::Thumbnail), None);
        }
    }

    #[test]
    fn thumbnails_are_cached_until_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a photo.jpg");
        fs::copy(fixture("photo.jpg"), &path).unwrap();
        let previews = Previews::new(Some(dir.path().join("cache")));

        let first = previews.picture(&path, FileKind::Image, Size::Thumbnail).unwrap();
        assert_eq!(sides(&first), THUMBNAIL_SIDE);
        assert_eq!(previews.load_thumbnail(&path, 256).map(Picture::from), Some(first));

        let later = UNIX_EPOCH + std::time::Duration::from_secs(5);
        File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
        assert_eq!(previews.load_thumbnail(&path, 256), None);
    }

    #[test]
    fn larger_thumbnails_will_do() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("video.mp4");
        fs::write(&path, [0; 9]).unwrap();
        let previews = Previews::new(Some(dir.path().join("cache")));
        assert_eq!(previews.picture(&path, FileKind::Video, Size::Thumbnail), None);
        previews.save_thumbnail(&path, &RgbaImage::new(512, 256), 512).unwrap();
        let picture = previews.picture(&path, FileKind::Video, Size::Thumbnail).unwrap();
        assert_eq!((picture.width, picture.height), (256, 128));
        let picture = previews.picture(&path, FileKind::Video, Size::Fit(900)).unwrap();
        assert_eq!(sides(&picture), 512, "the largest there is");
    }

    #[test]
    fn text_has_a_thumbnail_that_is_not_shared() {
        let dir = tempfile::tempdir().unwrap();
        let previews = Previews::new(Some(dir.path().into()));
        let path = fixture("plain.txt");
        let page = previews.picture(&path, FileKind::Document, Size::Thumbnail).unwrap();
        assert_eq!((page.width, page.height), (192, 256));
        assert!(!dir.path().join("thumbnails").exists());
        // In the sidebar it is shown as text.
        assert_eq!(previews.picture(&path, FileKind::Document, Size::Fit(300)), None);
        assert!(draw_text("<&>\u{1}\u{fffe}", 64).is_some_and(|p| p.height() == 64));
    }

    #[test]
    #[cfg(unix)]
    fn the_system_is_asked_once() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        for folder in ["mime", "thumbnailers"] {
            fs::create_dir(data.join(folder)).unwrap();
        }
        fs::write(data.join("mime/globs2"), "50:video/mp4:*.mp4\n50:video/mp2t:*.ts\n").unwrap();
        let program = data.join("program");
        fs::write(&program, "#!/bin/sh\ncat \"$1\" > \"$2\"").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let entry = format!(
            "[Thumbnailer Entry]\nExec={} %i %o\nMimeType=video/mp4;video/mp2t;",
            program.display()
        );
        fs::write(data.join("thumbnailers/a.thumbnailer"), entry).unwrap();
        let system = Thumbnailer::xdg(crate::thumbnailer::xdg::Xdg::new(vec![data.into()]));
        let cache = data.join("cache");
        let previews = Previews::new(Some(cache.clone())).with_system(system);
        let count = |folder: &str| {
            fs::read_dir(cache.join("thumbnails").join(folder)).map_or(0, Iterator::count)
        };

        // The program copies its input, so this is a video that has a picture.
        let good = data.join("good.mp4");
        fs::write(&good, include_bytes!("../ui/icons/nomen.png")).unwrap();
        assert!(previews.picture(&good, FileKind::Video, Size::Thumbnail).is_some());
        assert!(previews.picture(&good, FileKind::Video, Size::Fit(400)).is_some());
        assert_eq!((count("large"), count("x-large"), count(FAILED_DIR)), (1, 1, 0));

        let bad = data.join("bad.mp4");
        fs::write(&bad, [0; 9]).unwrap();
        let code = data.join("code.ts");
        fs::write(&code, "let a = 1;").unwrap();
        assert_eq!(previews.picture(&bad, FileKind::Video, Size::Thumbnail), None);
        assert!(previews.picture(&code, FileKind::Video, Size::Thumbnail).is_some());
        assert_eq!(count(FAILED_DIR), 1, "only the video is remembered");
    }

    #[test]
    fn cached_names_match_the_specification() {
        // The example given there.
        let previews = Previews::new(Some("/c".into()));
        let (slot, uri) = previews.slot(Path::new("/home/jens/photos/me.png"), "large").unwrap();
        assert_eq!(uri, "file:///home/jens/photos/me.png");
        assert_eq!(slot, Path::new("/c/thumbnails/large/c6ee772d9e49320e97ec29a7eb5b1697.png"));
        assert_eq!(file_uri(Path::new("/a b/ü#.png")), "file:///a%20b/%C3%BC%23.png");
        assert!(previews.slot(&slot, "large").is_none(), "thumbnails of thumbnails");
    }

    #[test]
    fn only_text_is_shown_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.md");
        fs::write(&path, "ü".repeat(20_000)).unwrap();
        assert!(text(&path).unwrap().chars().all(|c| c == 'ü'));
        assert!(text(&fixture("plain.txt")).is_some());
        assert_eq!(text(&fixture("photo.jpg")), None);
        assert_eq!(text(dir.path()), None);
    }
}
