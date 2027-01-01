//! Ready-made column sets for common kinds of folder.

use crate::model::{ColumnSpec, DataType, WriteDest};

pub struct Preset {
    pub name: &'static str,
    columns: &'static [(&'static str, &'static str, &'static str, i64, DataType)],
}

impl Preset {
    pub fn columns(&self) -> Vec<ColumnSpec> {
        self.columns
            .iter()
            .map(|&(label, namespace, key, width_px, data_type)| ColumnSpec {
                label: label.to_owned(),
                namespace: namespace.to_owned(),
                key: key.to_owned(),
                data_type,
                write_dest: WriteDest::Embedded,
                width_px,
            })
            .collect()
    }
}

use DataType::{Date, Rating, Tags, Text};

pub const PRESETS: &[Preset] = &[
    Preset {
        name: "Images",
        columns: &[
            ("Title", "XMP", "Title", 160, Text),
            ("Description", "XMP", "Description", 220, Text),
            ("Creator", "XMP", "Creator", 130, Text),
            ("Keywords", "IPTC", "Keywords", 200, Tags),
            ("Rating", "XMP", "Rating", 90, Rating),
            ("Date Taken", "EXIF", "DateTimeOriginal", 150, Date),
            ("Camera", "EXIF", "Model", 130, Text),
            ("Aperture", "EXIF", "FNumber", 70, Text),
            ("Shutter", "EXIF", "ExposureTime", 90, Text),
            ("ISO", "EXIF", "ISO", 60, Text),
            ("Focal Length", "EXIF", "FocalLength", 90, Text),
        ],
    },
    Preset {
        name: "Documents",
        columns: &[
            ("Title", "XMP", "Title", 200, Text),
            ("Author", "XMP", "Creator", 140, Text),
            ("Description", "XMP", "Description", 250, Text),
            ("Subject", "XMP", "Subject", 180, Tags),
            ("Keywords", "PDF", "Keywords", 200, Tags),
            ("Created", "XMP", "CreateDate", 150, Date),
            ("Modified", "XMP", "ModifyDate", 150, Date),
            ("Pages", "PDF", "PageCount", 60, Text),
        ],
    },
    Preset {
        name: "Media",
        columns: &[
            ("Title", "ID3", "Title", 180, Text),
            ("Artist", "ID3", "Artist", 140, Text),
            ("Album", "ID3", "Album", 150, Text),
            ("Genre", "ID3", "Genre", 100, Text),
            ("Year", "ID3", "Year", 60, Text),
            ("Track", "ID3", "Track", 60, Text),
            ("Duration", "Composite", "Duration", 110, Text),
            ("Bit Rate", "MPEG", "AudioBitrate", 90, Text),
            ("Codec", "QuickTime", "CompressorName", 110, Text),
        ],
    },
];
