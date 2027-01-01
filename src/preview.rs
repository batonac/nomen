//! Pictures of files: thumbnails, and larger ones to look at.
//!
//! Images, SVG drawings and the first page of PDFs are drawn directly. For
//! anything else, and for camera raw files, the picture is one that the file
//! contains, such as a camera's preview or an album cover.
//!
//! Thumbnails are shared with other programs through the cache described by
//! <https://specifications.freedesktop.org/thumbnail-spec/>, which also
//! supplies some that Nomen could not make itself, such as those of videos.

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

/// Side of the thumbnails in the "large" directory of the shared cache.
const THUMBNAIL_SIDE: u32 = 256;
const THUMBNAIL_DIR: &str = "large";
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
}

impl Previews {
    /// `cache` is the user's cache folder, `None` if there isn't one.
    pub fn new(cache: Option<PathBuf>) -> Self {
        Self { thumbnails: cache.map(|c| c.join("thumbnails")) }
    }

    /// Blocks. A file without a picture, or a damaged one, gives `None`.
    pub fn picture(&self, path: &Path, kind: FileKind, size: Size) -> Option<Picture> {
        if kind == FileKind::Folder {
            return None;
        }
        // Decoders meet all sorts of broken files; a bug in one of them must
        // not take the application down.
        let draw = |side| {
            catch_unwind(AssertUnwindSafe(|| draw(path, side))).ok().flatten().map(Picture::from)
        };
        match size {
            // Another program may know how to draw what Nomen can't.
            Size::Fit(side) => draw(side).or_else(|| self.load_thumbnail(path)),
            Size::Thumbnail => self.load_thumbnail(path).or_else(|| {
                let picture = draw(THUMBNAIL_SIDE)?;
                // Only a cache: failing to fill it does no harm.
                let _ = self.save_thumbnail(path, &picture);
                Some(picture)
            }),
        }
    }

    /// Where the thumbnail of `path` belongs, and the URI to label it with.
    fn slot(&self, path: &Path) -> Option<(PathBuf, String)> {
        let root = self.thumbnails.as_ref()?;
        if path.starts_with(root) {
            return None;
        }
        let uri = file_uri(path);
        let digest = Md5::digest(uri.as_bytes());
        let name: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        Some((root.join(THUMBNAIL_DIR).join(name + ".png"), uri))
    }

    fn load_thumbnail(&self, path: &Path) -> Option<Picture> {
        let (slot, _) = self.slot(path)?;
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
        let image = match frame.color_type {
            png::ColorType::Rgba => RgbaImage::from_raw(width, height, pixels)?,
            png::ColorType::Rgb => {
                DynamicImage::from(image::RgbImage::from_raw(width, height, pixels)?).into_rgba8()
            }
            _ => return None,
        };
        Some(image.into())
    }

    fn save_thumbnail(&self, path: &Path, picture: &Picture) -> Option<()> {
        let (slot, uri) = self.slot(path)?;
        let folder = slot.parent()?;
        fs::create_dir_all(folder).ok()?;
        // Renamed into place, so that nobody reads half a file.
        let file = tempfile::Builder::new().prefix("nomen-").tempfile_in(folder).ok()?;
        let mut encoder =
            png::Encoder::new(BufWriter::new(file.as_file()), picture.width, picture.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.add_text_chunk("Thumb::URI".into(), uri).ok()?;
        encoder.add_text_chunk("Thumb::MTime".into(), mtime(path)?.to_string()).ok()?;
        encoder.add_text_chunk("Software".into(), "Nomen".into()).ok()?;
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(&picture.pixels).ok()?;
        writer.finish().ok()?;
        file.persist(slot).ok()?;
        Some(())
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

fn draw(path: &Path, side: u32) -> Option<RgbaImage> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
    match extension.as_str() {
        "pdf" => draw_pdf(path, side),
        "svg" | "svgz" => draw_svg(path, side),
        // These contain a TIFF structure whose first image may be tiny.
        "cr2" | "cr3" | "nef" | "arw" | "dng" | "orf" | "rw2" | "raw" => draw_embedded(path, side),
        _ => decode(BufReader::new(File::open(path).ok()?), side)
            .or_else(|| draw_embedded(path, side)),
    }
}

/// Decode an image, turned the right way up and shrunk to fit `side`.
fn decode<R: BufRead + Seek>(data: R, side: u32) -> Option<RgbaImage> {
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

fn draw_svg(path: &Path, side: u32) -> Option<RgbaImage> {
    static FONTS: LazyLock<Arc<usvg::fontdb::Database>> = LazyLock::new(|| {
        let mut fonts = usvg::fontdb::Database::new();
        fonts.load_system_fonts();
        Arc::new(fonts)
    });
    let options = usvg::Options {
        resources_dir: path.parent().map(Path::to_owned),
        fontdb: Arc::clone(&FONTS),
        ..usvg::Options::default()
    };
    let tree = usvg::Tree::from_data(&fs::read(path).ok()?, &options).ok()?;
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
        for path in [fixture("plain.txt"), broken, dir.path().join("missing.png")] {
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
        assert_eq!(previews.load_thumbnail(&path).as_ref(), Some(&first));

        let later = UNIX_EPOCH + std::time::Duration::from_secs(5);
        File::options().write(true).open(&path).unwrap().set_modified(later).unwrap();
        assert_eq!(previews.load_thumbnail(&path), None);
    }

    #[test]
    fn cached_names_match_the_specification() {
        // The example given there.
        let previews = Previews::new(Some("/c".into()));
        let (slot, uri) = previews.slot(Path::new("/home/jens/photos/me.png")).unwrap();
        assert_eq!(uri, "file:///home/jens/photos/me.png");
        assert_eq!(slot, Path::new("/c/thumbnails/large/c6ee772d9e49320e97ec29a7eb5b1697.png"));
        assert_eq!(file_uri(Path::new("/a b/ü#.png")), "file:///a%20b/%C3%BC%23.png");
        assert!(previews.slot(&slot).is_none(), "thumbnails of thumbnails");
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
