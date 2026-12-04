//! Syntax errors from tree-sitter ERROR / MISSING nodes.

use crate::TextRange;
use tree_sitter::{Node, Tree};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxError {
    pub range: TextRange,
    pub message: String,
}

pub fn syntax_errors(tree: &Tree, src: &str) -> Vec<SyntaxError> {
    let mut out = Vec::new();
    if !tree.root_node().has_error() {
        return out;
    }
    collect(tree.root_node(), src, &mut out);
    out
}

fn collect(node: Node, src: &str, out: &mut Vec<SyntaxError>) {
    if node.is_missing() {
        let kind = node.kind();
        out.push(SyntaxError {
            range: TextRange::new(node.start_byte() as u32, node.start_byte() as u32),
            message: format!("missing '{kind}'"),
        });
        return;
    }
    if node.is_error() {
        let text = &src[node.start_byte()..node.end_byte()];
        let snippet: String = text.chars().take(30).collect();
        let snippet = snippet.split('\n').next().unwrap_or("").trim();
        // Report only the first line of the error to keep the squiggle readable.
        let first_line_end = text.find('\n').map(|i| node.start_byte() + i).unwrap_or(node.end_byte());
        out.push(SyntaxError {
            range: TextRange::new(node.start_byte() as u32, first_line_end.max(node.start_byte() + 1).min(node.end_byte()) as u32),
            message: if snippet.is_empty() {
                "syntax error".to_string()
            } else {
                format!("syntax error near '{snippet}'")
            },
        });
        return;
    }
    if !node.has_error() {
        return;
    }
    let mut c = node.walk();
    for ch in node.children(&mut c) {
        collect(ch, src, out);
    }
}
