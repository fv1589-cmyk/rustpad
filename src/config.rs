//! Session settings persistence for Rustpad view toggles.
//! Hand-rolled key=value config at $XDG_CONFIG_HOME/rustpad/settings.conf
//! (fallback: $HOME/.config/rustpad/settings.conf). Best-effort: any I/O or
//! parse failure silently falls back to defaults.

use std::path::{Path, PathBuf};

/// View-menu toggles, persisted between sessions.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewSettings {
    pub word_wrap: bool,
    pub show_hidden: bool,
    pub line_separators: bool,
}

impl Default for ViewSettings {
    fn default() -> Self {
        Self {
            word_wrap: true,
            show_hidden: false,
            line_separators: true,
        }
    }
}

/// Parses a configuration string into ViewSettings.
///
/// Lines of `key = value`; `#` starts a comment (strips everything from first `#`).
/// Recognized keys: `word_wrap`, `show_hidden`, `line_separators`. Values: `true`/`false`
/// (also `yes`/`no`; case-insensitive, whitespace-trimmed). Unknown keys ignored; missing
/// keys and unrecognized values keep the default. Last duplicate wins.
pub fn parse(s: &str) -> ViewSettings {
    let mut settings = ViewSettings::default();

    for line in s.lines() {
        if let Some((key, value)) = parse_line(line) {
            if let Some(b) = parse_bool(&value) {
                match key.as_str() {
                    "word_wrap" => settings.word_wrap = b,
                    "show_hidden" => settings.show_hidden = b,
                    "line_separators" => settings.line_separators = b,
                    _ => {}
                }
            }
        }
    }

    settings
}

/// Parses a single config line into (key, value). Everything from the first `#`
/// is a comment; blank or comment-only lines yield None.
fn parse_line(line: &str) -> Option<(String, String)> {
    let trimmed = match line.find('#') {
        Some(i) => line[..i].trim(),
        None => line.trim(),
    };

    if trimmed.is_empty() {
        return None;
    }

    let parts: Vec<&str> = trimmed.splitn(2, '=').collect();
    if parts.len() != 2 {
        return None;
    }

    let key = parts[0].trim().to_lowercase();
    let value = parts[1].trim().to_lowercase();

    Some((key, value))
}

/// Parses a boolean: true/false/yes/no, case-insensitive (input is pre-lowercased).
/// Invalid values yield None so the caller keeps its current value.
fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "true" | "yes" => Some(true),
        "false" | "no" => Some(false),
        _ => None,
    }
}

/// Serializes ViewSettings to a config string.
pub fn serialize(v: &ViewSettings) -> String {
    format!(
        "# rustpad view settings\nword_wrap = {}\nshow_hidden = {}\nline_separators = {}\n",
        v.word_wrap, v.show_hidden, v.line_separators
    )
}

/// Returns the path to the config file, if it can be resolved.
pub fn config_path() -> Option<PathBuf> {
    xdg_config_home().map(|p| p.join("rustpad/settings.conf"))
}

/// Resolves the XDG config directory, or falls back to ~/.config.
fn xdg_config_home() -> Option<PathBuf> {
    std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir())
        .map(|p| p.join(".config"))
}

/// Returns the user's home directory.
fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(PathBuf::from)
}

/// Loads ViewSettings from the config file.
pub fn load() -> ViewSettings {
    let path = match config_path() {
        Some(p) => p,
        None => return ViewSettings::default(),
    };

    match std::fs::read_to_string(&path) {
        Ok(content) => parse(&content),
        Err(_) => ViewSettings::default(),
    }
}

/// Saves ViewSettings to the config file.
pub fn save(v: &ViewSettings) {
    let path = match config_path() {
        Some(p) => p,
        None => return,
    };

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, serialize(v));
}

/// Loads ViewSettings from a given path.
fn load_from(path: &Path) -> ViewSettings {
    match std::fs::read_to_string(path) {
        Ok(content) => parse(&content),
        Err(_) => ViewSettings::default(),
    }
}

/// Saves ViewSettings to a given path.
fn save_to(path: &Path, v: &ViewSettings) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, serialize(v));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_roundtrip() {
        let default = ViewSettings::default();
        let serialized = serialize(&default);
        let parsed = parse(&serialized);
        assert_eq!(parsed, default);

        let flipped = ViewSettings {
            word_wrap: false,
            show_hidden: true,
            line_separators: false,
        };
        let serialized = serialize(&flipped);
        let parsed = parse(&serialized);
        assert_eq!(parsed, flipped);
    }

    #[test]
    fn parse_missing_keys_fall_back_to_default() {
        assert_eq!(parse(""), ViewSettings::default());
        assert_eq!(
            parse("word_wrap = false"),
            ViewSettings {
                word_wrap: false,
                ..Default::default()
            }
        );
    }

    #[test]
    fn parse_ignores_comments_and_unknown_keys() {
        // Full-line comment, unknown key, and a trailing inline comment.
        let config = "# comment\nunknown_key = yes\nword_wrap = false # trailing note";
        assert_eq!(
            parse(config),
            ViewSettings {
                word_wrap: false,
                ..Default::default()
            }
        );
    }

    #[test]
    fn parse_is_case_and_space_tolerant() {
        assert_eq!(
            parse(" Word_Wrap = FaLsE "),
            ViewSettings {
                word_wrap: false,
                ..Default::default()
            }
        );
        assert_eq!(
            parse("show_hidden = yes"),
            ViewSettings {
                show_hidden: true,
                ..Default::default()
            }
        );
        // Invalid values keep the default instead of clobbering it.
        assert_eq!(parse("word_wrap = maybe"), ViewSettings::default());
    }

    #[test]
    fn parse_duplicate_last_wins() {
        let config = "word_wrap = true\nword_wrap = false";
        assert_eq!(parse(config).word_wrap, false);
    }

    #[test]
    fn load_from_save_to_tempfile_roundtrip() {
        let path = format!(
            "{}/rustpad_cfg_test_{}.conf",
            std::env::temp_dir().display(),
            std::process::id()
        );
        let custom = ViewSettings {
            word_wrap: false,
            show_hidden: true,
            line_separators: false,
        };
        save_to(&PathBuf::from(&path), &custom);
        assert_eq!(load_from(&PathBuf::from(&path)), custom);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_from_missing_file_is_default() {
        assert_eq!(
            load_from(&PathBuf::from("/nonexistent/config.conf")),
            ViewSettings::default()
        );
    }
}
