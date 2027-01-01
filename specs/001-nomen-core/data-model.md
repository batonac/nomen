# Nomen — Data Model
**Version**: 2.0 | **Date**: 2027-01-01

The index is a Turso database at `~/.nomen/index.db` with `PRAGMA journal_mode = 'mvcc'`. The schema is defined in `SCHEMA` in `src/db.rs`, and its version is kept in `PRAGMA user_version`. This document explains it.

| Table | Contents | Rebuilt from files |
| --- | --- | --- |
| `files` | One row per known file or folder. `parent` finds the contents of a folder; `signature` (inode, ctime and size, and the ctime of its sidecar) tells whether a file has to be read again. | yes |
| `metadata` | One row per tag: `file_id`, `namespace`, `key`, `value`. Values are text; the column's data type decides how they are checked, sorted and shown. | yes |
| `search` | The text that `search_fts`, the full-text index, covers: `name` and, in `body`, all metadata values | yes |
| `columns` | Metadata columns the user has added, unique by namespace and key | no |
| `folder_columns` | The columns of each folder, in order | no |
| `views` | Named sets of columns | no |
| `settings` | Last folder, widths of the built-in columns | no |
| `write_queue` | Edits, grouped into batches for undo. `pending` ones still have to be written to the file. | no |

Deleting a row of `files` removes its tags, search text and edits.

**Namespaces** are ExifTool's family 0 groups, such as `EXIF`, `IPTC`, `XMP`, `ID3`, `PDF` and `QuickTime`, plus `user` for extended attributes named `user.nomen.<key>`.

**Write destinations**: `embedded_xmp` in the file (any tag, despite the name), `xmp_sidecar` in `<file>.xmp` (XMP only), or `xattr`. A value in a sidecar takes precedence over one in the file.

**Upgrading**: a database made by the earlier Tauri version is renamed to `index.v3.db`. Its columns, folder columns, views and unfinished edits are imported, and the rest is indexed again.
