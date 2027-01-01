# Nomen — Technical Implementation Plan

**Plan ID**: 001-nomen-core  
**Status**: Implemented, except for the gaps listed below  
**Version**: 2.0  
**Date**: 2027-01-01  
**References**: spec.md, constitution.md, research.md (R8–R11)

Version 1.0 of this plan described a Tauri application with a React front end. It is in the git history.

* * *

## Technical Context

| Concern | Decision |
| --- | --- |
| Language | Rust (edition 2024), one crate |
| UI | Slint, FemtoVG renderer with software fallback |
| Index DB | Turso embedded, MVCC journal, `fts` index method |
| Metadata engine | exiftool-rs, in-process |
| xattr | `xattr` crate |
| File watching | `notify` crate |
| Async runtime | Tokio for the engine; Slint's event loop for the UI |
| Build | `cargo build`, dependencies from the Nix flake |
| Testing | `cargo test`, including an end-to-end test of the window without a display |
| Platform target | Linux (primary, NixOS), macOS |

* * *

## Modules

```
ui/*.slint ── src/ui.rs (controller, UI thread)
                 │ async calls        ▲ events
                 ▼                    │
              src/engine.rs ──────────┘
                 ├── src/index/     scan, watch, write-back
                 ├── src/fileops.rs rename, move, copy, trash
                 ├── src/metadata.rs tags, documents, xattr
                 └── src/db.rs      Turso
```

**Metadata** (`src/metadata.rs`). Keeps a pool of engines so that files are read in parallel without parsing the tag tables again. Writes go to a temporary file beside the original, which is read back to check that every tag arrived before it is renamed into place.

**Index** (`src/db.rs`, `src/index/`). Opening a folder lists it from disk at once, shows what the index already knows, and then extracts the files that have changed since. A watcher does the same for changes made by other programs. Each task writes in its own `BEGIN CONCURRENT` transaction and retries on conflict.

**Fields and previews** (`src/fields.rs`, `src/preview.rs`). `fields.rs` decides which fields the sidebar offers for a kind of file and which tag holds each of them, falling back to an extended attribute. There are no sidecar files. `preview.rs` draws images, SVG, PDF and text or takes the picture contained in a file, and shares thumbnails through the freedesktop cache. `src/thumbnailer.rs` asks the system for the rest: installed thumbnailers on Linux, sandboxed with Bubblewrap where possible; the shell on Windows; Quick Look on macOS. The latter two are asked first, as they know everything Nomen does. A file that a Linux thumbnailer fails on is remembered in the cache until it changes.

**Write-back** (`src/index/writer.rs`). An edit changes the index and joins `write_queue` in one transaction. The writer combines the queued edits of a file into one rewrite. Afterwards the file is read again, so that a failed edit disappears from the index and the user is told. Edits left in the queue by a crash are completed at the next start. Writing a file and moving files exclude each other, so that no edit ends up in a file's old place.

**Search** (`src/db.rs`). A trigram full-text index covers names (weight 4) and all metadata values (weight 1). Every term has to occur somewhere in the file's name or metadata.

**Window frame** (`src/ui/frame.rs`, `ui/titlebar.slint`). The window has no frame of the system; the toolbar takes its place, and has the buttons in the order that the desktop gives. On macOS the system's frame stays, but is transparent and lies on top of the toolbar. This needs Slint's access to winit, which may change with any minor release.

**UI** (`src/ui.rs`, `src/ui/`, `ui/`). All views share one model of the folder, which formats rows and asks for thumbnails only when they become visible. What is typed into the sidebar is kept by the controller together with the files it is meant for, and saved before the selection changes. Results that arrive after the user has moved on are dropped, and refreshes wait while a cell is being edited.

**Places** (`src/places.rs`, `src/places/`, `src/ui/places.rs`, `ui/places.slint`). Pins belong to the desktop and are not copied. `places/` reads them for each system and, on Linux, edits the desktop's file while keeping everything in it that Nomen does not understand. Loading happens in the background and never touches a path on a remote or automounted file system.

**Colours** (`ui/theme.slint`, `src/ui/theme.rs`). Every colour derives from five of the system's: background, surface, text, accent and error. Slint supplies them on Windows, macOS and through the desktop portal. `theme.rs` reads and watches the files of KDE and Noctalia, which have whole colour schemes, and keeps the accent colour visible against the background.

* * *

## Known Gaps

-   Stars, tag chips and check boxes are in the sidebar only; the spreadsheet edits them as text, which is checked. Dates have no calendar
-   Columns are reordered from the heading's menu, not by dragging; they cannot be hidden or frozen
-   On Linux, thumbnails of videos need an installed thumbnailer, such as ffmpegthumbnailer
-   KDE's own thumbnail plugins are not used, as they only work inside KDE programs
-   No drag and drop, selection rectangle, copy and paste of files, or sidebar with places and devices
-   Column sets apply to one folder and cannot be extended to its subfolders
-   *Show in File Manager* opens the folder but does not select the file
-   Undo covers edits made since the program started
-   Packaged for Nix only
