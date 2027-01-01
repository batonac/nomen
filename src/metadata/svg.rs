//! Titles and such in SVG pictures.
//!
//! The title and description have elements of their own, which browsers show.
//! For the rest there is RDF, where the programs that draw these pictures put
//! their own "document properties".

use std::fs;
use std::path::Path;

use roxmltree::{Document, Node};

use super::xml::{self, Edits, escape, text_of};
use crate::model::{Tag, TagWrite, split_tags};

const SVG: &str = "http://www.w3.org/2000/svg";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const DC: &str = "http://purl.org/dc/elements/1.1/";
const CC: &str = "http://creativecommons.org/ns#";
const XMP: &str = "http://ns.adobe.com/xap/1.0/";
const EXIF: &str = "http://ns.adobe.com/exif/1.0/";

const MAX_BYTES: u64 = 64 * 1024 * 1024;

/// Keys, and their names in Dublin Core.
const KEYS: [(&str, &str); 5] = [
    ("Title", "title"),
    ("Description", "description"),
    ("Creator", "creator"),
    ("Rights", "rights"),
    ("Subject", "subject"),
];
/// Those that only XMP has.
const XMP_KEYS: [(&str, &str, &str, &str); 2] =
    [("Rating", XMP, "xmp", "Rating"), ("DateTimeOriginal", EXIF, "exif", "DateTimeOriginal")];

/// Going by its name. Compressed ones have another.
pub fn is_svg(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("svg"))
}

pub fn is_key(key: &str) -> bool {
    KEYS.iter().any(|(k, _)| *k == key) || XMP_KEYS.iter().any(|(k, ..)| *k == key)
}

/// What ExifTool calls the same in the properties of drawing programs.
pub fn is_twin(key: &str) -> bool {
    matches!(
        key,
        "WorkTitle"
            | "WorkDescription"
            | "WorkSubject"
            | "WorkCreatorAgentTitle"
            | "WorkRightsAgentTitle"
    )
}

/// The tags with one of our keys, if the picture can be understood.
pub fn read(path: &Path) -> Option<Vec<Tag>> {
    let text = load(path).ok()?;
    let xml = xml::parse(&text).ok()?;
    let picture = Picture::new(&xml).ok()?;
    let mut tags = Vec::new();
    let mut add = |key: &str, value: String| {
        if !value.is_empty() {
            tags.push(Tag { namespace: "XMP".into(), key: key.into(), value });
        }
    };
    for (key, name) in KEYS {
        let own = picture.own(key).map(text_of).filter(|t| !t.is_empty());
        let places = picture.work.into_iter().chain(picture.descriptions.iter().copied());
        let nodes = places.flat_map(|p| p.children().filter(|n| n.has_tag_name((DC, name))));
        let value = own.or_else(|| nodes.map(|n| value_of(key, n)).find(|v| !v.is_empty()));
        add(key, value.unwrap_or_default());
    }
    for (key, namespace, _, name) in XMP_KEYS {
        let value = picture.descriptions.iter().find_map(|d| {
            let element = d.children().find(|n| n.has_tag_name((namespace, name))).map(text_of);
            element.or_else(|| d.attribute((namespace, name)).map(str::to_owned))
        });
        // ExifTool's way of writing dates.
        let date = |v: String| {
            let (day, time) = v.split_once('T').unwrap_or((&v, ""));
            format!("{} {time}", day.replace('-', ":")).trim().to_owned()
        };
        let value = value.unwrap_or_default();
        add(key, if key == "DateTimeOriginal" { date(value) } else { value });
    }
    Some(tags)
}

/// The text, or those of a list.
fn value_of(key: &str, node: Node) -> String {
    let items: Vec<String> =
        node.descendants().filter(|n| n.has_tag_name((RDF, "li"))).map(text_of).collect();
    match key {
        _ if items.is_empty() => text_of(node),
        // The same in several languages.
        "Title" | "Description" | "Rights" => items[0].clone(),
        "Subject" => items.iter().flat_map(|i| split_tags(i)).collect::<Vec<_>>().join(", "),
        _ => items.join(", "),
    }
}

/// Change the file, which should be a copy: a failure can leave it damaged.
pub fn write(path: &Path, writes: &[TagWrite]) -> Result<(), String> {
    let text = load(path)?;
    let new = change(&text, writes)?;
    fs::write(path, new).map_err(|e| format!("Cannot write the picture: {e}"))
}

fn load(path: &Path) -> Result<String, String> {
    if fs::metadata(path).map_err(|e| e.to_string())?.len() > MAX_BYTES {
        return Err("The picture is too large".to_owned());
    }
    let other = || "The picture has an old encoding that cannot be changed".to_owned();
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let mut text = String::from_utf8(bytes).map_err(|_| other())?;
    // It may say that it is in another one, which our letters wouldn't be.
    if text.trim_start_matches('\u{feff}').starts_with("<?xml") {
        let end = text.find("?>").unwrap_or(0);
        let encoding = text[..end].find("encoding").and_then(|at| {
            let start = at + text[at..end].find(['"', '\''])? + 1;
            Some(start..start + text[start..end].find(['"', '\''])?)
        });
        if let Some(encoding) = encoding.filter(|e| !text[e.clone()].eq_ignore_ascii_case("utf-8"))
        {
            if !text.is_ascii() {
                return Err(other());
            }
            text.replace_range(encoding, "UTF-8");
        }
    }
    Ok(text)
}

/// Where the properties are.
struct Picture<'a, 'b> {
    root: Node<'a, 'b>,
    metadata: Option<Node<'a, 'b>>,
    rdf: Option<Node<'a, 'b>>,
    /// What programs that draw have about the picture.
    work: Option<Node<'a, 'b>>,
    /// And others, in XMP.
    descriptions: Vec<Node<'a, 'b>>,
}

impl<'a, 'b> Picture<'a, 'b> {
    fn new(xml: &'a Document<'b>) -> Result<Self, String> {
        let root = xml.root_element();
        if !root.has_tag_name((SVG, "svg")) {
            return Err("This is not an SVG picture".to_owned());
        }
        let metadata = root.children().find(|n| n.has_tag_name((SVG, "metadata")));
        let rdf = metadata.and_then(|m| m.descendants().find(|n| n.has_tag_name((RDF, "RDF"))));
        let inside = || rdf.into_iter().flat_map(|r| r.children()).filter(Node::is_element);
        Ok(Self {
            root,
            metadata,
            rdf,
            // It has had two namespaces.
            work: inside().find(|n| n.tag_name().name() == "Work"),
            descriptions: inside().filter(|n| n.has_tag_name((RDF, "Description"))).collect(),
        })
    }

    /// The element of the picture itself.
    fn own(&self, key: &str) -> Option<Node<'a, 'b>> {
        let name = match key {
            "Title" => "title",
            "Description" => "desc",
            _ => return None,
        };
        self.root.children().find(|n| n.has_tag_name((SVG, name)))
    }
}

fn change(text: &str, writes: &[TagWrite]) -> Result<String, String> {
    let xml = xml::parse(text)?;
    let picture = Picture::new(&xml)?;
    let mut edits = Edits::new();
    // What goes to the start of the picture, in the work and in XMP.
    let (mut first, mut work, mut xmp) =
        ([const { String::new() }; 2], String::new(), String::new());
    for write in writes {
        let value = write.value.as_deref().unwrap_or_default().trim();
        if let Some((_, namespace, prefix, name)) = XMP_KEYS.iter().find(|(k, ..)| *k == write.key)
        {
            for description in &picture.descriptions {
                let old = description.children().filter(|n| n.has_tag_name((*namespace, *name)));
                edits.extend(old.map(|n| (n.range(), String::new())));
                let old = description.attributes();
                let old = old.filter(|a| a.name() == *name && a.namespace() == Some(namespace));
                edits.extend(old.map(|a| (a.range(), String::new())));
            }
            if !value.is_empty() {
                let value = if *name == "Rating" { value.to_owned() } else { iso_date(value) };
                let value = escape(&value);
                xmp += &format!(
                    r#"<{prefix}:{name} xmlns:{prefix}="{namespace}">{value}</{prefix}:{name}>"#
                );
            }
            continue;
        }
        let Some((key, name)) = KEYS.iter().find(|(k, _)| *k == write.key) else {
            return Err("Pictures have no such property".to_owned());
        };
        let own = match *key {
            "Title" => Some((0, "title")),
            "Description" => Some((1, "desc")),
            _ => None,
        };
        if let Some((place, name)) = own {
            match picture.own(key) {
                Some(old) if value.is_empty() => edits.push((old.range(), String::new())),
                // It can have an id, by which the picture refers to it.
                Some(old) => xml::set_text(text, old, value, &mut edits),
                None if value.is_empty() => {}
                None => {
                    first[place] = xml::element(picture.root, (SVG, "svg"), name, &escape(value));
                }
            }
        }
        let new =
            if value.is_empty() { String::new() } else { in_work(&picture, key, name, value) };
        let old = |parent: Node<'_, '_>| -> Vec<std::ops::Range<usize>> {
            let same = parent.children().filter(|n| n.has_tag_name((DC, *name)));
            same.map(|n| n.range()).collect()
        };
        let in_xmp: Vec<_> = picture.descriptions.iter().map(|d| old(*d)).collect();
        for old in in_xmp.iter().filter(|old| !old.is_empty()) {
            let new =
                if value.is_empty() { String::new() } else { in_description(key, name, value) };
            replace(old, new, &mut edits);
        }
        let old = picture.work.map(old).unwrap_or_default();
        if !old.is_empty() {
            replace(&old, new, &mut edits);
        } else if picture.work.is_some() || (own.is_none() && in_xmp.iter().all(Vec::is_empty)) {
            work += &new;
        }
    }

    let mut rdf = String::new();
    match picture.work {
        Some(node) if !work.is_empty() => xml::insert(text, node, &work, &mut edits),
        None if !work.is_empty() => {
            rdf += &format!(
                r#"<cc:Work xmlns:cc="{CC}" xmlns:rdf="{RDF}" rdf:about="">{work}</cc:Work>"#
            );
        }
        _ => {}
    }
    match picture.descriptions.first() {
        Some(node) if !xmp.is_empty() => xml::insert(text, *node, &xmp, &mut edits),
        None if !xmp.is_empty() => {
            rdf += &format!(
                r#"<rdf:Description xmlns:rdf="{RDF}" rdf:about="">{xmp}</rdf:Description>"#
            );
        }
        _ => {}
    }
    let mut start = first.concat();
    if !rdf.is_empty() {
        let whole = || format!(r#"<rdf:RDF xmlns:rdf="{RDF}">{rdf}</rdf:RDF>"#);
        match (picture.rdf, picture.metadata) {
            (Some(node), _) => xml::insert(text, node, &rdf, &mut edits),
            (None, Some(node)) => xml::insert(text, node, &whole(), &mut edits),
            _ => start += &xml::element(picture.root, (SVG, "svg"), "metadata", &whole()),
        }
    }
    if !start.is_empty() {
        // The title has to come first.
        let title = picture.own("Title").map(|title| title.range().end);
        match title.or_else(|| picture.root.first_child().map(|n| n.range().start)) {
            Some(at) => match edits.iter_mut().find(|(range, _)| range.start == at) {
                Some((_, new)) => new.insert_str(0, &start),
                None => edits.push((at..at, start)),
            },
            None => xml::insert(text, picture.root, &start, &mut edits),
        }
    }
    let new = xml::apply(text, edits)?;
    xml::parse(&new)?;
    Ok(new)
}

fn replace(old: &[std::ops::Range<usize>], mut new: String, edits: &mut Edits) {
    edits.extend(old.iter().map(|range| (range.clone(), std::mem::take(&mut new))));
}

/// As Inkscape writes it.
fn in_work(picture: &Picture, key: &str, name: &str, value: &str) -> String {
    let cc = picture.work.and_then(|w| w.tag_name().namespace()).unwrap_or(CC);
    let inner = match key {
        "Creator" | "Rights" => format!(
            r#"<cc:Agent xmlns:cc="{cc}"><dc:title>{}</dc:title></cc:Agent>"#,
            escape(value)
        ),
        "Subject" => list("Bag", &split_tags(value)),
        _ => escape(value),
    };
    format!(r#"<dc:{name} xmlns:dc="{DC}">{inner}</dc:{name}>"#)
}

/// As it is in XMP.
fn in_description(key: &str, name: &str, value: &str) -> String {
    let inner = match key {
        "Creator" => list("Seq", &[value]),
        "Subject" => list("Bag", &split_tags(value)),
        _ => list("Alt", &[value]).replacen("<rdf:li>", r#"<rdf:li xml:lang="x-default">"#, 1),
    };
    format!(r#"<dc:{name} xmlns:dc="{DC}">{inner}</dc:{name}>"#)
}

fn list(kind: &str, items: &[&str]) -> String {
    let items: String = items.iter().map(|i| format!("<rdf:li>{}</rdf:li>", escape(i))).collect();
    format!(r#"<rdf:{kind} xmlns:rdf="{RDF}">{items}</rdf:{kind}>"#)
}

fn iso_date(date: &str) -> String {
    let (day, time) = date.split_once(' ').unwrap_or((date, ""));
    let day = day.replace(':', "-");
    if time.is_empty() { day } else { format!("{day}T{time}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &str = r#"<svg xmlns="http://www.w3.org/2000/svg"><g id="a"/></svg>"#;
    const INKSCAPE: &str = r#"<svg:svg xmlns:svg="http://www.w3.org/2000/svg" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:cc="http://web.resource.org/cc/" xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
  <svg:title>Old</svg:title>
  <svg:metadata><rdf:RDF><cc:Work rdf:about=""><dc:format>image/svg+xml</dc:format><dc:title>Old</dc:title><dc:subject><rdf:Bag><rdf:li>one</rdf:li><rdf:li>two</rdf:li></rdf:Bag></dc:subject></cc:Work></rdf:RDF></svg:metadata>
  <svg:g><svg:title>Of a shape</svg:title></svg:g>
</svg:svg>"#;
    const ADOBE: &str = r#"<!DOCTYPE svg [<!ENTITY ns "http://www.w3.org/2000/svg">]>
<svg xmlns="&ns;"><metadata><x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="2"><dc:title><rdf:Alt><rdf:li xml:lang="x-default">Old</rdf:li></rdf:Alt></dc:title></rdf:Description></rdf:RDF></x:xmpmeta></metadata><g/></svg>"#;

    const ALL: [(&str, &str); 7] = [
        ("Title", "Tom & <Jerry>"),
        ("Description", "Two\nlines"),
        ("Creator", "Björk"),
        ("Rights", "© 2026"),
        ("Subject", "sea, sun"),
        ("Rating", "4"),
        ("DateTimeOriginal", "2024:05:06 07:08:09"),
    ];

    fn set(text: &str, values: &[(&str, &str)]) -> String {
        let write = |(key, value): &(&str, &str)| TagWrite {
            namespace: "XMP".into(),
            key: (*key).into(),
            value: (!value.is_empty()).then(|| (*value).into()),
            is_list: false,
        };
        change(text, &values.iter().map(write).collect::<Vec<_>>()).unwrap()
    }

    fn get(text: &str) -> Vec<(String, String)> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.svg");
        fs::write(&path, text).unwrap();
        read(&path).unwrap().into_iter().map(|t| (t.key, t.value)).collect()
    }

    fn pairs(values: &[(&str, &str)]) -> Vec<(String, String)> {
        values.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect()
    }

    #[test]
    fn all_kinds_of_pictures_take_all_properties() {
        for picture in [PLAIN, INKSCAPE, ADOBE] {
            let at_once = set(picture, &ALL);
            let one_by_one = ALL.iter().fold(picture.to_owned(), |text, one| set(&text, &[*one]));
            for new in [&at_once, &one_by_one] {
                assert_eq!(get(new), pairs(&ALL), "{new}");
                assert!(!new.contains("Old") && !new.contains(">one<"), "{new}");
                let none = set(new, &ALL.map(|(key, _)| (key, "")));
                assert_eq!(get(&none), [], "{none}");
            }
        }
        assert_eq!(get(INKSCAPE), pairs(&[("Title", "Old"), ("Subject", "one, two")]));
        assert_eq!(get(ADOBE), pairs(&[("Title", "Old"), ("Rating", "2")]));
    }

    #[test]
    fn nothing_else_changes() {
        let new = set(PLAIN, &[("Title", "New")]);
        assert_eq!(new, PLAIN.replace("<g", "<title>New</title><g"));
        let new = set(INKSCAPE, &[("Title", "New")]);
        assert!(new.contains("Of a shape") && new.contains("image/svg+xml"));
        assert_eq!(new.matches("New").count(), 2);
    }

    #[test]
    fn the_title_stays_first_and_keeps_its_id() {
        let picture = PLAIN.replace("<g", r#"<title id="t">Old</title><g"#);
        let new = set(&picture, &[("Title", "New"), ("Description", "D"), ("Subject", "x")]);
        let start = r#"<title id="t">New</title><desc>D</desc><metadata>"#;
        assert!(new.contains(&format!("svg\">{start}")), "{new}");
        let empty = PLAIN.replace("<g", r#"<title id="t"/><g"#);
        assert!(set(&empty, &[("Title", "New")]).contains(r#"<title id="t">New</title>"#));
    }

    #[test]
    fn the_encoding_is_corrected_or_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.svg");
        fs::write(&path, format!("<?xml version='1.0' encoding='iso-8859-1'?>{PLAIN}")).unwrap();
        assert!(load(&path).unwrap().starts_with("<?xml version='1.0' encoding='UTF-8'?>"));
        fs::write(&path, [b"<svg>\xe4".as_slice()].concat()).unwrap();
        assert!(load(&path).is_err());
    }
}
