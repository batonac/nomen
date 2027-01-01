//! Keeps the video and sound of MP4 and QuickTime files out of ExifTool, which
//! would load them several times over.
//!
//! What it gets to change is a file made of only the parts with the tags. They
//! are then put into a copy of the real file, where the video doesn't change.
//! The movie header also says where in the file each bit of video is. If that
//! comes first, so that the video can be played while it is still being
//! downloaded, it stays there and the video makes room for it.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Begins the contents of a box that has XMP.
const XMP: [u8; 16] = [
    0xbe, 0x7a, 0xcf, 0xcb, 0x97, 0xa9, 0x42, 0xe8, 0x9c, 0x71, 0x99, 0x94, 0x91, 0xe3, 0xaf, 0xac,
];
/// More than the longest films need.
const MAX_BYTES: u64 = 512 * 1024 * 1024;
/// Room for later changes.
const PADDING: usize = 4096;

/// The part of a file that this is about.
pub struct Movie {
    start: Vec<u8>,
    header: Vec<u8>,
    xmp: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Part {
    kind: [u8; 4],
    start: u64,
    /// Where its contents begin.
    body: u64,
    end: u64,
    /// It has no size, but goes on to the end of the file.
    open: bool,
}

impl Movie {
    /// `None` if the file isn't a film or a song in this format.
    pub fn read(path: &Path) -> Result<Option<Self>, String> {
        let mut file = File::open(path).map_err(describe)?;
        let mut first = [0; 8];
        if file.read_exact(&mut first).is_err()
            || ![b"ftyp", b"moov", b"mdat", b"wide", b"free", b"skip"].contains(&&kind(&first))
        {
            return Ok(None);
        }
        let parts = parts(&mut file)?;
        // Pictures have their tags somewhere else.
        if !parts.iter().any(|p| &p.kind == b"moov") || parts.iter().any(|p| &p.kind == b"meta") {
            return Ok(None);
        }
        if parts.iter().filter(|p| &p.kind == b"moov").count() > 1 {
            return Err("The video has two headers".to_owned());
        }
        let mut movie = Self { start: Vec::new(), header: Vec::new(), xmp: Vec::new() };
        for part in parts {
            match &part.kind {
                b"ftyp" => movie.start = part.load(&mut file)?,
                b"moov" => movie.header = part.load(&mut file)?,
                b"uuid" if movie.xmp.is_empty() && part.is_xmp(&mut file) => {
                    movie.xmp = part.load(&mut file)?;
                }
                _ => {}
            }
        }
        Ok(Some(movie))
    }

    /// A file without any video. ExifTool would look for it in vain, so what
    /// says where it is goes by another name.
    pub fn without_video(&self) -> Result<Vec<u8>, String> {
        let mut header = self.header.clone();
        for (kind, at) in offsets(&header)? {
            header[at - 4..at].copy_from_slice(&hidden(kind));
        }
        Ok([&self.start[..], &header, &self.xmp].concat())
    }

    /// Write a copy of `from` with the parts of `changed`, a new version of
    /// [`Self::without_video`].
    pub fn merge(&self, changed: &[u8], from: &Path, to: &Path) -> Result<(), String> {
        let (mut header, mut xmp) = (Vec::new(), Vec::new());
        for (kind, start, body, end) in boxes(changed)? {
            let whole = &changed[start..end];
            match &kind {
                b"ftyp" if whole == self.start => {}
                b"moov" if header.is_empty() => header = whole.to_vec(),
                b"uuid" if xmp.is_empty() && changed[body..end].starts_with(&XMP) => {
                    xmp = whole.to_vec();
                }
                b"free" => {}
                _ => return Err("The tags of this video cannot be changed".to_owned()),
            }
        }
        let hidden_offsets = offsets(&header)?;
        for (kind, at) in &hidden_offsets {
            header[at - 4..*at].copy_from_slice(&shown(*kind));
        }
        if hidden_offsets.len() != offsets(&self.header)?.len() {
            return Err(damaged());
        }
        if header != self.header {
            name_encoding(&mut header)?;
        }

        if header == self.header || !copy_moving(from, to, &header)? {
            let copy = || io::copy(&mut File::open(from)?, &mut File::create(to)?);
            copy().map_err(describe)?;
            if header != self.header {
                put(to, &header, |part, _| &part.kind == b"moov")?;
            }
        }
        if xmp != self.xmp {
            put(to, &xmp, |part, file| part.is_xmp(file))?;
        }
        Ok(())
    }
}

/// ExifTool writes the texts of QuickTime in UTF-8, but leaves them marked as
/// being in the encoding of old Macs, which is what other programs then read.
fn name_encoding(header: &mut [u8]) -> Result<(), String> {
    const NO_LANGUAGE: [u8; 2] = [0x55, 0xc4];
    let mut texts = Vec::new();
    for (kind, _, body, end) in inside(header, (0, header.len()))? {
        if &kind == b"udta" {
            let found = inside(header, (body, end))?.into_iter();
            texts.extend(found.filter(|t| t.0[0] == 0xa9).map(|t| (t.2, t.3)));
        }
    }
    for (body, end) in texts {
        // A length and the language, before the text.
        let text = &header[body..end];
        let marked = text.len() > 4 && text[2..4] == [0, 0];
        if marked && !text.is_ascii() && std::str::from_utf8(&text[4..]).is_ok() {
            header[body + 2..body + 4].copy_from_slice(&NO_LANGUAGE);
        }
    }
    Ok(())
}

/// Copy a file with a longer header that comes before the video, which moves.
/// Returns `false`, without doing so, if there is no need or it isn't possible.
fn copy_moving(from: &Path, to: &Path, header: &[u8]) -> Result<bool, String> {
    let mut file = File::open(from).map_err(describe)?;
    let parts = parts(&mut file)?;
    let index = parts.iter().position(|p| &p.kind == b"moov").ok_or_else(damaged)?;
    let (old, room) = (&parts[index], room(&parts, index));
    // Video in fragments can't be played if the header comes after it.
    let fragments = parts.iter().any(|p| &p.kind == b"moof");
    let video_follows = parts[index..].iter().any(|p| &p.kind == b"mdat");
    if fits(header.len() as u64, room - old.start) || !(video_follows || fragments) {
        return Ok(false);
    }
    let impossible = || "The tags of this video cannot be changed".to_owned();
    // Something that counts from before the header to after it.
    if fragments && parts[..index].iter().any(|p| [b"sidx", b"moof"].contains(&&p.kind)) {
        return Err(impossible());
    }
    let mut new = header.to_vec();
    new.extend(free(PADDING));
    let by = old.start + new.len() as u64 - room;
    let length = parts.last().map_or(0, |p| p.end);
    if !move_offsets(&mut new[..header.len()], old.end, by, length)? {
        return if fragments { Err(impossible()) } else { Ok(false) };
    }
    let mut copy = || -> io::Result<()> {
        let mut to = File::create(to)?;
        file.rewind()?;
        io::copy(&mut (&file).take(old.start), &mut to)?;
        to.write_all(&new)?;
        file.seek(SeekFrom::Start(room))?;
        io::copy(&mut file, &mut to).map(|_| ())
    };
    copy().map_err(describe)?;
    if fragments {
        move_fragments(to, by)?;
    }
    Ok(true)
}

/// Correct what fragments say about where they are, after they have moved.
fn move_fragments(path: &Path, by: u64) -> Result<(), String> {
    let mut file = File::options().read(true).write(true).open(path).map_err(describe)?;
    for part in parts(&mut file)? {
        if ![b"moof", b"mfra"].contains(&&part.kind) {
            continue;
        }
        let mut whole = part.load(&mut file)?;
        let mut places = Vec::new();
        for (kind, _, body, end) in inside(&whole, (0, whole.len()))? {
            match &kind {
                b"traf" => {
                    for (kind, _, body, _) in inside(&whole, (body, end))? {
                        // If it says where it counts from, after its own
                        // number.
                        let flags = whole.get(body + 3).ok_or_else(damaged)?;
                        if &kind == b"tfhd" && flags & 1 != 0 {
                            places.push(body + 8..body + 16);
                        }
                    }
                }
                b"tfra" => places.extend(index_entries(&whole[body..end], body)?),
                _ => {}
            }
        }
        for place in places {
            let entry = whole.get_mut(place).ok_or_else(damaged)?;
            let moved = (number(entry) + by).to_be_bytes();
            let (over, moved) = moved.split_at(8 - entry.len());
            if over.iter().any(|b| *b != 0) {
                return Err("The video is too large".to_owned());
            }
            entry.copy_from_slice(moved);
        }
        write_at(&mut file, part.start, &whole)?;
    }
    Ok(())
}

/// Where in an index of fragments the places of these are. `start` is added.
fn index_entries(index: &[u8], start: usize) -> Result<Vec<std::ops::Range<usize>>, String> {
    let head = index.get(..16).ok_or_else(damaged)?;
    let width = if head[0] == 1 { 8 } else { 4 };
    // How long three other numbers of each entry are.
    let others = (0..3).map(|i| usize::from(head[11] >> (2 * i) & 3) + 1).sum::<usize>();
    let size = 2 * width + others;
    let count = usize::try_from(number(&head[12..16])).map_err(describe)?;
    if count > (index.len() - 16) / size {
        return Err(damaged());
    }
    // After the time.
    let place = |i| start + 16 + i * size + width;
    Ok((0..count).map(|i| place(i)..place(i) + width).collect())
}

/// Add `by` to all offsets after `after`. Returns `false` if one doesn't fit or
/// isn't in this file.
fn move_offsets(header: &mut [u8], after: u64, by: u64, length: u64) -> Result<bool, String> {
    for (kind, at) in offsets(header)? {
        if &kind == b"saio" {
            return Ok(false);
        }
        let width = if &kind == b"co64" { 8 } else { 4 };
        // After four bytes of version and flags.
        let count = header.get(at + 4..at + 8).ok_or_else(damaged)?;
        let count = usize::try_from(number(count)).map_err(describe)?;
        let end = count.checked_mul(width).and_then(|n| n.checked_add(at + 8));
        let table = end.and_then(|end| header.get_mut(at + 8..end)).ok_or_else(damaged)?;
        for entry in table.chunks_mut(width) {
            let offset = number(entry);
            if offset >= length {
                return Ok(false);
            }
            if offset >= after {
                let moved = (offset + by).to_be_bytes();
                if moved[..8 - width].iter().any(|b| *b != 0) {
                    return Ok(false);
                }
                entry.copy_from_slice(&moved[8 - width..]);
            }
        }
    }
    Ok(true)
}

/// Replace a part of the file at `path`, without moving anything else. It goes
/// to the end if it doesn't fit, or away if it is empty.
fn put(path: &Path, new: &[u8], is_old: impl Fn(&Part, &mut File) -> bool) -> Result<(), String> {
    let mut file = File::options().read(true).write(true).open(path).map_err(describe)?;
    let parts = parts(&mut file)?;
    let old = parts.iter().position(|p| is_old(p, &mut file));
    let mut end = parts.last().map_or(0, |p| p.end);
    if let Some(index) = old {
        let (old, room) = (&parts[index], room(&parts, index));
        if room == end {
            file.set_len(old.start).map_err(describe)?;
            return write_at(&mut file, old.start, new);
        }
        let size = room - old.start;
        if !new.is_empty() && fits(new.len() as u64, size) {
            write_at(&mut file, old.start, new)?;
            let rest = size - new.len() as u64;
            return if rest == 0 { Ok(()) } else { clear(&mut file, room - rest, rest) };
        }
        clear(&mut file, old.start, size)?;
    }
    if new.is_empty() {
        return Ok(());
    }
    // An index of video in fragments is looked for at the very end.
    let index = parts.last().filter(|p| &p.kind == b"mfra");
    let index = index.map(|p| p.load(&mut file).map(|i| (p.start, i))).transpose()?;
    let after = index.as_ref().map_or(&[][..], |(start, index)| {
        end = *start;
        index
    });
    if let Some(last) = parts.last().filter(|p| p.open) {
        // Or else it would go on into what comes now.
        let size = u32::try_from(last.end - last.start).map_err(|_| "The video is too large")?;
        write_at(&mut file, last.start, &size.to_be_bytes())?;
    }
    write_at(&mut file, end, &[new, after].concat())
}

/// Where the part and the empty ones after it end.
fn room(parts: &[Part], index: usize) -> u64 {
    let empty = |p: &&Part| [b"free", b"skip"].contains(&&p.kind) && !p.open;
    parts[index + 1..].iter().take_while(empty).last().unwrap_or(&parts[index]).end
}

/// What is left has to hold an empty part, if it is anything.
fn fits(size: u64, room: u64) -> bool {
    size == room || size + 8 <= room
}

/// Make an empty part of `size` bytes.
fn clear(file: &mut File, start: u64, size: u64) -> Result<(), String> {
    let short = u32::try_from(size).map_err(describe)?;
    write_at(file, start, &[&short.to_be_bytes()[..], b"free"].concat())?;
    // So that nothing finds the old tags.
    io::copy(&mut io::repeat(0).take(size - 8), file).map(|_| ()).map_err(describe)
}

fn free(size: usize) -> Vec<u8> {
    let mut part = u32::try_from(size).unwrap_or(8).to_be_bytes().to_vec();
    part.extend_from_slice(b"free");
    part.resize(size, 0);
    part
}

fn write_at(file: &mut File, start: u64, bytes: &[u8]) -> Result<(), String> {
    file.seek(SeekFrom::Start(start)).and_then(|_| file.write_all(bytes)).map_err(describe)
}

impl Part {
    fn load(&self, file: &mut File) -> Result<Vec<u8>, String> {
        let size = self.end - self.start;
        if size > MAX_BYTES {
            return Err("The tags of this video are too large".to_owned());
        }
        let mut part = vec![0; usize::try_from(size).map_err(describe)?];
        file.seek(SeekFrom::Start(self.start))
            .and_then(|_| file.read_exact(&mut part))
            .map_err(describe)?;
        if self.open {
            // Something may come after it in the file made of the parts.
            let size = u32::try_from(size).map_err(describe)?;
            part[..4].copy_from_slice(&size.to_be_bytes());
        }
        Ok(part)
    }

    fn is_xmp(&self, file: &mut File) -> bool {
        let mut id = [0; 16];
        &self.kind == b"uuid"
            && file.seek(SeekFrom::Start(self.body)).and_then(|_| file.read_exact(&mut id)).is_ok()
            && id == XMP
    }
}

/// The outermost parts of a file.
fn parts(file: &mut File) -> Result<Vec<Part>, String> {
    let length = file.seek(SeekFrom::End(0)).map_err(describe)?;
    let (mut parts, mut start) = (Vec::new(), 0);
    while start < length {
        let mut head = Vec::new();
        file.seek(SeekFrom::Start(start)).map_err(describe)?;
        (&*file).take(16).read_to_end(&mut head).map_err(describe)?;
        let (kind, width, size) = head_of(&head, length - start).ok_or_else(damaged)?;
        let open = number(&head[..4]) == 0;
        parts.push(Part { kind, start, body: start + width, end: start + size, open });
        start += size;
    }
    Ok(parts)
}

/// What a part in memory is, and where it and its contents begin and end.
type Found = ([u8; 4], usize, usize, usize);

/// The same in memory.
fn boxes(bytes: &[u8]) -> Result<Vec<Found>, String> {
    let (mut boxes, mut start) = (Vec::new(), 0);
    while start < bytes.len() {
        let rest = &bytes[start..];
        // Lists can end with a zero.
        if rest.len() < 8 && rest.iter().all(|b| *b == 0) {
            break;
        }
        let (kind, width, size) = head_of(rest, rest.len() as u64).ok_or_else(damaged)?;
        let end = start + usize::try_from(size).map_err(describe)?;
        boxes.push((kind, start, start + usize::try_from(width).map_err(describe)?, end));
        start = end;
    }
    Ok(boxes)
}

/// What is in the first of the parts in `range`, or in all of them if it is only
/// their contents.
fn inside(bytes: &[u8], range: (usize, usize)) -> Result<Vec<Found>, String> {
    let (mut start, end) = range;
    if start == 0 {
        start = boxes(bytes)?.first().ok_or_else(damaged)?.2;
    }
    let found = boxes(&bytes[start..end])?.into_iter();
    Ok(found.map(|(kind, a, body, b)| (kind, start + a, start + body, start + b)).collect())
}

/// What a part is, the size of its beginning and its own.
fn head_of(bytes: &[u8], rest: u64) -> Option<([u8; 4], u64, u64)> {
    let (width, size) = match number(bytes.get(..4)?) {
        0 => (8, rest),
        1 => (16, number(bytes.get(8..16)?)),
        size => (8, size),
    };
    (size >= width && size <= rest && bytes.len() >= 8).then(|| (kind(bytes), width, size))
}

fn kind(bytes: &[u8]) -> [u8; 4] {
    [bytes[4], bytes[5], bytes[6], bytes[7]]
}

/// The lists in a header of where in the file something is, each by what it is
/// and where its contents begin.
fn offsets(header: &[u8]) -> Result<Vec<([u8; 4], usize)>, String> {
    let (mut found, mut left) = (Vec::new(), vec![(0, header.len())]);
    while let Some((start, stop)) = left.pop() {
        for (kind, _, body, end) in boxes(&header[start..stop])? {
            match &kind {
                b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" => {
                    left.push((start + body, start + end));
                }
                b"stco" | b"co64" | b"saio" => found.push((kind, start + body)),
                _ if shown(kind) != kind => found.push((kind, start + body)),
                _ => {}
            }
        }
    }
    Ok(found)
}

fn hidden(kind: [u8; 4]) -> [u8; 4] {
    [b'x', kind[1], kind[2], kind[3]]
}

fn shown(hidden: [u8; 4]) -> [u8; 4] {
    match &hidden {
        b"xtco" => *b"stco",
        b"xo64" => *b"co64",
        b"xaio" => *b"saio",
        _ => hidden,
    }
}

fn number(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |n, b| n << 8 | u64::from(*b))
}

fn damaged() -> String {
    "The video is damaged or incomplete".to_owned()
}

#[allow(clippy::needless_pass_by_value, reason = "it is for map_err")]
fn describe(error: impl std::fmt::Display) -> String {
    format!("Cannot change the video: {error}")
}

#[cfg(test)]
pub mod samples {
    fn part(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let size = u32::try_from(body.len() + 8).unwrap();
        [&size.to_be_bytes()[..], kind, body].concat()
    }

    /// What the file says is at the place where its video should be.
    pub const VIDEO: &[u8] = b"here is the video";

    /// With these parts in this order. The one with the video can be "open".
    pub fn film(order: &[&str]) -> Vec<u8> {
        let header = |offset: u32| {
            let list = [&[0, 0, 0, 0, 0, 0, 0, 1][..], &offset.to_be_bytes()].concat();
            let mut inner = part(b"stco", &list);
            for kind in [b"stbl", b"minf", b"mdia", b"trak"] {
                inner = part(kind, &inner);
            }
            let mut movie = vec![0; 100];
            // A thousand units a second, and as long as that.
            (movie[14], movie[15], movie[18], movie[19]) = (3, 232, 3, 232);
            part(b"moov", &[part(b"mvhd", &movie), inner].concat())
        };
        let build = |offset| -> Vec<u8> {
            let part = |name: &&str| match *name {
                "moov" => header(offset),
                "mdat" => part(b"mdat", VIDEO),
                "open" => [&[0, 0, 0, 0], &b"mdat"[..], VIDEO].concat(),
                "free" => part(b"free", &[0; 20]),
                // They count from the video.
                "moof" => {
                    let place = u64::from(offset).to_be_bytes();
                    let head = part(b"tfhd", &[&[0, 0, 0, 1, 0, 0, 0, 1], &place[..]].concat());
                    part(b"moof", &part(b"traf", &head))
                }
                "mfra" => {
                    let head = [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
                    let index = [&head[..], &offset.to_be_bytes(), &[1, 1, 1]].concat();
                    part(b"mfra", &part(b"tfra", &index))
                }
                _ => panic!(),
            };
            let start = self::part(b"ftyp", b"isom\0\0\x02\0isommp42");
            [start, order.iter().flat_map(part).collect()].concat()
        };
        let place = build(0).windows(VIDEO.len()).position(|w| w == VIDEO).unwrap();
        build(u32::try_from(place).unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::Metadata;
    use crate::model::{TagWrite, WriteDest};

    fn save(path: &Path, value: &str) -> Vec<Result<(), String>> {
        let write = |tag: &str| {
            let (namespace, key) = tag.split_once(':').unwrap();
            TagWrite {
                namespace: namespace.into(),
                key: key.into(),
                value: (!value.is_empty()).then(|| value.into()),
                is_list: false,
            }
        };
        let writes = ["QuickTime:Title", "XMP:Description"].map(write);
        Metadata::default().write(path, WriteDest::Embedded, &writes)
    }

    fn get(path: &Path, key: &str) -> String {
        let tag = Metadata::default().read(path).into_iter().find(|t| t.key == key);
        tag.map(|t| t.value).unwrap_or_default()
    }

    /// The parts of the file, after checking that it says where the video is.
    fn check(path: &Path) -> Vec<String> {
        let file = std::fs::read(path).unwrap();
        let (_, start, _, end) =
            boxes(&file).unwrap().into_iter().find(|b| &b.0 == b"moov").unwrap();
        let header = &file[start..end];
        let (_, at) = offsets(header).unwrap()[0];
        let place = usize::try_from(number(&header[at + 8..at + 12])).unwrap();
        assert!(file[place..].starts_with(samples::VIDEO), "the video isn't where it should be");
        for (kind, start, _, end) in boxes(&file).unwrap() {
            let place = match &kind {
                b"moof" => number(&file[end - 8..end]),
                b"mfra" => number(&file[end - 7..end - 3]),
                _ => continue,
            };
            assert!(start > 0 && file[place as usize..].starts_with(samples::VIDEO), "fragments");
        }
        let names = boxes(&file).unwrap().into_iter();
        names.map(|b| String::from_utf8_lossy(&b.0).into_owned()).collect()
    }

    #[test]
    fn films_say_where_the_video_is_afterwards() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp4");
        for order in [
            &["moov", "mdat"][..],
            &["moov", "free", "mdat"],
            &["mdat", "moov"],
            &["moov", "open"],
            &["moov", "moof", "mdat", "mfra"],
        ] {
            std::fs::write(&path, samples::film(order)).unwrap();
            let long = "long ".repeat(3000);
            for value in ["Tïtle", "x", &long, "", "again"] {
                assert_eq!(save(&path, value.trim()), [Ok(()), Ok(())], "{order:?}");
                assert_eq!(get(&path, "Title"), value.trim(), "{order:?}");
                assert_eq!(get(&path, "Description"), value.trim(), "{order:?}");
                let parts = check(&path);
                let place = |name| parts.iter().position(|p| p == name).unwrap();
                match order.last() {
                    Some(&"mfra") => {
                        assert!(place("moov") < place("moof"), "it can't be played");
                        assert_eq!(parts.last().unwrap(), "mfra");
                    }
                    Some(&"moov") => assert!(place("moov") > place("mdat")),
                    _ => assert!(place("moov") < place("mdat"), "it must stay playable early"),
                }
            }
        }
    }

    #[test]
    fn later_changes_find_the_room_left_for_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp4");
        std::fs::write(&path, samples::film(&["moov", "mdat"])).unwrap();
        save(&path, "First");
        let size = std::fs::metadata(&path).unwrap().len();
        save(&path, "Another one");
        assert!(std::fs::metadata(&path).unwrap().len() < size + 200);
    }

    #[test]
    fn old_texts_get_the_right_encoding() {
        let text = |text: &[u8], language: [u8; 2]| {
            let size = u8::try_from(text.len()).unwrap();
            let body = [&[0, size], &language[..], text].concat();
            [&[0, 0, 0, size + 12][..], b"\xa9nam", &body].concat()
        };
        let header = |texts: &[Vec<u8>]| {
            let texts = texts.concat();
            let size = u8::try_from(texts.len()).unwrap();
            [&[0, 0, 0, size + 16][..], b"moov", &[0, 0, 0, size + 8], b"udta", &texts].concat()
        };
        let old = [text("ä".as_bytes(), [0, 0]), text(b"\x8a", [0, 0]), text(b"a", [0, 0])];
        let mut new = header(&old);
        name_encoding(&mut new).unwrap();
        let [_, mac, ascii] = old;
        assert_eq!(new, header(&[text("ä".as_bytes(), [0x55, 0xc4]), mac, ascii]));
    }

    #[test]
    fn incomplete_files_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp4");
        let film = samples::film(&["moov", "mdat"]);
        std::fs::write(&path, &film[..film.len() - 5]).unwrap();
        assert!(save(&path, "x")[0].is_err());
        assert_eq!(std::fs::read(&path).unwrap(), film[..film.len() - 5]);
    }
}
