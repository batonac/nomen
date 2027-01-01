# Nomen — Quickstart Validation Guide
**Version**: 2.0 | **Date**: 2027-01-01

This document defines the key validation scenarios for confirming Nomen behaves correctly. These scenarios are designed to be run by a human reviewer or an AI agent verifying the implementation against the spec.

---

## Prerequisites

- A copy of `nomen-test-fixtures/` at `~/nomen-test-fixtures/`, containing:
  - `photo.jpg` — a JPEG with EXIF data (camera make, GPS, date taken)
  - `audio.mp3` — an MP3 with ID3 tags (artist, album, track)
  - `document.pdf` — a PDF with XMP metadata (title, author)
  - `plain.txt` — a plain text file with no embedded metadata
  - `subfolder/` — a subfolder containing `nested.jpg`
- Nomen installed and running

---

## Scenario 1 — Basic Navigation (US-01)

**Steps**:
1. Launch Nomen. It opens showing the home folder or last visited folder.
2. Navigate to `~/nomen-test-fixtures/` by typing the path in the breadcrumb bar (press F6, type path, press Enter).

**Expected**:
- Grid shows 5 rows: `photo.jpg`, `audio.mp3`, `document.pdf`, `plain.txt`, `subfolder/`
- Breadcrumb shows the full path with each segment clickable
- `subfolder/` row shows a folder icon in column 0

3. Double-click `subfolder/` in the icon column.

**Expected**:
- Grid updates to show `nested.jpg`
- Breadcrumb updates to show `.../nomen-test-fixtures/subfolder`

4. Press Backspace.

**Expected**:
- Grid returns to `~/nomen-test-fixtures/`

---

## Scenario 2 — Metadata Display (US-02)

**Steps**:
1. Navigate to `~/nomen-test-fixtures/`.
2. Verify default columns are visible: Name, Size, Date Modified, Kind.
3. Click "Columns" and add: label "Camera Make", tag `EXIF:Make`, type "text".

**Expected**:
- "Camera Make" column appears to the right of existing columns
- `photo.jpg` row shows the camera make value (e.g. "Apple" or "Canon")
- `audio.mp3`, `document.pdf`, `plain.txt` rows show empty "Camera Make" cells
- `subfolder/` row shows an empty "Camera Make" cell

---

## Scenario 3 — Inline Editing (US-04)

**Steps**:
1. Add column: label "Title", tag `XMP:Title`, type "text".
2. Single-click the "Title" cell for `photo.jpg`.

**Expected**: Row is selected (highlighted). Cell is NOT in edit mode.

3. Double-click the same cell.

**Expected**: Cell enters edit mode. Cursor is inside the text input.

4. Type "Sunset at the Beach". Press Enter.

**Expected**:
- Cell exits edit mode showing "Sunset at the Beach"
- Within 2 seconds, no error notification appears (write-back succeeded)
- Run `exiftool -XMP:Title ~/nomen-test-fixtures/photo.jpg` in a terminal and verify it returns "Sunset at the Beach"

5. Double-click the "Title" cell for `photo.jpg` again. Press Escape.

**Expected**: Cell exits edit mode. Value remains "Sunset at the Beach" (edit cancelled).

---

## Scenario 4 — Bulk Edit (US-05)

**Steps**:
1. Add column: label "Rights", tag `XMP:Rights`, type "text".
2. Double-click the "Rights" cell for `photo.jpg`. Type "© 2026 Test User". Press Enter.
3. Single-click the "Rights" cell for `photo.jpg` to select it.
4. Drag the lower-right fill handle up to cover `document.pdf` and `audio.mp3`.

**Expected**:
- An "Editing 2 files" question appears
- After confirmation, `document.pdf` shows "© 2026 Test User" as well
- MP3 files cannot hold XMP: an error names `audio.mp3`, and its cell is empty again
- Verify in terminal: `exiftool -XMP:Rights ~/nomen-test-fixtures/`

5. Press Cmd+Z / Ctrl+Z.

**Expected**:
- `document.pdf` reverts to its previous value (empty or original)
- Terminal verification confirms revert

---

## Scenario 5 — User-Defined Column with xattr (US-08)

**Steps**:
1. Add column: label "Project", tag `user:project`, type "text".
2. Double-click the "Project" cell for `photo.jpg`. Type "Nomen Demo". Press Enter.

**Expected**:
- Cell shows "Nomen Demo"
- In terminal: `getfattr -n user.nomen.project ~/nomen-test-fixtures/photo.jpg` shows "Nomen Demo"

3. Quit and relaunch Nomen. Navigate back to the fixture folder.

**Expected**: `photo.jpg` "Project" cell still shows "Nomen Demo" (persisted from xattr via index rebuild).

---

## Scenario 6 — Named Views (US-06)

**Steps**:
1. Configure columns: Camera Make, Title, Rights, Project.
2. Choose Views → Save Columns as View. Name it "Photography".
3. Go to another folder and choose Views → Photography.

**Expected**: The folder shows Camera Make, Title, Rights and Project, in that order, after the built-in columns.

---

## Scenario 7 — File Operations (US-09)

**Steps**:
1. Single-click `plain.txt` to select it.
2. Press F2 on the name (or right-click → Rename).

**Expected**: The name enters edit mode.

3. Type "notes.txt". Press Enter.

**Expected**: File is renamed; grid row updates to show "notes.txt"; filesystem confirms rename.

4. Right-click `notes.txt` → Move to Trash.

**Expected**: The question "Move “notes.txt” to the trash?" appears. Confirm.

**Expected**: The row disappears and the file is in the trash.

---

## Scenario 8 — Performance (Non-functional)

**Steps**:
1. Create a folder with 10,000 JPEG files (use a script: `for i in $(seq 10000); do cp photo.jpg ~/nomen-perf-test/photo_$i.jpg; done`).
2. Navigate to `~/nomen-perf-test/`.

**Expected**: Grid begins rendering rows within 500ms. Scrolling is smooth at 60fps.

3. Edit one cell in the first row.

**Expected**: Cell commits to the index in under 16ms (one frame). No visible lag.

---

## Scenario 9 — Interrupted Writes

**Steps**:
1. Fill a value into many large files and kill Nomen (`kill -9`) before it has finished.

**Expected**:
- Every file is either unchanged or complete; none is damaged
- After a restart the remaining edits are written

---

## Scenario 10 — Search

**Steps**:
1. Press Ctrl+F and type `sunset`.

**Expected**: `photo.jpg` is found by its title, along with any other visited file that has the word in its name or metadata.

2. Press Escape.

**Expected**: The folder is shown again.
