# Nomen

A native desktop file manager that shows and edits file metadata, in a sidebar
next to the usual views or like a spreadsheet. Written entirely in Rust: [Slint](https://slint.dev) draws the
window, [Turso](https://turso.tech) holds the index, and
[exiftool-rs](https://crates.io/crates/exiftool-rs) reads and writes EXIF, IPTC,
XMP, ID3 and PDF tags in-process. There is no web view, JavaScript or Perl.

## Installing

With Nix, including a menu entry on Linux:

```sh
nix profile install github:batonac/nomen
```

Nix asks whether to use the binary cache at `nomen.cachix.org`; accept it to
download Nomen instead of compiling it. CI fills the cache for x86-64 Linux.

## Developing

```sh
nix develop            # or direnv; otherwise Rust 1.95+, pkg-config and fontconfig
cargo run --release [folder]
cargo test
```

Without an argument Nomen opens the last folder. Its index lives in `~/.nomen`;
set `NOMEN_DATA_DIR` to use another place, for example while developing.

### Commits and releases

Commit messages and titles of pull requests follow
[Conventional Commits](https://www.conventionalcommits.org), with Angular's
types: `build`, `chore`, `ci`, `docs`, `feat`, `fix`, `perf`, `refactor`,
`revert`, `style` and `test`. CI checks them with commitlint. To have Git check
them as you commit, run this once, and commit from the development shell:

```sh
git config core.hooksPath .githooks
```

release-please keeps a pull request open with the next version and its
changelog. Merging it tags the version and publishes a release on GitHub. Until
1.0, `feat` and breaking changes raise the minor version, and `fix` the patch
version.

## Using it

There are five views: **Icons**, **List** with folders that expand in place,
**Columns**, **Gallery** and **Spreadsheet**. In all of them the sidebar on the
right shows a preview of the selected file and its metadata, which can be edited right there.

| Key | |
| --- | --- |
| Ctrl+1 to Ctrl+5 | Icons, List, Columns, Gallery, Spreadsheet |
| Arrows, Home, End, Page Up/Down | Move; with Shift, select a range |
| Left, Right | Collapse or expand a folder in the list; leave or enter it in columns |
| A letter or more | Go to the file with that name |
| Enter, or double-click | Open (in the spreadsheet, double-click on the icon) |
| Ctrl+O | Choose the program to open the selected files with |
| Space | Quick Look: a preview as large as the window |
| F2 | Rename, or edit the cell in the spreadsheet |
| F9 | Show or hide the places on the left |
| Ctrl+D | Pin the selected folder, or else the open one |
| F11, Ctrl+I | Show or hide the sidebar with metadata; go to its first field |
| Backspace, Alt+Left | Parent folder |
| F6, Ctrl+L | Type a path |
| Ctrl+F | Search names and metadata |
| Ctrl+C, Ctrl+X, Ctrl+V | Copy, cut and paste files, also from and to other programs |
| Ctrl+A, Ctrl+Z, Delete, F5 | Select all, undo the last edit, copy or move, move to trash, reload |

### Places

The sidebar on the left has your standard folders, the folders you pinned, and
drives. It follows the system and changes along with it:

| System | Folders | Changing the pins |
| --- | --- | --- |
| Linux | XDG user folders, and the bookmarks that Nautilus, Nemo, Thunar and GTK's dialogs share | From Nomen too |
| KDE Plasma | XDG user folders, and the places of Dolphin | From Nomen too |
| Windows | The folders pinned to Quick access in Explorer | In Explorer |
| macOS | The favourites in Finder's sidebar | In Finder |

Where Nomen can change them, press Ctrl+D or right-click a folder to pin it, drag
pins to arrange them, and right-click to remove them, which other programs see as
well. Anything else can be hidden. Network drives, and those that are mounted on use,
are left alone until you open them, also where they appear among other folders.
**Index Subfolders** skips them unless it starts on one.

### Copying and moving files

Besides the clipboard, drag files onto a folder in any view, onto a pinned folder
or drive, or onto a folder in the path. In a spreadsheet, drag them by their name.

- Inside the window files are moved, and copied if it is another drive. With Ctrl
  they are always copied, with Shift always moved.
- What comes from another program is copied, unless that asks for a move.
- If a name is taken, Nomen asks: **Keep Both** gives the new one another name,
  **Replace** moves the old one to the trash. Nothing is ever overwritten.
- Large copies can be stopped, which leaves nothing half done behind.
- Ctrl+Z moves files back, and copies to the trash.

Dragging files out to other programs works on Wayland only; there, whether Ctrl
and Shift count once the drag has begun is up to the compositor.

### Opening files

Enter and double-click open a file with the system's default program. Right-click
and choose **Open With** for the others that can open it; with several files
selected, the ones that can open all of them. **Other…** or Ctrl+O shows every
program, and can change the default, which then counts everywhere:

| System | Programs and defaults |
| --- | --- |
| Linux | The desktop entries and `mimeapps.list` that all desktops share |
| Windows | The associations that Explorer uses, and the system's own dialog |
| macOS | Launch Services, as in Finder |

### In the sidebar with metadata

- There is nothing to open or confirm. Enter, Tab or a click elsewhere saves a
  field, Esc puts it back, and Ctrl+Z among the files undoes the edit.
- Page Down and Page Up save and go to the next or previous file while staying
  in the same field, for going through a folder quickly.
- With several files selected, an edit applies to all of them. Tags are added to
  and removed from what each file has already.
- The fields depend on the kind of file, and Nomen picks the tag that other
  programs read: an artist goes into ID3 in an MP3 and into XMP in a photo.
  OpenDocument and Microsoft Office files get the title, author, description and
  tags that LibreOffice and Office show as the document's properties. PDF and
  PostScript get them both as XMP and in their own older form.
- Markdown files get them as front matter, the properties at the top that Obsidian,
  Jekyll, Hugo and others use, in YAML or TOML. Your comments, order and
  formatting stay. A file that has none gets some with the first edit, and loses
  them with the last. Any other property is a tag like `Frontmatter:status`.
- EPUB books get them where e-readers look, and ratings where calibre does.
  Separate several authors with semicolons. SVG drawings get the title and
  description that browsers show, and the rest as Inkscape's document properties.
- In MP4, MOV, Matroska, WebM and WAV only the tags are rewritten, and the video or
  sound is never loaded, however long it is. Tags about a single track, chapter or
  season of a Matroska file are left alone. Live recordings in Matroska or WebM
  that don't know their own length can't hold any.
- Ratings of music are the ones that Windows and many players show. Its tags are
  in a field named `KEYWORDS`.
- Nomen never puts files next to yours. What a format has no room for, such as
  the title of a text file or the rating of an office document, becomes an
  extended attribute, and the sidebar says so: it stays behind when the file is
  sent by mail or copied to a drive that doesn't support them.
- Documents that are signed, protected with a password or open in another
  program are left alone.
- **Add a field** keeps a tag of your choice in the sidebar for good. So does
  clicking a blue name under **All metadata**.

### In the spreadsheet

- **Columns** adds a preset or any tag, such as `XMP:Title`, `EXIF:Model` or
  `user:project`. Each folder remembers its columns. Right-click a column's
  heading to move or remove it, and use **Views** to save a set under a name.
- Drag the square in the corner of a cell to fill its value into other rows, or
  select files and choose *Apply Value to Selected Files*.
- Search needs at least two characters, matches parts of words, and covers the
  folders that have been visited. **Index Subfolders** covers everything below
  the current one.

Values are written into the files themselves. Where a format has no room for the
tag of a column Nomen says so. `user:` columns work for every file and are stored
as extended attributes named `user.nomen.*`. Saving changes the modification date
of office documents, PDF and PostScript, but not that of photos, music and
videos.

### Colours

Nomen follows the light or dark setting and the accent colour of the system, and
changes with them while it is open:

| System | Source |
| --- | --- |
| Windows, macOS | The system settings |
| GNOME and other Linux desktops | The XDG desktop portal |
| KDE Plasma | The whole colour scheme, from `kdeglobals`, or else the portal |
| Noctalia 5 | The whole palette, from the files it writes for other applications |

For Noctalia, turn on its GTK 3, GTK 4 or KDE colour scheme template (Settings →
Templates). Without one Nomen only learns whether Noctalia is light or dark.

### Thumbnails

Nomen draws images, SVG, PDF and text itself, and shows the pictures that other
files contain: album covers, camera previews, book covers, comics, and the
thumbnails stored in office documents. The system adds what it knows:

| System | Source |
| --- | --- |
| Linux | The thumbnailers that programs install for file managers, found in `thumbnailers` in the XDG data folders |
| Windows | The shell, with the same thumbnails as Explorer |
| macOS | Quick Look, with the extensions of installed programs |

For videos on Linux, install `ffmpegthumbnailer` or `totem`. Thumbnailers run
without network access and can read no other files of yours if
[Bubblewrap](https://github.com/containers/bubblewrap) is installed and allowed
to create namespaces; otherwise they run unconfined.

Thumbnails are shared with other programs through the desktop's own cache in
`~/.cache/thumbnails`.

### Window

The toolbar is the title bar as well. Drag its free space or the path to move
the window, double-click the free space to maximize it, and drag the edges to
resize it. The buttons follow the system:

| System | Buttons |
| --- | --- |
| GNOME and other Linux desktops | As in `button-layout`, which the XDG desktop portal passes on. Tiling desktops often have just a close button. |
| KDE Plasma | As in the settings for window decorations |
| Windows | Minimize, maximize and close on the right |
| macOS | The system's own, on top of the toolbar |

## How it is put together

| | |
| --- | --- |
| `ui/*.slint` | The window |
| `src/ui.rs`, `src/ui/` | Connects the window to the engine; runs on the UI thread |
| `src/ui/frame.rs`, `ui/titlebar.slint` | The frame of the window |
| `src/exchange.rs`, `src/exchange/` | Files on the clipboard and dragged between programs |
| `src/engine.rs` | Everything the app can do, without a UI |
| `src/index/` | Background indexing, folder watching, and writing edits to files |
| `src/db.rs` | The index: schema, queries, search |
| `src/fields.rs` | Which fields the sidebar offers, and the tag for each |
| `src/preview.rs` | Thumbnails and larger previews |
| `src/thumbnailer.rs` | Thumbnails made by the system |
| `src/metadata.rs` | Embedded tags and extended attributes; office documents, PDF and PostScript |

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
