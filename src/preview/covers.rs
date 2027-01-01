//! Pictures that documents carry for the purpose: the thumbnail that an office
//! suite stored, the cover of a book, or the first page of a comic.

use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::path::Path;

use image::RgbaImage;
use roxmltree::Document;
use zip::ZipArchive;

use super::decode;

/// Keeps a hostile file from claiming all memory.
const MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The best one first.
const NAMES: [&str; 12] = [
    // Krita, OpenRaster
    "mergedimage.png",
    "preview.png",
    // OpenDocument
    "Thumbnails/thumbnail.png",
    // Office Open XML
    "docProps/thumbnail.jpeg",
    "docProps/thumbnail.jpg",
    "docProps/thumbnail.png",
    // Pages, Numbers and Keynote
    "preview.jpg",
    "QuickLook/Thumbnail.jpg",
    "QuickLook/Preview.jpg",
    // 3D models
    "Metadata/thumbnail.png",
    "Metadata/plate_1.png",
    // Sketch
    "previews/preview.png",
];

type Archive = ZipArchive<BufReader<File>>;

/// Whether files with this extension are archives that may have one.
pub fn may_have_cover(extension: &str) -> bool {
    matches!(
        extension,
        "odt"
            | "ods"
            | "odp"
            | "odg"
            | "odf"
            | "ott"
            | "ots"
            | "otp"
            | "otg"
            | "docx"
            | "docm"
            | "dotx"
            | "xlsx"
            | "xlsm"
            | "xltx"
            | "pptx"
            | "pptm"
            | "potx"
            | "ppsx"
            | "pages"
            | "numbers"
            | "key"
            | "kra"
            | "ora"
            | "sketch"
            | "3mf"
            | "epub"
            | "cbz"
    )
}

pub fn cover(path: &Path, extension: &str, side: u32) -> Option<RgbaImage> {
    let mut archive = ZipArchive::new(BufReader::new(File::open(path).ok()?)).ok()?;
    let name = match extension {
        "epub" => book_cover(&mut archive)?,
        "cbz" => first_page(&archive)?,
        _ => NAMES.iter().find(|name| archive.index_for_name(name).is_some())?.to_string(),
    };
    decode(Cursor::new(read(&mut archive, &name)?), side)
}

fn read(archive: &mut Archive, name: &str) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    archive.by_name(name).ok()?.take(MAX_BYTES).read_to_end(&mut data).ok()?;
    Some(data)
}

fn first_page(archive: &Archive) -> Option<String> {
    let is_page = |name: &str| {
        let name = name.to_lowercase();
        // macOS adds files that only look like pictures.
        !name.starts_with("__macosx/")
            && [".jpg", ".jpeg", ".png", ".webp", ".gif", ".bmp"].iter().any(|e| name.ends_with(e))
    };
    let names = archive.file_names().filter_map(Result::ok).filter(|name| is_page(name));
    names.min_by_key(|name| name.to_lowercase()).map(Into::into)
}

/// Books say which of their pictures is the cover, in one of several ways.
fn book_cover(archive: &mut Archive) -> Option<String> {
    let text = |data: Vec<u8>| String::from_utf8(data).ok();
    let container = text(read(archive, "META-INF/container.xml")?)?;
    let container = parse(&container)?;
    let package = container.descendants().find_map(|n| n.attribute("full-path"))?;
    let contents = text(read(archive, package)?)?;
    let contents = parse(&contents)?;

    let items = || contents.descendants().filter(|n| n.tag_name().name() == "item");
    let is_picture = |n: &roxmltree::Node| {
        n.attribute("media-type").is_some_and(|kind| kind.starts_with("image/"))
    };
    let named = contents
        .descendants()
        .find(|n| n.tag_name().name() == "meta" && n.attribute("name") == Some("cover"))
        .and_then(|n| n.attribute("content"));
    let marked = |n: &roxmltree::Node| {
        n.attribute("properties").is_some_and(|p| p.split(' ').any(|p| p == "cover-image"))
    };
    let item = items()
        .find(marked)
        .or_else(|| items().find(|n| is_picture(n) && n.attribute("id") == named))
        .or_else(|| {
            let called_cover = |n: &roxmltree::Node| {
                [n.attribute("id"), n.attribute("href")]
                    .iter()
                    .flatten()
                    .any(|name| name.to_lowercase().contains("cover"))
            };
            items().find(|n| is_picture(n) && called_cover(n))
        })?;

    let link = percent_encoding::percent_decode_str(item.attribute("href")?).decode_utf8().ok()?;
    // Relative to the file that says so.
    let mut parts: Vec<&str> = package.split('/').collect();
    parts.pop();
    for part in link.split('/') {
        match part {
            "." => {}
            ".." => drop(parts.pop()),
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

fn parse(text: &str) -> Option<Document<'_>> {
    let options = roxmltree::ParsingOptions { allow_dtd: true, ..Default::default() };
    Document::parse_with_options(text.trim_start_matches('\u{feff}'), options).ok()
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use zip::write::SimpleFileOptions;

    use super::*;

    const PICTURE: &[u8] = include_bytes!("../../ui/icons/nomen.png");

    fn archive(path: &Path, files: &[(&str, &[u8])]) {
        let mut archive = zip::ZipWriter::new(File::create(path).unwrap());
        for (name, data) in files {
            archive.start_file(*name, SimpleFileOptions::default()).unwrap();
            archive.write_all(data).unwrap();
        }
        archive.finish().unwrap();
    }

    #[test]
    fn documents_books_and_comics_have_covers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let has = |extension| cover(&path, extension, 32).is_some_and(|c| c.width() == 32);

        archive(&path, &[("content.xml", b"<x/>"), ("Thumbnails/thumbnail.png", PICTURE)]);
        assert!(has("odt"));
        archive(&path, &[("word/document.xml", b"<x/>")]);
        assert!(!has("docx"));

        archive(&path, &[("10.png", b"no"), ("02.PNG", PICTURE), ("__MACOSX/01.png", b"no")]);
        assert!(has("cbz"));

        let container = br#"<container xmlns="urn:x"><rootfiles>
            <rootfile full-path="OPS/book.opf"/></rootfiles></container>"#;
        for book in [
            r#"<item id="a" href="../art/the%20front.png" media-type="image/png" properties="x cover-image"/>"#,
            r#"<meta name="cover" content="b"/><item id="a" href="x.png" media-type="image/png"/>
               <item id="b" href="./../art/the%20front.png" media-type="image/png"/>"#,
            r#"<item id="my-Cover" href="../art/the front.png" media-type="image/png"/>"#,
        ] {
            let book = format!("<package>{book}</package>");
            let files: [(&str, &[u8]); 3] = [
                ("META-INF/container.xml", container),
                ("OPS/book.opf", book.as_bytes()),
                ("art/the front.png", PICTURE),
            ];
            archive(&path, &files);
            assert!(has("epub"), "{book}");
        }
    }
}
