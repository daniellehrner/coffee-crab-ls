//! Syntax layer: tree-sitter parsing, positions, syntax errors, document symbols.

mod line_index;
mod symbols;
mod errors;
pub mod doc;

pub use line_index::{LineCol, LineIndex};
pub use symbols::{document_symbols, DocSymbol, SymbolKind};
pub use errors::{syntax_errors, SyntaxError};
pub use tree_sitter::{Node, Point, Tree, TreeCursor};

use std::cell::RefCell;

/// Half-open byte range into the source text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct TextRange {
    pub start: u32,
    pub end: u32,
}

impl TextRange {
    pub fn new(start: u32, end: u32) -> Self {
        TextRange { start, end }
    }
    pub fn of(node: Node) -> Self {
        TextRange { start: node.start_byte() as u32, end: node.end_byte() as u32 }
    }
    pub fn contains(&self, offset: u32) -> bool {
        self.start <= offset && offset < self.end
    }
    pub fn contains_inclusive(&self, offset: u32) -> bool {
        self.start <= offset && offset <= self.end
    }
    pub fn len(&self) -> u32 {
        self.end - self.start
    }
    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

pub fn language() -> tree_sitter::Language {
    tree_sitter_java_orchard::LANGUAGE.into()
}

thread_local! {
    static PARSER: RefCell<tree_sitter::Parser> = RefCell::new({
        let mut p = tree_sitter::Parser::new();
        p.set_language(&language()).expect("load java grammar");
        p
    });
}

/// Parses a Java source file. `old` enables incremental reparsing (it must have been
/// `edit`ed to match `text`).
pub fn parse(text: &str, old: Option<&Tree>) -> Tree {
    PARSER.with(|p| p.borrow_mut().parse(text, old)).expect("parser returned no tree")
}

/// Source text of a node.
pub fn text<'a>(node: Node, src: &'a str) -> &'a str {
    &src[node.start_byte()..node.end_byte()]
}

/// First named child of the given kind.
pub fn child_of_kind<'t>(node: Node<'t>, kind: &str) -> Option<Node<'t>> {
    let mut c = node.walk();
    node.named_children(&mut c).find(|n| n.kind() == kind)
}

/// All named children of the given kind.
pub fn children_of_kind<'t>(node: Node<'t>, kind: &str) -> Vec<Node<'t>> {
    let mut c = node.walk();
    node.named_children(&mut c).filter(|n| n.kind() == kind).collect()
}

/// Named children (convenience).
pub fn named_children<'t>(node: Node<'t>) -> Vec<Node<'t>> {
    let mut c = node.walk();
    node.named_children(&mut c).collect()
}

/// Children by field name.
pub fn children_by_field<'t>(node: Node<'t>, field: &str) -> Vec<Node<'t>> {
    let mut c = node.walk();
    node.children_by_field_name(field, &mut c).collect()
}

/// True for comment nodes (which tree-sitter treats as extras).
pub fn is_comment(node: Node) -> bool {
    matches!(node.kind(), "line_comment" | "block_comment")
}

/// Smallest named node covering `offset` (cursor positions sit "between" characters, so
/// an identifier ending exactly at `offset` is also accepted).
pub fn node_at_offset(tree: &Tree, offset: u32) -> Option<Node<'_>> {
    let root = tree.root_node();
    let off = offset as usize;
    let n = root.named_descendant_for_byte_range(off, off)?;
    if n.kind() != "identifier" && n.kind() != "type_identifier" && off > 0 {
        // cursor right after an identifier: prefer it
        if let Some(prev) = root.named_descendant_for_byte_range(off - 1, off - 1) {
            if matches!(prev.kind(), "identifier" | "type_identifier" | "this" | "super")
                && prev.end_byte() == off
            {
                return Some(prev);
            }
        }
    }
    Some(n)
}
