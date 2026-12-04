//! Doc comment extraction.

use tree_sitter::Node;

/// Kind of documentation comment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocComment {
    /// Classic `/** ... */` Javadoc (raw text including delimiters).
    Javadoc(String),
    /// JEP 467 Markdown comment: consecutive `///` lines (raw text).
    Markdown(String),
}

/// Finds the doc comment attached to a declaration node.
pub fn doc_comment(decl: Node, src: &str) -> Option<DocComment> {
    // Annotations live inside `modifiers`; a doc comment between annotations and the
    // declaration keyword would be a child of the modifiers node, so look there too.
    let mut prev = decl.prev_sibling();
    // Skip non-doc comments directly before the declaration (e.g. `// NOSONAR`).
    let mut md_lines: Vec<&str> = Vec::new();
    while let Some(p) = prev {
        match p.kind() {
            "block_comment" => {
                let t = &src[p.start_byte()..p.end_byte()];
                if t.starts_with("/**") && md_lines.is_empty() {
                    return Some(DocComment::Javadoc(t.to_string()));
                }
                break;
            }
            "line_comment" => {
                let t = &src[p.start_byte()..p.end_byte()];
                if t.starts_with("///") {
                    md_lines.push(t);
                } else if !md_lines.is_empty() {
                    break;
                }
            }
            _ => break,
        }
        prev = p.prev_sibling();
    }
    if !md_lines.is_empty() {
        md_lines.reverse();
        return Some(DocComment::Markdown(md_lines.join("\n")));
    }
    // Doc comment placed after annotations: first child comment inside modifiers.
    if let Some(m) = decl.named_child(0).filter(|m| m.kind() == "modifiers") {
        let mut c = m.walk();
        for ch in m.children(&mut c) {
            if ch.kind() == "block_comment" {
                let t = &src[ch.start_byte()..ch.end_byte()];
                if t.starts_with("/**") {
                    return Some(DocComment::Javadoc(t.to_string()));
                }
            }
        }
    }
    None
}
