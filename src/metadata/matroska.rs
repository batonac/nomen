//! The title and tags of Matroska and WebM files.
//!
//! Only what describes the file as a whole is read and changed: there can also
//! be tags about a single track, a chapter or the season an episode is from.
//! Films are large, so nothing but the tags is ever loaded, and the video
//! stays where it is. Tags that have become too long for their place move to
//! the end of the file.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

use crate::model::{Tag, TagWrite, split_tags};

pub const NAMESPACE: &str = "Matroska";
/// Keys, and the names of the tags. The first one is written.
const KEYS: [(&str, &[&str]); 9] = [
    ("Title", &["TITLE"]),
    ("Artist", &["ARTIST"]),
    ("Album", &["ALBUM"]),
    ("PartNumber", &["PART_NUMBER"]),
    ("Genre", &["GENRE"]),
    ("DateReleased", &["DATE_RELEASED", "DATE"]),
    ("Description", &["DESCRIPTION"]),
    ("Keywords", &["KEYWORDS"]),
    ("Rating", &["RATING"]),
];

const EBML: u32 = 0x1a45_dfa3;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114d_9b74;
const SEEK: u32 = 0x4dbb;
const SEEK_ID: u32 = 0x53ab;
const SEEK_POSITION: u32 = 0x53ac;
const INFO: u32 = 0x1549_a966;
const TITLE: u32 = 0x7ba9;
const CLUSTER: u32 = 0x1f43_b675;
const TAGS: u32 = 0x1254_c367;
const TAG: u32 = 0x7373;
const TARGETS: u32 = 0x63c0;
const TARGET_TYPE_VALUE: u32 = 0x68ca;
/// Of a track, edition, chapter and attachment.
const TARGET_IDS: [u32; 4] = [0x63c5, 0x63c9, 0x63c4, 0x63c6];
const SIMPLE_TAG: u32 = 0x67c8;
const TAG_NAME: u32 = 0x45a3;
const TAG_STRING: u32 = 0x4487;
const VOID: u32 = 0xec;
const CRC_32: u32 = 0xbf;

/// More than any sensible amount of tags.
const MAX_BYTES: u64 = 16 * 1024 * 1024;
/// The level of a film, an episode or an album.
const WHOLE: u64 = 50;

/// Going by its contents.
pub fn is_matroska(path: &Path) -> bool {
    let mut start = [0; 4];
    File::open(path).and_then(|mut f| f.read_exact(&mut start)).is_ok()
        && start == EBML.to_be_bytes()
}

pub fn is_key(key: &str) -> bool {
    KEYS.iter().any(|(k, _)| *k == key)
}

fn names(key: &str) -> &'static [&'static str] {
    KEYS.iter().find(|(k, _)| *k == key).map_or(&[], |(_, names)| names)
}

/// The tags with one of our keys, if the file can be understood.
pub fn read(path: &Path) -> Option<Vec<Tag>> {
    let mut file = File::open(path).ok()?;
    let layout = Layout::read(&mut file).ok()?;
    let mut found: Vec<(String, String)> = Vec::new();
    if let Some(info) = &layout.info {
        let info = info.load(&mut file).ok()?;
        let title = children(&info).ok()?.into_iter().find(|c| c.id == TITLE);
        found.extend(title.map(|t| ("TITLE".to_owned(), string(&info[t.body]))));
    }
    for tags in &layout.tags {
        let tags = tags.load(&mut file).ok()?;
        for tag in children(&tags).ok()?.into_iter().filter(|c| c.id == TAG) {
            let tag = &tags[tag.body];
            if is_about_file(tag).ok()? {
                let simple = children(tag).ok()?.into_iter().filter(|c| c.id == SIMPLE_TAG);
                found.extend(simple.filter_map(|c| name_and_value(&tag[c.body])));
            }
        }
    }
    let value = |(key, names): &(&str, &[&str])| {
        let named = |name: &&str| -> Vec<&str> {
            let same = found.iter().filter(|(n, v)| n.eq_ignore_ascii_case(name) && !v.is_empty());
            same.map(|(_, v)| v.as_str()).collect()
        };
        let values = names.iter().map(named).find(|v| !v.is_empty())?;
        let value = match *key {
            "Title" => values[0].to_owned(),
            "Keywords" => values.iter().flat_map(|v| split_tags(v)).collect::<Vec<_>>().join(", "),
            // It can have decimals.
            "Rating" => match values[0].parse::<f64>() {
                Ok(stars) if (0.0..0.5).contains(&stars) => return None,
                Ok(stars) if (0.5..=5.0).contains(&stars) => format!("{stars:.0}"),
                _ => values[0].to_owned(),
            },
            _ => values.join(", "),
        };
        Some(Tag { namespace: NAMESPACE.into(), key: (*key).into(), value })
    };
    Some(KEYS.iter().filter_map(value).collect())
}

/// Change the file, which should be a copy: a failure can leave it damaged.
pub fn write(path: &Path, writes: &[TagWrite]) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("Cannot write the tags: {e}");
    let mut file = File::options().read(true).write(true).open(path).map_err(failed)?;
    let mut layout = Layout::read(&mut file)?;

    if let Some(title) = writes.iter().find(|w| w.key == "Title") {
        let old = layout.info.clone().ok_or_else(damaged)?;
        let info = old.load(&mut file)?;
        let mut new = without(&info, |c, _| c.id == TITLE)?;
        if let Some(title) = &title.value {
            new.extend(element(TITLE, title.as_bytes()));
        }
        layout.put(&mut file, INFO, Some(&old), new)?;
    }

    let mut left: Vec<&TagWrite> = writes.iter().filter(|w| w.value.is_some()).collect();
    for (i, old) in layout.tags.clone().iter().enumerate() {
        let tags = old.load(&mut file)?;
        let mut new = Vec::new();
        for child in children(&tags)? {
            let tag = &tags[child.body.clone()];
            if child.id == CRC_32 {
                continue;
            } else if child.id != TAG || !is_about_file(tag)? {
                new.extend_from_slice(&tags[child.whole]);
                continue;
            }
            let changed = |c: &Child, tag: &[u8]| {
                let name = name_and_value(&tag[c.body.clone()]).map(|(name, _)| name);
                let named =
                    |n: &&str| name.as_ref().is_some_and(|name| name.eq_ignore_ascii_case(n));
                c.id == SIMPLE_TAG && writes.iter().any(|w| names(&w.key).iter().any(named))
            };
            let mut kept = without(tag, changed)?;
            // The title is in the information about the file.
            for write in left.extract_if(.., |w| w.key != "Title") {
                kept.extend(simple_tag(write));
            }
            if children(&kept)?.iter().any(|c| c.id == SIMPLE_TAG) {
                new.extend(element(TAG, &kept));
            }
        }
        if i + 1 == layout.tags.len() {
            new.extend(new_tag(&mut left));
        }
        layout.put(&mut file, TAGS, Some(old), new)?;
    }
    if layout.tags.is_empty() {
        let new = new_tag(&mut left);
        if !new.is_empty() {
            layout.put(&mut file, TAGS, None, new)?;
        }
    }
    layout.finish(&mut file)?;
    file.flush().map_err(failed)
}

/// What is left of `writes` as a tag of its own.
fn new_tag(writes: &mut Vec<&TagWrite>) -> Vec<u8> {
    let simple: Vec<u8> =
        writes.extract_if(.., |w| w.key != "Title").flat_map(simple_tag).collect();
    if simple.is_empty() {
        return simple;
    }
    // No targets mean the file.
    element(TAG, &[element(TARGETS, &[]), simple].concat())
}

fn simple_tag(write: &TagWrite) -> Vec<u8> {
    let name = element(TAG_NAME, names(&write.key)[0].as_bytes());
    let value = element(TAG_STRING, write.value.as_deref().unwrap_or_default().as_bytes());
    element(SIMPLE_TAG, &[name, value].concat())
}

fn is_about_file(tag: &[u8]) -> Result<bool, String> {
    let Some(targets) = children(tag)?.into_iter().find(|c| c.id == TARGETS) else {
        return Ok(true);
    };
    let targets = &tag[targets.body];
    Ok(children(targets)?.into_iter().all(|c| match c.id {
        TARGET_TYPE_VALUE => number(&targets[c.body]) == WHOLE,
        // Zero means all of them.
        id if TARGET_IDS.contains(&id) => number(&targets[c.body]) == 0,
        _ => true,
    }))
}

fn name_and_value(simple_tag: &[u8]) -> Option<(String, String)> {
    let parts = children(simple_tag).ok()?;
    let part = |id| parts.iter().find(|c| c.id == id).map(|c| string(&simple_tag[c.body.clone()]));
    Some((part(TAG_NAME)?, part(TAG_STRING).unwrap_or_default()))
}

/// The children of an element for which `drop` isn't true. The checksum goes
/// too, and is added again when the element is written.
fn without(body: &[u8], drop: impl Fn(&Child, &[u8]) -> bool) -> Result<Vec<u8>, String> {
    let kept = children(body)?.into_iter().filter(|c| c.id != CRC_32 && !drop(c, body));
    Ok(kept.flat_map(|c| body[c.whole].to_vec()).collect())
}

/// Where the parts of a file are that matter here.
struct Layout {
    segment: Element,
    seek_head: Option<Element>,
    info: Option<Element>,
    tags: Vec<Element>,
    /// The parts that have moved: what, from where and to where.
    moved: Vec<(u32, Option<u64>, Option<u64>)>,
}

impl Layout {
    fn read(file: &mut File) -> Result<Self, String> {
        let length = file.seek(SeekFrom::End(0)).map_err(|_| damaged())?;
        let header = Element::read(file, 0, length)?;
        let segment = Element::read(file, header.end, length)?;
        if header.id != EBML || segment.id != SEGMENT {
            return Err(damaged());
        }
        let mut layout =
            Self { seek_head: None, info: None, tags: Vec::new(), moved: Vec::new(), segment };
        // Up to the video. What comes after it is listed in the seek head.
        let mut position = layout.segment.body;
        while position < layout.segment.end {
            let element = Element::read(file, position, layout.segment.end)?;
            if element.id == CLUSTER {
                break;
            }
            position = element.end;
            layout.add(element);
        }
        if let Some(seek_head) = &layout.seek_head {
            let entries = seek_entries(&seek_head.load(file)?)?;
            for (id, offset) in entries {
                let start = layout.segment.body.saturating_add(offset);
                if matches!(id, INFO | TAGS) && start >= position {
                    let element = Element::read(file, start, layout.segment.end)?;
                    if element.id != id {
                        return Err(damaged());
                    }
                    layout.add(element);
                }
            }
        }
        Ok(layout)
    }

    fn add(&mut self, element: Element) {
        match element.id {
            SEEK_HEAD if self.seek_head.is_none() => self.seek_head = Some(element),
            INFO if self.info.is_none() => self.info = Some(element),
            TAGS if self.tags.iter().all(|t| t.start != element.start) => self.tags.push(element),
            _ => {}
        }
    }

    /// Write an element in the place of `old` if there is room, or else at the
    /// end. An empty one goes away.
    fn put(
        &mut self,
        file: &mut File,
        id: u32,
        old: Option<&Element>,
        body: Vec<u8>,
    ) -> Result<(), String> {
        let checked = old.is_some_and(|o| o.has_checksum(file));
        let new = if body.is_empty() { Vec::new() } else { with_checksum(id, body, checked) };
        if let Some(old) = old {
            if old.end == self.segment.end && !new.is_empty() {
                self.segment.end = old.start + new.len() as u64;
                return write_at(file, old.start, &new);
            }
            let room = old.room(file, self.segment.end)?;
            if let Some(filled) = fill(&new, room) {
                if new.is_empty() {
                    self.moved.push((id, Some(old.start), None));
                }
                return write_at(file, old.start, &filled);
            }
            let empty = fill(&[], old.end - old.start).ok_or_else(damaged)?;
            write_at(file, old.start, &empty)?;
        }
        let end = self.segment.end;
        self.moved.push((id, old.map(|o| o.start), Some(end)));
        self.segment.end = end + new.len() as u64;
        write_at(file, end, &new)
    }

    /// Have the file say where everything is.
    fn finish(self, file: &mut File) -> Result<(), String> {
        let end = self.segment.end;
        file.set_len(end).map_err(|e| e.to_string())?;
        let width = self.segment.size_width;
        let size = size_bytes(end - self.segment.body, width).filter(|s| s.len() == width);
        let size = size.ok_or_else(no_room)?;
        write_at(file, self.segment.body - width as u64, &size)?;
        if self.moved.is_empty() {
            return Ok(());
        }
        let seek_head = self.seek_head.ok_or_else(no_room)?;
        let mut entries = seek_entries(&seek_head.load(file)?)?;
        for (id, old, new) in self.moved {
            let offset = |position: u64| position - self.segment.body;
            entries.retain(|(i, o)| *i != id || Some(*o) != old.map(offset));
            entries.extend(new.map(|new| (id, offset(new))));
        }
        let entry = |(id, offset): &(u32, u64)| {
            let offset = offset.to_be_bytes();
            let digits = offset.iter().position(|b| *b != 0).unwrap_or(7);
            let parts =
                [element(SEEK_ID, &id_bytes(*id)), element(SEEK_POSITION, &offset[digits..])];
            element(SEEK, &parts.concat())
        };
        let body = entries.iter().flat_map(entry).collect();
        let new = with_checksum(SEEK_HEAD, body, seek_head.has_checksum(file));
        let room = seek_head.room(file, end)?;
        write_at(file, seek_head.start, &fill(&new, room).ok_or_else(no_room)?)
    }
}

/// Which elements are where, from the beginning of the segment's contents.
fn seek_entries(seek_head: &[u8]) -> Result<Vec<(u32, u64)>, String> {
    let mut entries = Vec::new();
    for seek in children(seek_head)?.into_iter().filter(|c| c.id == SEEK) {
        let seek = &seek_head[seek.body];
        let parts = children(seek)?;
        let part = |id| parts.iter().find(|c| c.id == id).map(|c| number(&seek[c.body.clone()]));
        if let (Some(id), Some(offset)) = (part(SEEK_ID), part(SEEK_POSITION)) {
            entries.push((u32::try_from(id).map_err(|_| damaged())?, offset));
        }
    }
    Ok(entries)
}

/// An element in the file.
#[derive(Clone)]
struct Element {
    id: u32,
    start: u64,
    body: u64,
    end: u64,
    size_width: usize,
}

impl Element {
    fn read(file: &mut File, start: u64, limit: u64) -> Result<Self, String> {
        let mut head = Vec::new();
        file.seek(SeekFrom::Start(start))
            .and_then(|_| file.take(12).read_to_end(&mut head))
            .map_err(|e| e.to_string())?;
        let (id, id_width, size, size_width) = head_of(&head).ok_or_else(damaged)?;
        let size = size.ok_or("This is a live recording, which has no room for tags")?;
        let body = start + (id_width + size_width) as u64;
        let end = body.checked_add(size).filter(|end| *end <= limit).ok_or_else(damaged)?;
        Ok(Self { id, start, body, end, size_width })
    }

    fn load(&self, file: &mut File) -> Result<Vec<u8>, String> {
        let size = self.end - self.body;
        if size > MAX_BYTES {
            return Err("The tags are too large".to_owned());
        }
        let mut body = vec![0; usize::try_from(size).map_err(|_| damaged())?];
        file.seek(SeekFrom::Start(self.body))
            .and_then(|_| file.read_exact(&mut body))
            .map_err(|e| e.to_string())?;
        Ok(body)
    }

    fn has_checksum(&self, file: &mut File) -> bool {
        let mut start = [0];
        file.seek(SeekFrom::Start(self.body)).and_then(|_| file.read_exact(&mut start)).is_ok()
            && u32::from(start[0]) == CRC_32
    }

    /// Its own size and that of the empty space after it.
    fn room(&self, file: &mut File, limit: u64) -> Result<u64, String> {
        let mut end = self.end;
        while end < limit {
            let next = Element::read(file, end, limit)?;
            if next.id != VOID {
                break;
            }
            end = next.end;
        }
        Ok(end - self.start)
    }
}

/// An element within the body of another one.
struct Child {
    id: u32,
    body: Range<usize>,
    whole: Range<usize>,
}

fn children(parent: &[u8]) -> Result<Vec<Child>, String> {
    let mut children = Vec::new();
    let mut start = 0;
    while start < parent.len() {
        let (id, id_width, size, size_width) = head_of(&parent[start..]).ok_or_else(damaged)?;
        let body = start + id_width + size_width;
        let size = size.and_then(|s| usize::try_from(s).ok()).ok_or_else(damaged)?;
        let end = body.checked_add(size).filter(|e| *e <= parent.len()).ok_or_else(damaged)?;
        children.push(Child { id, body: body..end, whole: start..end });
        start = end;
    }
    Ok(children)
}

/// The id and size at the beginning of an element, each with how many bytes
/// it takes. There is no size if it isn't known.
fn head_of(bytes: &[u8]) -> Option<(u32, usize, Option<u64>, usize)> {
    let id_width = bytes.first()?.leading_zeros() as usize + 1;
    let id = bytes.get(..id_width).filter(|_| id_width <= 4)?;
    let rest = &bytes[id_width..];
    let size_width = rest.first()?.leading_zeros() as usize + 1;
    let size = number(rest.get(..size_width).filter(|_| size_width <= 8)?);
    let most = (1 << (7 * size_width)) - 1;
    let size = size & most;
    Some((u32::try_from(number(id)).ok()?, id_width, (size != most).then_some(size), size_width))
}

fn number(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |n, b| n << 8 | u64::from(*b))
}

fn string(bytes: &[u8]) -> String {
    // It may be filled up with zeros.
    String::from_utf8_lossy(bytes).trim_end_matches('\0').trim().to_owned()
}

fn id_bytes(id: u32) -> Vec<u8> {
    id.to_be_bytes().into_iter().skip_while(|b| *b == 0).collect()
}

/// In at least `width` bytes.
fn size_bytes(size: u64, width: usize) -> Option<Vec<u8>> {
    let width = (width..=8).find(|w| size < (1 << (7 * w)) - 1)?;
    Some((size | 1 << (7 * width)).to_be_bytes()[8 - width..].to_vec())
}

fn element(id: u32, body: &[u8]) -> Vec<u8> {
    // A size in memory always fits.
    let size = size_bytes(body.len() as u64, 1).unwrap_or_default();
    [&id_bytes(id), &size, body].concat()
}

fn with_checksum(id: u32, body: Vec<u8>, checked: bool) -> Vec<u8> {
    if !checked {
        return element(id, &body);
    }
    element(id, &[element(CRC_32, &crc_32(&body).to_le_bytes()), body].concat())
}

fn crc_32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
            if crc & 1 == 1 { crc >> 1 ^ 0xedb8_8320 } else { crc >> 1 }
        })
    })
}

/// `new` with empty space up to `room`, or `None` if it is too long.
fn fill(new: &[u8], room: u64) -> Option<Vec<u8>> {
    let rest = room.checked_sub(new.len() as u64)?;
    let mut filled = new.to_vec();
    match rest {
        0 => {}
        // Empty space needs two bytes, so make the size one byte wider.
        1 => {
            let (id, id_width, size, size_width) = head_of(new)?;
            let body = &new[id_width + size_width..];
            filled = [&id_bytes(id), &size_bytes(size?, size_width + 1)?, body].concat();
        }
        _ => {
            let size = (1..=8).find_map(|width| {
                let size = rest.checked_sub(1 + width as u64)?;
                size_bytes(size, width).filter(|s| s.len() == width)
            });
            filled.push(0xec);
            filled.extend(size?);
            filled.resize(usize::try_from(room).ok()?, 0);
        }
    }
    Some(filled)
}

fn write_at(file: &mut File, position: u64, bytes: &[u8]) -> Result<(), String> {
    file.seek(SeekFrom::Start(position))
        .and_then(|_| file.write_all(bytes))
        .map_err(|e| format!("Cannot write the tags: {e}"))
}

fn damaged() -> String {
    "The video is damaged or incomplete".to_owned()
}

fn no_room() -> String {
    "This file was made without room for tags. Running it through mkvmerge adds some".to_owned()
}

#[cfg(test)]
pub mod samples {
    use super::*;

    /// Tags about a track and a season, a seek head with room for more, and
    /// something that stands in for the video.
    pub fn create(path: &Path) {
        let simple = |name: &str, value: &str| {
            let parts = [element(TAG_NAME, name.as_bytes()), element(TAG_STRING, value.as_bytes())];
            element(SIMPLE_TAG, &parts.concat())
        };
        let about = |id, value: u8, tags: &[Vec<u8>]| {
            let targets = element(TARGETS, &element(id, &[value]));
            element(TAG, &[targets, tags.concat()].concat())
        };
        let tags = [
            about(TARGET_TYPE_VALUE, 60, &[simple("TITLE", "Season"), simple("GENRE", "Series")]),
            about(TARGET_IDS[0], 7, &[simple("ARTIST", "Singer")]),
            about(TARGET_TYPE_VALUE, 50, &[simple("DATE", "1999"), simple("COMMENT", "Mine")]),
        ];
        let info = with_checksum(INFO, element(0x4d80, b"Test"), true);
        let tags = element(TAGS, &tags.concat());
        let cluster = element(CLUSTER, b"video");
        let offset = |n: usize| u64::try_from(n).unwrap();
        let seek = |id, position: usize| {
            let position = offset(position).to_be_bytes();
            element(
                SEEK,
                &[element(SEEK_ID, &id_bytes(id)), element(SEEK_POSITION, &position)].concat(),
            )
        };
        let entries = [seek(INFO, 200), seek(TAGS, 200 + info.len())].concat();
        let seek_head = fill(&with_checksum(SEEK_HEAD, entries, true), 200).unwrap();
        let body = [seek_head, info, tags, cluster].concat();
        let mut file = element(EBML, &element(0x4282, b"matroska"));
        file.extend(id_bytes(SEGMENT));
        file.extend(size_bytes(offset(body.len()), 8).unwrap());
        file.extend(body);
        std::fs::write(path, file).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(path: &Path, changes: &[(&str, &str)]) -> Result<(), String> {
        let write = |(key, value): &(&str, &str)| TagWrite {
            namespace: NAMESPACE.into(),
            key: (*key).into(),
            value: (!value.is_empty()).then(|| (*value).into()),
            is_list: false,
        };
        write_all(path, &changes.iter().map(write).collect::<Vec<_>>())
    }

    fn write_all(path: &Path, writes: &[TagWrite]) -> Result<(), String> {
        super::write(path, writes)?;
        // Everything is still where the file says, and the checksums are right.
        let mut file = File::open(path).unwrap();
        let layout = Layout::read(&mut file).unwrap();
        assert_eq!(layout.segment.end, file.metadata().unwrap().len());
        let seek_head = layout.seek_head.clone().unwrap();
        for part in layout.tags.iter().chain(&layout.info).chain([&seek_head]) {
            let body = part.load(&mut file).unwrap();
            let first = children(&body).unwrap().remove(0);
            if first.id == CRC_32 {
                let sum = crc_32(&body[first.whole.end..]);
                assert_eq!(body[first.body], sum.to_le_bytes());
            }
        }
        for (id, offset) in seek_entries(&seek_head.load(&mut file).unwrap()).unwrap() {
            let found = Element::read(&mut file, layout.segment.body + offset, layout.segment.end);
            assert_eq!(found.unwrap().id, id);
        }
        Ok(())
    }

    fn get(path: &Path) -> Vec<(String, String)> {
        read(path).unwrap().into_iter().map(|t| (t.key, t.value)).collect()
    }

    fn pair(key: &str, value: &str) -> (String, String) {
        (key.into(), value.into())
    }

    #[test]
    fn only_tags_about_the_file_are_touched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mkv");
        samples::create(&path);
        assert_eq!(get(&path), [pair("DateReleased", "1999")]);
        let all = [
            ("Title", "Tïtle"),
            ("Artist", "Band"),
            ("Genre", "Drama"),
            ("DateReleased", "2001"),
            ("Keywords", "sea, sun"),
            ("Rating", "4"),
        ];
        set(&path, &all).unwrap();
        let mut found = get(&path);
        let mut wanted: Vec<_> = all.iter().map(|(k, v)| pair(k, v)).collect();
        found.sort();
        wanted.sort();
        assert_eq!(found, wanted);
        let contains = |text: &str| {
            let file = std::fs::read(&path).unwrap();
            file.windows(text.len()).any(|w| w == text.as_bytes())
        };
        for other in ["Season", "Series", "Singer", "Mine", "video"] {
            assert!(contains(other), "{other} is gone");
        }
        assert!(!contains("1999"));

        set(&path, &all.map(|(key, _)| (key, ""))).unwrap();
        assert_eq!(get(&path), []);
        assert!(contains("Singer") && contains("Mine"));
    }

    #[test]
    fn values_of_any_length_find_a_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mkv");
        samples::create(&path);
        // Growing and shrinking by every amount, over the widths of a size.
        for length in (1..40).chain(100..140).chain([20_000, 3, 129, 128, 127, 126, 125, 2]) {
            let value = "x".repeat(length);
            set(&path, &[("Title", &value), ("Description", &value)]).unwrap();
            let wanted =
                [pair("Title", &value), pair("DateReleased", "1999"), pair("Description", &value)];
            assert_eq!(get(&path), wanted, "{length}");
        }
    }

    #[test]
    fn damaged_files_and_live_recordings_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mkv");
        samples::create(&path);
        let file = std::fs::read(&path).unwrap();
        std::fs::write(&path, &file[..file.len() - 3]).unwrap();
        assert!(super::write(&path, &[]).unwrap_err().contains("damaged"));
        let mut live = file;
        let segment = live.windows(4).position(|w| w == SEGMENT.to_be_bytes()).unwrap() + 4;
        live[segment..segment + 8].copy_from_slice(&[1, 255, 255, 255, 255, 255, 255, 255]);
        std::fs::write(&path, live).unwrap();
        assert!(super::write(&path, &[]).unwrap_err().contains("live recording"));
    }
}
