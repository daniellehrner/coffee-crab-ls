//! Open documents (client overlays) with incremental reparsing.

use crate::convert::{Encoding, PosConv};
use coffee_crab_syntax::{LineIndex, Tree};
use lsp_types::TextDocumentContentChangeEvent;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone)]
pub struct Document {
    pub path: PathBuf,
    pub version: i32,
    pub text: Arc<str>,
    pub index: Arc<LineIndex>,
    pub tree: Tree,
}

impl Document {
    pub fn new(path: PathBuf, version: i32, text: String) -> Self {
        let tree = coffee_crab_syntax::parse(&text, None);
        let index = Arc::new(LineIndex::new(&text));
        Document { path, version, text: text.into(), index, tree }
    }

    pub fn conv(&self, enc: Encoding) -> PosConv<'_> {
        PosConv::new(&self.text, &self.index, enc)
    }

    /// Applies the client's changes; returns them as byte edits, in order.
    pub fn apply_changes(&mut self, version: i32, changes: Vec<TextDocumentContentChangeEvent>, enc: Encoding) -> Vec<Edit> {
        let mut edits = Vec::new();
        let mut text: String = self.text.to_string();
        let mut index = (*self.index).clone();
        let mut tree = self.tree.clone();
        let mut full_reparse = false;
        for ch in changes {
            match ch.range {
                None => {
                    edits.push(Edit { start: 0, old_end: text.len() as u32, new_end: ch.text.len() as u32 });
                    text = ch.text;
                    index = LineIndex::new(&text);
                    full_reparse = true;
                }
                Some(r) => {
                    let conv = PosConv::new(&text, &index, enc);
                    let start = conv.offset(r.start) as usize;
                    let end = (conv.offset(r.end) as usize).max(start);
                    let start_pt = point_at(&text, &index, start);
                    let old_end_pt = point_at(&text, &index, end);
                    text.replace_range(start..end, &ch.text);
                    index = LineIndex::new(&text);
                    let new_end = start + ch.text.len();
                    edits.push(Edit { start: start as u32, old_end: end as u32, new_end: new_end as u32 });
                    let new_end_pt = point_at(&text, &index, new_end);
                    if !full_reparse {
                        tree.edit(&tree_sitter_edit(start, end, new_end, start_pt, old_end_pt, new_end_pt));
                    }
                }
            }
        }
        let tree = if full_reparse { coffee_crab_syntax::parse(&text, None) } else { coffee_crab_syntax::parse(&text, Some(&tree)) };
        self.version = version;
        self.text = text.into();
        self.index = Arc::new(index);
        self.tree = tree;
        edits
    }
}

/// A text change in byte offsets: `start..old_end` became `start..new_end`.
#[derive(Clone, Copy, Debug)]
pub struct Edit {
    pub start: u32,
    pub old_end: u32,
    pub new_end: u32,
}

impl Edit {
    /// Maps a range of the old text to the new one; `None` if the edit touched it.
    pub fn map(&self, s: u32, e: u32) -> Option<(u32, u32)> {
        if e < self.start || (e == self.start && s < e) {
            Some((s, e))
        } else if s >= self.old_end {
            let d = self.new_end as i64 - self.old_end as i64;
            Some(((s as i64 + d) as u32, (e as i64 + d) as u32))
        } else {
            None
        }
    }
}

fn point_at(text: &str, index: &LineIndex, offset: usize) -> coffee_crab_syntax::Point {
    let lc = index.line_col(text, offset as u32);
    let start = index.line_start(lc.line) as usize;
    coffee_crab_syntax::Point { row: lc.line as usize, column: offset - start }
}

fn tree_sitter_edit(
    start: usize,
    old_end: usize,
    new_end: usize,
    start_pt: coffee_crab_syntax::Point,
    old_end_pt: coffee_crab_syntax::Point,
    new_end_pt: coffee_crab_syntax::Point,
) -> tree_sitter::InputEdit {
    tree_sitter::InputEdit {
        start_byte: start,
        old_end_byte: old_end,
        new_end_byte: new_end,
        start_position: start_pt,
        old_end_position: old_end_pt,
        new_end_position: new_end_pt,
    }
}

#[derive(Default)]
pub struct Vfs {
    docs: HashMap<PathBuf, Arc<Document>>,
}

/// Open documents at the time a request started.
pub type DocSnapshot = Arc<HashMap<PathBuf, Arc<Document>>>;

impl Vfs {
    pub fn open(&mut self, doc: Document) -> Arc<Document> {
        let d = Arc::new(doc);
        self.docs.insert(d.path.clone(), d.clone());
        d
    }
    pub fn close(&mut self, path: &Path) -> Option<Arc<Document>> {
        self.docs.remove(path)
    }
    pub fn get(&self, path: &Path) -> Option<Arc<Document>> {
        self.docs.get(path).cloned()
    }
    pub fn update(&mut self, path: &Path, version: i32, changes: Vec<TextDocumentContentChangeEvent>, enc: Encoding) -> Option<(Arc<Document>, Vec<Edit>)> {
        let doc = self.docs.get_mut(path)?;
        let mut d = (**doc).clone();
        let edits = d.apply_changes(version, changes, enc);
        *doc = Arc::new(d);
        Some((doc.clone(), edits))
    }
    pub fn docs(&self) -> Vec<Arc<Document>> {
        self.docs.values().cloned().collect()
    }
    pub fn snapshot(&self) -> DocSnapshot {
        Arc::new(self.docs.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::Edit;

    #[test]
    fn edit_maps_ranges() {
        let ins = Edit { start: 10, old_end: 10, new_end: 14 };
        assert_eq!(ins.map(2, 10), Some((2, 10)));
        assert_eq!(ins.map(10, 12), Some((14, 16)));
        assert_eq!(ins.map(8, 12), None);
        let del = Edit { start: 10, old_end: 20, new_end: 10 };
        assert_eq!(del.map(20, 25), Some((10, 15)));
        assert_eq!(del.map(15, 25), None);
        assert_eq!(del.map(0, 9), Some((0, 9)));
    }
}
