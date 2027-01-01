//! Keywords and ratings in music, which the formats have room for but no
//! single name.
//!
//! Both are known here as "Keywords", and as "Rating" with one to five stars,
//! whatever the file calls them. In ID3 they are the field that several
//! players use for keywords and the "Popularimeter". Vorbis comments have a
//! field for each, with ratings up to 100.

use crate::model::{Tag, TagWrite, split_tags};

pub const KEYWORDS: &str = "KEYWORDS";
/// Give the tags found in music the names used here.
pub fn normalise(tags: &mut Vec<Tag>) {
    for tag in tags.iter_mut() {
        match (tag.namespace.as_str(), tag.key.as_str()) {
            ("ID3", "Popularimeter") => {
                let rating = tag.value.split_once("Rating=").map_or("", |(_, rest)| rest);
                let rating = rating.split(' ').next().and_then(|r| r.parse().ok());
                let Some(rating) = rating else { continue };
                tag.key = "Rating".into();
                tag.value = match stars(rating) {
                    0 => String::new(),
                    stars => stars.to_string(),
                };
            }
            ("ID3", key) if key.eq_ignore_ascii_case(KEYWORDS) => {
                tag.key = "Keywords".into();
                tag.value = split_tags(&tag.value).join(", ");
            }
            ("Vorbis", "Keywords") => tag.value = split_tags(&tag.value).join(", "),
            // Some players count to 5 instead of 100.
            ("Vorbis", "Rating") => match tag.value.parse::<u8>() {
                Ok(0) => tag.value.clear(),
                Ok(r @ 6..=100) => tag.value = r.div_ceil(20).to_string(),
                _ => {}
            },
            _ => {}
        }
    }
    tags.retain(|t| !t.value.is_empty());
    // The newer name of the same.
    if !tags.iter().any(|t| t.namespace == "ID3" && t.key == "Year") {
        let date = tags.iter().find(|t| t.namespace == "ID3" && t.key == "RecordingTime");
        if let Some(year) = date.and_then(|t| t.value.get(..4)).map(str::to_owned) {
            tags.push(Tag { namespace: "ID3".into(), key: "Year".into(), value: year });
        }
    }
}

fn stars(rating: u8) -> u8 {
    match rating {
        0 => 0,
        1..=31 => 1,
        32..=95 => 2,
        96..=159 => 3,
        160..=223 => 4,
        224.. => 5,
    }
}

/// The value to store for a tag as named here.
pub fn stored(write: &TagWrite) -> Option<String> {
    let value = write.value.clone()?;
    if write.namespace == "Vorbis" && write.key == "Rating" {
        return Some(value.parse::<u8>().map_or(value, |stars| (stars.min(5) * 20).to_string()));
    }
    Some(value)
}

/// Whether [`super::id3`] writes this tag, rather than ExifTool.
pub fn is_ours(write: &TagWrite) -> bool {
    write.namespace == "ID3" && matches!(write.key.as_str(), "Rating" | "Keywords")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratings_become_stars() {
        let read = |namespace: &str, key: &str, value: &str| {
            let tag = Tag { namespace: namespace.into(), key: key.into(), value: value.into() };
            let mut tags = vec![tag];
            normalise(&mut tags);
            tags.pop().map(|t| t.value)
        };
        for (stored, stars) in [(1, "1"), (64, "2"), (128, "3"), (196, "4"), (255, "5"), (242, "5")]
        {
            let value = format!("me Rating={stored} Count=3");
            assert_eq!(read("ID3", "Popularimeter", &value).as_deref(), Some(stars));
        }
        assert_eq!(read("ID3", "Popularimeter", "me Rating=0 Count=3"), None);
        for (stored, stars) in [("100", "5"), ("80", "4"), ("20", "1"), ("4", "4")] {
            assert_eq!(read("Vorbis", "Rating", stored).as_deref(), Some(stars));
        }
    }
}
