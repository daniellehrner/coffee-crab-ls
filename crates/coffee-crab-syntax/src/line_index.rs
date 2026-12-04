//! Conversion between byte offsets and LSP (line, UTF-16 column) positions.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineCol {
    pub line: u32,
    /// UTF-16 code units.
    pub col: u32,
}

#[derive(Clone, Debug)]
pub struct LineIndex {
    line_starts: Vec<u32>,
    /// Lines that contain non-ASCII characters (sorted) — only those need a scan.
    non_ascii: Vec<u32>,
    len: u32,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut line_starts = vec![0u32];
        let mut non_ascii = Vec::new();
        let mut line = 0u32;
        let mut line_has_non_ascii = false;
        for (i, b) in text.bytes().enumerate() {
            if b >= 0x80 && !line_has_non_ascii {
                line_has_non_ascii = true;
                non_ascii.push(line);
            }
            if b == b'\n' {
                line_starts.push(i as u32 + 1);
                line += 1;
                line_has_non_ascii = false;
            }
        }
        LineIndex { line_starts, non_ascii, len: text.len() as u32 }
    }

    pub fn line_count(&self) -> u32 {
        self.line_starts.len() as u32
    }

    pub fn line_start(&self, line: u32) -> u32 {
        self.line_starts.get(line as usize).copied().unwrap_or(self.len)
    }

    fn line_of(&self, offset: u32) -> u32 {
        match self.line_starts.binary_search(&offset) {
            Ok(l) => l as u32,
            Err(l) => l as u32 - 1,
        }
    }

    pub fn line_col(&self, text: &str, offset: u32) -> LineCol {
        let offset = offset.min(self.len);
        let line = self.line_of(offset);
        let start = self.line_starts[line as usize];
        let col = if self.non_ascii.binary_search(&line).is_ok() {
            text[start as usize..offset as usize].encode_utf16().count() as u32
        } else {
            offset - start
        };
        LineCol { line, col }
    }

    /// Converts a (line, UTF-16 col) position to a byte offset, clamping to the line end.
    pub fn offset(&self, text: &str, pos: LineCol) -> u32 {
        if pos.line as usize >= self.line_starts.len() {
            return self.len;
        }
        let start = self.line_starts[pos.line as usize];
        let end = self
            .line_starts
            .get(pos.line as usize + 1)
            .map(|e| e - 1)
            .unwrap_or(self.len);
        if self.non_ascii.binary_search(&pos.line).is_err() {
            return (start + pos.col).min(end);
        }
        let mut units = 0u32;
        for (i, ch) in text[start as usize..end as usize].char_indices() {
            if units >= pos.col {
                return start + i as u32;
            }
            units += ch.len_utf16() as u32;
        }
        end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_ascii_and_unicode() {
        let t = "ab\nc\u{1F600}d\n\u{e9}x";
        let li = LineIndex::new(t);
        assert_eq!(li.line_col(t, 0), LineCol { line: 0, col: 0 });
        assert_eq!(li.line_col(t, 3), LineCol { line: 1, col: 0 });
        let d = t.find('d').unwrap() as u32;
        assert_eq!(li.line_col(t, d), LineCol { line: 1, col: 3 });
        assert_eq!(li.offset(t, LineCol { line: 1, col: 3 }), d);
        let x = t.find('x').unwrap() as u32;
        assert_eq!(li.line_col(t, x), LineCol { line: 2, col: 1 });
        assert_eq!(li.offset(t, LineCol { line: 2, col: 1 }), x);
        assert_eq!(li.offset(t, LineCol { line: 0, col: 99 }), 2);
    }
}
