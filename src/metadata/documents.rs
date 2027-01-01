//! The properties that office documents keep about themselves, as shown by
//! LibreOffice and Microsoft Office under "Properties" and "Info".
//!
//! E-books are made in much the same way, and are also read and written here.
//!
//! These formats are ZIP archives. OpenDocument has the properties in
//! `meta.xml`, Office Open XML in `docProps/core.xml`, and [`epub`] says where.
//! Only these are changed, and in them only what was asked for; the rest of the
//! archive is copied as it is.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use roxmltree::{Document, Node};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use super::epub;
use super::xml::{apply, element, escape, insert, parse, text_of};
use crate::model::{Tag, TagWrite, split_tags};

/// The XMP tags under which the properties are known. "Subject" are the
/// keywords, as in all other files.
const KEYS: [&str; 4] = ["Title", "Creator", "Description", "Subject"];

const MAX_BYTES: u64 = 16 * 1024 * 1024;

const DC: &str = "http://purl.org/dc/elements/1.1/";
const ODF_META: &str = "urn:oasis:names:tc:opendocument:xmlns:meta:1.0";
const ODF_OFFICE: &str = "urn:oasis:names:tc:opendocument:xmlns:office:1.0";
const CORE: &str = "http://schemas.openxmlformats.org/package/2006/metadata/core-properties";
const RELATIONSHIPS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const CONTENT_TYPES: &str = "http://schemas.openxmlformats.org/package/2006/content-types";

type Archive = ZipArchive<BufReader<File>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    OpenDocument,
    OpenXml,
    Epub,
}

fn format(path: &Path) -> Option<Format> {
    let extension = path.extension()?.to_str()?.to_lowercase();
    Some(match extension.as_str() {
        "odt" | "ott" | "ods" | "ots" | "odp" | "otp" | "odg" | "otg" | "odf" => {
            Format::OpenDocument
        }
        "docx" | "docm" | "dotx" | "dotm" | "xlsx" | "xlsm" | "xlsb" | "xltx" | "xltm" | "pptx"
        | "pptm" | "potx" | "potm" | "ppsx" | "ppsm" => Format::OpenXml,
        "epub" => Format::Epub,
        _ => return None,
    })
}

/// Going by its name.
pub fn is_document(path: &Path) -> bool {
    format(path).is_some()
}

/// Whether it is an e-book rather than an office document.
pub fn is_book(path: &Path) -> bool {
    format(path) == Some(Format::Epub)
}

/// Whether the document has room for this XMP tag.
pub fn has_room(path: &Path, key: &str) -> bool {
    match format(path) {
        Some(Format::Epub) => epub::KEYS.contains(&key),
        Some(_) => KEYS.contains(&key),
        None => false,
    }
}

impl Format {
    /// The namespace, its usual prefix and the name of the element for a key.
    fn element(self, key: &str) -> Option<(&'static str, &'static str, &'static str)> {
        Some(match (self, key) {
            (_, "Title") => (DC, "dc", "title"),
            (_, "Description") => (DC, "dc", "description"),
            // There, "creator" is whoever saved the document last.
            (Self::OpenDocument, "Creator") => (ODF_META, "meta", "initial-creator"),
            (Self::OpenDocument, "Subject") => (ODF_META, "meta", "keyword"),
            (Self::OpenXml, "Creator") => (DC, "dc", "creator"),
            (Self::OpenXml, "Subject") => (CORE, "cp", "keywords"),
            _ => return None,
        })
    }

    /// The element that contains the properties.
    fn container<'a, 'b>(self, xml: &'a Document<'b>) -> Option<Node<'a, 'b>> {
        match self {
            Self::OpenDocument => {
                xml.root_element().children().find(|n| n.has_tag_name((ODF_OFFICE, "meta")))
            }
            Self::OpenXml => {
                Some(xml.root_element()).filter(|n| n.has_tag_name((CORE, "coreProperties")))
            }
            // That does all of it.
            Self::Epub => None,
        }
    }
}

/// The properties of a document that has any, or `None` if it can't be read.
pub fn read(path: &Path) -> Option<Vec<Tag>> {
    let format = format(path)?;
    let mut archive = open(path).ok()?;
    let part = find_part(&mut archive, format).ok()??;
    let text = read_part(&mut archive, &part).ok()?;
    if format == Format::Epub {
        let tag =
            |(key, value): (&str, String)| Tag { namespace: "XMP".into(), key: key.into(), value };
        return Some(epub::read(&text)?.into_iter().map(tag).collect());
    }
    let xml = parse(&text).ok()?;
    let container = format.container(&xml)?;
    let tag = |key: &str| {
        let (namespace, _, name) = format.element(key)?;
        let values = container.children().filter(|n| n.has_tag_name((namespace, name)));
        let values: Vec<String> = values.map(text_of).collect();
        let value = if key == "Subject" {
            values.iter().flat_map(|v| split_tags(v)).collect::<Vec<_>>().join(", ")
        } else {
            values.into_iter().next()?
        };
        let tag = Tag { namespace: "XMP".into(), key: key.into(), value };
        (!tag.value.is_empty()).then_some(tag)
    };
    Some(KEYS.iter().filter_map(|key| tag(key)).collect())
}

/// Write a new version of the document at `from` to `to`. All of `writes` have
/// to be for a tag that it [`has_room`] for.
pub fn write(from: &Path, to: &Path, writes: &[TagWrite]) -> Result<(), String> {
    let format = format(from).ok_or("This is not an office document")?;
    let mut archive = open(from)?;
    refuse_protected(&mut archive, format)?;

    // New contents by name, of parts that are there or not.
    let mut parts = Vec::new();
    let part = match find_part(&mut archive, format)? {
        Some(part) => part,
        None => add_part(&mut archive, format, &mut parts)?,
    };
    let text = match parts.iter().position(|(name, _)| *name == part) {
        Some(new) => parts.swap_remove(new).1,
        None => read_part(&mut archive, &part)?,
    };
    let new = match format {
        Format::Epub => epub::change(&text, writes)?,
        _ => change(&text, format, writes)?,
    };
    parts.push((part, new));

    let failed = |e: &dyn std::fmt::Display| format!("Cannot write the document: {e}");
    let file = File::options().write(true).create_new(true).open(to).map_err(|e| failed(&e))?;
    let mut writer = ZipWriter::new(BufWriter::new(file));
    writer.set_raw_comment(archive.comment().into()).map_err(|e| failed(&e))?;
    for index in 0..archive.len() {
        let entry = archive.by_index_raw(index).map_err(|e| failed(&e))?;
        let name = entry.name().map_err(|e| failed(&e))?.into_owned();
        // In the same place, as the order matters to some programs.
        if let Some(new) = parts.iter().position(|(part, _)| *part == name) {
            let options = SimpleFileOptions::default().compression_method(entry.compression());
            drop(entry);
            let (name, text) = parts.swap_remove(new);
            writer.start_file(name, options).map_err(|e| failed(&e))?;
            writer.write_all(text.as_bytes()).map_err(|e| failed(&e))?;
        } else {
            writer.raw_copy_file(entry).map_err(|e| failed(&e))?;
        }
    }
    for (name, text) in parts {
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        writer.start_file(name, options).map_err(|e| failed(&e))?;
        writer.write_all(text.as_bytes()).map_err(|e| failed(&e))?;
    }
    let mut file = writer.finish().map_err(|e| failed(&e))?;
    file.flush().map_err(|e| failed(&e))
}

fn open(path: &Path) -> Result<Archive, String> {
    let file = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // Microsoft Office wraps protected documents in another format.
    ZipArchive::new(BufReader::new(file))
        .map_err(|_| "The document is damaged or protected with a password".to_owned())
}

fn has(archive: &Archive, name: &str) -> bool {
    archive.index_for_name(name).is_some()
}

fn read_part(archive: &mut Archive, name: &str) -> Result<String, String> {
    let mut text = String::new();
    let part = archive.by_name(name).map_err(|e| format!("Cannot read {name}: {e}"))?;
    if part.size() > MAX_BYTES {
        return Err(format!("{name} is too large"));
    }
    part.take(MAX_BYTES).read_to_string(&mut text).map_err(|e| format!("{name}: {e}"))?;
    Ok(text)
}

fn refuse_protected(archive: &mut Archive, format: Format) -> Result<(), String> {
    let signed = match format {
        Format::OpenDocument => has(archive, "META-INF/documentsignatures.xml"),
        Format::OpenXml => archive
            .file_names()
            .filter_map(Result::ok)
            .any(|name| name.to_lowercase().starts_with("_xmlsignatures/")),
        Format::Epub => has(archive, "META-INF/signatures.xml"),
    };
    if signed {
        return Err(super::SIGNED.into());
    }
    if format == Format::OpenDocument
        && read_part(archive, "META-INF/manifest.xml")?.contains("encryption-data")
    {
        return Err("The document is protected with a password".into());
    }
    Ok(())
}

/// The name of the part with the properties, if there is one.
fn find_part(archive: &mut Archive, format: Format) -> Result<Option<String>, String> {
    if format == Format::OpenDocument {
        return Ok(has(archive, "meta.xml").then(|| "meta.xml".to_owned()));
    }
    if format == Format::Epub {
        let part = epub::package(&read_part(archive, "META-INF/container.xml")?)?;
        return match part {
            Some(part) if has(archive, &part) => Ok(Some(part)),
            _ => Err("The book is damaged: it has no details".to_owned()),
        };
    }
    let text = read_part(archive, "_rels/.rels")?;
    let xml = parse(&text)?;
    let part = xml
        .root_element()
        .children()
        .find(|n| n.attribute("Type").is_some_and(|t| t.ends_with("/metadata/core-properties")))
        .and_then(|n| n.attribute("Target"))
        .map(|target| target.trim_start_matches('/').to_owned());
    match part {
        Some(part) if !has(archive, &part) => Err(format!("The document is damaged: no {part}")),
        part => Ok(part),
    }
}

/// An empty part for the properties, and the entries that announce it.
fn add_part(
    archive: &mut Archive,
    format: Format,
    parts: &mut Vec<(String, String)>,
) -> Result<String, String> {
    const DECLARATION: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#;
    if format == Format::OpenXml && has(archive, "docProps/core.xml") {
        return Err("The properties of this document are damaged".into());
    }
    let mut announce = |name: &str, entry: &str| -> Result<(), String> {
        let text = read_part(archive, name)?;
        let xml = parse(&text)?;
        let mut edits = Vec::new();
        insert(&text, xml.root_element(), entry, &mut edits);
        parts.push((name.to_owned(), apply(&text, edits)?));
        Ok(())
    };
    match format {
        Format::OpenDocument => {
            let manifest = "urn:oasis:names:tc:opendocument:xmlns:manifest:1.0";
            announce(
                "META-INF/manifest.xml",
                &format!(
                    r#"<m:file-entry xmlns:m="{manifest}" m:full-path="meta.xml" m:media-type="text/xml"/>"#
                ),
            )?;
            let text = format!(
                r#"{DECLARATION}<office:document-meta xmlns:office="{ODF_OFFICE}" xmlns:meta="{ODF_META}" xmlns:dc="{DC}" office:version="1.2"><office:meta/></office:document-meta>"#
            );
            parts.push(("meta.xml".into(), text));
            Ok("meta.xml".into())
        }
        Format::OpenXml => {
            let name = "docProps/core.xml";
            let kind = format!("{RELATIONSHIPS}/metadata/core-properties");
            announce(
                "_rels/.rels",
                &format!(
                    r#"<Relationship xmlns="{RELATIONSHIPS}" Id="rIdNomenCore" Type="{kind}" Target="{name}"/>"#
                ),
            )?;
            announce(
                "[Content_Types].xml",
                &format!(
                    r#"<Override xmlns="{CONTENT_TYPES}" PartName="/{name}" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/>"#
                ),
            )?;
            let text = format!(
                r#"{DECLARATION}<cp:coreProperties xmlns:cp="{CORE}" xmlns:dc="{DC}"></cp:coreProperties>"#
            );
            parts.push((name.into(), text));
            Ok(name.into())
        }
        Format::Epub => Err("The book has no details".to_owned()),
    }
}

/// Set the properties in the text of their part.
fn change(text: &str, format: Format, writes: &[TagWrite]) -> Result<String, String> {
    let xml = parse(text)?;
    let container = format.container(&xml).ok_or("The properties of this document are damaged")?;
    let (mut edits, mut added) = (Vec::new(), String::new());
    for write in writes {
        let (namespace, prefix, name) =
            format.element(&write.key).ok_or("Documents have no such property")?;
        let value = write.value.as_deref().unwrap_or_default();
        let values = match (format, write.key.as_str()) {
            (Format::OpenDocument, "Subject") => split_tags(value),
            _ if value.is_empty() => Vec::new(),
            _ => vec![value],
        };
        let mut new: String = values
            .iter()
            .map(|v| element(container, (namespace, prefix), name, &escape(v)))
            .collect();
        for old in container.children().filter(|n| n.has_tag_name((namespace, name))) {
            edits.push((old.range(), std::mem::take(&mut new)));
        }
        added += &new;
    }
    if !added.is_empty() {
        insert(text, container, &added, &mut edits);
    }
    apply(text, edits)
}

#[cfg(test)]
pub mod samples {
    use super::*;

    const ODF_PARTS: [(&str, &str); 4] = [
        ("mimetype", "application/vnd.oasis.opendocument.text"),
        ("content.xml", "<content/>"),
        (
            "meta.xml",
            r#"<?xml version="1.0"?><office:document-meta xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:meta="urn:oasis:names:tc:opendocument:xmlns:meta:1.0" xmlns:dc="http://purl.org/dc/elements/1.1/"><office:meta><dc:title>Old</dc:title><dc:creator>Last Editor</dc:creator><meta:keyword>one</meta:keyword><meta:keyword>two</meta:keyword><meta:generator>Test</meta:generator></office:meta></office:document-meta>"#,
        ),
        (
            "META-INF/manifest.xml",
            r#"<m:manifest xmlns:m="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"></m:manifest>"#,
        ),
    ];
    const OPEN_XML_PARTS: [(&str, &str); 4] = [
        (
            "[Content_Types].xml",
            r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>"#,
        ),
        (
            "_rels/.rels",
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="r1" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/></Relationships>"#,
        ),
        (
            "docProps/core.xml",
            r#"<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title></dc:title><dc:subject>Topic</dc:subject><dc:creator>Old</dc:creator></cp:coreProperties>"#,
        ),
        ("word/document.xml", "<document/>"),
    ];

    const EPUB_PARTS: [(&str, &str); 4] = [
        ("mimetype", "application/epub+zip"),
        (
            "META-INF/container.xml",
            r#"<container xmlns="urn:oasis:names:tc:opendocument:xmlns:container" version="1.0"><rootfiles><rootfile full-path="OEBPS/book.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#,
        ),
        (
            "OEBPS/book.opf",
            r#"<package xmlns="http://www.idpf.org/2007/opf" version="2.0"><metadata xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:opf="http://www.idpf.org/2007/opf"><dc:title>Old</dc:title><dc:creator opf:role="aut" opf:file-as="Old, An">An Old</dc:creator><dc:language>en</dc:language></metadata></package>"#,
        ),
        ("OEBPS/one.xhtml", "<html/>"),
    ];

    pub fn parts(path: &Path) -> Vec<(&'static str, &'static str)> {
        match format(path) {
            Some(Format::Epub) => EPUB_PARTS.to_vec(),
            Some(Format::OpenDocument) => ODF_PARTS.to_vec(),
            _ => OPEN_XML_PARTS.to_vec(),
        }
    }

    pub fn create(path: &Path) {
        create_from(path, &parts(path));
    }

    pub fn create_from(path: &Path, parts: &[(&str, &str)]) {
        let mut writer = ZipWriter::new(File::create(path).unwrap());
        for (name, text) in parts {
            let method = match *name {
                "mimetype" => CompressionMethod::Stored,
                _ => CompressionMethod::Deflated,
            };
            let options = SimpleFileOptions::default().compression_method(method);
            writer.start_file(*name, options).unwrap();
            writer.write_all(text.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::metadata::Metadata;
    use crate::model::WriteDest;

    fn temp(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        (dir, path)
    }

    fn set(key: &str, value: &str) -> TagWrite {
        TagWrite {
            namespace: "XMP".into(),
            key: key.into(),
            value: (!value.is_empty()).then(|| value.into()),
            is_list: key == "Subject",
        }
    }

    fn save(path: &Path, writes: &[TagWrite]) -> Result<(), String> {
        let results = Metadata::default().write(path, WriteDest::Embedded, writes);
        results.into_iter().collect()
    }

    fn get(path: &Path, key: &str) -> Option<String> {
        let tags = Metadata::default().read(path);
        tags.into_iter().find(|t| t.namespace == "XMP" && t.key == key).map(|t| t.value)
    }

    fn part(path: &Path, name: &str) -> String {
        read_part(&mut open(path).unwrap(), name).unwrap()
    }

    const ALL: [(&str, &str); 4] = [
        ("Title", "Tom & <Jerry>"),
        ("Creator", "Björk"),
        ("Description", "Two\nlines"),
        ("Subject", "sea, sun"),
    ];

    #[test]
    fn properties_are_written_into_the_document() {
        for name in ["a.odt", "a.docx", "a.epub"] {
            let (dir, path) = temp(name);
            samples::create(&path);
            let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
            File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
            save(&path, &ALL.map(|(k, v)| set(k, v))).unwrap();
            for (key, value) in ALL {
                assert_eq!(get(&path, key).as_deref(), Some(value), "{name} {key}");
            }
            assert!(fs::metadata(&path).unwrap().modified().unwrap() > old, "{name}");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "nothing beside it");

            // The rest is the same, in the same order.
            let mut archive = open(&path).unwrap();
            for (index, (part, text)) in samples::parts(&path).into_iter().enumerate() {
                let entry = archive.by_index(index).unwrap();
                assert_eq!(entry.name().unwrap(), part);
                let stored = entry.compression() == CompressionMethod::Stored;
                assert_eq!(stored, part == "mimetype");
                drop(entry);
                if !matches!(part, "meta.xml" | "docProps/core.xml" | "OEBPS/book.opf") {
                    assert_eq!(read_part(&mut archive, part).unwrap(), text);
                }
            }

            assert!(
                !Metadata::default()
                    .read(&path)
                    .iter()
                    .any(|t| { is_book(&path) && t.key == "LastSavedBy" })
            );

            // Books can't be without a title.
            let without = &ALL[usize::from(is_book(&path))..];
            save(&path, &without.iter().map(|(k, _)| set(k, "")).collect::<Vec<_>>()).unwrap();
            for (key, _) in without {
                assert_eq!(get(&path, key), None, "{name} {key}");
            }
        }
    }

    #[test]
    fn what_was_not_asked_for_stays() {
        let (_dir, path) = temp("a.odt");
        samples::create(&path);
        assert_eq!(get(&path, "Subject").as_deref(), Some("one, two"));
        assert_eq!(get(&path, "Creator"), None, "that is who saved it last");
        save(&path, &[set("Title", "New")]).unwrap();
        let old = samples::parts(&path)[2].1;
        assert_eq!(part(&path, "meta.xml"), old.replace(">Old<", ">New<"));
    }

    #[test]
    fn documents_without_properties_get_some() {
        for (name, missing) in [("a.ods", "meta.xml"), ("a.xlsx", "docProps/core.xml")] {
            let (_dir, path) = temp(name);
            let mut parts = samples::parts(&path);
            parts.retain(|(part, _)| *part != missing);
            let relations = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"/>"#;
            for (part, text) in &mut parts {
                if *part == "_rels/.rels" {
                    *text = relations;
                }
            }
            samples::create_from(&path, &parts);
            save(&path, &ALL.map(|(k, v)| set(k, v))).unwrap();
            for (key, value) in ALL {
                assert_eq!(get(&path, key).as_deref(), Some(value), "{name} {key}");
            }
            let announced = match name {
                "a.ods" => part(&path, "META-INF/manifest.xml"),
                _ => part(&path, "_rels/.rels") + &part(&path, "[Content_Types].xml"),
            };
            assert!(announced.contains(missing));
        }
    }

    #[test]
    fn documents_that_would_suffer_are_left_alone() {
        let refused = |name: &str, extra: (&str, &str), reason: &str| {
            let (_dir, path) = temp(name);
            let mut parts = samples::parts(&path);
            parts.retain(|(part, _)| *part != extra.0);
            parts.push(extra);
            samples::create_from(&path, &parts);
            let before = fs::read(&path).unwrap();
            let error = save(&path, &[set("Title", "New")]).unwrap_err();
            assert!(error.contains(reason), "{error}");
            assert_eq!(fs::read(&path).unwrap(), before);
        };
        refused("a.odt", ("META-INF/documentsignatures.xml", "<x/>"), "signed");
        refused("a.docx", ("_xmlsignatures/sig1.xml", "<x/>"), "signed");
        refused("a.odt", ("META-INF/manifest.xml", "<m><encryption-data/></m>"), "password");

        let (dir, path) = temp("a.odt");
        samples::create(&path);
        fs::write(dir.path().join(".~lock.a.odt#"), "").unwrap();
        assert!(save(&path, &[set("Title", "New")]).unwrap_err().contains("open in another"));
    }

    #[test]
    fn tags_without_a_place_are_refused() {
        let (_dir, path) = temp("a.docx");
        samples::create(&path);
        let writes = [set("Rating", "4"), set("Title", "New")];
        let results = Metadata::default().write(&path, WriteDest::Embedded, &writes);
        assert!(results[0].is_err() && results[1].is_ok(), "{results:?}");
        assert_eq!(get(&path, "Title").as_deref(), Some("New"));
    }
}
