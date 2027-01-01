// binary.rs – utilities for reading hex‑encoded or raw binary files

use crate::document::Document;
use std::io::Read;
use std::path::Path;

/// Parse a hex string (optional spaces/newlines) into `Vec<u8>`.
pub fn parse_hex(s: &str) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::with_capacity(s.len() / 2);
    let mut it = s.trim().as_bytes().iter();
    loop {
        let hi = it.next();
        let lo = it.next();
        match (hi, lo) {
            (Some(a), Some(b)) => {
                let c = std::str::from_utf8(&[*a]).map_err(|_| "invalid UTF-8".to_string())?;
                let d = std::str::from_utf8(&[*b]).map_err(|_| "invalid UTF-8".to_string())?;
                let pair = format!("{}{}", c, d);
                let v =
                    u8::from_str_radix(&pair, 16).map_err(|e| format!("hex parse error: {}", e))?;
                bytes.push(v);
            }
            (None, None) => break,
            _ => return Err("odd number of hex digits".to_string()),
        }
    }
    Ok(bytes)
}

/// Read a file.  If its extension is `.hex` we parse it as hex; otherwise we take the raw bytes.
pub fn read_bytes(path: &Path) -> Result<Vec<u8>, String> {
    const MAX_BINARY_SIZE: u64 = 1 << 28; // 256 MiB
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    if ext.eq_ignore_ascii_case("hex") {
        let metadata = f.metadata().map_err(|e| e.to_string())?;
        if metadata.len() > MAX_BINARY_SIZE {
            return Err("file too large".to_string());
        }
        let mut text = String::with_capacity(metadata.len() as usize + 1);
        f.read_to_string(&mut text).map_err(|e| e.to_string())?;
        parse_hex(&text)
    } else {
        let metadata = f.metadata().map_err(|e| e.to_string())?;
        if metadata.len() > MAX_BINARY_SIZE {
            return Err("file too large".to_string());
        }
        let mut buf = Vec::with_capacity(metadata.len() as usize);
        f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        Ok(buf)
    }
}

/// Create a `Document` from a binary source.
pub fn from_binary(path: &Path) -> Result<Document, String> {
    let bytes = read_bytes(path)?;
    let mut doc = Document::new();
    doc.binary = Some(bytes);
    doc.path = Some(path.to_path_buf());
    Ok(doc)
}
