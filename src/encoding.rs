// encoding.rs — byte-level encoding detection and conversion.
//
// Rustpad keeps its buffer as a UTF-8 `String`; the `Encoding` recorded per
// document only decides how bytes are read on open and written on save.
// Windows-1252 ("ANSI") maps every byte to a character (the five slots that
// are undefined in the code page map to their C1 control points), so ANSI
// files round-trip losslessly through the in-memory text.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Encoding {
    Utf8,
    Ansi,
    Utf16Le,
    Utf16Be,
}

impl Encoding {
    /// Full label for menus.
    pub fn label(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Ansi => "ANSI (Windows-1252)",
            Encoding::Utf16Le => "UTF-16 LE",
            Encoding::Utf16Be => "UTF-16 BE",
        }
    }

    /// Compact label for the status bar.
    pub fn short_label(self) -> &'static str {
        match self {
            Encoding::Utf8 => "UTF-8",
            Encoding::Ansi => "ANSI",
            Encoding::Utf16Le => "UTF-16LE",
            Encoding::Utf16Be => "UTF-16BE",
        }
    }
}

/// The Windows-1252 high block (bytes 0x80..=0x9F). The five slots that are
/// undefined in the code page map to the matching C1 control points so that
/// decode∘encode is the identity for every possible byte.
const CP1252_HI: [u16; 32] = [
    0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, // 0x80-0x87
    0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x017D, 0x008E, 0x008F, // 0x88-0x8F
    0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, // 0x90-0x97
    0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x017E, 0x0178, 0x009F, // 0x98-0x9F
];

fn cp1252_char(b: u8) -> char {
    if b < 0x80 {
        b as char
    } else if b < 0xA0 {
        char::from_u32(CP1252_HI[(b - 0x80) as usize] as u32).unwrap_or('\u{FFFD}')
    } else {
        b as char // 0xA0..=0xFF is Latin-1 == the code points themselves
    }
}

fn cp1252_byte(c: char) -> u8 {
    let v = c as u32;
    if v < 0x80 || (0x80..=0x9F).contains(&v) || (0xA0..=0xFF).contains(&v) {
        return c as u8; // ASCII, C1 controls, and Latin-1 upper half are identity
    }
    match c {
        '€' => 0x80,
        '‚' => 0x82,
        'ƒ' => 0x83,
        '„' => 0x84,
        '…' => 0x85,
        '†' => 0x86,
        '‡' => 0x87,
        'ˆ' => 0x88,
        '‰' => 0x89,
        'Š' => 0x8A,
        '‹' => 0x8B,
        'Œ' => 0x8C,
        'Ž' => 0x8D,
        '‘' => 0x91,
        '’' => 0x92,
        '“' => 0x93,
        '”' => 0x94,
        '•' => 0x95,
        '–' => 0x96,
        '—' => 0x97,
        '˜' => 0x98,
        '™' => 0x99,
        'š' => 0x9A,
        '›' => 0x9B,
        'œ' => 0x9C,
        'ž' => 0x9D,
        'Ÿ' => 0x9E,
        _ => b'?',
    }
}

fn decode_utf16(bytes: &[u8], little: bool) -> String {
    let mut out = String::new();
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| {
            if little {
                u16::from_le_bytes([c[0], c[1]])
            } else {
                u16::from_be_bytes([c[0], c[1]])
            }
        })
        .collect();
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if (0xD800..0xDC00).contains(&u) && i + 1 < units.len() {
            let lo = units[i + 1];
            if (0xDC00..0xE000).contains(&lo) {
                let v = 0x10000 + (((u as u32 - 0xD800) << 10) | (lo as u32 - 0xDC00));
                out.push(char::from_u32(v).unwrap_or('\u{FFFD}'));
                i += 2;
                continue;
            }
        }
        if (0xD800..0xE000).contains(&u) {
            out.push('\u{FFFD}'); // unpaired surrogate
        } else {
            out.push(char::from_u32(u as u32).unwrap_or('\u{FFFD}'));
        }
        i += 1;
    }
    out
}

fn encode_utf16(text: &str, little: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 2 + 2);
    if little {
        out.extend_from_slice(&[0xFF, 0xFE]); // BOM
    } else {
        out.extend_from_slice(&[0xFE, 0xFF]);
    }
    for c in text.chars() {
        let v = c as u32;
        if v <= 0xFFFF {
            let u = v as u16;
            if little {
                out.extend_from_slice(&u.to_le_bytes());
            } else {
                out.extend_from_slice(&u.to_be_bytes());
            }
        } else {
            let x = v - 0x10000;
            let hi = 0xD800 + (x >> 10);
            let lo = 0xDC00 + (x & 0x3FF);
            if little {
                out.extend_from_slice(&(hi as u16).to_le_bytes());
                out.extend_from_slice(&(lo as u16).to_le_bytes());
            } else {
                out.extend_from_slice(&(hi as u16).to_be_bytes());
                out.extend_from_slice(&(lo as u16).to_be_bytes());
            }
        }
    }
    out
}

/// Count characters in `text` that would become `'?'` when encoded to the given encoding.
/// For ANSI: counts chars mapped by cp1252_byte to b'?', excluding literal '?' itself.
/// For UTF-8 and UTF-16 variants: always 0 (the encoder is identity for text input).
pub fn count_lossy(text: &str, enc: Encoding) -> usize {
    match enc {
        Encoding::Ansi => text
            .chars()
            .filter(|c| *c != '?' && cp1252_byte(*c) == b'?')
            .count(),
        Encoding::Utf8 | Encoding::Utf16Le | Encoding::Utf16Be => 0,
    }
}

/// Decode file bytes, detecting the encoding: BOM first, then strict UTF-8,
/// falling back to Windows-1252 (which accepts every byte sequence — this is
/// why binary/legacy files can never fail to open).
pub fn decode(bytes: &[u8]) -> (String, Encoding) {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]) {
        return (String::from_utf8_lossy(rest).into_owned(), Encoding::Utf8);
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return (decode_utf16(&bytes[2..], true), Encoding::Utf16Le);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return (decode_utf16(&bytes[2..], false), Encoding::Utf16Be);
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => (s.to_string(), Encoding::Utf8),
        Err(_) => (
            bytes.iter().map(|&b| cp1252_char(b)).collect(),
            Encoding::Ansi,
        ),
    }
}

/// Encode text for saving in `enc`. UTF-16 gains a BOM; UTF-8 stays bare.
pub fn encode(text: &str, enc: Encoding) -> Vec<u8> {
    match enc {
        Encoding::Utf8 => text.as_bytes().to_vec(),
        Encoding::Ansi => text.chars().map(cp1252_byte).collect(),
        Encoding::Utf16Le => encode_utf16(text, true),
        Encoding::Utf16Be => encode_utf16(text, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_utf8_and_ansi() {
        assert_eq!(
            decode("hello wörld".as_bytes()),
            ("hello wörld".to_string(), Encoding::Utf8)
        );
        // "ARé€" in Windows-1252 — invalid UTF-8, so it must fall back to ANSI.
        let (s, e) = decode(&[0x41, 0x52, 0xE9, 0x80]);
        assert_eq!(e, Encoding::Ansi);
        assert_eq!(s, "ARé€");
        assert_eq!(encode(&s, e), vec![0x41, 0x52, 0xE9, 0x80]);
    }

    #[test]
    fn ansi_roundtrips_every_byte() {
        for b in 0u8..=255 {
            let (s, _) = decode(&[b]);
            assert_eq!(encode(&s, Encoding::Ansi), vec![b], "byte {b:#04x}");
        }
    }

    #[test]
    fn utf16_bom_roundtrip() {
        let text = "héllo 🎉 wörld";
        for (enc, _) in [(Encoding::Utf16Le, ()), (Encoding::Utf16Be, ())] {
            let bytes = encode(text, enc);
            let (s, detected) = decode(&bytes);
            assert_eq!(detected, enc);
            assert_eq!(s, text);
        }
    }

    #[test]
    fn bom_detection_strips_marker() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"ok");
        assert_eq!(decode(&bytes), ("ok".to_string(), Encoding::Utf8));
    }

    #[test]
    fn count_lossy_utf8_is_zero() {
        let ascii = "hello world 1234567890!@#%^&*()_+-=[]{}|;':,.<>?/`~\"\\\'";
        assert_eq!(count_lossy(ascii, Encoding::Utf8), 0);
        let unicode = "héllo 🎉 wörld π ∑ ∈ ∀ ⊂ ⊄ ∅ ⊃ \u{1F60A} ";
        assert_eq!(count_lossy(unicode, Encoding::Utf8), 0);
    }

    #[test]
    fn count_lossy_utf16_is_zero() {
        let text = "héllo 🎉 wörld ∑ ∏ ∈ ∀ \u{1F34A}";
        assert_eq!(count_lossy(text, Encoding::Utf16Le), 0);
        assert_eq!(count_lossy(text, Encoding::Utf16Be), 0);
    }

    #[test]
    fn count_lossy_ansi_zero_for_ascii() {
        // Pure ASCII chars should have zero loss when saving as ANSI
        let ascii = r#"hello world 1234567890!@#$%^&*()_+-=[]{}|;':,./<>?\"{}~\\_^`-="#;
        assert_eq!(count_lossy(ascii, Encoding::Ansi), 0);
    }

    #[test]
    fn count_lossy_ansi_zero_for_cp1252_range() {
        // Chars in the Latin-1 range (U+0080..=U+009F and U+00A0..=U+00FF) round-trip
        let latin1 = "€‚ƒ„…†‡ˆ‰Š‹ŒŽ‘’“”•–—˜™š›œžŸ";
        assert_eq!(count_lossy(latin1, Encoding::Ansi), 0);
    }

    #[test]
    fn count_lossy_ansi_nonzero_for_euro_and_emotions() {
        // € and emoji characters would become '?' under ANSI encoding
        let text = "héllo 🎉 wörld € \u{1F34A}";
        // é is U+00E9, which maps to 0xE9 (identity) — not lossy
        // € is U+20AC, which maps to b'?' — lossy
        // 🎉 is U+1F389, an emoji outside Latin-1 — lossy
        assert_eq!(count_lossy(text, Encoding::Ansi), 2); // € and 🎉
    }
}
