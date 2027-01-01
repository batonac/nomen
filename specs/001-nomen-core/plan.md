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
                 ├── src/metadata.rs tags, sidecars, xattr
                 └── src/db.rs      Turso
```

**Metadata** (`src/metadata.rs`). Keeps a pool of engines so that files are read in parallel without parsing the tag tables again. Writes go to a temporary file beside the original, which is read back to check that every tag arrived before it is renamed into place.

**Index** (`src/db.rs`, `src/index/`). Opening a folder lists it from disk at once, shows what the index already knows, and then extracts the files that have changed since. A watcher does the same for changes made by other programs. Each task writes in its own `BEGIN CONCURRENT` transaction and retries on conflict.

**Write-back** (`src/index/writer.rs`). An edit changes the index and joins `write_queue` in one transaction. The writer combines the queued edits of a file into one rewrite. Afterwards the file is read again, so that a failed edit disappears from the index and the user is told. Edits left in the queue by a crash are completed at the next start.

**Search** (`src/db.rs`). A trigram full-text index covers names (weight 4) and all metadata values (weight 1). Every term has to occur somewhere in the file's name or metadata.

**UI** (`src/ui.rs`, `ui/`). The grid is a `ListView` over a model that formats rows only when they become visible. Results that arrive after the user has moved on are dropped, and refreshes wait while a cell is being edited.

* * *

## Known Gaps

-   Ratings, dates and tags are edited as text, which is checked; there are no star, calendar or tag-chip editors
-   Columns are reordered from the heading's menu, not by dragging; they cannot be hidden or frozen
-   No thumbnails
-   Column sets apply to one folder and cannot be extended to its subfolders
-   *Show in File Manager* opens the folder but does not select the file
-   Undo covers edits made since the program started
-   No packages or desktop entry
