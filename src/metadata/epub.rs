//! The details of an e-book, which are in its package document.
//!
//! Only authors count as such: there can also be translators and illustrators.
//! Several authors are separated by semicolons, as their names can have commas.

use roxmltree::{Document, Node};

use super::xml::{self, Edits, element, escape, text_of};
use crate::model::{TagWrite, split_tags};

pub const KEYS: [&str; 5] = ["Title", "Creator", "Description", "Subject", "Rating"];

const DC: (&str, &str) = ("http://purl.org/dc/elements/1.1/", "dc");
const OPF: (&str, &str) = ("http://www.idpf.org/2007/opf", "opf");
/// There is no standard for ratings, but this is what calibre reads. They go up
/// to 10.
const RATING: &str = "calibre:rating";

/// Where in the archive the package document is, as said in `container`.
pub fn package(container: &str) -> Result<Option<String>, String> {
    let xml = xml::parse(container)?;
    let root = xml.descendants().find(|n| n.tag_name().name() == "rootfile");
    Ok(root.and_then(|n| n.attribute("full-path")).map(str::to_owned))
}

fn container<'a, 'b>(xml: &'a Document<'b>) -> Option<Node<'a, 'b>> {
    let named = |parent: Node<'a, 'b>, name| {
        parent.children().find(move |n: &Node| n.is_element() && n.tag_name().name() == name)
    };
    let metadata = named(xml.root_element(), "metadata")?;
    // In the oldest books.
    Some(named(metadata, "dc-metadata").unwrap_or(metadata))
}

/// The values of the keys that the book has.
pub fn read(text: &str) -> Option<Vec<(&'static str, String)>> {
    let xml = xml::parse(text).ok()?;
    let book = Book(container(&xml)?);
    let texts = |nodes: Vec<Node>| nodes.into_iter().map(text_of).collect::<Vec<_>>();
    let values = KEYS.map(|key| match key {
        "Title" => book.title().map(text_of).unwrap_or_default(),
        "Creator" => texts(book.authors()).join("; "),
        "Description" => texts(book.all("description")).into_iter().next().unwrap_or_default(),
        "Subject" => {
            let tags = texts(book.all("subject"));
            tags.iter().flat_map(|t| split_tags(t)).collect::<Vec<_>>().join(", ")
        }
        _ => book.rating().unwrap_or_default(),
    });
    Some(KEYS.into_iter().zip(values).filter(|(_, value)| !value.is_empty()).collect())
}

/// Set the details in the text of the package document.
pub fn change(text: &str, writes: &[TagWrite]) -> Result<String, String> {
    let xml = xml::parse(text)?;
    let book = Book(container(&xml).ok_or("The details of this book are damaged")?);
    let (mut edits, mut added) = (Edits::new(), String::new());
    for write in writes {
        let value = write.value.as_deref().unwrap_or_default().trim();
        match write.key.as_str() {
            "Title" => {
                if value.is_empty() {
                    return Err("A book has to have a title".to_owned());
                }
                match book.title() {
                    Some(title) => {
                        xml::set_text(text, title, value, &mut edits);
                        // How to sort the old one.
                        book.drop_refinements(title, Some("file-as"), &mut edits);
                        for old in title.attributes().filter(|a| a.name() == "file-as") {
                            edits.push((old.range(), String::new()));
                        }
                    }
                    None => added += &book.dc("title", value),
                }
            }
            "Creator" => {
                let names: Vec<&str> =
                    value.split(';').map(str::trim).filter(|n| !n.is_empty()).collect();
                let old = book.authors();
                let kept = |name: &&str| old.iter().find(|n| text_of(**n) == *name).copied();
                let new = names.iter().map(|name| match kept(name) {
                    Some(old) => text[old.range()].to_owned(),
                    None => book.dc("creator", name),
                });
                let new = new.collect();
                let keep = |n: Node| names.contains(&text_of(n).as_str());
                added += &book.replace(&old, new, keep, &mut edits);
            }
            "Subject" => {
                let mut tags = split_tags(value);
                let old = book.all("subject");
                let (mut new, mut kept) = (String::new(), Vec::new());
                for node in &old {
                    // One can have commas itself.
                    let old = text_of(*node);
                    let parts = split_tags(&old);
                    if !parts.is_empty() && parts.iter().all(|p| tags.contains(p)) {
                        tags.retain(|t| !parts.contains(t));
                        new += &text[node.range()];
                        kept.push(node.id());
                    }
                }
                new.extend(tags.iter().map(|tag| book.dc("subject", tag)));
                added += &book.replace(&old, new, |n| kept.contains(&n.id()), &mut edits);
            }
            "Description" => {
                let new =
                    if value.is_empty() { String::new() } else { book.dc("description", value) };
                added += &book.replace(&book.all("description"), new, |_| false, &mut edits);
            }
            "Rating" => {
                let stars: u8 = if value.is_empty() { Ok(0) } else { value.parse() }
                    .map_err(|_| "A rating has 0 to 5 stars")?;
                let new = if stars == 0 {
                    String::new()
                } else {
                    let content = format!(r#"name="{RATING}" content="{}""#, stars * 2);
                    element(book.0, OPF, "meta", "").replacen('>', &format!(" {content}>"), 1)
                };
                let old: Vec<Node> = book.ratings().collect();
                added += &book.replace(&old, new, |_| false, &mut edits);
            }
            _ => return Err("Books have no such detail".to_owned()),
        }
    }
    if !added.is_empty() {
        xml::insert(text, book.0, &added, &mut edits);
    }
    xml::apply(text, edits)
}

struct Book<'a, 'b>(Node<'a, 'b>);

impl<'a, 'b: 'a> Book<'a, 'b> {
    fn dc(&self, name: &str, value: &str) -> String {
        element(self.0, DC, name, &escape(value))
    }

    fn all(&self, name: &str) -> Vec<Node<'a, 'b>> {
        self.0.children().filter(|n| n.has_tag_name((DC.0, name))).collect()
    }

    fn metas(&self) -> impl Iterator<Item = Node<'a, 'b>> + use<'a, 'b> {
        self.0.children().filter(|n| n.is_element() && n.tag_name().name() == "meta")
    }

    /// What is said about a node somewhere else.
    fn refinements(&self, node: Node) -> Vec<Node<'a, 'b>> {
        let Some(id) = node.attribute("id") else { return Vec::new() };
        let about =
            |n: &Node| n.attribute("refines").is_some_and(|r| r.strip_prefix('#') == Some(id));
        self.metas().filter(about).collect()
    }

    fn drop_refinements(&self, node: Node, property: Option<&str>, edits: &mut Edits) {
        for old in self.refinements(node) {
            if property.is_none() || property == old.attribute("property") {
                edits.push((old.range(), String::new()));
            }
        }
    }

    fn refined(&self, node: Node, property: &str) -> Option<String> {
        let found = self.refinements(node).into_iter();
        found.filter(|n| n.attribute("property") == Some(property)).map(text_of).next()
    }

    fn title(&self) -> Option<Node<'a, 'b>> {
        let titles = self.all("title");
        let main = |n: &&Node| self.refined(**n, "title-type").as_deref() == Some("main");
        titles.iter().find(main).or(titles.first()).copied()
    }

    fn authors(&self) -> Vec<Node<'a, 'b>> {
        let mut creators = self.all("creator");
        creators.retain(|n| {
            let role = n.attribute((OPF.0, "role")).map(str::to_owned);
            role.or_else(|| self.refined(*n, "role")).is_none_or(|role| role == "aut")
        });
        creators
    }

    fn ratings(&self) -> impl Iterator<Item = Node<'a, 'b>> + use<'a, 'b> {
        self.metas().filter(|n| {
            n.attribute("name") == Some(RATING) || n.attribute("property") == Some(RATING)
        })
    }

    fn rating(&self) -> Option<String> {
        let rating = self.ratings().next()?;
        let value = rating.attribute("content").map_or_else(|| text_of(rating), str::to_owned);
        let stars = (value.parse::<f64>().ok()? / 2.0).round();
        (1.0..=5.0).contains(&stars).then(|| format!("{stars:.0}"))
    }

    /// Put `new` where the first of `old` is, and remove the others. What is
    /// said about them goes too, unless they are kept as a part of `new`.
    /// Returns what has found no place.
    fn replace(
        &self,
        old: &[Node<'a, 'b>],
        mut new: String,
        keep: impl Fn(Node<'a, 'b>) -> bool,
        edits: &mut Edits,
    ) -> String {
        for node in old {
            edits.push((node.range(), std::mem::take(&mut new)));
            if !keep(*node) {
                self.drop_refinements(*node, None, edits);
            }
        }
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKAGE: &str = r##"<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
<metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
<dc:title id="s">A Subtitle</dc:title><meta refines="#s" property="title-type">subtitle</meta>
<dc:title id="t">Old</dc:title><meta refines="#t" property="title-type">main</meta>
<meta refines="#t" property="file-as">Old, The</meta>
<dc:creator id="a">Doe, Jane</dc:creator><meta refines="#a" property="role">aut</meta>
<dc:creator id="b">John Roe</dc:creator><meta refines="#b" property="file-as">Roe, John</meta>
<dc:creator id="c">A Translator</dc:creator><meta refines="#c" property="role">trl</meta>
<dc:subject>Fiction, general</dc:subject><dc:subject>sea</dc:subject>
<dc:language>en</dc:language>
</metadata></package>"##;

    fn set(text: &str, key: &str, value: &str) -> Result<String, String> {
        let value = (!value.is_empty()).then(|| value.to_owned());
        change(
            text,
            &[TagWrite { namespace: "XMP".into(), key: key.into(), value, is_list: false }],
        )
    }

    fn get(text: &str, key: &str) -> Option<String> {
        read(text).unwrap().into_iter().find(|(k, _)| *k == key).map(|(_, value)| value)
    }

    #[test]
    fn what_is_said_about_others_stays() {
        assert_eq!(get(PACKAGE, "Title").as_deref(), Some("Old"));
        assert_eq!(get(PACKAGE, "Creator").as_deref(), Some("Doe, Jane; John Roe"));
        let new = set(PACKAGE, "Title", "New & better").unwrap();
        assert_eq!(get(&new, "Title").as_deref(), Some("New & better"));
        assert!(new.contains("A Subtitle") && !new.contains("Old, The"), "{new}");

        let new = set(PACKAGE, "Creator", "Doe, Jane; Third").unwrap();
        assert_eq!(get(&new, "Creator").as_deref(), Some("Doe, Jane; Third"));
        assert!(new.contains(r##"refines="#a""##) && !new.contains(r##"refines="#b""##), "{new}");
        let new = set(&new, "Creator", "").unwrap();
        assert_eq!(get(&new, "Creator"), None);
        assert!(new.contains("A Translator") && new.contains("trl"));
    }

    #[test]
    fn tags_with_commas_are_not_taken_apart_without_need() {
        let new = set(PACKAGE, "Subject", "Fiction, general, sun").unwrap();
        assert!(
            new.contains("<dc:subject>Fiction, general</dc:subject><dc:subject>sun</dc:subject>")
        );
        assert_eq!(get(&new, "Subject").as_deref(), Some("Fiction, general, sun"));
    }

    #[test]
    fn ratings_are_those_of_calibre() {
        let new = set(PACKAGE, "Rating", "4").unwrap();
        assert!(new.contains(r#"<meta name="calibre:rating" content="8"></meta>"#), "{new}");
        assert_eq!(get(&new, "Rating").as_deref(), Some("4"));
        assert_eq!(get(&set(&new, "Rating", "").unwrap(), "Rating"), None);
        assert_eq!(set(PACKAGE, "Title", "").unwrap_err(), "A book has to have a title");
    }
}
