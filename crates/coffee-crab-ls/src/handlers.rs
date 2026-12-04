//! Request handlers. Everything except document symbols runs on the request pool
//! against a [`Snap`].

use crate::convert::{path_to_uri, uri_to_path, Encoding, PosConv};
use crate::server::Server;
use crate::vfs::DocSnapshot;
use anyhow::Result;
use coffee_crab_analysis::db::TypeId;
use coffee_crab_analysis::sema::Sema;
use coffee_crab_analysis::summary::TypeKind;
use coffee_crab_analysis::symbol::Symbol;
use coffee_crab_analysis::Db;
use coffee_crab_ide::nav::{self, DeclLoc};
use coffee_crab_ide::{hover as ide_hover, libsrc, search, symbols};
use coffee_crab_syntax::{LineIndex, TextRange};
use lsp_types::*;
use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// What a request sees: the database, the open documents and its cancellation flag.
pub struct Snap {
    pub db: Arc<Db>,
    docs: DocSnapshot,
    enc: Encoding,
    pub cancel: Arc<AtomicBool>,
    #[allow(dead_code)]
    root: Option<PathBuf>,
    link_support: bool,
    texts: Mutex<FxHashMap<PathBuf, Arc<(Arc<str>, LineIndex)>>>,
}

impl Snap {
    pub fn new(db: Arc<Db>, docs: DocSnapshot, enc: Encoding, cancel: Arc<AtomicBool>, root: Option<PathBuf>, link_support: bool) -> Snap {
        Snap { db, docs, enc, cancel, root, link_support, texts: Mutex::new(FxHashMap::default()) }
    }

    fn text(&self, path: &Path) -> Option<Arc<(Arc<str>, LineIndex)>> {
        if let Some(t) = self.texts.lock().get(path) {
            return Some(t.clone());
        }
        let text: Arc<str> = match self.docs.get(path) {
            Some(d) => d.text.clone(),
            None => std::fs::read_to_string(path).ok()?.into(),
        };
        let li = LineIndex::new(&text);
        let v = Arc::new((text, li));
        self.texts.lock().insert(path.to_path_buf(), v.clone());
        Some(v)
    }

    /// Path and byte offset of an LSP position.
    pub fn offset(&self, doc: &TextDocumentIdentifier, pos: Position) -> Option<(PathBuf, u32)> {
        let path = uri_to_path(&doc.uri)?;
        let t = self.text(&path)?;
        let off = PosConv::new(&t.0, &t.1, self.enc).offset(pos);
        Some((path, off))
    }

    pub fn range(&self, path: &Path, r: TextRange) -> Option<Range> {
        let t = self.text(path)?;
        Some(PosConv::new(&t.0, &t.1, self.enc).range(r))
    }

    pub fn location(&self, path: &Path, r: TextRange) -> Option<Location> {
        Some(Location { uri: path_to_uri(path), range: self.range(path, r)? })
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------------- document symbols

pub fn document_symbol(s: &mut Server, p: DocumentSymbolParams) -> Result<Option<DocumentSymbolResponse>> {
    let doc = s.doc(&p.text_document.uri)?;
    let conv = doc.conv(s.encoding());
    let syms = coffee_crab_syntax::document_symbols(&doc.tree, &doc.text);
    Ok(Some(DocumentSymbolResponse::Nested(syms.iter().map(|x| to_lsp_symbol(x, &conv)).collect())))
}

fn to_lsp_symbol(s: &coffee_crab_syntax::DocSymbol, conv: &PosConv) -> DocumentSymbol {
    use coffee_crab_syntax::SymbolKind as K;
    let kind = match s.kind {
        K::Class => SymbolKind::CLASS,
        K::Interface => SymbolKind::INTERFACE,
        K::Enum => SymbolKind::ENUM,
        K::Record => SymbolKind::STRUCT,
        K::Annotation => SymbolKind::INTERFACE,
        K::Method => SymbolKind::METHOD,
        K::Constructor => SymbolKind::CONSTRUCTOR,
        K::Field => SymbolKind::FIELD,
        K::Constant => SymbolKind::CONSTANT,
        K::EnumConstant => SymbolKind::ENUM_MEMBER,
        K::RecordComponent => SymbolKind::FIELD,
        K::Package => SymbolKind::PACKAGE,
        K::Initializer => SymbolKind::METHOD,
    };
    #[allow(deprecated)]
    DocumentSymbol {
        name: s.name.clone(),
        detail: s.detail.clone(),
        kind,
        tags: s.deprecated.then(|| vec![SymbolTag::DEPRECATED]),
        deprecated: None,
        range: conv.range(s.range),
        selection_range: conv.range(s.selection),
        children: (!s.children.is_empty()).then(|| s.children.iter().map(|c| to_lsp_symbol(c, conv)).collect()),
    }
}

// ---------------------------------------------------------------------- navigation

fn symbol_at(s: &Snap, p: &TextDocumentPositionParams) -> Option<(Symbol, PathBuf, TextRange)> {
    let (path, off) = s.offset(&p.text_document, p.position)?;
    let (sym, r) = nav::symbol_at(&s.db, &path, off)?;
    Some((sym, path, r))
}

fn goto(s: &Snap, p: &TextDocumentPositionParams, targets: Vec<DeclLoc>) -> Option<GotoDefinitionResponse> {
    if targets.is_empty() {
        return None;
    }
    if s.link_support {
        let (path, off) = s.offset(&p.text_document, p.position)?;
        let origin = nav::symbol_at(&s.db, &path, off).and_then(|(_, r)| s.range(&path, r));
        let links: Vec<LocationLink> = targets
            .iter()
            .filter_map(|d| {
                Some(LocationLink {
                    origin_selection_range: origin,
                    target_uri: path_to_uri(&d.path),
                    target_range: s.range(&d.path, d.full)?,
                    target_selection_range: s.range(&d.path, d.name)?,
                })
            })
            .collect();
        return Some(GotoDefinitionResponse::Link(links));
    }
    let locs: Vec<Location> = targets.iter().filter_map(|d| s.location(&d.path, d.name)).collect();
    Some(if locs.len() == 1 { GotoDefinitionResponse::Scalar(locs.into_iter().next().unwrap()) } else { GotoDefinitionResponse::Array(locs) })
}

pub fn definition(s: &Snap, p: GotoDefinitionParams) -> Result<Option<GotoDefinitionResponse>> {
    let tp = p.text_document_position_params;
    let Some((sym, _, _)) = symbol_at(s, &tp) else { return Ok(None) };
    Ok(nav::declaration(&s.db, &sym).and_then(|d| goto(s, &tp, vec![d])))
}

pub fn declaration(s: &Snap, p: GotoDefinitionParams) -> Result<Option<GotoDefinitionResponse>> {
    definition(s, p)
}

pub fn hover(s: &Snap, p: HoverParams) -> Result<Option<Hover>> {
    let tp = p.text_document_position_params;
    let Some((path, off)) = s.offset(&tp.text_document, tp.position) else { return Ok(None) };
    let Some(h) = ide_hover::hover(&s.db, &path, off) else { return Ok(None) };
    Ok(Some(Hover {
        contents: HoverContents::Markup(MarkupContent { kind: MarkupKind::Markdown, value: h.markdown }),
        range: s.range(&path, h.range),
    }))
}

pub fn references(s: &Snap, p: ReferenceParams) -> Result<Option<Vec<Location>>> {
    let Some((sym, _, _)) = symbol_at(s, &p.text_document_position) else { return Ok(None) };
    let Ok(sites) = search::references(&s.db, &sym, p.context.include_declaration, &s.cancel) else { return Ok(None) };
    Ok(Some(sites.iter().filter_map(|r| s.location(&r.path, r.range)).collect()))
}

pub fn implementation(s: &Snap, p: GotoDefinitionParams) -> Result<Option<GotoDefinitionResponse>> {
    let tp = p.text_document_position_params;
    let Some((sym, _, _)) = symbol_at(s, &tp) else { return Ok(None) };
    Ok(goto(s, &tp, search::implementations(&s.db, &sym)))
}

// ---------------------------------------------------------------------- workspace symbols

fn hit_kind(k: symbols::HitKind) -> SymbolKind {
    use symbols::HitKind as H;
    match k {
        H::Class => SymbolKind::CLASS,
        H::Interface | H::Annotation => SymbolKind::INTERFACE,
        H::Enum => SymbolKind::ENUM,
        H::Record => SymbolKind::STRUCT,
        H::Method => SymbolKind::METHOD,
        H::Field => SymbolKind::FIELD,
        H::Constant => SymbolKind::CONSTANT,
        H::EnumConstant => SymbolKind::ENUM_MEMBER,
    }
}

pub fn workspace_symbol(s: &Snap, p: WorkspaceSymbolParams) -> Result<Option<WorkspaceSymbolResponse>> {
    let hits = symbols::workspace_symbols(&s.db, &p.query, 100);
    let mut out = Vec::with_capacity(hits.len());
    for h in hits {
        if s.cancelled() {
            break;
        }
        let loc = match &h.loc {
            symbols::HitLoc::Source { path, range } => s.location(path, *range),
            symbols::HitLoc::Lib { archive, entry } => {
                nav::declaration(&s.db, &Symbol::Type(TypeId::Lib { archive: *archive, entry: *entry })).and_then(|d| s.location(&d.path, d.name))
            }
        };
        let Some(loc) = loc else { continue };
        out.push(WorkspaceSymbol {
            name: h.name,
            kind: hit_kind(h.kind),
            tags: h.deprecated.then(|| vec![SymbolTag::DEPRECATED]),
            container_name: Some(h.container),
            location: OneOf::Left(loc),
            data: None,
        });
    }
    Ok(Some(WorkspaceSymbolResponse::Nested(out)))
}

// ---------------------------------------------------------------------- hierarchies

fn type_kind(k: TypeKind) -> SymbolKind {
    match k {
        TypeKind::Class => SymbolKind::CLASS,
        TypeKind::Interface | TypeKind::Annotation => SymbolKind::INTERFACE,
        TypeKind::Enum => SymbolKind::ENUM,
        TypeKind::Record => SymbolKind::STRUCT,
    }
}

/// Name, kind and detail of a symbol for hierarchy items.
fn describe(sema: &Sema, sym: &Symbol) -> Option<(String, SymbolKind, String)> {
    Some(match sym {
        Symbol::Type(t) => {
            let h = sema.header(*t);
            let name = if h.anonymous { format!("new {}() {{...}}", h.supertypes().next().map(|s| sema.display(s)).unwrap_or_default()) } else { h.name.to_string() };
            let detail = match h.outer {
                Some(o) => sema.header(o).qualified.to_string(),
                None => sema.package_of(*t).to_string(),
            };
            (name, type_kind(h.kind), detail)
        }
        Symbol::Method(m) => {
            let members = sema.members(m.owner);
            let mi = members.methods.get(m.index as usize)?;
            let h = sema.header(m.owner);
            let params: Vec<String> = mi.params.iter().map(|p| sema.display(&sema.erasure(p))).collect();
            let name = if mi.is_ctor { h.name.to_string() } else { mi.name.to_string() };
            (format!("{name}({})", params.join(", ")), if mi.is_ctor { SymbolKind::CONSTRUCTOR } else { SymbolKind::METHOD }, h.qualified.to_string())
        }
        Symbol::Field(f) => {
            let members = sema.members(f.owner);
            let fi = members.fields.get(f.index as usize)?;
            (fi.name.to_string(), SymbolKind::FIELD, sema.header(f.owner).qualified.to_string())
        }
        _ => return None,
    })
}

struct Item {
    name: String,
    kind: SymbolKind,
    detail: String,
    uri: Uri,
    range: Range,
    selection: Range,
    data: serde_json::Value,
}

fn item(s: &Snap, sym: &Symbol) -> Option<Item> {
    let sema = Sema::new(&s.db);
    let (name, kind, detail) = describe(&sema, sym)?;
    let d = nav::declaration(&s.db, sym)?;
    let selection = s.range(&d.path, d.name)?;
    let mut range = s.range(&d.path, d.full)?;
    if !(range.start <= selection.start && selection.end <= range.end) {
        range = selection;
    }
    Some(Item { name, kind, detail, uri: path_to_uri(&d.path), range, selection, data: nav::symbol_to_json(sym)? })
}

fn type_item(s: &Snap, t: TypeId) -> Option<TypeHierarchyItem> {
    let i = item(s, &Symbol::Type(t))?;
    Some(TypeHierarchyItem { name: i.name, kind: i.kind, tags: None, detail: Some(i.detail), uri: i.uri, range: i.range, selection_range: i.selection, data: Some(i.data) })
}

fn call_item(s: &Snap, sym: &Symbol) -> Option<CallHierarchyItem> {
    let i = item(s, sym)?;
    Some(CallHierarchyItem { name: i.name, kind: i.kind, tags: None, detail: Some(i.detail), uri: i.uri, range: i.range, selection_range: i.selection, data: Some(i.data) })
}

pub fn type_hierarchy_prepare(s: &Snap, p: TypeHierarchyPrepareParams) -> Result<Option<Vec<TypeHierarchyItem>>> {
    let Some((sym, _, _)) = symbol_at(s, &p.text_document_position_params) else { return Ok(None) };
    let t = match sym {
        Symbol::Type(t) => t,
        Symbol::Method(m) => m.owner, // a constructor call: its class
        _ => return Ok(None),
    };
    Ok(type_item(s, t).map(|i| vec![i]))
}

fn item_type(data: &Option<serde_json::Value>) -> Option<TypeId> {
    match nav::symbol_from_json(data.as_ref()?)? {
        Symbol::Type(t) => Some(t),
        _ => None,
    }
}

pub fn type_hierarchy_supertypes(s: &Snap, p: TypeHierarchySupertypesParams) -> Result<Option<Vec<TypeHierarchyItem>>> {
    let Some(t) = item_type(&p.item.data) else { return Ok(None) };
    Ok(Some(search::supertypes(&s.db, t).into_iter().filter_map(|x| type_item(s, x)).collect()))
}

pub fn type_hierarchy_subtypes(s: &Snap, p: TypeHierarchySubtypesParams) -> Result<Option<Vec<TypeHierarchyItem>>> {
    let Some(t) = item_type(&p.item.data) else { return Ok(None) };
    Ok(Some(search::direct_subtypes(&s.db, t).into_iter().filter_map(|x| type_item(s, x)).collect()))
}

pub fn call_hierarchy_prepare(s: &Snap, p: CallHierarchyPrepareParams) -> Result<Option<Vec<CallHierarchyItem>>> {
    let Some((sym, _, _)) = symbol_at(s, &p.text_document_position_params) else { return Ok(None) };
    if !matches!(sym, Symbol::Method(_)) {
        return Ok(None);
    }
    Ok(call_item(s, &sym).map(|i| vec![i]))
}

pub fn call_hierarchy_incoming(s: &Snap, p: CallHierarchyIncomingCallsParams) -> Result<Option<Vec<CallHierarchyIncomingCall>>> {
    let Some(Symbol::Method(m)) = p.item.data.as_ref().and_then(nav::symbol_from_json) else { return Ok(None) };
    let Ok(calls) = search::incoming_calls(&s.db, m, &s.cancel) else { return Ok(None) };
    let out = calls
        .iter()
        .filter_map(|(c, path, ranges)| {
            Some(CallHierarchyIncomingCall { from: call_item(s, c)?, from_ranges: ranges.iter().filter_map(|r| s.range(path, *r)).collect() })
        })
        .collect();
    Ok(Some(out))
}

pub fn call_hierarchy_outgoing(s: &Snap, p: CallHierarchyOutgoingCallsParams) -> Result<Option<Vec<CallHierarchyOutgoingCall>>> {
    let Some(Symbol::Method(m)) = p.item.data.as_ref().and_then(nav::symbol_from_json) else { return Ok(None) };
    let calls = search::outgoing_calls(&s.db, m);
    let out = calls
        .iter()
        .filter_map(|(c, path, ranges)| {
            Some(CallHierarchyOutgoingCall { to: call_item(s, c)?, from_ranges: ranges.iter().filter_map(|r| s.range(path, *r)).collect() })
        })
        .collect();
    Ok(Some(out))
}

#[allow(dead_code)]
fn _mirror(db: &Db, a: coffee_crab_analysis::db::ArchiveId, b: &str) -> Option<(PathBuf, bool)> {
    libsrc::mirror(db, a, b)
}
