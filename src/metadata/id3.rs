//! What ExifTool can't write to ID3 tags: keywords and ratings, and anything in
//! the tags of WAV files. The rest of a tag is copied byte for byte.

use std::borrow::Cow;
use std::ops::Range;

use super::music::KEYWORDS;
use crate::model::TagWrite;

/// Ratings belong to somebody. This name is the one that Windows uses, and
/// that other programs look for.
const RATED_BY: &[u8] = b"Windows Media Player 9 Series";
/// What Windows writes for one to five stars.
const STARS: [u8; 5] = [1, 64, 128, 196, 255];
/// Keys that are plain texts, and their names in version 2.2, 2.3 and 2.4.
const TEXTS: [(&str, [&[u8; 4]; 3]); 6] = [
    ("Title", [b"TT2\0", b"TIT2", b"TIT2"]),
    ("Artist", [b"TP1\0", b"TPE1", b"TPE1"]),
    ("Album", [b"TAL\0", b"TALB", b"TALB"]),
    ("Genre", [b"TCO\0", b"TCON", b"TCON"]),
    ("Track", [b"TRK\0", b"TRCK", b"TRCK"]),
    ("Year", [b"TYE\0", b"TYER", b"TDRC"]),
];
/// Room for later changes.
const PADDING: usize = 1024;
/// Sizes in a tag have 28 bits.
const MAX_SIZE: usize = 1 << 28;

const UNSYNCHRONISED: u8 = 0x80;
const EXTENDED: u8 = 0x40;
const FOOTER: u8 = 0x10;

/// Whether the tag is in an old form, made for players that take parts of it
/// for sound, that ExifTool refuses to change. [`write`] gets rid of it.
pub fn is_unsynchronised(file: &[u8]) -> bool {
    find(file).is_ok_and(|place| {
        let tag = &file[place.tag];
        tag.len() > 10 && tag[5] & UNSYNCHRONISED != 0
    })
}

/// The file with the changes made to its tag.
pub fn write(file: &[u8], writes: &[&TagWrite]) -> Result<Vec<u8>, String> {
    let place = find(file)?;
    let tag = edit(&file[place.tag.clone()], writes)?;
    if !place.in_chunk {
        return Ok([&tag, &file[place.tag.end..]].concat());
    }
    // A chunk of an AIFF: its name, its size, and a byte to make that even.
    let mut new = file[..place.around.start].to_vec();
    if !tag.is_empty() {
        new.extend_from_slice(b"ID3 ");
        new.extend_from_slice(&size_32(tag.len())?);
        new.extend_from_slice(&tag);
        new.resize(new.len().next_multiple_of(2), 0);
    }
    new.extend_from_slice(&file[place.around.end..]);
    let size = size_32(new.len() - 8)?;
    new[4..8].copy_from_slice(&size);
    Ok(new)
}

/// Where the tag is or should be.
struct Place {
    tag: Range<usize>,
    in_chunk: bool,
    /// With the rest of its chunk.
    around: Range<usize>,
}

fn find(file: &[u8]) -> Result<Place, String> {
    if !file.starts_with(b"FORM") {
        let size = if is_tag(file) {
            let footer = if file[5] & FOOTER != 0 { 10 } else { 0 };
            10 + size_28(&file[6..10]) + footer
        } else {
            0
        };
        if size > file.len() {
            return Err(damaged());
        }
        return Ok(Place { tag: 0..size, in_chunk: false, around: 0..size });
    }
    let mut start = 12;
    while let Some(head) = file.get(start..start + 8) {
        let body = start + 8;
        let end = body + u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
        if end > file.len() {
            return Err(damaged());
        }
        let next = end.next_multiple_of(2).min(file.len());
        if &head[..4] == b"ID3 " {
            let tag = if is_tag(&file[body..end]) { body..end } else { body..body };
            return Ok(Place { tag, in_chunk: true, around: start..next });
        }
        start = next;
    }
    let end = file.len();
    if end < 12 || start != end || !end.is_multiple_of(2) {
        return Err(damaged());
    }
    Ok(Place { tag: end..end, in_chunk: true, around: end..end })
}

fn is_tag(bytes: &[u8]) -> bool {
    bytes.len() >= 10 && bytes.starts_with(b"ID3")
}

fn damaged() -> String {
    "The ID3 tag is damaged".to_owned()
}

/// The new version of a tag, which is empty if the file has none.
pub fn edit(tag: &[u8], writes: &[&TagWrite]) -> Result<Vec<u8>, String> {
    // Version 2.3 is the one that everything can read.
    let (version, revision, flags) =
        if tag.is_empty() { (3, 0, 0) } else { (tag[3], tag[4], tag[5]) };
    if !(2..=4).contains(&version) || (version == 2 && flags & EXTENDED != 0) {
        return Err("This version of ID3 tags cannot be changed".to_owned());
    }
    let unsynchronised = flags & UNSYNCHRONISED != 0;
    let body = match tag.get(10..) {
        Some(rest) => rest.get(..size_28(&tag[6..10])).ok_or_else(damaged)?,
        None => &[],
    };
    let old_size = body.len();
    let body: Cow<[u8]> =
        if unsynchronised && version < 4 { synchronise(body).into() } else { body.into() };
    let mut frames = body.as_ref();
    if version > 2 && flags & EXTENDED != 0 {
        // A checksum and such, which would be wrong afterwards.
        let size = frames.get(..4).ok_or_else(damaged)?;
        let size = match version {
            3 => u32::from_be_bytes([size[0], size[1], size[2], size[3]]) as usize + 4,
            _ => size_28(size),
        };
        frames = frames.get(size..).ok_or_else(damaged)?;
    }

    let rating = writes.iter().find(|w| w.key == "Rating").map(|w| stars(w)).transpose()?;
    let keywords = writes.iter().find(|w| w.key == "Keywords").map(|w| w.value.as_deref());
    let names_of = |w: &TagWrite| TEXTS.iter().find(|(key, _)| *key == w.key).map(|(_, n)| n);
    let replaced = |name: &[u8]| {
        // Some tags have a name from another version.
        writes.iter().filter_map(|w| names_of(w)).flatten().any(|n| n.starts_with(name))
    };
    let mut new = Vec::with_capacity(frames.len() + PADDING);
    let mut rated = false;
    while let Some(frame) = Frame::next(frames, version)? {
        frames = &frames[frame.raw.len()..];
        let content = frame.content(version, unsynchronised);
        match (frame.name, rating, keywords) {
            (name, _, _) if replaced(name) => {}
            (b"POPM" | b"POP", Some(rating), _) => {
                // By whom, a zero, the rating and how often it was played.
                let Some(mut content) = content else { return Err(damaged()) };
                let end = content.iter().position(|b| *b == 0).ok_or_else(damaged)?;
                let old = content.get_mut(end + 1).ok_or_else(damaged)?;
                *old = rating;
                rated = true;
                if rating > 0 || content[end + 2..].iter().any(|b| *b != 0) {
                    add(&mut new, version, *b"POPM", &content)?;
                }
            }
            (b"TXXX" | b"TXX", _, Some(_)) if content.as_deref().is_some_and(is_keywords) => {}
            _ => {
                let start = new.len();
                new.extend_from_slice(frame.raw);
                if unsynchronised && version == 4 {
                    // It was said of the whole tag, which isn't true any more.
                    new[start + 9] |= 2;
                }
            }
        }
    }
    if let Some(rating) = rating.filter(|r| *r > 0 && !rated) {
        add(&mut new, version, *b"POPM", &[RATED_BY, &[0, rating, 0, 0, 0, 0]].concat())?;
    }
    for write in writes {
        if let (Some(names), Some(value)) = (names_of(write), &write.value) {
            let name = *names[usize::from(version) - 2];
            add(&mut new, version, name, &text(None, value, version))?;
        }
    }
    if let Some(Some(keywords)) = keywords {
        add(&mut new, version, *b"TXXX", &text(Some(KEYWORDS), keywords, version))?;
    }
    if new.is_empty() {
        return Ok(new);
    }
    // Leave the sound where it is if possible.
    let size = if new.len() <= old_size { old_size } else { new.len() + PADDING };
    if size >= MAX_SIZE {
        return Err("The ID3 tag would be too large".to_owned());
    }
    new.resize(size, 0);
    let mut head = b"ID3".to_vec();
    head.extend([version, revision, flags & !(UNSYNCHRONISED | EXTENDED | FOOTER)]);
    head.extend(bytes_28(size));
    Ok([head, new].concat())
}

fn stars(write: &TagWrite) -> Result<u8, String> {
    match write.value.as_deref().unwrap_or("0").parse() {
        Ok(0) => Ok(0),
        Ok(stars @ 1..=5_usize) => Ok(STARS[stars - 1]),
        _ => Err("A rating has 0 to 5 stars".to_owned()),
    }
}

struct Frame<'a> {
    name: &'a [u8],
    /// From its name to its end.
    raw: &'a [u8],
}

impl<'a> Frame<'a> {
    /// The first of `frames`, or `None` if there is only padding.
    fn next(frames: &'a [u8], version: u8) -> Result<Option<Self>, String> {
        if frames.iter().take(4).all(|b| *b == 0) {
            return Ok(None);
        }
        let head = if version == 2 { 6 } else { 10 };
        let bytes = frames.get(..head).ok_or_else(damaged)?;
        let name = &bytes[..if version == 2 { 3 } else { 4 }];
        // Anything else means that the last size was wrong.
        if !name.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b' ') {
            return Err(damaged());
        }
        let size = match version {
            2 => u32::from_be_bytes([0, bytes[3], bytes[4], bytes[5]]) as usize,
            3 => u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize,
            _ if bytes[4..8].iter().any(|b| *b >= 0x80) => return Err(damaged()),
            _ => size_28(&bytes[4..8]),
        };
        let raw = frames.get(..head + size).ok_or_else(damaged)?;
        Ok(Some(Self { name, raw }))
    }

    /// `None` if it is compressed or encrypted.
    fn content(&self, version: u8, unsynchronised: bool) -> Option<Vec<u8>> {
        if version == 2 {
            return Some(self.raw[6..].to_vec());
        }
        let (flags, content) = (self.raw[9], &self.raw[10..]);
        if version == 3 {
            return (flags == 0).then(|| content.to_vec());
        }
        if flags & !3 != 0 {
            return None;
        }
        let content = if flags & 1 != 0 { content.get(4..)? } else { content };
        Some(if flags & 2 != 0 || unsynchronised { synchronise(content) } else { content.to_vec() })
    }
}

/// Take out the zeros that were put in after each 0xff.
fn synchronise(bytes: &[u8]) -> Vec<u8> {
    let mut after_ff = false;
    let keep = |b: &&u8| {
        let added = after_ff && **b == 0;
        after_ff = **b == 0xff;
        !added
    };
    bytes.iter().filter(keep).copied().collect()
}

fn add(frames: &mut Vec<u8>, version: u8, name: [u8; 4], content: &[u8]) -> Result<(), String> {
    if version == 2 {
        // "POP" and "TXX".
        frames.extend_from_slice(&name[..3]);
        let size = size_32(content.len())?;
        frames.extend_from_slice(&size[1..]);
    } else {
        frames.extend_from_slice(&name);
        let size = if version == 3 { size_32(content.len())? } else { bytes_28(content.len()) };
        frames.extend_from_slice(&size);
        frames.extend_from_slice(&[0, 0]);
    }
    frames.extend_from_slice(content);
    Ok(())
}

/// A text, which can have a description.
fn text(description: Option<&str>, value: &str, version: u8) -> Vec<u8> {
    let utf_16 = |s: &str| {
        let units = std::iter::once(0xfeff).chain(s.encode_utf16());
        units.flat_map(u16::to_le_bytes).collect::<Vec<u8>>()
    };
    let (encoding, mut text) = match version {
        _ if value.is_ascii() => (0, Vec::new()),
        4 => (3, Vec::new()),
        _ => (1, Vec::new()),
    };
    if let Some(description) = description {
        if encoding == 1 {
            text.extend(utf_16(description));
            text.push(0);
        } else {
            text.extend_from_slice(description.as_bytes());
        }
        text.push(0);
    }
    text.extend(if encoding == 1 { utf_16(value) } else { value.as_bytes().to_vec() });
    text.insert(0, encoding);
    text
}

/// Whether a text has the description "keywords", however encoded.
fn is_keywords(content: &[u8]) -> bool {
    let Some((encoding, text)) = content.split_first() else { return false };
    let description: Vec<u8> = if matches!(encoding, 1 | 2) {
        let units = text.as_chunks::<2>().0.iter().take_while(|unit| **unit != [0, 0]);
        // The characters that matter have one byte, next to a zero.
        units
            .filter(|u| !matches!(u, [0xff, 0xfe] | [0xfe, 0xff]))
            .map(|u| u[0].max(u[1]))
            .collect()
    } else {
        text.iter().copied().take_while(|b| *b != 0).collect()
    };
    description.eq_ignore_ascii_case(KEYWORDS.as_bytes())
}

/// Sizes that leave the highest bit of each byte alone.
fn size_28(bytes: &[u8]) -> usize {
    bytes.iter().take(4).fold(0, |size, b| size << 7 | usize::from(b & 0x7f))
}

fn bytes_28(size: usize) -> [u8; 4] {
    [21, 14, 7, 0].map(|shift| (size >> shift & 0x7f) as u8)
}

fn size_32(size: usize) -> Result<[u8; 4], String> {
    u32::try_from(size).map(u32::to_be_bytes).map_err(|_| "The file is too large".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOUND: &[u8] = b"\xff\xfb\x90\x00sound";

    fn frame(version: u8, name: [u8; 4], content: &[u8]) -> Vec<u8> {
        let mut frame = Vec::new();
        add(&mut frame, version, name, content).unwrap();
        frame
    }

    fn mp3(version: u8, flags: u8, frames: &[u8]) -> Vec<u8> {
        let head = [b'I', b'D', b'3', version, 0, flags];
        [&head, &bytes_28(frames.len())[..], frames, SOUND].concat()
    }

    fn set(file: &[u8], key: &str, value: &str) -> Vec<u8> {
        let write = TagWrite {
            namespace: "ID3".into(),
            key: key.into(),
            value: (!value.is_empty()).then(|| value.into()),
            is_list: false,
        };
        let new = write_checked(file, &write);
        assert!(new.ends_with(&file[find(file).unwrap().around.end..]));
        new
    }

    fn write_checked(file: &[u8], change: &TagWrite) -> Vec<u8> {
        write(file, &[change]).unwrap()
    }

    fn contains(file: &[u8], part: &[u8]) -> bool {
        file.windows(part.len()).any(|w| w == part)
    }

    #[test]
    fn other_frames_are_kept_as_they_are() {
        for version in [2, 3, 4] {
            let lyrics = frame(version, *b"SYLT", b"\0eng\x02\x01\0a\0\0\0\0\x01");
            let other = frame(version, *b"TXXX", b"\0custom\0c");
            let old = [
                lyrics.clone(),
                frame(version, *b"POPM", b"me\0\x40\0\0\x01\x2c"),
                frame(version, *b"TXXX", b"\x01\xff\xfeK\0e\0y\0w\0o\0r\0d\0s\0\0\0\xff\xfex\0"),
                other.clone(),
            ]
            .concat();
            let file = mp3(version, 0, &old);
            let new = set(&set(&file, "Rating", "4"), "Keywords", "sea, sün");
            assert!(contains(
                &new,
                &[lyrics, frame(version, *b"POPM", b"me\0\xc4\0\0\x01\x2c"), other].concat()
            ));
            assert!(contains(
                &new,
                &frame(version, *b"TXXX", &text(Some(KEYWORDS), "sea, sün", version))
            ));
            assert!(!contains(&new, b"K\0e\0y\0w"), "the old keywords are still there");

            // How often it was played stays.
            let none = set(&set(&new, "Rating", ""), "Keywords", "");
            assert!(contains(&none, b"me\0\0\0\0\x01\x2c") && !contains(&none, b"KEYWORDS"));
        }
    }

    #[test]
    fn the_sound_does_not_move_without_need() {
        let file = mp3(3, 0, &[frame(3, *b"TIT2", b"\0Title"), vec![0; 200]].concat());
        assert_eq!(set(&file, "Rating", "5").len(), file.len());
    }

    #[test]
    fn files_without_a_tag_get_one_and_lose_it_again() {
        let new = set(SOUND, "Rating", "5");
        assert!(new.starts_with(b"ID3\x03") && contains(&new, b"Series\0\xff"));
        assert_eq!(set(&new, "Rating", ""), SOUND);

        let aiff = b"FORM\0\0\0\x0eAIFFSSND\0\0\0\x02ab";
        let new = set(aiff, "Keywords", "sea");
        assert_eq!(size_32(new.len() - 8).unwrap(), new[4..8]);
        assert!(new[12..].starts_with(b"SSND\0\0\0\x02abID3 "));
        assert_eq!(set(&new, "Keywords", ""), aiff);
    }

    #[test]
    fn old_forms_are_replaced_by_the_usual_one() {
        // In version 2.3 it is done to the tag as a whole.
        let title = frame(3, *b"TIT2", b"\x01\xff\xfeT\0");
        let changed = [&title[..12], &[0], &title[12..]].concat();
        let file = mp3(3, UNSYNCHRONISED, &changed);
        assert!(is_unsynchronised(&file));
        let new = set(&file, "Rating", "1");
        assert!(!is_unsynchronised(&new) && contains(&new, &title));
        // And in 2.4 to each frame.
        let mut title = frame(4, *b"TIT2", b"\x01\xff\0\xfeT\0");
        let new = set(&mp3(4, UNSYNCHRONISED, &title), "Rating", "1");
        title[9] = 2;
        assert!(!is_unsynchronised(&new) && contains(&new, &title));
    }

    #[test]
    fn damaged_tags_are_left_alone() {
        let write = |file: &[u8]| {
            let change = TagWrite {
                namespace: "ID3".into(),
                key: "Rating".into(),
                value: Some("3".into()),
                is_list: false,
            };
            super::write(file, &[&change])
        };
        let long = [b"TIT2\0\0\x01\0\0\0".as_slice(), b"short"].concat();
        assert!(write(&mp3(3, 0, &long)).is_err());
        assert!(write(&mp3(3, 0, b"TIT2\0\0\0\x01\0\0\0??garbage????")).is_err());
        assert!(write(b"ID3\x03\0\0\0\0\x7f\0cut off").is_err());
        assert!(write(b"FORM\0\0\0\x0eAIFFSSND\0\0\x01\x02ab").is_err());
    }
}
