//! Nomen: a native desktop file manager with metadata superpowers.
//!
//! Layering, from the bottom up:
//!
//! * [`db`]: the local index, a Turso database in MVCC mode with full-text search
//! * [`metadata`]: reading and writing embedded tags and xattrs
//! * [`index`]: keeps the index in step with the filesystem, and files with edits
//! * [`thumbnailer`]: pictures of files made by the system
//! * [`desktop`]: how programs and types of files are described on Linux
//! * [`apps`]: the programs that files can be opened with
//! * [`mounts`]: drives that had better not be looked at without need
//! * [`places`]: the system's standard folders, pinned folders and drives
//! * [`engine`]: the async API the UI talks to
//! * [`exchange`]: files on the clipboard and dragged between programs
//! * [`ui`]: the Slint front end

pub mod apps;
pub mod db;
pub mod desktop;
pub mod engine;
pub mod exchange;
pub mod fields;
pub mod fileops;
pub mod index;
pub mod metadata;
pub mod model;
pub mod mounts;
pub mod places;
pub mod presets;
pub mod preview;
pub mod thumbnailer;
pub mod ui;
