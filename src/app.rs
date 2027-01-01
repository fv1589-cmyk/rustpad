// app.rs — Rustpad UI: tabs, find/replace bar, "find in files" panel, editor viewport.
//
// The document editor is a custom-drawn widget (not an egui TextEdit):
// one galley per visible line, memchr/memmem-backed find, parallel grep
// workers. That's where the "fast as fuck" comes from.

use std::mem;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Instant;

use egui::{
    text::LayoutJob, Align, Align2, CentralPanel, Color32, Context, Event, EventFilter, FontFamily,
    FontId, Frame, Id, Key, KeyboardShortcut, Layout, Modifiers, PointerButton, Pos2, Rect,
    RichText, ScrollArea, Sense, SidePanel, TextEdit, TextFormat, TopBottomPanel, Ui, Vec2,
    ViewportCommand, Window,
};

use crate::config;
use crate::document::{floor_char_boundary, Document};
use crate::encoding::{count_lossy, Encoding};
use crate::grep::{self, GrepMsg, GrepRequest, Hit, MAX_HITS};
use crate::highlight::{HighlightCache, Kind, Lang};

/// Display mode for binary files.
enum BinaryViewMode {
    Hex,
    Ascii,
    Assembly,
}

// ---------------------------------------------------------------------------
// Constants & palette (Notepad++/VS-Code dark-ish)
// ---------------------------------------------------------------------------

const FONT_SIZE: f32 = 14.0;
const FLASH_SECS: f32 = 4.0;
const MAX_DISPLAY_HITS: usize = 2_000;
const GUTTER_PAD_X: f32 = 8.0;
const SCROLLBAR_W: f32 = 12.0;
const INDENT: &str = "    ";

const FG: Color32 = Color32::from_rgb(0xDC, 0xDC, 0xDC);
const GUTTER_FG: Color32 = Color32::from_rgb(0x85, 0x85, 0x85);

// Idle compaction threshold in seconds (~10 minutes) - tabs unused this long get cached memory trimmed.
const IDLE_COMPACT_SECS: u64 = 600;

/// How many snapshots to keep per direction when compacting. Keeps recent history,
/// discards ancient undo/redo so long-running sessions don't bloat indefinitely.
const COMPACT_CAP: usize = 16;
const GUTTER_CUR_FG: Color32 = Color32::from_rgb(0xC5, 0xC5, 0xC5);
const CARET_COLOR: Color32 = Color32::from_rgb(0xC8, 0xC8, 0xC8);
const HIDDEN_FG: Color32 = Color32::from_rgb(0x70, 0x72, 0x78);
const CUR_LINE_BG: Color32 = Color32::from_rgb(0x26, 0x28, 0x2E);
const SEPARATOR: Color32 = Color32::from_rgb(0x3C, 0x3C, 0x3C);
fn find_bg() -> Color32 {
    Color32::from_rgba_unmultiplied(0xE8, 0xB4, 0x00, 70)
}

fn find_cur_bg() -> Color32 {
    Color32::from_rgba_unmultiplied(0xE8, 0x7B, 0x00, 150)
}
const FLASH_FG: Color32 = Color32::from_rgb(0xE8, 0xB4, 0x00);
const SB_THUMB: Color32 = Color32::from_rgb(96, 96, 96);
const KW_COLOR: Color32 = Color32::from_rgb(0x56, 0x9C, 0xD6);
const STR_COLOR: Color32 = Color32::from_rgb(0xCE, 0x91, 0x78);
const CMT_COLOR: Color32 = Color32::from_rgb(0x6A, 0x99, 0x55);
const NUM_COLOR: Color32 = Color32::from_rgb(0xB5, 0xCE, 0xA8);

fn editor_id() -> Id {
    Id::new("rustpad.editor")
}

fn v_scrollbar_id() -> Id {
    Id::new("rustpad.vscrollbar")
}

fn kind_color(k: Kind) -> Color32 {
    match k {
        Kind::Keyword => KW_COLOR,
        Kind::String => STR_COLOR,
        Kind::Comment => CMT_COLOR,
        Kind::Number => NUM_COLOR,
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Keep the *tail* of a path/line when truncating (filenames matter at the end).
fn tail_truncate(s: &str, max_chars: usize) -> String {
    let n = s.chars().count();
    if n <= max_chars {
        return s.to_string();
    }
    let tail: String = s.chars().skip(n - max_chars).collect();
    format!("…{tail}")
}

/// Extensions that are never worth opening as text (cheap pre-filter; the
/// control-char sniff catches extension-less binaries too).
const BINARY_EXTS: &[&str] = &[
    "pdf", "png", "jpg", "jpeg", "gif", "bmp", "webp", "tif", "tiff", "ico", "avif", "psd", "zip",
    "gz", "bz2", "xz", "zst", "7z", "rar", "tar", "deb", "rpm", "iso", "img", "dmg", "exe", "msi",
    "dll", "so", "dylib", "a", "o", "obj", "class", "pyc", "pyo", "wasm", "woff", "woff2", "ttf",
    "otf", "ttc", "eot", "mp3", "m4a", "flac", "ogg", "wav", "opus", "mp4", "m4v", "avi", "mov",
    "mkv", "webm", "wmv", "sqlite", "db", "jar", "war", "apk", "aab",
];

fn has_binary_ext(p: &Path) -> bool {
    match p.extension() {
        Some(e) => BINARY_EXTS.contains(&e.to_string_lossy().to_lowercase().as_str()),
        None => false,
    }
}

/// Content sniff for extension-less binaries: text files rarely carry more than
/// a sprinkle of control chars; random data sits around 25% once cp1252 has
/// decoded it. Samples the first 8 KiB of chars (bounded cost).
fn looks_binary(text: &str) -> bool {
    let sample: String = text.chars().take(8192).collect();
    if sample.is_empty() {
        return false;
    }
    let ctrl = sample
        .chars()
        .filter(|c| c.is_control() && *c != '\n' && *c != '\r' && *c != '\t')
        .count();
    ctrl as f32 / sample.chars().count() as f32 > 0.20
}

/// Name-first label for a path (used in flash messages).
fn path_label(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

// ---------------------------------------------------------------------------
// Find state (per tab)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FindState {
    open: bool,
    replace_open: bool,
    query: String,
    replacement: String,
    case: bool,
    word: bool,
    matches: Vec<std::ops::Range<usize>>,
    current: Option<usize>,
    cache_key: (String, bool, bool, u64),
}

impl FindState {
    /// Recompute matches when query/options/doc changed. Version-only changes
    /// keep the current index (clamped); query changes reset it.
    fn refresh(&mut self, doc: &Document) {
        // Field-by-field compare first: this runs every frame and the cached
        // key holds a cloned query String we only want to rebuild on change.
        if self.cache_key.0 == self.query
            && self.cache_key.1 == self.case
            && self.cache_key.2 == self.word
            && self.cache_key.3 == doc.edit_version
        {
            return;
        }
        let key = (self.query.clone(), self.case, self.word, doc.edit_version);
        let same_query = self.cache_key.0 == self.query
            && self.cache_key.1 == self.case
            && self.cache_key.2 == self.word;
        self.matches = if self.query.is_empty() {
            Vec::new()
        } else {
            doc.find_all(&self.query, !self.case)
                .into_iter()
                .filter(|r| {
                    if !self.word {
                        return true;
                    }
                    let before = r.start > 0
                        && doc.text[..r.start]
                            .chars()
                            .next_back()
                            .map(is_word_char)
                            .unwrap_or(false);
                    let after = r.end < doc.text.len()
                        && doc.text[r.end..]
                            .chars()
                            .next()
                            .map(is_word_char)
                            .unwrap_or(false);
                    !before && !after
                })
                .collect()
        };
        self.current = if same_query {
            self.current
                .filter(|_| !self.matches.is_empty())
                .map(|c| c.min(self.matches.len() - 1))
        } else {
            None
        };
        self.cache_key = key;
    }
}

// ---------------------------------------------------------------------------
// Tab
// ---------------------------------------------------------------------------

struct Tab {
    doc: Document,
    hl: HighlightCache,
    find: FindState,
    scroll_x: f32,
    scroll_y: f32,
    need_scroll_to_caret: bool,
    focus_editor: bool,
    metrics_version: u64,
    max_line_chars: usize,
    /// Visual rows for paint / hit-testing (see `Row`); rebuilt lazily.
    rows: Vec<Row>,
    /// (edit_version, chars-per-row limit, wrap-on) that `rows` was built with.
    rows_key: (u64, usize, bool),
    /// When this tab was last used (clicked or had editor input). Idle tabs beyond
    /// `IDLE_COMPACT_SECS` are candidates for compaction (caches trimmed).
    last_used: Instant,
    /// Binary view mode for raw binaries.
    binary_view: BinaryViewMode,
    /// Did we already compact this tab's caches? Set after a successful compaction.
    compacted: bool,
}

impl Tab {
    fn new(doc: Document) -> Self {
        Self {
            doc,
            hl: HighlightCache::default(),
            find: FindState::default(),
            scroll_x: 0.0,
            scroll_y: 0.0,
            need_scroll_to_caret: false,
            focus_editor: false,
            metrics_version: 0, // docs start at version 1 → forces first scan
            max_line_chars: 1,
            rows: Vec::new(),
            rows_key: (0, 0, false),
            last_used: Instant::now(),
            binary_view: BinaryViewMode::Hex,
            compacted: false,
        }
    }

    /// Widest line (in chars) for horizontal-scroll bounds; rescans only when
    /// the doc's edit version changed.
    fn widest_line_chars(&mut self) -> usize {
        if self.doc.edit_version != self.metrics_version {
            self.max_line_chars = self
                .doc
                .text
                .lines()
                .map(|l| l.chars().count())
                .max()
                .unwrap_or(1);
            self.metrics_version = self.doc.edit_version;
        }
        self.max_line_chars.max(1)
    }

    /// Rebuild the visual-row cache unless (version, limit, wrap) all still
    /// match what it was built with. `limit` = max chars per row for the
    /// current viewport width; wrapping off yields one row per doc line.
    fn ensure_rows(&mut self, wrap: bool, limit: usize) {
        let key = (self.doc.edit_version, limit, wrap);
        if key == self.rows_key && !self.rows.is_empty() {
            return;
        }
        let mut rows = Vec::with_capacity(self.doc.line_count().max(1));
        for li in 0..self.doc.line_count() {
            let (ls, le) = self.doc.line_range(li);
            if wrap && limit > 0 {
                for (s, e) in wrap_line(&self.doc.text[ls..le], limit) {
                    rows.push(Row { line: li, s, e });
                }
            } else {
                rows.push(Row {
                    line: li,
                    s: 0,
                    e: le - ls,
                });
            }
        }
        if rows.is_empty() {
            rows.push(Row {
                line: 0,
                s: 0,
                e: 0,
            });
        }
        self.rows = rows;
        self.rows_key = key;
    }

    /// Clear highlight cache and force a row rebuild (invalidates the old cached
    /// data so that `ensure_rows` will regenerate it). This releases memory used by
    /// syntax highlighting tokens and character-level find caches, while keeping
    /// undo/redo history intact. Call this when you want to "compact" an idle tab.
    pub fn compact_caches(&mut self) {
        // Drop the highlight cache — we'll rebuild it lazily next time it's needed.
        let _ = std::mem::replace(&mut self.hl, HighlightCache::default());
        // Clear row data and force a rebuild: this discards cached visual rows and
        // bumps the key to force `ensure_rows` to recreate them on demand.
        let _ = std::mem::replace(&mut self.rows, Vec::new());
        self.rows_key = (0, 0, false);
    }
}

// ---------------------------------------------------------------------------
// Word wrap: visual rows
// ---------------------------------------------------------------------------

/// One painted row of the editor: byte range `[s, e)` within doc line `line`.
/// With wrapping off every doc line is exactly one row (0..len); with
/// wrapping on, long lines split into consecutive segments that tile the
/// line. Rows stay sorted by line, then by segment start.
struct Row {
    line: usize,
    s: usize,
    e: usize,
}

/// Greedy character-column wrap of one line's text (EOL excluded). `limit`
/// is the max characters per row — exact because the font is monospace.
/// Breaks at the last space run that fits; hard-breaks overlong words.
/// Returns byte ranges within `text` that tile it completely (an empty line
/// yields [(0, 0)]).
pub(crate) fn wrap_line(text: &str, limit: usize) -> Vec<(usize, usize)> {
    if text.is_empty() {
        return vec![(0, 0)];
    }
    let mut out = Vec::new();
    let mut start = 0usize; // byte index where the current segment begins
    let mut col = 0usize; // chars consumed in the current segment
    let mut last_sp: Option<usize> = None; // break candidate: just past a space run
    for (i, c) in text.char_indices() {
        if col >= limit && i > start {
            let brk = last_sp.filter(|&sp| sp > start).unwrap_or(i);
            out.push((start, brk));
            // Chars between brk and i belong to the next segment: recount them.
            col = text[brk..i].chars().count();
            start = brk;
            last_sp = None;
        }
        if c == ' ' {
            last_sp = Some(i + c.len_utf8());
        }
        col += 1;
    }
    out.push((start, text.len()));
    out
}

/// Index of the row covering `rel` (byte offset within the line) of doc line
/// `line`: the last row whose segment starts at or before `rel`. Rows tile
/// each line completely, so this is well-formed for 0 <= rel <= line length;
/// None only when the cache is empty.
fn row_index_of(rows: &[Row], line: usize, rel: usize) -> Option<usize> {
    let idx = rows.partition_point(|r| (r.line < line) || (r.line == line && r.s <= rel));
    let i = idx.saturating_sub(1);
    rows.get(i).filter(|r| r.line == line).map(|_| i)
}

// ---------------------------------------------------------------------------
// Free caret / editing helpers (operate on one tab's document)
// ---------------------------------------------------------------------------

fn move_caret(doc: &mut Document, to: usize, extend: bool) {
    let to = floor_char_boundary(&doc.text, to);
    if extend && doc.anchor.is_none() {
        doc.anchor = Some(doc.cursor);
    } else if !extend {
        doc.anchor = None;
    }
    doc.cursor = to;
}

/// Ctrl+arrow target: skip whitespace, then the whole word run.
fn word_target(doc: &Document, pos: usize, forward: bool) -> usize {
    let n = doc.text.len();
    if forward {
        let mut p = floor_char_boundary(&doc.text, pos);
        while p < n {
            let c = doc.text[p..].chars().next().unwrap();
            if is_word_char(c) {
                while p < n {
                    let c2 = doc.text[p..].chars().next().unwrap();
                    if is_word_char(c2) {
                        p += c2.len_utf8();
                    } else {
                        break;
                    }
                }
                return p;
            }
            p += c.len_utf8();
        }
        n
    } else {
        let mut p = floor_char_boundary(&doc.text, pos);
        while p > 0 {
            let prev = doc.text[..p].chars().next_back().unwrap();
            let mut pp = p - prev.len_utf8();
            if is_word_char(prev) {
                while pp > 0 {
                    let c2 = doc.text[..pp].chars().next_back().unwrap();
                    if is_word_char(c2) {
                        pp -= c2.len_utf8();
                    } else {
                        break;
                    }
                }
                return pp;
            }
            p = pp;
        }
        0
    }
}

fn move_h(doc: &mut Document, backward: bool, word_jump: bool, extend: bool) {
    let pos = floor_char_boundary(&doc.text, doc.cursor);
    let to = if word_jump {
        word_target(doc, pos, !backward)
    } else if backward {
        match doc.text[..pos].chars().next_back() {
            Some(c) => pos - c.len_utf8(),
            None => 0,
        }
    } else {
        match doc.text[pos..].chars().next() {
            Some(c) => pos + c.len_utf8(),
            None => pos,
        }
    };
    move_caret(doc, to, extend);
}

/// Up/down movement keeping the column (clamped at shorter lines).
fn move_v(doc: &mut Document, dlines: isize, extend: bool) {
    let (line, col) = doc.line_col_of(doc.cursor);
    let n = doc.line_count() as isize;
    let target = (line as isize + dlines).clamp(0, n - 1) as usize;
    let to = doc.offset_of_line_col(target, col);
    move_caret(doc, to, extend);
}

fn home_end(doc: &mut Document, to_start: bool, doc_extremes: bool, extend: bool) {
    let (line, _) = doc.line_col_of(doc.cursor);
    let to = if doc_extremes && !to_start {
        doc.text.len()
    } else if to_start {
        if doc_extremes {
            0
        } else {
            doc.line_start(line)
        }
    } else {
        let (_, le) = doc.line_range(line);
        le
    };
    move_caret(doc, to, extend);
}

/// (first, last) line indices touched by the selection (or caret).
fn selection_line_range(doc: &Document) -> (usize, usize) {
    let (a, b) = doc.selection_range();
    let la = doc.line_col_of(a).0;
    let lb = doc.line_col_of(b).0.min(doc.line_count() - 1);
    (la, lb.max(la))
}

/// Debug gate: only a truthy RUSTPAD_DEBUG value (1/true/yes/on, case-insensitive)
/// echoes [dbg] input/focus diagnostics to stderr; anything else leaves it off.
fn dbg_on() -> bool {
    std::env::var("RUSTPAD_DEBUG")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn indent_lines(tab: &mut Tab) {
    let (la, lb) = selection_line_range(&tab.doc);
    let inserts: Vec<usize> = (la..=lb).map(|i| tab.doc.line_start(i)).collect();
    tab.doc.begin_edit();
    if let Some(&first) = inserts.iter().min() {
        tab.doc.mark_edit(first);
    }
    for &ls in inserts.iter().rev() {
        tab.doc.text.insert_str(ls, INDENT);
    }
    let fix =
        |p: usize| -> usize { p + inserts.iter().filter(|&&ip| ip < p).count() * INDENT.len() };
    tab.doc.cursor = fix(tab.doc.cursor);
    tab.doc.anchor = tab.doc.anchor.map(fix);
    tab.doc.after_edit();
}

fn dedent_lines(tab: &mut Tab) {
    let (la, lb) = selection_line_range(&tab.doc);
    // Removal ranges (start, len), ascending and disjoint.
    let mut removals: Vec<(usize, usize)> = Vec::new();
    for i in la..=lb {
        let ls = tab.doc.line_start(i);
        let rest = &tab.doc.text[ls..];
        if rest.starts_with(INDENT) {
            removals.push((ls, INDENT.len()));
        } else if rest.starts_with('\t') {
            removals.push((ls, 1));
        }
    }
    if removals.is_empty() {
        return;
    }
    tab.doc.begin_edit();
    if let Some(&(first, _)) = removals.first() {
        tab.doc.mark_edit(first);
    }
    for &(rs, rl) in removals.iter().rev() {
        tab.doc.text.replace_range(rs..rs + rl, "");
    }
    let fix = |p: usize| -> usize {
        let mut delta = 0usize;
        for &(rs, rl) in &removals {
            if rs + rl <= p {
                delta += rl;
            } else if rs < p && p < rs + rl {
                return rs - delta; // point inside removed text → clamp to its start
            } else {
                break; // at or before this range: all later ones are too
            }
        }
        p - delta
    };
    tab.doc.cursor = fix(tab.doc.cursor);
    tab.doc.anchor = tab.doc.anchor.map(fix);
    tab.doc.after_edit();
}

fn duplicate_line(tab: &mut Tab) {
    let doc = &mut tab.doc;
    let (l, _) = doc.line_col_of(doc.cursor);
    let ls = doc.line_start(l);
    let end = if l + 1 < doc.line_starts.len() {
        doc.line_starts[l + 1]
    } else {
        doc.text.len()
    };
    let mut chunk = doc.text[ls..end].to_string();
    if !chunk.is_empty() && !chunk.ends_with('\n') {
        chunk.push_str(doc.eol.as_str());
    }
    doc.begin_edit();
    doc.mark_edit(end);
    doc.text.insert_str(end, &chunk);
    let fix = |p: usize| if p >= end { p + chunk.len() } else { p };
    doc.cursor = fix(doc.cursor);
    doc.anchor = doc.anchor.map(fix);
    doc.after_edit();
}

/// Map a pixel inside the editor rect to (doc line, byte offset). Gutter stays
/// fixed; the text layer scrolls under it, so invert `scroll_x` here. With
/// word wrap the y axis addresses visual rows, and clicks past a row's end
/// clamp to that segment's last character.
fn pixel_to_offset(
    doc: &Document,
    rows: &[Row],
    p: Pos2,
    rect: Rect,
    scroll_x: f32,
    scroll_y: f32,
    line_h: f32,
    char_w: f32,
    gutter_w: f32,
) -> (usize, usize) {
    let n_rows = rows.len().max(1);
    let row = (((p.y - rect.top() + scroll_y) / line_h)
        .floor()
        .clamp(0.0, (n_rows - 1) as f32)) as usize;
    let Some(r) = rows.get(row) else {
        return (0, 0); // cache empty: nothing sensible to hit-test against
    };
    let x_in_text = p.x - rect.left() + scroll_x - gutter_w;
    let mut col = if x_in_text <= 0.0 {
        0
    } else {
        (x_in_text / char_w).floor() as usize
    };
    let (ls, le) = doc.line_range(r.line);
    let seg_s = ls + r.s;
    let seg_e = (ls + r.e).min(le);
    let pre = doc.text[ls..seg_s].chars().count();
    col = col.min(doc.text[seg_s..seg_e].chars().count());
    (r.line, doc.offset_of_line_col(r.line, pre + col))
}

// ---------------------------------------------------------------------------
// App-level action enums (menus / confirm window)
// ---------------------------------------------------------------------------

enum MenuAct {
    Open,
    New,
    Save,
    SaveAs,
    CloseTab,
    Quit,
    Undo,
    Redo,
    SelectAll,
    Duplicate,
    Find,
    Replace,
    Grep,
    NextMatch,
    PrevMatch,
    ToggleWrap,
    ToggleHidden,
    ToggleSeparators,
    SetEncoding(Encoding),
}

enum CloseAct {
    Save,
    Discard,
    Cancel,
}

/// Items of the editor's right-click menu.
enum CtxAct {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

/// egui 0.26 only exposes copy_text (no clipboard getter), so the menu's
/// Paste reads the OS clipboard directly: arboard first (pure Rust, X11 and
/// Wayland), then xclip / wl-paste as session-tool fallbacks.
fn system_paste_text() -> Option<String> {
    if let Ok(mut cb) = arboard::Clipboard::new() {
        if let Ok(text) = cb.get_text() {
            return Some(text);
        }
    }
    if let Ok(out) = std::process::Command::new("xclip")
        .args(["-selection", "clipboard", "-o"])
        .output()
    {
        if out.status.success() && !out.stdout.is_empty() {
            return Some(String::from_utf8_lossy(&out.stdout).into_owned());
        }
    }
    if let Ok(out) = std::process::Command::new("wl-paste")
        .args(["--no-newline"])
        .output()
    {
        if out.status.success() && !out.stdout.is_empty() {
            return Some(String::from_utf8_lossy(&out.stdout).into_owned());
        }
    }
    None
}

fn menu_action(ui: &mut Ui, ctx: &Context, label: &str, sc: Option<(Key, Modifiers)>) -> bool {
    let text = match sc {
        Some((key, mods)) => format!(
            "{label} ({})",
            ctx.format_shortcut(&KeyboardShortcut::new(mods, key))
        ),
        None => label.to_string(),
    };
    ui.button(RichText::new(text)).clicked()
}

/// Append `text` to a layout job, optionally swapping whitespace for faint
/// glyphs (View → Hidden Characters): space → ·, tab → →, stray CR → ¶.
fn append_text(job: &mut LayoutJob, text: &str, base: &TextFormat, hidden: Option<&TextFormat>) {
    let hf = match hidden {
        Some(h) => h,
        None => {
            job.append(text, 0.0, base.clone());
            return;
        }
    };
    let mut buf = String::new();
    let mut buf_ws = false;
    let mut started = false;
    for ch in text.chars() {
        let is_ws = matches!(ch, ' ' | '\t' | '\r');
        if started && is_ws != buf_ws {
            job.append(&buf, 0.0, if buf_ws { hf.clone() } else { base.clone() });
            buf.clear();
        }
        if !started {
            buf_ws = is_ws;
            started = true;
        }
        buf.push(match ch {
            ' ' => '·',
            '\t' => '→',
            '\r' => '¶',
            _ => ch,
        });
    }
    if started && !buf.is_empty() {
        job.append(&buf, 0.0, if buf_ws { hf.clone() } else { base.clone() });
    }
}

// ---------------------------------------------------------------------------
// The app
// ---------------------------------------------------------------------------

pub struct RustpadApp {
    tabs: Vec<Tab>,
    active: usize,
    char_w: Option<f32>,
    /// View → Word Wrap: soft wrap (visual rows only; the buffer is untouched).
    word_wrap: bool,
    /// View → Hidden Characters: faint glyphs for spaces, tabs and EOLs.
    show_hidden: bool,
    /// View → Line Separators: faint rule at each doc-line end (new-lines only;
    /// soft-wrapped continuations stay clean).
    line_separators: bool,
    /// Pointer position of the editor's right-click menu (None = closed).
    ctx_menu_at: Option<Pos2>,

    // grep panel
    grep_open: bool,
    grep_root: Option<PathBuf>,
    grep_query: String,
    grep_case: bool,
    grep_word: bool,
    grep_rx: Option<Receiver<GrepMsg>>,
    grep_hits: Vec<Hit>,
    grep_status: String,
    want_grep_focus: bool,

    // chrome / dialogs
    pending_close: Option<usize>,
    flash: Option<(String, Instant)>,
    last_title: String,

    // per-frame intent flags
    want_find_focus: bool,

    /// File paths handed over by another `rustpad` process over the IPC
    /// socket (None when running standalone). None on non-Linux.
    ipc_rx: Option<Receiver<Vec<PathBuf>>>,
    // dialog receivers for non-blocking file dialogs
    dialog_open_rx: Option<Receiver<Vec<PathBuf>>>,
    dialog_save_rx: Option<Receiver<(usize, Option<PathBuf>)>>,
}

impl RustpadApp {
    pub fn new(files: Vec<PathBuf>, ipc_rx: Option<Receiver<Vec<PathBuf>>>) -> Self {
        let mut tabs: Vec<Tab> = Vec::new();
        let mut blocked: Option<String> = None;
        let mut grep_root: Option<PathBuf> = None;
        let mut grep_open = false;
        for p in files {
            if p.is_dir() {
                if grep_root.is_none() {
                    grep_root = Some(p);
                    grep_open = true;
                }
                continue;
            }
            if tabs.iter().any(|t| t.doc.path == Some(p.clone())) {
                continue; // already open: dedupe
            }
            if has_binary_ext(&p) {
                blocked = Some(path_label(&p));
                continue;
            }
            let doc = match Document::from_path(&p) {
                Ok(d) => d,
                Err(_) => {
                    let mut d = Document::new();
                    d.path = Some(p.clone());
                    d
                }
            };
            if looks_binary(&doc.text) {
                blocked = Some(path_label(&p));
                continue;
            }
            tabs.push(Tab::new(doc));
        }
        if tabs.is_empty() {
            tabs.push(Tab::new(Document::new()));
        }
        let active = tabs.len() - 1;
        tabs[active].focus_editor = true;
        // Persisted view toggles; a missing or corrupt settings file falls
        // back to the defaults (wrap on, hidden off, separators on).
        let view = config::load();
        let mut app = Self {
            tabs,
            active,
            char_w: None,
            word_wrap: view.word_wrap,
            show_hidden: view.show_hidden,
            line_separators: view.line_separators,
            grep_open,
            grep_root,
            grep_query: String::new(),
            grep_case: false,
            grep_word: false,
            grep_rx: None,
            grep_hits: Vec::new(),
            grep_status: String::new(),
            want_grep_focus: false,
            pending_close: None,
            flash: None,
            last_title: String::new(),
            want_find_focus: false,
            ctx_menu_at: None,
            ipc_rx,
            dialog_open_rx: None,
            dialog_save_rx: None,
        };
        if let Some(b) = blocked {
            app.flash(format!("{} looks binary — not opened", b));
        }
        app
    }

    fn flash(&mut self, msg: impl Into<String>) {
        self.flash = Some((msg.into(), Instant::now()));
    }

    /// Writes the current view toggles to the settings file (best-effort).
    fn persist_view(&self) {
        config::save(&config::ViewSettings {
            word_wrap: self.word_wrap,
            show_hidden: self.show_hidden,
            line_separators: self.line_separators,
        });
    }

    fn editor_focused(&self) -> bool {
        self.tabs
            .get(self.active)
            .map(|t| t.focus_editor)
            .unwrap_or(false)
    }

    // ---- tabs / files -------------------------------------------------------

    fn open_find(&mut self, replace: bool) {
        let i = self.active;
        if i < self.tabs.len() {
            self.tabs[i].find.open = true;
            if replace {
                self.tabs[i].find.replace_open = true;
            }
            self.tabs[i].focus_editor = false;
        }
        self.want_find_focus = true;
    }

    fn new_tab(&mut self) {
        let mut tab = Tab::new(Document::new());
        tab.focus_editor = true;
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
    }

    fn open_dialog(&mut self, ctx: &egui::Context) {
        // Non-blocking: launch dialog in background thread
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let paths = rfd::FileDialog::new().pick_files();
            let _ = tx.send(paths.unwrap_or_else(|| vec![]));
        });
        self.dialog_open_rx = Some(rx);
    }

    fn open_paths(&mut self, paths: Vec<PathBuf>) {
        for p in paths {
            if p.is_dir() {
                self.grep_root = Some(p);
                self.grep_open = true;
                continue;
            }
            if has_binary_ext(&p) {
                let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("?");
                self.flash(format!("{} — {} file, not opened", path_label(&p), ext));
                continue;
            }

            if let Some(i) = self.tabs.iter().position(|t| t.doc.path == Some(p.clone())) {
                self.active = i;
                if let Some(t) = self.tabs.get_mut(i) {
                    t.focus_editor = true;
                }
            } else {
                let doc = match Document::from_path(&p) {
                    Ok(d) => d,
                    Err(_) => {
                        self.flash(format!("Could not read {}", p.display()));
                        let mut d = Document::new();
                        d.path = Some(p.clone());
                        d
                    }
                };
                if looks_binary(&doc.text) {
                    self.flash(format!("{} looks binary — not opened", path_label(&p)));
                    continue;
                }

                let mut tab = Tab::new(doc);
                tab.focus_editor = true;

                if let Some(i) = self
                    .tabs
                    .iter()
                    .position(|t| t.doc.path.is_none() && t.doc.is_empty())
                {
                    self.tabs[i] = tab;
                    self.active = i;
                } else {
                    self.tabs.push(tab);
                    self.active = self.tabs.len() - 1;
                }
            }
        }
    }

    fn request_close(&mut self, idx: usize) {
        if self.tabs.len() == 1 {
            // Last tab: reset it to a fresh untitled document instead.
            let mut fresh = Tab::new(Document::new());
            fresh.focus_editor = true;
            self.tabs[idx] = fresh;
            return;
        }
        if self.tabs[idx].doc.dirty {
            self.pending_close = Some(idx);
        } else {
            self.close_tab_now(idx);
        }
    }

    fn close_tab_now(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        self.tabs.remove(idx);
        if let Some(p) = self.pending_close {
            if p == idx {
                self.pending_close = None;
            } else if p > idx {
                self.pending_close = Some(p - 1);
            }
        }
        if self.tabs.is_empty() {
            let mut fresh = Tab::new(Document::new());
            fresh.focus_editor = true;
            self.tabs.push(fresh);
            self.active = 0;
        } else {
            self.active = self.active.min(self.tabs.len() - 1);
        }
    }

    fn save_tab(&mut self, idx: usize, as_new: bool) -> bool {
        let needs_dialog = as_new || self.tabs[idx].doc.path.is_none();
        if !needs_dialog {
            return match self.tabs[idx].doc.save() {
                Ok(()) => true,
                Err(e) => {
                    self.flash(format!("Save failed: {e}"));
                    false
                }
            };
        }
        // Non-blocking: launch dialog in background thread
        let (tx, rx) = std::sync::mpsc::channel();
        let idx_clone = idx;
        let name = self.tabs[idx].doc.display_name();
        let dir_opt = self.tabs[idx]
            .doc
            .path
            .as_ref()
            .and_then(|p| p.parent())
            .map(|p| p.to_path_buf());
        std::thread::spawn(move || {
            let mut dlg = rfd::FileDialog::new().set_file_name(name);
            if let Some(d) = dir_opt {
                dlg = dlg.set_directory(d);
            }
            let picked = dlg.save_file();
            let _ = tx.send((idx_clone, picked));
        });
        self.dialog_save_rx = Some(rx);
        false
    }

    fn save_active(&mut self) {
        let i = self.active;
        if i < self.tabs.len() {
            self.save_tab(i, false);
        }
    }

    fn save_active_as(&mut self, ctx: &egui::Context) {
        let i = self.active;
        if i < self.tabs.len() {
            self.save_tab(i, true);
        }
        ctx.request_repaint();
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    // ---- grep ----------------------------------------------------------------

    fn start_grep(&mut self) {
        if self.grep_root.is_none() {
            self.flash("Pick a folder to search in first.");
            return;
        }
        if self.grep_query.is_empty() {
            self.flash("Type something to search for.");
            return;
        }
        let req = GrepRequest {
            root: self.grep_root.clone().unwrap(),
            needle: self.grep_query.clone(),
            case_sensitive: self.grep_case,
            whole_word: self.grep_word,
        };
        self.grep_hits.clear();
        self.grep_status = "Searching…".to_string();
        self.grep_rx = Some(grep::spawn(req));
    }

    fn poll_grep(&mut self, ctx: &Context) {
        let Some(rx) = self.grep_rx.take() else {
            return;
        };
        // Existing implementation continues...
        // (place omitted for brevity)
        let mut keep = true;
        loop {
            match rx.try_recv() {
                Ok(GrepMsg::Hits(hits)) => {
                    if self.grep_hits.len() < MAX_HITS {
                        let room = MAX_HITS - self.grep_hits.len();
                        self.grep_hits.extend(hits.into_iter().take(room));
                    }
                    ctx.request_repaint();
                }
                Ok(GrepMsg::Done { truncated, files }) => {
                    let mut s = format!("{} hit(s) in {} file(s)", self.grep_hits.len(), files);
                    if truncated {
                        s.push_str(&format!(" (capped at {MAX_HITS})"));
                    }
                    self.grep_status = s;
                    keep = false;
                }
                Err(TryRecvError::Disconnected) => {
                    keep = false;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        if keep {
            self.grep_rx = Some(rx);
        }
    }

    fn poll_file_dialogs(&mut self, ctx: &Context) {
        // Open dialog result
        if let Some(rx) = self.dialog_open_rx.take() {
            match rx.try_recv() {
                Ok(paths) => {
                    self.dialog_open_rx = None;
                    if !paths.is_empty() {
                        self.open_paths(paths);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                }
                Err(TryRecvError::Empty) => self.dialog_open_rx = Some(rx),
                Err(TryRecvError::Disconnected) => {}
            }
        }
        // Save dialog result
        if let Some(rx) = self.dialog_save_rx.take() {
            match rx.try_recv() {
                Ok((idx, opt_path)) => {
                    self.dialog_save_rx = None;
                    if let Some(p) = opt_path {
                        let _ = self.tabs[idx].doc.save_as(&p);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                }
                Err(TryRecvError::Empty) => self.dialog_save_rx = Some(rx),
                Err(TryRecvError::Disconnected) => {}
            }
        }
    }

    fn goto_hit(&mut self, hit: &Hit) {
        let idx = match self
            .tabs
            .iter()
            .position(|t| t.doc.path == Some(hit.path.clone()))
        {
            Some(i) => i,
            None => {
                let doc = match Document::from_path(&hit.path) {
                    Ok(d) => d,
                    Err(_) => {
                        let mut d = Document::new();
                        d.path = Some(hit.path.clone());
                        d
                    }
                };
                self.tabs.push(Tab::new(doc));
                self.tabs.len() - 1
            }
        };
        self.active = idx;
        let tab = &mut self.tabs[idx];
        let line = hit.line.min(tab.doc.line_count().saturating_sub(1));
        let ls = tab.doc.line_start(line);
        let (_, le) = tab.doc.line_range(line);
        let col_byte = (ls + hit.col).min(tab.doc.text.len());
        let off = floor_char_boundary(&tab.doc.text, col_byte.min(le.max(ls)));
        let col_chars = tab.doc.text[ls..off].chars().count();
        tab.doc.cursor = tab.doc.offset_of_line_col(line, col_chars);
        tab.doc.anchor = None;
        tab.need_scroll_to_caret = true;
        tab.focus_editor = true;
    }

    fn goto_match(&mut self, forward: bool) {
        let idx = self.active;
        if idx >= self.tabs.len() {
            return;
        }
        {
            let tab = &mut self.tabs[idx];
            tab.find.refresh(&tab.doc);
        }
        {
            let f = &self.tabs[idx].find;
            if f.matches.is_empty() {
                let msg = if f.query.is_empty() {
                    "Type a search term first."
                } else {
                    "No matches."
                };
                self.flash(msg);
                return;
            }
        }
        {
            let f = &mut self.tabs[idx].find;
            let n = f.matches.len();
            f.current = Some(if forward {
                match f.current {
                    None => 0,
                    Some(c) => (c + 1) % n,
                }
            } else {
                match f.current {
                    None => n - 1,
                    Some(c) => {
                        if c == 0 {
                            n - 1
                        } else {
                            c - 1
                        }
                    }
                }
            });
        }
        {
            let cur = self.tabs[idx].find.current.unwrap();
            let r = self.tabs[idx].find.matches[cur].clone();
            let tab = &mut self.tabs[idx];
            tab.doc.anchor = Some(r.start);
            tab.doc.cursor = r.end;
            tab.need_scroll_to_caret = true;
        }
    }

    fn replace_current(&mut self) {
        let idx = self.active;
        if idx >= self.tabs.len() {
            return;
        }
        {
            let tab = &mut self.tabs[idx];
            tab.find.refresh(&tab.doc);
        }
        let r = match self.tabs[idx].find.current {
            Some(c) => self.tabs[idx].find.matches.get(c).cloned(),
            None => None,
        };
        let Some(r) = r else {
            self.flash("No current match — press Next first.");
            return;
        };
        let repl = self.tabs[idx].find.replacement.clone();
        let doc = &mut self.tabs[idx].doc;
        let new_cursor = r.start + repl.len();
        doc.begin_edit();
        doc.mark_edit(r.start);
        doc.text.replace_range(r, &repl);
        doc.cursor = floor_char_boundary(&doc.text, new_cursor);
        doc.anchor = None;
        doc.after_edit();
    }

    fn replace_all(&mut self) {
        let idx = self.active;
        if idx >= self.tabs.len() {
            return;
        }
        {
            let tab = &mut self.tabs[idx];
            tab.find.refresh(&tab.doc);
        }
        let matches = self.tabs[idx].find.matches.clone();
        if matches.is_empty() {
            self.flash("No matches.");
            return;
        }
        let repl = self.tabs[idx].find.replacement.clone();
        {
            let doc = &mut self.tabs[idx].doc;
            doc.begin_edit();
            if let Some(first) = matches.first() {
                doc.mark_edit(first.start);
            }
            for r in matches.iter().rev() {
                doc.text.replace_range(r.clone(), &repl);
            }
            doc.cursor = 0;
            doc.anchor = None;
            doc.after_edit();
        }
        self.tabs[idx].find.current = None;
    }

    // ---- keyboard ------------------------------------------------------------

    fn handle_app_keys(&mut self, ctx: &Context, events: &[Event]) {
        for ev in events {
            let Event::Key {
                key,
                modifiers,
                pressed: true,
                ..
            } = ev
            else {
                continue;
            };
            let sc = modifiers.ctrl || modifiers.mac_cmd;
            let shift = modifiers.shift;

            // Focus-independent keys.
            match key {
                Key::Escape => {
                    if self.ctx_menu_at.is_some() {
                        self.ctx_menu_at = None;
                    } else if self.pending_close.is_some() {
                        self.pending_close = None;
                    } else if let Some(t) = self.tabs.get_mut(self.active) {
                        t.find.open = false;
                        t.find.replace_open = false;
                    }
                }
                Key::F3 => self.goto_match(!shift),
                Key::S if sc => {
                    if shift {
                        self.save_active_as(ctx);
                    } else {
                        self.save_active();
                    }
                }
                Key::O if sc => self.open_dialog(ctx),
                Key::N if sc => self.new_tab(),
                Key::W if sc => {
                    if self.active < self.tabs.len() {
                        self.request_close(self.active);
                    }
                }
                Key::Q if sc => {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
                Key::F if sc => {
                    if shift {
                        self.grep_open = !self.grep_open;
                        if self.grep_open {
                            self.want_grep_focus = true;
                        }
                    } else {
                        self.open_find(false);
                    }
                }
                Key::H if sc => self.open_find(true),
                Key::G if sc => self.goto_match(!shift),
                Key::Z if sc => {
                    if self.editor_focused() {
                        if let Some(t) = self.tabs.get_mut(self.active) {
                            t.doc.undo();
                        }
                    }
                }
                Key::Y if sc => {
                    if self.editor_focused() {
                        if let Some(t) = self.tabs.get_mut(self.active) {
                            t.doc.redo();
                        }
                    }
                }
                Key::A if sc => {
                    if self.editor_focused() {
                        if let Some(t) = self.tabs.get_mut(self.active) {
                            t.doc.select_all();
                        }
                    }
                }
                Key::D if sc => {
                    if self.editor_focused() {
                        if let Some(t) = self.tabs.get_mut(self.active) {
                            duplicate_line(t);
                        }
                    }
                }
                Key::Tab if sc => {
                    let n = self.tabs.len();
                    if n > 1 {
                        let delta = if shift { -1i64 } else { 1i64 };
                        self.active = ((self.active as i64 + delta).rem_euclid(n as i64)) as usize;
                        if let Some(t) = self.tabs.get_mut(self.active) {
                            t.focus_editor = true;
                            // Touch this tab: it received a key event, so bump its usage timestamp.
                            t.last_used = Instant::now();
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn editor_keys(&mut self, idx: usize, ctx: &Context, events: &[Event], page_lines: usize) {
        if dbg_on() {
            for ev in events {
                match ev {
                    Event::Key {
                        key,
                        modifiers,
                        pressed,
                        ..
                    } => {
                        eprintln!(
                            "[dbg] key {:?} pressed={} mods={:?}",
                            key, pressed, modifiers
                        );
                    }
                    Event::Text(s) => eprintln!("[dbg] text {:?}", s),
                    Event::Paste(s) => eprintln!("[dbg] paste {:?}", s),
                    Event::WindowFocused(f) => eprintln!("[dbg] window focused {}", f),
                    _ => {}
                }
            }
        }
        if !self.tabs[idx].focus_editor {
            // Still touch this tab: focus was given but no input consumed.
            self.tabs[idx].last_used = Instant::now();
            return;
        }
        // Touch this tab: it received editor input, bump usage timestamp.
        self.tabs[idx].last_used = Instant::now();
        for ev in events {
            match ev {
                Event::Text(s) => {
                    let t = &mut self.tabs[idx];
                    t.doc.type_text(s);
                    t.need_scroll_to_caret = true;
                }
                Event::Paste(s) => {
                    let t = &mut self.tabs[idx];
                    t.doc.insert_str(s); // paste is its own undo group
                    t.need_scroll_to_caret = true;
                }
                Event::Copy => self.copy_clipboard(idx, ctx),
                Event::Cut => {
                    self.copy_clipboard(idx, ctx);
                    let t = &mut self.tabs[idx];
                    if t.doc.has_selection() {
                        t.doc.insert_str("");
                        t.need_scroll_to_caret = true;
                    }
                }
                Event::Key {
                    key,
                    modifiers,
                    pressed: true,
                    ..
                } => {
                    let word_jump = modifiers.ctrl || modifiers.mac_cmd;
                    let extend = modifiers.shift;
                    let t = &mut self.tabs[idx];
                    match key {
                        Key::ArrowLeft => move_h(&mut t.doc, true, word_jump, extend),
                        Key::ArrowRight => move_h(&mut t.doc, false, word_jump, extend),
                        Key::ArrowUp => move_v(&mut t.doc, -1, extend),
                        Key::ArrowDown => move_v(&mut t.doc, 1, extend),
                        Key::PageUp => move_v(&mut t.doc, -(page_lines as isize), extend),
                        Key::PageDown => move_v(&mut t.doc, page_lines as isize, extend),
                        Key::Home => home_end(&mut t.doc, true, word_jump, extend),
                        Key::End => home_end(&mut t.doc, false, word_jump, extend),
                        Key::Backspace => {
                            if word_jump {
                                t.doc.delete_word_back();
                            } else {
                                t.doc.delete_back();
                            }
                        }
                        Key::Delete => t.doc.delete_forward(),
                        Key::Enter => t.doc.insert_newline(),
                        Key::Tab if !word_jump => {
                            // Bare Tab indents the caret or selected lines; Shift+Tab
                            // dedents. Ctrl+Tab (word_jump) is handled by handle_app_keys
                            // for tab cycling and must not also indent.
                            let (la, lb) = selection_line_range(&t.doc);
                            if extend {
                                dedent_lines(t);
                            } else if la < lb {
                                indent_lines(t);
                            } else {
                                t.doc.type_text(INDENT);
                            }
                        }
                        _ => {}
                    }
                    t.need_scroll_to_caret = true;
                }
                _ => {}
            }
        }
    }

    /// Copy the selection — or the whole current line (incl. EOL) when there
    /// is none, Notepad++ style.
    fn copy_clipboard(&self, idx: usize, ctx: &Context) {
        let Some(t) = self.tabs.get(idx) else { return };
        let text = if t.doc.has_selection() {
            let (a, b) = t.doc.selection_range();
            t.doc.text[a..b].to_string()
        } else {
            let (l, _) = t.doc.line_col_of(t.doc.cursor);
            let ls = t.doc.line_start(l);
            let end = if l + 1 < t.doc.line_starts.len() {
                t.doc.line_starts[l + 1]
            } else {
                t.doc.text.len()
            };
            t.doc.text[ls..end].to_string()
        };
        ctx.copy_text(text);
    }

    // ---- frame ---------------------------------------------------------------

    pub fn update(&mut self, ctx: &Context) {
        // Files delegated by a second `rustpad` launch: open them into tabs
        // and focus/raise the window so it jumps to the front.
        let mut batches: Vec<Vec<PathBuf>> = Vec::new();
        if let Some(rx) = &self.ipc_rx {
            loop {
                match rx.try_recv() {
                    Ok(paths) => batches.push(paths),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => break,
                }
            }
        }
        let got_any = !batches.is_empty();
        for paths in batches {
            self.open_paths(paths);
        }
        if got_any {
            ctx.send_viewport_cmd(ViewportCommand::Focus);
            if let Some(t) = self.tabs.get_mut(self.active) {
                t.focus_editor = true;
            }
        }

        self.poll_grep(ctx);
        self.poll_file_dialogs(ctx);

        // Idle compaction sweep: tabs unused beyond `IDLE_COMPACT_SECS` (10 min)
        // get their highlight + row caches trimmed. Compacting the active tab is
        // safe because both caches rebuild lazily on demand; we skip it when
        // focused to avoid mid-interaction churn.
        let mut compacted_count = 0usize;
        for tab in self.tabs.iter_mut() {
            if tab.compacted {
                continue;
            }
            // Skip the active tab if the user is currently interacting with it.
            if tab.last_used.elapsed().as_secs() >= IDLE_COMPACT_SECS && !tab.focus_editor {
                let _ = mem::replace(&mut tab.compacted, true);
                // Trim the undo/redo snapshot histories too — they are the heaviest
                // per-tab memory (full text copies); 16 recent entries stay available.
                tab.doc.compact(16);
                tab.compact_caches();
                compacted_count += 1;
            }
        }
        if compacted_count > 0 {
            self.flash(format!("Compacted {compacted_count} idle tab(s)"));
        }

        // Flash message TTL: keep repainting while alive, drop when expired.
        let expired = match &self.flash {
            Some((_, at)) => at.elapsed().as_secs_f32() >= FLASH_SECS,
            None => false,
        };
        if expired {
            self.flash = None;
        } else if self.flash.is_some() {
            ctx.request_repaint();
        }

        let events = ctx.input(|i| i.raw.events.clone());

        // U1: mirror egui's focus into the active tab so bare-letter shortcuts
        // (F/H/G) stop firing whenever a chrome widget owns the keyboard.
        if let Some(id) = ctx.memory(|m| m.focus()) {
            if id != editor_id() {
                if let Some(t) = self.tabs.get_mut(self.active) {
                    if dbg_on() && t.focus_editor {
                        eprintln!("[dbg] U1 focus_editor true -> false mem={:?}", id);
                    }
                    t.focus_editor = false;
                }
            }
        }

        self.handle_app_keys(ctx, &events);

        // Chrome: menu bar + tab strip.
        TopBottomPanel::top(Id::new("rustpad.chrome")).show(ctx, |ui| {
            self.render_menu_bar(ui, ctx);
            ui.separator();
            self.render_tab_strip(ui);
        });

        // "Find in Files" side panel.
        if self.grep_open {
            SidePanel::right(Id::new("rustpad.grep_panel"))
                .resizable(true)
                .default_width(360.0)
                .show(ctx, |ui| {
                    self.render_grep_panel(ui, ctx);
                });
        }

        TopBottomPanel::bottom(Id::new("rustpad.status")).show(ctx, |ui| {
            self.render_status_bar(ui);
        });

        CentralPanel::default()
            .frame(Frame::none())
            .show(ctx, |ui| {
                self.render_find_strip(ui, ctx);
                self.render_editor(ui, ctx, &events);
            });

        // Unsaved-changes confirm dialog.
        if let Some(pidx) = self.pending_close.filter(|&i| i < self.tabs.len()) {
            self.render_confirm_window(ctx, pidx);
        }

        // Editor right-click menu (Cut / Copy / Paste / Select All).
        if let Some(pos) = self.ctx_menu_at {
            let mut act: Option<CtxAct> = None;
            let mut keep = true;
            Window::new("editor context menu")
                .open(&mut keep)
                // available_rect() excludes the menu/status bars; offset from its
                // top-left so the menu lands exactly on the screen-space pointer.
                .anchor(Align2::LEFT_TOP, pos - ctx.available_rect().left_top())
                .title_bar(false)
                .resizable(false)
                .collapsible(false)
                .show(ctx, |ui| {
                    ui.set_min_width(130.0);
                    if ui.selectable_label(false, "Cut").clicked() {
                        act = Some(CtxAct::Cut);
                    }
                    if ui.selectable_label(false, "Copy").clicked() {
                        act = Some(CtxAct::Copy);
                    }
                    if ui.selectable_label(false, "Paste").clicked() {
                        act = Some(CtxAct::Paste);
                    }
                    ui.separator();
                    if ui.selectable_label(false, "Select All").clicked() {
                        act = Some(CtxAct::SelectAll);
                    }
                });
            if act.is_some() || !keep {
                self.ctx_menu_at = None;
            }
            match act {
                None => {}
                Some(CtxAct::Cut) => {
                    let i = self.active;
                    if i < self.tabs.len() {
                        self.copy_clipboard(i, ctx);
                        if self.tabs[i].doc.has_selection() {
                            self.tabs[i].doc.insert_str("");
                            self.tabs[i].need_scroll_to_caret = true;
                        }
                    }
                }
                Some(CtxAct::Copy) => {
                    let i = self.active;
                    if i < self.tabs.len() {
                        self.copy_clipboard(i, ctx);
                    }
                }
                Some(CtxAct::Paste) => {
                    if let Some(text) = system_paste_text() {
                        if let Some(t) = self.tabs.get_mut(self.active) {
                            t.doc.insert_str(&text);
                            t.need_scroll_to_caret = true;
                        }
                    } else {
                        self.flash("Clipboard empty or unreadable");
                    }
                }
                Some(CtxAct::SelectAll) => {
                    if let Some(t) = self.tabs.get_mut(self.active) {
                        t.doc.select_all();
                        t.need_scroll_to_caret = true;
                    }
                }
            }
        }

        // Window title (only push a viewport command when it changes).
        let title = match self.tabs.get(self.active) {
            Some(t) if t.doc.dirty => format!("●{} — Rustpad", t.doc.display_name()),
            Some(t) => format!("{} — Rustpad", t.doc.display_name()),
            None => "Rustpad".to_string(),
        };
        if title != self.last_title {
            self.last_title = title.clone();
            ctx.send_viewport_cmd(ViewportCommand::Title(title));
        }
    }

    // ---- the editor widget ----------------------------------------------------

    fn render_editor(&mut self, ui: &mut Ui, ctx: &Context, events: &[Event]) {
        if self.active >= self.tabs.len() {
            return;
        }
        let idx = self.active;
        let font_id = FontId::new(FONT_SIZE, FontFamily::Monospace);

        // Character width probe (monospace: one galley of 64 × '0', once).
        let char_w = match self.char_w {
            Some(w) => w,
            None => {
                let mut job = LayoutJob::default();
                job.append(
                    &"0".repeat(64),
                    0.0,
                    TextFormat {
                        font_id: font_id.clone(),
                        ..Default::default()
                    },
                );
                let g = ui.painter().layout_job(job);
                let w = (g.size().x / 64.0).max(2.0);
                self.char_w = Some(w);
                w
            }
        };
        let line_h = ctx.fonts(|f| f.row_height(&font_id)).max(8.0);

        // Focus handshake: egui memory ↔ the tab's editor-focus flag.
        let mem_focus = ctx.memory(|m| m.focus());
        let before_fe = self.tabs[idx].focus_editor;
        if mem_focus == Some(editor_id()) {
            self.tabs[idx].focus_editor = true;
            ctx.memory_mut(|m| {
                m.set_focus_lock_filter(
                    editor_id(),
                    EventFilter {
                        tab: true,
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        escape: true,
                    },
                )
            });
        } else if mem_focus.is_none() && !self.tabs[idx].focus_editor {
            // Nothing claims focus and the caret belongs in the document
            // (e.g. right after Escape closed the find bar): reclaim it.
            self.tabs[idx].focus_editor = true;
            ctx.memory_mut(|m| m.request_focus(editor_id()));
        } else {
            // If focus is None (window lost focus) or is on another widget,
            // the editor no longer has focus.
            self.tabs[idx].focus_editor = false;
        }
        if before_fe != self.tabs[idx].focus_editor && dbg_on() {
            eprintln!(
                "[dbg] focus_editor {} -> {} mem_focus={:?}",
                before_fe, self.tabs[idx].focus_editor, mem_focus
            );
        }

        // Geometry.
        let avail = ui.available_size().max(Vec2::new(1.0, 1.0));
        let rect = Rect::from_min_size(ui.cursor().min, avail);
        let sb_rect = Rect::from_min_max(
            Pos2::new(rect.right() - SCROLLBAR_W, rect.top()),
            Pos2::new(rect.right(), rect.bottom()),
        );

        let n_lines = self.tabs[idx].doc.line_count();
        let max_chars = self.tabs[idx].widest_line_chars();
        let digits = n_lines.to_string().len();
        let gutter_w = digits as f32 * char_w + 2.0 * GUTTER_PAD_X;
        let text_view_w = (rect.width() - gutter_w - SCROLLBAR_W).max(8.0);
        // Word wrap: rows rebuild only when the doc version, the per-row char
        // budget, or the toggle changes — resizing re-wraps, idle frames don't.
        let wrap = self.word_wrap;
        let limit = ((text_view_w / char_w).floor() as usize).max(1);
        self.tabs[idx].ensure_rows(wrap, limit);
        let n_rows = self.tabs[idx].rows.len();
        let content_h = n_rows as f32 * line_h;
        // Wrapped rows never exceed the viewport width: h-scroll parks at 0.
        let x_scroll_max = if wrap {
            0.0
        } else {
            ((max_chars as f32 * char_w) - text_view_w).max(0.0)
        };
        let y_scroll_max = (content_h - rect.height()).max(0.0);
        {
            let t = &mut self.tabs[idx];
            t.scroll_x = t.scroll_x.clamp(0.0, x_scroll_max);
            t.scroll_y = t.scroll_y.clamp(0.0, y_scroll_max);
        }

        // Mouse: caret placement / selection (gutter stays fixed; text scrolls).
        let resp = ui.interact(rect, editor_id(), Sense::click_and_drag());
        let press_edge = ctx.input(|i| i.pointer.button_pressed(PointerButton::Primary));
        let press_edge_r = ctx.input(|i| i.pointer.button_pressed(PointerButton::Secondary));
        let mut want_focus = false;
        if let Some(pointer) = resp.interact_pointer_pos() {
            let over = rect.contains(pointer) && !sb_rect.contains(pointer);
            // Right-click opens (or moves) the context menu; any left press
            // dismisses it.
            if over && press_edge_r {
                self.ctx_menu_at = Some(pointer);
            } else if over && press_edge {
                self.ctx_menu_at = None;
            }
            if over
                && (press_edge || resp.dragged() || resp.double_clicked() || resp.triple_clicked())
            {
                let (scroll_x, scroll_y) = {
                    let t = &self.tabs[idx];
                    (t.scroll_x, t.scroll_y)
                };
                let (line, off) = pixel_to_offset(
                    &self.tabs[idx].doc,
                    &self.tabs[idx].rows,
                    pointer,
                    rect,
                    scroll_x,
                    scroll_y,
                    line_h,
                    char_w,
                    gutter_w,
                );
                let shift_mod = ctx.input(|i| i.modifiers.shift);
                let t = &mut self.tabs[idx];
                if resp.triple_clicked() {
                    let (ls, le) = t.doc.line_range(line);
                    t.doc.anchor = Some(ls);
                    t.doc.cursor = le;
                } else if resp.double_clicked() {
                    match t.doc.word_range(off) {
                        Some((a, b)) => {
                            t.doc.anchor = Some(a);
                            t.doc.cursor = b;
                        }
                        None => move_caret(&mut t.doc, off, false),
                    }
                } else if resp.dragged() {
                    // Drag always extends from wherever the press anchored.
                    move_caret(&mut t.doc, off, true);
                } else if shift_mod {
                    let prev = t.doc.cursor;
                    t.doc.anchor = Some(t.doc.anchor.unwrap_or(prev));
                    move_caret(&mut t.doc, off, true);
                } else {
                    move_caret(&mut t.doc, off, false);
                }
                want_focus = true;
            }
        }
        if want_focus {
            self.tabs[idx].focus_editor = true;
            ctx.memory_mut(|m| m.request_focus(editor_id()));
        }

        // Wheel scroll (hover or mid-drag), consumed so nothing else sees it.
        // Clamp immediately: an overshoot frame painted at the document edges
        // is what made scrolling "bounce" there before snapping back.
        let wheel_ok = resp.hovered() || resp.is_pointer_button_down_on();
        if wheel_ok {
            let d = ctx.input(|i| i.raw_scroll_delta);
            if d != Vec2::ZERO {
                let t = &mut self.tabs[idx];
                t.scroll_y = (t.scroll_y - d.y).clamp(0.0, y_scroll_max);
                t.scroll_x = (t.scroll_x - d.x).clamp(0.0, x_scroll_max);
                ctx.input_mut(|i| i.raw_scroll_delta = Vec2::ZERO);
            }
        }

        // Keyboard into the document.
        let page_lines = ((rect.height() / line_h).floor() as usize).max(1);
        self.editor_keys(idx, ctx, events, page_lines);

        // Keys above may have shrunk or reflowed lines: refresh the visual-row
        // cache before the caret fixup and paint read it (stale rows would
        // slice out of bounds — e.g. backspacing across a wrap segment).
        self.tabs[idx].ensure_rows(wrap, limit);

        // Caret-visibility fixup after any edit / jump.
        if self.tabs[idx].need_scroll_to_caret {
            let t = &mut self.tabs[idx];
            // The caret lives on a visual row: resolve which row's segment
            // contains it (rows tile their line, so this always resolves).
            let cur_line = t.doc.line_col_of(t.doc.cursor).0;
            let rel = t.doc.cursor.saturating_sub(t.doc.line_start(cur_line));
            let row_idx = row_index_of(&t.rows, cur_line, rel)
                .unwrap_or(0)
                .min(t.rows.len().saturating_sub(1));
            let top = row_idx as f32 * line_h;
            let bot = top + line_h;
            if top < t.scroll_y {
                t.scroll_y = top;
            } else if bot > t.scroll_y + rect.height() {
                t.scroll_y = bot - rect.height();
            }
            // Horizontal fixup only matters without wrap: wrapped rows fit by
            // construction (and scroll_x is pinned to 0 while wrapping).
            if !wrap {
                let cls = t.doc.line_start(cur_line);
                let caret_col = t.doc.text[cls..t.doc.cursor].chars().count() as f32 * char_w;
                if caret_col - t.scroll_x < 8.0 {
                    t.scroll_x = (caret_col - 8.0).max(0.0);
                } else if caret_col - t.scroll_x > text_view_w - 8.0 {
                    t.scroll_x = caret_col - text_view_w + 8.0;
                }
            }
            t.scroll_x = t.scroll_x.clamp(0.0, x_scroll_max);
            t.scroll_y = t.scroll_y.clamp(0.0, y_scroll_max);
            t.need_scroll_to_caret = false;
        }

        // Model sync: syntax highlight + find matches (version-cached).
        {
            let t = &mut self.tabs[idx];
            let lang = Lang::from_path(&t.doc.path);
            t.hl.ensure(lang, &t.doc, t.doc.edit_version);
            t.find.refresh(&t.doc);
        }

        // Snapshot the focus flag as a plain bool: later blocks take &mut.
        let focused_now = self.tabs[idx].focus_editor;

        {
            // ---- paint (scoped so the immutable borrow dies before scrollbar) --
            let tab = &self.tabs[idx];
            let style = ctx.style();
            let bg_color = style.visuals.extreme_bg_color;
            let sel_color = style.visuals.selection.bg_fill;
            let scroll_x = tab.scroll_x;
            let scroll_y = tab.scroll_y;

            let rows = &tab.rows;
            let n_rows_p = rows.len().max(1);
            let first_row = ((scroll_y / line_h).floor().max(0.0) as usize).min(n_rows_p - 1);
            let last_row = ((((scroll_y + rect.height()) / line_h).ceil() as usize)
                .saturating_sub(1))
            .min(n_rows_p - 1)
            .max(first_row);
            let cur_line = tab.doc.line_col_of(tab.doc.cursor).0;
            let has_sel = tab.doc.has_selection();
            let (sel_a, sel_b) = tab.doc.selection_range();

            // Bucket find matches per visible row: (start, end, is_current) as
            // absolute byte offsets; painting clips them to each row's segment.
            let mut buckets: Vec<Vec<(usize, usize, bool)>> =
                vec![Vec::new(); last_row - first_row + 1];
            if !tab.find.matches.is_empty() {
                for (mi, r) in tab.find.matches.iter().enumerate() {
                    let line = tab.doc.line_col_of(r.start).0;
                    let rel = r.start - tab.doc.line_start(line);
                    if let Some(ri) = row_index_of(rows, line, rel) {
                        if ri >= first_row && ri <= last_row {
                            buckets[ri - first_row].push((
                                r.start,
                                r.end,
                                tab.find.current == Some(mi),
                            ));
                        }
                    }
                }
            }

            let painter = ui.painter();
            painter.rect_filled(rect, 0.0, bg_color);

            // Current-line background: every visual row of the caret's doc line.
            for ri in first_row..=last_row {
                if rows[ri].line == cur_line {
                    let cy = rect.top() + ri as f32 * line_h - scroll_y;
                    painter.rect_filled(
                        Rect::from_min_max(
                            Pos2::new(rect.left(), cy),
                            Pos2::new(rect.right(), cy + line_h),
                        ),
                        0.0,
                        CUR_LINE_BG,
                    );
                }
            }

            // Text layer is clipped so it can never paint over gutter/scrollbar.
            let text_clip = Rect::from_min_max(
                Pos2::new(rect.left() + gutter_w, rect.top()),
                Pos2::new(sb_rect.left(), rect.bottom()),
            );
            let clipped = painter.with_clip_rect(text_clip);

            // Line separators (View → Line Separators): a faint rule at the
            // bottom of each doc line so the eye tracks real new-lines; soft-wrapped
            // continuations get no rule. Drawn here, before the text loop, so
            // selection bands layer over them; blank lines get rules too because
            // this runs as its own loop.
            if self.line_separators {
                for ri in first_row..=last_row {
                    let ends_line = match rows.get(ri + 1) {
                        Some(next) => next.line != rows[ri].line,
                        None => true, // last row of the document
                    };
                    if !ends_line {
                        continue; // wrap continuation: no rule through it
                    }
                    let yb = rect.top() + (ri + 1) as f32 * line_h - scroll_y;
                    clipped.line_segment(
                        [
                            Pos2::new(text_clip.left(), yb),
                            Pos2::new(text_clip.right(), yb),
                        ],
                        egui::Stroke::new(1.0_f32, SEPARATOR),
                    );
                }
            }

            let text_x0 = rect.left() + gutter_w - scroll_x;
            let plain = TextFormat {
                font_id: font_id.clone(),
                color: FG,
                ..Default::default()
            };
            let hidden_on = self.show_hidden;
            let doc_ends_nl = tab.doc.text.ends_with('\n');
            let hidden_fmt = TextFormat {
                font_id: font_id.clone(),
                color: HIDDEN_FG,
                ..Default::default()
            };
            let hidden_ref: Option<&TextFormat> = if hidden_on { Some(&hidden_fmt) } else { None };

            let mut y = rect.top() + first_row as f32 * line_h - scroll_y;
            for (ri, row) in rows[first_row..=last_row].iter().enumerate() {
                let y_top = y;
                y += line_h;
                let bucket = &buckets[ri];
                let (ls, le) = tab.doc.line_range(row.line);
                let seg_s = ls + row.s;
                let seg_e = (ls + row.e).min(le);
                let line_text = tab.doc.line_text(row.line);

                // Selection band for this segment (extends one column past the EOL
                // when the selection continues onto the next doc line). Wrapped
                // segments tile their line, so bands on consecutive rows join up.
                let mut sel_x: Option<(f32, f32)> = None;
                if has_sel {
                    let band_a = sel_a.max(seg_s);
                    let band_b = sel_b.min(seg_e);
                    let through = sel_a < seg_s && sel_b > seg_e; // segment fully passed through
                    if band_b > band_a || through {
                        let c_a = tab.doc.text[seg_s..band_a].chars().count() as f32;
                        let mut c_b = tab.doc.text[seg_s..band_b].chars().count() as f32;
                        if row.e == le - ls && sel_b > seg_e {
                            c_b += 1.0; // last segment + selection continues: cover the EOL column
                        }
                        let x0 = text_x0 + c_a * char_w;
                        let mut x1 = text_x0 + c_b * char_w;
                        if through && x1 <= x0 {
                            x1 = x0 + char_w; // block band on a passed-through segment
                        }
                        sel_x = Some((x0, x1));
                    }
                }

                // EOL marker on the final segment of a doc line whose newline
                // really exists (not on an unterminated last line).
                let eol_marker =
                    hidden_on && row.e == le - ls && (doc_ends_nl || row.line + 1 < n_lines);

                if line_text[row.s..row.e].is_empty()
                    && bucket.is_empty()
                    && sel_x.is_none()
                    && !eol_marker
                {
                    continue;
                }

                if let Some((x0, x1)) = sel_x {
                    clipped.rect_filled(
                        Rect::from_min_max(Pos2::new(x0, y_top), Pos2::new(x1, y_top + line_h)),
                        0.0,
                        sel_color,
                    );
                }
                for &(s, e, is_cur) in bucket.iter() {
                    let ms = s.max(seg_s);
                    let me = e.min(seg_e);
                    if ms >= me {
                        continue; // match starts/ends outside this segment
                    }
                    let c_s = tab.doc.text[seg_s..ms].chars().count() as f32;
                    let c_e = tab.doc.text[seg_s..me].chars().count() as f32;
                    clipped.rect_filled(
                        Rect::from_min_max(
                            Pos2::new(text_x0 + c_s * char_w, y_top),
                            Pos2::new(
                                (text_x0 + c_e * char_w).max(text_x0 + c_s * char_w + 1.0),
                                y_top + line_h,
                            ),
                        ),
                        0.0,
                        if is_cur { find_cur_bg() } else { find_bg() },
                    );
                }

                if !line_text[row.s..row.e].is_empty() || eol_marker {
                    let mut job = LayoutJob::default();
                    let mut last = row.s; // write cursor in line-local bytes
                    for (r, kind) in tab.hl.spans(row.line).iter() {
                        let a = r.start.max(row.s);
                        let b = r.end.min(row.e);
                        if a >= b || a < last {
                            continue; // outside this segment / overlap guard
                        }
                        if a > last {
                            append_text(&mut job, &line_text[last..a], &plain, hidden_ref);
                        }
                        let mut fmt = plain.clone();
                        fmt.color = kind_color(*kind);
                        append_text(&mut job, &line_text[a..b], &fmt, hidden_ref);
                        last = b;
                    }
                    if last < row.e {
                        append_text(&mut job, &line_text[last..row.e], &plain, hidden_ref);
                    }
                    if eol_marker {
                        job.append("¶", 0.0, hidden_fmt.clone());
                    }
                    let g = clipped.layout_job(job);
                    let gy = y_top + (line_h - g.size().y).max(0.0) * 0.5;
                    clipped.galley(Pos2::new(text_x0, gy), g, FG);
                }
            }

            // Caret: blinking 1.5 px bar at the clamped cursor column.
            let blink_on = {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs_f32())
                    .unwrap_or(0.0);
                now % 1.2 < 0.6
            };
            if focused_now && blink_on {
                // The caret sits on a visual row: resolve it through the cache.
                let caret_pos = {
                    let (cl, _) = tab.doc.line_col_of(tab.doc.cursor);
                    let (cls, cle) = tab.doc.line_range(cl);
                    let rel = tab.doc.cursor.clamp(cls, cle).saturating_sub(cls);
                    row_index_of(rows, cl, rel).map(|ri| {
                        let r = &rows[ri];
                        let seg_s = cls + r.s;
                        let seg_e = (cls + r.e).min(cle);
                        let at = (cls + rel).clamp(seg_s, seg_e);
                        (ri, tab.doc.text[seg_s..at].chars().count() as f32)
                    })
                };
                if let Some((ri, col)) = caret_pos {
                    if ri >= first_row && ri <= last_row {
                        let cx = text_x0 + col * char_w;
                        let cy = rect.top() + ri as f32 * line_h - scroll_y;
                        clipped.rect_filled(
                            Rect::from_min_size(
                                Pos2::new(cx, cy + line_h * 0.12),
                                Vec2::new(1.5, line_h * 0.76),
                            ),
                            0.0,
                            CARET_COLOR,
                        );
                    }
                }
            }

            // Gutter: separator line + right-aligned line numbers.
            let sep_x = rect.left() + gutter_w;
            painter.rect_filled(
                Rect::from_min_max(
                    Pos2::new(sep_x, rect.top()),
                    Pos2::new(sep_x + 1.0, rect.bottom()),
                ),
                0.0,
                SEPARATOR,
            );
            let mut gy = rect.top() - scroll_y + first_row as f32 * line_h;
            for row in rows[first_row..=last_row].iter() {
                let cy = gy + line_h * 0.5;
                gy += line_h;
                // Only the first visual row of a doc line carries its number.
                if row.s == 0 {
                    let color = if row.line == cur_line {
                        GUTTER_CUR_FG
                    } else {
                        GUTTER_FG
                    };
                    painter.text(
                        Pos2::new(rect.left() + gutter_w - GUTTER_PAD_X, cy),
                        Align2::RIGHT_CENTER,
                        (row.line + 1).to_string(),
                        font_id.clone(),
                        color,
                    );
                }
            }
        }

        // Vertical scrollbar.
        {
            let sb_resp = ui.interact(sb_rect, v_scrollbar_id(), Sense::click_and_drag());
            if content_h > rect.height() {
                if sb_resp.clicked() || sb_resp.dragged() {
                    if let Some(pp) = ctx.input(|i| i.pointer.latest_pos()) {
                        let frac = ((pp.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
                        self.tabs[idx].scroll_y = (frac * content_h).clamp(0.0, y_scroll_max);
                    }
                }
                // clamp panics when min > max: keep the 28px floor only when there's room.
                let thumb_floor = 28.0_f32.min(rect.height());
                let thumb_h =
                    ((rect.height() * rect.height()) / content_h).clamp(thumb_floor, rect.height());
                let frac = if y_scroll_max > 0.0 {
                    self.tabs[idx].scroll_y / y_scroll_max
                } else {
                    0.0
                };
                let thumb_y = rect.top() + frac * (rect.height() - thumb_h);
                let tr = Rect::from_min_max(
                    Pos2::new(sb_rect.left() + 3.0, thumb_y),
                    Pos2::new(
                        sb_rect.right() - 3.0,
                        (thumb_y + thumb_h).min(rect.bottom()),
                    ),
                );
                ui.painter().rect_filled(tr, 3.0, SB_THUMB);
            }
        }

        // Keep repainting while the editor owns focus (caret blink, live state).
        if focused_now {
            ctx.request_repaint();
        }
    }

    // ---- find / replace strip -------------------------------------------------

    fn render_find_strip(&mut self, ui: &mut Ui, ctx: &Context) {
        let idx = self.active;
        if idx >= self.tabs.len() {
            return;
        }
        if !self.tabs[idx].find.open && !self.tabs[idx].find.replace_open {
            return;
        }
        {
            let t = &mut self.tabs[idx];
            t.find.refresh(&t.doc);
        }

        // Actions are collected in the closures and applied after them (the
        // TextEdit holds a &mut into the tab while buttons decide).
        let want_focus = mem::take(&mut self.want_find_focus);
        let mut act_prev = false;
        let mut act_next = false;
        let mut act_toggle_replace = false;
        let mut act_close = false;
        let mut act_replace_one = false;
        let mut act_replace_all = false;

        ui.horizontal(|ui| {
            let out = TextEdit::singleline(&mut self.tabs[idx].find.query)
                .id(Id::new("rustpad.find.query"))
                .desired_width(240.0)
                .hint_text("Find what…")
                .show(ui);
            let resp = out.response;
            if resp.clicked() && self.tabs[idx].focus_editor {
                self.tabs[idx].focus_editor = false;
            }
            // Enter in the query box: prev (Shift) / next. Detect via focus +
            // key state so it works whether or not egui drops focus on Enter.
            let enter =
                (resp.has_focus() || resp.lost_focus()) && ctx.input(|i| i.key_pressed(Key::Enter));

            let f = &self.tabs[idx].find;
            let n = f.matches.len();
            let count = if f.query.is_empty() {
                String::new()
            } else if n == 0 {
                "No matches".to_string()
            } else {
                match f.current {
                    Some(c) => format!("{} of {}", c + 1, n),
                    None => format!("{n} matches"),
                }
            };
            ui.label(RichText::new(count).weak());

            ui.checkbox(&mut self.tabs[idx].find.case, "Aa");
            ui.checkbox(&mut self.tabs[idx].find.word, "W");

            if ui.button("Prev").clicked() {
                act_prev = true;
            }
            if ui.button("Next").clicked() {
                act_next = true;
            }
            let toggle_label = if self.tabs[idx].find.replace_open {
                "Hide Replace"
            } else {
                "Replace"
            };
            if ui.button(toggle_label).clicked() {
                act_toggle_replace = true;
            }
            if ui.button("✕").clicked() {
                act_close = true;
            }

            if enter {
                let shift = ctx.input(|i| i.modifiers.shift);
                if shift {
                    act_prev = true;
                } else {
                    act_next = true;
                }
            }
        });

        if self.tabs[idx].find.replace_open {
            ui.horizontal(|ui| {
                TextEdit::singleline(&mut self.tabs[idx].find.replacement)
                    .id(Id::new("rustpad.find.replace"))
                    .desired_width(240.0)
                    .hint_text("Replace with…")
                    .show(ui);
                if ui.button("Replace").clicked() {
                    act_replace_one = true;
                }
                if ui.button("Replace All").clicked() {
                    act_replace_all = true;
                }
            });
        }

        // Apply.
        if want_focus {
            ctx.memory_mut(|m| m.request_focus(Id::new("rustpad.find.query")));
        }
        if act_close {
            let t = &mut self.tabs[idx];
            t.find.open = false;
            t.find.replace_open = false;
            self.tabs[idx].focus_editor = true;
            ctx.memory_mut(|m| m.request_focus(editor_id()));
        }
        if act_toggle_replace {
            let t = &mut self.tabs[idx];
            t.find.replace_open = !t.find.replace_open;
        }
        if act_next {
            self.goto_match(true);
        }
        if act_prev {
            self.goto_match(false);
        }
        if act_replace_one {
            self.replace_current();
        }
        if act_replace_all {
            self.replace_all();
        }
        ui.separator();
    }

    // ---- menu bar -------------------------------------------------------------

    fn render_menu_bar(&mut self, ui: &mut Ui, ctx: &Context) {
        let mut act: Option<MenuAct> = None;

        ui.horizontal(|ui| {
            ui.menu_button("File", |ui| {
                if menu_action(ui, ctx, "Open…", Some((Key::O, Modifiers::CTRL))) {
                    act = Some(MenuAct::Open);
                    ui.close_menu();
                }
                if menu_action(ui, ctx, "New", Some((Key::N, Modifiers::CTRL))) {
                    act = Some(MenuAct::New);
                    ui.close_menu();
                }
                if menu_action(ui, ctx, "Save", Some((Key::S, Modifiers::CTRL))) {
                    act = Some(MenuAct::Save);
                    ui.close_menu();
                }
                if menu_action(
                    ui,
                    ctx,
                    "Save As…",
                    Some((
                        Key::S,
                        Modifiers {
                            shift: true,
                            ..Modifiers::CTRL
                        },
                    )),
                ) {
                    act = Some(MenuAct::SaveAs);
                    ui.close_menu();
                }
                ui.separator();
                if menu_action(ui, ctx, "Close Tab", Some((Key::W, Modifiers::CTRL))) {
                    act = Some(MenuAct::CloseTab);
                    ui.close_menu();
                }
                if menu_action(ui, ctx, "Quit", Some((Key::Q, Modifiers::CTRL))) {
                    act = Some(MenuAct::Quit);
                    ui.close_menu();
                }
            });

            ui.menu_button("Edit", |ui| {
                if menu_action(ui, ctx, "Undo", Some((Key::Z, Modifiers::CTRL))) {
                    act = Some(MenuAct::Undo);
                    ui.close_menu();
                }
                if menu_action(ui, ctx, "Redo", Some((Key::Y, Modifiers::CTRL))) {
                    act = Some(MenuAct::Redo);
                    ui.close_menu();
                }
                ui.separator();
                if menu_action(ui, ctx, "Select All", Some((Key::A, Modifiers::CTRL))) {
                    act = Some(MenuAct::SelectAll);
                    ui.close_menu();
                }
                if menu_action(ui, ctx, "Duplicate Line", Some((Key::D, Modifiers::CTRL))) {
                    act = Some(MenuAct::Duplicate);
                    ui.close_menu();
                }
            });

            ui.menu_button("Search", |ui| {
                if menu_action(ui, ctx, "Find…", Some((Key::F, Modifiers::CTRL))) {
                    act = Some(MenuAct::Find);
                    ui.close_menu();
                }
                if menu_action(ui, ctx, "Replace…", Some((Key::H, Modifiers::CTRL))) {
                    act = Some(MenuAct::Replace);
                    ui.close_menu();
                }
                if menu_action(
                    ui,
                    ctx,
                    "Find in Files",
                    Some((
                        Key::F,
                        Modifiers {
                            shift: true,
                            ..Modifiers::CTRL
                        },
                    )),
                ) {
                    act = Some(MenuAct::Grep);
                    ui.close_menu();
                }
                ui.separator();
                if menu_action(ui, ctx, "Next Match", Some((Key::F3, Modifiers::NONE))) {
                    act = Some(MenuAct::NextMatch);
                    ui.close_menu();
                }
                if menu_action(
                    ui,
                    ctx,
                    "Previous Match",
                    Some((
                        Key::F3,
                        Modifiers {
                            shift: true,
                            ..Modifiers::NONE
                        },
                    )),
                ) {
                    act = Some(MenuAct::PrevMatch);
                    ui.close_menu();
                }
            });

            // View menu: the toggles keep their menu open so they can be
            // flipped repeatedly; Encoding closes on choice.
            let wrap_on = self.word_wrap;
            let hidden_menu_on = self.show_hidden;
            let sep_menu_on = self.line_separators;
            ui.menu_button("View", |ui| {
                if ui.selectable_label(wrap_on, "Word Wrap").clicked() {
                    act = Some(MenuAct::ToggleWrap);
                }
                if ui
                    .selectable_label(hidden_menu_on, "Hidden Characters")
                    .clicked()
                {
                    act = Some(MenuAct::ToggleHidden);
                }
                if ui
                    .selectable_label(sep_menu_on, "Line Separators")
                    .clicked()
                {
                    act = Some(MenuAct::ToggleSeparators);
                }
            });

            let cur_enc = match self.tabs.get(self.active) {
                Some(t) => t.doc.encoding,
                None => Encoding::Utf8,
            };
            ui.menu_button("Encoding", |ui| {
                for e in [
                    Encoding::Utf8,
                    Encoding::Ansi,
                    Encoding::Utf16Le,
                    Encoding::Utf16Be,
                ] {
                    if ui.selectable_label(cur_enc == e, e.label()).clicked() {
                        act = Some(MenuAct::SetEncoding(e));
                        ui.close_menu();
                    }
                }
            });
        });

        // Apply.
        match act {
            None => {}
            Some(MenuAct::Open) => self.open_dialog(ctx),
            Some(MenuAct::New) => self.new_tab(),
            Some(MenuAct::Save) => self.save_active(),
            Some(MenuAct::SaveAs) => self.save_active_as(ctx),
            Some(MenuAct::CloseTab) => {
                if self.active < self.tabs.len() {
                    self.request_close(self.active);
                }
            }
            Some(MenuAct::Quit) => ctx.send_viewport_cmd(ViewportCommand::Close),
            Some(MenuAct::Undo) => {
                if let Some(t) = self.tabs.get_mut(self.active) {
                    t.doc.undo();
                }
            }
            Some(MenuAct::Redo) => {
                if let Some(t) = self.tabs.get_mut(self.active) {
                    t.doc.redo();
                }
            }
            Some(MenuAct::SelectAll) => {
                if let Some(t) = self.tabs.get_mut(self.active) {
                    t.doc.select_all();
                }
            }
            Some(MenuAct::Duplicate) => {
                if let Some(t) = self.tabs.get_mut(self.active) {
                    duplicate_line(t);
                }
            }
            Some(MenuAct::Find) => self.open_find(false),
            Some(MenuAct::Replace) => self.open_find(true),
            Some(MenuAct::Grep) => {
                self.grep_open = true;
                self.want_grep_focus = true;
            }
            Some(MenuAct::NextMatch) => self.goto_match(true),
            Some(MenuAct::PrevMatch) => self.goto_match(false),
            Some(MenuAct::ToggleWrap) => {
                self.word_wrap = !self.word_wrap;
                let state = if self.word_wrap { "on" } else { "off" };
                self.flash(format!("Word wrap {state}"));
                self.persist_view();
            }
            Some(MenuAct::ToggleHidden) => {
                self.show_hidden = !self.show_hidden;
                let state = if self.show_hidden { "on" } else { "off" };
                self.flash(format!("Hidden characters {state}"));
                self.persist_view();
            }
            Some(MenuAct::ToggleSeparators) => {
                self.line_separators = !self.line_separators;
                let state = if self.line_separators { "on" } else { "off" };
                self.flash(format!("Line separators {state}"));
                self.persist_view();
            }
            Some(MenuAct::SetEncoding(e)) => {
                // Compute first: `t` below borrows tabs mutably and flash() borrows self.
                let lossy = self
                    .tabs
                    .get(self.active)
                    .map(|t| count_lossy(&t.doc.text, e))
                    .unwrap_or(0);
                if let Some(t) = self.tabs.get_mut(self.active) {
                    t.doc.encoding = e;
                    t.doc.dirty = true;
                }
                if lossy > 0 {
                    self.flash(format!(
                        "Save as {} — {} characters will become '?'",
                        e.short_label(),
                        lossy
                    ));
                } else {
                    self.flash(format!("Save as {}", e.label()));
                }
            }
        }
    }

    // ---- tab strip -------------------------------------------------------------

    fn render_tab_strip(&mut self, ui: &mut Ui) {
        // Snapshot metadata first: closures below must not borrow the tabs.
        let metas: Vec<(String, bool, Option<PathBuf>)> = self
            .tabs
            .iter()
            .map(|t| (t.doc.display_name(), t.doc.dirty, t.doc.path.clone()))
            .collect();
        let active = self.active;
        let mut act_activate: Option<usize> = None;
        let mut act_close: Option<usize> = None;
        let mut act_new = false;

        ui.horizontal(|ui| {
            for (i, (name, dirty, path)) in metas.iter().enumerate() {
                let label = if *dirty {
                    format!("{name} ●")
                } else {
                    name.clone()
                };
                let resp = ui
                    .push_id(i, |ui| {
                        let mut r = ui.selectable_label(i == active, label.clone());
                        if let Some(p) = path {
                            r = r.on_hover_text(p.display().to_string());
                        }
                        r
                    })
                    .inner;
                // egui's clicked() is primary-only, so middle-click needs
                // its own branch or it never fires.
                if resp.clicked_by(PointerButton::Middle) {
                    act_close = Some(i);
                } else if resp.clicked() {
                    act_activate = Some(i);
                }
            }
            if ui.button("+").clicked() {
                act_new = true;
            }
        });

        if let Some(i) = act_close {
            self.request_close(i);
        } else if let Some(i) = act_activate {
            self.active = i;
            if let Some(t) = self.tabs.get_mut(i) {
                t.focus_editor = true;
                // Touch this tab: it was activated, bump usage timestamp.
                t.last_used = Instant::now();
            }
        }
        if act_new {
            self.new_tab();
        }
    }

    // ---- "find in files" side panel --------------------------------------------

    fn render_grep_panel(&mut self, ui: &mut Ui, ctx: &Context) {
        // Header: title left, close button far right.
        ui.horizontal(|ui| {
            ui.strong("Find in Files");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.small_button("✕").clicked() {
                    self.grep_open = false;
                }
            });
        });

        // Folder picker + current root.
        ui.horizontal(|ui| {
            if ui
                .button("📁")
                .on_hover_text("Pick a folder to search in")
                .clicked()
            {
                let t0 = Instant::now();
                let picked_dir = rfd::FileDialog::new().pick_folder();
                eprintln!(
                    "[rustpad] folder dialog took {:.2}s",
                    t0.elapsed().as_secs_f32()
                );
                if let Some(dir) = picked_dir {
                    self.grep_root = Some(dir);
                    if !self.grep_query.is_empty() {
                        self.start_grep(); // auto-run when a query is already there
                    }
                }
            }
            match &self.grep_root {
                None => {
                    ui.label(RichText::new("no folder").weak());
                }
                Some(p) => {
                    let s = p.display().to_string();
                    ui.label(RichText::new(tail_truncate(&s, 40)).weak())
                        .on_hover_text(s);
                }
            }
        });

        // Query + search.
        let want_focus = mem::take(&mut self.want_grep_focus);
        let mut act_search = false;
        let mut q_enter = false;
        let mut q_clicked = false;
        ui.horizontal(|ui| {
            let out = TextEdit::singleline(&mut self.grep_query)
                .id(Id::new("rustpad.grep.query"))
                .desired_width(f32::INFINITY)
                .hint_text("Search…")
                .show(ui);
            let resp = out.response;
            if (resp.has_focus() || resp.lost_focus()) && ctx.input(|i| i.key_pressed(Key::Enter)) {
                q_enter = true;
            }
            if resp.clicked() {
                q_clicked = true;
            }
            if ui.button("Search").clicked() {
                act_search = true;
            }
        });
        if want_focus || q_clicked {
            // The panel owns the keyboard from here on.
            if let Some(t) = self.tabs.get_mut(self.active) {
                t.focus_editor = false;
            }
            ctx.memory_mut(|m| m.request_focus(Id::new("rustpad.grep.query")));
        }
        if act_search || q_enter {
            self.start_grep();
        }

        // Options — changing either reruns an existing search immediately.
        let prev_case = self.grep_case;
        let prev_word = self.grep_word;
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.grep_case, "Aa");
            ui.checkbox(&mut self.grep_word, "W");
        });
        if (self.grep_case != prev_case || self.grep_word != prev_word)
            && !self.grep_query.is_empty()
            && self.grep_root.is_some()
        {
            self.start_grep();
        }

        if !self.grep_status.is_empty() {
            ui.label(RichText::new(self.grep_status.clone()).weak());
        }
        ui.separator();

        // Result rows (capped for paint cost; the cap is reported in status).
        let mut act_hit_idx: Option<usize> = None;
        ScrollArea::vertical().show(ui, |ui| {
            for (i, hit) in self.grep_hits.iter().enumerate().take(MAX_DISPLAY_HITS) {
                let fname = hit
                    .path
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_default();
                let label = format!(
                    "{}:{}  {}",
                    tail_truncate(&fname, 26),
                    hit.line + 1,
                    hit.line_text
                );
                let resp = ui
                    .push_id(i, |ui| {
                        ui.selectable_label(false, label)
                            .on_hover_text(hit.path.display().to_string())
                    })
                    .inner;
                if resp.clicked() {
                    act_hit_idx = Some(i);
                }
            }
        });

        if let Some(i) = act_hit_idx {
            if let Some(h) = self.grep_hits.get(i) {
                let owned = Hit {
                    path: h.path.clone(),
                    line: h.line,
                    col: h.col,
                    line_text: h.line_text.clone(),
                };
                self.goto_hit(&owned);
            }
        }
    }

    // ---- status bar -------------------------------------------------------------

    fn render_status_bar(&self, ui: &mut Ui) {
        let Some(t) = self.tabs.get(self.active) else {
            return;
        };
        let (line, col) = t.doc.line_col_of(t.doc.cursor);
        let mut left = format!("Ln {}, Col {}", line + 1, col + 1);
        if t.doc.has_selection() {
            let (a, b) = t.doc.selection_range();
            left.push_str(&format!(
                "   ({} selected)",
                t.doc.text[a..b].chars().count()
            ));
        }

        let eol_label = if t.doc.eol.as_str() == "\r\n" {
            "CRLF"
        } else {
            "LF"
        };
        let enc_label = t.doc.encoding.short_label();
        let lang = Lang::from_path(&t.doc.path).label();
        let path_label = match &t.doc.path {
            Some(p) => {
                let s = p.display().to_string();
                tail_truncate(&s, 60)
            }
            None => "untitled".to_string(),
        };

        ui.horizontal(|ui| {
            ui.label(&left);
            if let Some((msg, _)) = &self.flash {
                ui.label(RichText::new(msg).color(FLASH_FG));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // Added first → ends up right-most: path, lang, eol, encoding.
                let full_path = t.doc.path.as_ref().map(|p| p.display().to_string());
                match full_path {
                    Some(fp) => {
                        ui.label(&path_label).on_hover_text(fp);
                    }
                    None => {
                        ui.label(&path_label);
                    }
                }
                ui.label(lang);
                ui.label(eol_label);
                ui.label(enc_label);
            });
        });
    }

    // ---- unsaved-changes confirm window ------------------------------------------

    fn render_confirm_window(&mut self, ctx: &Context, pidx: usize) {
        let name = match self.tabs.get(pidx) {
            Some(t) => t.doc.display_name(),
            None => return,
        };
        let mut is_open = true;
        let mut action: Option<CloseAct> = None;

        Window::new(format!("Save changes to {name}?"))
            .open(&mut is_open)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(RichText::new(format!("{name} has unsaved changes.")).strong());
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Save").clicked() {
                        action = Some(CloseAct::Save);
                    }
                    if ui.button("Discard").clicked() {
                        action = Some(CloseAct::Discard);
                    }
                    if ui.button("Cancel").clicked() {
                        action = Some(CloseAct::Cancel);
                    }
                });
            });

        if !is_open {
            // Closed via ✕ / Escape → treat as cancel.
            self.pending_close = None;
            return;
        }
        match action {
            None => {} // nothing clicked: the window stays up next frame
            Some(CloseAct::Save) => {
                if self.save_tab(pidx, false) {
                    self.close_tab_now(pidx); // also clears pending_close
                }
                // Save failed or was cancelled: keep the prompt alive.
            }
            Some(CloseAct::Discard) => self.close_tab_now(pidx),
            Some(CloseAct::Cancel) => self.pending_close = None,
        }
    }
}
