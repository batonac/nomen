//! The properties at the top of Markdown files, as Obsidian, Jekyll, Hugo,
//! Pandoc and many others have them: YAML between lines of `---`, or TOML
//! between lines of `+++`.
//!
//! People write these by hand, with comments and in an order of their own. So
//! only the lines of the property in question are changed, and the result has to
//! say the same as before about all others.

use std::borrow::Cow;
use std::fs::{self, File};
use std::io::Read;
use std::ops::Range;
use std::path::Path;

use saphyr::{ScalarStyle, Yaml, YamlLoader};
use saphyr_parser::Parser;
use toml_edit::{DocumentMut, Item};

use crate::model::{Tag, TagWrite, split_tags};

/// For the properties that no other format has, by their own names.
pub const NAMESPACE: &str = "Frontmatter";

/// Keys in XMP, and the names that are in use for them, best first.
const KEYS: [(&str, &[&str]); 5] = [
    ("Title", &["title"]),
    ("Creator", &["author", "authors"]),
    ("Description", &["description"]),
    ("Subject", &["tags", "keywords"]),
    ("Rating", &["rating"]),
];

/// Enough to find the properties, which come first.
const MAX_HEAD: u64 = 1024 * 1024;
const MAX_BYTES: u64 = 64 * 1024 * 1024;

pub fn is_markdown(path: &Path) -> bool {
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_lowercase();
    ["md", "markdown", "mdown", "mkd", "mdx", "qmd", "rmd"].contains(&&*extension)
}

pub fn is_key(key: &str) -> bool {
    KEYS.iter().any(|(k, _)| *k == key)
}

/// The properties, if there are any that can be understood.
pub fn read(path: &Path) -> Vec<Tag> {
    let mut head = Vec::new();
    let file = File::open(path).and_then(|f| f.take(MAX_HEAD).read_to_end(&mut head));
    if file.is_err() {
        return Vec::new();
    }
    // It can end within a letter.
    let text = match std::str::from_utf8(&head) {
        Ok(text) => text,
        Err(e) => std::str::from_utf8(&head[..e.valid_up_to()]).unwrap_or_default(),
    };
    let Some(block) = Block::find(text) else { return Vec::new() };
    tags(block.format.read(&text[block.inner]).unwrap_or_default())
}

fn tags(properties: Vec<(String, Value)>) -> Vec<Tag> {
    let known = KEYS.map(|(key, names)| (key, find(&properties, names).map(|(name, _)| name)));
    let tag = |(name, value): &(String, Value)| {
        let key = known.iter().find(|(_, known)| *known == Some(name)).map(|(key, _)| *key);
        let value = match value {
            Value::Text { text, .. } => text.trim().to_owned(),
            Value::List(items) => items.join(if key == Some("Creator") { "; " } else { ", " }),
            Value::Other => return None,
        };
        let (namespace, key) = key.map_or((NAMESPACE, &**name), |key| ("XMP", key));
        let tag = Tag { namespace: namespace.into(), key: key.into(), value };
        (!tag.value.is_empty() && !tag.key.is_empty()).then_some(tag)
    };
    properties.iter().filter_map(tag).collect()
}

fn find<'a>(properties: &'a [(String, Value)], names: &[&str]) -> Option<&'a (String, Value)> {
    let named = |same: fn(&str, &str) -> bool| {
        names.iter().find_map(|name| properties.iter().find(|(n, _)| same(n, name)))
    };
    named(|a, b| a == b).or_else(|| named(|a, b| a.eq_ignore_ascii_case(b)))
}

/// Write a new version of the file at `from` to `to`.
pub fn write(from: &Path, to: &Path, writes: &[TagWrite]) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("Cannot change the file: {e}");
    if fs::metadata(from).map_err(failed)?.len() > MAX_BYTES {
        return Err("The file is too large".to_owned());
    }
    let text = String::from_utf8(fs::read(from).map_err(failed)?)
        .map_err(|_| "The text has an old encoding that cannot be changed".to_owned())?;
    fs::write(to, change(&text, writes)?).map_err(failed)
}

fn change(text: &str, writes: &[TagWrite]) -> Result<String, String> {
    let block = Block::find(text);
    let format = block.as_ref().map_or(Format::Yaml, |b| b.format);
    let mut inner = block.as_ref().map_or("", |b| &text[b.inner.clone()]).to_owned();
    let newline = if text.lines().next().is_some_and(|l| text[l.len()..].starts_with("\r\n")) {
        "\r\n"
    } else {
        "\n"
    };
    for write in writes {
        inner = set(&inner, format, newline, write)?;
    }

    let start = text.len() - text.trim_start_matches('\u{feff}').len();
    let Some(block) = block else {
        if inner.is_empty() {
            return Ok(text.to_owned());
        }
        let (mark, rest) = text.split_at(start);
        if has_json(rest) {
            return Err("Properties in JSON cannot be changed".to_owned());
        }
        let gap = if rest.is_empty() { "" } else { newline };
        return Ok(format!("{mark}---{newline}{inner}---{newline}{gap}{rest}"));
    };
    if inner.trim().is_empty() {
        let rest = &text[block.end..];
        let rest = rest.strip_prefix("\r\n").or(rest.strip_prefix('\n')).unwrap_or(rest);
        return Ok(format!("{}{rest}", &text[..start]));
    }
    Ok(format!("{}{inner}{}", &text[..block.inner.start], &text[block.inner.end..]))
}

/// Hugo can have that as well.
fn has_json(text: &str) -> bool {
    let mut values = serde_json::Deserializer::from_str(text).into_iter::<serde_json::Value>();
    text.starts_with('{') && matches!(values.next(), Some(Ok(serde_json::Value::Object(_))))
}

/// Set one property in the text of all of them.
fn set(text: &str, format: Format, newline: &str, write: &TagWrite) -> Result<String, String> {
    let before = format.read(text)?;
    let names = match KEYS.iter().find(|(key, _)| *key == write.key) {
        Some((_, names)) if write.namespace == "XMP" => *names,
        _ => &[&*write.key],
    };
    let old = if write.namespace == "XMP" {
        find(&before, names)
    } else {
        before.iter().find(|(name, _)| *name == write.key)
    };
    let (name, old) = old.map_or((names[0], None), |(name, value)| (name, Some(value)));
    if matches!(old, Some(Value::Other)) {
        return Err(format!("“{name}” has parts of its own, which Nomen cannot change"));
    }
    let Some(new) = New::from(write, old) else {
        return if old.is_none() {
            Ok(text.to_owned())
        } else {
            format.remove(text, name, newline)
        };
    };
    let text = format.replace(text, name, &new, newline)?;

    let after = format.read(&text)?;
    let others = |all: &[(String, Value)]| -> Vec<(String, Value)> {
        all.iter().filter(|(n, _)| n != name).cloned().collect()
    };
    let value = after.iter().find(|(n, _)| n == name).map(|(_, value)| value);
    let same = match (value, &new) {
        (Some(Value::Text { text, .. }), New::Text(new) | New::Typed(new)) => text == new,
        (Some(Value::List(items)), New::List(new)) => items == new,
        _ => false,
    };
    if !same || others(&before) != others(&after) {
        return Err(unusual());
    }
    Ok(text)
}

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Text {
        text: String,
        quoted: bool,
    },
    List(Vec<String>),
    /// Something with names or lists inside.
    Other,
}

enum New {
    Text(String),
    /// A number, date or "true", and not the text of one.
    Typed(String),
    List(Vec<String>),
}

impl New {
    /// Of the same kind as before. `None` is to remove it.
    fn from(write: &TagWrite, old: Option<&Value>) -> Option<Self> {
        let value = write.value.as_deref()?.trim();
        if value.is_empty() {
            return None;
        }
        let authors = write.namespace == "XMP" && write.key == "Creator";
        if write.is_list
            || matches!(old, Some(Value::List(_)))
            || (write.namespace == "XMP" && write.key == "Subject")
        {
            let items = if authors {
                value.split(';').map(str::trim).filter(|i| !i.is_empty()).collect()
            } else {
                split_tags(value)
            };
            let items: Vec<String> = items.into_iter().map(str::to_owned).collect();
            return (!items.is_empty()).then_some(Self::List(items));
        }
        let may_be_typed = match old {
            _ if write.namespace == "XMP" => write.key == "Rating",
            Some(Value::Text { text, quoted }) => {
                !quoted && (text.is_empty() || typed(text).is_some())
            }
            _ => true,
        };
        let typed = typed(value).filter(|_| may_be_typed);
        Some(typed.map_or_else(|| Self::Text(value.to_owned()), Self::Typed))
    }
}

/// The usual way to write it, if it is a number, a date or "true" or "false".
fn typed(value: &str) -> Option<String> {
    if value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false") {
        return Some(value.to_lowercase());
    }
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let number = value.strip_prefix('-').unwrap_or(value);
    let (whole, fraction) = number.split_once('.').unwrap_or((number, "0"));
    // Others are codes, and too long ones lose digits.
    let plain = whole == "0" || !whole.starts_with('0');
    if digits(whole) && digits(fraction) && plain && number.len() < 16 {
        return Some(value.to_owned());
    }

    // Our date columns have them in the way of EXIF.
    let (day, time) = match value.split_once(['T', ' ']) {
        Some((day, time)) => (day, Some(time)),
        None => (value, None),
    };
    let parts: Vec<&str> = day.split(['-', ':']).collect();
    let [year, month, date] = parts[..] else { return None };
    if [(year, 4), (month, 2), (date, 2)].iter().any(|(p, size)| !digits(p) || p.len() != *size) {
        return None;
    }
    let exif = day.contains(':');
    let day = jiff::civil::Date::new(year.parse().ok()?, month.parse().ok()?, date.parse().ok()?);
    let day = day.ok()?.to_string();
    match time {
        None => Some(day),
        Some("00:00:00") if exif => Some(day),
        Some(time) => {
            let clock = time.get(..8)?;
            clock.parse::<jiff::civil::Time>().ok()?;
            let zone = time[8..].bytes().all(|b| b.is_ascii_digit() || b"+-:.Z".contains(&b));
            let between = if exif { "T" } else { &value[10..11] };
            zone.then(|| format!("{day}{between}{time}"))
        }
    }
}

fn unusual() -> String {
    "The properties at the top of the file are written in an unusual way, and have to be changed \
     in a text editor"
        .to_owned()
}

fn damaged(error: impl std::fmt::Display) -> String {
    format!("The properties at the top of the file have a mistake: {error}")
}

/// Where the properties are.
struct Block {
    format: Format,
    /// Without the lines around them.
    inner: Range<usize>,
    /// Of the last line.
    end: usize,
}

impl Block {
    fn find(text: &str) -> Option<Self> {
        let mut at = text.len() - text.trim_start_matches('\u{feff}').len();
        let mut lines = text[at..].split_inclusive('\n');
        let first = lines.next()?;
        let (format, ends): (_, &[&str]) = match first.trim_end() {
            "---" => (Format::Yaml, &["---", "..."]),
            "+++" => (Format::Toml, &["+++"]),
            _ => return None,
        };
        at += first.len();
        let start = at;
        for line in lines {
            if ends.contains(&line.trim_end()) {
                return Some(Self { format, inner: start..at, end: at + line.len() });
            }
            at += line.len();
        }
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Yaml,
    Toml,
}

impl Format {
    fn read(self, text: &str) -> Result<Vec<(String, Value)>, String> {
        match self {
            Self::Yaml => read_yaml(text),
            Self::Toml => {
                let all = text.parse::<DocumentMut>().map_err(damaged)?;
                Ok(all.iter().map(|(name, item)| (name.to_owned(), toml_value(item))).collect())
            }
        }
    }

    fn replace(self, text: &str, name: &str, new: &New, newline: &str) -> Result<String, String> {
        match self {
            Self::Yaml => replace_yaml(text, name, new, newline),
            Self::Toml => {
                let mut all = text.parse::<DocumentMut>().map_err(damaged)?;
                let mut value = match new {
                    New::Text(text) => text.as_str().into(),
                    New::Typed(text) => text.parse::<toml_edit::Value>().map_err(damaged)?,
                    New::List(items) => toml_edit::Value::Array(items.iter().collect()),
                };
                match all.get_mut(name).and_then(Item::as_value_mut) {
                    Some(old) => {
                        // With the comment behind it.
                        *value.decor_mut() = old.decor().clone();
                        *old = value;
                    }
                    None => {
                        all.insert(name, Item::Value(value));
                    }
                }
                Ok(with_newlines(&all.to_string(), newline))
            }
        }
    }

    fn remove(self, text: &str, name: &str, newline: &str) -> Result<String, String> {
        let before = self.read(text)?;
        let text = match self {
            Self::Yaml => {
                let lines = lines_of(text, name).ok_or_else(unusual)?;
                format!("{}{}", &text[..lines.start], &text[lines.end..])
            }
            Self::Toml => {
                let mut all = text.parse::<DocumentMut>().map_err(damaged)?;
                all.remove(name);
                with_newlines(&all.to_string(), newline)
            }
        };
        let others = before.into_iter().filter(|(n, _)| n != name);
        if self.read(&text)? != others.collect::<Vec<_>>() {
            return Err(unusual());
        }
        Ok(text)
    }
}

fn with_newlines(text: &str, newline: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', newline)
}

fn toml_value(item: &Item) -> Value {
    let text = |value: &toml_edit::Value| match value {
        toml_edit::Value::String(text) => Some((text.value().clone(), true)),
        toml_edit::Value::Array(_) | toml_edit::Value::InlineTable(_) => None,
        other => Some((other.clone().decorated("", "").to_string(), false)),
    };
    match item {
        Item::Value(toml_edit::Value::Array(items)) => items
            .iter()
            .map(|item| text(item).map(|(text, _)| text))
            .collect::<Option<_>>()
            .map_or(Value::Other, Value::List),
        Item::Value(value) => {
            text(value).map_or(Value::Other, |(text, quoted)| Value::Text { text, quoted })
        }
        _ => Value::Other,
    }
}

fn read_yaml(text: &str) -> Result<Vec<(String, Value)>, String> {
    let mut loader = YamlLoader::<Yaml>::default();
    // As it is written: 1.10 is a version, and not 1.1.
    loader.early_parse(false);
    Parser::new_from_str(text).load(&mut loader, true).map_err(damaged)?;
    if let Some(error) = loader.error() {
        return Err(damaged(error));
    }
    let scalar = |node: &Yaml| match node {
        Yaml::Representation(text, style, None) => {
            let quoted = *style != ScalarStyle::Plain;
            let empty = !quoted && ["~", "null", "Null", "NULL"].contains(&&**text);
            Some((if empty { String::new() } else { text.clone().into_owned() }, quoted))
        }
        _ => None,
    };
    let value = |node: &Yaml| match node {
        Yaml::Sequence(items) => items
            .iter()
            .map(|item| scalar(item).map(|(text, _)| text))
            .collect::<Option<_>>()
            .map_or(Value::Other, Value::List),
        node => scalar(node).map_or(Value::Other, |(text, quoted)| Value::Text { text, quoted }),
    };
    match loader.into_documents().as_slice() {
        [] => Ok(Vec::new()),
        [Yaml::Mapping(all)] => all
            .iter()
            .map(|(name, node)| Ok((scalar(name).ok_or_else(unusual)?.0, value(node))))
            .collect(),
        [one] if scalar(one).is_some_and(|(text, quoted)| text.is_empty() && !quoted) => {
            Ok(Vec::new())
        }
        _ => Err(damaged("they are not a list of names and values")),
    }
}

/// The lines that a property takes up, without the comments and empty lines
/// before the next.
fn lines_of(text: &str, name: &str) -> Option<Range<usize>> {
    let (mut found, mut at): (Option<Range<usize>>, usize) = (None, 0);
    for line in text.split_inclusive('\n') {
        let (start, end) = (at, at + line.len());
        at = end;
        match &mut found {
            None if colon(line).is_some_and(|c| unquoted(&line[..c]) == name) => {
                found = Some(start..end);
            }
            None => {}
            Some(_) if line.trim().is_empty() || line.starts_with('#') => {}
            // Lists don't have to be indented.
            Some(range) if line.starts_with([' ', '\t']) || is_item(line) => range.end = end,
            Some(_) => break,
        }
    }
    found
}

fn is_item(line: &str) -> bool {
    line.strip_prefix('-').is_some_and(|rest| rest.starts_with([' ', '\t', '\r', '\n']))
}

/// Where the name at the start of a line ends.
fn colon(line: &str) -> Option<usize> {
    if line.starts_with([' ', '\t', '#']) {
        return None;
    }
    let from = match line.chars().next()? {
        quote @ ('"' | '\'') => line[1..].find(quote)? + 2,
        _ => 0,
    };
    let ends = |at: &usize| line[at + 1..].chars().next().is_none_or(char::is_whitespace);
    line[from..].match_indices(':').map(|(at, _)| from + at).find(ends)
}

fn unquoted(name: &str) -> &str {
    let name = name.trim_end();
    let inside = |quote| name.strip_prefix(quote).and_then(|n| n.strip_suffix(quote));
    inside('"').or_else(|| inside('\'')).unwrap_or(name)
}

/// The comment at the end of a line, with the space before it. `line` begins
/// after the colon.
fn comment(line: &str) -> &str {
    let line = line.trim_end();
    // What a quote has to follow so that it isn't an apostrophe.
    let (mut quote, mut before, mut last) = (None, ':', ':');
    for (at, c) in line.char_indices() {
        match quote {
            Some('"') if c == '"' && last == '\\' => {}
            Some(open) if c == open => quote = None,
            Some(_) => {}
            None if c == '#' && last.is_whitespace() => {
                return &line[line[..at].trim_end().len()..];
            }
            None if matches!(c, '"' | '\'') && ":[,{".contains(before) => quote = Some(c),
            None => {}
        }
        // Two backslashes are one, and escape nothing.
        last = if c == '\\' && last == '\\' { ' ' } else { c };
        if !c.is_whitespace() {
            before = c;
        }
    }
    ""
}

fn replace_yaml(text: &str, name: &str, new: &New, newline: &str) -> Result<String, String> {
    let exists = read_yaml(text)?.iter().any(|(n, _)| n == name);
    let Some(lines) = lines_of(text, name) else {
        if exists {
            return Err(unusual());
        }
        let gap = if text.is_empty() || text.ends_with('\n') { "" } else { newline };
        let name = scalar(name, false);
        return Ok(format!("{text}{gap}{name}: {}{newline}", in_line(new, false)));
    };
    let old = &text[lines.clone()];
    let first = old.split_inclusive('\n').next().unwrap_or(old);
    let colon = colon(first).ok_or_else(unusual)? + 1;
    let (name, rest) = first.split_at(colon);
    let comment = comment(rest);
    let value = rest.trim_end().strip_suffix(comment).unwrap_or(rest).trim();

    let item = old[first.len()..].lines().find(|l| is_item(&format!("{}\n", l.trim_start())));
    let new = match (new, item) {
        // One on each line, as before.
        (New::List(items), Some(item)) if value.is_empty() => {
            let indent = &item[..item.len() - item.trim_start().len()];
            let item = |i: &String| format!("{newline}{indent}- {}", scalar(i, false));
            format!("{name}{comment}{}", items.iter().map(item).collect::<String>())
        }
        _ => format!("{name} {}{comment}", in_line(new, value.starts_with(['"', '\'']))),
    };
    Ok(format!("{}{new}{newline}{}", &text[..lines.start], &text[lines.end..]))
}

fn in_line(new: &New, quoted: bool) -> String {
    match new {
        New::Typed(text) => text.clone(),
        New::Text(text) if quoted => in_quotes(text),
        New::Text(text) => scalar(text, false).into_owned(),
        New::List(items) => {
            let items: Vec<_> = items.iter().map(|i| scalar(i, true)).collect();
            format!("[{}]", items.join(", "))
        }
    }
}

/// With quotes if it could be taken for something else, also by the programs
/// that go by older versions of YAML.
fn scalar(text: &str, in_list: bool) -> Cow<'_, str> {
    const WORDS: [&str; 11] =
        ["true", "false", "yes", "no", "on", "off", "y", "n", "null", "nan", "inf"];
    let plain = text.starts_with(char::is_alphabetic)
        && !text.ends_with(|c: char| c == ':' || c.is_whitespace())
        && !text.contains(": ")
        && !text.contains(" #")
        && !text.contains(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        && !(in_list && text.contains([',', '[', ']', '{', '}', ':', '"']))
        && !WORDS.iter().any(|word| text.eq_ignore_ascii_case(word));
    if plain { Cow::Borrowed(text) } else { Cow::Owned(in_quotes(text)) }
}

fn in_quotes(text: &str) -> String {
    let mut quoted = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => quoted.extend(['\\', c]),
            '\n' => quoted += "\\n",
            '\t' => quoted += "\\t",
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{feff}') => {
                quoted += &format!("\\u{:04x}", c as u32);
            }
            c => quoted.push(c),
        }
    }
    quoted + "\""
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTE: &str = "---\n# About this note\ntitle: \"Old: one\" # shown in the list\ntags:\n  - sea\n  - sun # bright\n\n# For the web\ndraft: true\nversion: 1.10\ndate: 2024-05-06\naliases: [a, 'b, c']\nsummary: >\n  folded\n  text\n\nnested:\n  a: 1\n---\n# Heading\n\n---\ntext\n";

    fn set(text: &str, tag: &str, value: &str) -> Result<String, String> {
        let (namespace, key) = tag.split_once(':').unwrap();
        let value = (!value.is_empty()).then(|| value.to_owned());
        let is_list = key == "Subject";
        change(text, &[TagWrite { namespace: namespace.into(), key: key.into(), value, is_list }])
    }

    fn get(text: &str, tag: &str) -> Option<String> {
        let block = Block::find(text)?;
        let all = tags(block.format.read(&text[block.inner]).unwrap());
        all.into_iter().find(|t| format!("{}:{}", t.namespace, t.key) == tag).map(|t| t.value)
    }

    #[track_caller]
    fn replaced(tag: &str, value: &str, old: &str, new: &str) {
        assert!(NOTE.contains(old));
        assert_eq!(set(NOTE, tag, value).unwrap(), NOTE.replacen(old, new, 1));
    }

    #[test]
    fn only_the_lines_of_the_property_change() {
        replaced("XMP:Title", "New", "\"Old: one\" #", "\"New\" #");
        replaced("XMP:Title", "", "title: \"Old: one\" # shown in the list\n", "");
        replaced(
            "XMP:Subject",
            "sea, 2024, no",
            "  - sea\n  - sun # bright\n",
            "  - sea\n  - \"2024\"\n  - \"no\"\n",
        );
        replaced("XMP:Subject", "", "tags:\n  - sea\n  - sun # bright\n", "");
        replaced("XMP:Rating", "4", "  a: 1\n", "  a: 1\nrating: 4\n");
        replaced("XMP:Creator", "Björk", "  a: 1\n", "  a: 1\nauthor: Björk\n");
        replaced("Frontmatter:draft", "False", "draft: true", "draft: false");
        replaced("Frontmatter:version", "2.0", "1.10", "2.0");
        replaced("Frontmatter:date", "2025:01:02 00:00:00", "2024-05-06", "2025-01-02");
        replaced("Frontmatter:aliases", "x, z", "[a, 'b, c']", "[x, z]");
        replaced("Frontmatter:summary", "a: b\nc", ">\n  folded\n  text", "\"a: b\\nc\"");
    }

    #[test]
    fn properties_are_read_as_they_are_written() {
        for (tag, value) in [
            ("XMP:Title", "Old: one"),
            ("XMP:Subject", "sea, sun"),
            ("Frontmatter:version", "1.10"),
            ("Frontmatter:draft", "true"),
            ("Frontmatter:summary", "folded text"),
        ] {
            assert_eq!(get(NOTE, tag).as_deref(), Some(value));
        }
        assert_eq!(get(NOTE, "Frontmatter:nested"), None);
        assert_eq!(get("---\nauthors: [Doe, Roe]\n---\n", "XMP:Creator").unwrap(), "Doe; Roe");
    }

    #[test]
    fn files_without_properties_get_some_and_lose_them_again() {
        for text in
            ["", "# Heading\n", "\nText", "# Heading\r\n\r\nText\r\n", "\u{feff}Text", "---\nx"]
        {
            let new = set(text, "XMP:Title", "Yes").unwrap();
            assert_eq!(get(&new, "XMP:Title").as_deref(), Some("Yes"), "{new:?}");
            assert_eq!(new.contains("\r\n"), text.contains("\r\n"));
            assert_eq!(
                new.matches('\n').count() == new.matches("\r\n").count(),
                text.contains('\r')
            );
            assert_eq!(set(&new, "XMP:Title", "").unwrap(), text);
        }
    }

    #[test]
    fn what_is_not_understood_is_left_alone() {
        for text in [
            "---\ntitle: a: b\n---\n",
            "---\njust text\n---\n",
            "---\n{title: a, b: c}\n---\n",
            "---\ntitle: &a x\nother: *a\n---\n",
            "---\ntitle:\n  main: x\n---\n",
            "{\"title\": \"x\"}\ntext",
        ] {
            assert!(set(text, "XMP:Title", "New").is_err(), "{text}");
        }
    }

    #[test]
    fn any_text_comes_back_the_same() {
        let texts = [
            "- a",
            "'quoted'",
            "\"",
            "a #b",
            "it's # fine",
            "{x}",
            "[x]",
            "*x",
            "&x",
            "!x",
            "%x",
            "@x",
            "`x`",
            "null",
            "~",
            "0x1F",
            "12:30",
            "2024-01-01",
            "a\\b",
            "Two\nlines\n\nmore",
            "tab\there",
            "…",
            "日本",
            "🦀",
            "---",
            "x:",
            "a: b",
        ];
        for text in texts {
            for file in [NOTE, "text", "+++\ntitle = 'x' # c\n+++\n"] {
                let new = set(file, "XMP:Title", text).unwrap();
                assert_eq!(get(&new, "XMP:Title").as_deref(), Some(text), "{new}");
            }
            let item = text.replace(',', "");
            let new = set("---\ntags: [x]\n---\n", "XMP:Subject", &format!("{item}, z")).unwrap();
            assert_eq!(get(&new, "XMP:Subject"), Some(format!("{item}, z")), "{new}");
        }
    }

    #[test]
    fn toml_keeps_its_comments() {
        let text =
            "+++\n# Mine\ntitle = 'Old' # c\ndate = 2024-05-06\n\n[params]\na = 1\n+++\nText\n";
        let new = set(text, "XMP:Title", "New").unwrap();
        assert_eq!(new, text.replace("'Old'", "\"New\""));
        let new = set(text, "XMP:Subject", "a, b").unwrap();
        assert!(new.contains("tags = [\"a\", \"b\"]\n\n[params]"), "{new}");
        let new = set(text, "Frontmatter:date", "2025-01-02").unwrap();
        assert_eq!(new, text.replace("2024-05-06", "2025-01-02"));
        let windows = text.replace('\n', "\r\n");
        let new = set(&windows, "XMP:Title", "").unwrap();
        assert!(!new.contains("title") && new.matches('\n').count() == new.matches("\r\n").count());
    }
}
