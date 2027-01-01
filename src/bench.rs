//! Headless performance suite for Rustpad's document engine.
//!
//! Run with:  rustpad --bench [DIR]     (DIR defaults to ./bench)
//!
//! Generates a deterministic ladder of text files (1 MB … 1 GB with a planted
//! search token) and times the operations the GUI exercises: open + decode,
//! case-sensitive & insensitive search, an edit burst (simulated typing),
//! replace-all, undo, save (re-encode), word-wrap row building, and grep.

use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::document::Document;
use crate::grep::{self, GrepMsg, GrepRequest};

const SIZES_MB: [usize; 7] = [1, 10, 20, 50, 100, 250, 1024];
const NEEDLE: &str = "benchneedle";
const WRAP_LIMIT: usize = 120; // columns for the word-wrap bench
/// Byte budget of tail rescans for the edit-burst op, so the 1 GB tier stays
/// quick: keystrokes ≈ BURST_BUDGET / (avg tail bytes), clamped to [8, 512].
const BURST_BUDGET: usize = 512 * 1024 * 1024;

/// One benchmark row: label + one timing (and optional hit count) per size.
struct OpRow {
    label: &'static str,
    times: Vec<f64>,
    hits: Vec<usize>,
}

impl OpRow {
    fn new(label: &'static str) -> Self {
        Self {
            label,
            times: Vec::new(),
            hits: Vec::new(),
        }
    }
}

fn fmt_s(secs: f64) -> String {
    if secs < 1.0 {
        format!("{:.1} ms", secs * 1_000.0)
    } else {
        format!("{:.2} s", secs)
    }
}

pub fn run(dir: &Path) {
    std::fs::create_dir_all(dir).expect("could not create bench dir");
    let abs = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    println!("Rustpad bench — {}", abs.display());
    println!();

    // ---- generation --------------------------------------------------------
    let mut paths: Vec<PathBuf> = Vec::new();
    for mb in SIZES_MB {
        let target = mb * 1024 * 1024;
        let p = abs.join(format!("bench_{mb}mb.txt"));
        let stale = match std::fs::metadata(&p) {
            Ok(m) => m.len() < target as u64,
            Err(_) => true,
        };
        if stale {
            let t = Instant::now();
            let (bytes, lines) = generate(&p, target);
            println!(
                "  generated {:>5} MB — {} bytes, {:>9} lines ({:.2} s)",
                mb,
                bytes,
                lines,
                t.elapsed().as_secs_f64()
            );
        } else {
            let m = std::fs::metadata(&p).unwrap();
            println!("  using existing {:>5} MB — {} bytes", mb, m.len());
        }
        paths.push(p);
    }
    println!();

    // ---- per-file operations -----------------------------------------------
    let mut r_open = OpRow::new("open (read+decode+index)");
    let mut r_scs = OpRow::new("search CS 'benchneedle'");
    let mut r_sci = OpRow::new("search CI 'the'");
    let mut r_burst = OpRow::new("edit burst (type_text xN)");
    let mut r_repl = OpRow::new("replace-all (find+rewrite)");
    let mut r_undo = OpRow::new("undo (restore snapshot)");
    let mut r_save = OpRow::new("save (encode+write)");
    let mut r_wrap = OpRow::new("word-wrap rows @120 cols");
    let repl = NEEDLE.to_uppercase(); // same length: isolates the pipeline

    for (i, p) in paths.iter().enumerate() {
        // Open: raw read, encoding detection, line index.
        let t = Instant::now();
        let mut doc = Document::from_path(p).expect("open bench file");
        r_open.times.push(t.elapsed().as_secs_f64());
        r_open.hits.push(doc.line_count());

        // Case-sensitive search over the planted token.
        let t = Instant::now();
        let hits = doc.find_all(NEEDLE, true);
        r_scs.times.push(t.elapsed().as_secs_f64());
        r_scs.hits.push(hits.len());

        // Case-insensitive search over a very common substring.
        let t = Instant::now();
        let ci = doc.find_all("the", false);
        r_sci.times.push(t.elapsed().as_secs_f64());
        r_sci.hits.push(ci.len());

        // Edit burst: N single-char inserts spread across the document via
        // type_text, mirroring real typing. Exercises the incremental index
        // path (mark_edit + patch_index_from) where available; the budget
        // caps tail-rescan work so even 1 GB tiers stay quick.
        let n_lines = doc.line_count();
        let burst = (BURST_BUDGET / (doc.text.len() / 2 + 1)).clamp(8, 512);
        let t = Instant::now();
        for k in 0..burst {
            // Spread inserts evenly across the whole document so each patch
            // rescans only ~half the text on average (worst case: the tail).
            let pos = doc.line_start(k * n_lines / burst);
            doc.cursor = pos;
            doc.anchor = None;
            doc.type_text("x");
        }
        r_burst.times.push(t.elapsed().as_secs_f64());
        r_burst.hits.push(burst);
        doc.undo(); // restore pre-burst state (one coalesced undo entry)

        // Replace All: mirrors RustpadApp::replace_all (search + reverse-order
        // rewrite + index rebuild), timed as the whole user-perceived action.
        let t = Instant::now();
        let matches = doc.find_all(NEEDLE, true);
        doc.begin_edit();
        for r in matches.iter().rev() {
            doc.text.replace_range(r.clone(), &repl);
        }
        doc.cursor = 0;
        doc.anchor = None;
        doc.after_edit();
        r_repl.times.push(t.elapsed().as_secs_f64());
        r_repl.hits.push(matches.len());

        // Undo: full snapshot restore (clone + index rebuild).
        let t = Instant::now();
        doc.undo();
        r_undo.times.push(t.elapsed().as_secs_f64());

        // Save: re-encode to the doc's encoding and write to disk.
        let out = abs.join(format!("bench_{}_out.txt", SIZES_MB[i]));
        let t = Instant::now();
        doc.save_as(&out).expect("save bench file");
        r_save.times.push(t.elapsed().as_secs_f64());
        let _ = std::fs::remove_file(&out);

        // Word wrap: mirrors Tab::ensure_rows' inner loop.
        let t = Instant::now();
        let mut segs = 0usize;
        for li in 0..doc.line_count() {
            let (ls, le) = doc.line_range(li);
            segs += crate::app::wrap_line(&doc.text[ls..le], WRAP_LIMIT).len();
        }
        r_wrap.times.push(t.elapsed().as_secs_f64());
        r_wrap.hits.push(segs);
    }

    // ---- table ---------------------------------------------------------------
    let rows: Vec<&OpRow> = vec![
        &r_open, &r_scs, &r_sci, &r_burst, &r_repl, &r_undo, &r_save, &r_wrap,
    ];
    let w = rows.iter().map(|r| r.label.len()).max().unwrap_or(12);
    println!("{:<w$}", "op");
    for mb in SIZES_MB {
        print!("{:>12}", format!("{} MB", mb));
    }
    println!();
    for r in &rows {
        print!("{:<w$}", r.label);
        for t in &r.times {
            print!("{:>12}", fmt_s(*t));
        }
        println!();
    }

    // ---- scale notes ----------------------------------------------------------
    println!();
    let last = SIZES_MB.len() - 1;
    for r in &rows {
        let mbps = (SIZES_MB[last] as f64) / r.times[last].max(1e-9);
        match r.hits.last() {
            Some(&h) => println!(
                "  • {} {} items @{} MB → {:.0} MB/s",
                r.label, h, SIZES_MB[last], mbps
            ),
            None => println!("  • {}: {:.0} MB/s @{} MB", r.label, mbps, SIZES_MB[last]),
        }
    }

    // ---- cross-file grep -------------------------------------------------------
    println!();
    let t = Instant::now();
    let req = GrepRequest {
        root: abs.clone(),
        needle: NEEDLE.to_string(),
        case_sensitive: true,
        whole_word: false,
    };
    let rx = grep::spawn(req);
    let mut hits = 0usize;
    let mut files_seen = 0usize;
    while let Ok(msg) = rx.recv() {
        match msg {
            GrepMsg::Hits(h) => hits += h.len(),
            GrepMsg::Done { files, .. } => {
                files_seen = files;
                break;
            }
        }
    }
    let secs = t.elapsed().as_secs_f64();
    // grep skips files >32 MB (MAX_FILE_BYTES), so only the small tiers of
    // the ladder actually contribute to throughput.
    const GREP_MAX_MB: usize = 32;
    let grepped_mb: f64 = SIZES_MB
        .iter()
        .filter(|&&m| m <= GREP_MAX_MB)
        .map(|&m| m as f64)
        .sum();
    println!(
        "  grep CS, files <= {} MB ({} MB scanned): {} hits in {} file(s) — {:.2} s ({:.0} MB/s)",
        GREP_MAX_MB,
        grepped_mb as usize,
        hits,
        files_seen,
        secs,
        grepped_mb / secs.max(1e-9)
    );
    println!();
    println!("(single timed run per op; page cache warm after first pass)");
}

/// Deterministic lorem-style generator: ~9-word lines from a fixed vocabulary,
/// planting `NEEDLE` every 61st line so search hit counts are predictable.
fn generate(path: &Path, target: usize) -> (usize, usize) {
    const WORDS: [&str; 44] = [
        "the",
        "there",
        "their",
        "them",
        "other",
        "quick",
        "brown",
        "fox",
        "jumps",
        "lazy",
        "dog",
        "lorem",
        "ipsum",
        "dolor",
        "sit",
        "amet",
        "consectetur",
        "adipiscing",
        "elit",
        "sed",
        "do",
        "eiusmod",
        "tempor",
        "incididunt",
        "ut",
        "labore",
        "magna",
        "aliqua",
        "enim",
        "ad",
        "minim",
        "veniam",
        "quis",
        "nostrud",
        "exercitation",
        "ullamco",
        "laboris",
        "nisi",
        "aliquip",
        "ex",
        "ea",
        "commodo",
        "consequat",
        "duis",
    ];
    let mut state: u64 = 0x2545_F491_4F6C_DD1D ^ (target as u64);
    let mut out = String::with_capacity(target + 4096);
    let mut lines = 0usize;
    let mut i = 0usize;
    while out.len() < target {
        let nwords = 6 + ((state % 8) as usize);
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        for _ in 0..nwords {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.push_str(WORDS[(state % WORDS.len() as u64) as usize]);
            out.push(' ');
        }
        if i % 61 == 0 {
            out.push_str(NEEDLE);
            out.push(' ');
        }
        out.push('\n');
        lines += 1;
        i += 1;
    }
    std::fs::write(path, &out).expect("write bench file");
    (out.len(), lines)
}
