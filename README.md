# Nomen

A native desktop file manager that shows and edits file metadata like a
spreadsheet. Written entirely in Rust: [Slint](https://slint.dev) draws the
window, [Turso](https://turso.tech) holds the index, and
[exiftool-rs](https://crates.io/crates/exiftool-rs) reads and writes EXIF, IPTC,
XMP, ID3 and PDF tags in-process. There is no web view, JavaScript or Perl.

## Installing

With Nix, including a menu entry on Linux:

```sh
nix profile install github:batonac/nomen
```

## Developing

```sh
nix develop            # or direnv; otherwise Rust 1.95+, pkg-config and fontconfig
cargo run --release [folder]
cargo test
```

Without an argument Nomen opens the last folder. Its index lives in `~/.nomen`;
set `NOMEN_DATA_DIR` to use another place, for example while developing.

## Using it

| Key | |
| --- | --- |
| Arrows, Home, End, Page Up/Down | Move; with Shift, select a range |
| Enter, or double-click on the icon | Open |
| F2, or double-click | Edit the cell; Enter and Tab save and move on, Esc cancels |
| Backspace, Alt+Left | Parent folder |
| F6, Ctrl+L | Type a path |
| Ctrl+F | Search names and metadata |
| Ctrl+A, Ctrl+Z, Delete, F5 | Select all, undo the last edit, move to trash, reload |

- **Columns** adds a preset or any tag, such as `XMP:Title`, `EXIF:Model` or
  `user:project`. Each folder remembers its columns. Right-click a column's
  heading to move or remove it, and use **Views** to save a set under a name.
- Drag the square in the corner of a cell to fill its value into other rows, or
  select files and choose *Apply Value to Selected Files*.
- Search needs at least two characters, matches parts of words, and covers the
  folders that have been visited. **Index Subfolders** covers everything below
  the current one.

Values are written into the files themselves. Where a format has no room for a
tag Nomen says so; tick *Sidecar file* when adding an XMP column to keep it in
`<file>.xmp` instead. `user:` columns are stored as extended attributes named
`user.nomen.*`.

## How it is put together

| | |
| --- | --- |
| `ui/*.slint` | The window |
| `src/ui.rs`, `src/ui/` | Connects the window to the engine; runs on the UI thread |
| `src/engine.rs` | Everything the app can do, without a UI |
| `src/index/` | Background indexing, folder watching, and writing edits to files |
| `src/db.rs` | The index: schema, queries, search |
| `src/metadata.rs` | Embedded tags, sidecars and extended attributes |

The database runs in Turso's MVCC mode. Indexers, the file writer and the UI
each write in their own `BEGIN CONCURRENT` transaction instead of queueing for a
lock, and retry if they touched the same row. Search uses Turso's built-in
full-text index with trigram tokens.

Two consequences to know about:

- Turso is pinned to an exact 0.9 pre-release, because the last stable release
  does not build with full-text search. Everything in the index except columns,
  views and settings can be rebuilt from the files.
- SQLite tools cannot open a database in MVCC mode. Use Turso's own shell.

To look at the running window without a display, build with
`SLINT_EMIT_DEBUG_INFO=1 cargo run --features slint/mcp` and set
`SLINT_BACKEND=headless SLINT_MCP_PORT=9315`.

## Licence

GPL-3.0-or-later; see [LICENSE](LICENSE). exiftool-rs is under the same licence,
and Slint is used under its GPL-3.0 option.
