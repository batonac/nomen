# Nomen — Constitutional Foundation

> "Networked Environment for Metadata Organisation and Enrichment" A semantic file manager with spreadsheet-style metadata editing.

* * *

## Article I — Purpose and Vision

Nomen exists to fill the gap left by the abandonment of the semantic desktop. It is a desktop file manager that treats metadata as a first-class citizen — not an afterthought panel, but the primary interface through which files are understood, organised, and discovered.

The guiding analogy is: **file manager navigation feel + spreadsheet editing feel, unified without compromise.**

Nomen must feel as fast as Finder, as navigable as Dolphin, and as editable as a well-designed spreadsheet — simultaneously, in the same view.

* * *

## Article II — Inviolable Principles

### II.1 — Standards Fidelity

Nomen reads and writes industry-standard embedded metadata: EXIF, IPTC, XMP, ID3, and OS extended attributes (xattr/EA). It never invents a proprietary metadata layer as the primary store. User-defined metadata is written into the file itself, with xattr as the last resort where a format has no room for it. Nomen never creates sidecar files. Metadata travels with files because it lives in files.

### II.2 — Speed is a Feature

No operation that the user perceives as "navigation" — folder traversal, row rendering, column sorting, cell selection — may block on disk I/O. All metadata is served from a local Turso index. The index is populated and kept fresh by background tasks. The UI never waits for the metadata engine directly.

### II.3 — Simplicity of Interaction

The spreadsheet has exactly two states: **row selection** (file manager mode) and **cell editing** (spreadsheet mode). Single-click enters row selection. Double-click or F2 enters cell editing on the focused cell. The leftmost column (icon/thumbnail) is navigation-only: double-click traverses folders or opens files. This model is never compromised by feature additions. The other views select and open files as any file manager does; in all of them the metadata of the selection is edited in the sidebar, without a mode to enter or leave.

### II.4 — Write Safety

Nomen never edits a file in place. The new version is completed and checked next to the original, and only then replaces it, keeping its permissions, modification time and extended attributes. Deleted files go to the trash. A rename, move or copy never overwrites another file. Bulk edits display a clear "editing N files" affordance before committing. Undo is supported for at least the last bulk operation.

### II.5 — No Lock-In

The local Turso index is a cache: apart from column definitions, views and settings it can be rebuilt from the files. It runs in MVCC mode, which Turso's tools can read but SQLite's cannot. Metadata written to files is in open standards (XMP, ID3, EXIF). Nomen can be uninstalled and all metadata survives in the files themselves.

### II.6 — Offline First

Nomen is a desktop application. It functions fully without internet connectivity.

### II.7 — Progressive Enhancement

Optional capabilities (Ollama AI tagging, vector similarity search) enhance Nomen when available. Their absence does not degrade core functionality. The app detects and silently disables unavailable optional services.

* * *

## Article III — Technical Constitution

### III.1 — Stack

-   **Language**: Rust throughout, in a single process
-   **UI**: Slint, natively rendered; no web view
-   **Index database**: Turso embedded, in MVCC mode with concurrent write transactions and native full-text search
-   **Metadata engine**: exiftool-rs, a pure-Rust port of ExifTool, in-process
-   **Optional AI**: Ollama (local LLM, detected at runtime)

### III.2 — Process Architecture

The application is one process with two kinds of thread:

-   **UI thread**: Slint's event loop and the controller. It never touches the disk or the database.
-   **Tokio worker threads**: the engine — filesystem access, metadata, index, file operations

The controller calls the engine's async methods and receives its events over a channel. The engine does not know about the UI and is tested without it.

### III.3 — Metadata Pipeline

```
File on disk
  → Metadata engine (extract all tags)
  → Turso index (EAV table + full-text index)
  → Grid UI (virtual rows from index)
  → User edits cell
  → Turso index update (immediate, optimistic)
  → Write-back (async, queued, batched)
  → File on disk (updated)
```

Write-back failures surface as non-blocking notifications, never silent data loss.

### III.4 — Separation of Concerns in Documentation

-   **spec.md**: Product perspective — WHAT and WHY. Technology-agnostic. Audience: product thinking.
-   **plan.md**: Engineering perspective — HOW. All technical decisions live here.
-   **data-model.md**: Schema definitions, EAV structure, index design.
-   **research.md**: Library evaluations, format coverage notes, tradeoff decisions.
-   **tasks.md**: Ordered, dependency-aware implementation tasks.
-   **quickstart.md**: Key validation scenarios for human and agent review.

### III.5 — Code Generation Rules

-   Every feature traces to a user story with acceptance criteria in GIVEN/WHEN/THEN form
-   No framework or library is added without documentation in research.md
-   The engine's public methods are the contract between UI and backend
-   Tests accompany every module; no implementation without test scaffolding
-   Complexity is tracked: if a task exceeds 4 hours estimated, it must be split

* * *

## Article IV — Scope Boundaries

### In Scope (v1.0)

-   Folder navigation (breadcrumb, keyboard shortcuts)
-   File grid with frozen icon column, sortable/resizable metadata columns
-   Icon, list, column and gallery views
-   Sidebar with a preview and editable metadata
-   EXIF, IPTC, XMP, ID3, xattr read and write
-   Inline cell editing with F2/double-click
-   Bulk edit via fill handle
-   Column management (add, remove, reorder, per-folder or global)
-   Local Turso index with background indexing
-   Full-text search over file names and metadata
-   Basic file operations (rename, delete, move, copy) via context menu
-   Named view presets (column sets)

### Out of Scope (v1.0)

-   Cloud sync
-   Network/remote filesystem support
-   AI tagging (v2)
-   Vector similarity search (v2)
-   Plugin system
-   Mobile or web versions

* * *

## Article V — Amendment Process

Amendments to this constitution require:

1.  Explicit documentation of rationale
2.  Assessment of impact on Articles II and III
3.  Version increment and dated entry below

### Amendment Log

| Version | Date | Change | Rationale |
| --- | --- | --- | --- |
| 1.0 | 2026-03-31 | Initial constitution | Greenfield project inception |
| 1.1 | 2027-01-01 | Native Rust stack: Slint, exiftool-rs and Turso MVCC/FTS replace the web view, TypeScript and the ExifTool daemon (II.2, II.4, II.5, III.1–III.3, III.5, IV) | One language and one process, no Perl or WebKit to ship, and no write lock between indexing and editing. Principle II.2 is unchanged and II.4 is stricter. II.5 is weaker in one way: SQLite tools cannot open an index in MVCC mode. |
| 1.2 | 2027-01-01 | Icon, list, column and gallery views, and a sidebar with a preview and editable metadata (II.3, IV) | Nomen is to be a file manager for every day, not only for cataloguing. II.2 holds: previews are made in the background. The spreadsheet's own model in II.3 is unchanged, and Article III is not affected. |
