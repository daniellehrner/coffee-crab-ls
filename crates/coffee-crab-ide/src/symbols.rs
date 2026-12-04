//! Workspace symbol search: source types and members, and library types, matched by
//! prefix or CamelHumps (`BCo` finds `BuildCommand`).

use coffee_crab_analysis::db::{ArchiveId, Db, TypeId};
use coffee_crab_analysis::sema::Sema;
use coffee_crab_analysis::summary::{flags, TypeKind};
use coffee_crab_syntax::TextRange;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitKind {
    Class,
    Interface,
    Enum,
    Record,
    Annotation,
    Method,
    Field,
    Constant,
    EnumConstant,
}

#[derive(Clone, Debug)]
pub enum HitLoc {
    Source { path: PathBuf, range: TextRange },
    /// A library class; its location needs the source mirror (resolved on demand).
    Lib { archive: ArchiveId, entry: u32 },
}

#[derive(Clone, Debug)]
pub struct SymbolHit {
    pub name: String,
    pub kind: HitKind,
    pub container: String,
    pub deprecated: bool,
    pub loc: HitLoc,
    score: i32,
}

fn kind_of(k: TypeKind) -> HitKind {
    match k {
        TypeKind::Class => HitKind::Class,
        TypeKind::Interface => HitKind::Interface,
        TypeKind::Enum => HitKind::Enum,
        TypeKind::Record => HitKind::Record,
        TypeKind::Annotation => HitKind::Annotation,
    }
}

pub fn workspace_symbols(db: &Db, query: &str, limit: usize) -> Vec<SymbolHit> {
    let query = query.trim();
    let (cont_q, name_q) = match query.rfind('.') {
        Some(i) => (query[..i].to_ascii_lowercase(), &query[i + 1..]),
        None => (String::new(), query),
    };
    if name_q.is_empty() && cont_q.is_empty() {
        return vec![];
    }
    let cont_ok = |c: &str| cont_q.is_empty() || c.to_ascii_lowercase().contains(&cont_q);
    let mut hits: Vec<SymbolHit> = Vec::new();
    {
        let idx = db.index.read();
        for e in idx.files.iter().flatten().filter(|e| !e.detached) {
            let s = &e.summary;
            for t in s.types.iter().filter(|t| !t.local && !t.anonymous) {
                let container = match t.outer {
                    Some(o) => s.types[o as usize].qualified.to_string(),
                    None => s.package.to_string(),
                };
                if let Some(score) = match_score(name_q, &t.name).filter(|_| cont_ok(&container)) {
                    hits.push(SymbolHit {
                        name: t.name.to_string(),
                        kind: kind_of(t.kind),
                        container,
                        deprecated: t.flags & flags::DEPRECATED != 0,
                        loc: HitLoc::Source { path: e.path.clone(), range: t.name_range },
                        score: score + 3000,
                    });
                }
                if name_q.len() < 2 {
                    continue;
                }
                let tcont = t.qualified.as_str();
                if !cont_ok(tcont) {
                    continue;
                }
                for m in t.methods.iter().filter(|m| !m.is_ctor) {
                    if let Some(score) = match_score(name_q, &m.name) {
                        hits.push(SymbolHit {
                            name: format!("{}()", m.name),
                            kind: HitKind::Method,
                            container: tcont.to_string(),
                            deprecated: m.flags & flags::DEPRECATED != 0,
                            loc: HitLoc::Source { path: e.path.clone(), range: m.name_range },
                            score: score + 2900,
                        });
                    }
                }
                for f in &t.fields {
                    if let Some(score) = match_score(name_q, &f.name) {
                        let kind = if f.flags & flags::ENUM_CONSTANT != 0 {
                            HitKind::EnumConstant
                        } else if f.flags & (flags::STATIC | flags::FINAL) == flags::STATIC | flags::FINAL {
                            HitKind::Constant
                        } else {
                            HitKind::Field
                        };
                        hits.push(SymbolHit {
                            name: f.name.to_string(),
                            kind,
                            container: tcont.to_string(),
                            deprecated: f.flags & flags::DEPRECATED != 0,
                            loc: HitLoc::Source { path: e.path.clone(), range: f.name_range },
                            score: score + 2900,
                        });
                    }
                }
            }
        }
    }
    // library classes (by binary name)
    let mut lib_hits: Vec<SymbolHit> = Vec::new();
    for (ai, a) in db.libs.archives.iter().enumerate() {
        for (binary, entry) in a.classes.iter() {
            let (pkg, simple_path) = match binary.rfind('/') {
                Some(i) => (&binary[..i], &binary[i + 1..]),
                None => ("", &binary[..]),
            };
            let simple = simple_path.rsplit('$').next().unwrap_or(simple_path);
            if simple_path.split('$').any(|p| p.is_empty() || p.as_bytes()[0].is_ascii_digit()) {
                continue;
            }
            let Some(score) = match_score(name_q, simple) else { continue };
            let outer = simple_path.rfind('$').map(|i| &simple_path[..i]);
            let container = match outer {
                Some(o) => format!("{}.{}", pkg.replace('/', "."), o.replace('$', ".")),
                None => pkg.replace('/', "."),
            };
            if !cont_ok(&container) {
                continue;
            }
            lib_hits.push(SymbolHit {
                name: simple.to_string(),
                kind: HitKind::Class,
                container,
                deprecated: false,
                loc: HitLoc::Lib { archive: ArchiveId(ai as u32), entry: *entry },
                score,
            });
        }
    }
    let order = |a: &SymbolHit, b: &SymbolHit| b.score.cmp(&a.score).then(a.name.len().cmp(&b.name.len())).then(a.name.cmp(&b.name)).then(a.container.cmp(&b.container));
    lib_hits.sort_by(order);
    lib_hits.dedup_by(|a, b| a.name == b.name && a.container == b.container);
    lib_hits.truncate(limit);
    hits.extend(lib_hits);
    hits.sort_by(order);
    hits.truncate(limit);
    // library kinds need the class file: only for what is returned
    let sema = Sema::new(db);
    for h in hits.iter_mut() {
        if let HitLoc::Lib { archive, entry } = h.loc {
            let info = sema.header(TypeId::Lib { archive, entry });
            h.kind = kind_of(info.kind);
            h.deprecated = info.flags & flags::DEPRECATED != 0;
        }
    }
    hits
}

fn is_word_start(n: &[char], j: usize) -> bool {
    if j == 0 {
        return true;
    }
    let (p, c) = (n[j - 1], n[j]);
    (c.is_uppercase() && !p.is_uppercase()) || (!p.is_alphanumeric() && c.is_alphanumeric()) || (c.is_ascii_digit() && !p.is_ascii_digit())
        // `HTTPServer`: the `S` starts a word
        || (c.is_uppercase() && p.is_uppercase() && n.get(j + 1).is_some_and(|x| x.is_lowercase()))
}

/// Match score of `query` against `name`: prefix (case-insensitive) or CamelHumps;
/// `None` if it does not match.
pub fn match_score(query: &str, name: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let lq = query.to_lowercase();
    let ln = name.to_lowercase();
    if ln == lq {
        return Some(if name == query { 1200 } else { 1100 });
    }
    if ln.starts_with(&lq) {
        return Some(1000 + if name.starts_with(query) { 50 } else { 0 } - (name.len() as i32 - query.len() as i32).min(200));
    }
    let q: Vec<char> = query.chars().collect();
    let n: Vec<char> = name.chars().collect();
    fn go(q: &[char], n: &[char], qi: usize, ni: usize, cont: bool, budget: &mut u32) -> Option<i32> {
        if qi == q.len() {
            return Some(0);
        }
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        for j in ni..n.len() {
            let continuing = cont && j == ni;
            if !(continuing || is_word_start(n, j)) {
                continue;
            }
            // an upper-case query letter must start a word
            if q[qi].is_uppercase() && !is_word_start(n, j) {
                continue;
            }
            if q[qi].to_lowercase().eq(n[j].to_lowercase()) {
                if let Some(s) = go(q, n, qi + 1, j + 1, true, budget) {
                    return Some(s + if continuing { 2 } else { 1 } - (j - ni) as i32 / 4);
                }
            }
        }
        None
    }
    let mut budget = 2000;
    go(&q, &n, 0, 0, false, &mut budget).map(|s| 500 + s * 4 - n.len() as i32 / 2)
}

#[cfg(test)]
mod tests {
    use super::match_score;

    #[test]
    fn camel_humps() {
        assert!(match_score("BCo", "BuildCommand").is_some());
        assert!(match_score("bcom", "BuildCommand").is_some());
        assert!(match_score("BuildCom", "BuildCommand").is_some());
        assert!(match_score("PTr", "PendingTransaction").is_some());
        assert!(match_score("ommand", "BuildCommand").is_none());
        assert!(match_score("HSer", "HTTPServer").is_some());
        assert!(match_score("buildc", "BuildCommand").unwrap() > match_score("BCo", "BuildCommand").unwrap());
        assert!(match_score("Build", "Build").unwrap() > match_score("Build", "BuildCommand").unwrap());
    }
}
