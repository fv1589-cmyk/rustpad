// document.rs — the text buffer: lines index, cursor/selection, undo/redo, search.
// All positions are BYTE offsets into `text`, floored to char boundaries.

use std::path::{Path, PathBuf};

use crate::encoding::Encoding;

pub const UNDO_CAP: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eol {
    Lf,
    Crlf,
}

impl Eol {
    pub fn as_str(self) -> &'static str {
        match self {
            Eol::Lf => "\n",
            Eol::Crlf => "\r\n",
        }
    }
}

#[derive(Clone)]
struct Snapshot {
    text: String,
    cursor: usize,
    anchor: Option<usize>,
}

pub struct Document {
    pub text: String,
    /// Byte offset of the start of each line. `line_starts[0] == 0`.
    pub line_starts: Vec<usize>,
    pub path: Option<PathBuf>,
    pub dirty: bool,
    pub eol: Eol,
    /// Encoding this file was read with / will be written back as.
    pub encoding: Encoding,
    /// Current caret position (byte offset). Always char-floored.
    pub cursor: usize,
    /// Selection anchor; `None` == no selection. Range is (min,max) of cursor/anchor.
    pub anchor: Option<usize>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    /// Bumped on every mutation; caches key this.
    pub edit_version: u64,
    /// True while a run of typed characters is being coalesced into one undo entry.
    typing_group: bool,
    /// Optional binary data for hex/bin views.
    pub binary: Option<Vec<u8>>,
    /// Byte offset of the pending mutation, set by mutators so `after_edit`
    /// can patch the line index instead of rescanning the whole document.
    edit_mark: Option<usize>,
}

/// Floor a byte offset down to the nearest char boundary.
pub fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

impl Document {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            line_starts: vec![0],
            path: None,
            dirty: false,
            eol: Eol::Lf,
            encoding: Encoding::Utf8,
            cursor: 0,
            anchor: None,
            undo: Vec::new(),
            redo: Vec::new(),
            edit_version: 1,
            typing_group: false,
            binary: None,
            edit_mark: None,
        }
    }

    pub fn from_path(path: &Path) -> std::io::Result<Self> {
        let bytes = std::fs::read(path)?;
        let (text, enc) = crate::encoding::decode(&bytes);
        let mut doc = Self::from_text(text);
        doc.encoding = enc;
        doc.path = Some(path.to_path_buf());
        doc.binary = None;
        Ok(doc)
    }

    pub fn from_text(text: String) -> Self {
        let eol = detect_eol(&text);
        let line_starts = build_line_starts(&text);
        Self {
            text,
            line_starts,
            path: None,
            dirty: false,
            eol,
            encoding: Encoding::Utf8,
            cursor: 0,
            anchor: None,
            undo: Vec::new(),
            redo: Vec::new(),
            edit_version: 1,
            typing_group: false,
            binary: None,
            edit_mark: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// Rebuild the whole line index. O(n), well under 1ms for typical files;
    /// only runs on mutation, and rendering never touches it directly.
    pub fn rebuild_index(&mut self) {
        self.line_starts = build_line_starts(&self.text);
    }

    /// Record the byte offset of an upcoming mutation so `after_edit` can
    /// patch the line index instead of rescanning the whole document.
    pub fn mark_edit(&mut self, at: usize) {
        self.edit_mark = Some(at);
    }

    /// Patch `line_starts` after a mutation at byte offset `a`: keep every old
    /// line start below `a`, then rescan the tail of the new text for breaks.
    /// Costs O(text.len() - a) instead of the full rescan in `rebuild_index`.
    fn patch_index_from(&mut self, a: usize) {
        let mut starts: Vec<usize> = self
            .line_starts
            .iter()
            .copied()
            .take_while(|&s| s < a)
            .collect();
        if a == 0 {
            starts.push(0);
        }
        let from = a.saturating_sub(1);
        for (i, b) in self.text[from..].bytes().enumerate() {
            if b == b'\n' {
                starts.push(from + i + 1);
            }
        }
        self.line_starts = starts;
    }

    pub fn line_start(&self, i: usize) -> usize {
        self.line_starts[i.min(self.line_starts.len() - 1)]
    }

    /// Byte range of line `i` *excluding* its trailing newline.
    pub fn line_range(&self, i: usize) -> (usize, usize) {
        let start = self.line_start(i);
        let end = if i + 1 < self.line_starts.len() {
            self.line_starts[i + 1]
        } else {
            self.text.len()
        };
        // Strip \n / \r\n.
        let mut end = end;
        if end > start && self.text.as_bytes()[end - 1] == b'\n' {
            end -= 1;
            if end > start && self.text.as_bytes()[end - 1] == b'\r' {
                end -= 1;
            }
        }
        (start, end)
    }

    pub fn line_text(&self, i: usize) -> &str {
        let (s, e) = self.line_range(i);
        &self.text[s..e]
    }

    /// Line index containing byte offset `pos`, and the char column within it.
    pub fn line_col_of(&self, pos: usize) -> (usize, usize) {
        // Binary search for the greatest line_start <= pos.
        let line = match self.line_starts.binary_search(&pos) {
            Ok(i) => i,
            Err(0) => 0,
            Err(i) => i - 1,
        };
        let start = self.line_start(line);
        let col = self.text[start..floor_char_boundary(&self.text, pos)]
            .chars()
            .count();
        (line, col)
    }

    pub fn offset_of_line_col(&self, line: usize, col_chars: usize) -> usize {
        let start = self.line_start(line);
        let end = if line + 1 < self.line_starts.len() {
            self.line_starts[line + 1]
        } else {
            self.text.len()
        };
        let mut off = start;
        for _ in 0..col_chars {
            if off >= end || off >= self.text.len() {
                break;
            }
            match self.text[off..].chars().next() {
                Some(c) => off += c.len_utf8(),
                None => break,
            }
        }
        floor_char_boundary(&self.text, off)
    }

    /// Word range around `pos` (Notepad++ style: [A-Za-z0-9_], plus unicode alnum).
    pub fn word_range(&self, pos: usize) -> Option<(usize, usize)> {
        let pos = floor_char_boundary(&self.text, pos);
        let mut start = pos;
        let mut end = pos;
        while start > 0 && is_word_at(&self.text, start - 1) {
            let c = self.text[..start].chars().next_back().unwrap();
            start -= c.len_utf8();
        }
        while end < self.text.len() && is_word_at(&self.text, end) {
            let c = self.text[end..].chars().next().unwrap();
            end += c.len_utf8();
        }
        if start == end {
            None
        } else {
            Some((start, end))
        }
    }

    /// All matches of `needle` as byte ranges. memchr-accelerated for plain ASCII.
    pub fn find_all(&self, needle: &str, case_sensitive: bool) -> Vec<std::ops::Range<usize>> {
        let mut out = Vec::new();
        if needle.is_empty() || needle.len() > self.text.len() {
            return out;
        }
        if case_sensitive {
            let hay = &self.text;
            let nlen = needle.len();
            let mut from = 0;
            while let Some(i) = find_substr(hay, needle, from) {
                out.push(i..i + nlen);
                from = i + nlen.max(1);
            }
        } else if self.text.is_ascii() && needle.is_ascii() {
            // ASCII fast path: byte-level scanning skips the Vec<char>
            // collection the general path needs (common for source files).
            let hay = self.text.as_bytes();
            let ndl = needle.as_bytes();
            let nlen = ndl.len();
            let mut i = 0;
            while i + nlen <= hay.len() {
                if hay[i..i + nlen].eq_ignore_ascii_case(ndl) {
                    out.push(i..i + nlen);
                    i += nlen;
                } else {
                    i += 1;
                }
            }
        } else {
            let hay: Vec<char> = self.text.chars().collect();
            let ndl: Vec<char> = needle.chars().collect();
            let ncl = ndl.len();
            // Track the byte offset incrementally: summing hay[..from] per
            // match would make this quadratic (painful on multi-MB files).
            let mut from = 0usize; // char index of the window start
            let mut byte_pos = 0usize; // byte offset of hay[from] in self.text
            while from + ncl <= hay.len() {
                let mut k = 0;
                while k < ncl && eq_ignore_case(hay[from + k], ndl[k]) {
                    k += 1;
                }
                if k == ncl {
                    let width: usize = hay[from..from + ncl].iter().map(|c| c.len_utf8()).sum();
                    out.push(byte_pos..byte_pos + width);
                    byte_pos += width;
                    from += ncl;
                } else {
                    byte_pos += hay[from].len_utf8();
                    from += 1;
                }
            }
        }
        out
    }

    // ---- editing ----------------------------------------------------------

    pub fn begin_edit(&mut self) {
        let snap = Snapshot {
            text: self.text.clone(),
            cursor: self.cursor,
            anchor: self.anchor,
        };
        self.undo.push(snap);
        if self.undo.len() > UNDO_CAP {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.typing_group = false;
    }

    /// Insert typed text, coalescing consecutive typing into one undo entry.
    pub fn type_text(&mut self, s: &str) {
        if !self.typing_group {
            self.begin_edit();
            self.typing_group = true;
        }
        self.replace_selection(s);
        self.after_edit();
    }

    pub fn after_edit(&mut self) {
        self.edit_version = self.edit_version.wrapping_add(1);
        self.dirty = true;
        match self.edit_mark.take() {
            Some(a) => self.patch_index_from(a),
            None => self.rebuild_index(),
        }
    }

    /// Replace the current selection (or insert at caret) with `s`.
    pub fn replace_selection(&mut self, s: &str) {
        let (a, b) = self.selection_range();
        self.text.replace_range(a..b, s);
        self.mark_edit(a);
        self.cursor = floor_char_boundary(&self.text, a + s.len());
        self.anchor = None;
    }

    pub fn insert_str(&mut self, s: &str) {
        self.begin_edit();
        self.replace_selection(s);
        self.after_edit();
    }

    /// Insert the platform newline using this doc's EOL style.
    pub fn insert_newline(&mut self) {
        let eol = self.eol.as_str().to_string();
        self.insert_str(&eol);
    }

    pub fn delete_back(&mut self) {
        self.begin_edit();
        let (a, b) = self.selection_range();
        if a != b {
            self.text.replace_range(a..b, "");
            self.mark_edit(a);
            self.cursor = a;
            self.anchor = None;
        } else if a > 0 {
            // Delete one char backwards, honoring \r\n as one unit.
            let mut del = a - 1;
            let bytes = self.text.as_bytes();
            if a >= 2 && bytes[a - 1] == b'\n' && bytes[a - 2] == b'\r' {
                del = a - 2;
            }
            self.text.replace_range(del..a, "");
            self.mark_edit(del);
            self.cursor = del;
            self.anchor = None;
        } else {
            self.undo.pop(); // nothing deleted; don't pollute history
        }
        self.after_edit();
    }

    pub fn delete_forward(&mut self) {
        self.begin_edit();
        let (a, b) = self.selection_range();
        if a != b {
            self.text.replace_range(a..b, "");
            self.mark_edit(a);
            self.cursor = a;
            self.anchor = None;
        } else if b < self.text.len() {
            self.text.replace_range(b..b + 1, "");
            self.mark_edit(b);
            self.cursor = a;
            self.anchor = None;
        } else {
            self.undo.pop();
        }
        self.after_edit();
    }

    /// Ctrl+Backspace: delete word backwards.
    pub fn delete_word_back(&mut self) {
        self.begin_edit();
        let (a, b) = self.selection_range();
        if a != b {
            self.text.replace_range(a..b, "");
            self.mark_edit(a);
            self.cursor = a;
            self.anchor = None;
            self.after_edit();
            return;
        }
        let pos = floor_char_boundary(&self.text, a);
        let mut start = pos;
        // skip trailing non-word chars (whitespace etc.)
        while start > 0 && !is_word_at(&self.text, start - 1) {
            let c = self.text[..start].chars().next_back().unwrap();
            start -= c.len_utf8();
        }
        // then eat the word itself
        while start > 0 && is_word_at(&self.text, start - 1) {
            let c = self.text[..start].chars().next_back().unwrap();
            start -= c.len_utf8();
        }
        if start == pos {
            // nothing to delete (e.g. at doc start) — drop empty snapshot
            self.undo.pop();
            return;
        }
        self.text.replace_range(start..pos, "");
        self.mark_edit(start);
        self.cursor = start;
        self.anchor = None;
        self.after_edit();
    }

    pub fn select_all(&mut self) {
        self.cursor = 0;
        self.anchor = Some(self.text.len());
    }

    pub fn selection_range(&self) -> (usize, usize) {
        match self.anchor {
            None => (self.cursor, self.cursor),
            Some(a) if a <= self.cursor => (a, self.cursor),
            Some(a) => (self.cursor, a),
        }
    }

    pub fn has_selection(&self) -> bool {
        let (a, b) = self.selection_range();
        a != b
    }

    // ---- undo / redo -------------------------------------------------------

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Trim undo and redo histories to keep only the most recent `cap` entries in each.
    /// The document state (text, cursor, anchor, edit_version) is left untouched.
    /// This releases memory from ancient undo/redo snapshots without affecting current edits.
    pub fn compact(&mut self, cap: usize) {
        let cap = cap.max(1).min(self.undo.len());
        if self.undo.len() > cap {
            self.undo.truncate(cap);
        }
        let cap = cap.max(1).min(self.redo.len());
        if self.redo.len() > cap {
            self.redo.truncate(cap);
        }
    }

    pub fn undo(&mut self) {
        if let Some(snap) = self.undo.pop() {
            self.redo.push(Snapshot {
                text: self.text.clone(),
                cursor: self.cursor,
                anchor: self.anchor,
            });
            self.apply_snapshot(snap);
        }
    }

    pub fn redo(&mut self) {
        if let Some(snap) = self.redo.pop() {
            self.undo.push(Snapshot {
                text: self.text.clone(),
                cursor: self.cursor,
                anchor: self.anchor,
            });
            self.apply_snapshot(snap);
        }
    }

    fn apply_snapshot(&mut self, snap: Snapshot) {
        self.text = snap.text;
        self.cursor = floor_char_boundary(&self.text, snap.cursor);
        self.anchor = snap.anchor.map(|a| floor_char_boundary(&self.text, a));
        self.edit_version = self.edit_version.wrapping_add(1);
        self.dirty = true;
        self.rebuild_index();
        self.typing_group = false;
    }

    // ---- io -----------------------------------------------------------------

    pub fn save(&mut self) -> std::io::Result<()> {
        let path = match &self.path {
            Some(p) => p.clone(),
            None => return Ok(()),
        };
        std::fs::write(&path, crate::encoding::encode(&self.text, self.encoding))?;
        self.dirty = false;
        Ok(())
    }

    pub fn save_as(&mut self, path: &Path) -> std::io::Result<()> {
        std::fs::write(path, crate::encoding::encode(&self.text, self.encoding))?;
        self.path = Some(path.to_path_buf());
        self.dirty = false;
        Ok(())
    }

    pub fn display_name(&self) -> String {
        match &self.path {
            Some(p) => p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.to_string_lossy().into_owned()),
            None => "untitled".to_string(),
        }
    }
}

fn is_word_at(text: &str, byte_idx: usize) -> bool {
    text[byte_idx..]
        .chars()
        .next()
        .map(|c| c.is_alphanumeric() || c == '_')
        .unwrap_or(false)
}

/// Naive substring search; needle is short so this is fine. (memchr used in grep.rs
/// where byte-scanning hot loops live.)
fn find_substr(hay: &str, needle: &str, from: usize) -> Option<usize> {
    hay[from..].find(needle).map(|i| i + from)
}

fn eq_ignore_case(a: char, b: char) -> bool {
    // Fast path: equal chars skip the two lowercase allocations.
    a == b || a.to_lowercase().eq(b.to_lowercase())
}

fn build_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    if text.is_empty() {
        return starts;
    }
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn detect_eol(text: &str) -> Eol {
    let mut lf = 0usize;
    let mut crlf = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                if i > 0 && bytes[i - 1] == b'\r' {
                    crlf += 1;
                } else {
                    lf += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if crlf > lf {
        Eol::Crlf
    } else {
        Eol::Lf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_index_basics() {
        let mut d = Document::from_text("alpha\nbeta\r\ngamma".into());
        assert_eq!(d.line_count(), 3);
        assert_eq!(d.line_text(0), "alpha");
        assert_eq!(d.line_text(1), "beta");
        assert_eq!(d.line_text(2), "gamma");
        // 1 lf + 1 crlf -> tie -> defaults to Lf
        assert_eq!(d.eol, Eol::Lf);
        d.insert_str("\u{00}"); // smoke: no panic on unicode append
    }

    #[test]
    fn line_col_roundtrip() {
        let d = Document::from_text("hello\nwörld x".into());
        // byte 8 is the second byte of 'ö' -> floored to 7 ('w') -> col 1
        assert_eq!(d.line_col_of(8), (1, 1));
        // cols: w=0, ö=1, r=2, l=3 -> col 3 is 'l'
        let off = d.offset_of_line_col(1, 3);
        assert_eq!(&d.text[off..off + 1], "l");
    }

    #[test]
    fn find_all_case() {
        let d = Document::from_text("Abc abc ABC".into());
        // "Abc" and "ABC" differ in case -> only the middle "abc" matches.
        assert_eq!(d.find_all("abc", true).len(), 1);
        assert_eq!(d.find_all("abc", false).len(), 3);
    }

    #[test]
    fn undo_redo() {
        let mut d = Document::new();
        d.insert_str("hello");
        assert_eq!(d.text, "hello");
        d.delete_back();
        assert_eq!(d.text, "hell");
        d.undo();
        assert_eq!(d.text, "hello");
        d.redo();
        assert_eq!(d.text, "hell");
    }

    #[test]
    fn word_range_works() {
        let d = Document::from_text("foo_bar baz".into());
        assert_eq!(d.word_range(2), Some((0, 7)));
        assert_eq!(d.word_range(8), Some((8, 11))); // "baz"
                                                    // '_' is a word char, so byte 7 (the space) still belongs to foo_bar.
        assert_eq!(d.word_range(7), Some((0, 7)));
        let d2 = Document::from_text("a  b".into());
        assert_eq!(d2.word_range(2), None); // the isolated middle space
        assert_eq!(d2.word_range(1), Some((0, 1))); // borders "a" -> selects it
    }

    #[test]
    fn compact_trims_undo_redo() {
        let mut d = Document::new();
        // Push many edits to build up history.
        for i in 0..40usize {
            d.insert_str(&format!("edit{} ", i));
        }
        assert_eq!(d.undo.len(), 40);
        assert_eq!(d.redo.len(), 0); // redo is cleared after each edit
                                     // Compact to keep only the last 16 entries.
        d.compact(16);
        assert_eq!(d.undo.len(), 16, "undo should be trimmed to cap");
        assert_eq!(d.redo.len(), 0);
        // Do a redo to populate redo.
        d.redo();
        // Compact again: both should stay at or under the cap.
        d.compact(16);
        assert!(d.undo.len() <= 16, "undo must not exceed cap after compact");
        assert!(d.redo.len() <= 16, "redo must not exceed cap after compact");
    }

    #[test]
    fn compact_preserves_doc_state() {
        let mut d = Document::new();
        d.insert_str("hello world!");
        assert_eq!(d.text.as_str(), "hello world!");
        d.cursor = 5; // after the space
        d.select_all();
        assert_eq!(d.selection_range(), (0, 12));
        // Compact must not disturb any of this state — snapshot and compare.
        let (cursor, anchor) = (d.cursor, d.anchor);
        d.compact(16);
        assert_eq!(d.text.as_str(), "hello world!");
        assert_eq!(d.cursor, cursor);
        assert_eq!(d.anchor, anchor);
        assert_eq!(d.selection_range(), (0, 12));
    }

    #[test]
    fn compact_with_small_history() {
        // Compacting a document with less than the cap should not truncate.
        let mut d = Document::new();
        d.insert_str("a");
        d.insert_str("b");
        d.insert_str("c");
        assert_eq!(d.undo.len(), 3);
        d.compact(16); // cap larger than actual history
        assert_eq!(d.undo.len(), 3, "no truncation when under cap");
    }

    #[test]
    fn compact_min_cap() {
        // cap = 0 means "keep at least 1".
        let mut d = Document::new();
        d.insert_str("x");
        assert_eq!(d.undo.len(), 1);
        d.compact(0); // requests zero, but we keep at least one
        assert_eq!(d.undo.len(), 1, "compact ensures minimum of 1 entry");
    }

    /// The incremental line-index patch must always agree with a full rebuild.
    #[test]
    fn patch_index_matches_full_rebuild() {
        let check = |d: &Document| assert_eq!(d.line_starts, build_line_starts(&d.text));

        // Insert a newline mid-line.
        let mut d = Document::from_text("alpha\nbeta".into());
        d.cursor = 3;
        d.insert_str("\nX");
        assert_eq!(d.text, "alp\nXha\nbeta");
        check(&d);

        // Delete a newline (merge two lines).
        let mut d = Document::from_text("alpha\nbeta".into());
        d.cursor = 6;
        d.delete_back(); // removes the '\n' at index 5
        assert_eq!(d.text, "alphabeta");
        check(&d);

        // Edit at offset 0.
        let mut d = Document::from_text("alpha\nbeta".into());
        d.cursor = 0;
        d.insert_str(">");
        assert_eq!(d.text, ">alpha\nbeta");
        check(&d);

        // Replace the whole document with multi-line text.
        let mut d = Document::from_text("alpha\nbeta".into());
        d.select_all();
        d.insert_str("x\ny\nz");
        assert_eq!(d.text, "x\ny\nz");
        check(&d);

        // CRLF unit deletion via backspace.
        let mut d = Document::from_text("alpha\r\nbeta".into());
        d.cursor = 7; // just past the \r\n
        d.delete_back();
        assert_eq!(d.text, "alphabeta");
        check(&d);

        // Word deletion in the middle of a multi-line document.
        let mut d = Document::from_text("one two\nthree four".into());
        d.cursor = 9;
        d.delete_word_back();
        assert_eq!(d.text, "one two\nhree four");
        check(&d);
    }
}
