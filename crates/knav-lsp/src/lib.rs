pub mod folding;
pub mod uri;
pub mod utf16;

use anyhow::Result;
use knav_index::{BuildOptions, DeclId, FileId, WorkspaceIndex};
use knav_project::{ModuleId, WorkspaceModel};
use knav_resolve::{
    android_resource_at_xml, android_xml_rename_span, call_hierarchy_incoming,
    completion::complete_android_xml_at,
    call_hierarchy_outgoing, can_rename_at, code_actions_at_with_overlays,
    collect_semantic_tokens, complete_at, find_android_xml_references, find_implementations,
    find_references, format_decl_signature_for_lang, hover_at, inlay_hints, inlay_hints_with_source,
    plan_android_resource_rename, plan_rename, resolve_android_xml_at, resolve_at,
    resolve_at_with_mode, resolve_occurrence_with_mode, resolve_type_definition, safe_delete_action,
    safe_delete_title, signature_help_at, type_hierarchy_subtypes, type_hierarchy_supertypes,
    CodeActionEdit, CompletionKind, ResolveMode, ResolvedTarget, SemanticTokenSpan, SuggestionKind,
    SEMANTIC_TOKEN_MODIFIERS, SEMANTIC_TOKEN_TYPES,
};
use knav_resolve::semantic_tokens::collect_semantic_tokens_in_range;
use knav_syntax::{DeclKind, IdentOccurrence, OccKind, SourceLanguage, TextSpan};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub use uri::{path_to_uri, uri_to_path};

/// Upper bound on the estimated cost of an eager Safe Delete (see
/// [`LspEngine::estimated_safe_delete_work`]). Past it the handler returns the cheap
/// unresolved title instead of running a workspace reference search.
const SAFE_DELETE_EAGER_WORK_BUDGET: usize = 50_000;

/// Hard cap on syntax diagnostics per file so one badly broken buffer cannot flood the
/// client or the main loop (#507).
const MAX_SYNTAX_DIAGNOSTICS: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HierarchyData {
    file: u32,
    idx: u32,
    #[serde(default)]
    fqn: String,
}

/// Open buffer for a document that has no filesystem path (VS Code `untitled:`, Neovim unnamed
/// buffers). The text is kept here and only materialized into a transient external index file
/// when a text-only feature (completion/hover/signature help) asks for it (#320).
#[derive(Debug, Clone)]
struct NonFileDocument {
    text: String,
    language_id: String,
}

/// Canonicalized Android/Compose resource roots for the current project. `canonicalize_best_effort`
/// performs a real filesystem syscall, so the roots are canonicalized once and reused for every
/// document event; `signature` invalidates the cache when the project model changes (#389).
#[derive(Debug)]
struct ResourceRootsCache {
    signature: u64,
    roots: Vec<ResourceRoot>,
    manifests: Vec<ManifestRoot>,
}

#[derive(Debug)]
struct ManifestRoot {
    canonical: PathBuf,
    module_id: u32,
    namespace: Option<String>,
}

#[derive(Debug)]
struct ResourceRoot {
    canonical: PathBuf,
    kind: ResourceRootKind,
}

#[derive(Debug)]
enum ResourceRootKind {
    Compose,
    Android {
        module_id: u32,
        namespace: Option<String>,
    },
}

#[cfg(test)]
thread_local! {
    static ROOT_CANONICALIZATIONS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static SPAN_FILE_READS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static DID_CHANGE_BASE_FETCHES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static DID_CHANGE_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Android/Compose synthesis refreshes triggered by resource events (#504).
    static ANDROID_SYNTHESIS_REFRESHES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn root_canonicalizations() -> u32 {
    ROOT_CANONICALIZATIONS.with(|c| c.get())
}

#[cfg(test)]
fn span_file_reads() -> u32 {
    SPAN_FILE_READS.with(|c| c.get())
}

#[cfg(test)]
fn did_change_base_fetches() -> u32 {
    DID_CHANGE_BASE_FETCHES.with(|c| c.get())
}

#[cfg(test)]
fn did_change_calls() -> u32 {
    DID_CHANGE_CALLS.with(|c| c.get())
}

#[cfg(test)]
fn android_synthesis_refreshes() -> u32 {
    ANDROID_SYNTHESIS_REFRESHES.with(|c| c.get())
}

#[cfg(test)]
fn reset_test_counters() {
    ROOT_CANONICALIZATIONS.with(|c| c.set(0));
    SPAN_FILE_READS.with(|c| c.set(0));
    DID_CHANGE_BASE_FETCHES.with(|c| c.set(0));
    DID_CHANGE_CALLS.with(|c| c.set(0));
    ANDROID_SYNTHESIS_REFRESHES.with(|c| c.set(0));
}

fn canonicalize_root(path: &Path) -> PathBuf {
    #[cfg(test)]
    ROOT_CANONICALIZATIONS.with(|c| c.set(c.get() + 1));
    knav_index::canonicalize_best_effort(path)
}

#[derive(Hash, PartialEq, Eq)]
enum SpanRangeKey {
    File(FileId),
    Path(PathBuf),
}
type SpanRangeCache = FxHashMap<SpanRangeKey, Option<utf16::LineIndex>>;
/// Core stateful LSP engine decoupled from stdio transport so both the real LSP server
/// and automated integration/benchmark suites run the exact same code paths.
pub struct LspEngine {
    pub index: WorkspaceIndex,
    non_file_documents: HashMap<Uri, NonFileDocument>,
    /// Reverse of the transient index path for a non-file buffer: responses must address
    /// the client's `untitled:` URI, never the materialized file under `.knav/cache` (#467).
    transient_uris: HashMap<PathBuf, Uri>,
    /// Last applied `textDocument/didChange` version per open document. A duplicate or
    /// out-of-order notification is dropped instead of being applied to a newer buffer (#424).
    document_versions: HashMap<Uri, i32>,
    client_capabilities: ClientCapabilities,
    resource_roots: Option<ResourceRootsCache>,
    /// All workspace folders this session serves (#420). A single-folder workspace has one.
    workspace_roots: Vec<PathBuf>,
    /// Options used to (re)build the index when workspace folders change (#420).
    build_options: BuildOptions,
    /// Opt-in Tree-sitter syntax diagnostics (#507). Off by default so startup/RSS gates
    /// and every non-opt-in session are untouched.
    syntax_diagnostics: bool,
    /// Open buffers whose diagnostics must be (re)published after the debounce deadline.
    diagnostics_pending: FxHashSet<Uri>,
    /// Buffers with a non-empty diagnostic set already published, so a fix or close can
    /// clear the stale squiggles instead of leaving them forever.
    diagnostics_published: FxHashSet<Uri>,
}

/// Whether a watched path is an input to the workspace model (Gradle/Bazel build scripts,
/// version catalogs or an exported `.knav/project.json`) rather than ordinary source.
fn is_workspace_model_input(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name,
        "build.gradle"
            | "settings.gradle"
            | "build.gradle.kts"
            | "settings.gradle.kts"
            | "BUILD"
            | "BUILD.bazel"
            | "MODULE.bazel"
    ) || name.ends_with(".versions.toml")
        || (name == "project.json"
            && path
                .parent()
                .and_then(|p| p.file_name())
                .is_some_and(|n| n == ".knav"))
}

impl LspEngine {
    pub fn open_workspace(root: &Path, opts: BuildOptions) -> Result<Self> {
        let index = WorkspaceIndex::build(root, opts)?;
        Ok(Self {
            index,
            non_file_documents: HashMap::new(),
            transient_uris: HashMap::new(),
            document_versions: HashMap::new(),
            client_capabilities: ClientCapabilities::default(),
            resource_roots: None,
            workspace_roots: vec![knav_index::canonicalize_best_effort(root)],
            build_options: opts,
            syntax_diagnostics: false,
            diagnostics_pending: FxHashSet::default(),
            diagnostics_published: FxHashSet::default(),
        })
    }

    /// Open a multi-root workspace (#420): discover every folder and merge the project
    /// models into one index rooted at their common ancestor.
    pub fn open_workspaces(roots: &[PathBuf], opts: BuildOptions) -> Result<Self> {
        if roots.len() <= 1 {
            let root = roots.first().cloned().unwrap_or_else(|| PathBuf::from("."));
            return Self::open_workspace(&root, opts);
        }
        let index = build_multi_root_index(roots, opts)?;
        Ok(Self {
            index,
            non_file_documents: HashMap::new(),
            transient_uris: HashMap::new(),
            document_versions: HashMap::new(),
            client_capabilities: ClientCapabilities::default(),
            resource_roots: None,
            workspace_roots: roots
                .iter()
                .map(|r| knav_index::canonicalize_best_effort(r))
                .collect(),
            build_options: opts,
            syntax_diagnostics: false,
            diagnostics_pending: FxHashSet::default(),
            diagnostics_published: FxHashSet::default(),
        })
    }

    pub fn from_index(index: WorkspaceIndex) -> Self {
        let root = knav_index::canonicalize_best_effort(&index.project.root);
        Self {
            index,
            non_file_documents: HashMap::new(),
            transient_uris: HashMap::new(),
            document_versions: HashMap::new(),
            client_capabilities: ClientCapabilities::default(),
            resource_roots: None,
            workspace_roots: vec![root],
            build_options: BuildOptions::default(),
            syntax_diagnostics: false,
            diagnostics_pending: FxHashSet::default(),
            diagnostics_published: FxHashSet::default(),
        }
    }

    /// Apply `workspace/didChangeWorkspaceFolders` (#420): update the root set and rebuild
    /// the index, preserving open buffer overlays.
    pub fn handle_did_change_workspace_folders(
        &mut self,
        params: DidChangeWorkspaceFoldersParams,
    ) {
        let mut roots = self.workspace_roots.clone();
        for folder in params.event.removed {
            if let Some(path) = uri_to_path(&folder.uri) {
                let path = knav_index::canonicalize_best_effort(&path);
                roots.retain(|r| r != &path);
            }
        }
        for folder in params.event.added {
            if let Some(path) = uri_to_path(&folder.uri) {
                let path = knav_index::canonicalize_best_effort(&path);
                if !roots.contains(&path) {
                    roots.push(path);
                }
            }
        }
        if roots.is_empty() || roots == self.workspace_roots {
            return;
        }
        // Keep unsaved buffers alive across the rebuild (FileIds change with the index).
        let overlays: Vec<(PathBuf, String)> = self
            .index
            .text_overlays
            .iter()
            .filter_map(|(fid, text)| {
                self.index
                    .get_file(*fid)
                    .map(|f| (f.path.clone(), text.clone()))
            })
            .collect();
        let path_overlays: Vec<(PathBuf, String)> = self
            .index
            .path_text_overlays
            .iter()
            .map(|(path, text)| (path.clone(), text.clone()))
            .collect();
        match build_multi_root_index(&roots, self.build_options) {
            Ok(mut index) => {
                for (path, text) in overlays {
                    if let Some(fid) = index.update_file(&path, &text) {
                        index.set_text_overlay(fid, text);
                    }
                }
                for (path, text) in path_overlays {
                    index.set_path_text_overlay(&path, text);
                }
                self.index = index;
                self.workspace_roots = roots;
                self.resource_roots = None;
            }
            Err(err) => eprintln!("[knav] failed to rebuild workspace after folder change: {err}"),
        }
    }

    /// Record the capabilities from the `initialize` request so handlers can shape their
    /// responses for the client (hierarchical document symbols, markup formats, etc.).
    pub fn set_client_capabilities(&mut self, capabilities: ClientCapabilities) {
        self.client_capabilities = capabilities;
    }

    /// Enable opt-in Tree-sitter syntax diagnostics (#507). Off by default.
    pub fn set_syntax_diagnostics(&mut self, enabled: bool) {
        self.syntax_diagnostics = enabled;
    }

    /// Whether opt-in syntax diagnostics are enabled for this session.
    pub fn syntax_diagnostics_enabled(&self) -> bool {
        self.syntax_diagnostics
    }

    /// Whether the main loop has diagnostics waiting for the debounce deadline.
    pub fn has_pending_diagnostics(&self) -> bool {
        !self.diagnostics_pending.is_empty()
    }

    /// Queue a buffer for the debounced diagnostics pass, but only when it is a Kotlin/Java
    /// buffer (the only languages `knav-syntax` parses).
    fn mark_diagnostics_pending(&mut self, uri: &Uri) {
        if !self.syntax_diagnostics {
            return;
        }
        let parseable = match uri_to_path(uri) {
            Some(path) => matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("kt" | "kts" | "java")
            ),
            None => self
                .non_file_documents
                .get(uri)
                .and_then(|doc| Self::non_file_extension(&doc.language_id))
                .is_some(),
        };
        if parseable {
            self.diagnostics_pending.insert(uri.clone());
        }
    }

    /// Buffer text and a path carrying the right extension for the syntax parser. `None`
    /// when the document is closed or is not a source buffer.
    fn diagnostic_buffer(&self, uri: &Uri) -> Option<(PathBuf, String)> {
        if let Some(path) = uri_to_path(uri) {
            if !self.document_versions.contains_key(uri) {
                return None;
            }
            let text = self.index.path_text(&path)?.into_owned();
            return Some((path, text));
        }
        let doc = self.non_file_documents.get(uri)?;
        let ext = Self::non_file_extension(&doc.language_id)?;
        Some((PathBuf::from(format!("buffer.{ext}")), doc.text.clone()))
    }

    /// Compute and drain the diagnostics that are due after the debounce window (#507).
    ///
    /// Only the open buffer is parsed (never the workspace), at most
    /// [`MAX_SYNTAX_DIAGNOSTICS`] are kept per file, and a buffer that became valid or was
    /// closed yields an empty publish so the client clears the stale squiggles.
    pub fn take_pending_diagnostics(&mut self) -> Vec<PublishDiagnosticsParams> {
        if self.diagnostics_pending.is_empty() {
            return Vec::new();
        }
        let pending: Vec<Uri> = self.diagnostics_pending.drain().collect();
        let mut out = Vec::new();
        for uri in pending {
            let was_published = self.diagnostics_published.contains(&uri);
            let Some((path, text)) = self.diagnostic_buffer(&uri) else {
                if was_published {
                    self.diagnostics_published.remove(&uri);
                    out.push(PublishDiagnosticsParams {
                        uri,
                        diagnostics: Vec::new(),
                        version: None,
                    });
                }
                continue;
            };
            let issues = knav_syntax::syntax_errors(&path, &text);
            let line_index = utf16::LineIndex::new(text);
            let mut diagnostics = Vec::new();
            for (span, message) in issues {
                if diagnostics.len() >= MAX_SYNTAX_DIAGNOSTICS {
                    break;
                }
                diagnostics.push(Diagnostic {
                    range: Range::new(
                        Position::new(
                            span.start_line,
                            line_index.utf8_to_utf16(span.start_line, span.start_col),
                        ),
                        Position::new(
                            span.end_line,
                            line_index.utf8_to_utf16(span.end_line, span.end_col),
                        ),
                    ),
                    severity: Some(DiagnosticSeverity::ERROR),
                    source: Some("knav".to_string()),
                    message,
                    ..Default::default()
                });
            }
            if diagnostics.is_empty() {
                if was_published {
                    self.diagnostics_published.remove(&uri);
                    out.push(PublishDiagnosticsParams {
                        uri,
                        diagnostics,
                        version: None,
                    });
                }
            } else {
                self.diagnostics_published.insert(uri.clone());
                out.push(PublishDiagnosticsParams {
                    uri,
                    diagnostics,
                    version: None,
                });
            }
        }
        out
    }

    /// Markup format the client accepts for hover content. LSP defaults to plain text and
    /// markdown is only used when the client explicitly advertises it (#391).
    fn hover_markup_kind(&self) -> MarkupKind {
        preferred_markup_kind(
            self.client_capabilities
                .text_document
                .as_ref()
                .and_then(|t| t.hover.as_ref())
                .and_then(|h| h.content_format.as_ref()),
        )
    }

    fn completion_documentation_kind(&self) -> MarkupKind {
        preferred_markup_kind(
            self.client_capabilities
                .text_document
                .as_ref()
                .and_then(|t| t.completion.as_ref())
                .and_then(|c| c.completion_item.as_ref())
                .and_then(|c| c.documentation_format.as_ref()),
        )
    }

    fn signature_documentation_kind(&self) -> MarkupKind {
        preferred_markup_kind(
            self.client_capabilities
                .text_document
                .as_ref()
                .and_then(|t| t.signature_help.as_ref())
                .and_then(|s| s.signature_information.as_ref())
                .and_then(|s| s.documentation_format.as_ref()),
        )
    }

    /// Whether the client accepts snippet completion items (#419).
    fn snippet_support(&self) -> bool {
        self.client_capabilities
            .text_document
            .as_ref()
            .and_then(|t| t.completion.as_ref())
            .and_then(|c| c.completion_item.as_ref())
            .and_then(|c| c.snippet_support)
            .unwrap_or(false)
    }

    /// Whether the client can deserialize structured `CodeAction` literals (#419).
    fn code_action_literal_support(&self) -> bool {
        self.client_capabilities
            .text_document
            .as_ref()
            .and_then(|t| t.code_action.as_ref())
            .and_then(|c| c.code_action_literal_support.as_ref())
            .is_some()
    }

    /// Whether the client can lazily resolve `CodeAction.edit` via `codeAction/resolve`.
    fn code_action_resolve_support(&self) -> bool {
        client_supports_code_action_resolve(&self.client_capabilities)
    }

    /// Build the `client/registerCapability` request for watched-file notifications.
    ///
    /// `workspace/didChangeWatchedFiles` has no static server capability in LSP: a client
    /// only sends it after the server dynamically registers for it. Returns `None` when
    /// the client does not support dynamic registration (#216).
    pub fn watched_files_registration_request(client_caps: &ClientCapabilities) -> Option<Request> {
        let dynamic = client_caps
            .workspace
            .as_ref()
            .and_then(|w| w.did_change_watched_files.as_ref())
            .and_then(|d| d.dynamic_registration)
            .unwrap_or(false);
        if !dynamic {
            return None;
        }
        // One watcher per pattern: LSP client globs do not guarantee brace expansion.
        // `.kts` is included because Gradle build scripts are workspace files (#135).
        // Resource roots are watched whole: `try_sync_android_resource` indexes any file
        // under them (`drawable/*.png`, `raw/*.json`, `font/*.ttf`, ...), not just XML
        // (#379). Non-resource paths are filtered out again by that handler.
        let options = DidChangeWatchedFilesRegistrationOptions {
            watchers: [
                "**/*.kt",
                "**/*.kts",
                "**/*.java",
                "**/*.xml",
                "**/res/**",
                "**/composeResources/**",
                // Workspace-model inputs: a change to any of these re-discovers the project
                // (modules, version catalog, binary classpath) without a server restart.
                "**/build.gradle",
                "**/settings.gradle",
                "**/*.versions.toml",
                "**/BUILD",
                "**/BUILD.bazel",
                "**/MODULE.bazel",
                "**/.knav/project.json",
            ]
                .into_iter()
                .map(|glob| FileSystemWatcher {
                    glob_pattern: GlobPattern::String(glob.to_string()),
                    kind: None,
                })
                .collect(),
        };
        let params = RegistrationParams {
            registrations: vec![Registration {
                id: "knav-watched-files".to_string(),
                method: "workspace/didChangeWatchedFiles".to_string(),
                register_options: serde_json::to_value(options).ok(),
            }],
        };
        Some(Request {
            id: RequestId::from(1),
            method: "client/registerCapability".to_string(),
            params: serde_json::to_value(params).ok()?,
        })
    }

    pub fn server_capabilities_json() -> serde_json::Value {
        Self::server_capabilities_json_for(None)
    }

    /// Server capabilities tailored to `client` (e.g. `codeAction/resolve` is only advertised
    /// when the client can resolve `edit` lazily). `None` yields conservative defaults.
    pub fn server_capabilities_json_for(client: Option<&ClientCapabilities>) -> serde_json::Value {
        let resolve_code_action =
            client.map_or(false, client_supports_code_action_resolve);
        let caps = ServerCapabilities {
            text_document_sync: Some(TextDocumentSyncCapability::Options(
                TextDocumentSyncOptions {
                    open_close: Some(true),
                    change: Some(TextDocumentSyncKind::INCREMENTAL),
                    save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                        include_text: Some(true),
                    })),
                    ..Default::default()
                },
            )),
            definition_provider: Some(OneOf::Left(true)),
            type_definition_provider: Some(TypeDefinitionProviderCapability::Simple(true)),
            implementation_provider: Some(ImplementationProviderCapability::Simple(true)),
            references_provider: Some(OneOf::Left(true)),
            hover_provider: Some(HoverProviderCapability::Simple(true)),
            document_symbol_provider: Some(OneOf::Left(true)),
            document_highlight_provider: Some(OneOf::Left(true)),
            workspace_symbol_provider: Some(OneOf::Left(true)),
            rename_provider: Some(OneOf::Right(RenameOptions {
                prepare_provider: Some(true),
                work_done_progress_options: Default::default(),
            })),
            call_hierarchy_provider: Some(CallHierarchyServerCapability::Simple(true)),
            inlay_hint_provider: Some(OneOf::Left(true)),
            completion_provider: Some(CompletionOptions {
                trigger_characters: Some(vec![
                    ".".to_string(),
                    ":".to_string(),
                    "@".to_string(),
                ]),
                resolve_provider: Some(false),
                ..Default::default()
            }),
            signature_help_provider: Some(SignatureHelpOptions {
                trigger_characters: Some(vec!["(".to_string(), ",".to_string()]),
                retrigger_characters: Some(vec![",".to_string()]),
                work_done_progress_options: Default::default(),
            }),
            folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
            workspace: Some(WorkspaceServerCapabilities {
                workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                    supported: Some(true),
                    change_notifications: Some(OneOf::Left(true)),
                }),
                file_operations: None,
            }),
            code_action_provider: Some(CodeActionProviderCapability::Options(CodeActionOptions {
                code_action_kinds: Some(vec![
                    CodeActionKind::QUICKFIX,
                    CodeActionKind::REFACTOR,
                    CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                ]),
                work_done_progress_options: Default::default(),
                resolve_provider: Some(resolve_code_action),
            })),
            semantic_tokens_provider: Some(
                SemanticTokensServerCapabilities::SemanticTokensOptions(SemanticTokensOptions {
                    legend: SemanticTokensLegend {
                        token_types: SEMANTIC_TOKEN_TYPES
                            .iter()
                            .map(|&s| SemanticTokenType::new(s))
                            .collect(),
                        token_modifiers: SEMANTIC_TOKEN_MODIFIERS
                            .iter()
                            .map(|&s| SemanticTokenModifier::new(s))
                            .collect(),
                    },
                    range: Some(true),
                    full: Some(SemanticTokensFullOptions::Bool(true)),
                    work_done_progress_options: Default::default(),
                }),
            ),
            ..Default::default()
        };
        let mut val = serde_json::to_value(caps).unwrap_or_default();
        // Advertise standard LSP 3.17 top-level `typeHierarchyProvider` for Zed & Neovim!
        if let Some(obj) = val.as_object_mut() {
            obj.insert("typeHierarchyProvider".to_string(), serde_json::Value::Bool(true));
        }
        val
    }

    /// Convert an incoming LSP UTF-16 `Position` in `file_id` into Tree-sitter's UTF-8 byte `(line, col)`.
    /// Pure-ASCII files take the O(1) zero-disk-read fast path.
    fn lsp_pos_to_utf8(&self, file_id: FileId, pos: Position) -> (u32, u32) {
        if self
            .index
            .get_file(file_id)
            .map_or(false, |f| !f.summary.has_non_ascii)
        {
            return (pos.line, pos.character);
        }
        if let Some(text) = self.index.text_overlays.get(&file_id) {
            if let Some(line_str) = utf16::nth_line(text, pos.line) {
                return (pos.line, utf16::utf16_to_utf8_col(line_str, pos.character));
            }
        } else if let Some(f) = self.index.get_file(file_id) {
            if let Ok(text) = std::fs::read_to_string(&f.path) {
                if let Some(line_str) = utf16::nth_line(&text, pos.line) {
                    return (pos.line, utf16::utf16_to_utf8_col(line_str, pos.character));
                }
            }
        }
        (pos.line, pos.character)
    }

    /// Convert an internal Tree-sitter UTF-8 byte `TextSpan` in `file_id` to an LSP UTF-16 `Range`.
    /// Pure-ASCII files take the O(1) zero-disk-read fast path.
    fn span_to_lsp_range(&self, file_id: FileId, span: TextSpan) -> Range {
        if self
            .index
            .get_file(file_id)
            .map_or(false, |f| !f.summary.has_non_ascii)
        {
            return span_to_raw_range(span);
        }
        if let Some(text) = self.index.text_overlays.get(&file_id) {
            return span_to_range_with_text(text, span);
        }
        if let Some(f) = self.index.get_file(file_id) {
            if let Ok(text) = std::fs::read_to_string(&f.path) {
                return span_to_range_with_text(&text, span);
            }
        }
        span_to_raw_range(span)
    }

    /// Batch-friendly span converter that caches `LineIndex` per non-ASCII file for the duration of a request.
    fn span_to_lsp_range_cached(
        &self,
        file_id: FileId,
        span: TextSpan,
        cache: &mut SpanRangeCache,
    ) -> Range {
        if self
            .index
            .get_file(file_id)
            .map_or(false, |f| !f.summary.has_non_ascii)
        {
            return span_to_raw_range(span);
        }
        let li = cache.entry(SpanRangeKey::File(file_id)).or_insert_with(|| {
            if let Some(text) = self.index.text_overlays.get(&file_id) {
                return Some(utf16::LineIndex::new(text.clone()));
            }
            self.index.get_file(file_id).and_then(|f| {
                #[cfg(test)]
                SPAN_FILE_READS.with(|c| c.set(c.get() + 1));
                std::fs::read_to_string(&f.path).ok()
            })
            .map(utf16::LineIndex::new)
        });
        match li {
            Some(idx) => Range::new(
                Position::new(span.start_line, idx.utf8_to_utf16(span.start_line, span.start_col)),
                Position::new(span.end_line, idx.utf8_to_utf16(span.end_line, span.end_col)),
            ),
            None => span_to_raw_range(span),
        }
    }

    fn span_to_lsp_range_path_cached(
        &self,
        path: &Path,
        span: TextSpan,
        cache: &mut SpanRangeCache,
    ) -> Range {
        if let Some(fid) = self.index.file_id_for_path(path) {
            return self.span_to_lsp_range_cached(fid, span, cache);
        }
        // Path-only references (Android XML from `find_android_xml_references`) have no
        // `FileId`, so the request-scoped cache must be keyed by path too: otherwise every
        // span re-reads and rescans the whole file (#423).
        let li = cache
            .entry(SpanRangeKey::Path(path.to_path_buf()))
            .or_insert_with(|| {
                self.index
                    .path_text(path)
                    .map(|text| utf16::LineIndex::new(text.into_owned()))
            });
        match li {
            Some(idx) => Range::new(
                Position::new(span.start_line, idx.utf8_to_utf16(span.start_line, span.start_col)),
                Position::new(span.end_line, idx.utf8_to_utf16(span.end_line, span.end_col)),
            ),
            None => span_to_raw_range(span),
        }
    }

    pub fn handle_did_open(&mut self, params: DidOpenTextDocumentParams) {
        self.document_versions
            .insert(params.text_document.uri.clone(), params.text_document.version);
        if let Some(path) = uri_to_path(&params.text_document.uri) {
            let text = params.text_document.text;
            if self.try_sync_android_resource(&path, false, Some(&text), false) {
                self.index.set_path_text_overlay(&path, text);
                return;
            }
            // `update_file` already stores `text` as the document overlay; setting it again
            // would keep a second full copy of the buffer alive (#347).
            if self.index.update_file(&path, &text).is_none() {
                // XML/JSON and other non-source documents are not parseable, but they are
                // still open buffers: keep the text as a path overlay so every handler that
                // reads through `path_text` sees the buffer instead of stale disk text (#390).
                self.index.set_path_text_overlay(&path, text);
            }
            self.mark_diagnostics_pending(&params.text_document.uri);
        } else {
            // No filesystem path (`untitled:`, unnamed buffers): keep the buffer so text-only
            // features can serve it instead of silently dropping the document (#320).
            self.non_file_documents.insert(
                params.text_document.uri.clone(),
                NonFileDocument {
                    text: params.text_document.text,
                    language_id: params.text_document.language_id,
                },
            );
            self.mark_diagnostics_pending(&params.text_document.uri);
        }
    }

    pub fn handle_did_change(&mut self, params: DidChangeTextDocumentParams) {
        #[cfg(test)]
        DID_CHANGE_CALLS.with(|c| c.set(c.get() + 1));
        if params.content_changes.is_empty() {
            return;
        }
        let uri = &params.text_document.uri;
        let version = params.text_document.version;
        // A duplicate or out-of-order didChange describes an older buffer. Applying it
        // would corrupt the overlay (an old, longer-version range clamps to EOF and
        // appends), so drop it instead (#424).
        if self
            .document_versions
            .get(uri)
            .is_some_and(|last| version <= *last)
        {
            return;
        }
        if let Some(path) = uri_to_path(uri) {
            self.apply_file_content_changes(&path, &params.content_changes);
        } else {
            let Some(doc) = self.non_file_documents.get_mut(uri) else {
                return;
            };
            for change in &params.content_changes {
                apply_content_change(&mut doc.text, change);
            }
        }
        self.document_versions.insert(uri.clone(), version);
        self.mark_diagnostics_pending(uri);
    }

    /// Apply incremental changes to one file-backed buffer.
    fn apply_file_content_changes(
        &mut self,
        path: &Path,
        changes: &[TextDocumentContentChangeEvent],
    ) {
        // Incremental sync: apply each change in order to the current buffer text. A change
        // without a range is a FULL replacement and resets the buffer (FULL remains supported
        // for clients that still send whole documents).
        let full_replacement = changes.first().is_some_and(|c| c.range.is_none());
        let mut text = if full_replacement {
            // The base text is discarded immediately, so do not clone or read it.
            String::new()
        } else {
            #[cfg(test)]
            DID_CHANGE_BASE_FETCHES.with(|c| c.set(c.get() + 1));
            let Some(base) = (|| {
                if let Some(overlay) = self.index.path_text_overlay(path) {
                    return Some(overlay.to_owned());
                }
                if let Some(fid) = self.index.file_id_for_path(path) {
                    return self.index.file_text(fid).map(|t| t.into_owned());
                }
                std::fs::read_to_string(path).ok()
            })() else {
                // Never treat a failed read as an empty buffer: a range edit would clamp to
                // 0 and append its text, storing garbage as the document overlay (#424).
                return;
            };
            base
        };
        for change in changes {
            apply_content_change(&mut text, change);
        }
        if self.try_sync_android_resource(path, false, Some(&text), false) {
            self.index.set_path_text_overlay(path, text);
            return;
        }
        // `update_file` stores the new text as the overlay, so do not copy the buffer again.
        if self.index.update_file(path, &text).is_none() {
            // Non-parseable documents (XML outside a resource root, JSON, ...) still need
            // their buffer text served by `path_text` (#390).
            self.index.set_path_text_overlay(path, text);
        }
    }

    pub fn handle_did_save(&mut self, params: DidSaveTextDocumentParams) {
        if let Some(path) = uri_to_path(&params.text_document.uri) {
            let was_open_path = self.index.has_path_text_overlay(&path);
            // An open XML buffer is authoritative: re-index the overlay even when the
            // client omits `text` from didSave.
            let overlay_text = self.index.path_text_overlay(&path).map(str::to_owned);
            let text_override = params.text.as_deref().or(overlay_text.as_deref());
            if self
                .try_sync_android_resource(&path, false, text_override, false)
            {
                match params.text {
                    Some(text) if was_open_path => {
                        self.index.set_path_text_overlay(&path, text)
                    }
                    _ if !was_open_path => self.index.clear_path_text_overlay(&path),
                    _ => {}
                }
                return;
            }
            let from_client = params.text.is_some();
            let was_open = self
                .index
                .file_id_for_path(&path)
                .is_some_and(|fid| self.index.text_overlays.contains_key(&fid));
            // An open source buffer is authoritative: didSave without `text` must not
            // replace its overlay with stale disk text (#480).
            if was_open && !from_client {
                return;
            }
            let text = params
                .text
                .or_else(|| std::fs::read_to_string(&path).ok());
            if let Some(t) = text {
                if let Some(fid) = self.index.update_file(&path, &t) {
                    // Only open documents keep a buffer overlay; a non-open didSave must not
                    // shadow later watched-file updates.
                    if was_open {
                        self.index.set_text_overlay(fid, t);
                    } else {
                        self.index.clear_text_overlay(fid);
                    }
                } else if was_open_path {
                    // The document is still open: keep its overlay authoritative. Clearing
                    // it here makes the next range didChange apply to stale disk text
                    // (a buffer revert when the write has not landed yet) (#424).
                    if from_client {
                        self.index.set_path_text_overlay(&path, t);
                    }
                } else {
                    // Saved non-source document: disk is now authoritative again (#390).
                    self.index.clear_path_text_overlay(&path);
                }
            }
        }
    }

    /// On `didClose`, discard unsaved buffer edits by re-indexing the on-disk file (or removing if deleted).
    pub fn handle_did_close(&mut self, params: DidCloseTextDocumentParams) {
        let uri = &params.text_document.uri;
        self.document_versions.remove(uri);
        if self.syntax_diagnostics {
            // A pending diagnostic that was never published is moot; a published one must
            // be cleared on close so the squiggles do not outlive the buffer (#507).
            self.diagnostics_pending.remove(uri);
            if self.diagnostics_published.contains(uri) {
                self.diagnostics_pending.insert(uri.clone());
            }
        }
        if let Some(path) = uri_to_path(&params.text_document.uri) {
            if self.try_sync_android_resource(&path, !path.is_file(), None, false) {
                self.index.clear_path_text_overlay(&path);
                return;
            }
            // Closed non-source document: drop the buffer overlay so disk is authoritative
            // again (#390).
            self.index.clear_path_text_overlay(&path);
            if let Some(fid) = self.index.file_id_for_path(&path) {
                self.index.clear_text_overlay(fid);
            }
            if path.is_file() {
                if let Ok(disk_text) = std::fs::read_to_string(&path) {
                    let _ = self.index.update_file(&path, &disk_text);
                }
                // Closed document: drop the overlay so watched-file events are authoritative.
                if let Some(fid) = self.index.file_id_for_path(&path) {
                    self.index.clear_text_overlay(fid);
                }
            } else {
                self.index.remove_file(&path);
            }
        } else if let Some(doc) = self.non_file_documents.remove(&params.text_document.uri) {
            // Drop the transient external file backing this buffer, if a request materialized it.
            if let Some(path) = self.transient_path(&params.text_document.uri, &doc.language_id) {
                self.index.remove_file(&path);
                self.transient_uris.remove(&path);
                self.transient_uris
                    .remove(&knav_index::canonicalize_best_effort(&path));
            }
        }
    }

    /// Extension for a transient non-file document. Only languages knav can parse get a
    /// materialized buffer; everything else degrades to `None` instead of mis-parsing XML/JSON
    /// scratch buffers as Kotlin.
    fn non_file_extension(language_id: &str) -> Option<&'static str> {
        match language_id {
            "kotlin" | "kotlinscript" => Some("kt"),
            "java" => Some("java"),
            _ => None,
        }
    }

    /// Deterministic path under the external cache dir for a non-file URI. Being under
    /// `.knav/cache` keeps the transient index entry `is_external`, so a scratch buffer never
    /// pollutes workspace lookup tables or becomes renameable.
    fn transient_path(&self, uri: &Uri, language_id: &str) -> Option<PathBuf> {
        let ext = Self::non_file_extension(language_id)?;
        let mut hasher = DefaultHasher::new();
        uri.as_str().hash(&mut hasher);
        Some(
            self.index
                .cache_dir
                .join("untitled")
                .join(format!("{:016x}.{ext}", hasher.finish())),
        )
    }

    /// Materialize (or refresh) the transient index file for a non-file URI and return its id.
    fn sync_non_file_document(&mut self, uri: &Uri) -> Option<FileId> {
        let (path, text) = {
            let doc = self.non_file_documents.get(uri)?;
            (self.transient_path(uri, &doc.language_id)?, doc.text.clone())
        };
        // Remember the reverse mapping before indexing: any response that points at the
        // materialized file must be rewritten to the client's URI (#467).
        self.transient_uris
            .insert(knav_index::canonicalize_best_effort(&path), uri.clone());
        self.index.update_file(&path, &text)
    }

    /// URI for a path in a client response. Transient buffer files are mapped back to the
    /// `untitled:` URI the client knows; everything else is a normal file URI.
    fn path_uri(&self, path: &Path) -> Option<Uri> {
        if let Some(uri) = self.transient_uris.get(path) {
            return Some(uri.clone());
        }
        // Canonicalization is only needed to recognize a transient (untitled) buffer's
        // materialized path. With no transient documents open it is pure syscall overhead
        // per reference location (#467 regression), so skip it entirely.
        if !self.transient_uris.is_empty() {
            let canon = knav_index::canonicalize_best_effort(path);
            if let Some(uri) = self.transient_uris.get(&canon) {
                return Some(uri.clone());
            }
        }
        path_to_uri(path)
    }

    pub fn handle_watched_files(&mut self, params: DidChangeWatchedFilesParams) {
        // A batch that touches a build script, version catalog or project.json can change
        // the project model itself (modules, classpath, `libs.*` accessors). Detect it up
        // front so an open buffer (which is skipped below) still triggers the reload.
        let model_changed = params
            .changes
            .iter()
            .filter_map(|change| uri_to_path(&change.uri))
            .any(|path| is_workspace_model_input(&path));

        // Android/Compose synthesis is coalesced across the whole batch (#504): every event
        // still updates `android_res`, but the (expensive) synthesis + binary-map rebuild
        // runs once at the end. Watched-file notifications have no request id, so there is
        // no `$/cancelRequest` token to poll; the loop stays single-threaded and bounded.
        //
        // Exact duplicate events in one batch are idempotent (each re-reads disk or removes
        // the same entries), so keep only the first occurrence. Order is preserved and a
        // DELETED followed by a CREATED for the same path is still two distinct events.
        let mut seen_events: FxHashSet<(String, u8)> = FxHashSet::default();
        let changes: Vec<FileEvent> = params
            .changes
            .into_iter()
            .filter(|change| {
                let typ = match change.typ {
                    FileChangeType::CREATED => 1,
                    FileChangeType::CHANGED => 2,
                    FileChangeType::DELETED => 3,
                    _ => 0,
                };
                seen_events.insert((change.uri.as_str().to_string(), typ))
            })
            .collect();
        let mut android_synthesis_dirty = false;
        for change in changes {
            let Some(path) = uri_to_path(&change.uri) else {
                continue;
            };
            // An open document is authoritative over disk for XML resources too.
            if self.index.has_path_text_overlay(&path) {
                continue;
            }
            match change.typ {
                FileChangeType::DELETED => {
                    // The event may name a whole directory (`rm -rf`, `git checkout`), not
                    // just a file: remove every indexed file below it before the exact-path
                    // handling below (#422).
                    self.index.remove_tree(&path);
                    // A deleted directory can remove resource entries even when the event path
                    // itself is not under a resource root (`rm -rf app`), so the tree removal
                    // must mark synthesis dirty too (#526).
                    if self.remove_android_res_tree(&path) {
                        android_synthesis_dirty = true;
                    }
                    if self.try_sync_android_resource(&path, true, None, true) {
                        android_synthesis_dirty = true;
                        continue;
                    }
                    // An open document is authoritative over disk: a DELETED event for a
                    // file the client still has open must NOT drop the buffer overlay or
                    // tombstone the index entry. The overlay is discarded on didClose (which
                    // then removes the file because it is gone from disk), exactly like the
                    // CHANGED branch below (#218).
                    if let Some(fid) = self.index.file_id_for_path(&path) {
                        if self.index.text_overlays.contains_key(&fid) {
                            continue;
                        }
                    }
                    self.index.remove_file(&path);
                }
                FileChangeType::CREATED | FileChangeType::CHANGED => {
                    if path.is_dir() {
                        // A recursively created tree is only reported once for its root by
                        // some clients, so walk it instead of waiting for per-file events.
                        self.sync_watched_tree(&path, &mut android_synthesis_dirty);
                    } else {
                        self.sync_watched_file(&path, &mut android_synthesis_dirty);
                    }
                }
                _ => {}
            }
        }

        if android_synthesis_dirty {
            #[cfg(test)]
            ANDROID_SYNTHESIS_REFRESHES.with(|c| c.set(c.get() + 1));
            self.index.refresh_android_synthesis();
        }

        if model_changed {
            // The reload is incremental (unchanged summaries and JARs are kept), so it is
            // bounded by newly added modules rather than the size of the workspace. Open
            // document overlays survive it by construction.
            if self.workspace_roots.len() > 1 {
                self.reload_multi_root_index();
            } else {
                match self.index.reload_project_model() {
                    Ok(_) => self.resource_roots = None,
                    Err(err) => {
                        eprintln!("knav: workspace model reload failed: {err:#}")
                    }
                }
            }
        }
    }

    /// Rebuild a multi-root index from its workspace folders while preserving open buffers.
    /// Multi-root projects are merged models, so a model change is applied by re-merging
    /// rather than by reloading the single common-ancestor project.
    fn reload_multi_root_index(&mut self) {
        let overlays: Vec<(PathBuf, String)> = self
            .index
            .text_overlays
            .iter()
            .filter_map(|(fid, text)| {
                self.index
                    .get_file(*fid)
                    .map(|f| (f.path.clone(), text.clone()))
            })
            .collect();
        let path_overlays: Vec<(PathBuf, String)> = self
            .index
            .path_text_overlays
            .iter()
            .map(|(path, text)| (path.clone(), text.clone()))
            .collect();
        match build_multi_root_index(&self.workspace_roots, self.build_options) {
            Ok(mut index) => {
                for (path, text) in overlays {
                    if let Some(fid) = index.update_file(&path, &text) {
                        index.set_text_overlay(fid, text);
                    }
                }
                for (path, text) in path_overlays {
                    index.set_path_text_overlay(&path, text);
                }
                self.index = index;
                self.resource_roots = None;
            }
            Err(err) => eprintln!("knav: workspace model reload failed: {err:#}"),
        }
    }

    /// Remove every Android resource entry/reference/navigation coming from a file under
    /// `prefix`. `AndroidResourceIndex::remove_file` is exact-path only, so a deleted
    /// directory needs the owning files removed one by one (#422). The prefix predicate in
    /// `remove_files_under` covers every per-file structure at once, so a navigation graph
    /// with destinations but no entries/references cannot be left behind (#549). Open
    /// buffers are left alone. Returns whether anything was removed, so the caller can
    /// refresh synthesis (#526).
    fn remove_android_res_tree(&mut self, prefix: &Path) -> bool {
        // Snapshot the overlays first: the removal borrows `android_res` mutably, while an
        // open XML buffer is authoritative over disk until `didClose` (#218).
        let overlays: FxHashSet<PathBuf> =
            self.index.path_text_overlays.keys().cloned().collect();
        self.index.android_res.remove_files_under(
            &[prefix.to_path_buf()],
            |file| {
                overlays.contains(file)
                    || overlays.contains(&knav_index::canonicalize_best_effort(file))
            },
        )
    }

    /// Sync one watched file, mirroring startup discovery (only `.kt`/`.java` under a
    /// declared source dir enter the workspace index; resource files go to `android_res`).
    fn sync_watched_file(&mut self, path: &Path, android_synthesis_dirty: &mut bool) {
        if !path.is_file() || self.index.has_path_text_overlay(path) {
            return;
        }
        if self.try_sync_android_resource(path, false, None, true) {
            *android_synthesis_dirty = true;
            return;
        }
        if let Some(fid) = self.index.file_id_for_path(path) {
            if self.index.text_overlays.contains_key(&fid) {
                return;
            }
        }
        // Mirror startup discovery: only `.kt`/`.java` files under a declared
        // source or generated source dir enter the index. This keeps `.kts`
        // Gradle scripts and stray `build/` outputs out of the workspace.
        if self.index.classify_source_path(path).is_none() {
            return;
        }
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Some(fid) = self.index.update_file(path, &text) {
                // Not an open document: do not keep an overlay that would hide
                // subsequent watched-file changes.
                self.index.clear_text_overlay(fid);
            }
        }
    }

    /// Recursively sync a watched directory tree (CREATED events may name only the root).
    fn sync_watched_tree(&mut self, root: &Path, android_synthesis_dirty: &mut bool) {
        // Never follow symlinks (a cyclic symlink would re-enumerate the same tree
        // exponentially) and bound the depth as a second guard.
        const MAX_DEPTH: usize = 64;
        let mut stack = vec![(root.to_path_buf(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    if depth < MAX_DEPTH {
                        stack.push((path, depth + 1));
                    }
                } else if file_type.is_file() {
                    self.sync_watched_file(&path, android_synthesis_dirty);
                }
            }
        }
    }

    /// Canonicalize (once per project revision) the resource roots used by every document
    /// event. The signature only hashes paths already in memory, so a keystroke never pays a
    /// filesystem syscall for unrelated modules (#389).
    fn ensure_resource_roots(&mut self) {
        let signature = {
            let project = &self.index.project;
            let mut h = DefaultHasher::new();
            project.root.hash(&mut h);
            for m in &project.modules {
                m.id.0.hash(&mut h);
                m.namespace.hash(&mut h);
                for d in &m.compose_resources_dirs {
                    d.hash(&mut h);
                }
                for ss in &m.source_sets {
                    for d in &ss.resource_dirs {
                        d.hash(&mut h);
                    }
                    ss.manifest.hash(&mut h);
                }
            }
            h.finish()
        };
        if self
            .resource_roots
            .as_ref()
            .is_some_and(|c| c.signature == signature)
        {
            return;
        }
        let mut roots = Vec::new();
        let mut manifests = Vec::new();
        for m in &self.index.project.modules {
            for cdir in &m.compose_resources_dirs {
                roots.push(ResourceRoot {
                    canonical: canonicalize_root(cdir),
                    kind: ResourceRootKind::Compose,
                });
            }
            for ss in &m.source_sets {
                for rdir in &ss.resource_dirs {
                    roots.push(ResourceRoot {
                        canonical: canonicalize_root(rdir),
                        kind: ResourceRootKind::Android {
                            module_id: m.id.0,
                            namespace: m.namespace.clone(),
                        },
                    });
                }
                if let Some(manifest) = &ss.manifest {
                    manifests.push(ManifestRoot {
                        canonical: canonicalize_root(manifest),
                        module_id: m.id.0,
                        namespace: m.namespace.clone(),
                    });
                }
            }
        }
        manifests.sort_by(|a, b| a.canonical.cmp(&b.canonical));
        manifests.dedup_by(|a, b| a.canonical == b.canonical);
        self.resource_roots = Some(ResourceRootsCache {
            signature,
            roots,
            manifests,
        });
    }

    fn try_sync_android_resource(
        &mut self,
        path: &Path,
        is_deleted: bool,
        text_override: Option<&str>,
        defer_synthesis: bool,
    ) -> bool {
        self.ensure_resource_roots();
        let canon = knav_index::canonicalize_best_effort(path);
        let is_manifest = canon.file_name().and_then(|n| n.to_str()) == Some("AndroidManifest.xml");
        // Locate the owning resource root first: `refresh_android_synthesis` needs `&mut index`,
        // which cannot overlap a borrow of the cached roots.
        let mut android_target: Option<(u32, Option<String>)> = None;
        let mut is_compose_resource = false;
        if let Some(cache) = self.resource_roots.as_ref() {
            // Manifests are project inputs of their own: a source set without a `res/` dir
            // still routes watched manifest events to the Android resource index (#431).
            if is_manifest {
                if let Some(m) = cache.manifests.iter().find(|m| m.canonical == canon) {
                    android_target = Some((m.module_id, m.namespace.clone()));
                }
            }
            for root in &cache.roots {
                match &root.kind {
                    ResourceRootKind::Compose => {
                        if canon.starts_with(&root.canonical) {
                            is_compose_resource = true;
                            break;
                        }
                    }
                    ResourceRootKind::Android {
                        module_id,
                        namespace,
                    } => {
                        if android_target.is_none() && canon.starts_with(&root.canonical) {
                            android_target = Some((*module_id, namespace.clone()));
                            break;
                        }
                    }
                }
            }
        }
        if is_compose_resource {
            // `Res` is synthesized from `composeResources/**`; any edit there must refresh it
            // from the same buffer text the client sent (#344). Inside a watched-file batch
            // the refresh is deferred to the end of the batch (#504).
            if !defer_synthesis {
                #[cfg(test)]
                ANDROID_SYNTHESIS_REFRESHES.with(|c| c.set(c.get() + 1));
                self.index
                    .refresh_android_synthesis_with_overlay(&canon, text_override);
            }
            return true;
        }
        let Some((module_id, namespace)) = android_target else {
            return false;
        };
        if is_deleted {
            self.index.android_res.remove_file(&canon);
        } else {
            self.index.android_res.update_file_with_text(
                module_id,
                namespace.as_deref(),
                &canon,
                text_override,
            );
        }
        // `android_res` moved on: re-synthesize BuildConfig/ViewBinding/Compose `Res` from the
        // same text so the session matches a restart (#285, #344). Inside a watched-file batch
        // the refresh is deferred to the end of the batch (#504).
        if !defer_synthesis {
            #[cfg(test)]
            ANDROID_SYNTHESIS_REFRESHES.with(|c| c.set(c.get() + 1));
            self.index
                .refresh_android_synthesis_with_overlay(&canon, text_override);
        }
        true
    }

    fn resolve_file_id(&mut self, uri: &Uri) -> Option<FileId> {
        let path = uri_to_path(uri)?;
        if let Some(fid) = self.index.file_id_for_path(&path) {
            return Some(fid);
        }
        if path.is_file() {
            if let Ok(content) = std::fs::read_to_string(&path) {
                let fid = self.index.update_file(&path, &content);
                // The client never opened this document, so it has no authoritative buffer:
                // keep no text overlay or later watched-file changes would be ignored and
                // `file_text` would serve this first snapshot forever (#383).
                if let Some(fid) = fid {
                    self.index.clear_text_overlay(fid);
                }
                return fid;
            }
        }
        None
    }

    pub fn handle_definition(
        &mut self,
        params: GotoDefinitionParams,
    ) -> Option<GotoDefinitionResponse> {
        let mut cache = SpanRangeCache::default();
        let position = params.text_document_position_params;
        let uri = &position.text_document.uri;
        if let Some(fid) = self
            .resolve_file_id(uri)
            .or_else(|| self.sync_non_file_document(uri))
        {
            let (line, col) = self.lsp_pos_to_utf8(fid, position.position);
            let target = resolve_at(&self.index, fid, line, col)?;
            return self.target_to_goto_response(target, &mut cache);
        }
        // Android XML (manifest, layouts, values) is not a workspace source file: resolve the
        // cursor against the Android resource index so `@string/foo` reaches `strings.xml`.
        let path = uri_to_path(&position.text_document.uri)?;
        let text = self.index.path_text(&path)?;
        let byte = byte_offset_for_position(&text, position.position)?;
        let target = resolve_android_xml_at(&self.index, &path, byte)?;
        self.target_to_goto_response(target, &mut cache)
    }

    pub fn handle_type_definition(
        &mut self,
        params: GotoDefinitionParams,
    ) -> Option<GotoDefinitionResponse> {
        let mut cache = SpanRangeCache::default();
        let uri = &params.text_document_position_params.text_document.uri;
        let fid = self
            .resolve_file_id(uri)
            .or_else(|| self.sync_non_file_document(uri))?;
        let (line, col) = self.lsp_pos_to_utf8(fid, params.text_document_position_params.position);
        let target = resolve_type_definition(&self.index, fid, line, col)?;
        self.target_to_goto_response(target, &mut cache)
    }

    pub fn handle_implementation(
        &mut self,
        params: GotoDefinitionParams,
    ) -> Option<GotoDefinitionResponse> {
        let uri = &params.text_document_position_params.text_document.uri;
        let fid = self
            .resolve_file_id(uri)
            .or_else(|| self.sync_non_file_document(uri))?;
        let (line, col) = self.lsp_pos_to_utf8(fid, params.text_document_position_params.position);
        let impls = find_implementations(&self.index, fid, line, col);
        let mut cache = SpanRangeCache::default();
        let locs: Vec<Location> = impls
            .into_iter()
            .filter_map(|did| self.decl_to_location(did, &mut cache))
            .collect();
        if locs.is_empty() {
            None
        } else {
            Some(GotoDefinitionResponse::Array(locs))
        }
    }

    pub fn handle_references(&mut self, params: ReferenceParams) -> Option<Vec<Location>> {
        self.handle_references_with_cancel(params, None)
    }

    fn handle_references_with_cancel(
        &mut self,
        params: ReferenceParams,
        token: Option<&CancelToken>,
    ) -> Option<Vec<Location>> {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let position = params.text_document_position;
        let include_declaration = params.context.include_declaration;
        let refs = if let Some(fid) = self
            .resolve_file_id(&position.text_document.uri)
            .or_else(|| self.sync_non_file_document(&position.text_document.uri))
        {
            let (line, col) = self.lsp_pos_to_utf8(fid, position.position);
            find_references(&self.index, fid, line, col, include_declaration)
        } else {
            // Same XML entry point as definition: `@string/foo` is not an indexed occurrence.
            let path = uri_to_path(&position.text_document.uri)?;
            let text = self.index.path_text(&path)?;
            let byte = byte_offset_for_position(&text, position.position)?;
            find_android_xml_references(&self.index, &path, byte, include_declaration)
        };
        let mut cache = SpanRangeCache::default();
        let mut locs: Vec<Location> = Vec::with_capacity(refs.len());
        for r in refs {
            if token.map_or(false, |t| t.check()) {
                return None;
            }
            let Some(uri) = self.path_uri(&r.path) else {
                continue;
            };
            let range = match r.file_id {
                Some(fid) => self.span_to_lsp_range_cached(fid, r.span, &mut cache),
                None => self.span_to_lsp_range_path_cached(&r.path, r.span, &mut cache),
            };
            locs.push(Location { uri, range });
        }
        Some(locs)
    }

    /// `textDocument/documentHighlight`: every occurrence of the symbol under the cursor in
    /// the same file, with LSP read/write/text kinds (#506). Strict resolution only - a wrong
    /// highlight is worse than none - and an empty array (never an error) when the cursor is
    /// not on a resolvable symbol.
    pub fn handle_document_highlight(
        &mut self,
        params: DocumentHighlightParams,
    ) -> Vec<DocumentHighlight> {
        let position = params.text_document_position_params;
        let uri = &position.text_document.uri;
        let Some(fid) = self
            .resolve_file_id(uri)
            .or_else(|| self.sync_non_file_document(uri))
        else {
            return Vec::new();
        };
        let (line, col) = self.lsp_pos_to_utf8(fid, position.position);
        self.document_highlights(fid, line, col)
    }

    fn document_highlights(&self, fid: FileId, line: u32, col: u32) -> Vec<DocumentHighlight> {
        let Some(file) = self.index.get_file(fid) else {
            return Vec::new();
        };
        let Some(target) = resolve_at_with_mode(
            &self.index,
            fid,
            line,
            col,
            ResolveMode::Strict,
        ) else {
            return Vec::new();
        };

        // Source text is only needed to recognize assignment-target writes, so it is read at
        // most once and only when such an occurrence is actually highlighted.
        let mut text: Option<Option<std::borrow::Cow<'_, str>>> = None;
        let mut seen: FxHashSet<(u32, u32)> = FxHashSet::default();
        let mut out = Vec::new();
        let mut range_cache = SpanRangeCache::default();
        for occ in &file.summary.occurrences {
            if !seen.insert((occ.span.start_byte, occ.span.end_byte)) {
                continue;
            }
            let Some(resolved) =
                resolve_occurrence_with_mode(&self.index, fid, occ, ResolveMode::Strict)
            else {
                continue;
            };
            if !same_highlight_target(&target, &resolved) {
                continue;
            }
            let kind = match occ.kind {
                OccKind::DeclName => DocumentHighlightKind::WRITE,
                OccKind::ImportRef | OccKind::TypeRef | OccKind::SupertypeRef => {
                    DocumentHighlightKind::TEXT
                }
                _ => {
                    let text = text.get_or_insert_with(|| self.index.file_text(fid));
                    match text.as_deref() {
                        Some(text) if occurrence_is_write(text, occ) => {
                            DocumentHighlightKind::WRITE
                        }
                        _ => DocumentHighlightKind::READ,
                    }
                }
            };
            out.push(DocumentHighlight {
                range: self.span_to_lsp_range_cached(fid, occ.span, &mut range_cache),
                kind: Some(kind),
            });
        }
        out.sort_by_key(|h| {
            (
                h.range.start.line,
                h.range.start.character,
                h.range.end.line,
                h.range.end.character,
            )
        });
        out
    }

    pub fn handle_hover(&mut self, params: HoverParams) -> Option<Hover> {
        let uri = &params.text_document_position_params.text_document.uri;
        let position = params.text_document_position_params.position;
        let file_id = self
            .resolve_file_id(uri)
            .or_else(|| self.sync_non_file_document(uri));
        let hover_kind = self.hover_markup_kind();
        if let Some(fid) = file_id {
            let (line, col) = self.lsp_pos_to_utf8(fid, position);
            let info = hover_at(&self.index, fid, line, col)?;
            return Some(Hover {
                contents: HoverContents::Markup(markup_content(hover_kind, info.markdown)),
                range: info.span.map(|s| self.span_to_lsp_range(fid, s)),
            });
        }
        // Android XML (manifest, layouts, values) is not a workspace source file: resolve
        // the cursor against the Android resource index, like definition/references do.
        let path = uri_to_path(uri)?;
        let text = self.index.path_text(&path)?;
        let byte = byte_offset_for_position(&text, position)?;
        let ResolvedTarget::AndroidResource {
            namespace,
            kind,
            name,
            entries,
            ..
        } = resolve_android_xml_at(&self.index, &path, byte)?
        else {
            return None;
        };
        let mut value = format!("**Android resource** `{}/{}`", kind.as_r_class_name(), name);
        if let Some(ns) = namespace {
            value.push_str(&format!("\n\nNamespace: `{ns}`"));
        }
        if let Some(entry) = entries.first() {
            if let Some(preview) = &entry.value_preview {
                value.push_str(&format!("\n\nValue: `{preview}`"));
            }
            value.push_str(&format!(
                "\n\nDefined in `{}`:{} ",
                entry.file.display(),
                entry.line + 1
            ));
        }
        Some(Hover {
            contents: HoverContents::Markup(markup_content(hover_kind, value)),
            range: None,
        })
    }

    #[allow(deprecated)]
    pub fn handle_document_symbol(
        &mut self,
        params: DocumentSymbolParams,
    ) -> Option<DocumentSymbolResponse> {
        self.handle_document_symbol_with_cancel(params, None)
    }

    #[allow(deprecated)]
    fn handle_document_symbol_with_cancel(
        &mut self,
        params: DocumentSymbolParams,
        token: Option<&CancelToken>,
    ) -> Option<DocumentSymbolResponse> {
        let fid = self
            .resolve_file_id(&params.text_document.uri)
            .or_else(|| self.sync_non_file_document(&params.text_document.uri))?;
        let f = self.index.get_file(fid)?;
        let syms = build_doc_symbols_linear(self, fid, &f.summary.decls, token)?;
        // LSP 3.17 only permits `DocumentSymbol[]` when the client advertises
        // `hierarchicalDocumentSymbolSupport`; otherwise respond with flat
        // `SymbolInformation[]`, which every client can deserialize (#321).
        let hierarchical = self
            .client_capabilities
            .text_document
            .as_ref()
            .and_then(|t| t.document_symbol.as_ref())
            .and_then(|d| d.hierarchical_document_symbol_support)
            .unwrap_or(false);
        if hierarchical {
            Some(DocumentSymbolResponse::Nested(syms))
        } else {
            let mut flat = Vec::new();
            flatten_document_symbols(syms, &params.text_document.uri, None, &mut flat);
            Some(DocumentSymbolResponse::Flat(flat))
        }
    }

    #[allow(deprecated)]
    pub fn handle_workspace_symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Option<WorkspaceSymbolResponse> {
        self.handle_workspace_symbol_with_cancel(params, None)
    }

    #[allow(deprecated)]
    fn handle_workspace_symbol_with_cancel(
        &self,
        params: WorkspaceSymbolParams,
        token: Option<&CancelToken>,
    ) -> Option<WorkspaceSymbolResponse> {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let results = self.index.search_symbols(&params.query, 100);
        let mut cache = SpanRangeCache::default();
        let mut infos: Vec<SymbolInformation> = Vec::with_capacity(results.len());
        for (did, _) in results {
            if token.map_or(false, |t| t.check()) {
                return None;
            }
            let Some(d) = self.index.get_decl(did) else {
                continue;
            };
            let Some(f) = self.index.get_file(did.file) else {
                continue;
            };
            let container_name = d
                .parent_idx
                .and_then(|p| f.summary.decls.get(p as usize))
                .map(|p| p.fqn.clone())
                .or_else(|| {
                    if f.summary.package.is_empty() {
                        None
                    } else {
                        Some(f.summary.package.clone())
                    }
                });
            let Some(uri) = self.path_uri(&f.path) else {
                continue;
            };
            infos.push(SymbolInformation {
                name: d.name.clone(),
                kind: decl_kind_to_lsp(d.kind),
                tags: deprecated_tags(d.modifiers.is_deprecated),
                deprecated: deprecated_flag(d.modifiers.is_deprecated),
                location: Location {
                    uri,
                    range: self.span_to_lsp_range_cached(did.file, d.name_span, &mut cache),
                },
                container_name,
            });
        }
        Some(WorkspaceSymbolResponse::Flat(infos))
    }

    pub fn handle_prepare_rename(
        &mut self,
        params: TextDocumentPositionParams,
    ) -> Option<PrepareRenameResponse> {
        let uri = &params.text_document.uri;
        if let Some(fid) = self
            .resolve_file_id(uri)
            .or_else(|| self.sync_non_file_document(uri))
        {
            let (line, col) = self.lsp_pos_to_utf8(fid, params.position);
            let (_target, span, placeholder) = can_rename_at(&self.index, fid, line, col).ok()?;
            return Some(PrepareRenameResponse::RangeWithPlaceholder {
                range: self.span_to_lsp_range(fid, span),
                placeholder,
            });
        }
        // Android XML resources are not workspace source files: resolve the cursor against
        // the Android resource index instead so rename can start from `@string/foo` or the
        // values declaration itself.
        let path = uri_to_path(&params.text_document.uri)?;
        let text = self.index.path_text(&path)?;
        let byte = byte_offset_for_position(&text, params.position)?;
        let (span, placeholder) = android_xml_rename_span(&self.index, &path, byte)?;
        Some(PrepareRenameResponse::RangeWithPlaceholder {
            range: span_to_range_with_text(&text, span),
            placeholder,
        })
    }

    pub fn handle_rename(&mut self, params: RenameParams) -> std::result::Result<WorkspaceEdit, String> {
        self.handle_rename_with_cancel(params, None)
    }

    fn handle_rename_with_cancel(
        &mut self,
        params: RenameParams,
        token: Option<&CancelToken>,
    ) -> std::result::Result<WorkspaceEdit, String> {
        if token.map_or(false, |t| t.check()) {
            return Err("request cancelled".to_string());
        }
        let uri = &params.text_document_position.text_document.uri;
        let edits = if let Some(fid) = self
            .resolve_file_id(uri)
            .or_else(|| self.sync_non_file_document(uri))
        {
            let (line, col) = self.lsp_pos_to_utf8(fid, params.text_document_position.position);
            // The reference search below is the expensive part; observe a cancellation that
            // arrived while the cursor was being resolved before starting it.
            if token.map_or(false, |t| t.check()) {
                return Err("request cancelled".to_string());
            }
            let edits = plan_rename(&self.index, fid, line, col, &params.new_name);
            if token.map_or(false, |t| t.check()) {
                return Err("request cancelled".to_string());
            }
            edits?
        } else {
            let path = uri_to_path(uri).ok_or_else(|| "Invalid document URI".to_string())?;
            let text = self
                .index
                .path_text(&path)
                .ok_or_else(|| format!("Cannot read {}", path.display()))?;
            let byte = byte_offset_for_position(&text, params.text_document_position.position)
                .ok_or_else(|| "Invalid cursor position".to_string())?;
            let (kind, name, namespace) = android_resource_at_xml(&self.index, &path, byte)
                .ok_or_else(|| "No renameable symbol at cursor".to_string())?;
            if token.map_or(false, |t| t.check()) {
                return Err("request cancelled".to_string());
            }
            let edits = plan_android_resource_rename(
                &self.index,
                kind,
                &name,
                namespace.as_deref(),
                &params.new_name,
            );
            if token.map_or(false, |t| t.check()) {
                return Err("request cancelled".to_string());
            }
            edits?
        };

        let mut cache = SpanRangeCache::default();
        let mut changes: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
        let mut file_renames: Vec<RenameFile> = Vec::new();
        for e in edits {
            // Converting every edit to a UTF-16 range is linear in the reference count;
            // abandon it as soon as the client cancels instead of building a huge edit map.
            if token.map_or(false, |t| t.check()) {
                return Err("request cancelled".to_string());
            }
            if let Some((from, to)) = e.file_rename {
                if let (Some(old_uri), Some(new_uri)) = (self.path_uri(&from), self.path_uri(&to)) {
                    file_renames.push(RenameFile {
                        old_uri,
                        new_uri,
                        options: None,
                        annotation_id: None,
                    });
                }
                continue;
            }
            if let Some(uri) = self.path_uri(&e.path) {
                let range = self.span_to_lsp_range_path_cached(&e.path, e.span, &mut cache);
                changes.entry(uri).or_default().push(TextEdit {
                    range,
                    new_text: e.new_text,
                });
            }
        }

        // LSP 3.17: `documentChanges` requires client support, and a `RenameFile` resource
        // operation additionally requires `resourceOperations: ["rename"]` (#367).
        let workspace_edit = self
            .client_capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.workspace_edit.as_ref());
        let supports_document_changes = workspace_edit
            .and_then(|c| c.document_changes)
            .unwrap_or(false);
        let supports_file_rename = workspace_edit
            .and_then(|c| c.resource_operations.as_ref())
            .is_some_and(|ops| ops.contains(&ResourceOperationKind::Rename));
        if file_renames.is_empty() || !supports_document_changes || !supports_file_rename {
            // Plain `changes` only: no file rename can be expressed, so every text edit
            // must stay on its original URI.
            return Ok(WorkspaceEdit {
                changes: Some(changes),
                ..Default::default()
            });
        }

        // LSP 3.17 applies `documentChanges` in array order: after `RenameFile(from, to)` the
        // `from` document no longer exists, so text edits for it must address the NEW URI (#319).
        let renamed: HashMap<Uri, Uri> = file_renames
            .iter()
            .map(|r| (r.old_uri.clone(), r.new_uri.clone()))
            .collect();
        let mut remapped: HashMap<Uri, Vec<TextEdit>> = HashMap::new();
        for (uri, edits) in changes.drain() {
            let target = renamed.get(&uri).cloned().unwrap_or(uri);
            remapped.entry(target).or_default().extend(edits);
        }
        changes = remapped;

        // Resource operations must precede text edits (LSP 3.17 `documentChanges`): the file
        // is renamed first and the edits then apply to its new URI (#274).
        let mut operations: Vec<DocumentChangeOperation> = file_renames
            .into_iter()
            .map(|r| DocumentChangeOperation::Op(ResourceOp::Rename(r)))
            .collect();
        let mut uris: Vec<Uri> = changes.keys().cloned().collect();
        uris.sort_by(|a, b| a.as_str().cmp(b.as_str()));
        for uri in uris {
            let edits = changes.remove(&uri).unwrap_or_default();
            operations.push(DocumentChangeOperation::Edit(TextDocumentEdit {
                text_document: OptionalVersionedTextDocumentIdentifier { uri, version: None },
                edits: edits.into_iter().map(OneOf::Left).collect(),
            }));
        }
        Ok(WorkspaceEdit {
            document_changes: Some(DocumentChanges::Operations(operations)),
            ..Default::default()
        })
    }

    pub fn handle_prepare_call_hierarchy(
        &mut self,
        params: CallHierarchyPrepareParams,
    ) -> Option<Vec<CallHierarchyItem>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let fid = self
            .resolve_file_id(uri)
            .or_else(|| self.sync_non_file_document(uri))?;
        let (line, col) = self.lsp_pos_to_utf8(fid, params.text_document_position_params.position);
        if let Some(ResolvedTarget::WorkspaceDecl(did)) = resolve_at(&self.index, fid, line, col) {
            let mut cache = SpanRangeCache::default();
            return self
                .decl_to_call_hierarchy_item(did, &mut cache)
                .map(|item| vec![item]);
        }
        None
    }

    pub fn handle_incoming_calls(
        &self,
        params: CallHierarchyIncomingCallsParams,
    ) -> Option<Vec<CallHierarchyIncomingCall>> {
        self.handle_incoming_calls_with_cancel(params, None)
    }

    fn handle_incoming_calls_with_cancel(
        &self,
        params: CallHierarchyIncomingCallsParams,
        token: Option<&CancelToken>,
    ) -> Option<Vec<CallHierarchyIncomingCall>> {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let did = self.resolve_hierarchy_data(params.item.data.as_ref()?)?;
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let edges = call_hierarchy_incoming(&self.index, did);
        let mut cache = SpanRangeCache::default();
        let mut items: Vec<CallHierarchyIncomingCall> = Vec::with_capacity(edges.len());
        for e in edges {
            if token.map_or(false, |t| t.check()) {
                return None;
            }
            let caller = e.caller_or_callee;
            let Some(from) = self.decl_to_call_hierarchy_item(caller, &mut cache) else {
                continue;
            };
            let mut from_ranges = Vec::with_capacity(e.call_sites.len());
            for s in e.call_sites {
                if token.map_or(false, |t| t.check()) {
                    return None;
                }
                from_ranges.push(self.span_to_lsp_range_cached(caller.file, s, &mut cache));
            }
            items.push(CallHierarchyIncomingCall { from, from_ranges });
        }
        Some(items)
    }

    pub fn handle_outgoing_calls(
        &self,
        params: CallHierarchyOutgoingCallsParams,
    ) -> Option<Vec<CallHierarchyOutgoingCall>> {
        self.handle_outgoing_calls_with_cancel(params, None)
    }

    fn handle_outgoing_calls_with_cancel(
        &self,
        params: CallHierarchyOutgoingCallsParams,
        token: Option<&CancelToken>,
    ) -> Option<Vec<CallHierarchyOutgoingCall>> {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let did = self.resolve_hierarchy_data(params.item.data.as_ref()?)?;
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let edges = call_hierarchy_outgoing(&self.index, did);
        let mut cache = SpanRangeCache::default();
        let mut items: Vec<CallHierarchyOutgoingCall> = Vec::with_capacity(edges.len());
        for e in edges {
            if token.map_or(false, |t| t.check()) {
                return None;
            }
            let Some(to) = self.decl_to_call_hierarchy_item(e.caller_or_callee, &mut cache) else {
                continue;
            };
            let mut from_ranges = Vec::with_capacity(e.call_sites.len());
            for s in e.call_sites {
                if token.map_or(false, |t| t.check()) {
                    return None;
                }
                from_ranges.push(self.span_to_lsp_range_cached(did.file, s, &mut cache));
            }
            items.push(CallHierarchyOutgoingCall { to, from_ranges });
        }
        Some(items)
    }

    pub fn handle_prepare_type_hierarchy(
        &mut self,
        params: TypeHierarchyPrepareParams,
    ) -> Option<Vec<TypeHierarchyItem>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let fid = self
            .resolve_file_id(uri)
            .or_else(|| self.sync_non_file_document(uri))?;
        let (line, col) = self.lsp_pos_to_utf8(fid, params.text_document_position_params.position);
        if let Some(ResolvedTarget::WorkspaceDecl(did)) = resolve_at(&self.index, fid, line, col) {
            if self.index.get_decl(did)?.kind.is_type() {
                let mut cache = SpanRangeCache::default();
                return self
                    .decl_to_type_hierarchy_item(did, &mut cache)
                    .map(|i| vec![i]);
            }
        }
        None
    }

    pub fn handle_supertypes(
        &self,
        params: TypeHierarchySupertypesParams,
    ) -> Option<Vec<TypeHierarchyItem>> {
        self.handle_supertypes_with_cancel(params, None)
    }

    fn handle_supertypes_with_cancel(
        &self,
        params: TypeHierarchySupertypesParams,
        token: Option<&CancelToken>,
    ) -> Option<Vec<TypeHierarchyItem>> {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let did = self.resolve_hierarchy_data(params.item.data.as_ref()?)?;
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let supers = type_hierarchy_supertypes(&self.index, did);
        let mut cache = SpanRangeCache::default();
        let mut items = Vec::with_capacity(supers.len());
        for s in supers {
            if token.map_or(false, |t| t.check()) {
                return None;
            }
            if let Some(item) = self.decl_to_type_hierarchy_item(s, &mut cache) {
                items.push(item);
            }
        }
        Some(items)
    }

    pub fn handle_subtypes(
        &self,
        params: TypeHierarchySubtypesParams,
    ) -> Option<Vec<TypeHierarchyItem>> {
        self.handle_subtypes_with_cancel(params, None)
    }

    fn handle_subtypes_with_cancel(
        &self,
        params: TypeHierarchySubtypesParams,
        token: Option<&CancelToken>,
    ) -> Option<Vec<TypeHierarchyItem>> {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let did = self.resolve_hierarchy_data(params.item.data.as_ref()?)?;
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let subs = type_hierarchy_subtypes(&self.index, did);
        let mut cache = SpanRangeCache::default();
        let mut items = Vec::with_capacity(subs.len());
        for s in subs {
            if token.map_or(false, |t| t.check()) {
                return None;
            }
            if let Some(item) = self.decl_to_type_hierarchy_item(s, &mut cache) {
                items.push(item);
            }
        }
        Some(items)
    }

    pub fn handle_completion(
        &mut self,
        params: CompletionParams,
    ) -> Option<CompletionResponse> {
        self.handle_completion_with_cancel(params, None)
    }

    fn handle_completion_with_cancel(
        &mut self,
        params: CompletionParams,
        token: Option<&CancelToken>,
    ) -> Option<CompletionResponse> {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let uri = &params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        let file_id = self
            .resolve_file_id(uri)
            .or_else(|| self.sync_non_file_document(uri));
        let result = if let Some(fid) = file_id {
            let (line, utf8_col) = self.lsp_pos_to_utf8(fid, pos);
            let text = self.index.file_text(fid).map(|t| t.into_owned())?;
            complete_at(&self.index, fid, &text, line, utf8_col)
        } else {
            // Android XML (manifest, layouts, values) is not a workspace source file:
            // complete resource references and attribute names from the Android index.
            let path = uri_to_path(uri)?;
            let text = self.index.path_text(&path)?;
            let byte = byte_offset_for_position(&text, pos)?;
            complete_android_xml_at(&self.index, &path, &text, byte)
        };

        Some(CompletionResponse::List(CompletionList {
            is_incomplete: result.is_incomplete,
            items: completion_items(
                result,
                self.completion_documentation_kind(),
                self.snippet_support(),
                token,
            )?,
        }))
    }

    pub fn handle_signature_help(
        &mut self,
        params: SignatureHelpParams,
    ) -> Option<SignatureHelp> {
        let fid = self
            .resolve_file_id(&params.text_document_position_params.text_document.uri)
            .or_else(|| {
                self.sync_non_file_document(
                    &params.text_document_position_params.text_document.uri,
                )
            })?;
        let pos = params.text_document_position_params.position;
        let (line, utf8_col) = self.lsp_pos_to_utf8(fid, pos);
        let source_text = self.index.file_text(fid).map(|t| t.into_owned())?;

        let result = signature_help_at(&self.index, fid, &source_text, line, utf8_col)?;
        let doc_kind = self.signature_documentation_kind();
        let signatures = result
            .signatures
            .into_iter()
            .map(|sig| {
                // Emit exact UTF-16 `ParameterLabel::LabelOffsets([start, end])` so identical
                // parameter labels like `(Int, Int)` highlight the active parameter unambiguously (#32)!
                let mut search_from = sig.label.find('(').map(|p| p + 1).unwrap_or(0);
                let params: Vec<ParameterInformation> = sig
                    .parameters
                    .into_iter()
                    .map(|p| {
                        let label = if let Some(rel) = sig.label[search_from..].find(&p.label) {
                            let bstart = search_from + rel;
                            let bend = bstart + p.label.len();
                            search_from = bend;
                            let u16_start = sig.label[..bstart].encode_utf16().count() as u32;
                            let u16_end = u16_start + p.label.encode_utf16().count() as u32;
                            ParameterLabel::LabelOffsets([u16_start, u16_end])
                        } else {
                            ParameterLabel::Simple(p.label)
                        };
                        ParameterInformation {
                            label,
                            documentation: None,
                        }
                    })
                    .collect();
                SignatureInformation {
                    label: sig.label,
                    documentation: sig
                        .documentation
                        .map(|d| Documentation::MarkupContent(markup_content(doc_kind.clone(), d))),
                    parameters: Some(params),
                    active_parameter: sig.active_parameter,
                }
            })
            .collect();

        Some(SignatureHelp {
            signatures,
            active_signature: Some(result.active_signature),
            active_parameter: result.active_parameter,
        })
    }

    pub fn handle_code_action(&mut self, params: CodeActionParams) -> Option<CodeActionResponse> {
        self.handle_code_action_with_cancel(params, None)
    }

    fn handle_code_action_with_cancel(
        &mut self,
        params: CodeActionParams,
        token: Option<&CancelToken>,
    ) -> Option<CodeActionResponse> {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let uri = params.text_document.uri;
        let fid = self
            .resolve_file_id(&uri)
            .or_else(|| self.sync_non_file_document(&uri))?;
        let (line, utf8_col) = self.lsp_pos_to_utf8(fid, params.range.start);
        let source_text = self.index.file_text(fid).map(|t| t.into_owned())?;

        // LSP 3.17 `context.only`: hierarchical prefix filtering (a request for `source`
        // includes `source.organizeImports`, but not `quickfix`). An empty list keeps the
        // historical "no filtering" behavior.
        let only: Option<Vec<String>> = params
            .context
            .only
            .clone()
            .filter(|kinds| !kinds.is_empty())
            .map(|kinds| kinds.into_iter().map(|k| k.as_str().to_string()).collect());
        let only_strs: Option<Vec<&str>> = only
            .as_ref()
            .map(|kinds| kinds.iter().map(String::as_str).collect());
        let allows = |kind: SuggestionKind| match &only_strs {
            None => true,
            Some(only) => only.iter().any(|o| kind.as_str().starts_with(*o)),
        };
        let kind_of = |kind: SuggestionKind| match kind {
            SuggestionKind::QuickFix => CodeActionKind::QUICKFIX,
            SuggestionKind::Refactor => CodeActionKind::REFACTOR,
            SuggestionKind::SourceOrganizeImports => CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
        };

        let literal_support = self.code_action_literal_support();
        let kind_of_refactor = SuggestionKind::Refactor.as_str();
        // `context.only` explicitly names a `refactor` kind (as opposed to "no filter").
        let asks_refactor = only_strs.as_ref().map_or(false, |only| {
            only.iter()
                .any(|o| kind_of_refactor.starts_with(*o))
        });
        let allows_refactor = allows(SuggestionKind::Refactor);
        let resolve_support = self.code_action_resolve_support() && literal_support;
        // Safe Delete runs a workspace reference search. Always defer it to
        // `codeAction/resolve` when the client can resolve edits lazily. A client without
        // resolve support only pays for the eager search when it explicitly asked for
        // `refactor`, and even then only while the estimated work (declarations in the
        // deleted subtree x their identifier postings) stays bounded: a file count says
        // nothing about the cost of the search (#500).
        let eager_safe_delete = !resolve_support
            && allows_refactor
            && literal_support
            && asks_refactor
            && self
                .estimated_safe_delete_work(fid, line, utf8_col)
                .map_or(false, |work| work <= SAFE_DELETE_EAGER_WORK_BUDGET);
        let defer_safe_delete = allows_refactor && literal_support && !eager_safe_delete;
        let mut effective_only = only_strs.clone();
        if !eager_safe_delete {
            match &mut effective_only {
                Some(only) => only.retain(|o| !kind_of_refactor.starts_with(*o)),
                None => effective_only = Some(vec!["quickfix", "source.organizeImports"]),
            }
        }

        // The eager Safe Delete search below is the only remaining long synchronous
        // computation in this handler: honor a cancellation that arrived while planning.
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let suggestions = code_actions_at_with_overlays(
            &self.index,
            fid,
            &source_text,
            line,
            utf8_col,
            &self.index.text_overlays,
            effective_only.as_deref(),
        );
        let has_non_ascii = self
            .index
            .get_file(fid)
            .map_or(false, |f| f.summary.has_non_ascii);
        let line_idx = has_non_ascii.then(|| utf16::LineIndex::new(source_text));

        let mut actions: Vec<CodeActionOrCommand> = Vec::new();
        for sug in suggestions {
            if token.map_or(false, |t| t.check()) {
                return None;
            }
            if !allows(sug.kind) {
                continue;
            }
            let edit = code_action_workspace_edit(&uri, sug.edits, line_idx.as_ref());
            // Clients without `codeActionLiteralSupport` cannot deserialize a
            // structured CodeAction, and a Command would need a
            // `workspace/executeCommand` handler this server does not provide (#466).
            if literal_support {
                actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                    title: sug.title,
                    kind: Some(kind_of(sug.kind)),
                    edit: Some(edit),
                    is_preferred: Some(sug.is_preferred),
                    ..Default::default()
                }));
            }
        }

        // Lightweight unresolved Safe Delete: the reference search is deferred to
        // `codeAction/resolve` (or, without resolve support, only runs eagerly for an
        // explicit `refactor` request under the work budget above).
        if defer_safe_delete {
            if let Some(title) = safe_delete_title(&self.index, fid, line, utf8_col) {
                actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                    title,
                    kind: Some(CodeActionKind::REFACTOR),
                    data: Some(serde_json::json!({
                        "uri": uri,
                        "line": params.range.start.line,
                        "character": params.range.start.character,
                        "kind": "safeDelete",
                    })),
                    ..Default::default()
                }));
            }
        }

        Some(actions)
    }

    /// `codeAction/resolve`: fill in the deferred `Safe Delete` edit computed by
    /// [`safe_delete_action`](knav_resolve::safe_delete_action). Any other action is returned
    /// unchanged.
    pub fn handle_code_action_resolve(&mut self, action: CodeAction) -> Option<CodeAction> {
        self.handle_code_action_resolve_with_cancel(action, None)
    }

    fn handle_code_action_resolve_with_cancel(
        &mut self,
        mut action: CodeAction,
        token: Option<&CancelToken>,
    ) -> Option<CodeAction> {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let data = action.data.clone()?;
        if data.get("kind").and_then(|v| v.as_str()) != Some("safeDelete") {
            return Some(action);
        }
        let uri: Uri = serde_json::from_value(data.get("uri")?.clone()).ok()?;
        let line = data.get("line")?.as_u64()? as u32;
        let character = data.get("character")?.as_u64()? as u32;
        let fid = self
            .resolve_file_id(&uri)
            .or_else(|| self.sync_non_file_document(&uri))?;
        let (line, utf8_col) = self.lsp_pos_to_utf8(fid, Position::new(line, character));
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        // `codeAction/resolve` is the path modern clients use for Safe Delete, so it needs
        // the same work budget as the eager path: past it, keep the cheap unresolved action
        // instead of running an unbounded workspace reference search (and never emit a
        // partial or wrong delete edit).
        match self.estimated_safe_delete_work(fid, line, utf8_col) {
            Some(work) if work <= SAFE_DELETE_EAGER_WORK_BUDGET => {}
            _ => return Some(action),
        }
        let source_text = self.index.file_text(fid).map(|t| t.into_owned())?;
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let Some(suggestion) = safe_delete_action(&self.index, fid, &source_text, line, utf8_col)
        else {
            // Still referenced (or otherwise unsafe): keep the action but without an edit.
            return Some(action);
        };
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let has_non_ascii = self
            .index
            .get_file(fid)
            .map_or(false, |f| f.summary.has_non_ascii);
        let line_idx = has_non_ascii.then(|| utf16::LineIndex::new(source_text));
        action.title = suggestion.title;
        action.kind = Some(CodeActionKind::REFACTOR);
        action.edit = Some(code_action_workspace_edit(
            &uri,
            suggestion.edits,
            line_idx.as_ref(),
        ));
        action.data = None;
        Some(action)
    }

    /// Rough cost of an eager Safe Delete at `(line, col)`: every declaration in the deleted
    /// subtree times the size of its identifier posting list (the references search dominates
    /// on that product). `None` when the cursor is not on a declaration name, where Safe
    /// Delete is not offered anyway.
    fn estimated_safe_delete_work(&self, fid: FileId, line: u32, col: u32) -> Option<usize> {
        let file = self.index.get_file(fid)?;
        let (decl_idx, _) = file.summary.decl_at_name(line, col)?;
        let mut total = 0usize;
        let mut seen: FxHashSet<DeclId> = FxHashSet::default();
        let mut stack = vec![DeclId {
            file: fid,
            idx: decl_idx,
        }];
        while let Some(did) = stack.pop() {
            if !seen.insert(did) {
                continue;
            }
            let decl = self.index.decl(did);
            let postings = self
                .index
                .ident_to_files
                .get(decl.name.as_str())
                .map_or(0, |files| files.len());
            total = total.saturating_add(1 + postings);
            stack.extend(self.index.members_of(did).iter().copied());
        }
        Some(total)
    }

    /// UTF-16 `LineIndex` for `fid`, but only when the file actually contains non-ASCII text
    /// (pure-ASCII documents are already UTF-16 == UTF-8 and take the O(1) fast path).
    fn line_index_for(&self, fid: FileId) -> Option<utf16::LineIndex> {
        let has_non_ascii = self
            .index
            .get_file(fid)
            .map_or(false, |f| f.summary.has_non_ascii);
        if has_non_ascii {
            self.index
                .file_text(fid)
                .map(|t| utf16::LineIndex::new(t.into_owned()))
        } else {
            None
        }
    }

    pub fn handle_semantic_tokens_full(
        &mut self,
        params: SemanticTokensParams,
    ) -> Option<SemanticTokensResult> {
        self.handle_semantic_tokens_full_with_cancel(params, None)
    }

    fn handle_semantic_tokens_full_with_cancel(
        &mut self,
        params: SemanticTokensParams,
        token: Option<&CancelToken>,
    ) -> Option<SemanticTokensResult> {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let fid = self
            .resolve_file_id(&params.text_document.uri)
            .or_else(|| self.sync_non_file_document(&params.text_document.uri))?;
        let spans = collect_semantic_tokens(&self.index, fid);
        let line_idx = self.line_index_for(fid);
        Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data: encode_semantic_tokens(spans, line_idx.as_ref(), token)?,
        }))
    }

    /// `textDocument/semanticTokens/range` (#246): slice the full token stream to the tokens
    /// overlapping the requested UTF-16 range. Filtering converts the range to UTF-8 columns
    /// through the same `LineIndex` used for encoding, so emoji/CJK text is never mis-sliced.
    pub fn handle_semantic_tokens_range(
        &mut self,
        params: SemanticTokensRangeParams,
    ) -> Option<SemanticTokensRangeResult> {
        self.handle_semantic_tokens_range_with_cancel(params, None)
    }

    fn handle_semantic_tokens_range_with_cancel(
        &mut self,
        params: SemanticTokensRangeParams,
        token: Option<&CancelToken>,
    ) -> Option<SemanticTokensRangeResult> {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let fid = self
            .resolve_file_id(&params.text_document.uri)
            .or_else(|| self.sync_non_file_document(&params.text_document.uri))?;
        let spans = collect_semantic_tokens_in_range(
            &self.index,
            fid,
            params.range.start.line,
            params.range.end.line,
        );
        let line_idx = self.line_index_for(fid);
        let (start_line, start_col) = range_pos_to_utf8(line_idx.as_ref(), params.range.start);
        let (end_line, end_col) = range_pos_to_utf8(line_idx.as_ref(), params.range.end);
        let mut in_range = Vec::new();
        for tok in spans {
            if token.map_or(false, |t| t.check()) {
                return None;
            }
            let token_start = (tok.span.start_line, tok.span.start_col);
            let token_end = (tok.span.end_line, tok.span.end_col);
            // Half-open overlap: token_end > range_start && token_start < range_end.
            if token_end > (start_line, start_col) && token_start < (end_line, end_col) {
                in_range.push(tok);
            }
        }
        let data = encode_semantic_tokens(in_range, line_idx.as_ref(), token)?;
        Some(SemanticTokensRangeResult::Tokens(SemanticTokens {
            result_id: None,
            data,
        }))
    }

    /// `textDocument/foldingRange` (#245): folds derived from the existing CST summary spans
    /// plus a text scan for comments, raw strings and region markers.
    pub fn handle_folding_range(&mut self, params: FoldingRangeParams) -> Option<Vec<FoldingRange>> {
        let fid = self
            .resolve_file_id(&params.text_document.uri)
            .or_else(|| self.sync_non_file_document(&params.text_document.uri))?;
        let summary = &self.index.get_file(fid)?.summary;
        let text = self.index.file_text(fid);
        Some(folding::folding_ranges(summary, text.as_deref()))
    }

    pub fn handle_inlay_hints(&mut self, params: InlayHintParams) -> Option<Vec<InlayHint>> {
        self.handle_inlay_hints_with_cancel(params, None)
    }

    fn handle_inlay_hints_with_cancel(
        &mut self,
        params: InlayHintParams,
        token: Option<&CancelToken>,
    ) -> Option<Vec<InlayHint>> {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let fid = self
            .resolve_file_id(&params.text_document.uri)
            .or_else(|| self.sync_non_file_document(&params.text_document.uri))?;
        let source_text = self.index.file_text(fid).map(|t| t.into_owned());
        let hints = match source_text.as_deref() {
            Some(src) => inlay_hints_with_source(
                &self.index,
                fid,
                src,
                params.range.start.line,
                params.range.end.line,
            ),
            None => inlay_hints(
                &self.index,
                fid,
                params.range.start.line,
                params.range.end.line,
            ),
        };
        let has_non_ascii = self
            .index
            .get_file(fid)
            .map_or(false, |f| f.summary.has_non_ascii);
        let line_idx = if has_non_ascii {
            source_text.map(utf16::LineIndex::new)
        } else {
            None
        };
        let mut out = Vec::with_capacity(hints.len());
        for h in hints {
            if token.map_or(false, |t| t.check()) {
                return None;
            }
            let utf16_col = line_idx
                .as_ref()
                .map(|li| li.utf8_to_utf16(h.line, h.col))
                .unwrap_or(h.col);
            // LSP ranges are half-open: start is inclusive, end is exclusive. Filter on the
            // full (line, UTF-16 character) range, not just the line numbers (#93).
            let start = params.range.start;
            let end = params.range.end;
            let after_start =
                h.line > start.line || (h.line == start.line && utf16_col >= start.character);
            let before_end =
                h.line < end.line || (h.line == end.line && utf16_col < end.character);
            if !(after_start && before_end) {
                continue;
            }
            out.push(InlayHint {
                position: Position::new(h.line, utf16_col),
                label: InlayHintLabel::String(h.label),
                kind: Some(if h.is_param_hint {
                    InlayHintKind::PARAMETER
                } else {
                    InlayHintKind::TYPE
                }),
                text_edits: None,
                tooltip: None,
                padding_left: None,
                padding_right: if h.is_param_hint { Some(true) } else { None },
                data: None,
            });
        }
        Some(out)
    }

    /// Safely resolve `HierarchyData` without panicking if the file was edited or shrunk.
    fn resolve_hierarchy_data(&self, val: &serde_json::Value) -> Option<DeclId> {
        let data: HierarchyData = serde_json::from_value(val.clone()).ok()?;
        let cand = DeclId {
            file: FileId(data.file),
            idx: data.idx,
        };
        if let Some(d) = self.index.get_decl(cand) {
            if data.fqn.is_empty() || d.fqn == data.fqn {
                return Some(cand);
            }
        }
        // Fallback: if declaration indices shifted after an edit, recover by FQN!
        if !data.fqn.is_empty() {
            if let Some(list) = self.index.fqn_to_decls.get(&data.fqn) {
                return list
                    .iter()
                    .copied()
                    .find(|d| d.file.0 == data.file)
                    .or_else(|| list.first().copied());
            }
        }
        None
    }

    fn target_to_goto_response(
        &self,
        target: ResolvedTarget,
        cache: &mut SpanRangeCache,
    ) -> Option<GotoDefinitionResponse> {
        match target {
            ResolvedTarget::WorkspaceDecl(did) => Some(GotoDefinitionResponse::Scalar(
                self.decl_to_location(did, cache)?,
            )),
            ResolvedTarget::LocalVar { file, span, .. } => Some(GotoDefinitionResponse::Scalar(
                Location {
                    uri: self.path_uri(&self.index.get_file(file)?.path)?,
                    range: self.span_to_lsp_range_cached(file, span, cache),
                },
            )),
            ResolvedTarget::NamedParam { decl, span, .. } => {
                Some(GotoDefinitionResponse::Scalar(Location {
                    uri: self.path_uri(&self.index.get_file(decl.file)?.path)?,
                    range: self.span_to_lsp_range_cached(decl.file, span, cache),
                }))
            }
            ResolvedTarget::AndroidNamespace { .. } => None,
            ResolvedTarget::TypeParam { decl, span, .. } => {
                Some(GotoDefinitionResponse::Scalar(Location {
                    uri: self.path_uri(&self.index.get_file(decl.file)?.path)?,
                    range: self.span_to_lsp_range_cached(decl.file, span, cache),
                }))
            }
            ResolvedTarget::AndroidResource {
                entries, is_kind, ..
            } => {
                // `R.<kind>` has no single declaration: point at its first (default-qualifier)
                // resource instead of dumping every member of the kind.
                let entries = if is_kind {
                    entries.into_iter().take(1).collect::<Vec<_>>()
                } else {
                    entries
                };
                let locs: Vec<Location> = entries
                    .into_iter()
                    .filter_map(|e| {
                        // `e.line`/`e.col` are UTF-8 byte positions in the text the resource
                        // index was built from (the open buffer when the XML is open), so
                        // decode them through the overlay-aware, request-scoped cache
                        // instead of re-reading stale disk text per entry (#480).
                        let span = TextSpan {
                            start_byte: 0,
                            end_byte: 0,
                            start_line: e.line,
                            start_col: e.col,
                            end_line: e.line,
                            end_col: e.col,
                        };
                        Some(Location {
                            uri: self.path_uri(&e.file)?,
                            range: self.span_to_lsp_range_path_cached(&e.file, span, cache),
                        })
                    })
                    .collect();
                if locs.len() == 1 {
                    Some(GotoDefinitionResponse::Scalar(locs.into_iter().next()?))
                } else if locs.is_empty() {
                    None
                } else {
                    Some(GotoDefinitionResponse::Array(locs))
                }
            }
            ResolvedTarget::FileFacade { file } => {
                let f = self.index.get_file(file)?;
                let pos = Position::new(0, 0);
                Some(GotoDefinitionResponse::Scalar(Location {
                    uri: self.path_uri(&f.path)?,
                    range: Range::new(pos, pos),
                }))
            }
            ResolvedTarget::BinarySymbol {
                fqn,
                member_name,
                member_index,
            } => {
                let cls = self.index.binary.lookup_fqn(&fqn)?;
                let (path, line) = self.index.binary.materialize_definition(
                    cls,
                    member_name.as_deref(),
                    member_index.map(|i| i as usize),
                    &self.index.cache_dir,
                )?;
                let pos = Position::new(line, 0);
                Some(GotoDefinitionResponse::Scalar(Location {
                    uri: self.path_uri(&path)?,
                    range: Range::new(pos, pos),
                }))
            }
        }
    }

    fn decl_to_location(&self, did: DeclId, cache: &mut SpanRangeCache) -> Option<Location> {
        let f = self.index.get_file(did.file)?;
        let d = self.index.get_decl(did)?;
        Some(Location {
            uri: self.path_uri(&f.path)?,
            range: self.span_to_lsp_range_cached(did.file, d.name_span, cache),
        })
    }

    fn decl_to_call_hierarchy_item(
        &self,
        did: DeclId,
        cache: &mut SpanRangeCache,
    ) -> Option<CallHierarchyItem> {
        let f = self.index.get_file(did.file)?;
        let d = self.index.get_decl(did)?;
        let mod_path = self
            .index
            .project
            .module(f.module_id)
            .map(|m| m.gradle_path.clone());
        Some(CallHierarchyItem {
            name: d.name.clone(),
            kind: decl_kind_to_lsp(d.kind),
            tags: deprecated_tags(d.modifiers.is_deprecated),
            detail: mod_path,
            uri: self.path_uri(&f.path)?,
            range: self.span_to_lsp_range_cached(did.file, d.full_span, cache),
            selection_range: self.span_to_lsp_range_cached(did.file, d.name_span, cache),
            data: serde_json::to_value(HierarchyData {
                file: did.file.0,
                idx: did.idx,
                fqn: d.fqn.clone(),
            })
            .ok(),
        })
    }

    fn decl_to_type_hierarchy_item(
        &self,
        did: DeclId,
        cache: &mut SpanRangeCache,
    ) -> Option<TypeHierarchyItem> {
        let f = self.index.get_file(did.file)?;
        let d = self.index.get_decl(did)?;
        Some(TypeHierarchyItem {
            name: d.name.clone(),
            kind: decl_kind_to_lsp(d.kind),
            tags: d.modifiers.is_deprecated.then_some(SymbolTag::DEPRECATED),
            detail: Some(d.fqn.clone()),
            uri: self.path_uri(&f.path)?,
            range: self.span_to_lsp_range_cached(did.file, d.full_span, cache),
            selection_range: self.span_to_lsp_range_cached(did.file, d.name_span, cache),
            data: serde_json::to_value(HierarchyData {
                file: did.file.0,
                idx: did.idx,
                fqn: d.fqn.clone(),
            })
            .ok(),
        })
    }
}

/// Send the watched-files dynamic registration request to the client when it supports it.
/// The client's response is ignored by the main loop.
pub fn register_watched_files(
    connection: &Connection,
    client_caps: &ClientCapabilities,
) -> Result<()> {
    if let Some(req) = LspEngine::watched_files_registration_request(client_caps) {
        connection.sender.send(Message::Request(req))?;
    }
    Ok(())
}

/// Build the workspace index once and record the `initialize` capabilities on the engine
/// that actually serves the session (#366).
fn open_engine(
    roots: &[PathBuf],
    opts: BuildOptions,
    capabilities: ClientCapabilities,
) -> Result<LspEngine> {
    let mut engine = LspEngine::open_workspaces(roots, opts)?;
    engine.set_client_capabilities(capabilities);
    Ok(engine)
}

/// Perform the LSP initialize handshake: read the request, VALIDATE the parameters, and
/// only then send `InitializeResult` (a malformed payload gets `InvalidParams` instead of a
/// success response followed by a crash, #481).
fn initialize_session(connection: &Connection) -> Result<InitializeParams> {
    let (id, params_val) = connection.initialize_start()?;
    let init_params: InitializeParams = match serde_json::from_value(params_val) {
        Ok(params) => params,
        Err(err) => {
            let resp = Response::new_err(
                id,
                ErrorCode::InvalidParams as i32,
                format!("invalid initialize params: {err}"),
            );
            connection.sender.send(Message::Response(resp))?;
            anyhow::bail!("invalid initialize params: {err}");
        }
    };
    let initialize_data = serde_json::json!({
        "capabilities": LspEngine::server_capabilities_json_for(Some(&init_params.capabilities)),
    });
    connection.initialize_finish(id, initialize_data)?;
    Ok(init_params)
}

/// Run the LSP server over stdio until the client sends `shutdown` + `exit`.
pub fn run_stdio_server(opts: BuildOptions) -> Result<()> {
    let (connection, io_threads) = Connection::stdio();
    let init_params = initialize_session(&connection)?;

    // `initialize_session` has already consumed the `initialized` notification, so the
    // server may now send requests to the client. Register for watched files when supported
    // so disk changes outside the editor actually reach the index (#216).
    register_watched_files(&connection, &init_params.capabilities)?;

    let mut roots = extract_root_paths(&init_params);
    if roots.is_empty() {
        roots.push(std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    }

    eprintln!(
        "[knav] indexing workspace{}...",
        roots
            .iter()
            .map(|r| format!(" {}", r.display()))
            .collect::<String>()
    );
    let progress = begin_startup_progress(&connection, &init_params.capabilities)?;
    let t0 = std::time::Instant::now();
    let engine_result = open_engine(&roots, opts, init_params.capabilities.clone());
    end_startup_progress(&connection, progress)?;
    let mut engine = engine_result?;
    if let Some(options) = init_params.initialization_options.as_ref() {
        // Opt-in only: absent/false keeps the exact pre-#507 startup and query path.
        let enabled = options
            .get("syntaxDiagnostics")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        engine.set_syntax_diagnostics(enabled);
    }
    eprintln!(
        "[knav] ready in {:.0}ms ({} modules, {} files, {} decls, {} bin classes, {} xml resources)",
        t0.elapsed().as_secs_f64() * 1000.0,
        engine.index.last_stats.module_count,
        engine.index.last_stats.file_count,
        engine.index.last_stats.decl_count,
        engine.index.last_stats.binary_class_count,
        engine.index.last_stats.android_resource_count,
    );

    main_loop(&connection, &mut engine)?;
    drop(connection);
    io_threads.join()?;
    Ok(())
}

/// Request ids cancelled with `$/cancelRequest` plus the in-flight polling plumbing.
///
/// The main loop stays single-threaded: while a handler runs its [`CancelToken`] is the
/// only reader of the connection receiver, so it can observe a `$/cancelRequest` that
/// arrives *during* the request. Every other polled message is re-queued in arrival order
/// and replayed into the inbox when the handler returns, so nothing is lost or reordered.
#[derive(Clone, Default)]
struct CancellationRegistry {
    state: Arc<Mutex<CancellationState>>,
    /// Non-blocking peek at the connection receiver (empty for the connection-less
    /// `dispatch_request` entry point).
    poll: Option<Arc<dyn Fn() -> Option<Message> + Send + Sync>>,
    /// Messages pulled out of the receiver by an in-flight token, in arrival order.
    requeued: Arc<Mutex<VecDeque<Message>>>,
}

#[derive(Default)]
struct CancellationState {
    cancelled: FxHashSet<RequestId>,
    flags: FxHashMap<RequestId, Arc<AtomicBool>>,
}

impl CancellationRegistry {
    /// A registry whose in-flight tokens may peek at the connection receiver through
    /// `poll`.
    fn connected(poll: Arc<dyn Fn() -> Option<Message> + Send + Sync>) -> Self {
        Self {
            poll: Some(poll),
            ..Self::default()
        }
    }

    /// Mark `id` cancelled, waking any token already handed out for it.
    fn cancel(&self, id: RequestId) {
        let mut state = self.state.lock().unwrap();
        state.cancelled.insert(id.clone());
        if let Some(flag) = state.flags.get(&id) {
            flag.store(true, Ordering::Relaxed);
        }
    }

    /// Append `msg` to the ordered replay queue drained after the current handler.
    fn requeue(&self, msg: Message) {
        self.requeued.lock().unwrap().push_back(msg);
    }

    /// Create the token observed by the handler for `id`.
    fn token(&self, id: RequestId) -> CancelToken {
        let mut state = self.state.lock().unwrap();
        let flag = state.flags.entry(id.clone()).or_default().clone();
        if state.cancelled.contains(&id) {
            flag.store(true, Ordering::Relaxed);
        }
        CancelToken {
            id,
            registry: self.clone(),
            flag,
            processed: std::cell::Cell::new(0),
        }
    }
}

/// Cheap cancellation token threaded through the long-running request handlers.
struct CancelToken {
    id: RequestId,
    registry: CancellationRegistry,
    flag: Arc<AtomicBool>,
    /// Units of work (occurrences, decls, items) examined before the abort. The token is
    /// thread-local to the main loop; only the registry and flag are shared.
    processed: std::cell::Cell<usize>,
}

/// Upper bound on receiver messages drained per [`CancelToken::check`] so polling can
/// never dominate the work unit it guards.
const IN_FLIGHT_POLL_BUDGET: usize = 16;

impl CancelToken {
    fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    /// Count one unit of work and report whether the request must stop.
    ///
    /// Besides the shared flag (set by the pre-dispatch collector), every check peeks at
    /// the connection receiver so a `$/cancelRequest` that arrives while this handler runs
    /// is observed here. Any other message is re-queued in order for the main loop.
    fn check(&self) -> bool {
        self.processed.set(self.processed.get() + 1);
        if self.is_cancelled() {
            return true;
        }
        self.poll_incoming();
        self.is_cancelled()
    }

    fn poll_incoming(&self) {
        let Some(poll) = self.registry.poll.as_ref() else {
            return;
        };
        for _ in 0..IN_FLIGHT_POLL_BUDGET {
            let Some(msg) = poll() else { break };
            match msg {
                Message::Notification(not) if not.method == "$/cancelRequest" => {
                    let id = serde_json::from_value::<CancelParams>(not.params.clone())
                        .ok()
                        .map(|p| request_id_from_number_or_string(p.id));
                    if id.as_ref() == Some(&self.id) {
                        self.flag.store(true, Ordering::Relaxed);
                    } else {
                        // Keep it in order: the next collection pass applies it only if
                        // the request is still queued, so a stale cancel can never poison
                        // a later request that reuses the id.
                        self.registry.requeue(Message::Notification(not));
                    }
                }
                other => self.registry.requeue(other),
            }
        }
    }

    fn processed(&self) -> usize {
        self.processed.get()
    }
}

impl Drop for CancelToken {
    fn drop(&mut self) {
        let mut state = self.registry.state.lock().unwrap();
        state.flags.remove(&self.id);
        state.cancelled.remove(&self.id);
    }
}

/// Report a cancelled request, exposing how many work units were examined so a test can
/// prove the handler aborted early instead of finishing and discarding the result.
fn cancelled_response(id: RequestId, token: &CancelToken) -> Response {
    Response {
        id,
        response_result: Err(lsp_server::ResponseError {
            code: ErrorCode::RequestCanceled as i32,
            message: "request cancelled".to_string(),
            data: Some(serde_json::json!({ "processed": token.processed() })),
        }),
    }
}

/// Run the LSP message loop until the client sends `shutdown` + `exit`.
///
/// Messages are drained into a local inbox before dispatching so that a
/// `$/cancelRequest` queued behind a burst of read requests is honoured before any of
/// them runs, and so pending document edits are applied before queries observe them.
pub fn main_loop(connection: &Connection, engine: &mut LspEngine) -> Result<()> {
    // Debounce window for opt-in syntax diagnostics (#507). One obvious policy knob.
    const SYNTAX_DIAGNOSTICS_DEBOUNCE: std::time::Duration =
        std::time::Duration::from_millis(200);
    // After `shutdown`, LSP 3.17 still requires the server to answer every request
    // (`InvalidRequest`), ignore every notification except `exit`, and keep running until
    // the client sends `exit`. Delegating this to `Connection::handle_shutdown` turned any
    // message in between into a `ProtocolError` that killed the server (#466).
    let mut shutdown_received = false;
    let mut inbox: VecDeque<Message> = VecDeque::new();
    let mut edits_since_reclaim: u32 = 0;
    // Debounced syntax diagnostics (#507): edits only mark buffers dirty; the parse and the
    // publish happen once the client has been quiet for the debounce window, so keystrokes
    // are never delayed. `None` means nothing is pending and `recv()` may block normally.
    let mut diagnostics_deadline: Option<std::time::Instant> = None;
    loop {
        if inbox.is_empty() {
            match diagnostics_deadline {
                Some(deadline) => {
                    let now = std::time::Instant::now();
                    if now < deadline {
                        match connection.receiver.recv_timeout(deadline - now) {
                            Ok(msg) => inbox.push_back(msg),
                            // Timeout (or disconnect): publish now. A disconnect is caught
                            // by the plain `recv()` on the next iteration.
                            Err(_) => {
                                publish_syntax_diagnostics(connection, engine)?;
                                diagnostics_deadline = None;
                                continue;
                            }
                        }
                    } else {
                        publish_syntax_diagnostics(connection, engine)?;
                        diagnostics_deadline = None;
                        continue;
                    }
                }
                None => match connection.receiver.recv() {
                    Ok(msg) => inbox.push_back(msg),
                    Err(_) => break,
                },
            }
        }
        // Drain everything the client has already sent. The loop stays single-threaded;
        // this only batches messages that are already queued.
        while let Ok(msg) = connection.receiver.try_recv() {
            inbox.push_back(msg);
        }
        // Quiescent point: no request is in flight, so the retired interner allocations left
        // behind by document edits can be freed without racing a live handle (#490).
        let edits = inbox
            .iter()
            .filter(|m| {
                matches!(m, Message::Notification(n) if is_document_notification(&n.method))
            })
            .count() as u32;
        if edits > 0 {
            edits_since_reclaim += edits;
            if edits_since_reclaim >= 256 {
                edits_since_reclaim = 0;
                knav_syntax::reclaim_retired_if_quiescent();
            }
        }
        if matches!(
            process_inbox(connection, engine, &mut inbox, &mut shutdown_received)?,
            LoopFlow::Exit
        ) {
            break;
        }
        // Only a document notification restarts the quiet window while something is
        // pending, so a burst of keystrokes coalesces into one publish. Unrelated traffic
        // (hover, `$/cancelRequest`, a client response) must not starve the pending
        // publish by pushing the deadline forward forever (#528). After `shutdown`
        // nothing may be published.
        if shutdown_received || !engine.has_pending_diagnostics() {
            diagnostics_deadline = None;
        } else if edits > 0 || diagnostics_deadline.is_none() {
            diagnostics_deadline =
                Some(std::time::Instant::now() + SYNTAX_DIAGNOSTICS_DEBOUNCE);
        }
    }
    // LSP 3.17: the server exits successfully only after `shutdown`; a plain client
    // disconnect must not look like a clean exit (#481).
    if shutdown_received {
        Ok(())
    } else {
        anyhow::bail!("client disconnected without a preceding `shutdown` request")
    }
}

enum LoopFlow {
    Continue,
    Exit,
}

/// Publish every diagnostic batch that became due (#507). Push diagnostics need no server
/// capability, so nothing is advertised when the option is off.
fn publish_syntax_diagnostics(connection: &Connection, engine: &mut LspEngine) -> Result<()> {
    for params in engine.take_pending_diagnostics() {
        connection.sender.send(Message::Notification(Notification::new(
            "textDocument/publishDiagnostics".to_string(),
            params,
        )))?;
    }
    Ok(())
}

fn is_exit_notification(msg: &Message) -> bool {
    matches!(msg, Message::Notification(not) if not.method == "exit")
}

fn is_document_notification(method: &str) -> bool {
    matches!(
        method,
        "textDocument/didOpen"
            | "textDocument/didChange"
            | "textDocument/didSave"
            | "textDocument/didClose"
    )
}

/// Process one drained batch: cancel queued requests, apply document edits, then run the
/// surviving messages in their original order.
fn process_inbox(
    connection: &Connection,
    engine: &mut LspEngine,
    inbox: &mut VecDeque<Message>,
    shutdown_received: &mut bool,
) -> Result<LoopFlow> {
    // Nothing after `exit` is ever processed.
    if let Some(pos) = inbox.iter().position(is_exit_notification) {
        inbox.truncate(pos + 1);
    }

    // Split at `shutdown`: messages queued behind it must keep the post-shutdown
    // semantics (`InvalidRequest` for requests, notifications ignored) instead of having
    // their document notifications hoisted ahead of the shutdown.
    let mut after_shutdown = VecDeque::new();
    let mut replay_behind_shutdown = *shutdown_received;
    if *shutdown_received {
        after_shutdown = std::mem::take(inbox);
    } else if let Some(pos) = inbox
        .iter()
        .position(|m| matches!(m, Message::Request(r) if r.method == "shutdown"))
    {
        after_shutdown = inbox.split_off(pos + 1);
        replay_behind_shutdown = true;
    }

    let cancellations = CancellationRegistry::connected({
        let receiver = connection.receiver.clone();
        Arc::new(move || receiver.try_recv().ok())
    });
    collect_cancellations(inbox, &cancellations);

    // #524: process the batch strictly in order. A request must observe the document state
    // it was sent with, so a later `didChange`/`didSave`/`didClose` is never hoisted ahead of
    // it. Only the leading run of document notifications before the next request is applied
    // (and consecutive `didChange`s in that run are coalesced).
    let mut recollect = false;
    while !inbox.is_empty() {
        // A handler may have peeked at the receiver and re-queued messages (including
        // cancels for requests still waiting here). Replay them in order and re-run the
        // pre-dispatch collector so those cancels keep their original meaning.
        if recollect {
            collect_cancellations(inbox, &cancellations);
            recollect = false;
        }
        if !*shutdown_received {
            apply_leading_document_notifications(engine, inbox);
        }
        let Some(msg) = inbox.pop_front() else {
            break;
        };
        let flow = handle_message(connection, engine, msg, shutdown_received, &cancellations)?;
        recollect |= drain_requeued(
            &cancellations,
            inbox,
            &mut after_shutdown,
            replay_behind_shutdown,
        );
        if matches!(flow, LoopFlow::Exit) {
            return Ok(LoopFlow::Exit);
        }
    }
    for msg in after_shutdown {
        if matches!(
            handle_message(connection, engine, msg, shutdown_received, &cancellations)?,
            LoopFlow::Exit
        ) {
            return Ok(LoopFlow::Exit);
        }
    }
    Ok(LoopFlow::Continue)
}

fn request_id_from_number_or_string(id: NumberOrString) -> RequestId {
    match id {
        NumberOrString::Number(n) => RequestId::from(n),
        NumberOrString::String(s) => RequestId::from(s),
    }
}

/// Move messages an in-flight token pulled out of the receiver back into the stream.
///
/// They arrived after everything already queued, so they are appended to the tail. When
/// this batch crosses a `shutdown` boundary the tail is the post-shutdown queue, which keeps
/// the stream order intact. Returns whether anything was replayed into the inbox (so the
/// pre-dispatch cancellation pass must run again).
fn drain_requeued(
    registry: &CancellationRegistry,
    inbox: &mut VecDeque<Message>,
    after_shutdown: &mut VecDeque<Message>,
    behind_shutdown: bool,
) -> bool {
    let mut requeued = registry.requeued.lock().unwrap();
    if requeued.is_empty() {
        return false;
    }
    if behind_shutdown {
        // Everything here is post-shutdown (`InvalidRequest` / ignored), so a cancel for a
        // request still waiting in the inbox is merely advisory and may be dropped with
        // the rest of the post-shutdown stream.
        after_shutdown.append(&mut requeued);
        false
    } else {
        inbox.append(&mut requeued);
        true
    }
}

/// Pull every `$/cancelRequest` out of the batch into the cancellation registry.
///
/// A request that was already dequeued (or is about to be dispatched) still observes the
/// cancellation through its token, so it aborts at the next loop boundary and answers
/// `RequestCanceled` (-32800) instead of running to completion.
fn collect_cancellations(inbox: &mut VecDeque<Message>, registry: &CancellationRegistry) {
    let pending: FxHashSet<RequestId> = inbox
        .iter()
        .filter_map(|msg| match msg {
            Message::Request(req) => Some(req.id.clone()),
            _ => None,
        })
        .collect();
    let mut retained = VecDeque::with_capacity(inbox.len());
    for msg in inbox.drain(..) {
        match &msg {
            Message::Notification(not) if not.method == "$/cancelRequest" => {
                if let Ok(params) = serde_json::from_value::<CancelParams>(not.params.clone()) {
                    let id = request_id_from_number_or_string(params.id);
                    // A cancel for a request that already answered must never poison a
                    // later request that reuses the id.
                    if pending.contains(&id) {
                        registry.cancel(id);
                    }
                }
            }
            _ => retained.push_back(msg),
        }
    }
    *inbox = retained;
}

fn did_change_params(not: &Notification) -> Option<DidChangeTextDocumentParams> {
    serde_json::from_value(not.params.clone()).ok()
}

/// Merge a consecutive `didChange` into the previous one for the same document.
/// Incremental edits are concatenated in order; a full replacement subsumes every change
/// before it. A version decrease is never merged (the handler's stale-version guard must
/// still see the older event and drop it).
fn merge_did_change_pair(
    previous: &Notification,
    next: &Notification,
) -> Option<Notification> {
    let prev = did_change_params(previous)?;
    let next = did_change_params(next)?;
    // Only consecutive versions merge: a gap can hide a stale event that the handler's
    // version guard would have dropped, and merging it would apply its edits anyway.
    if prev.text_document.uri != next.text_document.uri
        || next.text_document.version
            != prev.text_document.version.saturating_add(1)
    {
        return None;
    }
    let mut changes = prev.content_changes;
    changes.extend(next.content_changes);
    // The last full-document replacement resets the buffer, so earlier changes are moot.
    if let Some(last_full) = changes.iter().rposition(|c| c.range.is_none()) {
        changes.drain(..last_full);
    }
    let merged = DidChangeTextDocumentParams {
        text_document: next.text_document,
        content_changes: changes,
    };
    let mut not = previous.clone();
    not.params = serde_json::to_value(merged).ok()?;
    Some(not)
}

/// Apply the leading run of document notifications, stopping at the first non-document
/// message (which stays at the front of `inbox`). Consecutive `didChange` events on the same
/// URI are coalesced into one handler call.
fn apply_leading_document_notifications(engine: &mut LspEngine, inbox: &mut VecDeque<Message>) {
    loop {
        let Some(Message::Notification(not)) = inbox.front() else {
            return;
        };
        if !is_document_notification(&not.method) {
            return;
        }
        let Some(Message::Notification(mut not)) = inbox.pop_front() else {
            return;
        };
        if not.method == "textDocument/didChange" {
            while let Some(Message::Notification(next)) = inbox.front() {
                if next.method != "textDocument/didChange" {
                    break;
                }
                let Some(merged) = merge_did_change_pair(&not, next) else {
                    break;
                };
                not = merged;
                inbox.pop_front();
            }
        }
        dispatch_notification(engine, not);
    }
}

fn handle_message(
    connection: &Connection,
    engine: &mut LspEngine,
    msg: Message,
    shutdown_received: &mut bool,
    cancellations: &CancellationRegistry,
) -> Result<LoopFlow> {
    match msg {
        Message::Request(req) => {
            let resp = if *shutdown_received || req.method == "shutdown" {
                if req.method == "shutdown" && !*shutdown_received {
                    *shutdown_received = true;
                    Response::new_ok(req.id, serde_json::Value::Null)
                } else {
                    Response::new_err(
                        req.id,
                        ErrorCode::InvalidRequest as i32,
                        "server is shutting down".to_string(),
                    )
                }
            } else {
                dispatch_request_with_cancel(engine, req, cancellations)
            };
            connection.sender.send(Message::Response(resp))?;
            Ok(LoopFlow::Continue)
        }
        Message::Notification(not) => {
            if not.method == "exit" {
                if *shutdown_received {
                    return Ok(LoopFlow::Exit);
                }
                // LSP 3.17 requires exit code 1 for `exit` without a preceding
                // `shutdown` request (#370).
                anyhow::bail!("received `exit` without a preceding `shutdown` request");
            }
            // Notifications (including client responses sent as notifications) are
            // ignored after shutdown.
            if !*shutdown_received {
                dispatch_notification(engine, not);
            }
            Ok(LoopFlow::Continue)
        }
        Message::Response(_) => Ok(LoopFlow::Continue),
    }
}

/// Ask the client to create a work-done progress token and report `Begin` for startup
/// indexing. Returns the token when the client advertised `window.workDoneProgress`.
fn begin_startup_progress(
    connection: &Connection,
    client_caps: &ClientCapabilities,
) -> Result<Option<ProgressToken>> {
    let supported = client_caps
        .window
        .as_ref()
        .and_then(|w| w.work_done_progress)
        == Some(true);
    if !supported {
        return Ok(None);
    }
    let token = ProgressToken::String("knav/startup-indexing".to_string());
    connection.sender.send(Message::Request(Request::new(
        RequestId::from("knav/startup-indexing".to_string()),
        "window/workDoneProgress/create".to_string(),
        WorkDoneProgressCreateParams { token: token.clone() },
    )))?;
    let begin = ProgressParams {
        token: token.clone(),
        value: ProgressParamsValue::WorkDone(WorkDoneProgress::Begin(WorkDoneProgressBegin {
            title: "Indexing workspace".to_string(),
            cancellable: Some(false),
            message: None,
            percentage: None,
        })),
    };
    connection.sender.send(Message::Notification(Notification::new(
        "$/progress".to_string(),
        begin,
    )))?;
    Ok(Some(token))
}

fn end_startup_progress(connection: &Connection, token: Option<ProgressToken>) -> Result<()> {
    let Some(token) = token else {
        return Ok(());
    };
    let end = ProgressParams {
        token,
        value: ProgressParamsValue::WorkDone(WorkDoneProgress::End(WorkDoneProgressEnd {
            message: None,
        })),
    };
    connection.sender.send(Message::Notification(Notification::new(
        "$/progress".to_string(),
        end,
    )))?;
    Ok(())
}


fn dispatch_notification(engine: &mut LspEngine, not: Notification) {
    match not.method.as_str() {
        "textDocument/didOpen" => {
            if let Ok(p) = serde_json::from_value(not.params) {
                engine.handle_did_open(p);
            }
        }
        "textDocument/didChange" => {
            if let Ok(p) = serde_json::from_value(not.params) {
                engine.handle_did_change(p);
            }
        }
        "textDocument/didSave" => {
            if let Ok(p) = serde_json::from_value(not.params) {
                engine.handle_did_save(p);
            }
        }
        "textDocument/didClose" => {
            if let Ok(p) = serde_json::from_value(not.params) {
                engine.handle_did_close(p);
            }
        }
        "workspace/didChangeWatchedFiles" => {
            if let Ok(p) = serde_json::from_value(not.params) {
                engine.handle_watched_files(p);
            }
        }
        "workspace/didChangeWorkspaceFolders" => {
            if let Ok(p) = serde_json::from_value(not.params) {
                engine.handle_did_change_workspace_folders(p);
            }
        }
        _ => {}
    }
}

/// Dispatch an LSP request while always preserving `req.id` on JSON parse errors
/// and returning standard JSON-RPC `MethodNotFound` (-32601) for unsupported methods.
pub fn dispatch_request(engine: &mut LspEngine, req: Request) -> Response {
    let registry = CancellationRegistry::default();
    dispatch_request_with_cancel(engine, req, &registry)
}

fn dispatch_request_with_cancel(
    engine: &mut LspEngine,
    req: Request,
    registry: &CancellationRegistry,
) -> Response {
    let id = req.id.clone();
    let token = registry.token(id.clone());
    let resp = dispatch_request_inner(engine, req, &token);
    if token.is_cancelled() {
        // The handler aborted at a loop boundary (or finished just as the cancel was
        // observed); the response was not sent yet, so it is safe to replace it.
        return cancelled_response(id, &token);
    }
    resp
}

fn dispatch_request_inner(engine: &mut LspEngine, req: Request, token: &CancelToken) -> Response {
    let id = req.id;
    let params = req.params;

    macro_rules! parse_or_err {
        ($ty:ty) => {
            match serde_json::from_value::<$ty>(params) {
                Ok(p) => p,
                Err(e) => {
                    // A cancelled request must answer -32800 even when its params are
                    // malformed (the handler never gets to run).
                    if token.is_cancelled() {
                        return cancelled_response(id, token);
                    }
                    return Response::new_err(
                        id,
                        ErrorCode::InvalidParams as i32,
                        format!("invalid params: {e}"),
                    );
                }
            }
        };
    }

    match req.method.as_str() {
        // `initialize` is a known method, so a second one is out-of-order
        // (`InvalidRequest`), never an unknown method (#466).
        "initialize" => Response::new_err(
            id,
            ErrorCode::InvalidRequest as i32,
            "initialize may only be sent once".to_string(),
        ),
        "textDocument/definition" => {
            let p = parse_or_err!(GotoDefinitionParams);
            ok_resp(id, engine.handle_definition(p))
        }
        "textDocument/typeDefinition" => {
            let p = parse_or_err!(GotoDefinitionParams);
            ok_resp(id, engine.handle_type_definition(p))
        }
        "textDocument/implementation" => {
            let p = parse_or_err!(GotoDefinitionParams);
            ok_resp(id, engine.handle_implementation(p))
        }
        "textDocument/references" => {
            let p = parse_or_err!(ReferenceParams);
            ok_resp(id, engine.handle_references_with_cancel(p, Some(token)))
        }
        "textDocument/hover" => {
            let p = parse_or_err!(HoverParams);
            ok_resp(id, engine.handle_hover(p))
        }
        "textDocument/documentSymbol" => {
            let p = parse_or_err!(DocumentSymbolParams);
            ok_resp(id, engine.handle_document_symbol_with_cancel(p, Some(token)))
        }
        "textDocument/documentHighlight" => {
            let p = parse_or_err!(DocumentHighlightParams);
            ok_resp(id, engine.handle_document_highlight(p))
        }
        "workspace/symbol" => {
            let p = parse_or_err!(WorkspaceSymbolParams);
            ok_resp(id, engine.handle_workspace_symbol_with_cancel(p, Some(token)))
        }
        "textDocument/prepareRename" => {
            let p = parse_or_err!(TextDocumentPositionParams);
            ok_resp(id, engine.handle_prepare_rename(p))
        }
        "textDocument/rename" => {
            let p = parse_or_err!(RenameParams);
            match engine.handle_rename_with_cancel(p, Some(token)) {
                Ok(edit) => ok_resp(id, Some(edit)),
                Err(msg) => err_resp(id, msg),
            }
        }
        "textDocument/prepareCallHierarchy" => {
            let p = parse_or_err!(CallHierarchyPrepareParams);
            ok_resp(id, engine.handle_prepare_call_hierarchy(p))
        }
        "callHierarchy/incomingCalls" => {
            let p = parse_or_err!(CallHierarchyIncomingCallsParams);
            ok_resp(id, engine.handle_incoming_calls_with_cancel(p, Some(token)))
        }
        "callHierarchy/outgoingCalls" => {
            let p = parse_or_err!(CallHierarchyOutgoingCallsParams);
            ok_resp(id, engine.handle_outgoing_calls_with_cancel(p, Some(token)))
        }
        "textDocument/prepareTypeHierarchy" => {
            let p = parse_or_err!(TypeHierarchyPrepareParams);
            ok_resp(id, engine.handle_prepare_type_hierarchy(p))
        }
        "typeHierarchy/supertypes" => {
            let p = parse_or_err!(TypeHierarchySupertypesParams);
            ok_resp(id, engine.handle_supertypes_with_cancel(p, Some(token)))
        }
        "typeHierarchy/subtypes" => {
            let p = parse_or_err!(TypeHierarchySubtypesParams);
            ok_resp(id, engine.handle_subtypes_with_cancel(p, Some(token)))
        }
        "textDocument/inlayHint" => {
            let p = parse_or_err!(InlayHintParams);
            ok_resp(id, engine.handle_inlay_hints_with_cancel(p, Some(token)))
        }
        "textDocument/completion" => {
            let p = parse_or_err!(CompletionParams);
            ok_resp(id, engine.handle_completion_with_cancel(p, Some(token)))
        }
        "textDocument/signatureHelp" => {
            let p = parse_or_err!(SignatureHelpParams);
            ok_resp(id, engine.handle_signature_help(p))
        }
        "textDocument/codeAction" => {
            let p = parse_or_err!(CodeActionParams);
            ok_resp(id, engine.handle_code_action_with_cancel(p, Some(token)))
        }
        "codeAction/resolve" => {
            let p = parse_or_err!(CodeAction);
            ok_resp(id, engine.handle_code_action_resolve_with_cancel(p, Some(token)))
        }
        "textDocument/semanticTokens/full" => {
            let p = parse_or_err!(SemanticTokensParams);
            ok_resp(id, engine.handle_semantic_tokens_full_with_cancel(p, Some(token)))
        }
        "textDocument/semanticTokens/range" => {
            let p = parse_or_err!(SemanticTokensRangeParams);
            ok_resp(id, engine.handle_semantic_tokens_range_with_cancel(p, Some(token)))
        }
        "textDocument/foldingRange" => {
            let p = parse_or_err!(FoldingRangeParams);
            ok_resp(id, engine.handle_folding_range(p))
        }
        other => Response::new_err(
            id,
            ErrorCode::MethodNotFound as i32,
            format!("method not supported: {other}"),
        ),
    }
}

fn ok_resp<T: Serialize>(id: RequestId, val: T) -> Response {
    match serde_json::to_value(val) {
        Ok(v) => Response::new_ok(id, v),
        Err(e) => Response::new_err(id, ErrorCode::InvalidRequest as i32, e.to_string()),
    }
}

/// A well-formed request that could not be completed (e.g. an unsafe rename) is a
/// `RequestFailed` (-32803), not an `InvalidRequest` (-32600) (#391).
fn err_resp(id: RequestId, msg: String) -> Response {
    Response::new_err(id, ErrorCode::RequestFailed as i32, msg)
}

/// Same symbol identity for document highlights: prefer the existing `TargetIdentity`,
/// but keep `LocalVar` bound to its binding index and `NamedParam` bound to its parameter
/// (`identity()` deliberately returns `None` for named params).
fn same_highlight_target(a: &ResolvedTarget, b: &ResolvedTarget) -> bool {
    match (a, b) {
        (
            ResolvedTarget::LocalVar {
                file: af,
                binding_idx: ab,
                ..
            },
            ResolvedTarget::LocalVar {
                file: bf,
                binding_idx: bb,
                ..
            },
        ) => af == bf && ab == bb,
        (
            ResolvedTarget::NamedParam {
                decl: ad,
                param_name: an,
                ..
            },
            ResolvedTarget::NamedParam {
                decl: bd,
                param_name: bn,
                ..
            },
        ) => ad == bd && an == bn,
        // A parameter declaration resolves as `LocalVar` while a named argument at a call
        // site resolves as `NamedParam`; both carry the same declaration span, so unify them.
        _ => match (param_decl_span(a), param_decl_span(b)) {
            (Some(a), Some(b)) if a == b => true,
            _ => match (a.identity(), b.identity()) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            },
        },
    }
}

/// Declaration span of a parameter-like target (`LocalVar` declarations and `NamedParam`).
fn param_decl_span(target: &ResolvedTarget) -> Option<(FileId, TextSpan)> {
    match target {
        ResolvedTarget::LocalVar { file, span, .. } => Some((*file, *span)),
        ResolvedTarget::NamedParam { decl, span, .. } => Some((decl.file, *span)),
        _ => None,
    }
}

/// True when `occ` is the LHS of a plain/compound assignment or an increment/decrement.
/// Mirrors the write classification used by reference search, kept local to the LSP layer.
fn occurrence_is_write(text: &str, occ: &IdentOccurrence) -> bool {
    if !matches!(
        occ.kind,
        OccKind::MemberAccess | OccKind::SimpleRef | OccKind::Call | OccKind::MemberCall
    ) {
        return false;
    }
    let start = occ.span.start_byte as usize;
    let end = occ.span.end_byte as usize;
    if start > end || end > text.len() || !text.is_char_boundary(start) || !text.is_char_boundary(end)
    {
        return false;
    }
    if start >= 2
        && text.is_char_boundary(start - 2)
        && matches!(&text[start - 2..start], "++" | "--")
    {
        return true;
    }
    let rest = text[end..].trim_start();
    if rest.starts_with("==") || rest.starts_with("=>") {
        return false;
    }
    if rest.starts_with('=') {
        return true;
    }
    const COMPOUND: [&str; 9] = ["+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "++"];
    COMPOUND.iter().any(|op| rest.starts_with(op)) || rest.starts_with("--")
}

/// Convert UTF-8 `knav` code-action edits into one LSP `WorkspaceEdit` for `uri`.
fn code_action_workspace_edit(
    uri: &Uri,
    edits: Vec<CodeActionEdit>,
    line_idx: Option<&utf16::LineIndex>,
) -> WorkspaceEdit {
    let edits: Vec<TextEdit> = edits
        .into_iter()
        .map(|e| {
            let (sc, ec) = match line_idx {
                Some(li) => (
                    li.utf8_to_utf16(e.start_line, e.start_col),
                    li.utf8_to_utf16(e.end_line, e.end_col),
                ),
                None => (e.start_col, e.end_col),
            };
            TextEdit {
                range: Range::new(Position::new(e.start_line, sc), Position::new(e.end_line, ec)),
                new_text: e.new_text,
            }
        })
        .collect();
    let mut changes = HashMap::new();
    changes.insert(uri.clone(), edits);
    WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    }
}

/// The client can lazily resolve `CodeAction.edit` through `codeAction/resolve`.
fn client_supports_code_action_resolve(caps: &ClientCapabilities) -> bool {
    caps.text_document
        .as_ref()
        .and_then(|t| t.code_action.as_ref())
        .and_then(|c| c.resolve_support.as_ref())
        .map_or(false, |r| r.properties.iter().any(|p| p == "edit"))
}

/// First advertised markup format: the LSP format list is the client's preference
/// order. LSP clients that advertise nothing get plain text (#391, #481).
fn preferred_markup_kind(formats: Option<&Vec<MarkupKind>>) -> MarkupKind {
    formats
        .and_then(|formats| formats.first().cloned())
        .unwrap_or(MarkupKind::PlainText)
}

/// Build markup content in the negotiated format. The engine always produces Markdown,
/// so a plaintext-only client gets the Markdown markers stripped instead of literal
/// `**`, backticks and fences (#467).
fn markup_content(kind: MarkupKind, markdown: String) -> MarkupContent {
    let value = if kind == MarkupKind::Markdown {
        markdown
    } else {
        markdown_to_plain_text(&markdown)
    };
    MarkupContent { kind, value }
}

/// Best-effort Markdown -> plain text conversion for clients that only accept
/// `MarkupKind::PlainText`. Fenced code blocks keep their contents, inline code loses
/// only the backticks, and emphasis/link syntax is removed.
fn markdown_to_plain_text(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut in_fence = false;
    for line in markdown.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(b) => (b.strip_suffix('\r').unwrap_or(b), "\n"),
            None => (line, ""),
        };
        let trimmed = body.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            out.push_str(body);
            out.push_str(newline);
            continue;
        }
        if matches!(trimmed, "---" | "***" | "___") {
            continue;
        }
        let mut content = body.trim_end().to_string();
        let lead = content.trim_start();
        let heading = lead.chars().take_while(|c| *c == '#').count();
        if heading > 0 {
            content = lead[heading..].trim_start().to_string();
        } else if let Some(quote) = lead.strip_prefix("> ") {
            content = quote.to_string();
        }
        out.push_str(&strip_inline_markdown(&content));
        out.push_str(newline);
    }
    out.trim_end().to_string()
}

fn strip_inline_markdown(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut in_code = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '`' {
            in_code = !in_code;
            i += 1;
            continue;
        }
        if in_code {
            out.push(c);
            i += 1;
            continue;
        }
        if c == '\\' && i + 1 < chars.len() {
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == '*' {
            while i < chars.len() && chars[i] == '*' {
                i += 1;
            }
            continue;
        }
        if c == '_' {
            // Keep underscores inside identifiers (`snake_case`), drop emphasis markers.
            let prev_word = out.chars().last().is_some_and(|p| p.is_alphanumeric());
            let next_word = chars.get(i + 1).is_some_and(|n| n.is_alphanumeric());
            if prev_word && next_word {
                out.push(c);
                i += 1;
                continue;
            }
            while i < chars.len() && chars[i] == '_' {
                i += 1;
            }
            continue;
        }
        if c == '[' {
            // `[text](url)` -> `text`
            if let Some(close) = chars[i + 1..].iter().position(|&c| c == ']') {
                let text_end = i + 1 + close;
                if chars.get(text_end + 1) == Some(&'(') {
                    if let Some(paren) = chars[text_end + 2..].iter().position(|&c| c == ')') {
                        let text: String = chars[i + 1..text_end].iter().collect();
                        out.push_str(&strip_inline_markdown(&text));
                        i = text_end + 2 + paren + 1;
                        continue;
                    }
                }
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// All workspace roots advertised by the client, in order (#420). Never silently keeps
/// only the first folder.
#[allow(deprecated)]
fn extract_root_paths(params: &InitializeParams) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(ref folders) = params.workspace_folders {
        for folder in folders {
            if let Some(p) = uri_to_path(&folder.uri) {
                if !roots.contains(&p) {
                    roots.push(p);
                }
            }
        }
    }
    if roots.is_empty() {
        if let Some(ref uri) = params.root_uri {
            if let Some(p) = uri_to_path(uri) {
                roots.push(p);
            }
        }
    }
    if roots.is_empty() {
        if let Some(ref rp) = params.root_path {
            roots.push(PathBuf::from(rp));
        }
    }
    roots
}

/// Deepest directory containing every workspace root (#420).
fn common_ancestor(roots: &[PathBuf]) -> PathBuf {
    let mut acc = knav_index::canonicalize_best_effort(&roots[0]);
    for root in &roots[1..] {
        let root = knav_index::canonicalize_best_effort(root);
        while !root.starts_with(&acc) {
            if !acc.pop() {
                return PathBuf::from("/");
            }
        }
    }
    acc
}

/// Merge per-folder project models into one workspace model rooted at their common
/// ancestor. Module ids are renumbered so dependency edges from each folder stay intact.
fn merge_workspace_models(roots: &[PathBuf], mut models: Vec<WorkspaceModel>) -> WorkspaceModel {
    let mut merged = models.remove(0);
    merged.root = common_ancestor(roots);
    for (i, mut model) in models.into_iter().enumerate() {
        let offset = merged.modules.len() as u32;
        let prefix = format!(":ws{}", i + 2);
        for mut module in model.modules.drain(..) {
            module.id = ModuleId(module.id.0 + offset);
            for dep in &mut module.deps {
                dep.target = ModuleId(dep.target.0 + offset);
            }
            // Gradle paths are per-build; namespace them so two `:app` modules coexist.
            module.gradle_path = format!("{prefix}{}", module.gradle_path);
            module.accessor_key = format!("ws{}.{}", i + 2, module.accessor_key);
            merged.modules.push(module);
        }
        for mut script in model.build_scripts.drain(..) {
            script.module_id = ModuleId(script.module_id.0 + offset);
            merged.build_scripts.push(script);
        }
        merged.version_catalogs.append(&mut model.version_catalogs);
        for library in model.global_libraries.drain(..) {
            if !merged
                .global_libraries
                .iter()
                .any(|l| l.jar_path == library.jar_path)
            {
                merged.global_libraries.push(library);
            }
        }
        if merged.android_jar.is_none() {
            merged.android_jar = model.android_jar.take();
        }
        if merged.android_sources_dir.is_none() {
            merged.android_sources_dir = model.android_sources_dir.take();
        }
        if merged.jdk_home.is_none() {
            merged.jdk_home = model.jdk_home.take();
        }
    }
    merged.finalize_graphs();
    merged
}

fn build_multi_root_index(roots: &[PathBuf], opts: BuildOptions) -> Result<WorkspaceIndex> {
    if roots.len() <= 1 {
        let root = roots.first().cloned().unwrap_or_else(|| PathBuf::from("."));
        return WorkspaceIndex::build(&root, opts);
    }
    let mut models = Vec::with_capacity(roots.len());
    for root in roots {
        let model = if opts.static_project_only {
            WorkspaceModel::discover_static_only(root)?
        } else {
            WorkspaceModel::discover(root)?
        };
        models.push(model);
    }
    WorkspaceIndex::build_from_model(merge_workspace_models(roots, models), opts)
}

/// Apply one LSP content change to `text`. Range positions are UTF-16 code units; a change
/// without a range replaces the whole document. Invalid (reversed/out-of-bounds) ranges are
/// clamped by `position_to_byte_offset`, which always returns char boundaries.
fn apply_content_change(text: &mut String, change: &TextDocumentContentChangeEvent) {
    let Some(range) = change.range else {
        text.clear();
        text.push_str(&change.text);
        return;
    };
    let start = utf16::position_to_byte_offset(text, range.start.line, range.start.character);
    let end = utf16::position_to_byte_offset(text, range.end.line, range.end.character);
    // LSP ranges are ordered, but a client can send an inverted one (and positions from an
    // older, longer version clamp to EOF). Swapping the endpoints keeps the edit inside the
    // intended region instead of silently dropping it (#424).
    let (start, end) = if start <= end { (start, end) } else { (end, start) };
    text.replace_range(start..end, &change.text);
}

/// Delta-encode sorted, non-overlapping semantic token spans (LSP 3.17 §semanticTokens).
/// `delta_line`/`delta_start` are relative to `(0, 0)` for the first token, so range
/// responses stay document-relative exactly like full-document responses.
fn encode_semantic_tokens(
    spans: Vec<SemanticTokenSpan>,
    line_idx: Option<&utf16::LineIndex>,
    token: Option<&CancelToken>,
) -> Option<Vec<SemanticToken>> {
    let mut data: Vec<SemanticToken> = Vec::with_capacity(spans.len());
    let mut prev_line = 0u32;
    let mut prev_start = 0u32;

    for tok in spans {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let line = tok.span.start_line;
        let (start_col, end_col) = match line_idx {
            Some(li) => (
                li.utf8_to_utf16(line, tok.span.start_col),
                li.utf8_to_utf16(line, tok.span.end_col),
            ),
            None => (tok.span.start_col, tok.span.end_col),
        };
        let length = end_col.saturating_sub(start_col);
        if length == 0 {
            continue;
        }
        let delta_line = line.saturating_sub(prev_line);
        let delta_start = if delta_line == 0 {
            start_col.saturating_sub(prev_start)
        } else {
            start_col
        };
        data.push(SemanticToken {
            delta_line,
            delta_start,
            length,
            token_type: tok.token_type,
            token_modifiers_bitset: tok.modifiers,
        });
        prev_line = line;
        prev_start = start_col;
    }
    Some(data)
}

/// Convert an LSP UTF-16 position to the UTF-8 `(line, byte column)` used by `TextSpan`.
fn range_pos_to_utf8(line_idx: Option<&utf16::LineIndex>, pos: Position) -> (u32, u32) {
    match line_idx.and_then(|li| li.line(pos.line)) {
        Some(line) => (pos.line, utf16::utf16_to_utf8_col(line, pos.character)),
        None => (pos.line, pos.character),
    }
}

fn span_to_raw_range(span: TextSpan) -> Range {
    Range::new(
        Position::new(span.start_line, span.start_col),
        Position::new(span.end_line, span.end_col),
    )
}

/// Map engine completion candidates to LSP items. Shared by Kotlin/Java sources and
/// Android XML so both surfaces emit identical kind/sort/documentation fields.
fn completion_items(
    result: knav_resolve::CompletionResult,
    doc_kind: MarkupKind,
    snippet_support: bool,
    token: Option<&CancelToken>,
) -> Option<Vec<CompletionItem>> {
    let mut out = Vec::with_capacity(result.items.len());
    for c in result.items {
        if token.map_or(false, |t| t.check()) {
            return None;
        }
        let kind = match c.kind {
                CompletionKind::Class => CompletionItemKind::CLASS,
                CompletionKind::Interface => CompletionItemKind::INTERFACE,
                CompletionKind::Enum => CompletionItemKind::ENUM,
                CompletionKind::EnumMember => CompletionItemKind::ENUM_MEMBER,
                CompletionKind::Function => CompletionItemKind::FUNCTION,
                CompletionKind::Method => CompletionItemKind::METHOD,
                CompletionKind::Property => CompletionItemKind::PROPERTY,
                CompletionKind::Field => CompletionItemKind::FIELD,
                CompletionKind::Variable => CompletionItemKind::VARIABLE,
                CompletionKind::Parameter => CompletionItemKind::PROPERTY,
                CompletionKind::Module => CompletionItemKind::MODULE,
                CompletionKind::Keyword => CompletionItemKind::KEYWORD,
                CompletionKind::Constant => CompletionItemKind::CONSTANT,
                CompletionKind::TypeParameter => CompletionItemKind::TYPE_PARAMETER,
            };
            let sort_text = Some(c.sort_key());
            let filter_text = Some(c.label.clone());
            let (insert_text, insert_text_format) = if c.is_snippet && snippet_support {
                (c.insert_text, Some(InsertTextFormat::SNIPPET))
            } else if c.is_snippet {
                (
                    c.insert_text.as_deref().map(strip_snippet_placeholders),
                    Some(InsertTextFormat::PLAIN_TEXT),
                )
            } else {
                (c.insert_text, Some(InsertTextFormat::PLAIN_TEXT))
            };
            let documentation = c
                .documentation
                .map(|doc| Documentation::MarkupContent(markup_content(doc_kind.clone(), doc)));
            let tags = if c.is_deprecated {
                Some(vec![CompletionItemTag::DEPRECATED])
            } else {
                None
            };
            let additional_text_edits = c.auto_import.map(|ai| {
                vec![TextEdit {
                    range: Range::new(
                        Position::new(ai.insert_line, 0),
                        Position::new(ai.insert_line, 0),
                    ),
                    new_text: ai.insert_text,
                }]
            });
        out.push(CompletionItem {
            label: c.label,
            kind: Some(kind),
            detail: c.detail,
            documentation,
            tags,
            sort_text,
            filter_text,
            insert_text,
            insert_text_format,
            additional_text_edits,
            ..Default::default()
        });
    }
    Some(out)
}

/// UTF-16 LSP position -> UTF-8 byte offset in `text` (Android XML rename entry point).
fn byte_offset_for_position(text: &str, pos: Position) -> Option<usize> {
    let mut offset = 0usize;
    for (i, line) in text.split('\n').enumerate() {
        if i as u32 == pos.line {
            let line = line.trim_end_matches('\r');
            return Some(offset + utf16::utf16_to_utf8_col(line, pos.character) as usize);
        }
        offset += line.len() + 1;
    }
    None
}

fn span_to_range_with_text(text: &str, span: TextSpan) -> Range {
    let start_col = utf16::nth_line(text, span.start_line)
        .map(|l| utf16::utf8_to_utf16_col(l, span.start_col))
        .unwrap_or(span.start_col);
    let end_col = utf16::nth_line(text, span.end_line)
        .map(|l| utf16::utf8_to_utf16_col(l, span.end_col))
        .unwrap_or(span.end_col);
    Range::new(
        Position::new(span.start_line, start_col),
        Position::new(span.end_line, end_col),
    )
}

/// LSP `SymbolTag::DEPRECATED` list for a deprecated declaration (#419).
fn deprecated_tags(is_deprecated: bool) -> Option<Vec<SymbolTag>> {
    is_deprecated.then(|| vec![SymbolTag::DEPRECATED])
}

/// Legacy (pre-3.16) `deprecated` flag emitted alongside `tags` for older clients (#419).
fn deprecated_flag(is_deprecated: bool) -> Option<bool> {
    is_deprecated.then_some(true)
}

/// Strip VS Code-style snippet placeholders (`$0`, `$1`, `${1:name}`) so a client without
/// `snippetSupport` receives plain text instead of literal `${...}` markers (#419).
fn strip_snippet_placeholders(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.peek() {
                Some('$' | '}' | '\\') => out.push(chars.next().unwrap()),
                _ => out.push('\\'),
            },
            '$' => match chars.peek() {
                Some('$') => {
                    chars.next();
                    out.push('$');
                }
                Some('{') => {
                    chars.next();
                    let mut depth = 1usize;
                    let mut in_default = false;
                    let mut default = String::new();
                    for ch in chars.by_ref() {
                        match ch {
                            '{' => {
                                depth += 1;
                                if in_default {
                                    default.push(ch);
                                }
                            }
                            '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    break;
                                }
                                if in_default {
                                    default.push(ch);
                                }
                            }
                            ':' if depth == 1 && !in_default => in_default = true,
                            _ if in_default => default.push(ch),
                            _ => {}
                        }
                    }
                    out.push_str(&default);
                }
                Some(d) if d.is_ascii_digit() => {
                    while matches!(chars.peek(), Some(d) if d.is_ascii_digit()) {
                        chars.next();
                    }
                }
                _ => out.push('$'),
            },
            _ => out.push(c),
        }
    }
    out
}

/// O(D) DocumentSymbol builder using pre-grouped children by parent_idx and cached LineIndex.
#[allow(deprecated)]
fn build_doc_symbols_linear(
    engine: &LspEngine,
    file_id: FileId,
    decls: &[knav_syntax::DeclSummary],
    token: Option<&CancelToken>,
) -> Option<Vec<DocumentSymbol>> {
    let mut children_map: FxHashMap<Option<u32>, Vec<u32>> = FxHashMap::default();
    for (idx, d) in decls.iter().enumerate() {
        children_map
            .entry(d.parent_idx)
            .or_default()
            .push(idx as u32);
    }
    let mut line_cache = SpanRangeCache::default();
    let lang = engine.index.file(file_id).summary.language;

    fn build_node(
        engine: &LspEngine,
        file_id: FileId,
        lang: SourceLanguage,
        decls: &[knav_syntax::DeclSummary],
        children_map: &FxHashMap<Option<u32>, Vec<u32>>,
        line_cache: &mut SpanRangeCache,
        parent: Option<u32>,
        token: Option<&CancelToken>,
    ) -> Option<Vec<DocumentSymbol>> {
        let Some(indices) = children_map.get(&parent) else {
            return Some(Vec::new());
        };
        let mut out = Vec::with_capacity(indices.len());
        for &idx in indices {
            if token.map_or(false, |t| t.check()) {
                return None;
            }
            let d = &decls[idx as usize];
            let children = build_node(
                engine,
                file_id,
                lang,
                decls,
                children_map,
                line_cache,
                Some(idx),
                token,
            )?;
            let full = engine.span_to_lsp_range_cached(file_id, d.full_span, line_cache);
            let sel = engine.span_to_lsp_range_cached(file_id, d.name_span, line_cache);
            let range = if sel.start < full.start || sel.end > full.end {
                sel
            } else {
                full
            };
            out.push(DocumentSymbol {
                name: d.name.clone(),
                detail: Some(format_decl_signature_for_lang(d, lang)),
                kind: decl_kind_to_lsp(d.kind),
                tags: deprecated_tags(d.modifiers.is_deprecated),
                deprecated: deprecated_flag(d.modifiers.is_deprecated),
                range,
                selection_range: sel,
                children: if children.is_empty() {
                    None
                } else {
                    Some(children)
                },
            });
        }
        Some(out)
    }

    build_node(
        engine,
        file_id,
        lang,
        decls,
        &children_map,
        &mut line_cache,
        None,
        token,
    )
}

/// Flatten the nested `DocumentSymbol` tree into LSP 3.17 `SymbolInformation[]` for clients
/// that do not advertise hierarchical document symbol support (#321).
#[allow(deprecated)]
fn flatten_document_symbols(
    syms: Vec<DocumentSymbol>,
    uri: &Uri,
    container: Option<&str>,
    out: &mut Vec<SymbolInformation>,
) {
    for sym in syms {
        let name = sym.name;
        out.push(SymbolInformation {
            name: name.clone(),
            kind: sym.kind,
            tags: sym.tags,
            deprecated: sym.deprecated,
            location: Location {
                uri: uri.clone(),
                range: sym.range,
            },
            container_name: container.map(str::to_string),
        });
        if let Some(children) = sym.children {
            flatten_document_symbols(children, uri, Some(&name), out);
        }
    }
}

fn decl_kind_to_lsp(kind: DeclKind) -> SymbolKind {
    match kind {
        DeclKind::Class => SymbolKind::CLASS,
        DeclKind::Interface => SymbolKind::INTERFACE,
        DeclKind::Object | DeclKind::CompanionObject => SymbolKind::OBJECT,
        DeclKind::EnumClass => SymbolKind::ENUM,
        DeclKind::EnumEntry => SymbolKind::ENUM_MEMBER,
        DeclKind::AnnotationClass => SymbolKind::INTERFACE,
        DeclKind::TypeAlias => SymbolKind::CLASS,
        DeclKind::Function => SymbolKind::FUNCTION,
        DeclKind::Property => SymbolKind::PROPERTY,
        DeclKind::Field => SymbolKind::FIELD,
        DeclKind::Constructor => SymbolKind::CONSTRUCTOR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_opts() -> BuildOptions {
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        }
    }

    fn test_workspace() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let kt = root.join("app/src/main/kotlin/com/ex");
        std::fs::create_dir_all(&kt).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")").unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            "android { namespace = \"com.ex\" }",
        )
        .unwrap();
        std::fs::write(
            kt.join("Repo.kt"),
            "package com.ex\nclass Repo {\n    fun fetch() {}\n}\n",
        )
        .unwrap();
        tmp
    }

    /// #366: the engine that serves the session must carry the `initialize` capabilities
    /// (the stdio setup used to record them on a discarded engine).
    #[test]
    fn open_engine_keeps_initialize_capabilities_for_document_symbol() {
        let tmp = test_workspace();
        let capabilities = ClientCapabilities {
            text_document: Some(TextDocumentClientCapabilities {
                document_symbol: Some(DocumentSymbolClientCapabilities {
                    hierarchical_document_symbol_support: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut engine = open_engine(&[tmp.path().to_path_buf()], test_opts(), capabilities).unwrap();
        let path = std::fs::canonicalize(
            tmp.path().join("app/src/main/kotlin/com/ex/Repo.kt"),
        )
        .unwrap();
        let response = engine
            .handle_document_symbol(DocumentSymbolParams {
                text_document: TextDocumentIdentifier {
                    uri: path_to_uri(&path).unwrap(),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .unwrap();
        assert!(
            matches!(response, DocumentSymbolResponse::Nested(_)),
            "hierarchical capability must survive engine construction: {response:?}"
        );
    }

    /// #368: LSP has no dedicated type-alias kind; a typealias is a type, not a `<T>`
    /// type parameter.
    #[test]
    fn typealias_maps_to_a_type_symbol_kind() {
        assert_eq!(decl_kind_to_lsp(DeclKind::TypeAlias), SymbolKind::CLASS);
    }

    /// #379: resource directories hold non-XML files too (`drawable/*.png`, `raw/*.json`,
    /// `font/*.ttf`), and `try_sync_android_resource` indexes them, so the dynamic watcher
    /// registration must cover the resource roots rather than only `*.xml`.
    #[test]
    fn watched_files_registration_includes_non_xml_resource_files() {
        let caps = ClientCapabilities {
            workspace: Some(WorkspaceClientCapabilities {
                did_change_watched_files: Some(DidChangeWatchedFilesClientCapabilities {
                    dynamic_registration: Some(true),
                    relative_pattern_support: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let req = LspEngine::watched_files_registration_request(&caps)
            .expect("registration request");
        let params: RegistrationParams = serde_json::from_value(req.params).unwrap();
        let opts: DidChangeWatchedFilesRegistrationOptions = serde_json::from_value(
            params.registrations[0]
                .register_options
                .clone()
                .unwrap(),
        )
        .unwrap();
        let patterns: Vec<String> = opts
            .watchers
            .into_iter()
            .map(|w| match w.glob_pattern {
                GlobPattern::String(s) => s,
                GlobPattern::Relative(_) => panic!("expected a string glob pattern"),
            })
            .collect();
        assert!(
            patterns.iter().any(|p| p == "**/res/**"),
            "resource roots must be watched for non-XML resources: {patterns:?}"
        );
        for ext in ["kt", "kts", "java", "xml"] {
            assert!(
                patterns.iter().any(|p| p == &format!("**/*.{ext}")),
                "source watchers must stay registered: {patterns:?}"
            );
        }
    }

    /// #422: a watched-file DELETED event can name a directory. Every source file and
    /// Android resource below it must leave the index instead of staying resolvable until
    /// restart.
    #[test]
    fn deleted_directory_watched_event_removes_the_whole_subtree() {
        let tmp = test_workspace();
        let root = tmp.path();
        let values = root.join("app/src/main/res/values");
        std::fs::create_dir_all(&values).unwrap();
        std::fs::write(
            values.join("strings.xml"),
            "<resources><string name=\"hello\">Hi</string></resources>",
        )
        .unwrap();
        let mut engine =
            open_engine(&[root.to_path_buf()], test_opts(), ClientCapabilities::default()).unwrap();
        let kt = std::fs::canonicalize(root.join("app/src/main/kotlin/com/ex/Repo.kt")).unwrap();
        let res = std::fs::canonicalize(values.join("strings.xml")).unwrap();
        assert!(engine.index.file_id_for_path(&kt).is_some());
        assert!(engine
            .index
            .android_res
            .entries
            .iter()
            .any(|e| e.file == res && e.name == "hello"));

        let kt_dir = std::fs::canonicalize(root.join("app/src/main/kotlin/com/ex")).unwrap();
        let res_dir = std::fs::canonicalize(&values).unwrap();
        std::fs::remove_dir_all(&kt_dir).unwrap();
        std::fs::remove_dir_all(&res_dir).unwrap();
        engine.handle_watched_files(DidChangeWatchedFilesParams {
            changes: vec![
                FileEvent {
                    uri: path_to_uri(&kt_dir).unwrap(),
                    typ: FileChangeType::DELETED,
                },
                FileEvent {
                    uri: path_to_uri(&res_dir).unwrap(),
                    typ: FileChangeType::DELETED,
                },
            ],
        });

        assert_eq!(engine.index.file_id_for_path(&kt), None);
        assert!(!engine.index.android_res.entries.iter().any(|e| e.file == res));
    }

    /// #422: a watched-file CREATED event for a directory must pick up the files inside it.
    #[test]
    fn created_directory_watched_event_indexes_the_whole_subtree() {
        let tmp = test_workspace();
        let root = tmp.path();
        let mut engine =
            open_engine(&[root.to_path_buf()], test_opts(), ClientCapabilities::default()).unwrap();
        let new_dir = root.join("app/src/main/kotlin/com/ex/newpkg");
        std::fs::create_dir_all(new_dir.join("nested")).unwrap();
        let file = new_dir.join("nested/Created.kt");
        std::fs::write(&file, "package com.ex.newpkg\nclass Created\n").unwrap();
        let created = std::fs::canonicalize(&new_dir).unwrap();

        engine.handle_watched_files(DidChangeWatchedFilesParams {
            changes: vec![FileEvent {
                uri: path_to_uri(&created).unwrap(),
                typ: FileChangeType::CREATED,
            }],
        });

        let fid = engine
            .index
            .file_id_for_path(&std::fs::canonicalize(&file).unwrap())
            .expect("a recursively created file must be indexed");
        assert!(engine.index.name_to_decls.contains_key("Created"));
        assert!(!engine.index.text_overlays.contains_key(&fid));
    }

    /// #504: a watched-resource batch must coalesce Android synthesis (and therefore the
    /// binary-map rebuild) into ONE refresh for the whole batch, not one per event, while
    /// still applying every event.
    #[test]
    fn watched_resource_batch_refreshes_synthesis_once() {
        let tmp = test_workspace();
        let root = tmp.path();
        let values = root.join("app/src/main/res/values");
        std::fs::create_dir_all(&values).unwrap();
        let mut engine =
            open_engine(&[root.to_path_buf()], test_opts(), ClientCapabilities::default())
                .unwrap();

        let mut changes = Vec::new();
        for i in 0..20u32 {
            let file = values.join(format!("strings_{i}.xml"));
            std::fs::write(
                &file,
                format!("<resources><string name=\"k{i}\">v{i}</string></resources>"),
            )
            .unwrap();
            changes.push(FileEvent {
                uri: path_to_uri(&std::fs::canonicalize(&file).unwrap()).unwrap(),
                typ: FileChangeType::CHANGED,
            });
        }

        // Duplicate events are idempotent and must be coalesced too, without losing the
        // effect of any distinct event.
        let unique = changes.clone();
        changes.extend(unique);
        let batch_len = changes.len();

        reset_test_counters();
        let started = std::time::Instant::now();
        engine.handle_watched_files(DidChangeWatchedFilesParams { changes });
        let elapsed = started.elapsed();
        eprintln!(
            "#504 {batch_len}-event watched resource batch (20 unique): refreshes={} elapsed={elapsed:?}",
            android_synthesis_refreshes()
        );

        assert_eq!(
            android_synthesis_refreshes(),
            1,
            "one watched-file batch must refresh Android synthesis at most once"
        );
        assert_eq!(engine.index.android_res.entries.len(), 20, "every event applied once");
        for i in 0..20u32 {
            let name = format!("k{i}");
            assert!(
                engine.index.android_res.entries.iter().any(|e| e.name == name),
                "event for {name} was dropped"
            );
        }
    }

    /// #423: path-only references (Android XML) have no `FileId`, so the request-scoped
    /// span cache must be keyed by path; otherwise every span re-reads the file.
    #[test]
    fn path_only_span_conversion_reads_the_file_once_per_request() {
        let tmp = test_workspace();
        let root = tmp.path();
        let values = root.join("app/src/main/res/values");
        std::fs::create_dir_all(&values).unwrap();
        let xml = values.join("strings.xml");
        let prefix = "/* 日本語 */ ";
        std::fs::write(
            &xml,
            format!("{prefix}<string name=\"hello\">Hi</string>\n"),
        )
        .unwrap();
        let engine =
            open_engine(&[root.to_path_buf()], test_opts(), ClientCapabilities::default()).unwrap();
        let path = std::fs::canonicalize(&xml).unwrap();
        let start = prefix.len() as u32;
        let span = TextSpan {
            start_byte: start,
            end_byte: start + "<string".len() as u32,
            start_line: 0,
            start_col: start,
            end_line: 0,
            end_col: start + "<string".len() as u32,
        };
        let mut cache = SpanRangeCache::default();
        let first = engine.span_to_lsp_range_path_cached(&path, span, &mut cache);
        // Non-ASCII text before the span: the UTF-16 column differs from the UTF-8 byte column.
        assert_ne!(first.start.character, span.start_col);

        // If the path were not cached, the second conversion could not read the file and
        // would fall back to the raw (UTF-8) columns.
        std::fs::remove_file(&xml).unwrap();
        let second = engine.span_to_lsp_range_path_cached(&path, span, &mut cache);
        assert_eq!(
            first, second,
            "a path-only span must be materialized once per request"
        );
    }

    /// #423: nine handlers used to call `resolve_file_id` only, which returns None for
    /// `untitled:` URIs. Each must now materialize the transient document like the other
    /// text-only features do.
    #[test]
    fn text_only_handlers_serve_untitled_buffers() {
        let tmp = test_workspace();
        let mut engine =
            open_engine(&[tmp.path().to_path_buf()], test_opts(), ClientCapabilities::default())
                .unwrap();
        let text = [
            "package p",
            "class Box {",
            "    fun f(x: Int): Int = x",
            "    fun g() { f(1) }",
            "}",
        ]
        .join("\n");
        let pos_of = |line: &str, needle: &str| {
            let line_idx = text.lines().position(|l| l == line).unwrap() as u32;
            Position::new(line_idx, line.find(needle).unwrap() as u32)
        };
        let f_decl = pos_of("    fun f(x: Int): Int = x", "f");
        let f_call = pos_of("    fun g() { f(1) }", "f");
        let x_param = pos_of("    fun f(x: Int): Int = x", "x");
        let box_decl = pos_of("class Box {", "Box");

        let uri: Uri = "untitled:Untitled-423".parse().unwrap();
        engine.handle_did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "kotlin".to_string(),
                version: 1,
                text: text.to_string(),
            },
        });
        let tdpp = |pos: Position| TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: pos,
        };
        let transient = engine.transient_path(&uri, "kotlin").unwrap();
        // Each handler starts from a missing transient file: only reaching the
        // `sync_non_file_document` fallback can recreate it.
        macro_rules! assert_materializes {
            ($label:expr, $call:expr) => {{
                engine.index.remove_file(&transient);
                let _ = $call;
                assert!(
                    engine.index.file_id_for_path(&transient).is_some(),
                    "{} must materialize the untitled buffer",
                    $label
                );
            }};
        }

        assert_materializes!(
            "definition",
            engine.handle_definition(GotoDefinitionParams {
                text_document_position_params: tdpp(f_call),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
        );
        assert_materializes!(
            "typeDefinition",
            engine.handle_type_definition(GotoDefinitionParams {
                text_document_position_params: tdpp(x_param),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
        );
        assert_materializes!(
            "implementation",
            engine.handle_implementation(GotoDefinitionParams {
                text_document_position_params: tdpp(box_decl),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
        );
        assert_materializes!(
            "references",
            engine.handle_references(ReferenceParams {
                text_document_position: tdpp(f_decl),
                context: ReferenceContext {
                    include_declaration: true,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
        );
        assert_materializes!("prepareRename", engine.handle_prepare_rename(tdpp(f_decl)));
        assert_materializes!(
            "rename",
            engine.handle_rename(RenameParams {
                text_document_position: tdpp(f_decl),
                new_name: "renamed".to_string(),
                work_done_progress_params: Default::default(),
            })
        );
        assert_materializes!(
            "prepareCallHierarchy",
            engine.handle_prepare_call_hierarchy(CallHierarchyPrepareParams {
                text_document_position_params: tdpp(f_decl),
                work_done_progress_params: Default::default(),
            })
        );
        assert_materializes!(
            "prepareTypeHierarchy",
            engine.handle_prepare_type_hierarchy(TypeHierarchyPrepareParams {
                text_document_position_params: tdpp(box_decl),
                work_done_progress_params: Default::default(),
            })
        );
        assert_materializes!(
            "codeAction",
            engine.handle_code_action(CodeActionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range: Range::new(f_decl, f_decl),
                context: CodeActionContext {
                    diagnostics: Vec::new(),
                    only: None,
                    trigger_kind: None,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
        );
    }

    /// #424: didSave of an open non-source document must keep its overlay; only didClose
    /// makes disk authoritative again.
    #[test]
    fn did_save_keeps_an_open_non_source_overlay() {
        let tmp = test_workspace();
        let root = tmp.path();
        let json = root.join("app/src/main/kotlin/com/ex/data.json");
        std::fs::write(&json, "{\"a\":1}").unwrap();
        let mut engine =
            open_engine(&[root.to_path_buf()], test_opts(), ClientCapabilities::default()).unwrap();
        let path = std::fs::canonicalize(&json).unwrap();
        let uri = path_to_uri(&path).unwrap();
        engine.handle_did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "json".to_string(),
                version: 1,
                text: "{\"a\":2}".to_string(),
            },
        });
        assert_eq!(engine.index.path_text_overlay(&path), Some("{\"a\":2}"));

        engine.handle_did_save(DidSaveTextDocumentParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            text: None,
        });
        assert_eq!(
            engine.index.path_text_overlay(&path),
            Some("{\"a\":2}"),
            "an open document's overlay must survive didSave"
        );

        engine.handle_did_close(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier { uri },
        });
        assert!(engine.index.path_text_overlay(&path).is_none());
    }

    /// #424: stale didChange versions are dropped, and an inverted range is swapped instead
    /// of silently discarded.
    #[test]
    fn did_change_tracks_versions_and_swaps_inverted_ranges() {
        let tmp = test_workspace();
        let mut engine =
            open_engine(&[tmp.path().to_path_buf()], test_opts(), ClientCapabilities::default())
                .unwrap();
        let uri: Uri = "untitled:Untitled-424".parse().unwrap();
        engine.handle_did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "kotlin".to_string(),
                version: 5,
                text: "abcdef".to_string(),
            },
        });
        let current = |engine: &LspEngine| {
            engine
                .non_file_documents
                .get(&uri)
                .map(|d| d.text.clone())
                .unwrap()
        };
        let change = |range: Range, text: &str| DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: uri.clone(),
                version: 0,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: Some(range),
                range_length: None,
                text: text.to_string(),
            }],
        };

        // An older, longer version would replace 0..6 on the current buffer.
        let mut stale = change(Range::new(Position::new(0, 0), Position::new(0, 6)), "old");
        stale.text_document.version = 4;
        engine.handle_did_change(stale);
        assert_eq!(current(&engine), "abcdef", "a stale version must not be applied");

        let mut inverted = change(Range::new(Position::new(0, 4), Position::new(0, 2)), "X");
        inverted.text_document.version = 6;
        engine.handle_did_change(inverted);
        assert_eq!(current(&engine), "abXef", "an inverted range must be swapped");
    }

    /// #424: a range edit with no readable base text must be ignored (never applied to an
    /// invented empty buffer), and a leading full replacement must not fetch the base at all.
    #[test]
    fn did_change_never_invents_an_empty_base_and_skips_it_on_full_replacement() {
        let tmp = test_workspace();
        let root = tmp.path();
        let missing = root.join("app/src/main/kotlin/com/ex/Missing.kt");
        let uri = path_to_uri(&missing).unwrap();
        let mut engine =
            open_engine(&[root.to_path_buf()], test_opts(), ClientCapabilities::default()).unwrap();

        engine.handle_did_change(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri: uri.clone(),
                version: 1,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(0, 5), Position::new(0, 5))),
                range_length: None,
                text: "class Garbage".to_string(),
            }],
        });
        assert!(
            engine.index.file_id_for_path(&missing).is_none()
                && engine.index.path_text_overlay(&missing).is_none(),
            "a failed base read must not be treated as an empty buffer"
        );

        reset_test_counters();
        engine.handle_did_change(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri,
                version: 2,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "package com.ex\nclass Fresh\n".to_string(),
            }],
        });
        assert_eq!(
            did_change_base_fetches(),
            0,
            "a full replacement must not fetch or clone the base text"
        );
        assert!(engine.index.file_id_for_path(&missing).is_some());
    }

    /// #370: `exit` without a preceding `shutdown` must fail (the CLI then exits with code 1).
    #[test]
    fn exit_without_shutdown_is_an_error() {
        let tmp = test_workspace();
        let mut engine =
            open_engine(&[tmp.path().to_path_buf()], test_opts(), ClientCapabilities::default()).unwrap();
        let (server, client) = Connection::memory();
        let handle = std::thread::spawn(move || main_loop(&server, &mut engine));
        client
            .sender
            .send(Message::Notification(Notification::new(
                "exit".to_string(),
                (),
            )))
            .unwrap();
        drop(client);
        assert!(
            handle.join().unwrap().is_err(),
            "exit without shutdown must not report success"
        );
    }

    /// #466(1): messages between `shutdown` and `exit` must not kill the server. Requests
    /// are answered with `InvalidRequest`, notifications are ignored, and `exit` still ends
    /// the loop successfully.
    #[test]
    fn post_shutdown_messages_are_answered_or_ignored() {
        let tmp = test_workspace();
        let mut engine =
            open_engine(&[tmp.path().to_path_buf()], test_opts(), ClientCapabilities::default())
                .unwrap();
        let (server, client) = Connection::memory();
        let handle = std::thread::spawn(move || main_loop(&server, &mut engine));
        let recv_response = || match client.receiver.recv().unwrap() {
            Message::Response(resp) => resp,
            other => panic!("expected a response, got {other:?}"),
        };

        client
            .sender
            .send(Message::Request(Request::new(
                RequestId::from(1),
                "shutdown".to_string(),
                (),
            )))
            .unwrap();
        let shutdown = recv_response();
        assert_eq!(shutdown.id, RequestId::from(1));
        assert!(shutdown.response_result.unwrap().is_null());

        // A late notification (e.g. the client's response to registerCapability or a
        // cancelled request) must be swallowed, not turned into a ProtocolError.
        client
            .sender
            .send(Message::Notification(Notification::new(
                "$/cancelRequest".to_string(),
                (),
            )))
            .unwrap();
        // Requests after shutdown are invalid, but must still be answered.
        client
            .sender
            .send(Message::Request(Request::new(
                RequestId::from(2),
                "textDocument/definition".to_string(),
                serde_json::json!({}),
            )))
            .unwrap();
        let late = recv_response();
        assert_eq!(late.id, RequestId::from(2));
        assert_eq!(
            late.response_result.unwrap_err().code,
            ErrorCode::InvalidRequest as i32
        );

        client
            .sender
            .send(Message::Notification(Notification::new(
                "exit".to_string(),
                (),
            )))
            .unwrap();
        drop(client);
        assert!(
            handle.join().unwrap().is_ok(),
            "exit after shutdown must end the loop cleanly"
        );
    }

    /// #389: resource roots must be canonicalized once per project revision, not on every
    /// keystroke of an unrelated Kotlin file.
    #[test]
    fn resource_root_canonicalization_is_cached_across_document_events() {
        let tmp = test_workspace();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
        std::fs::write(
            root.join("app/src/main/res/values/strings.xml"),
            "<resources/>",
        )
        .unwrap();
        let mut engine = open_engine(&[root.to_path_buf()], test_opts(), ClientCapabilities::default()).unwrap();
        let path = std::fs::canonicalize(root.join("app/src/main/kotlin/com/ex/Repo.kt")).unwrap();
        let uri = path_to_uri(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        reset_test_counters();
        engine.handle_did_open(DidOpenTextDocumentParams {
            text_document: TextDocumentItem {
                uri: uri.clone(),
                language_id: "kotlin".to_string(),
                version: 1,
                text: text.clone(),
            },
        });
        let after_open = root_canonicalizations();
        assert!(
            after_open > 0,
            "the first document event must populate the resource-root cache"
        );
        engine.handle_did_change(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier { uri, version: 2 },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text,
            }],
        });
        assert_eq!(
            root_canonicalizations(),
            after_open,
            "a keystroke must reuse the cached canonical resource roots"
        );
    }

    fn utf16_col(text: &str, line: u32, byte_col: u32) -> u32 {
        let line_text = text.lines().nth(line as usize).unwrap();
        line_text[..byte_col as usize]
            .chars()
            .map(|c| c.len_utf16() as u32)
            .sum()
    }

    /// #389: hierarchy/implementation span conversion must use the request-scoped LineIndex
    /// cache so a file with several call sites is read once, and UTF-16 columns stay exact.
    #[test]
    fn non_ascii_hierarchy_spans_use_one_file_read_per_request() {
        let tmp = test_workspace();
        let root = tmp.path();
        let src = r#"package com.ex

interface Repo { fun fetch() }

/* 日本語 */ class Impl : Repo {
    override fun fetch() {}
}

fun target() {}

class Caller {
    fun run() {
        /* 日本語 */ target()
        /* 日本語 */ target()
        /* 日本語 */ target()
    }
}
"#;
        let path = root.join("app/src/main/kotlin/com/ex/Repo.kt");
        std::fs::write(&path, src).unwrap();
        let mut engine = open_engine(&[root.to_path_buf()], test_opts(), ClientCapabilities::default()).unwrap();
        let uri = path_to_uri(&std::fs::canonicalize(&path).unwrap()).unwrap();

        // Implementation: the `Impl` declaration sits after a non-ASCII comment.
        let (repo_line, repo_col) = {
            let line = src.lines().position(|l| l.contains("interface Repo")).unwrap() as u32;
            (line, src.lines().nth(line as usize).unwrap().find("Repo").unwrap() as u32)
        };
        reset_test_counters();
        let impls = engine
            .handle_implementation(GotoDefinitionParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(repo_line, repo_col),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .expect("Repo has an implementation");
        assert_eq!(span_file_reads(), 1, "one LineIndex for the whole request");
        let GotoDefinitionResponse::Array(locs) = impls else {
            panic!("expected implementation locations")
        };
        let impl_line = src.lines().position(|l| l.contains("class Impl")).unwrap() as u32;
        let impl_byte = src
            .lines()
            .nth(impl_line as usize)
            .unwrap()
            .find("Impl")
            .unwrap() as u32;
        assert_eq!(locs[0].range.start.line, impl_line);
        assert_eq!(
            locs[0].range.start.character,
            utf16_col(src, impl_line, impl_byte)
        );
        assert_ne!(
            locs[0].range.start.character, impl_byte,
            "the non-ASCII prefix must actually shift the UTF-16 column"
        );

        // Call hierarchy: three call sites on non-ASCII lines, one file read.
        let target_line = src.lines().position(|l| l.contains("fun target")).unwrap() as u32;
        let target_col = src
            .lines()
            .nth(target_line as usize)
            .unwrap()
            .find("target")
            .unwrap() as u32;
        let items = engine
            .handle_prepare_call_hierarchy(CallHierarchyPrepareParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(target_line, target_col),
                },
                work_done_progress_params: Default::default(),
            })
            .expect("target is a callable declaration");
        reset_test_counters();
        let incoming = engine
            .handle_incoming_calls(CallHierarchyIncomingCallsParams {
                item: items[0].clone(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .expect("target has callers");
        assert_eq!(span_file_reads(), 1, "all call sites share one LineIndex");
        let mut ranges: Vec<Range> = incoming
            .into_iter()
            .flat_map(|c| c.from_ranges)
            .collect();
        ranges.sort_by_key(|r| (r.start.line, r.start.character));
        assert_eq!(ranges.len(), 3, "three call sites: {ranges:?}");
        let expected_lines: Vec<u32> = src
            .lines()
            .enumerate()
            .filter(|(_, l)| l.contains("/* 日本語 */ target()"))
            .map(|(i, _)| i as u32)
            .collect();
        assert_eq!(expected_lines.len(), 3);
        for (range, line) in ranges.iter().zip(expected_lines) {
            let line_text = src.lines().nth(line as usize).unwrap();
            let byte = line_text.find("target").unwrap() as u32;
            assert_eq!(range.start.line, line);
            assert_eq!(range.start.character, utf16_col(src, line, byte));
            assert_ne!(range.start.character, byte);
        }
    }

    /// #481: a client disconnect without `shutdown`/`exit` must not be reported as success.
    #[test]
    fn client_disconnect_without_shutdown_is_an_error() {
        let tmp = test_workspace();
        let mut engine =
            open_engine(&[tmp.path().to_path_buf()], test_opts(), ClientCapabilities::default())
                .unwrap();
        let (server_conn, client_conn) = Connection::memory();
        drop(client_conn);
        let res = main_loop(&server_conn, &mut engine);
        assert!(
            res.is_err(),
            "a disconnect without shutdown/exit must not terminate with success"
        );
    }

    /// #481: `InitializeParams` are validated BEFORE the success response is sent; a bad
    /// payload gets `InvalidParams` instead of an `InitializeResult` followed by exit 1.
    #[test]
    fn invalid_initialize_params_get_an_invalid_params_response() {
        let (server_conn, client_conn) = Connection::memory();
        client_conn
            .sender
            .send(Message::Request(Request::new(
                RequestId::from(1),
                "initialize".to_string(),
                serde_json::json!({ "rootUri": "::not-a-uri::", "capabilities": {} }),
            )))
            .unwrap();
        let res = initialize_session(&server_conn);
        assert!(res.is_err(), "invalid InitializeParams must fail");
        match client_conn.receiver.recv().expect("a response") {
            Message::Response(resp) => {
                assert_eq!(resp.id, RequestId::from(1));
                let err = resp
                    .response_result
                    .expect_err("must be an error response, not a success");
                assert_eq!(err.code, ErrorCode::InvalidParams as i32);
            }
            other => panic!("expected an error response, got {other:?}"),
        }
    }

    fn did_change_notification(uri: &str, version: i32, changes: Vec<TextDocumentContentChangeEvent>) -> Notification {
        Notification::new(
            "textDocument/didChange".to_string(),
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.parse().unwrap(),
                    version,
                },
                content_changes: changes,
            },
        )
    }

    fn full(text: &str) -> TextDocumentContentChangeEvent {
        TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        }
    }

    /// #487: consecutive `didChange` events coalesce without losing edits or versions.
    #[test]
    fn merge_did_change_pair_coalesces_consecutive_edits() {
        let uri = "untitled:Coalesce.kt";
        let v2 = did_change_notification(uri, 2, vec![full("fun f() { val a = 1 }")]);
        let v3 = did_change_notification(uri, 3, vec![full("fun f() { val b = 2 }")]);

        // Two full replacements: only the last content survives, but the version is the
        // newest one.
        let merged = merge_did_change_pair(&v2, &v3).expect("same URI, newer version");
        let params: DidChangeTextDocumentParams = serde_json::from_value(merged.params).unwrap();
        assert_eq!(params.text_document.version, 3);
        assert_eq!(params.content_changes.len(), 1);
        assert_eq!(params.content_changes[0].text, "fun f() { val b = 2 }");

        // Incremental edits are concatenated in order (never dropped).
        let inc2 = did_change_notification(
            uri,
            2,
            vec![TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(0, 0), Position::new(0, 0))),
                range_length: None,
                text: "X".to_string(),
            }],
        );
        let inc3 = did_change_notification(
            uri,
            3,
            vec![TextDocumentContentChangeEvent {
                range: Some(Range::new(Position::new(1, 0), Position::new(1, 0))),
                range_length: None,
                text: "Y".to_string(),
            }],
        );
        let merged = merge_did_change_pair(&inc2, &inc3).unwrap();
        let params: DidChangeTextDocumentParams = serde_json::from_value(merged.params).unwrap();
        assert_eq!(params.content_changes.len(), 2);
        assert_eq!(params.content_changes[0].text, "X");
        assert_eq!(params.content_changes[1].text, "Y");

        // A full replacement subsumes earlier incremental edits.
        let merged = merge_did_change_pair(&inc2, &v3).unwrap();
        let params: DidChangeTextDocumentParams = serde_json::from_value(merged.params).unwrap();
        assert_eq!(params.content_changes.len(), 1);
        assert_eq!(params.content_changes[0].text, "fun f() { val b = 2 }");

        // A version decrease is never merged: the handler must still see and drop it.
        let v2_again = did_change_notification(uri, 2, vec![full("stale")]);
        assert!(merge_did_change_pair(&v3, &v2_again).is_none());
        // Nor is a gap: v3 and v5 must be handled separately so a stale v3 cannot ride
        // along with v5.
        let v5 = did_change_notification(uri, 5, vec![full("later")]);
        assert!(merge_did_change_pair(&v3, &v5).is_none());
        // Different documents never merge.
        let other = did_change_notification("untitled:Other.kt", 4, vec![full("other")]);
        assert!(merge_did_change_pair(&v3, &other).is_none());
    }

    /// #487: the inbox applies consecutive `didChange` events with a single handler call.
    #[test]
    fn apply_document_notifications_coalesces_consecutive_did_changes() {
        let tmp = test_workspace();
        let root = tmp.path();
        let path =
            std::fs::canonicalize(root.join("app/src/main/kotlin/com/ex/Repo.kt")).unwrap();
        let uri = path_to_uri(&path).unwrap();
        let mut engine =
            open_engine(&[root.to_path_buf()], test_opts(), ClientCapabilities::default())
                .unwrap();
        let mut inbox = VecDeque::from(vec![
            Message::Notification(did_change_notification(
                uri.as_str(),
                2,
                vec![full("package com.ex\nclass A\n")],
            )),
            Message::Notification(did_change_notification(
                uri.as_str(),
                3,
                vec![full("package com.ex\nclass B\n")],
            )),
            Message::Request(Request::new(
                RequestId::from(1),
                "workspace/symbol".to_string(),
                serde_json::json!({ "query": "B" }),
            )),
        ]);
        reset_test_counters();
        apply_leading_document_notifications(&mut engine, &mut inbox);
        assert_eq!(did_change_calls(), 1, "two events must be one handler call");
        assert_eq!(engine.document_versions.get(&uri), Some(&3));
        assert_eq!(inbox.len(), 1, "the read request stays queued");
        assert!(matches!(&inbox[0], Message::Request(r) if r.method == "workspace/symbol"));
    }

    /// #487: startup indexing reports progress only when the client supports it.
    #[test]
    fn startup_progress_begin_end_only_when_supported() {
        let (server, client) = Connection::memory();
        let caps = ClientCapabilities {
            window: Some(WindowClientCapabilities {
                work_done_progress: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        let token = begin_startup_progress(&server, &caps).unwrap().expect("token");
        match client.receiver.try_recv().unwrap() {
            Message::Request(req) => {
                assert_eq!(req.method, "window/workDoneProgress/create");
                let params: WorkDoneProgressCreateParams = serde_json::from_value(req.params).unwrap();
                assert_eq!(params.token, token);
            }
            other => panic!("expected create request, got {other:?}"),
        }
        match client.receiver.try_recv().unwrap() {
            Message::Notification(not) => {
                assert_eq!(not.method, "$/progress");
                let params: ProgressParams = serde_json::from_value(not.params).unwrap();
                match params.value {
                    ProgressParamsValue::WorkDone(WorkDoneProgress::Begin(begin)) => {
                        assert_eq!(begin.title, "Indexing workspace");
                    }
                    other => panic!("expected Begin, got {other:?}"),
                }
            }
            other => panic!("expected $/progress, got {other:?}"),
        }
        end_startup_progress(&server, Some(token)).unwrap();
        match client.receiver.try_recv().unwrap() {
            Message::Notification(not) => {
                let params: ProgressParams = serde_json::from_value(not.params).unwrap();
                assert!(matches!(
                    params.value,
                    ProgressParamsValue::WorkDone(WorkDoneProgress::End(_))
                ));
            }
            other => panic!("expected $/progress End, got {other:?}"),
        }

        // Without the capability nothing is sent at all.
        assert!(begin_startup_progress(&server, &ClientCapabilities::default())
            .unwrap()
            .is_none());
        assert!(client.receiver.try_recv().is_err());
    }

    /// #527: `codeAction/resolve` must not run an unbounded Safe Delete search. Past the
    /// same work budget as the eager path it returns the cheap unresolved action (title and
    /// data intact, no edit) rather than a partial or wrong delete edit.
    #[test]
    fn code_action_resolve_safe_delete_respects_the_work_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let kt = root.join("app/src/main/kotlin/com/ex");
        std::fs::create_dir_all(&kt).unwrap();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")").unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            "android { namespace = \"com.ex\" }",
        )
        .unwrap();
        // Every member contributes `1 + postings` to the estimate, so this class is well
        // past SAFE_DELETE_EAGER_WORK_BUDGET without needing tens of thousands of files.
        let mut source = String::from("package com.ex\n\nclass Big {\n");
        for i in 0..25_100 {
            source.push_str(&format!("    fun m{i}() {{}}\n"));
        }
        source.push_str("}\n");
        let path = kt.join("Big.kt");
        std::fs::write(&path, source).unwrap();

        let mut engine =
            open_engine(&[root.to_path_buf()], test_opts(), ClientCapabilities::default())
                .unwrap();
        let uri = path_to_uri(&path).unwrap();
        let action = CodeAction {
            title: "Safe Delete 'Big'".to_string(),
            kind: Some(CodeActionKind::REFACTOR),
            data: Some(serde_json::json!({
                "uri": uri,
                "line": 2,
                "character": 6,
                "kind": "safeDelete",
            })),
            ..Default::default()
        };
        let resolved = engine
            .handle_code_action_resolve(action.clone())
            .expect("over-budget action is returned, not dropped");
        assert!(
            resolved.edit.is_none(),
            "over-budget resolve must not emit a delete edit: {resolved:?}"
        );
        assert_eq!(
            resolved.data, action.data,
            "the cheap unresolved action must be preserved for a later retry"
        );
        assert_eq!(resolved.title, action.title);
    }
}
