//! Tags in WAV files. There are two kinds: ID3, as in an MP3, which has room
//! for everything, and the older INFO, which is what Windows shows. Both are
//! written. The sound can be large and is not loaded.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::id3;
use crate::model::{Tag, TagWrite};

/// Keys in ID3, the same in the INFO tags as ExifTool calls them, and what
/// they are called in the file.
const TWINS: [(&str, &str, &[u8; 4]); 7] = [
    ("Title", "Title", b"INAM"),
    ("Artist", "Artist", b"IART"),
    ("Album", "Product", b"IPRD"),
    ("Genre", "Genre", b"IGNR"),
    ("Year", "DateCreated", b"ICRD"),
    ("Track", "TrackNumber", b"ITRK"),
    ("Keywords", "Keywords", b"IKEY"),
];
/// What ffmpeg calls the track.
const OTHER_TRACK: &[u8; 4] = b"IPRT";
/// More than any sensible amount of tags.
const MAX_BYTES: u32 = 64 * 1024 * 1024;

/// Going by its contents.
pub fn is_wav(path: &Path) -> bool {
    let mut start = [0; 12];
    File::open(path).and_then(|mut f| f.read_exact(&mut start)).is_ok()
        && start.starts_with(b"RIFF")
        && start.ends_with(b"WAVE")
}

pub fn is_key(key: &str) -> bool {
    key == "Rating" || TWINS.iter().any(|(k, _, _)| *k == key)
}

/// Show what is only in the older tags as if it were in ID3.
pub fn fill_in(path: &Path, tags: &mut Vec<Tag>) {
    let info = read_info(path).unwrap_or_default();
    for (key, older, name) in TWINS {
        let Some((_, value)) = info.iter().find(|(n, _)| same_part(n, name)) else { continue };
        // ExifTool can't read letters beyond ASCII that other programs write.
        let same = |t: &&mut Tag| t.namespace == "RIFF" && t.key == older;
        for tag in tags.iter_mut().filter(same) {
            tag.value.clone_from(value);
        }
        if !value.is_empty() && !tags.iter().any(|t| t.namespace == "ID3" && t.key == key) {
            let value = if key == "Year" { value.chars().take(4).collect() } else { value.clone() };
            tags.push(Tag { namespace: "ID3".into(), key: key.into(), value });
        }
    }
}

fn read_info(path: &Path) -> Result<Vec<([u8; 4], String)>, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let (chunks, _) = chunks(&mut file)?;
    for chunk in chunks.iter().filter(|c| &c.name == b"LIST" && c.size <= MAX_BYTES) {
        let list = chunk.load(&mut file)?;
        if let Some(info) = list.strip_prefix(b"INFO") {
            return Ok(parts(info)?.into_iter().map(|p| (p.name, decode(p.text))).collect());
        }
    }
    Ok(Vec::new())
}

/// The encoding isn't written anywhere.
fn decode(text: &[u8]) -> String {
    let text = text.split(|b| *b == 0).next().unwrap_or_default();
    let latin_1 = |_| text.iter().map(|b| char::from(*b)).collect();
    std::str::from_utf8(text).map_or_else(latin_1, str::to_owned).trim().to_owned()
}

fn same_part(found: &[u8; 4], name: &[u8; 4]) -> bool {
    found == name || (found == OTHER_TRACK && name == b"ITRK")
}

/// An INFO tag.
struct Part<'a> {
    name: [u8; 4],
    whole: &'a [u8],
    text: &'a [u8],
}

fn parts(mut info: &[u8]) -> Result<Vec<Part<'_>>, String> {
    let mut parts = Vec::new();
    while let Some(head) = info.get(..8) {
        let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        let whole = info.get(..8 + size).ok_or("The tags are damaged")?;
        let name = [head[0], head[1], head[2], head[3]];
        parts.push(Part { name, whole, text: &whole[8..] });
        info = info.get((8 + size).next_multiple_of(2)..).unwrap_or_default();
    }
    Ok(parts)
}

struct Chunk {
    name: [u8; 4],
    start: u64,
    size: u32,
}

impl Chunk {
    fn end(&self) -> u64 {
        self.start + 8 + u64::from(self.size).next_multiple_of(2)
    }

    fn load(&self, file: &mut File) -> Result<Vec<u8>, String> {
        if self.size > MAX_BYTES {
            return Err("The tags are too large".to_owned());
        }
        let mut body = vec![0; self.size as usize];
        file.seek(SeekFrom::Start(self.start + 8))
            .and_then(|_| file.read_exact(&mut body))
            .map_err(|e| e.to_string())?;
        Ok(body)
    }
}

/// Change the file, which should be a copy: a failure can leave it damaged.
pub fn write(path: &Path, writes: &[TagWrite]) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("Cannot write the tags: {e}");
    let mut file = File::options().read(true).write(true).open(path).map_err(failed)?;
    let (chunks, mut end) = chunks(&mut file)?;

    let (mut id3, mut info) = (None, None);
    for chunk in &chunks {
        match &chunk.name {
            b"id3 " | b"ID3 " if id3.is_none() => id3 = Some((chunk, chunk.load(&mut file)?)),
            b"LIST" if info.is_none() && chunk.size >= 4 && chunk.size <= MAX_BYTES => {
                let list = chunk.load(&mut file)?;
                if list.starts_with(b"INFO") {
                    info = Some((chunk, list));
                }
            }
            _ => {}
        }
    }
    let all: Vec<&TagWrite> = writes.iter().collect();
    let old =
        id3.as_ref().map_or(&[][..], |(_, tag)| if tag.starts_with(b"ID3") { tag } else { &[] });
    let new_id3 = id3::edit(old, &all)?;
    let new_info = edit_info(info.as_ref().map_or(b"INFO", |(_, list)| list), writes)?;

    // Last ones are replaced where they are, others can't change their size.
    let mut old: Vec<&Chunk> =
        [id3.map(|(c, _)| c), info.map(|(c, _)| c)].into_iter().flatten().collect();
    old.sort_by_key(|c| std::cmp::Reverse(c.start));
    for chunk in old {
        if chunk.end() >= end {
            end = chunk.start;
        } else {
            file.seek(SeekFrom::Start(chunk.start)).map_err(failed)?;
            file.write_all(b"JUNK").map_err(failed)?;
        }
    }
    // This also adds the byte that makes the last size even, if it is missing.
    file.set_len(end).map_err(failed)?;
    file.seek(SeekFrom::Start(end)).map_err(failed)?;
    for (name, body) in [(b"LIST", new_info), (b"id3 ", new_id3)] {
        if !body.is_empty() {
            let chunk = chunk(name, &body)?;
            file.write_all(&chunk).map_err(failed)?;
            end += chunk.len() as u64;
        }
    }
    let size = u32::try_from(end - 8).map_err(|_| "The file is too large")?;
    file.seek(SeekFrom::Start(4)).map_err(failed)?;
    file.write_all(&size.to_le_bytes()).map_err(failed)
}

/// The parts of the file, and where the last one ends.
fn chunks(file: &mut File) -> Result<(Vec<Chunk>, u64), String> {
    let damaged = || "The sound file is damaged or incomplete".to_owned();
    let length = file.seek(SeekFrom::End(0)).map_err(|e| e.to_string())?;
    let mut chunks = Vec::new();
    let mut start = 12;
    while start < length {
        let mut head = [0; 8];
        file.seek(SeekFrom::Start(start))
            .and_then(|_| file.read_exact(&mut head))
            .map_err(|_| damaged())?;
        let name = [head[0], head[1], head[2], head[3]];
        let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
        let chunk = Chunk { name, start, size };
        start = chunk.end();
        if !name.iter().all(|b| b.is_ascii_graphic() || *b == b' ')
            || chunk.start + 8 + u64::from(size) > length
        {
            return Err(damaged());
        }
        chunks.push(chunk);
    }
    Ok((chunks, start))
}

fn chunk(name: &[u8; 4], body: &[u8]) -> Result<Vec<u8>, String> {
    let size = u32::try_from(body.len()).map_err(|_| "The tags are too large")?;
    let mut chunk = [&name[..], &size.to_le_bytes(), body].concat();
    chunk.resize(chunk.len().next_multiple_of(2), 0);
    Ok(chunk)
}

/// The new version of a list of INFO tags, or nothing if none are left.
fn edit_info(list: &[u8], writes: &[TagWrite]) -> Result<Vec<u8>, String> {
    let twin = |write: &TagWrite| {
        TWINS.iter().find(|(key, _, _)| *key == write.key).map(|(_, _, name)| *name)
    };
    let mut new = b"INFO".to_vec();
    for Part { name, whole, .. } in parts(&list[4..])? {
        if !writes.iter().any(|w| twin(w).is_some_and(|twin| same_part(&name, twin))) {
            new.extend_from_slice(whole);
            new.resize(new.len().next_multiple_of(2), 0);
        }
    }
    for write in writes {
        if let (Some(name), Some(value)) = (twin(write), &write.value) {
            new.extend(chunk(name, &[value.as_bytes(), &[0]].concat())?);
        }
    }
    Ok(if new.len() == 4 { Vec::new() } else { new })
}

#[cfg(test)]
pub mod samples {
    use super::*;

    pub fn create(path: &Path) {
        let info = [
            b"INFO".to_vec(),
            chunk(b"INAM", b"Old\0").unwrap(),
            chunk(b"ISFT", b"Test\0").unwrap(),
        ];
        let parts = [
            chunk(b"fmt ", &[1, 0, 1, 0, 0x40, 0x1f, 0, 0, 0x40, 0x1f, 0, 0, 1, 0, 8, 0]).unwrap(),
            chunk(b"LIST", &info.concat()).unwrap(),
            chunk(b"data", b"sound").unwrap(),
        ]
        .concat();
        let size = u32::try_from(parts.len() + 4).unwrap().to_le_bytes();
        std::fs::write(path, [&b"RIFF"[..], &size, b"WAVE", &parts].concat()).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::Metadata;
    use crate::model::WriteDest;

    fn get(path: &Path, tag: &str) -> Option<String> {
        let (namespace, key) = tag.split_once(':').unwrap();
        let tags = Metadata::default().read(path);
        tags.into_iter().find(|t| t.namespace == namespace && t.key == key).map(|t| t.value)
    }

    #[test]
    fn both_kinds_of_tags_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        samples::create(&path);
        assert_eq!(get(&path, "ID3:Title").as_deref(), Some("Old"), "from the older tags");
        for value in ["Björk", "x", ""] {
            let write = |key: &str| TagWrite {
                namespace: "ID3".into(),
                key: key.into(),
                value: (!value.is_empty()).then(|| value.into()),
                is_list: false,
            };
            let keys = ["Title", "Artist", "Album", "Genre"];
            let results = Metadata::default().write(&path, WriteDest::Embedded, &keys.map(write));
            assert_eq!(results, [Ok(()), Ok(()), Ok(()), Ok(())], "{value}");
            for (key, older) in [("Title", "Title"), ("Artist", "Artist"), ("Album", "Product")] {
                assert_eq!(get(&path, &format!("ID3:{key}")).unwrap_or_default(), value);
                assert_eq!(get(&path, &format!("RIFF:{older}")).unwrap_or_default(), value);
            }
            let (chunks, end) = chunks(&mut File::open(&path).unwrap()).unwrap();
            let data = chunks.iter().find(|c| &c.name == b"data").unwrap();
            assert_eq!(data.load(&mut File::open(&path).unwrap()).unwrap(), b"sound");
            let size = std::fs::read(&path).unwrap()[4..8].to_vec();
            assert_eq!(size, u32::try_from(end - 8).unwrap().to_le_bytes());
        }
        assert_eq!(get(&path, "RIFF:Software").as_deref(), Some("Test"));
    }

    #[test]
    fn incomplete_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.wav");
        samples::create(&path);
        let file = std::fs::read(&path).unwrap();
        std::fs::write(&path, &file[..file.len() - 4]).unwrap();
        assert!(super::write(&path, &[]).unwrap_err().contains("damaged"));
    }
}
