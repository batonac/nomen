//! Small changes to XML that leave the rest of the text as it is.

use std::ops::Range;

use roxmltree::{Document, Node, ParsingOptions};

/// Texts to put in the place of others, which must not overlap.
pub type Edits = Vec<(Range<usize>, String)>;

pub fn parse(text: &str) -> Result<Document<'_>, String> {
    // Without entities that grow beyond all bounds, which the parser refuses.
    let options = ParsingOptions { allow_dtd: true, ..ParsingOptions::default() };
    Document::parse_with_options(text, options).map_err(|e| format!("The file is damaged: {e}"))
}

/// All text in an element.
pub fn text_of(node: Node) -> String {
    let text: String = node.descendants().filter(Node::is_text).filter_map(|n| n.text()).collect();
    text.trim().to_owned()
}

/// Add `new` at the end of `parent`.
pub fn insert(text: &str, parent: Node, new: &str, edits: &mut Edits) {
    let range = parent.range();
    let source = &text[range.clone()];
    if source.ends_with("/>") {
        let name = source[1..].split([' ', '\t', '\r', '\n', '/', '>']).next().unwrap_or_default();
        edits.push((range.end - 2..range.end, format!(">{new}</{name}>")));
    } else if let Some(end) = source.rfind("</") {
        edits.push((range.start + end..range.start + end, new.to_owned()));
    }
}

/// Replace what is in an element, but not its attributes.
pub fn set_text(text: &str, node: Node, value: &str, edits: &mut Edits) {
    let range = node.range();
    // They can have a bracket in them.
    let from = node.attributes().map(|a| a.range().end).max().unwrap_or(range.start);
    let start = text[from..range.end].find('>').map(|at| from + at + 1);
    let end = text[range.clone()].rfind("</").map(|at| range.start + at);
    match start.zip(end) {
        Some((start, end)) if start <= end => edits.push((start..end, escape(value))),
        _ => insert(text, node, &escape(value), edits),
    }
}

pub fn apply(text: &str, mut edits: Edits) -> Result<String, String> {
    edits.sort_by_key(|(range, _)| std::cmp::Reverse((range.start, range.end)));
    edits.dedup();
    let (mut new, mut before) = (text.to_owned(), text.len());
    for (range, replacement) in edits {
        // Entities can make the same text appear in several places.
        if range.end > before {
            return Err("The file is too unusual to be changed".to_owned());
        }
        before = range.start;
        new.replace_range(range, &replacement);
    }
    Ok(new)
}

/// An element to be put into `parent`.
pub fn element(parent: Node, (namespace, prefix): (&str, &str), name: &str, body: &str) -> String {
    match parent.lookup_prefix(namespace).filter(|p| !p.is_empty()) {
        Some(known) => format!("<{known}:{name}>{body}</{known}:{name}>"),
        None if parent.lookup_namespace_uri(None) == Some(namespace) => {
            format!("<{name}>{body}</{name}>")
        }
        None => {
            format!(r#"<{prefix}:{name} xmlns:{prefix}="{namespace}">{body}</{prefix}:{name}>"#)
        }
    }
}

pub fn escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => escaped += "&amp;",
            '<' => escaped += "&lt;",
            '>' => escaped += "&gt;",
            '\r' => {}
            '\n' | '\t' => escaped.push(c),
            // XML has no way to write these.
            c if c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}') => {}
            c => escaped.push(c),
        }
    }
    escaped
}
