//! Conversions between LSP types and internal representations.

use coffee_crab_syntax::{LineCol, LineIndex, TextRange};
use lsp_types::{Position, Range, Uri};
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Utf8,
    Utf16,
}

pub fn path_to_uri(path: &Path) -> Uri {
    let s = path.to_string_lossy();
    let mut out = String::with_capacity(s.len() + 8);
    out.push_str("file://");
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' | b'$' | b'+' | b'@' | b'=' | b',' | b';' | b'!' | b'&' | b'\'' | b'(' | b')' | b'*' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    Uri::from_str(&out).expect("valid file uri")
}

pub fn uri_to_path(uri: &Uri) -> Option<PathBuf> {
    let s = uri.as_str();
    let rest = s.strip_prefix("file://")?;
    // strip optional authority ("localhost")
    let rest = if rest.starts_with('/') { rest } else { &rest[rest.find('/')?..] };
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(PathBuf::from(String::from_utf8(out).ok()?))
}

pub struct PosConv<'a> {
    pub text: &'a str,
    pub index: &'a LineIndex,
    pub enc: Encoding,
}

impl<'a> PosConv<'a> {
    pub fn new(text: &'a str, index: &'a LineIndex, enc: Encoding) -> Self {
        PosConv { text, index, enc }
    }

    pub fn position(&self, offset: u32) -> Position {
        match self.enc {
            Encoding::Utf16 => {
                let lc = self.index.line_col(self.text, offset);
                Position::new(lc.line, lc.col)
            }
            Encoding::Utf8 => {
                let lc = self.index.line_col(self.text, offset);
                let start = self.index.line_start(lc.line);
                Position::new(lc.line, offset.min(self.text.len() as u32) - start)
            }
        }
    }

    pub fn range(&self, r: TextRange) -> Range {
        Range::new(self.position(r.start), self.position(r.end))
    }

    pub fn offset(&self, p: Position) -> u32 {
        match self.enc {
            Encoding::Utf16 => self.index.offset(self.text, LineCol { line: p.line, col: p.character }),
            Encoding::Utf8 => {
                let start = self.index.line_start(p.line);
                let next = self.index.line_start(p.line + 1);
                (start + p.character).min(next.max(start)).min(self.text.len() as u32)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn uri_roundtrip() {
        let p = Path::new("/home/x/my dir/Foo$1.java");
        let u = path_to_uri(p);
        assert_eq!(u.as_str(), "file:///home/x/my%20dir/Foo$1.java");
        assert_eq!(uri_to_path(&u).unwrap(), p);
    }
}
