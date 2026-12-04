//! Rendering doc comments as Markdown: classic Javadoc (HTML with inline and block
//! tags) and JEP 467 Markdown comments (`///`).

use coffee_crab_syntax::doc::DocComment;

pub fn to_markdown(doc: &DocComment) -> String {
    match doc {
        DocComment::Javadoc(raw) => javadoc(raw),
        DocComment::Markdown(raw) => markdown_comment(raw),
    }
}

fn markdown_comment(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().map(|l| l.trim_start().strip_prefix("///").unwrap_or(l)).collect();
    // remove the common leading indentation
    let indent = lines.iter().filter(|l| !l.trim().is_empty()).map(|l| l.len() - l.trim_start().len()).min().unwrap_or(0);
    let body: Vec<&str> = lines.iter().map(|l| if l.len() >= indent { &l[indent..] } else { l.trim_start() }).collect();
    let (main, tags) = split_block_tags(&body);
    let mut out = inline_tags(&main.join("\n"), false).trim_end().to_string();
    render_block_tags(&tags, &mut out, false);
    out.trim().to_string()
}

/// Comment body lines without the `/**`, `*/` and leading `*`.
fn javadoc_lines(raw: &str) -> Vec<String> {
    let inner = raw.strip_prefix("/**").unwrap_or(raw);
    let inner = inner.strip_suffix("*/").unwrap_or(inner);
    inner
        .lines()
        .map(|l| {
            let t = l.trim_start();
            match t.strip_prefix('*') {
                Some(r) if !r.starts_with('/') => r.strip_prefix(' ').unwrap_or(r).to_string(),
                _ => t.to_string(),
            }
        })
        .collect()
}

fn javadoc(raw: &str) -> String {
    let lines = javadoc_lines(raw);
    let refs: Vec<&str> = lines.iter().map(|s| s.as_str()).collect();
    let (main, tags) = split_block_tags(&refs);
    let mut out = collapse_blank_lines(&render(&main.join("\n"), true)).trim_end().to_string();
    render_block_tags(&tags, &mut out, true);
    out.trim().to_string()
}

/// Splits the main description from the block tags (`@param` ...), outside `<pre>`.
fn split_block_tags<'a>(lines: &[&'a str]) -> (Vec<&'a str>, Vec<(String, String)>) {
    let mut main = Vec::new();
    let mut tags: Vec<(String, String)> = Vec::new();
    let mut in_pre = false;
    let mut in_fence = false;
    for l in lines {
        let t = l.trim_start();
        if t.starts_with("```") {
            in_fence = !in_fence;
        }
        if t.contains("<pre") {
            in_pre = true;
        }
        if t.contains("</pre>") {
            in_pre = false;
        }
        if !in_pre && !in_fence && t.starts_with('@') && t.len() > 1 && t.as_bytes()[1].is_ascii_alphabetic() {
            let name: String = t[1..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
            let rest = t[1 + name.len()..].trim().to_string();
            tags.push((name, rest));
            continue;
        }
        match tags.last_mut() {
            Some((_, text)) => {
                text.push('\n');
                text.push_str(l);
            }
            None => main.push(*l),
        }
    }
    (main, tags)
}

fn render_block_tags(tags: &[(String, String)], out: &mut String, html: bool) {
    let conv = |s: &str| render(s, html).trim().replace('\n', " ");
    let mut section = |title: &str, items: Vec<String>| {
        if items.is_empty() {
            return;
        }
        out.push_str(&format!("\n\n**{title}**"));
        if items.len() == 1 && !items[0].starts_with("- ") {
            out.push(' ');
            out.push_str(&items[0]);
        } else {
            for i in items {
                out.push('\n');
                out.push_str(&i);
            }
        }
    };
    let split1 = |s: &str| -> (String, String) {
        let s = s.trim();
        match s.find(char::is_whitespace) {
            Some(i) => (s[..i].to_string(), s[i..].trim().to_string()),
            None => (s.to_string(), String::new()),
        }
    };
    let pick = |name: &'static str| tags.iter().filter(move |(n, _)| n == name).map(|(_, t)| t.as_str());
    let item = |code: &str, desc: &str| if desc.is_empty() { format!("- `{code}`") } else { format!("- `{code}` – {desc}") };
    section("Deprecated:", pick("deprecated").map(conv).collect());
    section(
        "Params:",
        pick("param")
            .map(|t| {
                let (n, d) = split1(t);
                item(&n, &conv(&d))
            })
            .collect(),
    );
    section("Returns:", pick("return").map(conv).collect());
    section(
        "Throws:",
        pick("throws")
            .chain(pick("exception"))
            .map(|t| {
                let (n, d) = split1(t);
                item(&n, &conv(&d))
            })
            .collect(),
    );
    for (tag, title) in [("apiNote", "API Note:"), ("implSpec", "Implementation Requirements:"), ("implNote", "Implementation Note:")] {
        section(title, pick(tag).map(conv).collect());
    }
    section("See:", pick("see").map(|t| conv(&see_ref(t))).collect());
    section("Since:", pick("since").map(conv).collect());
}

fn see_ref(t: &str) -> String {
    let t = t.trim();
    if t.starts_with('"') || t.starts_with('<') {
        return t.to_string();
    }
    let (r, label) = split_ref(t);
    if label.is_empty() { format!("`{}`", link_target(r)) } else { label.to_string() }
}

fn link_target(r: &str) -> String {
    let r = r.trim();
    match r.strip_prefix('#') {
        Some(m) => m.to_string(),
        None => r.replace('#', "."),
    }
}

/// Expands inline tags (`{@code}`, `{@link}`, ...) without HTML processing (Markdown
/// comments).
fn inline_tags(s: &str, html: bool) -> String {
    render(s, html)
}

/// One pass over doc text: inline tags (balanced braces) and, for Javadoc, HTML tags
/// and entities. Text inside `<pre>` is kept verbatim.
fn render(s: &str, html: bool) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    let mut in_pre = false;
    while i < b.len() {
        if b[i] == b'{' && b.get(i + 1) == Some(&b'@') {
            let Some(j) = matching_brace(b, i) else {
                out.push_str(&s[i..]);
                break;
            };
            inline_tag(&s[i + 2..j], html, in_pre, &mut out);
            i = j + 1;
            continue;
        }
        if html && b[i] == b'<' {
            if let Some(gt) = s[i..].find('>') {
                let tag = &s[i + 1..i + gt];
                let closing = tag.starts_with('/');
                let name: String = tag.trim_start_matches('/').chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
                if !name.is_empty() && !tag.contains('<') {
                    i += gt + 1;
                    if in_pre && !(closing && name == "pre") {
                        if !matches!(name.as_str(), "code" | "b" | "i" | "em" | "strong" | "span") {
                            out.push('<');
                            out.push_str(tag);
                            out.push('>');
                        }
                        continue;
                    }
                    html_tag(&name, closing, &mut out);
                    if name == "pre" {
                        in_pre = !closing;
                        if in_pre {
                            // `<pre>{@code` / newline right after the tag
                            while i < b.len() && (b[i] == b'\n' || b[i] == b' ') {
                                i += 1;
                            }
                        }
                    }
                    continue;
                }
            }
        }
        if html && b[i] == b'&' {
            if let Some(semi) = s[i..].find(';').filter(|k| *k <= 8) {
                let ent = &s[i..=i + semi];
                let rep = match ent {
                    "&lt;" => Some("<"),
                    "&gt;" => Some(">"),
                    "&amp;" => Some("&"),
                    "&quot;" => Some("\""),
                    "&nbsp;" => Some(" "),
                    "&#64;" => Some("@"),
                    "&apos;" | "&#39;" => Some("'"),
                    _ => None,
                };
                if let Some(r) = rep {
                    out.push_str(r);
                    i += semi + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    if in_pre {
        out.push_str("\n```\n");
    }
    out
}

fn matching_brace(b: &[u8], start: usize) -> Option<usize> {
    let mut depth = 0;
    for (j, c) in b.iter().enumerate().skip(start) {
        match c {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
    }
    None
}

fn inline_tag(inner: &str, html: bool, in_pre: bool, out: &mut String) {
    let tag: String = inner.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
    let arg = inner[tag.len()..].trim_start_matches([' ', '\t']);
    let arg_t = arg.trim();
    match tag.as_str() {
        "code" if in_pre || arg_t.contains('\n') => out.push_str(arg.trim_matches('\n').trim_end()),
        "code" => out.push_str(&code_span(arg_t)),
        "literal" => out.push_str(&if html { escape_md(arg_t) } else { arg_t.to_string() }),
        "link" | "linkplain" => {
            let (r, label) = split_ref(arg_t);
            if !label.is_empty() {
                out.push_str(label);
            } else if tag == "link" {
                out.push_str(&code_span(&link_target(r)));
            } else {
                out.push_str(&link_target(r));
            }
        }
        "value" => out.push_str(&code_span(&link_target(arg_t))),
        "inheritDoc" => {}
        "snippet" => {
            let body = arg.split_once(':').map(|(_, b)| b).unwrap_or(arg);
            out.push_str("\n```java\n");
            out.push_str(body.trim_matches('\n'));
            out.push_str("\n```\n");
        }
        _ => out.push_str(arg_t),
    }
}

/// `Foo#bar(int, String) label` -> (`Foo#bar(int, String)`, `label`).
fn split_ref(arg: &str) -> (&str, &str) {
    let ws = arg.find(char::is_whitespace);
    let paren = arg.find('(');
    match (ws, paren) {
        (Some(k), Some(p)) if p < k => match arg.find(')') {
            Some(c) => (&arg[..=c], arg[c + 1..].trim()),
            None => (arg, ""),
        },
        (Some(k), _) => (&arg[..k], arg[k..].trim()),
        _ => (arg, ""),
    }
}

fn html_tag(name: &str, closing: bool, out: &mut String) {
    match (name, closing) {
        ("p", false) => out.push_str("\n\n"),
        ("br", _) => out.push_str("  \n"),
        ("pre", false) => out.push_str("\n```java\n"),
        ("pre", true) => {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("```\n");
        }
        ("code" | "tt" | "var" | "samp" | "kbd", _) => out.push('`'),
        ("b" | "strong", _) => out.push_str("**"),
        ("i" | "em" | "cite" | "dfn", _) => out.push('*'),
        ("ul" | "ol" | "dl" | "table", _) => out.push('\n'),
        ("li", false) => out.push_str("\n- "),
        ("dt", false) => out.push_str("\n- **"),
        ("dt", true) => out.push_str("**"),
        ("dd", false) => out.push(' '),
        ("tr", false) => out.push('\n'),
        ("td" | "th", false) => out.push_str(" | "),
        ("blockquote", false) => out.push_str("\n> "),
        ("hr", _) => out.push_str("\n\n---\n\n"),
        (h, c) if h.len() == 2 && h.starts_with('h') && h.as_bytes()[1].is_ascii_digit() => out.push_str(if c { "\n\n" } else { "\n\n#### " }),
        _ => {} // a, span, div, ...: the text only
    }
}

fn code_span(s: &str) -> String {
    let s = s.replace('\n', " ");
    if s.contains('`') { format!("`` {s} ``") } else { format!("`{s}`") }
}

fn escape_md(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '*' | '_' | '`' | '<' | '>' | '[' | ']') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

/// Collapses runs of blank lines and trailing spaces outside code blocks.
fn collapse_blank_lines(s: &str) -> String {
    let mut res = String::with_capacity(s.len());
    let mut blank = 0;
    let mut fence = false;
    for line in s.lines() {
        let is_fence = line.trim_start().starts_with("```");
        if !fence && !is_fence && line.trim().is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        if is_fence {
            fence = !fence;
        }
        if fence && !is_fence {
            res.push_str(line);
        } else {
            res.push_str(line.trim_end());
        }
        res.push('\n');
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javadoc_basic() {
        let raw = "/**\n * Returns the {@code size} of a {@link java.util.List}.\n *\n * <p>Second para with <b>bold</b>.\n * <pre>{@code\n * List<String> l = List.of();\n * }</pre>\n *\n * @param a the first\n * @return the result\n * @throws IllegalStateException if bad\n */";
        let md = to_markdown(&DocComment::Javadoc(raw.into()));
        assert!(md.contains("Returns the `size` of a `java.util.List`."), "{md}");
        assert!(md.contains("Second para with **bold**."), "{md}");
        assert!(md.contains("```java\nList<String> l = List.of();"), "{md}");
        assert!(md.contains("**Params:** - `a` – the first") || md.contains("**Params:**\n- `a` – the first"), "{md}");
        assert!(md.contains("**Returns:** the result"), "{md}");
        assert!(md.contains("`IllegalStateException` – if bad"), "{md}");
    }

    #[test]
    fn link_labels() {
        let md = to_markdown(&DocComment::Javadoc("/** See {@link Foo#bar(int, String) the bar} and {@link #baz}. */".into()));
        assert_eq!(md, "See the bar and `baz`.");
    }

    #[test]
    fn markdown_comment() {
        let md = to_markdown(&DocComment::Markdown("/// Hello **world**.\n///\n/// @param x the x".into()));
        assert!(md.starts_with("Hello **world**."), "{md}");
        assert!(md.contains("`x` – the x"), "{md}");
    }
}
