# Rustpad

> A Notepad++-style text editor written in Rust — fast as f***.

A native, dark-themed, multi-tab text editor built on
[egui](https://github.com/emilk/egui) / [eframe](https://github.com/emilk/eframe) 0.26,
tuned for large files: the in-repo benchmark suite times the real editing operations up to
a **1 GB** document. One window, one instance — launching `rustpad` again hands your files
to the running editor and raises it to the front.

MIT licensed · Rust edition 2021 · Linux (X11) focused

## Features

### Editing
- **Tabs** for multiple documents; opening a file that's already open dedupes into its tab.
- Closing a modified tab prompts **Save / Discard / Cancel**.
- **Undo/redo** with grouped edits (a paste is one undo group); after ~10 minutes idle, unused
  tabs get their history compacted to the 16 most recent snapshots per direction.
- Notepad++-style clipboard: copy/cut grabs the selection — or the **whole current line**
  (including its EOL) when there is none.
- Word-wise navigation and deletion (`Ctrl`+arrows, `Ctrl`+Home/End, `Ctrl`+Backspace).

### Views — View menu toggles (persisted)
| Toggle | Default | What it does |
|---|---|---|
| **Word Wrap** | on | Soft-wraps long lines; the buffer itself is never touched. |
| **Hidden Characters** | off | Faint glyphs for spaces, tabs and line ends. |
| **Line Separators** | on | A faint rule at every doc-line end (ruled paper) so the eye can track lines; soft-wrapped continuations stay clean. |

Each toggle keeps its menu open for repeated flipping and confirms with a status flash
(e.g. *“Line separators off”*). Toggles persist across sessions as plain key=value text in
`$XDG_CONFIG_HOME/rustpad/settings.conf` (falling back to `~/.config/…`) — delete the file
anytime to return to defaults.

### Search & grep
- **Find / Replace strip** (`Ctrl+F` / `Ctrl+H`) with match highlighting, hit counts and
  next/previous navigation (the display caps at 2 000 highlighted hits to stay fast).
- **Grep panel** (`Ctrl+Shift+F`): recursive search over a folder tree on a background
  thread, with case-sensitivity, whole-word and regex options; click a hit to jump to it.

### Encodings
UTF-8 (BOM detection strips the marker), ANSI (CP-1252 — round-trips every byte value),
and UTF-16 LE/BE. Switching encoding reports how many characters would convert lossily.

### Syntax highlighting
A lightweight scanner — no treesitter, no regex — colors keywords, strings, comments and
numbers by file extension: **Rust, Python, JavaScript/TypeScript** (+JSX/TSX),
**C/C++/C#/Java/Go**, **JSON, HTML/XML/CSS, Markdown, Shell, TOML, YAML**. Block comments
and triple-quoted strings carry state across line boundaries.

### Performance & platform niceties
- **Custom editor rendering** — not an `egui::TextEdit`: one text galley per *visible* row in
  a hand-rolled paint loop, with wrap rows cached per tab and keyed by
  `(edit_version, chars-per-row, wrap)`. Scrolling and typing stay flat regardless of file
  size; scrollbar, line-number gutter (with current-line marker), selection bands and line
  separators are all custom-painted.
- **Single instance over a Unix socket** (`$XDG_RUNTIME_DIR/rustpad.sock`, temp-dir fallback):
  a second launch forwards its file list (NUL-separated, capped at 1 MiB) to the running
  window and exits — no duplicate windows.
- **Binary-file guard**: binary extensions plus content sniffing block a tab with a notice
  instead of showing mojibake.
- **Non-blocking native file dialogs** (`rfd`) delivered over channels — the UI never
  freezes mid-open/save.
- X11 window-icon workaround: `_NET_WM_ICON` is written directly and re-asserted for ~3 s,
  because some window-manager stacks clear it around map time.

## Quick start

```sh
cargo build --release                    # binary lands in target/release/rustpad
./target/release/rustpad                 # empty editor
./target/release/rustpad notes.md logs/  # open files; a directory opens the grep root
./target/release/rustpad --bench [DIR]   # headless benchmark suite (default ./bench)
```

Requirements: a Rust toolchain supporting edition 2021. The GUI dependencies (`eframe`,
`egui`, `x11rb`, `rfd`, `image`, `memchr`, `arboard`) are gated on
`cfg(target_os = "linux")` — this is a Linux editor. The window defaults to 1100×720
(minimum 420×320) and forces the dark theme.

## Keyboard shortcuts

`Ctrl` doubles as `Cmd` where the platform reports it (`mac_cmd`).

| Keys | Action |
|---|---|
| `Ctrl+S` · `Ctrl+Shift+S` | Save · Save As… |
| `Ctrl+O` · `Ctrl+N` | Open… (non-blocking dialog) · New tab |
| `Ctrl+W` · `Ctrl+Q` | Close active tab (save prompt if modified) · Quit |
| `Ctrl+F` · `Ctrl+H` | Find… · Replace… |
| `Ctrl+Shift+F` | Toggle the grep panel |
| `F3` · `Shift+F3` · `Ctrl+G` · `Ctrl+Shift+G` | Next / previous match |
| `Ctrl+Z` · `Ctrl+Y` | Undo · Redo (editor focus) |
| `Ctrl+A` · `Ctrl+D` | Select all · Duplicate line (editor focus) |
| `Ctrl+C` · `Ctrl+X` | Copy / cut — selection, or the whole line when there is none |
| `Ctrl+Tab` · `Ctrl+Shift+Tab` | Cycle tabs |
| `Tab` · `Shift+Tab` | Insert indent at caret (or indent a multi-line selection) · dedent current/selected lines |
| Arrows · `Home`/`End` · `PageUp`/`PageDown` | Move caret (`Shift` extends the selection) |
| `Ctrl+←`/`Ctrl+→` · `Ctrl+Home`/`Ctrl+End` · `Ctrl+Backspace` | Word-wise move · document extremes · delete word backwards |
| `Esc` | Close context menu → close dialog → close find/replace strip (in that order) |

## Menus
- **File** — Open…, New, Save, Save As…, Close Tab, Quit (shortcuts shown inline).
- **Edit** — Undo, Redo, Select All, Duplicate Line.
- **Search** — Find…, Replace…, Grep, Next Match, Prev Match.
- **View** — Word Wrap, Hidden Characters, Line Separators.
- **Encoding** — UTF-8, ANSI, UTF-16 LE, UTF-16 BE.

## Benchmarks

`rustpad --bench [DIR]` generates a deterministic ladder of text files — 1, 10, 20, 50, 100,
250 and 1024 MB — each with a planted search token (`benchneedle`), then times the
operations the GUI exercises:

- open + decode
- case-sensitive and case-insensitive search
- an edit burst (simulated typing within a byte budget)
- replace-all, undo, save (re-encode)
- word-wrap row building (at 120 columns)
- recursive grep

Results print as a per-size table. Generated files live in `DIR` (default `./bench`,
gitignored — regenerate them anytime).

## Project layout

```
src/
  main.rs        entry point: CLI args, single-instance IPC socket, X11 icon fixup, eframe bootstrap
  app.rs         the whole UI: tabs, menus, find/grep panels, custom editor paint loop, keymaps
  document.rs    String buffer + line-start index; grouped undo snapshots; idle compaction
  encoding.rs    UTF-8 / ANSI (CP-1252) / UTF-16 decode+encode, BOM detection, lossy counts
  grep.rs        recursive directory search (background-thread request/message protocol)
  highlight.rs   per-extension scanner: keywords/strings/comments/numbers with line carry
  config.rs      view-toggle persistence — key=value settings in the XDG config dir
  bench.rs       the headless performance suite behind --bench
```

## Current limitations
- **Dark theme only** — the palette is hardcoded; no theme switching yet.
- Input/focus diagnostics echo `[dbg] …` lines to stderr only when `RUSTPAD_DEBUG` is set to a
  truthy value (`1`, `true`, `yes`, or `on`; silent by default).

## License

MIT © 2026 [fv1589-cmyk](https://github.com/fv1589-cmyk) — see [LICENSE](LICENSE).

Repository: <https://github.com/fv1589-cmyk/rustpad>