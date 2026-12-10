//! alembic-lsp: a language server for Alembic migration files.
//!
//! When you open a migration, it reads the other migrations in the same folder and
//! - flags duplicate revision ids, parents that don't exist, and multiple heads,
//! - flags docstring "Revision ID / Revises" lines that disagree with the code,
//! - jumps from a `down_revision` to its parent and lists a revision's children,
//! - shows each revision's message, file, parents and children on hover,
//! - marks heads and bases, and names each parent's file, as inlay hints,
//! - offers "point down_revision at <other head>" when two migrations share a parent,
//! - completes revision ids inside `down_revision` and `depends_on`.
//!
//! Nothing is scanned until a migration is opened, and only that folder is read.

mod graph;
mod migration;

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::SystemTime;

use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionParams, CodeActionProviderCapability,
    CompletionItem, CompletionItemKind, CompletionOptions, CompletionParams, CompletionTextEdit,
    DidChangeTextDocumentParams, DidChangeWatchedFilesParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, GotoDefinitionParams, Hover, HoverContents,
    HoverParams, HoverProviderCapability, InitializeParams, InlayHint, InlayHintLabel, InlayHintParams,
    Location, MarkupContent, MarkupKind, OneOf, Position, PublishDiagnosticsParams, Range, ReferenceParams,
    ServerCapabilities, TextDocumentSyncCapability, TextDocumentSyncKind, TextEdit, Uri, WorkspaceEdit,
};

use graph::{File, Graph};
use migration::Literal;

type Res<T> = Result<T, Box<dyn Error + Send + Sync>>;

struct Server {
    /// Text of files open in the editor, which may be newer than what's on disk.
    open: HashMap<PathBuf, String>,
    /// Parsed files from disk, reused while their modification time is unchanged.
    disk: HashMap<PathBuf, (SystemTime, migration::Migration)>,
    /// Migration folders that have had a file opened.
    folders: HashSet<PathBuf>,
    /// Files we've published diagnostics for, per folder, so they can be cleared.
    published: HashMap<PathBuf, HashSet<PathBuf>>,
    watch_files: bool,
}

/// Which string under the cursor, if any.
enum Spot<'a> {
    Revision(&'a Literal),
    Parent(&'a Literal),
    DependsOn(&'a Literal),
}

impl Spot<'_> {
    fn literal(&self) -> &Literal {
        match self {
            Spot::Revision(l) | Spot::Parent(l) | Spot::DependsOn(l) => l,
        }
    }
}

fn main() -> Res<()> {
    let (connection, io_threads) = Connection::stdio();
    let capabilities = ServerCapabilities {
        text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        definition_provider: Some(OneOf::Left(true)),
        references_provider: Some(OneOf::Left(true)),
        inlay_hint_provider: Some(OneOf::Left(true)),
        code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
        completion_provider: Some(CompletionOptions {
            trigger_characters: Some(vec!["'".into(), "\"".into()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let init: InitializeParams = serde_json::from_value(connection.initialize(serde_json::to_value(capabilities)?)?)?;
    let watch_files = init
        .capabilities
        .workspace
        .and_then(|w| w.did_change_watched_files)
        .and_then(|w| w.dynamic_registration)
        .unwrap_or(false);

    let mut server = Server {
        open: HashMap::new(),
        disk: HashMap::new(),
        folders: HashSet::new(),
        published: HashMap::new(),
        watch_files,
    };
    if server.watch_files {
        // Hear about migrations added, removed or changed outside the editor (git pull, `alembic revision`).
        // `initialize()` above already consumed the client's `initialized` notification, so register now.
        let registration = serde_json::json!({ "registrations": [{
            "id": "alembic-lsp-watch",
            "method": "workspace/didChangeWatchedFiles",
            "registerOptions": { "watchers": [{ "globPattern": "**/*.py" }] }
        }]});
        let request = Request::new(RequestId::from(0), "client/registerCapability".into(), registration);
        connection.sender.send(request.into())?;
    }
    server.run(&connection)?;
    drop(connection);
    io_threads.join()?;
    Ok(())
}

fn path_of(uri: &Uri) -> Option<PathBuf> {
    let raw = uri.as_str().strip_prefix("file://")?;
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(&raw[i + 1..i + 3], 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Some(PathBuf::from(String::from_utf8_lossy(&out).into_owned()))
}

fn uri_of(path: &Path) -> Uri {
    let mut s = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    Uri::from_str(&s).expect("percent-encoded file URI is valid")
}

fn contains(range: &Range, pos: Position) -> bool {
    range.start.line == pos.line && range.start.character <= pos.character && pos.character <= range.end.character
}

/// The position just after a literal's closing quote.
fn after_quote(l: &Literal) -> Position {
    Position::new(l.range.end.line, l.range.end.character + 1)
}

impl Server {
    fn run(&mut self, conn: &Connection) -> Res<()> {
        for msg in &conn.receiver {
            match msg {
                Message::Request(req) => {
                    if conn.handle_shutdown(&req)? {
                        return Ok(());
                    }
                    let response = self.handle_request(req);
                    conn.sender.send(response.into())?;
                }
                Message::Notification(note) => self.handle_notification(conn, note)?,
                Message::Response(_) => {}
            }
        }
        Ok(())
    }

    fn handle_notification(&mut self, conn: &Connection, note: Notification) -> Res<()> {
        let refresh = match note.method.as_str() {
            "textDocument/didOpen" => {
                let p: DidOpenTextDocumentParams = serde_json::from_value(note.params)?;
                let Some(path) = path_of(&p.text_document.uri) else { return Ok(()) };
                let m = migration::parse(&p.text_document.text);
                self.open.insert(path.clone(), p.text_document.text);
                let folder = path.parent().map(Path::to_path_buf).unwrap_or_default();
                if m.revision.is_some() && m.has_down_revision {
                    self.folders.insert(folder.clone());
                }
                vec![folder]
            }
            "textDocument/didChange" => {
                let p: DidChangeTextDocumentParams = serde_json::from_value(note.params)?;
                let Some(path) = path_of(&p.text_document.uri) else { return Ok(()) };
                if let Some(change) = p.content_changes.into_iter().last() {
                    self.open.insert(path.clone(), change.text);
                }
                path.parent().map(Path::to_path_buf).into_iter().collect()
            }
            "textDocument/didSave" => {
                let p: DidSaveTextDocumentParams = serde_json::from_value(note.params)?;
                path_of(&p.text_document.uri).and_then(|p| p.parent().map(Path::to_path_buf)).into_iter().collect()
            }
            "textDocument/didClose" => {
                let p: DidCloseTextDocumentParams = serde_json::from_value(note.params)?;
                let Some(path) = path_of(&p.text_document.uri) else { return Ok(()) };
                self.open.remove(&path);
                path.parent().map(Path::to_path_buf).into_iter().collect()
            }
            "workspace/didChangeWatchedFiles" => {
                let p: DidChangeWatchedFilesParams = serde_json::from_value(note.params)?;
                let folders: HashSet<PathBuf> = p
                    .changes
                    .iter()
                    .filter_map(|c| path_of(&c.uri)?.parent().map(Path::to_path_buf))
                    .collect();
                folders.into_iter().collect()
            }
            _ => Vec::new(),
        };
        for folder in refresh {
            if self.folders.contains(&folder) {
                self.publish(conn, &folder)?;
            }
        }
        Ok(())
    }

    /// Reads (or re-reads) every `.py` file in a migrations folder.
    fn graph(&mut self, folder: &Path) -> Graph {
        let mut files = Vec::new();
        let entries = fs::read_dir(folder).into_iter().flatten().flatten();
        let mut paths: HashSet<PathBuf> = entries
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "py"))
            .collect();
        // Include unsaved new files that are open in the editor.
        paths.extend(self.open.keys().filter(|p| p.parent() == Some(folder)).cloned());
        for path in paths {
            let migration = if let Some(text) = self.open.get(&path) {
                migration::parse(text)
            } else {
                let Ok(modified) = fs::metadata(&path).and_then(|m| m.modified()) else { continue };
                match self.disk.get(&path) {
                    Some((at, m)) if *at == modified => m.clone(),
                    _ => {
                        let Ok(text) = fs::read_to_string(&path) else { continue };
                        let m = migration::parse(&text);
                        self.disk.insert(path.clone(), (modified, m.clone()));
                        m
                    }
                }
            };
            files.push(File { path, migration });
        }
        Graph::new(files)
    }

    fn publish(&mut self, conn: &Connection, folder: &Path) -> Res<()> {
        let g = self.graph(folder);
        let before = self.published.remove(folder).unwrap_or_default();
        let mut now = HashSet::new();
        for (i, f) in g.files.iter().enumerate() {
            let diagnostics = g.diagnostics(i, self.open.contains_key(&f.path));
            if !diagnostics.is_empty() || before.contains(&f.path) {
                send_diagnostics(conn, uri_of(&f.path), diagnostics.clone())?;
            }
            if !diagnostics.is_empty() {
                now.insert(f.path.clone());
            }
        }
        // Files that disappeared or stopped being migrations.
        for gone in before.iter().filter(|p| g.index_of(p).is_none()) {
            send_diagnostics(conn, uri_of(gone), Vec::new())?;
        }
        self.published.insert(folder.to_path_buf(), now);
        Ok(())
    }

    fn handle_request(&mut self, req: Request) -> Response {
        let id = req.id.clone();
        let result = match req.method.as_str() {
            "textDocument/hover" => serde_json::from_value(req.params).map(|p| to_json(self.hover(p))),
            "textDocument/definition" => serde_json::from_value(req.params).map(|p| to_json(self.definition(p))),
            "textDocument/references" => serde_json::from_value(req.params).map(|p| to_json(self.references(p))),
            "textDocument/inlayHint" => serde_json::from_value(req.params).map(|p| to_json(self.inlay_hints(p))),
            "textDocument/codeAction" => serde_json::from_value(req.params).map(|p| to_json(self.code_actions(p))),
            "textDocument/completion" => serde_json::from_value(req.params).map(|p| to_json(self.completion(p))),
            _ => return Response::new_err(id, ErrorCode::MethodNotFound as i32, req.method),
        };
        match result {
            Ok(value) => Response::new_ok(id, value),
            Err(err) => Response::new_err(id, ErrorCode::InvalidParams as i32, err.to_string()),
        }
    }

    /// The folder graph and this file's index, if the file is a known migration.
    fn file(&mut self, uri: &Uri) -> Option<(Graph, usize)> {
        let path = path_of(uri)?;
        let folder = path.parent()?.to_path_buf();
        if !self.folders.contains(&folder) {
            return None;
        }
        let g = self.graph(&folder);
        let i = g.index_of(&path)?;
        Some((g, i))
    }

    fn spot(g: &Graph, i: usize, pos: Position) -> Option<Spot<'_>> {
        let m = &g.files[i].migration;
        if let Some(r) = m.revision.as_ref().filter(|r| contains(&r.range, pos)) {
            return Some(Spot::Revision(r));
        }
        if let Some(p) = m.parents.iter().find(|p| contains(&p.range, pos)) {
            return Some(Spot::Parent(p));
        }
        m.depends_on.iter().find(|d| contains(&d.range, pos)).map(Spot::DependsOn)
    }

    fn describe(g: &Graph, revision: &str) -> String {
        let Some(f) = g.file_for(revision) else {
            return match g.defined_by.get(revision) {
                Some(files) => format!(
                    "**{revision}** is defined by {} files: {}",
                    files.len(),
                    files.iter().map(|&j| g.files[j].name()).collect::<Vec<_>>().join(", ")
                ),
                None => format!("**{revision}**: no migration in this folder has this revision"),
            };
        };
        let i = g.index_of(&f.path).unwrap_or_default();
        let m = &f.migration;
        let mut md = format!("**{revision}**");
        if let Some(msg) = &m.message {
            md.push_str(&format!(" — {msg}"));
        }
        md.push_str(&format!("\n\n`{}`", f.name()));
        let parents: Vec<String> = m.parents.iter().map(|p| format!("`{}`", p.value)).collect();
        let children: Vec<String> = g
            .children
            .get(revision)
            .map(|c| c.iter().filter_map(|&j| g.files[j].revision()).map(|r| format!("`{r}`")).collect())
            .unwrap_or_default();
        md.push_str(&format!(
            "\n\nparent{}: {}",
            if parents.len() == 1 { "" } else { "s" },
            if parents.is_empty() { "none (base)".into() } else { parents.join(", ") }
        ));
        md.push_str(&format!(
            "\n\nchild{}: {}",
            if children.len() == 1 { "" } else { "ren" },
            if children.is_empty() { "none (head)".into() } else { children.join(", ") }
        ));
        if g.is_head(i) && g.heads.len() > 1 {
            md.push_str(&format!("\n\n{} heads in this folder", g.heads.len()));
        }
        md
    }

    fn hover(&mut self, p: HoverParams) -> Option<Hover> {
        let pos = p.text_document_position_params.position;
        let (g, i) = self.file(&p.text_document_position_params.text_document.uri)?;
        let spot = Self::spot(&g, i, pos)?;
        Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: Self::describe(&g, &spot.literal().value),
            }),
            range: Some(spot.literal().range),
        })
    }

    fn definition(&mut self, p: GotoDefinitionParams) -> Option<Location> {
        let pos = p.text_document_position_params.position;
        let (g, i) = self.file(&p.text_document_position_params.text_document.uri)?;
        let target = Self::spot(&g, i, pos)?.literal().value.clone();
        let f = g.file_for(&target)?;
        Some(Location::new(uri_of(&f.path), f.migration.revision.as_ref()?.range))
    }

    /// Every place that names this revision: as a parent, in depends_on, and (optionally) its definition.
    fn references(&mut self, p: ReferenceParams) -> Vec<Location> {
        let pos = p.text_document_position.position;
        let Some((g, i)) = self.file(&p.text_document_position.text_document.uri) else { return Vec::new() };
        let Some(spot) = Self::spot(&g, i, pos) else { return Vec::new() };
        let target = spot.literal().value.clone();
        let mut out = Vec::new();
        for f in &g.files {
            let m = &f.migration;
            let defs = m.revision.iter().filter(|_| p.context.include_declaration);
            for l in defs.chain(&m.parents).chain(&m.depends_on).filter(|l| l.value == target) {
                out.push(Location::new(uri_of(&f.path), l.range));
            }
        }
        out
    }

    fn inlay_hints(&mut self, p: InlayHintParams) -> Vec<InlayHint> {
        let Some((g, i)) = self.file(&p.text_document.uri) else { return Vec::new() };
        let m = &g.files[i].migration;
        let mut hints = Vec::new();
        let mut hint = |pos: Position, label: String| {
            hints.push(InlayHint {
                position: pos,
                label: InlayHintLabel::String(label),
                kind: None,
                text_edits: None,
                tooltip: None,
                padding_left: Some(true),
                padding_right: None,
                data: None,
            })
        };
        if let Some(rev) = &m.revision {
            if g.is_head(i) {
                hint(after_quote(rev), if g.heads.len() > 1 { format!("head (1 of {})", g.heads.len()) } else { "head".into() });
            } else if let Some(n) = g.children.get(&rev.value).map(Vec::len).filter(|&n| n > 1) {
                hint(after_quote(rev), format!("{n} children"));
            }
            if m.parents.is_empty() {
                hint(after_quote(rev), "base".into());
            }
        }
        for parent in &m.parents {
            if let Some(f) = g.file_for(&parent.value) {
                hint(after_quote(parent), format!("→ {}", f.name()));
            }
        }
        hints.retain(|h| p.range.start.line <= h.position.line && h.position.line <= p.range.end.line);
        hints
    }

    /// When this file is one of several heads: re-point its single parent at another head.
    fn code_actions(&mut self, p: CodeActionParams) -> Vec<CodeActionOrCommand> {
        let uri = p.text_document.uri;
        let Some((g, i)) = self.file(&uri) else { return Vec::new() };
        let m = &g.files[i].migration;
        if !g.has_conflicting_heads() || !g.is_head(i) {
            return Vec::new();
        }
        let [parent] = m.parents.as_slice() else { return Vec::new() };
        g.heads
            .iter()
            .filter(|&&j| j != i)
            .filter_map(|&j| {
                let head = g.files[j].revision()?;
                let mut edits = vec![TextEdit::new(parent.range, head.to_string())];
                if let Some((_, range)) = &m.header_revises {
                    edits.push(TextEdit::new(*range, head.to_string()));
                }
                Some(CodeActionOrCommand::CodeAction(CodeAction {
                    title: format!("Point down_revision at head `{head}` ({})", g.files[j].name()),
                    kind: Some(CodeActionKind::QUICKFIX),
                    edit: Some(WorkspaceEdit {
                        changes: Some(HashMap::from([(uri.clone(), edits)])),
                        ..Default::default()
                    }),
                    ..Default::default()
                }))
            })
            .collect()
    }

    /// Revision ids inside `down_revision` / `depends_on` strings, heads first.
    fn completion(&mut self, p: CompletionParams) -> Vec<CompletionItem> {
        let pos = p.text_document_position.position;
        let Some((g, i)) = self.file(&p.text_document_position.text_document.uri) else { return Vec::new() };
        let Some(spot) = Self::spot(&g, i, pos) else { return Vec::new() };
        if matches!(spot, Spot::Revision(_)) {
            return Vec::new();
        }
        let range = spot.literal().range;
        let own = g.files[i].revision().unwrap_or_default();
        let mut items: Vec<_> = g
            .files
            .iter()
            .enumerate()
            .filter_map(|(j, f)| Some((j, f, f.revision()?)))
            .filter(|(_, _, rev)| *rev != own)
            .map(|(j, f, rev)| CompletionItem {
                label: rev.to_string(),
                kind: Some(CompletionItemKind::REFERENCE),
                detail: Some(match &f.migration.message {
                    Some(msg) => format!("{} — {msg}", f.name()),
                    None => f.name(),
                }),
                // Heads first, then by file name, last first (usually the newest).
                sort_text: Some(format!("{}{:06}", if g.is_head(j) { 0 } else { 1 }, g.files.len() - j)),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(range, rev.to_string()))),
                ..Default::default()
            })
            .collect();
        items.sort_by(|a, b| a.sort_text.cmp(&b.sort_text));
        items
    }
}

fn to_json<T: serde::Serialize>(value: T) -> serde_json::Value {
    serde_json::to_value(value).unwrap_or(serde_json::Value::Null)
}

fn send_diagnostics(conn: &Connection, uri: Uri, diagnostics: Vec<lsp_types::Diagnostic>) -> Res<()> {
    let params = PublishDiagnosticsParams { uri, diagnostics, version: None };
    conn.sender.send(Notification::new("textDocument/publishDiagnostics".into(), params).into())?;
    Ok(())
}
