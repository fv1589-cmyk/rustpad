// grep.rs — parallel "find in files". DFS walk -> N worker threads -> mpsc stream.
// Uses memchr/memmem for the inner byte scan: this is the lightning part.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

pub const MAX_HITS: usize = 20_000;
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024; // skip anything bigger than this
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", "dist", "build", ".cache"];

#[derive(Clone)]
pub struct GrepRequest {
    pub root: PathBuf,
    pub needle: String,
    pub case_sensitive: bool,
    pub whole_word: bool,
}

pub struct Hit {
    pub path: PathBuf,
    /// 0-based line number.
    pub line: usize,
    /// Byte column of the match within the line.
    pub col: usize,
    /// Trimmed line text (capped for display).
    pub line_text: String,
}

pub enum GrepMsg {
    /// Batch of hits; UI appends as it arrives.
    Hits(Vec<Hit>),
    Done {
        truncated: bool,
        files: usize,
    },
}

/// Start a search; poll `rx` non-blocking every frame.
pub fn spawn(req: GrepRequest) -> Receiver<GrepMsg> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || run(req, tx));
    rx
}

fn run(req: GrepRequest, tx: Sender<GrepMsg>) {
    let mut files: Vec<PathBuf> = Vec::new();
    walk(&req.root, &mut files, 0);
    let n_files = files.len();

    if n_files == 0 {
        let _ = tx.send(GrepMsg::Done {
            truncated: false,
            files: 0,
        });
        return;
    }

    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .min(n_files);

    // Partition file list into contiguous chunks.
    let chunk_len = (n_files + workers - 1) / workers;
    let remaining = Arc::new(AtomicUsize::new(workers));
    let hit_total = Arc::new(AtomicUsize::new(0));
    let truncated = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();

    for chunk in files.chunks(chunk_len.max(1)) {
        let tx = tx.clone();
        let remaining = remaining.clone();
        let hit_total = hit_total.clone();
        let truncated = truncated.clone();
        let req = req.clone();
        let owned: Vec<PathBuf> = chunk.to_vec();
        handles.push(std::thread::spawn(move || {
            let mut hits: Vec<Hit> = Vec::new();
            for path in &owned {
                if hit_total.load(Ordering::Relaxed) >= MAX_HITS {
                    truncated.store(true, Ordering::Relaxed);
                    break;
                }
                scan_file(&req, path, &mut hits);
            }
            hit_total.fetch_add(hits.len(), Ordering::Relaxed);
            if !hits.is_empty() {
                let _ = tx.send(GrepMsg::Hits(hits));
            }
            if remaining.fetch_sub(1, Ordering::SeqCst) == 1 {
                let _ = tx.send(GrepMsg::Done {
                    truncated: truncated.load(Ordering::Relaxed),
                    files: n_files,
                });
            }
        }));
    }
    drop(tx); // all senders cloned into workers; dropping ours lets Done flush cleanly

    for h in handles {
        let _ = h.join();
    }
}

/// Depth-first walk collecting file paths. Hidden dirs and SKIP_DIRS are pruned.
fn walk(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 64 {
        return;
    }
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if ft.is_dir() {
            if name.starts_with('.') && name != "." || SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            subdirs.push(path);
        } else if ft.is_file() {
            out.push(path);
        }
    }
    for d in &subdirs {
        walk(d, out, depth + 1);
    }
}

/// Scan one file. Binary sniff via NUL in the first 8KB; per-line memmem search.
fn scan_file(req: &GrepRequest, path: &Path, hits: &mut Vec<Hit>) {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return, // unreadable: skip silently (Notepad++ does too)
    };
    if meta.len() > MAX_FILE_BYTES {
        return; // oversized: skip silently (Notepad++ does too)
    }
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(_) => return, // unreadable: skip silently (Notepad++ does too)
    };
    // Binary sniff.
    let sniff_len = bytes.len().min(8192);
    if bytes[..sniff_len].contains(&0) {
        return;
    }
    if req.needle.is_empty() {
        return;
    }

    let needle_lower = req.needle.to_lowercase();
    let ci_ascii = !req.case_sensitive && needle_lower.is_ascii();

    let mut line_idx: usize = 0;
    for line_bytes in bytes.split(|b| *b == b'\n') {
        let line = strip_cr(line_bytes);
        if !line.is_empty() {
            let found = find_in_line(req, line, &needle_lower, ci_ascii);
            let lossy = String::from_utf8_lossy(line);
            let clipped = clip_line(&lossy);
            for (start, _) in found {
                hits.push(Hit {
                    path: path.to_path_buf(),
                    line: line_idx,
                    col: start,
                    line_text: clipped.to_string(),
                });
                if hits.len() >= MAX_HITS {
                    return;
                }
            }
        }
        line_idx += 1;
    }
}

fn strip_cr(line: &[u8]) -> &[u8] {
    if line.last() == Some(&b'\r') {
        &line[..line.len() - 1]
    } else {
        line
    }
}

fn clip_line(s: &str) -> std::borrow::Cow<'_, str> {
    const MAX: usize = 300;
    if s.chars().count() <= MAX {
        std::borrow::Cow::Borrowed(s.trim())
    } else {
        let clipped: String = s.chars().take(MAX).collect();
        std::borrow::Cow::Owned(format!("{clipped}…"))
    }
}

/// All match ranges within one line. Returns (start, end) byte pairs.
fn find_in_line(
    req: &GrepRequest,
    line: &[u8],
    needle_lower: &str,
    ci_ascii: bool,
) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if ci_ascii {
        // Lowercase the haystack once per line, memmem on bytes.
        let mut hay: Vec<u8> = line.to_vec();
        hay.make_ascii_lowercase();
        let finder = memchr::memmem::Finder::new(needle_lower.as_bytes());
        for m in finder.find_iter(&hay) {
            if req.whole_word && !word_bounds_ok(line, m, m + needle_lower.len()) {
                continue;
            }
            out.push((m, m + needle_lower.len()));
        }
    } else if req.case_sensitive && req.needle.is_ascii() {
        let finder = memchr::memmem::Finder::new(req.needle.as_bytes());
        for m in finder.find_iter(line) {
            let end = m + req.needle.len();
            if req.whole_word && !word_bounds_ok(line, m, end) {
                continue;
            }
            out.push((m, end));
        }
    } else {
        // Generic path: char-based scan with eq_ignore_case as needed.
        let text = String::from_utf8_lossy(line);
        let hay: Vec<char> = text.chars().collect();
        let ndl: Vec<char> = needle_lower.chars().collect();
        if ndl.is_empty() || ndl.len() > hay.len() {
            return out;
        }
        let mut from = 0;
        while from + ndl.len() <= hay.len() {
            let mut k = 0;
            while k < ndl.len()
                && (if req.case_sensitive {
                    hay[from + k] == ndl[k]
                } else {
                    hay[from + k].to_lowercase().eq(ndl[k].to_lowercase())
                })
            {
                k += 1;
            }
            if k == ndl.len() {
                let start: usize = hay[..from].iter().map(|c| c.len_utf8()).sum();
                let end: usize = hay[..from + ndl.len()].iter().map(|c| c.len_utf8()).sum();
                if !req.whole_word || word_bounds_ok_chars(&hay, from, from + ndl.len()) {
                    out.push((start, end));
                }
                from += ndl.len();
            } else {
                from += 1;
            }
        }
    }
    out
}

/// Byte-index whole-word check (ASCII paths).
fn word_bounds_ok(line: &[u8], start: usize, end: usize) -> bool {
    let before_ok = start == 0 || !is_word_byte(line[start - 1]);
    let after_ok = end >= line.len() || !is_word_byte(line[end]);
    before_ok && after_ok
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn word_bounds_ok_chars(hay: &[char], start: usize, end: usize) -> bool {
    let before_ok = start == 0 || !hay[start - 1].is_alphanumeric();
    let after_ok = end >= hay.len() || !hay[end].is_alphanumeric();
    before_ok && after_ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_bounds() {
        let line = b"foo barbaz foo".to_vec();
        assert!(word_bounds_ok(&line, 0, 3)); // "foo" at start
        assert!(!word_bounds_ok(&line, 4, 7)); // inside "barbaz"? 4..7 = "bar" of barbaz -> after is 'b' word
    }

    #[test]
    fn strip_cr_works() {
        assert_eq!(strip_cr(b"hi\r"), b"hi");
        assert_eq!(strip_cr(b"hi"), b"hi");
    }
}
