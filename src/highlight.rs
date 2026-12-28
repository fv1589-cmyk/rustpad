// highlight.rs — lightweight syntax highlighting, Notepad++ style.
// Line-based tokenizer with a `Carry` so block comments / triple-quoted
// strings survive line boundaries. No treesitter, no regex: just a scanner.

use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Keyword,
    String,
    Comment,
    Number,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    Rust,
    Python,
    Js, // js/ts/javascript/typescript share a table
    C,  // c/cpp/h/hpp/cs/java
    Json,
    Html,
    Md,
    Sh,
    Toml,
    Yaml,
    Plain,
}

impl Lang {
    pub fn from_path(path: &Option<std::path::PathBuf>) -> Lang {
        let ext = match path.as_ref().and_then(|p| p.extension()) {
            Some(e) => e.to_string_lossy().to_lowercase(),
            None => return Lang::Plain,
        };
        match ext.as_str() {
            "rs" => Lang::Rust,
            "py" | "pyw" => Lang::Python,
            "js" | "mjs" | "cjs" | "ts" | "jsx" | "tsx" => Lang::Js,
            "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "cs" | "java" | "go" => Lang::C,
            "json" => Lang::Json,
            "html" | "htm" | "xml" | "css" => Lang::Html,
            "md" | "markdown" => Lang::Md,
            "sh" | "bash" | "zsh" | "fish" => Lang::Sh,
            "toml" => Lang::Toml,
            "yaml" | "yml" => Lang::Yaml,
            _ => Lang::Plain,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Lang::Rust => "Rust",
            Lang::Python => "Python",
            Lang::Js => "JS/TS",
            Lang::C => "C-like",
            Lang::Json => "JSON",
            Lang::Html => "HTML/XML",
            Lang::Md => "Markdown",
            Lang::Sh => "Shell",
            Lang::Toml => "TOML",
            Lang::Yaml => "YAML",
            Lang::Plain => "Plain text",
        }
    }

    fn keywords(self) -> &'static [&'static str] {
        match self {
            Lang::Rust => &[
                "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else",
                "enum", "extern", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod",
                "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "trait",
                "type", "unsafe", "use", "where", "while", "true", "false",
            ],
            Lang::Python => &[
                "and", "as", "assert", "async", "await", "break", "class", "continue", "def",
                "del", "elif", "else", "except", "False", "finally", "for", "from", "global", "if",
                "import", "in", "is", "lambda", "None", "nonlocal", "not", "or", "pass", "raise",
                "return", "True", "try", "while", "with", "yield", "self",
            ],
            Lang::Js => &[
                "async",
                "await",
                "break",
                "case",
                "catch",
                "class",
                "const",
                "continue",
                "default",
                "delete",
                "do",
                "else",
                "enum",
                "export",
                "extends",
                "false",
                "finally",
                "for",
                "from",
                "function",
                "if",
                "implements",
                "import",
                "in",
                "instanceof",
                "interface",
                "let",
                "new",
                "null",
                "of",
                "package",
                "private",
                "protected",
                "public",
                "return",
                "static",
                "super",
                "switch",
                "this",
                "throw",
                "true",
                "try",
                "type",
                "typeof",
                "var",
                "void",
                "while",
                "with",
                "yield",
            ],
            Lang::C => &[
                "auto",
                "bool",
                "break",
                "case",
                "catch",
                "char",
                "class",
                "const",
                "continue",
                "default",
                "delete",
                "do",
                "double",
                "else",
                "enum",
                "explicit",
                "extern",
                "false",
                "float",
                "for",
                "friend",
                "goto",
                "if",
                "inline",
                "int",
                "long",
                "mutable",
                "namespace",
                "new",
                "operator",
                "override",
                "private",
                "protected",
                "public",
                "register",
                "return",
                "short",
                "signed",
                "sizeof",
                "static",
                "struct",
                "switch",
                "template",
                "this",
                "throw",
                "true",
                "typedef",
                "typename",
                "union",
                "unsigned",
                "using",
                "virtual",
                "void",
                "volatile",
                "while",
            ],
            Lang::Json => &["true", "false", "null"],
            Lang::Html => &[],
            Lang::Md => &[],
            Lang::Sh => &[
                "if", "then", "else", "elif", "fi", "for", "in", "while", "until", "do", "done",
                "case", "esac", "function", "return", "exit", "local", "export", "source", "echo",
                "read", "set", "unset", "shift", "getopts", "break", "continue",
            ],
            Lang::Toml => &["true", "false"],
            Lang::Yaml => &["true", "false", "null", "yes", "no", "on", "off"],
            Lang::Plain => &[],
        }
    }

    /// Does this language have `/* */`-style block comments?
    fn has_block_comment(self) -> bool {
        matches!(self, Lang::Rust | Lang::Js | Lang::C | Lang::Html)
    }

    /// Does this language have triple-quoted strings (Python)?
    fn has_triple_quotes(self) -> bool {
        matches!(self, Lang::Python)
    }
}

/// State carried from the previous line into `tokenize`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Carry {
    None,
    /// Inside a `/* ... */` block comment.
    InBlockComment,
    /// Inside an HTML `<!-- -->` comment.
    InHtmlComment,
    /// Inside a Python `'''...'''` or `"""..."""` string.
    InTripleQuote(&'static str),
}

/// Tokenize one line. Returns (spans with byte ranges within `line`, new carry).
pub fn tokenize(lang: Lang, line: &str, carry: Carry) -> (Vec<(Range<usize>, Kind)>, Carry) {
    let mut out = Vec::new();
    let mut i = 0usize;
    let kw = lang.keywords();

    // Seed state from carry.
    let mut in_block_comment = matches!(carry, Carry::InBlockComment);
    let mut in_html_comment = matches!(carry, Carry::InHtmlComment);
    let mut triple: Option<&'static str> = match carry {
        Carry::InTripleQuote(q) => Some(q),
        _ => None,
    };

    while i < line.len() {
        let c = line[i..].chars().next().unwrap();

        if in_block_comment {
            // Look for the closing `*/`.
            if c == '*' && line[i + 1..].starts_with('/') {
                out.push((i..i + 2, Kind::Comment));
                i += 2;
                in_block_comment = false;
                continue;
            }
            // Consume to end of line as comment.
            out.push((i..line.len(), Kind::Comment));
            return (out, Carry::InBlockComment);
        }

        if in_html_comment {
            if line[i..].starts_with("-->") {
                out.push((i..i + 3, Kind::Comment));
                i += 3;
                in_html_comment = false;
                continue;
            }
            out.push((i..line.len(), Kind::Comment));
            return (out, Carry::InHtmlComment);
        }

        if let Some(q) = triple {
            // Python triple-quoted string: find closing quote or carry over.
            if line[i..].starts_with(q) {
                out.push((i..i + q.len(), Kind::String));
                i += q.len();
                triple = None;
                continue;
            }
            // Find the next occurrence of the quote within the line. Skip the
            // char at `i` by its real width — it may be multibyte.
            let scan_from = i + line[i..].chars().next().unwrap().len_utf8();
            match line[scan_from..].find(q) {
                Some(rel) => {
                    let end = scan_from + rel + q.len();
                    out.push((i..end, Kind::String));
                    i = end;
                    continue;
                }
                None => {
                    out.push((i..line.len(), Kind::String));
                    return (out, Carry::InTripleQuote(q));
                }
            }
        }

        // Comments.
        match lang {
            Lang::Rust | Lang::Js | Lang::C => {
                if c == '/' && line[i + 1..].starts_with('/') {
                    out.push((i..line.len(), Kind::Comment));
                    return (out, Carry::None);
                }
                if c == '/' && line[i + 1..].starts_with('*') {
                    in_block_comment = true; // handled at top of next iteration
                    i += 2;
                    continue;
                }
            }
            Lang::Python | Lang::Sh => {
                if c == '#' {
                    out.push((i..line.len(), Kind::Comment));
                    return (out, Carry::None);
                }
            }
            Lang::Html => {
                if line[i..].starts_with("<!--") {
                    if let Some(rel) = line[i + 4..].find("-->") {
                        out.push((i..i + 4 + rel + 3, Kind::Comment));
                        i += 4 + rel + 3;
                        continue;
                    }
                    out.push((i..line.len(), Kind::Comment));
                    return (out, Carry::InHtmlComment);
                }
            }
            _ => {}
        }

        // Strings: ', ", ` — plus Python triple quotes.
        if c == '"' || c == '\'' || c == '`' {
            if lang.has_triple_quotes() && (c == '\'' || c == '"') {
                let q: &'static str = if c == '\'' { "'''" } else { "\"\"\"" };
                if line[i..].starts_with(q) {
                    triple = Some(q);
                    i += 3;
                    continue; // string body handled by the triple branch above
                }
            }
            let start = i;
            i += c.len_utf8();
            while i < line.len() {
                let sc = line[i..].chars().next().unwrap();
                if sc == '\\' {
                    i += sc.len_utf8(); // the backslash itself…
                    if let Some(e) = line[i..].chars().next() {
                        i += e.len_utf8(); // …then the escaped char, whatever its width
                    }
                    continue;
                }
                i += sc.len_utf8();
                if sc == c {
                    break;
                }
            }
            out.push((start..i.min(line.len()), Kind::String));
            continue;
        }

        // Numbers.
        if c.is_ascii_digit() {
            let start = i;
            while i < line.len() {
                let nc = line[i..].chars().next().unwrap();
                if nc.is_ascii_alphanumeric() || nc == '.' || nc == '_' {
                    i += nc.len_utf8();
                } else {
                    break;
                }
            }
            out.push((start..i, Kind::Number));
            continue;
        }

        // Identifiers / keywords.
        if c.is_alphanumeric() || c == '_' {
            let start = i;
            while i < line.len() {
                let nc = line[i..].chars().next().unwrap();
                if nc.is_alphanumeric() || nc == '_' {
                    i += nc.len_utf8();
                } else {
                    break;
                }
            }
            let word = &line[start..i];
            if kw.contains(&word) {
                out.push((start..i, Kind::Keyword));
            }
            continue;
        }

        // Markdown headings: whole line is keyword-ish.
        if lang == Lang::Md && c == '#' {
            out.push((i..line.len(), Kind::Keyword));
            return (out, Carry::None);
        }

        i += c.len_utf8();
    }

    let new_carry = if in_block_comment {
        Carry::InBlockComment
    } else if in_html_comment {
        Carry::InHtmlComment
    } else if let Some(q) = triple {
        Carry::InTripleQuote(q)
    } else {
        Carry::None
    };
    (out, new_carry)
}

/// Incremental highlight cache: tokenize the whole doc lazily, line by line,
/// truncating from `done_lines` whenever the edit version changes.
pub struct HighlightCache {
    pub spans_per_line: Vec<Vec<(Range<usize>, Kind)>>,
    carry: Carry,
    done_lines: usize,
    version: u64,
}

impl Default for HighlightCache {
    fn default() -> Self {
        Self {
            spans_per_line: Vec::new(),
            carry: Carry::None,
            done_lines: 0,
            version: 0,
        }
    }
}

impl HighlightCache {
    /// Ensure `line_count` lines of `doc` are tokenized for `version`.
    pub fn ensure(&mut self, lang: Lang, doc: &crate::document::Document, version: u64) {
        if self.version == version && self.done_lines >= doc.line_count() {
            return;
        }
        // Version changed (or new lines): restart from scratch if the cached
        // prefix is stale, else continue incrementally. We can't cheaply know
        // *which* line changed, so: reuse only when version matches and we're
        // merely appending; otherwise full re-scan (still fast: scanner only).
        if self.version != version {
            self.spans_per_line.clear();
            self.done_lines = 0;
            self.carry = Carry::None;
            self.version = version;
        }
        while self.done_lines < doc.line_count() {
            let line = doc.line_text(self.done_lines);
            let (spans, carry) = tokenize(lang, line, self.carry);
            self.spans_per_line.push(spans);
            self.carry = carry;
            self.done_lines += 1;
        }
    }

    pub fn spans(&self, line: usize) -> &[(Range<usize>, Kind)] {
        self.spans_per_line
            .get(line)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }
}
