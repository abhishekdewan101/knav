use crate::hover::format_decl_signature_for_lang;
use crate::imports::{default_import_packages, is_default_import_package};
use crate::resolve::{
    ResolveMode, ResolveSessionGuard, ResolvedTarget, collect_receiver_simple_names,
    enclosing_binary_dispatch_scopes,
    enclosing_extension_receiver, enclosing_instance_type_chain,
    enclosing_lambda_receiver_types, enclosing_type_chain, enclosing_type_decl, expand_typealias,
    ext_receiver_matches, find_smart_cast,
    infer_chain_type_ex, infer_local_binding_type, is_decl_visible_from, is_subtype_of,
    local_allowed_at, resolve_member_on_type_with_mode, resolve_occurrence_with_mode,
    resolve_qualifier_as_binary_fqn, resolve_qualifier_as_type_decl, resolve_type_target_with_mode,
    resolved_supertype_bindings, SupertypeTextCache,
};
use crate::types::{TypeExpr, infer_stdlib_step};
use knav_android::ResourceKind;
use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember};
use knav_index::{DeclId, FileId, WorkspaceIndex};
use knav_syntax::{
    DeclKind, DeclSummary, IdentOccurrence, OccKind, ParsedFileSummary, SourceLanguage, TextSpan,
};
use rustc_hash::{FxHashMap, FxHashSet};

const MAX_COMPLETION_ITEMS: usize = 120;
/// `expr.` has no prefix to narrow the list, so the client shows the whole page: a receiver
/// like `Modifier` or `RowScope` has far more than 120 members and extensions, and truncating
/// at the general page size drops the member the user meant before the client can filter it.
const MAX_MEMBER_COMPLETION_ITEMS: usize = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    Class,
    Interface,
    Enum,
    EnumMember,
    Function,
    Method,
    Property,
    Field,
    Variable,
    Parameter,
    Module,
    Keyword,
    Constant,
    TypeParameter,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoImportEdit {
    pub fqn: String,
    pub insert_line: u32,
    pub insert_text: String,
}

#[derive(Debug, Clone)]
pub struct CompletionCandidate {
    pub label: String,
    pub kind: CompletionKind,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    /// 0 = local/param/named-arg, 1 = direct member, 2 = in-scope/imported/builtin,
    /// 3 = extension (unimported), 4 = auto-import type/function, 5 = keyword.
    ///
    /// During collection this holds the scope tier (0..98); `CandidateCollector::finish` first
    /// folds it into the `match_rank * 100 + tier` composite and finally rewrites it to the
    /// final 0-based rank, so `sort_key` reproduces the exact order the server returned.
    ///
    /// It is `u16`, not `u8`: with `u8` the composite saturates for any match rank >= 3 (#519)
    /// and the final rank saturates past 255 items (#521), which makes weaker matches tie with
    /// stronger ones and stops the published `sortText` from reproducing the server order.
    pub sort_priority: u16,
    /// True for a local variable/parameter (or the implicit lambda `it`). Locals are exactly
    /// what an exact short query names, so they never get the 1-3 char global demotion.
    pub is_local: bool,
    /// True when the candidate came from the extension pass (used to protect the reserved
    /// slots from the final page truncation).
    pub is_extension: bool,
    pub insert_text: Option<String>,
    pub is_snippet: bool,
    pub is_deprecated: bool,
    pub auto_import: Option<AutoImportEdit>,
}

impl CompletionCandidate {
    /// Canonical, lexicographically sortable encoding of the exact comparator key used by
    /// `CandidateCollector::finish` (priority, auto-import tier, deprecated flag, label length,
    /// lowercase label, original label). The LSP emits this as `sortText`, so a client that sorts
    /// by `sortText` cannot reorder what knav already ranked.
    pub fn sort_key(&self) -> String {
        let lower = self.label.to_lowercase();
        // `finish` assigns the final rank to `sort_priority`, so the first component alone
        // reproduces the server order; the remaining fields keep the key total for
        // hand-built candidates that never went through the collector.
        format!(
            "{:05}{:05}{}{}",
            self.sort_priority,
            self.label.len(),
            lower,
            self.label
        )
    }

    /// A parameter offered in an argument-name slot (`callee(alpha = ...)`). Its label carries
    /// the ` =` suffix that `finish` strips for match scoring.
    fn is_named_arg(&self) -> bool {
        self.kind == CompletionKind::Parameter && self.label.ends_with(" =")
    }
}

#[derive(Debug, Clone)]
pub struct CompletionResult {
    pub is_incomplete: bool,
    pub items: Vec<CompletionCandidate>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverrideFilter {
    Any,
    FunOnly,
    ValOnly,
    VarOnly,
}

#[derive(Debug, Clone)]
enum CursorContext {
    Import {
        typed_path: String,
    },
    Annotation {
        prefix: String,
    },
    /// Label position after `@` in `return@`, `break@`, `continue@`, `this@`, `super@` (#350).
    Label {
        prefix: String,
    },
    Override {
        filter: OverrideFilter,
        has_suspend: bool,
        prefix: String,
    },
    Member {
        qualifier_chain: Vec<String>,
        prefix: String,
        is_callable_ref: bool,
    },
    TypePosition {
        prefix: String,
        is_check_subject: Option<Vec<String>>,
    },
    Identifier {
        prefix: String,
        call_arg_context: Option<CallArgContext>,
    },
}

#[derive(Debug, Clone)]
struct CallArgContext {
    callee_chain: Vec<String>,
    used_named_args: FxHashSet<String>,
    /// Arguments before the cursor in source order: `Some(name)` for a named argument,
    /// `None` for a positional one. Used to know which parameter slots are already filled.
    arg_segments: Vec<Option<String>>,
}

impl CallArgContext {
    /// Parameter indices already consumed by the arguments before the cursor, following
    /// Kotlin's rules: a positional argument takes the next free parameter, a named one takes
    /// its own parameter, and neither can take the same slot twice.
    fn consumed_param_indices(&self, param_names: &[&str]) -> FxHashSet<usize> {
        Self::consumed_param_indices_from(&self.arg_segments, param_names)
    }

    /// Same as [`Self::consumed_param_indices`] for a bare argument-segment list.
    fn consumed_param_indices_from(
        arg_segments: &[Option<String>],
        param_names: &[&str],
    ) -> FxHashSet<usize> {
        let mut consumed = FxHashSet::default();
        let mut next_positional = 0usize;
        for seg in arg_segments {
            match seg {
                Some(name) => {
                    if let Some(idx) = param_names.iter().position(|p| *p == name) {
                        consumed.insert(idx);
                    }
                }
                None => {
                    while next_positional < param_names.len()
                        && consumed.contains(&next_positional)
                    {
                        next_positional += 1;
                    }
                    if next_positional < param_names.len() {
                        consumed.insert(next_positional);
                        next_positional += 1;
                    }
                }
            }
        }
        consumed
    }

    /// First parameter slot not consumed by the arguments before the cursor.
    fn next_free_param_index(
        arg_segments: &[Option<String>],
        param_names: &[&str],
    ) -> Option<usize> {
        let consumed = Self::consumed_param_indices_from(arg_segments, param_names);
        (0..param_names.len()).find(|i| !consumed.contains(i))
    }
}

/// Compute context-aware, sub-millisecond LSP completions at `(line, utf8_col)` (0-based)
/// using the live unsaved buffer text `source_text` + `WorkspaceIndex`.
pub fn complete_at(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    utf8_col: u32,
) -> CompletionResult {
    // Memoize resolution for the whole completion request: candidate collection resolves the
    // same enclosing lambda scope and member types for many extensions.
    let _resolve_session = ResolveSessionGuard::enter();
    let Some(file) = idx.get_file(file_id) else {
        return CompletionResult {
            is_incomplete: false,
            items: Vec::new(),
        };
    };

    let cursor_byte = line_col_to_byte(source_text, line, utf8_col);
    if is_inside_comment_or_plain_string(source_text, cursor_byte, file.summary.language) {
        return CompletionResult {
            is_incomplete: false,
            items: Vec::new(),
        };
    }

    let enclosing = find_enclosing_decl_at_or_before(file, cursor_byte, line);
    let import_anchor = compute_import_anchor(source_text, file.summary.language);
    // Lex the prefix once per request and share the mask with every scanner below (#346).
    let code_mask = optional_code_mask(&source_text.as_bytes()[..cursor_byte as usize]);
    let code_mask = code_mask.as_deref();
    let ctx = classify_cursor_context(source_text, cursor_byte, file.summary.language, code_mask);

    let active_query = match &ctx {
        CursorContext::Import { typed_path } => typed_path
            .rsplit_once('.')
            .map(|(_, m)| m)
            .unwrap_or(typed_path.as_str())
            .to_string(),
        CursorContext::Annotation { prefix } => prefix.clone(),
        CursorContext::Label { prefix } => prefix.clone(),
        CursorContext::Override { prefix, .. } => prefix.clone(),
        CursorContext::Member { prefix, .. } => prefix.clone(),
        CursorContext::TypePosition { prefix, .. } => prefix.clone(),
        CursorContext::Identifier { prefix, .. } => prefix.clone(),
    };
    // The identifier under the caret may extend past it (`toS|tring`). The backward prefix
    // still drives candidate collection (a mistyped suffix must not shrink the list), but the
    // complete word is an extra ranking signal so the word itself sorts first (#181).
    let full_query = identifier_around(source_text, cursor_byte);
    let is_member_context = matches!(&ctx, CursorContext::Member { .. });
    let max_items = if is_member_context {
        MAX_MEMBER_COMPLETION_ITEMS
    } else {
        MAX_COMPLETION_ITEMS
    };
    let mut collector = CandidateCollector::new(max_items, active_query, full_query);
    collector.set_member_context(is_member_context);
    // The cursor is in an argument-name slot when a `=` already follows it, or when it is the
    // first token of a call argument: `callee(win|` is the same edit as `callee(win = ...)`,
    // the separator simply has not been typed yet (#509). `detect_call_arg_context_masked`
    // returns `Some` only while the current argument has no other token before the prefix, so
    // `callee(value + win|` is correctly excluded.
    let in_named_arg_slot = in_named_arg_name_slot(source_text, cursor_byte)
        || matches!(
            &ctx,
            CursorContext::Identifier {
                call_arg_context: Some(_),
                ..
            }
        );
    collector.set_named_arg_slot(in_named_arg_slot);
    let cursor_line = source_text[..cursor_byte as usize]
        .bytes()
        .filter(|b| *b == b'\n')
        .count() as u32;
    collector.set_cursor_file(&file.summary, cursor_byte, cursor_line);

    match ctx {
        CursorContext::Import { typed_path } => {
            complete_import(idx, file_id, &typed_path, &mut collector);
        }
        CursorContext::Annotation { prefix } => {
            complete_annotation(
                idx,
                file_id,
                enclosing,
                &prefix,
                &import_anchor,
                &mut collector,
            );
        }
        CursorContext::Label { prefix } => {
            complete_labels(
                &file.summary,
                source_text,
                cursor_byte,
                &prefix,
                &mut collector,
            );
        }
        CursorContext::Override {
            filter,
            has_suspend,
            prefix,
        } => {
            complete_override(
                idx,
                file_id,
                source_text,
                cursor_byte,
                enclosing,
                filter,
                has_suspend,
                &prefix,
                file.summary.language,
                &mut collector,
            );
        }
        CursorContext::Member {
            qualifier_chain,
            prefix,
            is_callable_ref,
        } => {
            if !try_complete_android_resource(
                idx,
                file_id,
                &qualifier_chain,
                &prefix,
                &mut collector,
            ) {
                complete_member(
                    idx,
                    file_id,
                    enclosing,
                    cursor_byte,
                    source_text,
                    &qualifier_chain,
                    &prefix,
                    is_callable_ref,
                    &import_anchor,
                    code_mask,
                    &mut collector,
                );
            }
        }
        CursorContext::TypePosition {
            prefix,
            is_check_subject,
        } => {
            complete_type_position(
                idx,
                file_id,
                enclosing,
                cursor_byte,
                &prefix,
                is_check_subject.as_deref(),
                &import_anchor,
                &mut collector,
            );
        }
        CursorContext::Identifier {
            prefix,
            call_arg_context,
        } => {
            if let Some(ref call_ctx) = call_arg_context {
                complete_named_args(
                    idx,
                    file_id,
                    enclosing,
                    cursor_byte,
                    call_ctx,
                    &prefix,
                    &mut collector,
                );
            }
            complete_identifier(
                idx,
                file_id,
                source_text,
                enclosing,
                cursor_byte,
                &prefix,
                &import_anchor,
                code_mask,
                &mut collector,
            );
        }
    }

    collector.finish_with(|label| {
        idx.ident_to_files
            .get(label)
            .map_or(0, |files| files.len() as u32)
    })
}

struct CandidateCollector {
    max_items: usize,
    query: String,
    query_lower: String,
    /// Complete identifier under the caret (`toS|tring` -> `toString`), when it has a suffix.
    full_query: Option<String>,
    is_incomplete: bool,
    seen: FxHashMap<String, usize>,
    /// `label|kind` of candidates already in scope (no auto-import), so an auto-import
    /// duplicate of an in-scope symbol is not emitted.
    in_scope: FxHashSet<String>,
    /// True when the caret is in an argument-name slot (`callee(na|me = ...)`): only then do
    /// named-argument parameters outrank everything else in their match bucket. In an
    /// expression position (`callee(session)`) a same-named local must stay first.
    named_arg_slot: bool,
    /// Identifiers already used in the file before the cursor, built once per request.
    file_names: FxHashSet<String>,
    /// Identifiers already used earlier on the cursor's own line. A constant repeated in the
    /// same expression (`UI_MODE_NIGHT_MASK == ...UI_MODE_NIGHT_|`) is the wrong next token.
    line_names: FxHashSet<String>,
    /// Slots kept free while collecting members so a later extension pass still fits under
    /// the raw cap (`expr.` on a type with hundreds of members).
    reserved: usize,
    /// How many extension candidates the final page must keep. Unlike `reserved` this
    /// survives `release_reserved` and is enforced after ranking.
    extension_reserve: usize,
    /// Set while the extension pass pushes candidates, so they can be tagged.
    in_extension_pass: bool,
    /// True for `expr.` dot menus: with an empty prefix every candidate matches equally, so
    /// the page is ranked by relevance instead of declaration order.
    is_member_context: bool,
    /// Simple name of the type expected at the caret. A candidate named exactly like it is the
    /// value the position asks for (`val x: TextDirection = ...` promotes `TextDirection`).
    expected_type: Option<String>,
    items: Vec<CompletionCandidate>,
}

impl CandidateCollector {
    fn new(max_items: usize, query: String, full_query: Option<String>) -> Self {
        let query_lower = query.to_lowercase();
        Self {
            max_items,
            query,
            query_lower,
            full_query,
            is_incomplete: false,
            seen: FxHashMap::default(),
            in_scope: FxHashSet::default(),
            named_arg_slot: false,
            file_names: FxHashSet::default(),
            line_names: FxHashSet::default(),
            reserved: 0,
            extension_reserve: 0,
            in_extension_pass: false,
            is_member_context: false,
            expected_type: None,
            items: Vec::new(),
        }
    }

    fn set_member_context(&mut self, is_member: bool) {
        self.is_member_context = is_member;
    }

    fn set_named_arg_slot(&mut self, in_slot: bool) {
        self.named_arg_slot = in_slot;
    }

    fn set_expected_type(&mut self, expected: Option<&str>) {
        self.expected_type = expected.map(str::to_string);
    }

    /// Snapshot the identifiers used before the cursor exactly once per request, so ranking
    /// a candidate is an O(1) set lookup instead of a scan of the file's occurrences.
    fn set_cursor_file(
        &mut self,
        summary: &ParsedFileSummary,
        cursor_byte: u32,
        cursor_line: u32,
    ) {
        self.file_names = summary
            .occurrences
            .iter()
            .filter(|occ| occ.span.start_byte < cursor_byte)
            .map(|occ| occ.name.as_str().to_string())
            .filter(|name| !name.is_empty())
            .collect();
        self.line_names = summary
            .occurrences
            .iter()
            .filter(|occ| occ.span.start_byte < cursor_byte && occ.span.start_line == cursor_line)
            .map(|occ| occ.name.as_str().to_string())
            .filter(|name| !name.is_empty())
            .collect();
    }

    /// Keep `n` raw-cap slots free for extensions collected after the type members.
    fn reserve_for_extensions(&mut self, n: usize) {
        self.reserved = self.reserved.max(n);
        self.extension_reserve = self.extension_reserve.max(n);
    }

    fn release_reserved(&mut self) {
        self.reserved = 0;
    }

    /// True once the raw candidate cap is reached; callers that would have to format a
    /// candidate first should check this before doing the work.
    fn is_full(&self) -> bool {
        self.items.len().saturating_add(self.reserved) >= self.max_items * 3
    }

    fn push(&mut self, mut item: CompletionCandidate) {
        if self.in_extension_pass {
            item.is_extension = true;
        }
        // `insert_text` is part of the identity: overloads share label+kind+auto-import but
        // insert different stubs (`render(s)` vs `render(s, force)`), so collapsing them would
        // drop a real candidate (#386).
        let dedup_key = format!(
            "{}|{:?}|{}|{}",
            item.label,
            item.kind,
            item.auto_import
                .as_ref()
                .map(|a| a.fqn.as_str())
                .unwrap_or(""),
            item.insert_text.as_deref().unwrap_or("")
        );
        if let Some(&existing_idx) = self.seen.get(&dedup_key) {
            if item.sort_priority < self.items[existing_idx].sort_priority {
                self.items[existing_idx] = item;
            }
            return;
        }
        // Also avoid emitting an auto-import duplicate when an already-in-scope item with the same
        // label+kind already exists!
        let in_scope_key = format!("{}|{:?}", item.label, item.kind);
        if item.auto_import.is_some() && self.in_scope.contains(&in_scope_key) {
            return;
        }
        if self.is_full() {
            self.is_incomplete = true;
            return;
        }
        let idx = self.items.len();
        if item.auto_import.is_none() {
            self.in_scope.insert(in_scope_key);
        }
        self.seen.insert(dedup_key, idx);
        self.items.push(item);
    }

    fn finish(self) -> CompletionResult {
        self.finish_with(|_| 0)
    }

    /// Finish ranking with an O(1) popularity lookup (`ident_to_files` posting-list length).
    /// Tests and callers without a workspace index pass [`Self::finish`], which disables the
    /// popularity tie-break and preserves the historical order exactly.
    fn finish_with<F>(mut self, popularity: F) -> CompletionResult
    where
        F: Fn(&str) -> u32,
    {
        for item in &mut self.items {
            let clean_label = item.label.trim_end_matches(" =");
            let mut match_rank =
                match_score(clean_label, &self.query, &self.query_lower).unwrap_or(4);
            // Exact match on the whole identifier under the caret beats every same-prefix name.
            if let Some(full) = self.full_query.as_deref() {
                if clean_label == full {
                    match_rank = 0;
                }
            }
            // The demotion applies independently of `full_query`: mid-identifier
            // (`run|Test`) the shorter exact `run` must not outrank the complete name.
            if match_rank == 0
                && self.query.len() <= 3
                && clean_label.len() == self.query.len()
                // Only an unqualified global/in-scope symbol is a likely generic API name.
                // A local (`it`, `id`) or a member reached through an explicit receiver
                // (`16.dp`, `14.sp`) is exactly what the user typed and must stay in the
                // exact bucket: demoting it lets a longer sibling win on tier or popularity.
                // In a member context the exact short name is kept (16.dp), unless the
                // cursor is mid-identifier: then the complete name is the target.
                && (!self.is_member_context || self.full_query.is_some())
                // A local is exempt only when the query is the whole identifier:
                // mid-identifier the complete name is the target.
                && (!item.is_local || self.full_query.is_some())
            {
                // A 1-3 character exact identifier is usually a generic API name (`run`,
                // `to`, `exp`, `Im`), not the token the user is reaching for. Treat it as an
                // ordinary prefix match so the longer candidate's tier/popularity decides
                // (`runTest`, `expanded =`, `Image`).
                match_rank = 1;
            }
            // Match quality is the primary bucket, scope tier only breaks ties inside it:
            // rank 0 (exact) < 1 (case-sensitive prefix) < 2 (case-insensitive prefix)
            // < 3 (camelCase) < 4 (substring). Encoding as `rank * 100 + tier` keeps the
            // two signals independent: the composite is a `u16` (max 599) so no match rank
            // can saturate onto a weaker one's value (#519). The tier is a two-digit band so
            // named-argument parameters can encode prefix coverage * 10 + declaration index
            // without losing either signal.
            // A candidate named exactly like the type the position expects is the value the
            // user is about to write, regardless of how many other names share the prefix.
            if self
                .expected_type
                .as_deref()
                .is_some_and(|exp| clean_label == exp)
            {
                match_rank = 0;
            }
            // A named-argument parameter is only "the obvious next token" in an argument-name
            // slot. In an expression position (`callee(session)`) it must not outrank the
            // same-named local, so sink it one match bucket there.
            if item.is_named_arg() {
                if self.named_arg_slot {
                    // In an argument-name slot the active call's unfilled parameter is the
                    // intended next token even when a global with the exact typed name exists
                    // (`configure(exp|)` must offer `expanded =` above `kotlin.math.exp`): a
                    // prefix match is promoted to the exact bucket and the named-argument
                    // tie-break below then decides.
                    match_rank = match_rank.saturating_sub(1);
                } else {
                    match_rank = match_rank.saturating_add(1);
                }
            }
            item.sort_priority = u16::from(match_rank)
                .saturating_mul(100)
                .saturating_add(item.sort_priority.min(99));
        }
        // Resolve the request-local relevance signals once per candidate, never inside the
        // comparator: `file_names` is a set built from the file's occurrences and
        // `popularity` is an O(1) posting-list lookup.
        struct Ranked {
            item: CompletionCandidate,
            in_file: bool,
            in_line: bool,
            popularity: u32,
        }
        let file_names = &self.file_names;
        let line_names = &self.line_names;
        // For a prefixed query popularity stays a post-truncation tie-break: applying it
        // before the page cut would let ubiquitous boilerplate (`toString`) evict the member
        // the user meant. An empty-prefix member menu has no match signal at all (every
        // candidate is rank 4), so there relevance must decide the page itself, otherwise
        // declaration order fills it and expected members are truncated away.
        let empty_member_menu = self.is_member_context && self.query.is_empty();
        let use_popularity = !self.query.is_empty() || empty_member_menu;
        let items = std::mem::take(&mut self.items);
        let mut ranked: Vec<Ranked> = items
            .into_iter()
            .map(|item| {
                let clean_label = item.label.trim_end_matches(" =");
                Ranked {
                    in_file: file_names.contains(clean_label),
                    in_line: line_names.contains(clean_label),
                    popularity: if use_popularity {
                        popularity(clean_label)
                    } else {
                        0
                    },
                    item,
                }
            })
            .collect();
        ranked.sort_by(|a, b| {
            let (a_item, b_item) = (&a.item, &b.item);
            let (a_rank, a_tier) = (a_item.sort_priority / 100, a_item.sort_priority % 100);
            let (b_rank, b_tier) = (b_item.sort_priority / 100, b_item.sort_priority % 100);
            a_rank
                .cmp(&b_rank)
                // Inside a match bucket a named-argument parameter beats everything else,
                // including an in-scope local with the very same name (`onClick =` over the
                // enclosing function's own `onClick`), then declaration order is preserved.
                .then_with(|| b_item.is_named_arg().cmp(&a_item.is_named_arg()))
                .then_with(|| {
                    if empty_member_menu {
                        // Keep an expected-type match on top (tier 0), then prefer a member
                        // already used in this file, then the closer scope tier, then a
                        // workspace-popular name. Boilerplate only wins when nothing better
                        // distinguishes it, because in-file usage and scope still precede it.
                        (a_tier != 0)
                            .cmp(&(b_tier != 0))
                            .then_with(|| {
                                constant_line_recency(a_item, b_item, &a.in_line, &b.in_line)
                            })
                            .then_with(|| b.in_file.cmp(&a.in_file))
                            .then_with(|| a_tier.cmp(&b_tier))
                            .then_with(|| b.popularity.cmp(&a.popularity))
                    } else {
                        a_tier.cmp(&b_tier)
                    }
                })
                // A candidate already in scope is closer than one that needs an import.
                .then_with(|| {
                    a_item
                        .auto_import
                        .is_some()
                        .cmp(&b_item.auto_import.is_some())
                })
                // Deprecated variants lose to their replacement when they match equally.
                .then_with(|| a_item.is_deprecated.cmp(&b_item.is_deprecated))
                // A name already used in this file is the likelier next token than an
                // equally-matching sibling (`onNodeWithText` over `onNodeWithTag`).
                .then_with(|| {
                    if empty_member_menu {
                        std::cmp::Ordering::Equal
                    } else {
                        b.in_file.cmp(&a.in_file)
                    }
                })
                // Shorter names are the closer prefix match (`String` over `Strictfp`).
                .then_with(|| a_item.label.len().cmp(&b_item.label.len()))
                .then_with(|| {
                    a_item
                        .label
                        .to_lowercase()
                        .cmp(&b_item.label.to_lowercase())
                })
                .then_with(|| a_item.label.cmp(&b_item.label))
        });
        // The raw-cap reservation is useless if the final page truncation drops the very
        // extensions it protected. Keep a bounded number of extension candidates in the page
        // by swapping them in for the weakest non-extension entries.
        let protected = self.extension_reserve.min(16);
        if ranked.len() > self.max_items && protected > 0 {
            let cap = self.max_items;
            let kept = ranked[..cap].iter().filter(|r| r.item.is_extension).count();
            let mut needed = protected.saturating_sub(kept);
            let mut outside: Vec<usize> = (cap..ranked.len())
                .filter(|&i| ranked[i].item.is_extension)
                .collect();
            // Ascending so `pop()` yields the weakest (last) non-extension slot first.
            let mut slots: Vec<usize> = (0..cap)
                .filter(|&i| !ranked[i].item.is_extension)
                .collect();
            while needed > 0 {
                let (Some(src), Some(dst)) = (outside.first().copied(), slots.pop()) else {
                    break;
                };
                outside.remove(0);
                ranked.swap(src, dst);
                needed -= 1;
            }
        }
        // Evict past the page size with the stable signals only, then let popularity reorder
        // what survived. A popularity-only reorder can never push a candidate out of the
        // result (which would turn a present completion into an `any` miss).
        if ranked.len() > self.max_items {
            ranked.truncate(self.max_items);
            self.is_incomplete = true;
        }
        // The empty member menu already ranked popularity before truncation; re-running the
        // post-truncation reorder would undo its scope/in-file ordering.
        if use_popularity && !empty_member_menu {
            ranked.sort_by(|a, b| {
                let (a_item, b_item) = (&a.item, &b.item);
                let (a_rank, a_tier) = (a_item.sort_priority / 100, a_item.sort_priority % 100);
                let (b_rank, b_tier) = (b_item.sort_priority / 100, b_item.sort_priority % 100);
                a_rank
                    .cmp(&b_rank)
                    .then_with(|| b_item.is_named_arg().cmp(&a_item.is_named_arg()))
                    .then_with(|| a_tier.cmp(&b_tier))
                    .then_with(|| {
                        a_item
                            .auto_import
                            .is_some()
                            .cmp(&b_item.auto_import.is_some())
                    })
                    .then_with(|| a_item.is_deprecated.cmp(&b_item.is_deprecated))
                    .then_with(|| constant_line_recency(a_item, b_item, &a.in_line, &b.in_line))
                    .then_with(|| b.in_file.cmp(&a.in_file))
                    // A workspace-popular name beats a rarer one (`assertThat` over `assert`).
                    .then_with(|| b.popularity.cmp(&a.popularity))
                    .then_with(|| a_item.label.len().cmp(&b_item.label.len()))
                    .then_with(|| {
                        a_item
                            .label
                            .to_lowercase()
                            .cmp(&b_item.label.to_lowercase())
                    })
                    .then_with(|| a_item.label.cmp(&b_item.label))
            });
        }
        self.items = ranked.into_iter().map(|r| r.item).collect();
        // Publish the final rank so `sort_key` (the LSP `sortText`) mirrors this order exactly.
        // The rank is a `u16`, so a 300-item member page never saturates (#521).
        for (rank, item) in self.items.iter_mut().enumerate() {
            item.sort_priority = rank.min(u16::MAX as usize) as u16;
        }
        CompletionResult {
            is_incomplete: self.is_incomplete,
            items: self.items,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ImportAnchor {
    pub(crate) insert_line: u32,
    pub(crate) leading_blank: bool,
    pub(crate) is_java: bool,
}

pub(crate) fn compute_import_anchor(text: &str, lang: SourceLanguage) -> ImportAnchor {
    let is_java = lang == SourceLanguage::Java;
    let mut pkg_line: Option<u32> = None;
    let mut last_import_line: Option<u32> = None;
    let mut leading_end: u32 = 0;
    let mut paren_balance = 0i32;
    let mut in_file_annotation = false;
    let mut seen_code = false;
    let paren_delta = |t: &str| t.matches('(').count() as i32 - t.matches(')').count() as i32;

    for (i, line) in text.lines().enumerate() {
        let t = line.trim_start();
        if pkg_line.is_none() && last_import_line.is_none() && !seen_code {
            if in_file_annotation {
                leading_end = i as u32 + 1;
                paren_balance += paren_delta(code_before_line_comment(t));
                if paren_balance <= 0 {
                    in_file_annotation = false;
                }
                continue;
            }
            if t.is_empty() || t.starts_with("//") || t.starts_with("/*") || t.starts_with('*') {
                leading_end = i as u32 + 1;
                continue;
            }
            if t.starts_with("@file:") {
                leading_end = i as u32 + 1;
                paren_balance = paren_delta(code_before_line_comment(t));
                if paren_balance > 0 {
                    in_file_annotation = true;
                }
                continue;
            }
            // First real code line: stop extending the anchor past it.
            seen_code = true;
        }
        if t.starts_with("package ") {
            pkg_line = Some(i as u32);
        } else if t.starts_with("import ") {
            last_import_line = Some(i as u32);
        } else if !t.is_empty()
            && !t.starts_with("//")
            && !t.starts_with("/*")
            && !t.starts_with('*')
            && (pkg_line.is_some() || last_import_line.is_some())
        {
            break;
        }
    }

    if let Some(il) = last_import_line {
        ImportAnchor {
            insert_line: il + 1,
            leading_blank: false,
            is_java,
        }
    } else if let Some(pl) = pkg_line {
        ImportAnchor {
            insert_line: pl + 1,
            leading_blank: true,
            is_java,
        }
    } else {
        ImportAnchor {
            insert_line: leading_end,
            leading_blank: leading_end > 0,
            is_java,
        }
    }
}

fn code_before_line_comment(t: &str) -> &str {
    let b = t.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        match b[i] {
            b'/' if i + 1 < b.len() && b[i + 1] == b'/' => return t[..i].trim_end(),
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
            }
            q @ (b'"' | b'\'') => {
                let triple =
                    q == b'"' && i + 2 < b.len() && b[i + 1] == b'"' && b[i + 2] == b'"';
                if triple {
                    i += 3;
                    while i + 2 < b.len()
                        && !(b[i] == b'"' && b[i + 1] == b'"' && b[i + 2] == b'"')
                    {
                        i += 1;
                    }
                    i = (i + 3).min(b.len());
                } else {
                    i += 1;
                    while i < b.len() {
                        if b[i] == b'\\' {
                            i += 2;
                            continue;
                        }
                        let c = b[i];
                        i += 1;
                        if c == q {
                            break;
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    t.trim_end()
}

/// Offer an explicitly imported symbol that is not present in the workspace or binary index
/// (e.g. an annotation from a dependency JAR missing from the local Gradle cache).
fn fallback_import_candidate(
    local_name: &str,
    path: &str,
    priority: u16,
    out: &mut CandidateCollector,
) {
    out.push(CompletionCandidate {
        label: local_name.to_string(),
        kind: CompletionKind::Class,
        detail: Some(path.to_string()),
        documentation: None,
        sort_priority: priority,
        is_local: false,
        is_extension: false,
        insert_text: None,
        is_snippet: false,
        is_deprecated: false,
        auto_import: None,
    });
}

fn make_auto_import_if_needed(
    idx: &WorkspaceIndex,
    file_id: FileId,
    fqn: &str,
    anchor: &ImportAnchor,
) -> Option<AutoImportEdit> {
    if fqn.is_empty() {
        return None;
    }
    let file = idx.file(file_id);
    // #417: only Java bails on a dotless FQN; a Kotlin declaration in the root package is
    // importable (`import RootThing`) from a file in a named package.
    let pkg = match fqn.rsplit_once('.') {
        Some((pkg, _)) => pkg,
        None if file.summary.language == SourceLanguage::Java => return None,
        None => "",
    };
    // Already in same package (for top-level symbols)
    if pkg == file.summary.package {
        return None;
    }
    // Implicit Kotlin stdlib / java.lang packages don't need explicit imports
    if is_default_import_package(&pkg, file.summary.language) {
        return None;
    }
    // Already imported explicitly or via wildcard. #416: an aliased import binds only the
    // alias, so it does not satisfy an import of the original name.
    for imp in &file.summary.imports {
        if (!imp.is_wildcard && imp.alias.is_none() && imp.path == fqn)
            || (imp.is_wildcard && imp.path == pkg)
        {
            return None;
        }
    }
    let semi = if anchor.is_java { ";" } else { "" };
    let prefix = if anchor.leading_blank { "\n" } else { "" };
    Some(AutoImportEdit {
        fqn: fqn.to_string(),
        insert_line: anchor.insert_line,
        insert_text: format!("{prefix}import {fqn}{semi}\n"),
    })
}

/// Whether the simple name of `d` is already usable at `file_id` without an import edit:
/// it is explicitly/wildcard imported, or a top-level declaration with the same name lives
/// in the file's package. Nested types are NOT in scope just because their outer type's
/// package matches the file's package (#520).
fn simple_type_name_in_scope(idx: &WorkspaceIndex, file_id: FileId, d: &DeclSummary) -> bool {
    let file = idx.file(file_id);
    let owner = d.fqn.rsplit_once('.').map(|(p, _)| p).unwrap_or("");
    if file.summary.imports.iter().any(|imp| {
        (!imp.is_wildcard && imp.alias.is_none() && imp.path == d.fqn)
            || (imp.is_wildcard && imp.path == owner)
    }) {
        return true;
    }
    let top_level = if file.summary.package.is_empty() {
        d.name.clone()
    } else {
        format!("{}.{}", file.summary.package, d.name)
    };
    idx.fqn_to_decls
        .get(&top_level)
        .is_some_and(|ds| ds.iter().any(|&did| idx.decl(did).parent_idx.is_none()))
}

pub(crate) fn line_col_to_byte(text: &str, line: u32, utf8_col: u32) -> u32 {
    let mut cur_line = 0u32;
    let mut line_start = 0usize;
    for (i, b) in text.bytes().enumerate() {
        if cur_line == line {
            line_start = i;
            break;
        }
        if b == b'\n' {
            cur_line += 1;
            line_start = i + 1;
        }
    }
    if cur_line < line {
        return text.len() as u32;
    }
    let rest = &text[line_start..];
    let line_len = rest.find('\n').unwrap_or(rest.len());
    let mut col = (utf8_col as usize).min(line_len);
    while col > 0 && !rest.is_char_boundary(col) {
        col -= 1;
    }
    (line_start + col) as u32
}

pub(crate) fn find_enclosing_decl_at(
    file: &knav_index::IndexedFile,
    cursor_byte: u32,
) -> Option<u32> {
    let mut best: Option<(u32, u32)> = None;
    for (i, d) in file.summary.decls.iter().enumerate() {
        if d.full_span.start_byte <= cursor_byte && cursor_byte <= d.full_span.end_byte {
            let len = d.full_span.len();
            if best.map_or(true, |(_, bl)| len <= bl) {
                best = Some((i as u32, len));
            }
        }
    }
    best.map(|(i, _)| i)
}

/// Error-recovery fallback for `find_enclosing_decl_at`: the Java CST often truncates an
/// incomplete trailing member access (`this.` / `super.`) so no declaration span contains the
/// cursor. Pick the innermost declaration that starts on or before the cursor line and whose
/// span reaches it (or, failing that, the nearest declaration starting before the cursor).
fn find_enclosing_decl_at_or_before(
    file: &knav_index::IndexedFile,
    cursor_byte: u32,
    cursor_line: u32,
) -> Option<u32> {
    let direct = find_enclosing_decl_at(file, cursor_byte);
    let mut best: Option<(u32, u32)> = None; // (start_byte, idx)
    for (i, d) in file.summary.decls.iter().enumerate() {
        if d.full_span.start_byte > cursor_byte || d.full_span.start_line > cursor_line {
            continue;
        }
        // Error recovery truncates the span of an incomplete declaration, so only require the
        // span to reach the cursor line (not the exact byte).
        if d.full_span.end_line < cursor_line {
            continue;
        }
        if best.map_or(true, |(start, _)| d.full_span.start_byte >= start) {
            best = Some((d.full_span.start_byte, i as u32));
        }
    }
    match (direct, best) {
        (Some(d), Some((bstart, b))) => {
            let dstart = file.summary.decls[d as usize].full_span.start_byte;
            let bline = file.summary.decls[b as usize].full_span.start_line;
            // Prefer a more specific declaration starting on the cursor line (the truncated
            // `fun f(): E = ` / `this.` case) over a broader containing type.
            if bstart > dstart && bline == cursor_line {
                Some(b)
            } else {
                Some(d)
            }
        }
        (Some(d), None) => Some(d),
        (None, Some((_, b))) => Some(b),
        (None, None) => None,
    }
}

/// Smart-cast lookup for completion. While typing `is Sub -> x.` the branch body span ends
/// before the trailing dot, so the cursor is just outside the recorded scope. Accept a cast
/// whose scope ends before the cursor when the intervening text is only the in-progress
/// member access on the same line (never across a newline/branch boundary).
fn find_smart_cast_for_completion<'a>(
    casts: &'a [knav_syntax::SmartCast],
    name: &str,
    cursor_byte: u32,
    text: &str,
) -> Option<&'a knav_syntax::SmartCast> {
    if let Some(sc) = find_smart_cast(casts, name, cursor_byte) {
        return Some(sc);
    }
    let mut best: Option<&knav_syntax::SmartCast> = None;
    for sc in casts {
        if sc.var_name != name || sc.scope_span.end_byte > cursor_byte {
            continue;
        }
        let tail = text
            .get(sc.scope_span.end_byte as usize..cursor_byte as usize)
            .unwrap_or("");
        if tail.contains('\n')
            || !tail
                .bytes()
                .all(|b| b.is_ascii_whitespace() || b == b'.' || b == b'?' || b == b':' || is_ident_byte(b))
        {
            continue;
        }
        if best.map_or(true, |prev| sc.scope_span.len() < prev.scope_span.len()) {
            best = Some(sc);
        }
    }
    best
}

/// Lexes `text` up to `cursor_byte` and reports `(inside_comment, inside_plain_string)`.
/// Kotlin `${...}` interpolation is code, not string, and `$ident` templates are not plain strings.
fn lexical_context(
    text: &str,
    cursor_byte: u32,
    lang: SourceLanguage,
) -> (bool, bool) {
    let end = (cursor_byte as usize).min(text.len());
    let bytes = &text.as_bytes()[..end];
    let mut i = 0usize;
    let mut in_line_comment = false;
    let mut block_depth = 0u32;
    let mut in_string = false;
    let mut in_triple_string = false;
    let mut in_char = false;
    let mut interp_brace_depth = 0u32;
    let mut interp_inner_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if block_depth > 0 {
            if b == b'/'
                && i + 1 < bytes.len()
                && bytes[i + 1] == b'*'
                && lang == SourceLanguage::Kotlin
            {
                block_depth += 1;
                i += 2;
                continue;
            }
            if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                block_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_char {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_char = false;
            }
            i += 1;
            continue;
        }
        if in_string || in_triple_string {
            if interp_brace_depth > 0 {
                if interp_inner_string {
                    if b == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b == b'"' {
                        interp_inner_string = false;
                    }
                    i += 1;
                    continue;
                }
                if b == b'\'' {
                    // char literal inside interpolation (`'}'`)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' {
                            i += 2;
                            continue;
                        }
                        let c = bytes[i];
                        i += 1;
                        if c == b'\'' {
                            break;
                        }
                    }
                    continue;
                }
                if b == b'"' {
                    interp_inner_string = true;
                    i += 1;
                    continue;
                }
                if b == b'{' {
                    interp_brace_depth += 1;
                } else if b == b'}' {
                    interp_brace_depth -= 1;
                }
                i += 1;
                continue;
            }
            if in_triple_string {
                if lang == SourceLanguage::Kotlin
                    && b == b'$'
                    && i + 1 < bytes.len()
                    && bytes[i + 1] == b'{'
                {
                    interp_brace_depth = 1;
                    i += 2;
                    continue;
                }
                if b == b'"' && i + 2 < bytes.len() && bytes[i + 1] == b'"' && bytes[i + 2] == b'"'
                {
                    in_triple_string = false;
                    i += 3;
                    continue;
                }
                i += 1;
                continue;
            }
            if b == b'\\' {
                i += 2;
                continue;
            }
            if lang == SourceLanguage::Kotlin
                && b == b'$'
                && i + 1 < bytes.len()
                && bytes[i + 1] == b'{'
            {
                interp_brace_depth = 1;
                i += 2;
                continue;
            }
            if b == b'"' || b == b'\n' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                in_line_comment = true;
                i += 2;
                continue;
            }
            if bytes[i + 1] == b'*' {
                block_depth = 1;
                i += 2;
                continue;
            }
        }
        if b == b'"' {
            // Triple-quoted strings exist in both Kotlin (raw strings) and Java (text blocks).
            // Kotlin `${...}` interpolation is handled separately below.
            if i + 2 < bytes.len()
                && bytes[i + 1] == b'"'
                && bytes[i + 2] == b'"'
            {
                in_triple_string = true;
                i += 3;
                continue;
            }
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'\'' {
            in_char = true;
            i += 1;
            continue;
        }
        i += 1;
    }

    let in_comment = in_line_comment || block_depth > 0;
    let in_plain_string = if (in_string || in_triple_string) && interp_brace_depth == 0 {
        // Allow Kotlin `$ident` string template completion
        let mut is_template = false;
        if lang == SourceLanguage::Kotlin {
            let mut j = bytes.len();
            while j > 0 && is_ident_byte(bytes[j - 1]) {
                j -= 1;
            }
            is_template = j > 0 && bytes[j - 1] == b'$';
        }
        !is_template
    } else {
        false
    };
    (in_comment, in_plain_string)
}

/// Returns true if `cursor_byte` is inside a `//` comment, `/* */` block comment, or plain string
/// literal (returning false for Kotlin `$ident` / `${...}` interpolations so completion works there).
pub(crate) fn is_inside_comment_or_plain_string(
    text: &str,
    cursor_byte: u32,
    lang: SourceLanguage,
) -> bool {
    let (in_comment, in_plain_string) = lexical_context(text, cursor_byte, lang);
    in_comment || in_plain_string
}

/// Returns true if `cursor_byte` is inside a `//` or `/* */` comment (strings are not comments).
pub(crate) fn is_inside_comment(text: &str, cursor_byte: u32, lang: SourceLanguage) -> bool {
    lexical_context(text, cursor_byte, lang).0
}

fn needs_code_mask(bytes: &[u8]) -> bool {
    bytes.iter().any(|&b| matches!(b, b'"' | b'\'' | b'/'))
}

// Test-only counter proving a completion request lexes the prefix once (#346).
#[cfg(test)]
thread_local! {
    static CODE_MASK_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_code_mask_calls() {
    CODE_MASK_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
fn code_mask_calls() -> usize {
    CODE_MASK_CALLS.with(|c| c.get())
}

// Test-only counters proving candidate gathering uses the CompletionIndex instead of
// walking every declaration/extension (#489). Slots: 0 = types, 1 = annotations,
// 2 = extensions.
#[cfg(test)]
thread_local! {
    static COMPLETION_INDEX_VISITS: std::cell::Cell<[usize; 3]> =
        const { std::cell::Cell::new([0; 3]) };
}

#[inline]
fn note_completion_index_visit(slot: usize) {
    #[cfg(test)]
    COMPLETION_INDEX_VISITS.with(|c| {
        let mut v = c.get();
        v[slot] += 1;
        c.set(v);
    });
    let _ = slot;
}

#[cfg(test)]
fn reset_completion_index_visits() {
    COMPLETION_INDEX_VISITS.with(|c| c.set([0; 3]));
}

#[cfg(test)]
fn completion_index_visits(slot: usize) -> usize {
    COMPLETION_INDEX_VISITS.with(|c| c.get()[slot])
}

/// Code mask for `bytes`, or `None` when the slice has no strings/comments so every byte is code.
/// Callers that scan the same prefix repeatedly should compute this once and pass it down (#346).
fn optional_code_mask(bytes: &[u8]) -> Option<Vec<bool>> {
    needs_code_mask(bytes).then(|| code_mask(bytes))
}

/// Marks bytes that are executable code (outside comments, strings and char literals).
/// Kotlin `${...}` string templates are code: the template braces are balanced and nested
/// strings, chars and comments inside the template are masked normally (#325).
fn code_mask(bytes: &[u8]) -> Vec<bool> {
    #[cfg(test)]
    CODE_MASK_CALLS.with(|c| c.set(c.get() + 1));
    let mut mask = vec![true; bytes.len()];
    let mut i = 0usize;
    mask_code(bytes, &mut mask, &mut i, false);
    mask
}

/// Mask one code region. When `stop_at_closing_brace` is set, returns after consuming the `}`
/// that closes the enclosing `${` template.
fn mask_code(bytes: &[u8], mask: &mut [bool], i: &mut usize, stop_at_closing_brace: bool) {
    let mut brace_depth = 0u32;
    while *i < bytes.len() {
        let b = bytes[*i];
        if stop_at_closing_brace {
            if b == b'{' {
                brace_depth += 1;
                *i += 1;
                continue;
            }
            if b == b'}' {
                if brace_depth == 0 {
                    *i += 1;
                    return;
                }
                brace_depth -= 1;
                *i += 1;
                continue;
            }
        }
        if b == b'/' && *i + 1 < bytes.len() && bytes[*i + 1] == b'/' {
            while *i < bytes.len() && bytes[*i] != b'\n' {
                mask[*i] = false;
                *i += 1;
            }
            continue;
        }
        if b == b'/' && *i + 1 < bytes.len() && bytes[*i + 1] == b'*' {
            let mut depth = 1u32;
            mask[*i] = false;
            mask[*i + 1] = false;
            *i += 2;
            while *i < bytes.len() && depth > 0 {
                if bytes[*i] == b'/' && *i + 1 < bytes.len() && bytes[*i + 1] == b'*' {
                    depth += 1;
                    mask[*i] = false;
                    mask[*i + 1] = false;
                    *i += 2;
                } else if bytes[*i] == b'*' && *i + 1 < bytes.len() && bytes[*i + 1] == b'/' {
                    depth -= 1;
                    mask[*i] = false;
                    mask[*i + 1] = false;
                    *i += 2;
                } else {
                    mask[*i] = false;
                    *i += 1;
                }
            }
            continue;
        }
        if b == b'"' {
            let triple = *i + 2 < bytes.len() && bytes[*i + 1] == b'"' && bytes[*i + 2] == b'"';
            if triple {
                mask[*i] = false;
                mask[*i + 1] = false;
                mask[*i + 2] = false;
                *i += 3;
                while *i < bytes.len() {
                    if bytes[*i] == b'$' && *i + 1 < bytes.len() && bytes[*i + 1] == b'{' {
                        mask[*i] = false;
                        mask[*i + 1] = false;
                        *i += 2;
                        mask_code(bytes, mask, i, true);
                        continue;
                    }
                    mask[*i] = false;
                    if bytes[*i] == b'"'
                        && *i + 2 < bytes.len()
                        && bytes[*i + 1] == b'"'
                        && bytes[*i + 2] == b'"'
                    {
                        mask[*i + 1] = false;
                        mask[*i + 2] = false;
                        *i += 3;
                        break;
                    }
                    *i += 1;
                }
            } else {
                mask[*i] = false;
                *i += 1;
                while *i < bytes.len() {
                    let c = bytes[*i];
                    if c == b'$' && *i + 1 < bytes.len() && bytes[*i + 1] == b'{' {
                        mask[*i] = false;
                        mask[*i + 1] = false;
                        *i += 2;
                        mask_code(bytes, mask, i, true);
                        continue;
                    }
                    mask[*i] = false;
                    *i += 1;
                    if c == b'\\' {
                        if *i < bytes.len() {
                            mask[*i] = false;
                            *i += 1;
                        }
                        continue;
                    }
                    if c == b'"' || c == b'\n' {
                        break;
                    }
                }
            }
            continue;
        }
        if b == b'\'' {
            mask[*i] = false;
            *i += 1;
            while *i < bytes.len() {
                let c = bytes[*i];
                mask[*i] = false;
                *i += 1;
                if c == b'\\' {
                    if *i < bytes.len() {
                        mask[*i] = false;
                        *i += 1;
                    }
                    continue;
                }
                if c == b'\'' || c == b'\n' {
                    break;
                }
            }
            continue;
        }
        *i += 1;
    }
}

pub(crate) fn is_ident_byte(b: u8) -> bool {
    // Every byte of a multi-byte UTF-8 character is >= 0x80. Treating all of them as identifier
    // bytes lets backward/forward scans step over `café` completely and still land on a char
    // boundary when slicing (#324).
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// Complete identifier spanning the caret, e.g. `toS|tring` -> `toString`. Returns `None` when
/// the caret is at the end of the word (no suffix), preserving prefix-only completion behavior.
fn identifier_around(text: &str, cursor_byte: u32) -> Option<String> {
    let end = (cursor_byte as usize).min(text.len());
    let bytes = text.as_bytes();
    let mut start = end;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut stop = end;
    while stop < bytes.len() && is_ident_byte(bytes[stop]) {
        stop += 1;
    }
    if stop == end || start == end {
        return None;
    }
    Some(text[start..stop].to_string())
}

fn classify_cursor_context(
    text: &str,
    cursor_byte: u32,
    lang: SourceLanguage,
    code_mask: Option<&[bool]>,
) -> CursorContext {
    let end = (cursor_byte as usize).min(text.len());
    let before = &text[..end];
    let mask = code_mask.filter(|m| m.len() >= end).map(|m| &m[..end]);
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_before = &before[line_start..];
    let trimmed_line = line_before.trim_start();

    // 1. Import line (`import com.example.Foo`)
    if let Some(rest) = trimmed_line.strip_prefix("import ") {
        let typed = rest
            .trim_start()
            .strip_prefix("static ")
            .unwrap_or(rest)
            .trim_start();
        if !typed.contains(' ') {
            return CursorContext::Import {
                typed_path: typed.to_string(),
            };
        }
    }

    // 1b. Kotlin `override` member stub completion (`override `, `override fun on`, `override val `)
    if lang == SourceLanguage::Kotlin {
        if let Some(after_ovr) = strip_override_header(trimmed_line) {
            return after_ovr;
        }
    } else if lang == SourceLanguage::Java {
        if let Some(after_ovr) = strip_java_override_header(trimmed_line) {
            return after_ovr;
        }
    }

    // Extract current identifier prefix immediately before cursor
    let bytes = before.as_bytes();
    let mut prefix_start = bytes.len();
    while prefix_start > 0 && is_ident_byte(bytes[prefix_start - 1]) {
        prefix_start -= 1;
    }
    let prefix = before[prefix_start..].to_string();

    // Check punctuation immediately before `prefix_start` (skipping whitespace only across line-continued `.`)
    let mut p = prefix_start;
    while p > 0 && bytes[p - 1].is_ascii_whitespace() {
        p -= 1;
    }

    // 2. Annotation (`@Comp` or `@get:Comp`)
    if prefix_start > 0 && bytes[prefix_start - 1] == b'@' {
        // `return@`, `break@`, `continue@`, `this@`, `super@` take a label, not an annotation (#350).
        let mut kw_start = prefix_start - 1;
        while kw_start > 0 && is_ident_byte(bytes[kw_start - 1]) {
            kw_start -= 1;
        }
        if matches!(
            &before[kw_start..prefix_start - 1],
            "return" | "break" | "continue" | "this" | "super"
        ) {
            return CursorContext::Label { prefix };
        }
        return CursorContext::Annotation { prefix };
    }
    if prefix_start > 1 && bytes[prefix_start - 1] == b':' {
        // Check `@useSite:Prefix` (NOT `::` callable ref!)
        if bytes[prefix_start - 2] != b':' {
            let mut k = prefix_start - 1;
            while k > 0 && bytes[k - 1].is_ascii_alphabetic() {
                k -= 1;
            }
            if k > 0 && bytes[k - 1] == b'@' {
                return CursorContext::Annotation { prefix };
            }
        }
    }

    // 3. Callable reference (`Foo::bar` or `::top`)
    if p >= 2 && bytes[p - 1] == b':' && bytes[p - 2] == b':' {
        let chain = scan_qualifier_chain_backward_masked(before, p - 2, mask);
        if !chain.is_empty() {
            return CursorContext::Member {
                qualifier_chain: chain,
                prefix,
                is_callable_ref: true,
            };
        }
    }

    // 4. Member / Dot completion (`expr.prefix` or `expr?.prefix`)
    if p >= 1 && bytes[p - 1] == b'.' {
        let dot_pos = if p >= 2 && bytes[p - 2] == b'?' {
            p - 2
        } else {
            p - 1
        };
        let chain = scan_qualifier_chain_backward_masked(before, dot_pos, mask);
        if !chain.is_empty() {
            return CursorContext::Member {
                qualifier_chain: chain,
                prefix,
                is_callable_ref: false,
            };
        }
    }

    // 4b. Type position (`val x: Type`, `fun f(): Type`, `List<Type`, `x is Type`, `x as Type`, `extends Type`)
    if let Some(is_check_subject) = detect_type_position(before, prefix_start, p, lang) {
        return CursorContext::TypePosition {
            prefix,
            is_check_subject,
        };
    }

    // 5. Unqualified identifier (possibly inside a call's named-argument position)
    let call_arg_context = detect_call_arg_context_masked(before, prefix_start, mask);
    CursorContext::Identifier {
        prefix,
        call_arg_context,
    }
}

/// Scan backward from `end_pos` (right before `.` or `::`) to extract the receiver chain
/// (e.g. `Modifier.padding(8.dp)` -> `["Modifier", "padding"]`,
/// `new Request.Builder().url(u)` -> `["Request", "Builder()", "url"]`,
/// `this@Outer` -> `["this@Outer"]`, `super<Base>` -> `["super<Base>"]`).
pub(crate) fn scan_qualifier_chain_backward(before: &str, pos: usize) -> Vec<String> {
    scan_qualifier_chain_backward_masked(before, pos, None)
}

/// [`scan_qualifier_chain_backward`] reusing a code mask aligned with `before` (#346).
fn scan_qualifier_chain_backward_masked(
    before: &str,
    mut pos: usize,
    mask: Option<&[bool]>,
) -> Vec<String> {
    let bytes = before.as_bytes();
    let mut rev_segments: Vec<String> = Vec::new();

    loop {
        while pos > 0 && bytes[pos - 1].is_ascii_whitespace() {
            pos -= 1;
        }
        if pos == 0 {
            break;
        }
        // String / char literal receiver: `"x".`, `'c'.`, `"""raw""".`
        if bytes[pos - 1] == b'"' || bytes[pos - 1] == b'\'' {
            let quote = bytes[pos - 1];
            let close = pos - 1;
            let open = if quote == b'"'
                && close >= 2
                && bytes[close - 1] == b'"'
                && bytes[close - 2] == b'"'
            {
                // Triple-quoted raw string: find the previous `"""`.
                let mut j = close - 2;
                let mut found = None;
                while j >= 3 {
                    if bytes[j - 1] == b'"' && bytes[j - 2] == b'"' && bytes[j - 3] == b'"' {
                        found = Some(j - 3);
                        break;
                    }
                    j -= 1;
                }
                found
            } else {
                let mut j = close;
                let mut found = None;
                while j > 0 {
                    j -= 1;
                    if bytes[j] != quote {
                        continue;
                    }
                    // An odd number of preceding backslashes escapes this quote.
                    let mut bs = 0usize;
                    let mut k = j;
                    while k > 0 && bytes[k - 1] == b'\\' {
                        bs += 1;
                        k -= 1;
                    }
                    if bs % 2 == 0 {
                        found = Some(j);
                        break;
                    }
                }
                found
            };
            if open.is_some() {
                rev_segments.push(if quote == b'"' {
                    "(lit:String)".to_string()
                } else {
                    "(lit:Char)".to_string()
                });
                // A literal is a complete receiver; only continue when it is itself indexed
                // or followed by another chain segment (handled by the loop above).
                break;
            }
            break;
        }
        // Skip Kotlin non-null assertion `!!`
        let mut skipped_non_null = false;
        while pos >= 2 && bytes[pos - 1] == b'!' && bytes[pos - 2] == b'!' {
            pos -= 2;
            skipped_non_null = true;
            while pos > 0 && bytes[pos - 1].is_ascii_whitespace() {
                pos -= 1;
            }
        }
        if skipped_non_null {
            // Re-enter the loop so a literal receiver (`"x"!!.`) is recognised.
            continue;
        }
        // Skip trailing lambda `{ ... }` (e.g. `u.apply { }.name`)
        if pos > 0 && bytes[pos - 1] == b'}' {
            if let Some(open) = find_matching_open_backward_masked(bytes, pos - 1, b'{', b'}', mask)
            {
                pos = open;
                while pos > 0 && bytes[pos - 1].is_ascii_whitespace() {
                    pos -= 1;
                }
            } else {
                break;
            }
        }
        // Track & skip balanced call arguments `(...)`
        let mut had_call_parens = false;
        if pos > 0 && bytes[pos - 1] == b')' {
            if let Some(open) = find_matching_open_backward_masked(bytes, pos - 1, b'(', b')', mask)
            {
                // Check if this is a parenthesized expression `(expr)` (nothing ident-like before `(`)
                let mut before_paren = open;
                while before_paren > 0 && bytes[before_paren - 1].is_ascii_whitespace() {
                    before_paren -= 1;
                }
                if before_paren > 0
                    && (is_ident_byte(bytes[before_paren - 1]) || bytes[before_paren - 1] == b'>')
                {
                    had_call_parens = true;
                    pos = before_paren;
                } else {
                    // Parenthesized receiver like `(user as Admin).` or `(state as? Success).`
                    let inner = before[open + 1..pos - 1].trim();
                    if let Some(cast_ty) = extract_kotlin_cast_type(inner) {
                        rev_segments.push(format!("(as:{cast_ty})"));
                    } else if let Some((_, rhs)) = split_top_level_elvis(inner) {
                        // `(a ?: b).` : the receiver is the Elvis right-hand side expression (#349).
                        let rhs_chain = scan_qualifier_chain_backward_masked(rhs, rhs.len(), mask);
                        for seg in rhs_chain.into_iter().rev() {
                            rev_segments.push(seg);
                        }
                    }
                    break;
                }
            } else {
                break;
            }
        }
        // Skip balanced indexing `[...]`
        while pos > 0 && bytes[pos - 1] == b']' {
            if let Some(open) = find_matching_open_backward_masked(bytes, pos - 1, b'[', b']', mask)
            {
                pos = open;
                while pos > 0 && bytes[pos - 1].is_ascii_whitespace() {
                    pos -= 1;
                }
            } else {
                break;
            }
        }
        // Check `super<Type>` or generic type args `Foo<Int>`
        let mut super_angle: Option<String> = None;
        if pos > 0 && bytes[pos - 1] == b'>' {
            if let Some(open) = find_matching_open_backward_masked(bytes, pos - 1, b'<', b'>', mask)
            {
                let inner = before[open + 1..pos - 1].trim().to_string();
                let mut before_lt = open;
                while before_lt > 0 && bytes[before_lt - 1].is_ascii_whitespace() {
                    before_lt -= 1;
                }
                if before_lt >= 5
                    && before.get(before_lt - 5..before_lt) == Some("super")
                    && (before_lt == 5 || !is_ident_byte(bytes[before_lt - 6]))
                {
                    super_angle = Some(format!("super<{inner}>"));
                    pos = before_lt - 5;
                } else {
                    pos = before_lt;
                }
            } else {
                break;
            }
        }

        if let Some(sa) = super_angle {
            rev_segments.push(sa);
            break;
        }

        // Read identifier (or `this@Label`)
        let seg_end = pos;
        while pos > 0 && is_ident_byte(bytes[pos - 1]) {
            pos -= 1;
        }
        if pos == seg_end {
            break;
        }
        let mut seg = before[pos..seg_end].to_string();
        if pos >= 5 && bytes[pos - 1] == b'@' && pos >= 5 {
            let at_pos = pos - 1;
            if at_pos >= 4
                && before.get(at_pos - 4..at_pos) == Some("this")
                && (at_pos == 4 || !is_ident_byte(bytes[at_pos - 5]))
            {
                seg = format!("this@{seg}");
                rev_segments.push(seg);
                break;
            }
        }

        // Tag constructor/type calls (`Request.Builder()`, `User()`, `new Request.Builder()`)
        // with `"()"` so `infer_chain_type_ex` produces an instance rather than a static type ref!
        if had_call_parens
            && seg.chars().next().map_or(false, |c| c.is_ascii_uppercase())
            && !seg.ends_with("()")
        {
            seg.push_str("()");
        }
        // `Foo::class`, `List<String>::class`, `Outer.Inner::class` -> synthetic KClass receiver.
        if seg == "class" && pos >= 2 && bytes[pos - 1] == b':' && bytes[pos - 2] == b':' {
            rev_segments.push("(kclass)".to_string());
            pos -= 2;
            while pos > 0 && bytes[pos - 1].is_ascii_whitespace() {
                pos -= 1;
            }
            let mut angle_depth = 0i32;
            while pos > 0 {
                let c = bytes[pos - 1];
                if c == b'>' {
                    angle_depth += 1;
                    pos -= 1;
                } else if c == b'<' {
                    angle_depth -= 1;
                    pos -= 1;
                } else if angle_depth > 0 && (c.is_ascii_whitespace() || c == b',') {
                    pos -= 1;
                } else if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'?' | b'@') {
                    pos -= 1;
                } else {
                    break;
                }
            }
            continue;
        }
        rev_segments.push(seg);

        // Check if preceded by `.` or `?.` to continue the chain
        let mut prev = pos;
        while prev > 0 && bytes[prev - 1].is_ascii_whitespace() {
            prev -= 1;
        }
        if prev > 0 && bytes[prev - 1] == b'.' {
            pos = if prev >= 2 && bytes[prev - 2] == b'?' {
                prev - 2
            } else {
                prev - 1
            };
            continue;
        }
        break;
    }

    rev_segments.reverse();
    rev_segments
}

/// Split `expr` at its last top-level Elvis operator `?:` (`a ?: b ?: c` -> (`a ?: b`, `c`)).
/// Used to treat `(a ?: b).` as a receiver rooted at the fallback expression (#349).
fn split_top_level_elvis(expr: &str) -> Option<(&str, &str)> {
    let bytes = expr.as_bytes();
    let mut depth = 0i32;
    let mut last = None;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'?' if depth == 0 && bytes.get(i + 1) == Some(&b':') => {
                last = Some(i);
                i += 1;
            }
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    last.map(|i| (&expr[..i], expr[i + 2..].trim_start()))
}

fn find_matching_open_backward(
    bytes: &[u8],
    close_pos: usize,
    open: u8,
    close: u8,
) -> Option<usize> {
    find_matching_open_backward_masked(bytes, close_pos, open, close, None)
}

/// [`find_matching_open_backward`] reusing a code mask aligned with `bytes` (computed once per
/// request by the caller). `None` falls back to building the mask for this slice.
fn find_matching_open_backward_masked(
    bytes: &[u8],
    close_pos: usize,
    open: u8,
    close: u8,
    mask: Option<&[bool]>,
) -> Option<usize> {
    if bytes.is_empty() || close_pos >= bytes.len() {
        return None;
    }
    // Ignore brackets that live inside strings, char literals or comments.
    let slice = &bytes[..=close_pos];
    let owned;
    let mask = match mask {
        Some(m) if m.len() > close_pos => Some(&m[..=close_pos]),
        _ => {
            owned = optional_code_mask(slice);
            owned.as_deref()
        }
    };
    let mut depth = 0i32;
    let mut i = close_pos;
    loop {
        if mask.map_or(true, |m| m[i]) {
            if bytes[i] == close {
                depth += 1;
            } else if bytes[i] == open {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

/// Detect whether cursor is in a Kotlin named-argument position: `callee(foo = 1, pre<cursor>)`
#[cfg(test)]
fn detect_call_arg_context(before: &str, prefix_start: usize) -> Option<CallArgContext> {
    detect_call_arg_context_masked(before, prefix_start, None)
}

/// True when the identifier under the caret is an argument name (`callee(na|me = ...)`):
/// after the rest of the identifier and any whitespace comes a single `=`.
fn in_named_arg_name_slot(text: &str, cursor_byte: u32) -> bool {
    let bytes = text.as_bytes();
    let mut i = (cursor_byte as usize).min(bytes.len());
    while i < bytes.len() && is_ident_byte(bytes[i]) {
        i += 1;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b'=') {
        return false;
    }
    // Exclude `==`, `=>` and compound assignments (`+=`, `-=`, ...), which can follow an
    // identifier in an expression but never name an argument.
    if matches!(bytes.get(i + 1), Some(b'=') | Some(b'>')) {
        return false;
    }
    !matches!(
        i.checked_sub(1).map(|p| bytes[p]),
        Some(b'+' | b'-' | b'*' | b'/' | b'%' | b'!' | b'<' | b'>' | b'&' | b'|' | b'^')
    )
}

/// [`detect_call_arg_context`] reusing a code mask aligned with `before` (#346).
fn detect_call_arg_context_masked(
    before: &str,
    prefix_start: usize,
    mask: Option<&[bool]>,
) -> Option<CallArgContext> {
    let bytes = before.as_bytes();
    let limit = prefix_start.min(bytes.len());
    let owned;
    let mask = match mask {
        Some(m) if m.len() >= limit => Some(&m[..limit]),
        _ => {
            owned = optional_code_mask(&bytes[..limit]);
            owned.as_deref()
        }
    };
    let mut depth_paren = 0i32;
    let mut depth_brace = 0i32;
    let mut depth_bracket = 0i32;
    let mut i = prefix_start;
    let mut seen_eq_in_cur_arg = false;
    let mut cur_arg_has_other_tokens = false;

    while i > 0 {
        i -= 1;
        if !mask.map_or(true, |m| m[i]) {
            continue;
        }
        let b = bytes[i];
        match b {
            b')' => depth_paren += 1,
            b'}' => depth_brace += 1,
            b']' => depth_bracket += 1,
            b'{' => {
                if depth_brace == 0 {
                    return None;
                }
                depth_brace -= 1;
            }
            b'[' => {
                if depth_bracket == 0 {
                    return None;
                }
                depth_bracket -= 1;
            }
            b'(' => {
                if depth_paren == 0 && depth_brace == 0 && depth_bracket == 0 {
                    if seen_eq_in_cur_arg || cur_arg_has_other_tokens {
                        return None;
                    }
                    let callee_chain = scan_qualifier_chain_backward_masked(before, i, mask);
                    if callee_chain.is_empty() {
                        return None;
                    }
                    // Reject control-flow keywords `if (`, `while (`, `for (`, `when (`, `catch (`
                    let last = callee_chain.last().map(|s| s.as_str()).unwrap_or("");
                    if matches!(
                        last,
                        "if" | "while" | "for" | "when" | "catch" | "fun" | "class"
                    ) {
                        return None;
                    }
                    return Some(build_call_arg_context(
                        callee_chain,
                        &before[i + 1..prefix_start],
                        mask.map(|m| &m[i + 1..prefix_start]),
                    ));
                }
                depth_paren -= 1;
            }
            b',' if depth_paren == 0 && depth_brace == 0 && depth_bracket == 0 => {
                if seen_eq_in_cur_arg || cur_arg_has_other_tokens {
                    return None;
                }
                // Keep scanning backward to find the enclosing `(`
                while i > 0 {
                    i -= 1;
                    if !mask.map_or(true, |m| m[i]) {
                        continue;
                    }
                    match bytes[i] {
                        b')' => depth_paren += 1,
                        b'}' => depth_brace += 1,
                        b']' => depth_bracket += 1,
                        b'{' => {
                            if depth_brace == 0 {
                                return None;
                            }
                            depth_brace -= 1;
                        }
                        b'[' => {
                            if depth_bracket == 0 {
                                return None;
                            }
                            depth_bracket -= 1;
                        }
                        b'(' => {
                            if depth_paren == 0 && depth_brace == 0 && depth_bracket == 0 {
                                let callee_chain =
                                    scan_qualifier_chain_backward_masked(before, i, mask);
                                if callee_chain.is_empty() {
                                    return None;
                                }
                                let last = callee_chain.last().map(|s| s.as_str()).unwrap_or("");
                                if matches!(
                                    last,
                                    "if" | "while" | "for" | "when" | "catch" | "fun" | "class"
                                ) {
                                    return None;
                                }
                                return Some(build_call_arg_context(
                                    callee_chain,
                                    &before[i + 1..prefix_start],
                                    mask.map(|m| &m[i + 1..prefix_start]),
                                ));
                            }
                            depth_paren -= 1;
                        }
                        _ => {}
                    }
                }
                return None;
            }
            b'=' if depth_paren == 0 && depth_brace == 0 && depth_bracket == 0 => {
                seen_eq_in_cur_arg = true;
            }
            b';' if depth_paren == 0 && depth_brace == 0 && depth_bracket == 0 => return None,
            _ if depth_paren == 0
                && depth_brace == 0
                && depth_bracket == 0
                && !b.is_ascii_whitespace() =>
            {
                cur_arg_has_other_tokens = true;
            }
            _ => {}
        }
    }
    None
}

fn build_call_arg_context(
    callee_chain: Vec<String>,
    args_slice: &str,
    mask: Option<&[bool]>,
) -> CallArgContext {
    let arg_segments = extract_arg_segments_masked(args_slice, mask);
    let used_named_args = arg_segments.iter().flatten().cloned().collect();
    CallArgContext {
        callee_chain,
        used_named_args,
        arg_segments,
    }
}

/// Classify each top-level argument before the cursor as named (`Some(name)`) or
/// positional (`None`). Commas inside strings, comments, brackets, parens or braces are ignored.
#[cfg(test)]
fn extract_arg_segments(args_slice: &str) -> Vec<Option<String>> {
    extract_arg_segments_masked(args_slice, None)
}

/// [`extract_arg_segments`] reusing a code mask aligned with `args_slice` (#346).
fn extract_arg_segments_masked(args_slice: &str, mask: Option<&[bool]>) -> Vec<Option<String>> {
    extract_arg_segments_impl(args_slice, mask, false)
}

/// Like [`extract_arg_segments_masked`], but commas inside generic type arguments
/// (`Map<String, Int>`) do not split arguments (#387).
fn extract_arg_segments_angle_aware(
    args_slice: &str,
    mask: Option<&[bool]>,
) -> Vec<Option<String>> {
    extract_arg_segments_impl(args_slice, mask, true)
}

fn extract_arg_segments_impl(
    args_slice: &str,
    mask: Option<&[bool]>,
    track_angles: bool,
) -> Vec<Option<String>> {
    let mut segments = Vec::new();
    let mut depth_p = 0i32;
    let mut depth_b = 0i32;
    let mut depth_k = 0i32;
    let mut depth_a = 0i32;
    let mut seg_start = 0usize;
    let bytes = args_slice.as_bytes();
    let owned;
    let mask = match mask {
        Some(m) if m.len() >= bytes.len() => Some(&m[..bytes.len()]),
        _ => {
            owned = optional_code_mask(bytes);
            owned.as_deref()
        }
    };
    for (i, &b) in bytes.iter().enumerate() {
        if !mask.map_or(true, |m| m[i]) {
            continue;
        }
        match b {
            b'(' => depth_p += 1,
            b')' => depth_p -= 1,
            b'{' => depth_b += 1,
            b'}' => depth_b -= 1,
            b'[' => depth_k += 1,
            b']' => depth_k -= 1,
            b'<' if track_angles => {
                // `<=` is a comparison, not a type-argument opener.
                if bytes.get(i + 1) != Some(&b'=') {
                    depth_a += 1;
                }
            }
            b'>' if track_angles => {
                // `->` is a function arrow, not a closing angle bracket.
                let prev = i.checked_sub(1).map(|p| bytes[p]).unwrap_or(0);
                if prev != b'-' && depth_a > 0 {
                    depth_a -= 1;
                }
            }
            b',' if depth_p == 0 && depth_b == 0 && depth_k == 0 && depth_a == 0 => {
                push_arg_segment(
                    &mut segments,
                    &args_slice[seg_start..i],
                    mask.map(|m| &m[seg_start..i]),
                );
                seg_start = i + 1;
            }
            _ => {}
        }
    }
    push_arg_segment(
        &mut segments,
        &args_slice[seg_start..],
        mask.map(|m| &m[seg_start..]),
    );
    segments
}

fn push_arg_segment(segments: &mut Vec<Option<String>>, segment: &str, mask: Option<&[bool]>) {
    if let Some(name) = named_arg_name_masked(segment, mask) {
        segments.push(Some(name));
    } else if !segment.trim().is_empty() {
        segments.push(None);
    }
}

/// `name = expr` at the top level of `segment`, excluding `==`, `!=`, `<=`, `>=`, `+=`, ...
fn named_arg_name_masked(segment: &str, mask: Option<&[bool]>) -> Option<String> {
    let bytes = segment.as_bytes();
    let owned;
    let mask = match mask {
        Some(m) if m.len() >= bytes.len() => Some(&m[..bytes.len()]),
        _ => {
            owned = optional_code_mask(bytes);
            owned.as_deref()
        }
    };
    let mut depth_p = 0i32;
    let mut depth_b = 0i32;
    let mut depth_k = 0i32;
    for (i, &b) in bytes.iter().enumerate() {
        if !mask.map_or(true, |m| m[i]) {
            continue;
        }
        match b {
            b'(' => depth_p += 1,
            b')' => depth_p -= 1,
            b'{' => depth_b += 1,
            b'}' => depth_b -= 1,
            b'[' => depth_k += 1,
            b']' => depth_k -= 1,
            b'=' if depth_p == 0 && depth_b == 0 && depth_k == 0 => {
                let prev = i.checked_sub(1).map(|p| bytes[p]).unwrap_or(0);
                let next = bytes.get(i + 1).copied().unwrap_or(0);
                if matches!(prev, b'=' | b'!' | b'<' | b'>' | b'+' | b'-' | b'*' | b'/' | b'%')
                    || next == b'='
                {
                    continue;
                }
                let lhs = segment[..i].trim();
                if !lhs.is_empty() && lhs.bytes().all(is_ident_byte) {
                    return Some(lhs.to_string());
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
fn extract_used_named_args(args_slice: &str) -> FxHashSet<String> {
    extract_arg_segments(args_slice)
        .into_iter()
        .flatten()
        .collect()
}

/// Rank how well `candidate` matches `query`:
/// 0 = exact match, 1 = case-sensitive prefix, 2 = case-insensitive prefix,
/// 3 = camelCase / word-boundary match, 4 = substring match (when query.len() >= 2).
/// Among constants, a name already written earlier on the same line is the operand that is
/// already there, not the one being typed: demote it. Other kinds keep their existing order.
fn constant_line_recency(
    a: &CompletionCandidate,
    b: &CompletionCandidate,
    a_in_line: &bool,
    b_in_line: &bool,
) -> std::cmp::Ordering {
    // A single scalar key keeps the comparator a total preorder: comparing only
    // constant/constant pairs returned Equal for every mixed pair, which is not transitive
    // and made `sort_by` panic. A constant already used on the line sorts last; everything
    // else shares key 0.
    let key = |c: &CompletionCandidate, in_line: &bool| -> u8 {
        u8::from(c.kind == CompletionKind::Constant && *in_line)
    };
    key(a, a_in_line).cmp(&key(b, b_in_line))
}

fn match_score(candidate: &str, query: &str, query_lower: &str) -> Option<u8> {
    if query.is_empty() {
        return Some(0);
    }
    if candidate == query {
        return Some(0);
    }
    if candidate.starts_with(query) {
        return Some(1);
    }
    let cand_lower = candidate.to_lowercase();
    if cand_lower.starts_with(query_lower) {
        return Some(2);
    }
    if query.len() < 2 {
        return None;
    }
    if camel_case_match(candidate, query) {
        return Some(3);
    }
    if cand_lower.contains(query_lower) {
        return Some(4);
    }
    None
}

fn camel_case_match(candidate: &str, query: &str) -> bool {
    let cb = candidate.as_bytes();
    let qb = query.as_bytes();
    if qb.is_empty() || qb.len() > cb.len() {
        return false;
    }

    // 1. Prefix starting at any camelCase or underscore word boundary (e.g. `pad` -> `contentPadding`)
    for i in 1..cb.len() {
        let is_boundary = cb[i].is_ascii_uppercase() || cb[i - 1] == b'_';
        if is_boundary && cb.len() - i >= qb.len() && cb[i..i + qb.len()].eq_ignore_ascii_case(qb) {
            return true;
        }
    }

    // 2. CamelCase subsequence starting from the first character (e.g. `NiaBtn` -> `NiaIconToggleButton`,
    // `NFUS` -> `NewsFeedUiState`).
    if !cb[0].eq_ignore_ascii_case(&qb[0]) {
        return false;
    }
    let mut ci = 1usize;
    for &qch in &qb[1..] {
        if qch.is_ascii_uppercase() {
            // Must jump to an uppercase or post-underscore boundary matching `qch`
            let mut found = false;
            while ci < cb.len() {
                let is_boundary = cb[ci].is_ascii_uppercase() || cb[ci - 1] == b'_';
                if is_boundary && cb[ci].eq_ignore_ascii_case(&qch) {
                    ci += 1;
                    found = true;
                    break;
                }
                ci += 1;
            }
            if !found {
                return false;
            }
        } else {
            // Lowercase query char: match sequentially in current word or jump to a word boundary
            let mut found = false;
            let start_ci = ci;
            // First try next char in same word
            if ci < cb.len() && cb[ci].eq_ignore_ascii_case(&qch) {
                ci += 1;
                found = true;
            } else {
                // Scan forward within same word (lowercase chars) or next boundary
                while ci < cb.len() {
                    let is_boundary = cb[ci].is_ascii_uppercase() || cb[ci - 1] == b'_';
                    if cb[ci].eq_ignore_ascii_case(&qch)
                        && (is_boundary || !cb[start_ci..ci].iter().any(|b| b.is_ascii_uppercase()))
                    {
                        ci += 1;
                        found = true;
                        break;
                    }
                    ci += 1;
                }
            }
            if !found {
                return false;
            }
        }
    }
    true
}

fn matches_prefix(candidate: &str, prefix_lower: &str) -> bool {
    if prefix_lower.is_empty() {
        return true;
    }
    match_score(candidate, prefix_lower, prefix_lower).is_some()
}

fn matches_query(candidate: &str, query: &str, query_lower: &str) -> bool {
    match_score(candidate, query, query_lower).is_some()
}

/// Allocation-free equivalent of `matches_query` for the common ASCII case.
fn matches_query_fast(candidate: &str, query: &str, query_lower: &str) -> bool {
    if query.is_empty() || candidate == query || candidate.starts_with(query) {
        return true;
    }
    if candidate.is_ascii() {
        let cb = candidate.as_bytes();
        let qb = query_lower.as_bytes();
        if cb.len() >= qb.len() && cb[..qb.len()].eq_ignore_ascii_case(qb) {
            return true;
        }
    } else if candidate.to_lowercase().starts_with(query_lower) {
        return true;
    }
    if query.len() < 2 {
        return false;
    }
    camel_case_match(candidate, query) || name_contains_lower(candidate, query_lower)
}

/// Case-insensitive substring test against an already-lowercased needle.
/// ASCII names (the overwhelming majority) take an allocation-free fast path;
/// non-ASCII names fall back to the same Unicode lowering used by `match_score`.
fn name_contains_lower(candidate: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if candidate.is_ascii() {
        let hb = candidate.as_bytes();
        let nb = needle_lower.as_bytes();
        if nb.len() > hb.len() {
            return false;
        }
        hb.windows(nb.len())
            .any(|w| w.iter().zip(nb).all(|(a, b)| a.to_ascii_lowercase() == *b))
    } else {
        candidate.to_lowercase().contains(needle_lower)
    }
}

/// Iterate workspace declarations whose simple name matches `query` without walking
/// every declaration. The sorted lowercased-name index covers case-insensitive prefix
/// matches; adjacent-bigram postings cover substring and camel-word-boundary matches;
/// and character postings bound camelCase subsequence matching. Candidates from
/// those sources are verified with the exact matching predicates.
/// Intersect sorted DeclId posting lists by walking the smallest one and
/// advancing monotonic cursors in the others (O(sum of lengths), not
/// O(driver * log n) binary searches).
fn intersect_sorted_postings(
    postings: &[&Vec<DeclId>],
    driver: usize,
    mut f: impl FnMut(DeclId),
) {
    let mut pos = vec![0usize; postings.len()];
    'driver: for &did in postings[driver] {
        for (i, p) in postings.iter().enumerate() {
            if i == driver {
                continue;
            }
            let pi = &mut pos[i];
            while *pi < p.len() && p[*pi] < did {
                *pi += 1;
            }
            if *pi >= p.len() {
                break 'driver;
            }
            if p[*pi] != did {
                continue 'driver;
            }
        }
        f(did);
    }
}

fn for_each_matching_decl(
    idx: &WorkspaceIndex,
    query: &str,
    query_lower: &str,
    mut f: impl FnMut(DeclId),
) {
    use std::ops::Bound;

    let ci = &idx.completion_index;
    let mut emitted: FxHashSet<DeclId> = FxHashSet::default();
    // 1. Case-insensitive prefix range: every entry matches by construction.
    for (name, decls) in ci.names.range::<str, _>((
        Bound::Included(query_lower),
        Bound::Unbounded,
    )) {
        if !name.starts_with(query_lower) {
            break;
        }
        for &did in decls {
            if emitted.insert(did) {
                f(did);
            }
        }
    }
    if query_lower.len() < 2 {
        return;
    }

    // 2. Adjacent-bigram intersection: a superset of every substring (and therefore
    // every camel-word-boundary) match, verified exactly below.
    let bytes = query_lower.as_bytes();
    let mut postings: Vec<&Vec<DeclId>> = Vec::with_capacity(bytes.len() - 1);
    let mut missing = false;
    for w in bytes.windows(2) {
        match ci.name_bigrams.get(&[w[0], w[1]]) {
            Some(p) => postings.push(p),
            None => {
                missing = true;
                break;
            }
        }
    }
    if !missing && !postings.is_empty() {
        let smallest_i = postings
            .iter()
            .enumerate()
            .min_by_key(|(_, p)| p.len())
            .map(|(i, _)| i)
            .unwrap();
        intersect_sorted_postings(&postings, smallest_i, |did| {
            if emitted.contains(&did) {
                return;
            }
            let d = idx.decl(did);
            if name_contains_lower(&d.name, query_lower) {
                emitted.insert(did);
                f(did);
            }
        });
    }
    // 3. CamelCase subsequence matches: every query byte must occur in the name,
    // then the exact subsequence predicate is verified on the smallest posting.
    let first = bytes[0];
    let mut char_postings: Vec<&Vec<DeclId>> = Vec::with_capacity(bytes.len());
    let mut missing_char = false;
    for &ch in bytes {
        match ci.name_chars.get(&ch) {
            Some(p) => char_postings.push(p),
            None => {
                missing_char = true;
                break;
            }
        }
    }
    if !missing_char && !char_postings.is_empty() {
        let smallest_i = char_postings
            .iter()
            .enumerate()
            .min_by_key(|(_, p)| p.len())
            .map(|(i, _)| i)
            .unwrap();
        intersect_sorted_postings(&char_postings, smallest_i, |did| {
            if emitted.contains(&did) {
                return;
            }
            let d = idx.decl(did);
            if d.name
                .as_bytes()
                .first()
                .map(|b| b.eq_ignore_ascii_case(&first))
                .unwrap_or(false)
                && camel_case_match(&d.name, query)
            {
                emitted.insert(did);
                f(did);
            }
        });
    }
}

/// Package-scoped variant of [`for_each_matching_decl`]. Iterates only that
/// package's names (from `pkg_to_decls`), preserving top-level declaration
/// semantics without touching the global declaration map.
fn for_each_pkg_matching_decl(
    idx: &WorkspaceIndex,
    pkg: &str,
    query: &str,
    query_lower: &str,
    mut f: impl FnMut(DeclId),
) {
    let Some(names) = idx.completion_index.pkg_names.get(pkg) else {
        return;
    };
    for decls in names.values() {
        for &did in decls {
            if matches_query_fast(&idx.decl(did).name, query, query_lower) {
                f(did);
            }
        }
    }
}

/// Emit `CompletionKind::Module` candidates for the direct sub-packages of `pkg` whose next
/// segment matches `prefix` (#516). Workspace packages are derived from the `pkg_to_decls`
/// keys (a declaration in `a.b.c` implies the sub-packages `a.b` and `a.b.c`), binary
/// packages from the prebuilt `BinaryIndex` sub-package map; neither needs a new scan.
fn collect_subpackage_candidates(
    idx: &WorkspaceIndex,
    pkg: &str,
    prefix: &str,
    prefix_lower: &str,
    out: &mut CandidateCollector,
) {
    if prefix.is_empty() {
        return;
    }
    let mut seen: FxHashSet<String> = FxHashSet::default();
    let mut emit = |label: &str, out: &mut CandidateCollector| {
        if !seen.insert(label.to_string()) {
            return;
        }
        // #522: only a same-label candidate that inserts the same bare segment shadows the
        // package. A `Module`, or a type/object/property (`object compose`, `val compose`),
        // inserts `compose` and is the more specific answer; a callable inserts `compose()`
        // (or a snippet) and is a different completion, so it must not hide the package.
        if out
            .items
            .iter()
            .any(|i| i.label == label && i.insert_text.is_none())
        {
            return;
        }
        out.push(CompletionCandidate {
            label: label.to_string(),
            kind: CompletionKind::Module,
            detail: Some(if pkg.is_empty() {
                label.to_string()
            } else {
                format!("{pkg}.{label}")
            }),
            documentation: None,
            sort_priority: 1,
            is_local: false,
            is_extension: false,
            insert_text: None,
            is_snippet: false,
            is_deprecated: false,
            auto_import: None,
        });
    };
    for decl_pkg in idx.pkg_to_decls.keys().map(|(p, _)| p.as_str()) {
        let rest = if pkg.is_empty() {
            decl_pkg
        } else if let Some(rest) = decl_pkg
            .strip_prefix(pkg)
            .and_then(|rest| rest.strip_prefix('.'))
        {
            rest
        } else {
            continue;
        };
        let Some(seg) = rest.split('.').next().filter(|s| !s.is_empty()) else {
            continue;
        };
        if matches_query(seg, prefix, prefix_lower) {
            emit(seg, out);
        }
    }
    for next_pkg in idx.binary.lookup_subpackages(pkg) {
        if matches_query(next_pkg, prefix, prefix_lower) {
            emit(next_pkg, out);
        }
    }
}

/// Extension-only variant of [`for_each_matching_decl`].
fn for_each_extension_matching_decl(
    idx: &WorkspaceIndex,
    query: &str,
    query_lower: &str,
    recv_names: &[String],
    mut f: impl FnMut(DeclId),
) {
    if query_lower.is_empty() {
        // Empty prefix: only extensions that can possibly bind to this receiver. The
        // postings are merged in the exact order the old full `extensions` scan used
        // (lowercased extension name, then DeclId) so user-visible ranking is unchanged.
        let ci = &idx.completion_index;
        let mut hits: Vec<(Box<str>, DeclId)> = Vec::new();
        {
            let mut seen: FxHashSet<DeclId> = FxHashSet::default();
            let mut push = |did: DeclId| {
                if seen.insert(did) {
                    hits.push((idx.decl(did).name.to_lowercase().into_boxed_str(), did));
                }
            };
            for rn in recv_names {
                let key = rn.to_lowercase();
                if let Some(decls) = ci.extensions_by_receiver.get(key.as_str()) {
                    for &did in decls {
                        push(did);
                    }
                }
            }
            for &did in &ci.generic_extensions {
                push(did);
            }
        }
        hits.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (_, did) in hits {
            note_completion_index_visit(2);
            f(did);
        }
        return;
    }
    for_each_matching_decl(idx, query, query_lower, |did| {
        if idx.decl(did).modifiers.is_extension {
            f(did);
        }
    });
}

/// Extract target type from a Kotlin parenthesized cast expression such as `x as NewsFeedUiState.Success`
/// or `x as? MyClass<Foo>`.
fn extract_kotlin_cast_type(inner: &str) -> Option<String> {
    let idx = inner
        .rfind(" as? ")
        .map(|i| (i, 5))
        .or_else(|| inner.rfind(" as ").map(|i| (i, 4)))?;
    let rhs = inner[idx.0 + idx.1..].trim();
    if rhs.is_empty() {
        return None;
    }
    // Validate it looks like a type expression (starts with uppercase or FQN)
    if rhs.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'.' | b'<' | b'>' | b',' | b' ' | b'?' | b'*')
    }) {
        Some(rhs.to_string())
    } else {
        None
    }
}

/// Extract the leading camelCase word of `query` (e.g. `NiaBtn` -> `nia`, `LazyCol` -> `lazy`)
/// for fast O(log N) binary prefix fallback when a camelCase query misses direct prefix lookup.
fn first_camel_word_lower(query: &str) -> Option<String> {
    let bytes = query.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let split_idx = bytes[1..]
        .iter()
        .position(|b| b.is_ascii_uppercase())
        .map(|p| p + 1)?;
    if split_idx >= 2 {
        Some(query[..split_idx].to_lowercase())
    } else {
        None
    }
}

fn decl_to_completion_kind(kind: DeclKind, has_parent: bool, is_extension: bool) -> CompletionKind {
    match kind {
        DeclKind::Class
        | DeclKind::Object
        | DeclKind::CompanionObject
        | DeclKind::TypeAlias
        | DeclKind::AnnotationClass => CompletionKind::Class,
        DeclKind::Interface => CompletionKind::Interface,
        DeclKind::EnumClass => CompletionKind::Enum,
        DeclKind::EnumEntry => CompletionKind::EnumMember,
        DeclKind::Function | DeclKind::Constructor => {
            if has_parent && !is_extension {
                CompletionKind::Method
            } else {
                CompletionKind::Function
            }
        }
        DeclKind::Property => CompletionKind::Property,
        DeclKind::Field => CompletionKind::Field,
    }
}

fn is_trailing_lambda_workspace_fn(d: &DeclSummary) -> bool {
    if d.kind != DeclKind::Function || d.params.is_empty() {
        return false;
    }
    let last = d.params.last().unwrap();
    let last_is_lambda = last.type_ref.as_deref().map_or(false, |t| t.contains("->"));
    if !last_is_lambda {
        return false;
    }
    d.params[..d.params.len() - 1].iter().all(|p| p.has_default)
}

fn is_trailing_lambda_binary_fn(m: &BinaryMember) -> bool {
    if !m.is_method() {
        return false;
    }
    let ptypes = m.param_types();
    if matches!(
        &*m.name,
        "let"
            | "apply"
            | "also"
            | "run"
            | "takeIf"
            | "takeUnless"
            | "forEach"
            | "forEachIndexed"
            | "map"
            | "mapNotNull"
            | "flatMap"
            | "filter"
            | "filterNot"
            | "any"
            | "all"
            | "none"
            | "find"
            | "sortedBy"
            | "groupBy"
            | "associateBy"
            | "buildList"
            | "buildSet"
            | "buildMap"
            | "with"
            | "repeat"
    ) && ptypes.len() <= 1
    {
        return true;
    }
    if ptypes.is_empty() {
        return false;
    }
    let last = ptypes.last().unwrap();
    let last_is_lambda =
        last.contains("->") || last.contains("kotlin.Function") || last.contains("SuspendFunction");
    if !last_is_lambda {
        return false;
    }
    if ptypes.len() == 1 {
        return true;
    }
    (0..ptypes.len() - 1).all(|i| m.param_has_default(i))
}

fn make_workspace_decl_candidate(
    d: &DeclSummary,
    priority: u8,
    auto_import: Option<AutoImportEdit>,
    is_callable_ref: bool,
    lang: SourceLanguage,
) -> CompletionCandidate {
    let kind = decl_to_completion_kind(d.kind, d.parent_idx.is_some(), d.modifiers.is_extension);
    let detail = Some(format_decl_signature_for_lang(d, lang));
    let (insert_text, is_snippet) = if !is_callable_ref && d.kind == DeclKind::Function {
        if d.params.is_empty() {
            (Some(format!("{}()", d.name)), false)
        } else if is_trailing_lambda_workspace_fn(d) {
            (Some(format!("{} {{ $0 }}", d.name)), true)
        } else {
            (Some(format!("{}($0)", d.name)), true)
        }
    } else {
        (None, false)
    };
    CompletionCandidate {
        label: d.name.clone(),
        kind,
        detail,
        documentation: d.doc.as_deref().map(crate::hover::format_kdoc_markdown),
        sort_priority: u16::from(priority),
        is_local: false,
        is_extension: false,
        insert_text,
        is_snippet,
        is_deprecated: d.modifiers.is_deprecated,
        auto_import,
    }
}

fn make_binary_member_candidate(
    cls: &BinaryClass,
    m: &BinaryMember,
    priority: u8,
    auto_import: Option<AutoImportEdit>,
    is_callable_ref: bool,
) -> CompletionCandidate {
    let kind = if !m.is_method() {
        if m.is_enum_entry() {
            CompletionKind::EnumMember
        } else if m.is_static() {
            CompletionKind::Constant
        } else {
            CompletionKind::Property
        }
    } else if cls.kind == BinaryClassKind::FileFacade || m.receiver_type.is_some() {
        CompletionKind::Function
    } else {
        CompletionKind::Method
    };
    let detail = if m.is_method() {
        let params_str = m.format_params();
        let recv_prefix = m
            .receiver_type
            .as_deref()
            .map(|r| format!("{}.", knav_binary::format_binary_type_display(r)))
            .unwrap_or_default();
        let comp = if m.is_composable() {
            "@Composable "
        } else {
            ""
        };
        let susp = if m.is_suspend() { "suspend " } else { "" };
        let ret = knav_binary::format_binary_type_display(&m.return_type);
        Some(format!(
            "{comp}{susp}fun {recv_prefix}{}({params_str}): {ret}",
            m.name
        ))
    } else {
        Some(format!(
            "val {}: {}",
            m.name,
            knav_binary::format_binary_type_display(&m.return_type)
        ))
    };
    let (insert_text, is_snippet) = if !is_callable_ref && m.is_method() {
        if is_trailing_lambda_binary_fn(m) {
            (Some(format!("{} {{ $0 }}", m.name)), true)
        } else if m.param_types().is_empty() {
            (Some(format!("{}()", m.name)), false)
        } else {
            (Some(format!("{}($0)", m.name)), true)
        }
    } else {
        (None, false)
    };
    CompletionCandidate {
        label: m.name.to_string(),
        kind,
        detail,
        documentation: Some(format!("Declared in `{}`", cls.fqn)),
        sort_priority: u16::from(priority),
        is_local: false,
        is_extension: false,
        insert_text,
        is_snippet,
        is_deprecated: m.is_deprecated(),
        auto_import,
    }
}

/// #416: an import alias renames the binding, so the candidate must both show and insert the
/// alias (`import a.b.foo as bar` -> accepting `bar` inserts `bar()`, never `foo()`).
fn apply_import_alias(mut cand: CompletionCandidate, alias: &str) -> CompletionCandidate {
    if let Some(insert_text) = &cand.insert_text {
        cand.insert_text = Some(insert_text.replacen(&cand.label, alias, 1));
    }
    cand.label = alias.to_string();
    cand
}

fn make_binary_class_candidate(
    cls: &BinaryClass,
    priority: u8,
    auto_import: Option<AutoImportEdit>,
) -> CompletionCandidate {
    let kind = match cls.kind {
        BinaryClassKind::Interface => CompletionKind::Interface,
        BinaryClassKind::Enum => CompletionKind::Enum,
        _ => CompletionKind::Class,
    };
    CompletionCandidate {
        label: cls.simple_name.clone(),
        kind,
        detail: Some(cls.fqn.clone()),
        documentation: None,
        sort_priority: u16::from(priority),
        is_local: false,
        is_extension: false,
        insert_text: None,
        is_snippet: false,
        is_deprecated: false,
        auto_import,
    }
}

fn complete_import(
    idx: &WorkspaceIndex,
    file_id: FileId,
    typed_path: &str,
    out: &mut CandidateCollector,
) {
    let (pkg_prefix, member_prefix) = match typed_path.rsplit_once('.') {
        Some((p, m)) => (p, m),
        None => ("", typed_path),
    };
    let member_lower = member_prefix.to_lowercase();
    let mut sub_pkgs: FxHashSet<String> = FxHashSet::default();
    // #416: never re-offer a symbol the file already imports exactly; accepting it would
    // insert a duplicate import line. A wildcard import deliberately does not suppress the
    // explicit suggestion (the user may still want the symbol pinned by name).
    let file = idx.file(file_id);
    let imported_fqns: FxHashSet<&str> = file
        .summary
        .imports
        .iter()
        .filter(|imp| !imp.is_wildcard)
        .map(|imp| imp.path.as_str())
        .collect();
    let already_imported = |fqn: &str| imported_fqns.contains(fqn);

    // 1. Workspace declarations & sub-packages (sorted FQN range, no full-map scan)
    use std::ops::Bound;
    for (fqn, decls) in idx.completion_index.fqns.range::<str, _>((
        Bound::Included(pkg_prefix),
        Bound::Unbounded,
    )) {
        if !fqn.starts_with(pkg_prefix) {
            break;
        }
        let rest = if pkg_prefix.is_empty() {
            fqn.as_ref()
        } else {
            let Some(r) = fqn
                .strip_prefix(pkg_prefix)
                .and_then(|s| s.strip_prefix('.'))
            else {
                continue;
            };
            r
        };
        if let Some((next_pkg, _)) = rest.split_once('.') {
            if matches_query(next_pkg, member_prefix, &member_lower)
                && sub_pkgs.insert(next_pkg.to_string())
            {
                out.push(CompletionCandidate {
                    label: next_pkg.to_string(),
                    kind: CompletionKind::Module,
                    detail: Some(if pkg_prefix.is_empty() {
                        next_pkg.to_string()
                    } else {
                        format!("{pkg_prefix}.{next_pkg}")
                    }),
                    documentation: None,
                    sort_priority: if pkg_prefix.is_empty() { 0 } else { 1 },
                    is_local: false,
                    is_extension: false,
                    insert_text: None,
                    is_snippet: false,
                    is_deprecated: false,
                    auto_import: None,
                });
            }
        } else if matches_query(rest, member_prefix, &member_lower)
            && !already_imported(fqn)
        {
            if let Some(&did) = decls.first() {
                if is_decl_visible_from(idx, file_id, None, did) {
                    let d = idx.decl(did);
                    let prio = if pkg_prefix.is_empty() { 2 } else { 1 };
                    out.push(make_workspace_decl_candidate(d, prio, None, true, idx.file(file_id).summary.language));
                }
            }
        }
    }

    // 2. Binary classes, FileFacade members & subpackages in `pkg_prefix` via O(1) maps
    for next_pkg in idx.binary.lookup_subpackages(pkg_prefix) {
        if matches_query(next_pkg, member_prefix, &member_lower)
            && sub_pkgs.insert(next_pkg.to_string())
        {
            out.push(CompletionCandidate {
                label: next_pkg.to_string(),
                kind: CompletionKind::Module,
                detail: Some(if pkg_prefix.is_empty() {
                    next_pkg.to_string()
                } else {
                    format!("{pkg_prefix}.{next_pkg}")
                }),
                documentation: None,
                sort_priority: if pkg_prefix.is_empty() { 0 } else { 1 },
                is_local: false,
                is_extension: false,
                insert_text: None,
                is_snippet: false,
                is_deprecated: false,
                auto_import: None,
            });
        }
    }
    if !pkg_prefix.is_empty() {
        for cls in idx.binary.lookup_package_classes(pkg_prefix) {
            if matches_query(&cls.simple_name, member_prefix, &member_lower)
                && !already_imported(&cls.fqn)
            {
                out.push(make_binary_class_candidate(cls, 1, None));
            }
        }
        for (cls, m) in idx.binary.lookup_package_facade_members(pkg_prefix) {
            if matches_query(&m.name, member_prefix, &member_lower)
                && !already_imported(&format!("{}.{}", cls.package, m.name))
            {
                out.push(make_binary_member_candidate(cls, m, 2, None, true));
            }
        }
    }
}

fn try_complete_android_resource(
    idx: &WorkspaceIndex,
    file_id: FileId,
    chain: &[String],
    prefix: &str,
    out: &mut CandidateCollector,
) -> bool {
    let file = idx.file(file_id);
    let prefix_lower = prefix.to_lowercase();

    // Case 1: `R.<cursor>` or `AppR.<cursor>` (aliased `*.R`)
    let last = chain.last().map(|s| s.as_str()).unwrap_or("");
    let is_r_root = last == "R"
        || file.summary.imports.iter().any(|imp| {
            !imp.is_wildcard
                && imp.path.ends_with(".R")
                && (imp.alias.as_deref() == Some(last) || imp.path.rsplit('.').next() == Some(last))
        });
    if is_r_root {
        for kind in ResourceKind::ALL {
            let kind_name = kind.as_r_class_name();
            if matches_prefix(kind_name, &prefix_lower) {
                out.push(CompletionCandidate {
                    label: kind_name.to_string(),
                    kind: CompletionKind::Class,
                    detail: Some(format!("Android R.{kind_name}")),
                    documentation: None,
                    sort_priority: 0,
                    is_local: false,
                    is_extension: false,
                    insert_text: None,
                    is_snippet: false,
                    is_deprecated: false,
                    auto_import: None,
                });
            }
        }
        return true;
    }

    // Case 2: `R.string.<cursor>` or `com.foo.R.drawable.<cursor>` or imported `drawable.<cursor>`
    let Some(res_kind) = ResourceKind::from_r_class_name(last) else {
        return false;
    };
    let mut explicit_ns: Option<String> = None;
    let is_res_chain = if chain.len() == 1 {
        // Check `import com.foo.R.drawable`
        file.summary.imports.iter().any(|imp| {
            if imp.is_wildcard {
                return false;
            }
            let local = imp.alias.as_deref().or_else(|| imp.path.rsplit('.').next());
            if local == Some(last) {
                if let Some((ns, _)) = imp.path.rsplit_once(".R.") {
                    explicit_ns = Some(ns.to_string());
                    return true;
                }
            }
            false
        })
    } else {
        let r_seg = chain[chain.len() - 2].as_str();
        if r_seg == "R" {
            if chain.len() >= 3 {
                explicit_ns = Some(chain[..chain.len() - 2].join("."));
            }
            true
        } else {
            file.summary.imports.iter().any(|imp| {
                if imp.is_wildcard || !imp.path.ends_with(".R") {
                    return false;
                }
                let local = imp.alias.as_deref().or_else(|| imp.path.rsplit('.').next());
                if local == Some(r_seg) {
                    explicit_ns = Some(imp.path.trim_end_matches(".R").to_string());
                    return true;
                }
                false
            })
        }
    };
    if !is_res_chain {
        return false;
    }

    let preferred_mods = module_search_ranks(idx, file.module_id);
    push_android_resource_candidates(
        idx,
        res_kind,
        prefix,
        explicit_ns.as_deref(),
        &preferred_mods,
        out,
    );
    true
}

/// Module id -> distance from `from` in dependency search order, capped to the two-digit
/// completion tier. The first entry is the file's own module, so it ranks 0.
fn module_search_ranks(idx: &WorkspaceIndex, from: knav_project::ModuleId) -> FxHashMap<u32, u8> {
    idx.project
        .module_search_order(from)
        .into_iter()
        .enumerate()
        .map(|(rank, m)| (m.0, rank.min(97) as u8))
        .collect()
}

/// Push the `AndroidResourceIndex` entries of one kind matching `prefix`. Shared by the
/// Kotlin/Java `R.<kind>.<cursor>` path and the Android XML reference path so both rank and
/// filter resources identically.
fn push_android_resource_candidates(
    idx: &WorkspaceIndex,
    res_kind: ResourceKind,
    prefix: &str,
    explicit_ns: Option<&str>,
    preferred_mods: &FxHashMap<u32, u8>,
    out: &mut CandidateCollector,
) {
    let prefix_lower = prefix.to_lowercase();
    for entry in &idx.android_res.entries {
        if entry.kind != res_kind || !matches_prefix(&entry.name, &prefix_lower) {
            continue;
        }
        if let Some(ns) = explicit_ns {
            if entry.namespace.as_deref() != Some(ns) {
                continue;
            }
        }
        // Module distance, not a binary in/out: a resource in the current module must
        // outrank an identically named one from a transitive dependency.
        let prio = preferred_mods.get(&entry.module_id).copied().unwrap_or(98);
        let detail = entry
            .value_preview
            .clone()
            .or_else(|| Some(format!("R.{}.{}", res_kind.as_r_class_name(), entry.name)));
        out.push(CompletionCandidate {
            label: entry.name.clone(),
            kind: CompletionKind::Constant,
            detail,
            documentation: entry
                .namespace
                .as_ref()
                .map(|ns| format!("Android resource (`{ns}`)")),
            sort_priority: u16::from(prio),
            is_local: false,
            is_extension: false,
            insert_text: None,
            is_snippet: false,
            is_deprecated: false,
            auto_import: None,
        });
    }
}

/// Complete inside an Android XML file (`res/**/*.xml`, `AndroidManifest.xml`). XML is not
/// part of the Kotlin/Java file index, so this scans the partial token before the cursor and
/// reuses `AndroidResourceIndex` directly:
///
/// - `@<kind>/<prefix>` (`@string/app`, `@+id/hea`, `@drawable/ic`)
/// - `?attr/<prefix>` and the `?<prefix>` shorthand
/// - namespaced attribute names (`android:lay`, `app:badge`) from `Attr` entries
///
/// Framework references (`@android:...`, `?android:...`) are deliberately left alone: they
/// resolve against the Android SDK, not the workspace `R`.
pub fn complete_android_xml_at(
    idx: &WorkspaceIndex,
    path: &std::path::Path,
    text: &str,
    byte: usize,
) -> CompletionResult {
    let empty = CompletionResult {
        is_incomplete: false,
        items: Vec::new(),
    };
    if byte > text.len() || !text.is_char_boundary(byte) {
        return empty;
    }
    let bytes = text.as_bytes();
    let mut start = byte;
    while start > 0 {
        let b = bytes[start - 1];
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'_' | b'.' | b':' | b'/' | b'-' | b'*' | b'+' | b'@' | b'?'
            )
        {
            start -= 1;
        } else {
            break;
        }
    }
    let token = &text[start..byte];
    if token.is_empty() {
        return empty;
    }

    let canon = knav_index::canonicalize_best_effort(path);
    let preferred_mods = idx
        .project
        .module_for_path(&canon)
        .map(|m| module_search_ranks(idx, m))
        .unwrap_or_default();
    let mut collector = CandidateCollector::new(MAX_COMPLETION_ITEMS, String::new(), None);

    let mut handled = false;
    if let Some(sigil) = token.chars().next().filter(|c| matches!(c, '@' | '?')) {
        handled = complete_xml_reference_token(
            idx,
            sigil,
            &token[1..],
            &preferred_mods,
            &mut collector,
        );
    }
    if !handled && !in_xml_attribute_value(text, start) {
        complete_xml_attribute_name(idx, token, &preferred_mods, &mut collector);
    }
    collector.finish()
}

/// True when `pos` sits inside a quoted XML attribute value of the current tag.
fn in_xml_attribute_value(text: &str, pos: usize) -> bool {
    let tag_start = text[..pos].rfind('<').map(|i| i + 1).unwrap_or(0);
    let tag = &text[tag_start..pos];
    if tag.contains('>') {
        return false;
    }
    let mut quote: Option<u8> = None;
    for b in tag.bytes() {
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => {
                if b == b'"' || b == b'\'' {
                    quote = Some(b);
                }
            }
        }
    }
    quote.is_some()
}

fn push_android_kind_candidate(kind: ResourceKind, out: &mut CandidateCollector) {
    let kind_name = kind.as_r_class_name();
    out.push(CompletionCandidate {
        label: kind_name.to_string(),
        kind: CompletionKind::Class,
        detail: Some(format!("Android R.{kind_name}")),
        documentation: None,
        sort_priority: 0,
        is_local: false,
        is_extension: false,
        insert_text: Some(format!("{kind_name}/")),
        is_snippet: false,
        is_deprecated: false,
        auto_import: None,
    });
}

/// Returns true when the token was a resource reference (handled), so the caller does not
/// fall back to attribute-name completion.
fn complete_xml_reference_token(
    idx: &WorkspaceIndex,
    sigil: char,
    body: &str,
    preferred_mods: &FxHashMap<u32, u8>,
    out: &mut CandidateCollector,
) -> bool {
    let rest = body.strip_prefix('+').unwrap_or(body);
    let (package, rest) = match rest.split_once(':') {
        Some((pkg, rest)) => (Some(pkg), rest),
        None => (None, rest),
    };
    // Framework resources (`@android:string/ok`) live in the SDK, not the workspace index.
    if matches!(package, Some("android") | Some("*android")) {
        return true;
    }
    let (kind_prefix, name_prefix) = match rest.split_once('/') {
        Some((kind, name)) => (kind, Some(name)),
        None => (rest, None),
    };

    if sigil == '@' {
        match name_prefix {
            Some(name_prefix) => match ResourceKind::from_r_class_name(kind_prefix) {
                Some(kind) => push_android_resource_candidates(
                    idx,
                    kind,
                    name_prefix,
                    package,
                    preferred_mods,
                    out,
                ),
                // `@str/` with a mistyped kind: offer the kind names instead.
                None => {
                    let lower = kind_prefix.to_lowercase();
                    for kind in ResourceKind::ALL {
                        if matches_prefix(kind.as_r_class_name(), &lower) {
                            push_android_kind_candidate(*kind, out);
                        }
                    }
                }
            },
            None => {
                let lower = kind_prefix.to_lowercase();
                for kind in ResourceKind::ALL {
                    if matches_prefix(kind.as_r_class_name(), &lower) {
                        push_android_kind_candidate(*kind, out);
                    }
                }
            }
        }
    } else {
        // `?attr/foo`, `?foo` and `?android:attr/foo` are theme attribute references.
        match name_prefix {
            Some(name_prefix) => {
                let kind = ResourceKind::from_r_class_name(kind_prefix)
                    .unwrap_or(ResourceKind::Attr);
                push_android_resource_candidates(
                    idx,
                    kind,
                    name_prefix,
                    package,
                    preferred_mods,
                    out,
                );
            }
            None => {
                let lower = kind_prefix.to_lowercase();
                if "attr".starts_with(&lower) {
                    push_android_kind_candidate(ResourceKind::Attr, out);
                }
                push_android_resource_candidates(
                    idx,
                    ResourceKind::Attr,
                    kind_prefix,
                    package,
                    preferred_mods,
                    out,
                );
            }
        }
    }
    true
}

fn complete_xml_attribute_name(
    idx: &WorkspaceIndex,
    token: &str,
    preferred_mods: &FxHashMap<u32, u8>,
    out: &mut CandidateCollector,
) {
    let Some((ns_prefix, attr_prefix)) = token.split_once(':') else {
        return;
    };
    if ns_prefix.is_empty() || attr_prefix.contains('/') {
        return;
    }
    let is_android_ns = ns_prefix == "android";
    let attr_prefix_lower = attr_prefix.to_lowercase();
    for entry in &idx.android_res.entries {
        if entry.kind != ResourceKind::Attr {
            continue;
        }
        let name = if is_android_ns {
            let Some(rest) = entry.name.strip_prefix("android_") else {
                continue;
            };
            rest
        } else {
            if entry.name.starts_with("android_") {
                continue;
            }
            entry.name.as_str()
        };
        if !matches_prefix(name, &attr_prefix_lower) {
            continue;
        }
        let prio = preferred_mods.get(&entry.module_id).copied().unwrap_or(98);
        out.push(CompletionCandidate {
            label: name.to_string(),
            kind: CompletionKind::Property,
            detail: Some(format!("{ns_prefix}:{name}")),
            documentation: entry
                .namespace
                .as_ref()
                .map(|ns| format!("Android attribute (`{ns}`)")),
            sort_priority: u16::from(prio),
            is_local: false,
            is_extension: false,
            insert_text: None,
            is_snippet: false,
            is_deprecated: false,
            auto_import: None,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn complete_member(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    cursor_byte: u32,
    source_text_for_completion: &str,
    chain: &[String],
    prefix: &str,
    is_callable_ref: bool,
    import_anchor: &ImportAnchor,
    code_mask: Option<&[bool]>,
    out: &mut CandidateCollector,
) {
    let file = idx.file(file_id);
    let is_kotlin = file.summary.language == SourceLanguage::Kotlin;
    let prefix_lower = prefix.to_lowercase();
    // `expr.` with no prefix floods the raw cap with members before extensions are even
    // collected. Keep one page free so `padding`-style extensions are never truncated away.
    if prefix.is_empty() {
        out.reserve_for_extensions(out.max_items);
    }
    // Expected type of the enclosing initializer/call argument, used to rank members by return
    // type (`val x: Foo = factory.` promotes `makeFoo(): Foo`).
    let expected = infer_expected_type_at_cursor(
        idx,
        file_id,
        source_text_for_completion,
        cursor_byte,
        enclosing,
        code_mask,
    );

    // 0a. Parenthesized Kotlin cast receiver: `(expr as TargetType).<prefix>`
    if let Some(first) = chain.first() {
        if let Some(cast_ty) = first.strip_prefix("(as:").and_then(|s| s.strip_suffix(')')) {
            let ty = TypeExpr::parse(cast_ty);
            if chain.len() == 1 {
                collect_members_for_type(
                    idx,
                    file_id,
                    enclosing,
                    cursor_byte,
                    &ty,
                    prefix,
                    &prefix_lower,
                    false,
                    false,
                    is_callable_ref,
                    1,
                    import_anchor,
                    expected.as_ref(),
                    out,
                );
                return;
            }
        }
    }

    // 0c. `Foo::class.<prefix>` -> KClass members + kotlin.jvm reflection extensions.
    if chain.len() == 1 && chain[0] == "(kclass)" {
        if let Some(cls) = idx.binary.lookup_fqn("kotlin.reflect.KClass") {
            collect_binary_type_members(
                idx,
                &cls.fqn,
                &prefix_lower,
                true,
                false,
                false,
                is_kotlin,
                is_callable_ref,
                1,
                expected.as_ref(),
                out,
            );
            let ty = TypeExpr::parse(&cls.fqn);
            collect_extensions_for_type(
                idx,
                file_id,
                enclosing,
                cursor_byte,
                &ty,
                prefix,
                &prefix_lower,
                true,
                is_callable_ref,
                1,
                import_anchor,
                expected.as_ref(),
                out,
            );
        }
        for (name, fqn, kind) in [
            ("java", "kotlin.jvm.java", CompletionKind::Function),
            (
                "javaObjectType",
                "kotlin.jvm.javaObjectType",
                CompletionKind::Function,
            ),
            (
                "javaPrimitiveType",
                "kotlin.jvm.javaPrimitiveType",
                CompletionKind::Function,
            ),
            (
                "simpleName",
                "kotlin.reflect.KClass.simpleName",
                CompletionKind::Property,
            ),
            (
                "qualifiedName",
                "kotlin.reflect.KClass.qualifiedName",
                CompletionKind::Property,
            ),
            (
                "members",
                "kotlin.reflect.KClass.members",
                CompletionKind::Property,
            ),
            (
                "constructors",
                "kotlin.reflect.KClass.constructors",
                CompletionKind::Property,
            ),
            (
                "isData",
                "kotlin.reflect.KClass.isData",
                CompletionKind::Property,
            ),
            (
                "isAbstract",
                "kotlin.reflect.KClass.isAbstract",
                CompletionKind::Property,
            ),
            (
                "isFinal",
                "kotlin.reflect.KClass.isFinal",
                CompletionKind::Property,
            ),
            (
                "isOpen",
                "kotlin.reflect.KClass.isOpen",
                CompletionKind::Property,
            ),
            (
                "isSealed",
                "kotlin.reflect.KClass.isSealed",
                CompletionKind::Property,
            ),
            (
                "isInner",
                "kotlin.reflect.KClass.isInner",
                CompletionKind::Property,
            ),
            (
                "isCompanion",
                "kotlin.reflect.KClass.isCompanion",
                CompletionKind::Property,
            ),
            (
                "visibility",
                "kotlin.reflect.KClass.visibility",
                CompletionKind::Property,
            ),
            (
                "supertypes",
                "kotlin.reflect.KClass.supertypes",
                CompletionKind::Property,
            ),
            (
                "nestedClasses",
                "kotlin.reflect.KClass.nestedClasses",
                CompletionKind::Property,
            ),
            (
                "objectInstance",
                "kotlin.reflect.KClass.objectInstance",
                CompletionKind::Property,
            ),
            (
                "typeParameters",
                "kotlin.reflect.KClass.typeParameters",
                CompletionKind::Property,
            ),
            (
                "primaryConstructor",
                "kotlin.reflect.KClass.primaryConstructor",
                CompletionKind::Property,
            ),
        ] {
            if matches_query(name, prefix, &prefix_lower) {
                out.push(CompletionCandidate {
                    label: name.to_string(),
                    kind,
                    detail: Some(fqn.to_string()),
                    documentation: None,
                    sort_priority: 2,
                    is_local: false,
                    is_extension: false,
                    insert_text: None,
                    is_snippet: false,
                    is_deprecated: false,
                    auto_import: None,
                });
            }
        }
        return;
    }

    // 0b. Unqualified `super.<prefix>` -> all supertypes of enclosing class / enum entry
    if chain.len() == 1 && chain[0] == "super" {
        if let Some(enc) = enclosing_type_decl(idx, file_id, enclosing) {
            let enc_d = idx.decl(enc);
            if enc_d.kind == DeclKind::EnumEntry {
                if let Some(pidx) = enc_d.parent_idx {
                    collect_workspace_type_members(
                        idx,
                        file_id,
                        enclosing,
                        DeclId {
                            file: enc.file,
                            idx: pidx,
                        },
                        &prefix_lower,
                        false,
                        false,
                        is_callable_ref,
                        1,
                        expected.as_ref(),
                        out,
                    );
                }
            }
            for sup in &enc_d.supertypes {
                let sup_ty = TypeExpr::parse(sup);
                collect_members_for_type(
                    idx,
                    file_id,
                    enclosing,
                    cursor_byte,
                    &sup_ty,
                    prefix,
                    &prefix_lower,
                    false,
                    false,
                    is_callable_ref,
                    1,
                    import_anchor,
                    expected.as_ref(),
                    out,
                );
            }
            return;
        }
    }

    // 1. Direct workspace type/object/enum/`this`/`super<T>` qualifier
    if let Some(qual_did) =
        resolve_qualifier_as_type_decl(idx, file_id, chain, enclosing, ResolveMode::Lenient)
    {
        let first = chain.first().map(|s| s.as_str()).unwrap_or("");
        let is_instance_kw =
            first == "this" || first.starts_with("this@") || first.starts_with("super<");
        let static_only = !is_instance_kw && !is_callable_ref;
        collect_workspace_type_members(
            idx,
            file_id,
            enclosing,
            qual_did,
            &prefix_lower,
            !is_instance_kw,
            static_only,
            is_callable_ref,
            1,
            expected.as_ref(),
            out,
        );
        let ty = TypeExpr::parse(&idx.decl(qual_did).fqn);
        collect_extensions_for_type(
            idx,
            file_id,
            enclosing,
            cursor_byte,
            &ty,
            prefix,
            &prefix_lower,
            !is_instance_kw,
            is_callable_ref,
            1,
            import_anchor,
            expected.as_ref(),
            out,
        );
        return;
    }

    // 2. Direct binary class qualifier (e.g. `Modifier.`, `Color.`, `Build.VERSION.`, `AlertDialog.`)
    if let Some(bin_fqn) =
        resolve_qualifier_as_binary_fqn(idx, file_id, chain, enclosing, ResolveMode::Lenient)
    {
        collect_binary_type_members(
            idx,
            &bin_fqn,
            &prefix_lower,
            true,
            !is_callable_ref,
            binary_root_is_object(idx, &bin_fqn),
            is_kotlin,
            is_callable_ref,
            1,
            expected.as_ref(),
            out,
        );
        let ty = TypeExpr::parse(&bin_fqn);
        collect_extensions_for_type(
            idx,
            file_id,
            enclosing,
            cursor_byte,
            &ty,
            prefix,
            &prefix_lower,
            true,
            is_callable_ref,
            1,
            import_anchor,
            expected.as_ref(),
            out,
        );
        return;
    }

    // 3. Infer receiver type via `infer_chain_type_ex` (with smart cast support!)
    let mut recv_info = infer_chain_type_ex(
        idx,
        file_id,
        chain,
        cursor_byte,
        enclosing,
        ResolveMode::Lenient,
        0,
    );
    if chain.len() == 1 {
        if let Some(sc) = find_smart_cast_for_completion(
            &file.summary.smart_casts,
            &chain[0],
            cursor_byte,
            source_text_for_completion,
        ) {
            recv_info = Some((TypeExpr::parse(&sc.cast_type), false));
        }
    }
    // Numeric literal receiver (`16.dp`, `16L.toHex`): the scanner keeps the literal text as a
    // chain segment, but it is not an identifier the resolver can look up.
    if recv_info.is_none() && chain.len() == 1 {
        recv_info = numeric_literal_receiver_type(&chain[0]).map(|t| (t, false));
    }

    // Last resort for an incomplete buffer: tree-sitter error recovery drops an unclosed
    // class/function at EOF, so the summary can have no enclosing declaration at all and the
    // ordinary resolver has nothing to bind the receiver to. Recover the receiver type from
    // the visible source text (an explicit `name: Type`, or a `val name = expr` initializer).
    // Only an empty prefix is affected, so this can never displace an already-ranked candidate.
    if recv_info.is_none() && chain.len() == 1 {
        if let Some(recovered) = textual_receiver_type(
            idx,
            file_id,
            source_text_for_completion,
            cursor_byte,
            &chain[0],
            0,
            &mut Vec::new(),
        ) {
            recv_info = Some(recovered);
        }
    }
    let receiver_inferred = recv_info.is_some();
    if let Some((rt, is_type_ref)) = recv_info {
        let static_only = is_type_ref && !is_callable_ref;
        collect_members_for_type(
            idx,
            file_id,
            enclosing,
            cursor_byte,
            &rt,
            prefix,
            &prefix_lower,
            is_type_ref,
            static_only,
            is_callable_ref,
            1,
            import_anchor,
            expected.as_ref(),
            out,
        );
    }

    // 4. Package-qualified reference (`dagger.La`, `androidx.compose.ui.`)
    if out.items.is_empty() && !chain.is_empty() {
        let pkg = chain.join(".");
        for_each_pkg_matching_decl(idx, &pkg, prefix, &prefix_lower, |did| {
            if is_decl_visible_from(idx, file_id, enclosing, did) {
                out.push(make_workspace_decl_candidate(idx.decl(did), 2, None, false, idx.file(file_id).summary.language));
            }
        });
        for cls in idx.binary.lookup_package_classes(&pkg) {
            if matches_query(&cls.simple_name, prefix, &prefix_lower) {
                out.push(make_binary_class_candidate(cls, 2, None));
            }
        }
        // Sub-package segments (`androidx.com|pose.ui`), only while the chain is a package
        // path (or unresolved) - a resolved type receiver already returned its members.
        if !receiver_inferred {
            collect_subpackage_candidates(idx, &pkg, prefix, &prefix_lower, out);
        }
    }

    // 5. Receiver type unknown (`foo.bar` where `foo` is opaque: an untyped lambda parameter, a
    // generic, an uncached JAR type, or a chained call result). Fall back to the name index so a
    // workspace callable matching the typed prefix is still offered with an auto-import,
    // ranked below every real member tier. Never run this when the receiver resolved: that
    // would inject unrelated globals into a genuine member menu.
    //
    // #523: require a real prefix first. `for_each_matching_decl` with an empty query walks every
    // name in the workspace, so an untyped receiver with nothing typed would page unrelated
    // globals per keystroke; every other global name-index search gates the same way.
    // 5b. Implicit Kotlin stdlib extensions when the receiver type is unknown (`it.map`,
    // `values.first()`): their receiver is a generic `T` or a universal collection/string
    // type, so they are callable on any value and need no receiver inference. Explicitly
    // imported or default-imported packages only: an out-of-scope extension cannot be called.
    if !receiver_inferred
        && !prefix_lower.is_empty()
        && file.summary.language == SourceLanguage::Kotlin
    {
        let mut pkgs: FxHashSet<&str> = default_import_packages(SourceLanguage::Kotlin)
            .iter()
            .copied()
            .collect();
        let mut fqns: FxHashSet<&str> = FxHashSet::default();
        for imp in &file.summary.imports {
            if imp.is_wildcard {
                pkgs.insert(imp.path.as_str());
            } else if imp.alias.is_none() {
                fqns.insert(imp.path.as_str());
            }
        }
        let universal_receiver = |rt: &str| -> bool {
            let base = rt.rsplit('.').next().unwrap_or(rt);
            matches!(
                base,
                "T" | "R"
                    | "A"
                    | "B"
                    | "C"
                    | "Any"
                    | "Iterable"
                    | "Collection"
                    | "List"
                    | "MutableList"
                    | "Set"
                    | "MutableSet"
                    | "Map"
                    | "MutableMap"
                    | "Sequence"
                    | "Array"
                    | "String"
                    | "CharSequence"
                    | "Comparable"
                    | "Number"
                    | "Boolean"
                    | "Int"
                    | "Long"
                    | "Float"
                    | "Double"
            )
        };
        for (bcls, bmem) in idx.binary.lookup_facade_by_prefix(&prefix_lower, 400) {
            let Some(rt) = bmem.receiver_type.as_deref() else {
                continue;
            };
            if !universal_receiver(rt) {
                continue;
            }
            let fqn = format!("{}.{}", bcls.package, bmem.name);
            if !pkgs.contains(bcls.package.as_str()) && !fqns.contains(fqn.as_str()) {
                continue;
            }
            out.push(make_binary_member_candidate(
                bcls,
                bmem,
                5,
                None,
                is_callable_ref,
            ));
        }
    }

    const RECEIVER_FALLBACK_CAP: usize = 60;
    if !receiver_inferred && out.items.is_empty() && prefix_lower.len() >= 2 {
        let mut hits: Vec<DeclId> = Vec::new();
        for_each_matching_decl(idx, prefix, &prefix_lower, |did| {
            note_completion_index_visit(1);
            let d = idx.decl(did);
            if d.kind == DeclKind::Function && is_decl_visible_from(idx, file_id, enclosing, did) {
                hits.push(did);
            }
        });
        // Prefer the caller's own module before capping: a 2-char prefix can match hundreds of
        // postings and the near ones are the plausible ones. Ties keep the DeclId order.
        let from_mod = file.module_id;
        let mut ranked: Vec<(u32, DeclId)> = hits
            .into_iter()
            .map(|did| (idx.project.module_rank(from_mod, idx.file(did.file).module_id), did))
            .collect();
        ranked.sort_unstable_by_key(|&(rank, did)| (rank, did));
        for (_, did) in ranked.into_iter().take(RECEIVER_FALLBACK_CAP) {
            let d = idx.decl(did);
            let auto_imp = make_auto_import_if_needed(idx, file_id, &d.fqn, import_anchor);
            out.push(make_workspace_decl_candidate(
                d,
                6,
                auto_imp,
                is_callable_ref,
                idx.file(file_id).summary.language,
            ));
        }
    }
}

/// Recover a receiver type from source text when the syntax summary lost its enclosing
/// declaration (an unclosed block at EOF makes tree-sitter report only an ERROR node).
///
/// This is deliberately a *last resort*: it only runs for `expr.` with an empty prefix and
/// only reads declarations that appear before the cursor. It understands the two shapes that
/// dominate real editing buffers: an explicitly typed binding (`private val repo: Repo`) and a
/// simple initializer chain (`val items = repo.fetchItems()`), recursively.
fn textual_receiver_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    cursor_byte: u32,
    name: &str,
    depth: u8,
    visiting: &mut Vec<String>,
) -> Option<(TypeExpr, bool)> {
    if depth > 8 || name.is_empty() || visiting.iter().any(|n| n == name) {
        return None;
    }
    visiting.push(name.to_string());
    let found = textual_decl_of(idx, file_id, source_text, cursor_byte, name, depth, visiting);
    visiting.pop();
    found
}

fn textual_decl_of(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    cursor_byte: u32,
    name: &str,
    depth: u8,
    visiting: &mut Vec<String>,
) -> Option<(TypeExpr, bool)> {
    let before = &source_text[..cursor_byte as usize];

    // The nearest declaration wins: scan every `val name` / `var name` / `name:` occurrence
    // and keep the last one before the cursor.
    let mut best: Option<(usize, &str)> = None; // (position, rest after the name)
    for kw in ["val ", "var "] {
        let needle = format!("{kw}{name}");
        for (pos, _) in before.match_indices(&needle) {
            let after = pos + needle.len();
            if before[after..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            if best.is_none_or(|(p, _)| pos > p) {
                best = Some((pos, &before[after..]));
            }
        }
    }
    let colon = format!("{name}:");
    for (pos, _) in before.match_indices(&colon) {
        let prev = before[..pos].chars().next_back();
        if prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') {
            continue;
        }
        if best.is_none_or(|(p, _)| pos > p) {
            best = Some((pos, &before[pos + name.len()..]));
        }
    }

    let (_, rest) = best?;
    let line = rest.split('\n').next().unwrap_or(rest).trim_start();
    if let Some(ty) = line.strip_prefix(':').and_then(take_type_text) {
        return Some((TypeExpr::parse(&ty), false));
    }
    if let Some(init) = line.strip_prefix('=') {
        let init = init.split("//").next().unwrap_or(init).trim();
        let ty = infer_textual_expr_type(idx, file_id, source_text, cursor_byte, init, depth, visiting)?;
        return Some((ty, false));
    }
    // A `val name` without `: Type` or `= expr` visible on this line (multi-line initializer).
    None
}

/// Consume a type expression starting at `s`, stopping at the first top-level delimiter that
/// ends a declaration header (`,` `)` `=` `{` `}` `;` newline or a comment).
fn take_type_text(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut depth = 0i32;
    let mut prev = '\0';
    for ch in s.chars() {
        match ch {
            '<' | '(' | '[' => {
                depth += 1;
                out.push(ch);
            }
            '>' if prev == '-' => out.push(ch),
            '>' | ')' | ']' => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
                out.push(ch);
            }
            ',' | '=' | '{' | '}' | ';' | '\n' if depth == 0 => break,
            '/' if depth == 0 && out.ends_with(' ') => break,
            _ => out.push(ch),
        }
        prev = ch;
    }
    let ty = out.trim().to_string();
    (!ty.is_empty()).then_some(ty)
}

/// Infer the type of a small initializer expression: `Foo(...)`, `root.a().b`, a literal, or a
/// bare identifier. Uses the resolver for real members and the shared stdlib steps for
/// collection transforms, so it does not grow a second type system of its own.
fn infer_textual_expr_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    cursor_byte: u32,
    expr: &str,
    depth: u8,
    visiting: &mut Vec<String>,
) -> Option<TypeExpr> {
    let expr = expr.trim().trim_end_matches(';').trim();
    if expr.is_empty() {
        return None;
    }
    let first = expr.chars().next()?;
    if first == '"' {
        return Some(TypeExpr::parse("String"));
    }
    if first == '\'' {
        return Some(TypeExpr::parse("Char"));
    }
    if first.is_ascii_digit() {
        return Some(TypeExpr::parse(if expr.contains('.') { "Double" } else { "Int" }));
    }
    if expr.starts_with("true") || expr.starts_with("false") {
        return Some(TypeExpr::parse("Boolean"));
    }

    let bytes = expr.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && is_ident_byte(bytes[i]) {
        i += 1;
    }
    let base = &expr[..i];
    if base.is_empty() {
        return None;
    }
    // Skip explicit type arguments on the root (`mutableStateOf<Foo>(...)`).
    i = skip_ws(bytes, i);
    if bytes.get(i) == Some(&b'<') {
        i = skip_balanced(expr, i, '<', '>')?;
    }
    i = skip_ws(bytes, i);
    let root_call = bytes.get(i) == Some(&b'(');

    let mut ty = if root_call && first.is_uppercase() {
        // Constructor call: the receiver type is the constructed type itself.
        return Some(TypeExpr::parse(base));
    } else {
        textual_root_type(idx, file_id, source_text, cursor_byte, base, depth, visiting)?
    };
    if root_call {
        // A lowercase factory call (`listOf(...)`, `makeBag()`): keep the declared return type
        // when the root resolved to a callable, otherwise there is nothing better to do.
        if let Some(ret) = infer_stdlib_step(&ty, base) {
            ty = ret;
        }
        i = skip_balanced(expr, i, '(', ')')?;
    }

    while i < bytes.len() {
        i = skip_ws(bytes, i);
        if bytes.get(i) != Some(&b'.') {
            break;
        }
        i += 1;
        i = skip_ws(bytes, i);
        let start = i;
        while i < bytes.len() && is_ident_byte(bytes[i]) {
            i += 1;
        }
        let seg = &expr[start..i];
        if seg.is_empty() {
            break;
        }
        i = skip_ws(bytes, i);
        let is_call = bytes.get(i) == Some(&b'(');
        if is_call {
            i = skip_balanced(expr, i, '(', ')')?;
        }
        ty = if let Some(next) = infer_stdlib_step(&ty, seg) {
            next
        } else {
            textual_member_type(idx, file_id, &ty, seg)?
        };
        if is_call {
            // Already consumed the argument list; the member's return type is the call type.
        }
    }
    Some(ty)
}

fn textual_root_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    cursor_byte: u32,
    name: &str,
    depth: u8,
    visiting: &mut Vec<String>,
) -> Option<TypeExpr> {
    // An uppercase root is usually a type/object/companion used as a qualifier.
    if name.chars().next().is_some_and(|c| c.is_uppercase()) {
        match resolve_type_target_with_mode(idx, file_id, name, None, ResolveMode::Lenient) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                return Some(TypeExpr::parse(&idx.decl(did).fqn));
            }
            Some(ResolvedTarget::BinarySymbol { fqn, .. }) => {
                return Some(TypeExpr::parse(&fqn));
            }
            _ => {}
        }
    }
    textual_receiver_type(idx, file_id, source_text, cursor_byte, name, depth + 1, visiting)
        .map(|(ty, _)| ty)
}

fn textual_member_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    recv: &TypeExpr,
    seg: &str,
) -> Option<TypeExpr> {
    match resolve_member_on_type_with_mode(
        idx,
        file_id,
        recv,
        seg,
        None,
        None,
        ResolveMode::Lenient,
        true,
        false,
    )? {
        ResolvedTarget::WorkspaceDecl(did) => {
            let d = idx.decl(did);
            if d.kind.is_type() {
                Some(TypeExpr::parse(&d.fqn))
            } else {
                d.return_type.as_deref().map(TypeExpr::parse)
            }
        }
        ResolvedTarget::BinarySymbol {
            fqn,
            member_name: Some(member_name),
            member_index,
        } => {
            let cls = idx.binary.lookup_fqn(&fqn)?;
            let member = cls.members.get(member_index? as usize)?;
            let _ = member_name;
            let mapping: Vec<(String, String)> = cls
                .type_params
                .iter()
                .enumerate()
                .filter_map(|(i, p)| recv.args.get(i).map(|a| (p.clone(), a.clone())))
                .collect();
            Some(
                TypeExpr::parse(&knav_binary::format_binary_type_display(
                    &member.return_type,
                ))
                .substitute(&mapping),
            )
        }
        _ => None,
    }
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && (bytes[i] as char).is_whitespace() {
        i += 1;
    }
    i
}

/// Byte offset just past the balanced `open`..`close` group starting at `start`.
fn skip_balanced(s: &str, start: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut prev = '\0';
    for (off, ch) in s[start..].char_indices() {
        if let Some(q) = quote {
            if ch == q && prev != '\\' {
                quote = None;
            }
            prev = ch;
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            c if c == open => depth += 1,
            c if c == close => {
                depth -= 1;
                if depth == 0 {
                    return Some(start + off + ch.len_utf8());
                }
            }
            _ => {}
        }
        prev = ch;
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn collect_members_for_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    cursor_byte: u32,
    recv_type: &TypeExpr,
    prefix: &str,
    prefix_lower: &str,
    include_companion: bool,
    static_only: bool,
    is_callable_ref: bool,
    base_prio: u8,
    import_anchor: &ImportAnchor,
    expected: Option<&TypeExpr>,
    out: &mut CandidateCollector,
) {
    let expanded = expand_typealias(idx, file_id, recv_type, enclosing, ResolveMode::Lenient, 0);
    match resolve_type_target_with_mode(
        idx,
        file_id,
        &expanded.base,
        enclosing,
        ResolveMode::Lenient,
    ) {
        Some(ResolvedTarget::WorkspaceDecl(type_did)) => {
            collect_workspace_type_members(
                idx,
                file_id,
                enclosing,
                type_did,
                prefix_lower,
                include_companion,
                static_only,
                is_callable_ref,
                base_prio,
                expected,
                out,
            );
        }
        Some(ResolvedTarget::BinarySymbol { fqn, .. }) => {
            collect_binary_type_members(
                idx,
                &fqn,
                prefix_lower,
                include_companion,
                static_only,
                binary_root_is_object(idx, &fqn),
                idx.file(file_id).summary.language == SourceLanguage::Kotlin,
                is_callable_ref,
                base_prio,
                expected,
                out,
            );
        }
        _ => {}
    }

    collect_extensions_for_type(
        idx,
        file_id,
        enclosing,
        cursor_byte,
        &expanded,
        prefix,
        prefix_lower,
        include_companion,
        is_callable_ref,
        base_prio,
        import_anchor,
        expected,
        out,
    );
}

/// Tier for an expected-type match: `0` in explicit member completion (`base < 30`), or a
/// depth-preserving sub-tier in `12..=19` inside identifier completion so an inner implicit
/// receiver still beats an enclosing class member even when both match the expected type (#511).
fn expected_match_tier(base: u8) -> u8 {
    if base < 30 {
        0
    } else {
        12 + ((base - 30) / 3).min(7)
    }
}

/// Rank a member whose declared return type matches the expected type at the cursor above its
/// siblings (`val x: Foo = factory.` promotes `makeFoo(): Foo`).
fn expected_type_priority(return_type: Option<&str>, expected: Option<&TypeExpr>, base: u8) -> u8 {
    let (Some(exp), Some(rt)) = (expected, return_type) else {
        return base;
    };
    if TypeExpr::parse(rt).simple_base() == exp.simple_base() {
        expected_match_tier(base)
    } else {
        base
    }
}

/// [`expected_type_priority`] for binary symbols, whose return types are stored in JVM form
/// (`kotlin.Int`, `androidx.compose.ui.unit.Dp`) and must be formatted before comparing.
fn binary_expected_type_priority(
    return_type: &str,
    expected: Option<&TypeExpr>,
    base: u8,
) -> u8 {
    let Some(exp) = expected else {
        return base;
    };
    if TypeExpr::parse(&knav_binary::format_binary_type_display(return_type)).simple_base()
        == exp.simple_base()
    {
        expected_match_tier(base)
    } else {
        base
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_workspace_type_members(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    type_decl: DeclId,
    prefix_lower: &str,
    include_companion: bool,
    static_only: bool,
    is_callable_ref: bool,
    base_prio: u8,
    expected: Option<&TypeExpr>,
    out: &mut CandidateCollector,
) {
    let is_kotlin = idx.file(file_id).summary.language == SourceLanguage::Kotlin;
    // On a type qualifier whose ROOT is an `object`/`companion object` (`Registry.toString()`),
    // inherited instance members stay accessible. Mirrors `root_allows_instance_members` in
    // `lookup_member_in_workspace_type_ex`.
    let root_is_object = matches!(
        idx.decl(type_decl).kind,
        DeclKind::Object | DeclKind::CompanionObject
    );
    let mut visited = FxHashSet::default();
    let mut queue = std::collections::VecDeque::from([type_decl]);

    while let Some(curr) = queue.pop_front() {
        if !visited.insert(curr) {
            continue;
        }
        let cdecl = idx.decl(curr);
        if cdecl.kind == DeclKind::TypeAlias {
            if let Some(ref target) = cdecl.return_type {
                if let Some(ResolvedTarget::WorkspaceDecl(td)) = resolve_type_target_with_mode(
                    idx,
                    curr.file,
                    target,
                    cdecl.parent_idx,
                    ResolveMode::Lenient,
                ) {
                    queue.push_front(td);
                }
            }
            continue;
        }

        let filter_instance =
            static_only && !matches!(cdecl.kind, DeclKind::Object | DeclKind::CompanionObject);
        let mut companions = Vec::new();
        for &m in idx.members_of(curr) {
            let md = idx.decl(m);
            if md.kind == DeclKind::CompanionObject {
                companions.push(m);
            }
            if md.receiver_type.is_some() {
                continue;
            }
            if !is_decl_visible_from(idx, file_id, enclosing, m) {
                continue;
            }
            if filter_instance
                && !(md.kind.is_type() || md.kind == DeclKind::EnumEntry || md.modifiers.is_static)
            {
                continue;
            }
            if !static_only
                && !is_callable_ref
                && !matches!(cdecl.kind, DeclKind::Object | DeclKind::CompanionObject)
                && ((md.kind.is_type() && !md.modifiers.is_inner)
                    || md.kind == DeclKind::EnumEntry
                    || md.kind == DeclKind::CompanionObject)
            {
                continue;
            }
            if matches_prefix(&md.name, prefix_lower) {
                out.push(make_workspace_decl_candidate(
                    md,
                    expected_type_priority(md.return_type.as_deref(), expected, base_prio),
                    None,
                    is_callable_ref,idx.file(file_id).summary.language,));
            }
            // Synthesize Kotlin property view of Java bean getters (`getLabel()` -> `label`)
            if is_kotlin
                && !filter_instance
                && md.kind == DeclKind::Function
                && md.params.is_empty()
            {
                if let Some(prop_name) = java_getter_to_prop(&md.name) {
                    if matches_prefix(&prop_name, prefix_lower) {
                        out.push(CompletionCandidate {
                            label: prop_name,
                            kind: CompletionKind::Property,
                            detail: md.return_type.clone(),
                            documentation: md.doc.as_deref().map(crate::hover::format_kdoc_markdown),
                            sort_priority: u16::from(base_prio),
                            is_local: false,
                            is_extension: false,
                            insert_text: None,
                            is_snippet: false,
                            is_deprecated: md.modifiers.is_deprecated,
                            auto_import: None,
                        });
                    }
                }
            }
        }

        if !static_only && cdecl.modifiers.is_data && matches_prefix("copy", prefix_lower) {
            out.push(CompletionCandidate {
                label: "copy".to_string(),
                kind: CompletionKind::Method,
                detail: Some(format!("fun copy(...): {}", cdecl.name)),
                documentation: Some("Synthesized data class copy method".to_string()),
                sort_priority: u16::from(base_prio),
                is_local: false,
                is_extension: false,
                insert_text: Some("copy($0)".to_string()),
                is_snippet: true,
                is_deprecated: false,
                auto_import: None,
            });
        }

        if include_companion && (!static_only || curr == type_decl) {
            for comp in companions {
                for &cm in idx.members_of(comp) {
                    let cmd = idx.decl(cm);
                    if cmd.receiver_type.is_some()
                        || !is_decl_visible_from(idx, file_id, enclosing, cm)
                    {
                        continue;
                    }
                    if matches_prefix(&cmd.name, prefix_lower) {
                        out.push(make_workspace_decl_candidate(
                            cmd,
                            expected_type_priority(
                                cmd.return_type.as_deref(),
                                expected,
                                base_prio,
                            ),
                            None,
                            is_callable_ref,idx.file(file_id).summary.language,));
                    }
                }
            }
        }

        for sup in &cdecl.supertypes {
            let sup_ty = TypeExpr::parse(sup);
            match resolve_type_target_with_mode(
                idx,
                curr.file,
                &sup_ty.base,
                cdecl.parent_idx,
                ResolveMode::Lenient,
            ) {
                Some(ResolvedTarget::WorkspaceDecl(sd)) => queue.push_back(sd),
                Some(ResolvedTarget::BinarySymbol { fqn, .. }) => {
                    collect_binary_type_members(
                        idx,
                        &fqn,
                        prefix_lower,
                        false,
                        static_only,
                        root_is_object,
                        is_kotlin,
                        is_callable_ref,
                        base_prio + 1,
                        expected,
                        out,
                    );
                }
                _ => {}
            }
        }
    }

    // Every type implicitly inherits `Any` (and JVM `java.lang.Object`). A Kotlin class with no
    // explicit supertype has an empty `supertypes` list, so the BFS above never reaches them;
    // add the universal members with a demoted priority instead (#180).
    if is_kotlin {
        collect_binary_type_members(
            idx,
            "kotlin.Any",
            prefix_lower,
            false,
            static_only,
            root_is_object,
            true,
            is_callable_ref,
            base_prio.saturating_add(2),
            expected,
            out,
        );
    }
    collect_binary_type_members(
        idx,
        "java.lang.Object",
        prefix_lower,
        false,
        static_only,
        root_is_object,
        is_kotlin,
        is_callable_ref,
        base_prio.saturating_add(2),
        expected,
        out,
    );
}

#[allow(clippy::too_many_arguments)]
fn collect_binary_type_members(
    idx: &WorkspaceIndex,
    start_fqn: &str,
    prefix_lower: &str,
    include_companion: bool,
    static_only: bool,
    root_is_object: bool,
    is_kotlin: bool,
    is_callable_ref: bool,
    base_prio: u8,
    expected: Option<&TypeExpr>,
    out: &mut CandidateCollector,
) {
    let mut visited = FxHashSet::default();
    // `(fqn, priority offset)`: the universal `Any`/`Object` members are demoted (#180).
    let mut queue = std::collections::VecDeque::from([(start_fqn.to_string(), 0u8)]);
    let mut steps = 0usize;
    let mut saw_any = false;
    let mut saw_object = false;

    while let Some((fqn, prio_offset)) = queue.pop_front() {
        // Kotlin's synthetic `Any` members include the stdlib scope functions (`let`, `run`,
        // `apply`, ...), which are implicit in Kotlin but NOT in Java: Java only inherits the
        // real `java.lang.Object` surface. Never inject `kotlin.Any` into Java completion.
        if fqn == "kotlin.Any" && !is_kotlin {
            continue;
        }
        if steps > 24 || !visited.insert(fqn.clone()) {
            continue;
        }
        steps += 1;
        let member_prio = base_prio.saturating_add(prio_offset);
        if fqn == "kotlin.Any" {
            saw_any = true;
        } else if fqn == "java.lang.Object" {
            saw_object = true;
        }

        // Suggest nested binary classes (`AlertDialog.Builder`, `Modifier.Element`, `Build.VERSION`)
        // via O(1) `nested_by_outer` lookup, ONLY on static/type qualifiers or callable references!
        if static_only || is_callable_ref {
            for cls in idx.binary.lookup_nested_classes(&fqn) {
                if cls.simple_name == "Companion" && !static_only {
                    continue;
                }
                if matches_prefix(&cls.simple_name, prefix_lower) {
                    // `Companion` is offered last on an empty prefix, normally when typed.
                    let prio = if cls.simple_name == "Companion" && prefix_lower.is_empty() {
                        member_prio.saturating_add(3)
                    } else {
                        member_prio
                    };
                    out.push(make_binary_class_candidate(cls, prio, None));
                }
            }
        }

        let Some(cls) = idx.binary.lookup_fqn(&fqn) else {
            continue;
        };
        push_binary_members(
            cls,
            &fqn,
            prefix_lower,
            static_only,
            root_is_object,
            is_kotlin,
            is_callable_ref,
            member_prio,
            expected,
            out,
        );
        if include_companion && !fqn.ends_with(".Companion") {
            let comp = format!("{fqn}.Companion");
            if idx.binary.lookup_fqn(&comp).is_some() {
                queue.push_back((comp, prio_offset));
            }
        }
        if let Some(ref sup) = cls.super_fqn {
            let off = if sup == "java.lang.Object" || sup == "kotlin.Any" {
                prio_offset.saturating_add(2)
            } else {
                prio_offset
            };
            queue.push_back((sup.clone(), off));
        }
        for iface in &cls.interfaces {
            queue.push_back((iface.clone(), prio_offset));
        }
    }

    // Every Kotlin/Java type inherits `Any`/`java.lang.Object`. Jar classes drop their
    // `java/lang/Object` super at indexing time, so the hierarchy often never reaches them;
    // offer their members with a demoted priority instead of omitting them silently.
    for (fqn, already_seen) in [("kotlin.Any", saw_any), ("java.lang.Object", saw_object)] {
        if already_seen || (fqn == "kotlin.Any" && !is_kotlin) {
            continue;
        }
        let Some(cls) = idx.binary.lookup_fqn(fqn) else {
            continue;
        };
        push_binary_members(
            cls,
            fqn,
            prefix_lower,
            static_only,
            root_is_object,
            is_kotlin,
            is_callable_ref,
            base_prio.saturating_add(2),
            expected,
            out,
        );
    }
}

/// Is a binary type qualifier rooted at an `object` (or a `Companion`)? Instance members inherited
/// from its supertypes stay accessible on such a qualifier (`Registry.toString()`).
fn binary_root_is_object(idx: &WorkspaceIndex, fqn: &str) -> bool {
    fqn.ends_with(".Companion")
        || idx
            .binary
            .lookup_fqn(fqn)
            .is_some_and(|c| c.kind == BinaryClassKind::Object)
}

/// Emit the members of one binary class that are visible at a completion site.
#[allow(clippy::too_many_arguments)]
fn push_binary_members(
    cls: &BinaryClass,
    fqn: &str,
    prefix_lower: &str,
    static_only: bool,
    root_is_object: bool,
    is_kotlin: bool,
    is_callable_ref: bool,
    prio: u8,
    expected: Option<&TypeExpr>,
    out: &mut CandidateCollector,
) {
    let is_obj_or_comp = cls.kind == BinaryClassKind::Object || fqn.ends_with(".Companion");
    // Kotlin's `Any` only exposes `equals`/`hashCode`/`toString`: the JVM `Object`-only members
    // (`getClass`, `wait`, `notify`, `clone`, ...) are not callable from Kotlin source.
    let hide_jvm_object_members = is_kotlin && fqn == "java.lang.Object";
    for m in &cls.members {
        if m.receiver_type.is_some() {
            continue;
        }
        if hide_jvm_object_members && !matches!(&*m.name, "equals" | "hashCode" | "toString") {
            continue;
        }
        // On an empty prefix the universal `Any`/`Object` surface is boilerplate: keep only
        // the three members every Kotlin/Java type really exposes, so real extensions fit.
        if prefix_lower.is_empty()
            && matches!(fqn, "kotlin.Any" | "java.lang.Object")
            && !matches!(&*m.name, "equals" | "hashCode" | "toString")
        {
            continue;
        }
        // On a qualifier rooted at an `object`/`companion object`, inherited instance members
        // stay accessible (mirrors `root_allows_instance_members` in the resolver).
        if static_only && !root_is_object && !is_obj_or_comp && !m.is_static() {
            continue;
        }
        if matches_prefix(&m.name, prefix_lower) {
            // Stop before formatting the signature/docs/snippet of candidates the cap would
            // drop anyway (#300).
            if out.is_full() {
                out.is_incomplete = true;
                break;
            }
            out.push(make_binary_member_candidate(
                cls,
                m,
                binary_expected_type_priority(&m.return_type, expected, prio),
                None,
                is_callable_ref,
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_extensions_for_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    cursor_byte: u32,
    recv_type: &TypeExpr,
    prefix: &str,
    prefix_lower: &str,
    allow_companion_ext: bool,
    is_callable_ref: bool,
    base_prio: u8,
    import_anchor: &ImportAnchor,
    expected: Option<&TypeExpr>,
    out: &mut CandidateCollector,
) {
    let file = idx.file(file_id);
    if file.summary.language != SourceLanguage::Kotlin {
        return;
    }
    // Members were collected under a reservation: extensions may now use the whole raw cap.
    out.release_reserved();
    out.in_extension_pass = true;
    let recv_names = collect_receiver_simple_names(idx, file_id, enclosing, recv_type);

    // 1. Compose / binary dispatch-scoped member extensions (`RowScope.weight`, `BoxScope.align`, etc.)
    for scope_fqn in enclosing_binary_dispatch_scopes(
        idx,
        file_id,
        enclosing,
        Some(cursor_byte),
        ResolveMode::Lenient,
    ) {
        for (bcls, bmem) in idx.binary.lookup_all_member_extensions_on(&scope_fqn) {
            if !matches_prefix(&bmem.name, prefix_lower) {
                continue;
            }
            if let Some(ref rt) = bmem.receiver_type {
                if ext_receiver_matches(idx, None, rt, &recv_names, allow_companion_ext).is_some() {
                    out.push(make_binary_member_candidate(
                        bcls,
                        bmem,
                        binary_expected_type_priority(&bmem.return_type, expected, base_prio),
                        None,
                        is_callable_ref,
                    ));
                }
            }
        }
    }

    // 2. Workspace extension functions & properties
    let inst_chain = enclosing_instance_type_chain(idx, file_id, enclosing);
    let all_enc = enclosing_type_chain(idx, file_id, enclosing);
    for_each_extension_matching_decl(idx, prefix, prefix_lower, &recv_names, |cid| {
        if !is_decl_visible_from(idx, file_id, enclosing, cid) {
            return;
        }
        let d = idx.decl(cid);
        let Some(ref rt) = d.receiver_type else {
            return;
        };
        let Some(match_rank) =
            ext_receiver_matches(idx, Some(cid.file), rt, &recv_names, allow_companion_ext)
        else {
            return;
        };
        // Skip generic `T` / `Any` extensions when prefix is empty to keep the menu clean
        if prefix_lower.is_empty() && match_rank >= 2 {
            return;
        }
        // An owner that is not in scope must not drop the extension: it is still offered
        // below, with an auto-import when one is needed (#513).
        let in_scope = if let Some(pidx) = d.parent_idx {
            let owner = DeclId {
                file: cid.file,
                idx: pidx,
            };
            let od = idx.decl(owner);
            if matches!(od.kind, DeclKind::Object | DeclKind::CompanionObject) {
                all_enc
                    .iter()
                    .any(|&e| e == owner || is_subtype_of(idx, e, owner))
            } else {
                inst_chain
                    .iter()
                    .any(|&e| e == owner || is_subtype_of(idx, e, owner))
            }
        } else {
            let df = idx.file(cid.file);
            df.summary.package == file.summary.package
                || file.summary.imports.iter().any(|imp| {
                    // #416: an aliased import binds only the alias, not the original name.
                    (!imp.is_wildcard && imp.alias.is_none() && imp.path == d.fqn)
                        || (imp.is_wildcard && imp.path == df.summary.package)
                })
        };
        let auto_imp = if in_scope {
            None
        } else {
            make_auto_import_if_needed(idx, file_id, &d.fqn, import_anchor)
        };
        let prio = if base_prio < 30 {
            if in_scope { 2 } else { 3 }
        } else if in_scope {
            base_prio.saturating_add(1)
        } else {
            75
        };
        let prio = expected_type_priority(d.return_type.as_deref(), expected, prio);
        out.push(make_workspace_decl_candidate(
            d,
            prio,
            auto_imp,
            is_callable_ref,idx.file(file_id).summary.language,));
    });

    // 3. Binary FileFacade extensions (imported, implicit Kotlin stdlib, or matching prefix with auto-import!)
    let mut imported_pkgs: FxHashSet<&str> = FxHashSet::default();
    for &pkg in default_import_packages(file.summary.language) {
        imported_pkgs.insert(pkg);
    }
    let mut imported_fqns: FxHashSet<&str> = FxHashSet::default();
    for imp in &file.summary.imports {
        if imp.is_wildcard {
            imported_pkgs.insert(imp.path.as_str());
        } else if imp.alias.is_none() {
            // #416: an aliased import binds only the alias.
            imported_fqns.insert(imp.path.as_str());
        }
    }

    let facade_cands: Vec<(&BinaryClass, &BinaryMember)> = if !prefix_lower.is_empty() {
        idx.binary.lookup_facade_by_prefix(prefix_lower, 400)
    } else {
        // O(recv_supertypes) lookup by receiver simple name + core generic scope extensions!
        let mut hits = Vec::new();
        for rname in &recv_names {
            for (cls, mem) in idx.binary.lookup_facade_extensions_for_receiver(rname) {
                if imported_pkgs.contains(cls.package.as_str())
                    || imported_fqns.contains(format!("{}.{}", cls.package, mem.name).as_str())
                    || cls.package.starts_with("androidx.compose.")
                    || cls.package.starts_with("kotlinx.coroutines.")
                {
                    hits.push((cls, mem));
                }
            }
        }
        for (cls, mem) in idx.binary.generic_facade_extensions() {
            if matches!(
                &*mem.name,
                "let" | "apply" | "also" | "run" | "takeIf" | "takeUnless"
            ) {
                hits.push((cls, mem));
            }
        }
        hits
    };

    for (bcls, bmem) in facade_cands {
        let Some(rt) = bmem.receiver_type.as_deref() else {
            continue;
        };
        let Some(rank) = ext_receiver_matches(idx, None, rt, &recv_names, allow_companion_ext)
        else {
            continue;
        };
        // Avoid flooding dot completion with generic `T.foo` unless prefix is typed or it's a core scope fn
        if rank >= 2
            && prefix_lower.is_empty()
            && !matches!(
                &*bmem.name,
                "let" | "apply" | "also" | "run" | "takeIf" | "takeUnless"
            )
        {
            continue;
        }
        let fqn = format!("{}.{}", bcls.package, bmem.name);
        let in_scope =
            imported_pkgs.contains(bcls.package.as_str()) || imported_fqns.contains(fqn.as_str());
        let auto_imp = if in_scope {
            None
        } else {
            make_auto_import_if_needed(idx, file_id, &fqn, import_anchor)
        };
        let prio = if base_prio < 30 {
            if in_scope {
                if rank <= 1 { 2 } else { 3 }
            } else {
                4
            }
        } else if in_scope {
            if rank <= 1 {
                base_prio.saturating_add(1)
            } else {
                base_prio.saturating_add(2)
            }
        } else {
            75
        };
        let prio = binary_expected_type_priority(&bmem.return_type, expected, prio);
        // On a primitive numeric receiver (`16.d|`) an explicitly in-scope extension is more
        // specific than the boxed arithmetic members (`div`, `dec`) that share the prefix:
        // the primitive member surface is fixed boilerplate, the extension is what the user
        // imported the package for. Only an exact receiver match is promoted.
        let prio = if !prefix_lower.is_empty()
            && rank <= 1
            && in_scope
            && is_primitive_numeric_type(recv_type)
        {
            0
        } else {
            prio
        };
        out.push(make_binary_member_candidate(
            bcls,
            bmem,
            prio,
            auto_imp,
            is_callable_ref,
        ));
    }
    out.in_extension_pass = false;
}

/// Primitive numeric receiver (`16`, `16L`, `1.5f`): its member surface is JVM boilerplate.
fn is_primitive_numeric_type(ty: &TypeExpr) -> bool {
    matches!(
        ty.simple_base(),
        "Int" | "Long" | "Short" | "Byte" | "Float" | "Double"
    )
}

/// Type of a numeric literal receiver segment (`16`, `16L`, `16f`).
fn numeric_literal_receiver_type(seg: &str) -> Option<TypeExpr> {
    let digits = seg.trim_end_matches(['L', 'l', 'f', 'F', 'd', 'D']);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'_') {
        return None;
    }
    let ty = match &seg[digits.len()..] {
        "L" | "l" => "Long",
        "f" | "F" => "Float",
        "d" | "D" => "Double",
        _ => "Int",
    };
    Some(TypeExpr::parse(ty))
}

fn complete_annotation(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    prefix: &str,
    import_anchor: &ImportAnchor,
    out: &mut CandidateCollector,
) {
    let file = idx.file(file_id);
    let prefix_lower = prefix.to_lowercase();

    // 0. Explicitly & wildcard imported annotations in this file (highest priority!)
    for imp in &file.summary.imports {
        if imp.is_wildcard {
            for_each_pkg_matching_decl(idx, &imp.path, prefix, &prefix_lower, |did| {
                let d = idx.decl(did);
                if d.kind == DeclKind::AnnotationClass
                    && is_decl_visible_from(idx, file_id, enclosing, did)
                {
                    out.push(make_workspace_decl_candidate(d, 0, None, true, idx.file(file_id).summary.language));
                }
            });
            for cls in idx.binary.lookup_package_classes(&imp.path) {
                if cls.kind == BinaryClassKind::Annotation
                    && matches_query(&cls.simple_name, prefix, &prefix_lower)
                {
                    out.push(make_binary_class_candidate(cls, 0, None));
                }
            }
            continue;
        }
        let local_name = imp
            .alias
            .as_deref()
            .or_else(|| imp.path.rsplit('.').next())
            .unwrap_or("");
        if !matches_query(local_name, prefix, &prefix_lower) {
            continue;
        }
        if let Some(decls) = idx.fqn_to_decls.get(&imp.path) {
            if let Some(&did) = decls.first() {
                let d = idx.decl(did);
                if d.kind == DeclKind::AnnotationClass {
                    let mut cand = make_workspace_decl_candidate(d, 0, None, true, idx.file(file_id).summary.language);
                    cand.label = local_name.to_string();
                    out.push(cand);
                    continue;
                }
            }
        }
        if let Some(cls) = idx.binary.lookup_fqn(&imp.path) {
            if cls.kind == BinaryClassKind::Annotation {
                let mut cand = make_binary_class_candidate(cls, 0, None);
                cand.label = local_name.to_string();
                out.push(cand);
            }
        } else if idx.fqn_to_decls.get(&imp.path).is_none() {
            // Explicitly imported but uncached (e.g. `org.robolectric.annotation.Config`):
            // still offer it so completion never silently drops a real import.
            fallback_import_candidate(local_name, &imp.path, 0, out);
        }
    }

    let common = [
        ("Composable", "androidx.compose.runtime.Composable"),
        ("Preview", "androidx.compose.ui.tooling.preview.Preview"),
        ("Inject", "javax.inject.Inject"),
        ("Singleton", "javax.inject.Singleton"),
        ("Provides", "dagger.Provides"),
        ("Binds", "dagger.Binds"),
        ("Module", "dagger.Module"),
        (
            "HiltViewModel",
            "dagger.hilt.android.lifecycle.HiltViewModel",
        ),
        ("AndroidEntryPoint", "dagger.hilt.android.AndroidEntryPoint"),
        ("Suppress", "kotlin.Suppress"),
        ("Deprecated", "kotlin.Deprecated"),
        ("OptIn", "kotlin.OptIn"),
        ("JvmStatic", "kotlin.jvm.JvmStatic"),
        ("JvmOverloads", "kotlin.jvm.JvmOverloads"),
        ("Immutable", "androidx.compose.runtime.Immutable"),
        ("Stable", "androidx.compose.runtime.Stable"),
        ("VisibleForTesting", "androidx.annotation.VisibleForTesting"),
        ("Keep", "androidx.annotation.Keep"),
        ("Test", "org.junit.Test"),
        ("Override", "java.lang.Override"),
    ];
    for (name, fqn) in common {
        if matches_query(name, prefix, &prefix_lower) {
            let auto_imp = make_auto_import_if_needed(idx, file_id, fqn, import_anchor);
            out.push(CompletionCandidate {
                label: name.to_string(),
                kind: CompletionKind::Class,
                detail: Some(fqn.to_string()),
                documentation: None,
                sort_priority: 0,
                is_local: false,
                is_extension: false,
                insert_text: None,
                is_snippet: false,
                is_deprecated: false,
                auto_import: auto_imp,
            });
        }
    }

    // Workspace annotation classes through the indexed matcher (no global name walk).
    let mut ann_hits: Vec<DeclId> = Vec::new();
    for_each_matching_decl(idx, prefix, &prefix_lower, |did| {
        note_completion_index_visit(1);
        let d = idx.decl(did);
        if d.kind == DeclKind::AnnotationClass
            && is_decl_visible_from(idx, file_id, enclosing, did)
        {
            ann_hits.push(did);
        }
    });
    // `annotations` postings are DeclId-sorted; restore that order for stable output.
    ann_hits.sort_unstable();
    for did in ann_hits {
        let d = idx.decl(did);
        let auto_imp = make_auto_import_if_needed(idx, file_id, &d.fqn, import_anchor);
        out.push(make_workspace_decl_candidate(d, 1, auto_imp, true, idx.file(file_id).summary.language));
    }

    // Binary annotation classes (scan prefix range for Annotation kind, not capped by non-annotations)
    let mut ann_hits = 0usize;
    let start = idx
        .binary
        .sorted_classes
        .partition_point(|(k, _)| k.as_ref() < prefix_lower.as_str());
    for (k, ci) in &idx.binary.sorted_classes[start..] {
        if !k.starts_with(&prefix_lower) {
            break;
        }
        let cls = &idx.binary.classes[*ci as usize];
        if cls.kind == BinaryClassKind::Annotation {
            let auto_imp = make_auto_import_if_needed(idx, file_id, &cls.fqn, import_anchor);
            out.push(make_binary_class_candidate(cls, 2, auto_imp));
            ann_hits += 1;
            if ann_hits >= 60 {
                break;
            }
        }
    }
}

/// Labels in scope for `return@` / `break@` / `continue@` / `this@` / `super@` (#350):
/// explicitly declared labels whose scope contains the caret, enclosing function/type names, and
/// the implicit label of every enclosing lambda (its callee name).
fn complete_labels(
    summary: &knav_syntax::ParsedFileSummary,
    source_text: &str,
    cursor_byte: u32,
    prefix: &str,
    out: &mut CandidateCollector,
) {
    let prefix_lower = prefix.to_lowercase();
    let mut seen: FxHashSet<String> = FxHashSet::default();
    let mut push = |name: &str, out: &mut CandidateCollector| {
        if name.is_empty()
            || !seen.insert(name.to_string())
            || !matches_query(name, prefix, &prefix_lower)
        {
            return;
        }
        out.push(CompletionCandidate {
            label: name.to_string(),
            kind: CompletionKind::Keyword,
            detail: Some("label".to_string()),
            documentation: None,
            sort_priority: 0,
            is_local: false,
            is_extension: false,
            insert_text: None,
            is_snippet: false,
            is_deprecated: false,
            auto_import: None,
        });
    };

    // 1. Explicit `label@` declarations whose scope contains the caret.
    for lb in &summary.labels {
        if lb.is_declaration && lb.scope_span.contains_byte(cursor_byte) {
            push(&lb.name, out);
        }
    }
    // 2. Enclosing function/type names (`this@Outer`, `return@fun`).
    for d in &summary.decls {
        if d.full_span.contains_byte(cursor_byte) {
            push(&d.name, out);
        }
    }
    // 3. Implicit lambda labels: callee name of each enclosing `{ ... }` (bounded).
    let before = &source_text[..cursor_byte as usize];
    let bytes = before.as_bytes();
    let mut depth = 0i32;
    let mut i = bytes.len();
    let mut lambdas = 0usize;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'}' => depth += 1,
            b'{' if depth > 0 => depth -= 1,
            b'{' => {
                let pre = before[..i].trim_end();
                let chain = scan_qualifier_chain_backward(pre, pre.len());
                if let Some(name) = chain.last() {
                    let name = name.trim_end_matches("()");
                    if !name.is_empty()
                        && name.bytes().all(is_ident_byte)
                        && !matches!(name, "fun" | "class" | "object" | "if" | "when" | "else")
                    {
                        push(name, out);
                    }
                }
                lambdas += 1;
                if lambdas >= 16 {
                    break;
                }
            }
            _ => {}
        }
    }
}

/// Named-argument candidates rank by prefix coverage first, then by the callee's parameter
/// declaration order: `(9 - coverage) * 10 + min(index, 8)` is folded into the two-digit tier
/// `finish` preserves. A strictly longer common prefix with the typed query therefore beats a
/// better declaration position, while position still breaks ties among equally-covered names
/// (`windowAdaptiveInfo` over `windowSizeClass` for `windowA`).
fn named_arg_priority(index: usize, name: &str, query: &str) -> u16 {
    let coverage = common_prefix_len_ci(name, query).min(9);
    ((9 - coverage) * 10 + index.min(8)) as u16
}

/// Length of the longest common prefix, ignoring ASCII case (`win` vs `windowAdaptiveInfo` = 3).
fn common_prefix_len_ci(a: &str, b: &str) -> usize {
    a.chars()
        .zip(b.chars())
        .take_while(|(x, y)| x.eq_ignore_ascii_case(y))
        .count()
}

fn complete_named_args(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    cursor_byte: u32,
    call_ctx: &CallArgContext,
    prefix: &str,
    out: &mut CandidateCollector,
) {
    if idx.file(file_id).summary.language != SourceLanguage::Kotlin {
        return;
    }
    let Some(callee_raw) = call_ctx.callee_chain.last() else {
        return;
    };
    let callee = callee_raw.trim_end_matches("()");
    let synth = IdentOccurrence {
        name: (callee.to_string()).into(),
        span: TextSpan {
            start_byte: cursor_byte,
            end_byte: cursor_byte,
            ..TextSpan::default()
        },
        kind: if call_ctx.callee_chain.len() > 1 {
            OccKind::MemberCall
        } else {
            OccKind::Call
        },
        qualifier_chain: (call_ctx.callee_chain[..call_ctx.callee_chain.len() - 1].to_vec()).into(),
        enclosing_decl: enclosing,
        arg_count: None,
        callee_hint: None,
        qualifier_segment: false,
    };

    let resolved = resolve_occurrence_with_mode(idx, file_id, &synth, ResolveMode::Lenient)
        .or_else(|| {
            if call_ctx.callee_chain.len() == 1 {
                resolve_type_target_with_mode(idx, file_id, callee, enclosing, ResolveMode::Lenient)
            } else {
                None
            }
        });
    let prefix_lower = prefix.to_lowercase();

    match resolved {
        Some(ResolvedTarget::WorkspaceDecl(mut did)) => {
            if idx.decl(did).kind == DeclKind::TypeAlias {
                let exp = expand_typealias(
                    idx,
                    did.file,
                    &TypeExpr::parse(&idx.decl(did).fqn),
                    idx.decl(did).parent_idx,
                    ResolveMode::Lenient,
                    0,
                );
                if let Some(ResolvedTarget::WorkspaceDecl(td)) = resolve_type_target_with_mode(
                    idx,
                    did.file,
                    &exp.base,
                    idx.decl(did).parent_idx,
                    ResolveMode::Lenient,
                ) {
                    did = td;
                }
            }
            // Gather EVERY parameter list that could accept named args: the decl itself,
            // sibling overloads sharing its FQN, secondary constructors, and `operator fun invoke`.
            let mut param_sets: Vec<(String, Vec<(String, Option<String>, bool)>)> = Vec::new();
            let push_decl =
                |did: DeclId, sets: &mut Vec<(String, Vec<(String, Option<String>, bool)>)>| {
                    let dd = idx.decl(did);
                    sets.push((
                        dd.name.clone(),
                        dd.params
                            .iter()
                            .map(|p| (p.name.clone(), p.type_ref.clone(), p.has_default))
                            .collect(),
                    ));
                };
            push_decl(did, &mut param_sets);
            let members: Vec<DeclId> = idx.members_of(did).to_vec();
            for m in members {
                let md = idx.decl(m);
                if md.kind == DeclKind::Constructor || md.name == "invoke" {
                    push_decl(m, &mut param_sets);
                }
                if md.kind == DeclKind::CompanionObject {
                    for cm in idx.members_of(m).to_vec() {
                        if idx.decl(cm).name == "invoke" {
                            push_decl(cm, &mut param_sets);
                        }
                    }
                }
            }
            if let Some(sibs) = idx.fqn_to_decls.get(&idx.decl(did).fqn).cloned() {
                for sib in sibs {
                    if sib != did {
                        push_decl(sib, &mut param_sets);
                    }
                }
            }
            for (owner_name, params) in param_sets {
                let names: Vec<&str> = params.iter().map(|(n, _, _)| n.as_str()).collect();
                let consumed = call_ctx.consumed_param_indices(&names);
                for (i, (pname, ptype, pdef)) in params.into_iter().enumerate() {
                    if consumed.contains(&i)
                        || call_ctx.used_named_args.contains(&pname)
                        || !matches_query(&pname, prefix, &prefix_lower)
                    {
                        continue;
                    }
                    let ty = ptype.as_deref().unwrap_or("Any");
                    let def_suffix = if pdef { " = ..." } else { "" };
                    out.push(CompletionCandidate {
                        label: format!("{pname} ="),
                        kind: CompletionKind::Parameter,
                        detail: Some(format!("{pname}: {ty}{def_suffix}")),
                        documentation: Some(format!("Named parameter of `{owner_name}`")),
                        sort_priority: named_arg_priority(i, &pname, prefix),
                        is_local: false,
                        is_extension: false,
                        insert_text: Some(format!("{pname} = $0")),
                        is_snippet: true,
                        is_deprecated: false,
                        auto_import: None,
                    });
                }
            }
        }
        Some(ResolvedTarget::LocalVar {
            file, binding_idx, ..
        }) => {
            // `operator fun invoke` on the local's type: `val foo = Foo(); foo(x = 1)`
            let lb = &idx.file(file).summary.locals[binding_idx];
            let Some(ty) = infer_local_binding_type(idx, file, lb, enclosing, 0) else {
                return;
            };
            if let Some(ResolvedTarget::WorkspaceDecl(inv)) = resolve_member_on_type_with_mode(
                idx,
                file_id,
                &ty,
                "invoke",
                None,
                enclosing,
                ResolveMode::Lenient,
                true,
                true,
            ) {
                let d = idx.decl(inv);
                let names: Vec<&str> = d.params.iter().map(|p| p.name.as_str()).collect();
                let consumed = call_ctx.consumed_param_indices(&names);
                for (i, p) in d.params.iter().enumerate() {
                    if consumed.contains(&i)
                        || call_ctx.used_named_args.contains(&p.name)
                        || !matches_query(&p.name, prefix, &prefix_lower)
                    {
                        continue;
                    }
                    let pty = p.type_ref.as_deref().unwrap_or("Any");
                    let def_suffix = if p.has_default { " = ..." } else { "" };
                    out.push(CompletionCandidate {
                        label: format!("{} =", p.name),
                        kind: CompletionKind::Parameter,
                        detail: Some(format!("{}: {pty}{def_suffix}", p.name)),
                        documentation: Some(format!("Named parameter of `{}.invoke`", d.name)),
                        sort_priority: named_arg_priority(i, &p.name, prefix),
                        is_local: false,
                        is_extension: false,
                        insert_text: Some(format!("{} = $0", p.name)),
                        is_snippet: true,
                        is_deprecated: false,
                        auto_import: None,
                    });
                }
            }
        }
        Some(ResolvedTarget::BinarySymbol { fqn, member_name, ..}) => {
            let Some(cls) = idx.binary.lookup_fqn(&fqn) else {
                return;
            };
            if let Some(mname) = member_name {
                // Collect decoded Kotlin `@Metadata` named params across ALL overloads of `mname`
                let mut members_to_check: Vec<(&BinaryClass, &BinaryMember)> = cls
                    .members
                    .iter()
                    .filter(|m| m.is_method() && &*m.name == mname)
                    .map(|m| (cls, m))
                    .collect();
                if cls.kind == BinaryClassKind::FileFacade {
                    for (fcls, fmem) in idx.binary.lookup_facade_member(&cls.package, &mname) {
                        if fcls.fqn != cls.fqn && fmem.is_method() {
                            members_to_check.push((fcls, fmem));
                        }
                    }
                }
                for (owner_cls, m) in members_to_check {
                    let names: Vec<&str> = m.param_names().iter().map(|n| &**n).collect();
                    let consumed = call_ctx.consumed_param_indices(&names);
                    for (i, pname) in m.param_names().iter().enumerate() {
                        if pname.is_empty()
                            || consumed.contains(&i)
                            || call_ctx.used_named_args.contains(&**pname)
                            || !matches_query(pname, prefix, &prefix_lower)
                        {
                            continue;
                        }
                        let ty = m
                            .param_types()
                            .get(i)
                            .map(|t| knav_binary::format_binary_type_display(t))
                            .unwrap_or_else(|| "Any".to_string());
                        let def_suffix = if m.param_has_default(i) { " = ..." } else { "" };
                        out.push(CompletionCandidate {
                            label: format!("{pname} ="),
                            kind: CompletionKind::Parameter,
                            detail: Some(format!("{pname}: {ty}{def_suffix}")),
                            documentation: Some(format!(
                                "Named parameter of `{}.{}`",
                                owner_cls.simple_name, m.name
                            )),
                            sort_priority: named_arg_priority(i, pname, prefix),
                            is_local: false,
                            is_extension: false,
                            insert_text: Some(format!("{pname} = $0")),
                            is_snippet: true,
                            is_deprecated: false,
                            auto_import: None,
                        });
                    }
                }
            } else {
                // Binary Kotlin constructor parameters (`ctor_params` from `@Metadata`)
                for ctor in &cls.ctor_params {
                    let names: Vec<&str> = ctor.iter().map(|p| p.name.as_str()).collect();
                    let consumed = call_ctx.consumed_param_indices(&names);
                    for (i, p) in ctor.iter().enumerate() {
                        if p.name.is_empty()
                            || consumed.contains(&i)
                            || call_ctx.used_named_args.contains(&p.name)
                            || !matches_query(&p.name, prefix, &prefix_lower)
                        {
                            continue;
                        }
                        let ty = knav_binary::format_binary_type_display(&p.ty);
                        let def_suffix = if p.has_default { " = ..." } else { "" };
                        out.push(CompletionCandidate {
                            label: format!("{} =", p.name),
                            kind: CompletionKind::Parameter,
                            detail: Some(format!("{}: {ty}{def_suffix}", p.name)),
                            documentation: Some(format!("Parameter of `{}`", cls.simple_name)),
                            sort_priority: named_arg_priority(i, &p.name, prefix),
                            is_local: false,
                            is_extension: false,
                            insert_text: Some(format!("{} = $0", p.name)),
                            is_snippet: true,
                            is_deprecated: false,
                            auto_import: None,
                        });
                    }
                }
                // Java `@interface` annotation attributes are zero-arg non-static methods!
                if cls.kind == BinaryClassKind::Annotation {
                    for (i, m) in cls.members.iter().enumerate() {
                        if m.is_method()
                            && !m.is_static()
                            && m.param_types().is_empty()
                            && !matches!(
                                &*m.name,
                                "annotationType" | "equals" | "hashCode" | "toString"
                            )
                            && !call_ctx.used_named_args.contains(&*m.name)
                            && matches_query(&m.name, prefix, &prefix_lower)
                        {
                            let ty = knav_binary::format_binary_type_display(&m.return_type);
                            out.push(CompletionCandidate {
                                label: format!("{} =", m.name),
                                kind: CompletionKind::Parameter,
                                detail: Some(format!("{}: {ty}", m.name)),
                                documentation: Some(format!(
                                    "Annotation attribute of `@{}`",
                                    cls.simple_name
                                )),
                                sort_priority: named_arg_priority(i, &m.name, prefix),
                                is_local: false,
                                is_extension: false,
                                insert_text: Some(format!("{} = $0", m.name)),
                                is_snippet: true,
                                is_deprecated: false,
                                auto_import: None,
                            });
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// True when the caret sits inside a lambda body that takes no explicit parameters, so the
/// implicit `it` parameter is in scope.
///
/// This is a textual recovery for incomplete buffers: tree-sitter drops an unclosed lambda at
/// EOF, so its `LocalBinding` never reaches the summary while the user is still typing inside
/// it. It only answers "is there an enclosing lambda without a parameter header", which is
/// exactly the condition under which Kotlin binds `it`.
fn implicit_it_in_lambda(text: &str, cursor_byte: u32) -> bool {
    let cursor = (cursor_byte as usize).min(text.len());
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut i = cursor;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'}' => depth += 1,
            b'{' if depth > 0 => depth -= 1,
            b'{' => {
                let body = &text[i + 1..cursor];
                if lambda_has_explicit_params(body) {
                    return false;
                }
                return looks_like_lambda_header(text[..i].trim_end());
            }
            _ => {}
        }
    }
    false
}

/// Does the text between `{` and the caret declare lambda parameters (`{ a, b -> ... }`)?
fn lambda_has_explicit_params(body: &str) -> bool {
    let bytes = body.as_bytes();
    let mut depth = 0i32;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'{' | b'}' | b';' if depth <= 0 => return false,
            b'-' if depth <= 0 && bytes.get(i + 1) == Some(&b'>') => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

/// Is `pre` (the text before an opening `{`) a lambda introducer rather than a block body?
fn looks_like_lambda_header(pre: &str) -> bool {
    let Some(last) = pre.chars().last() else {
        return false;
    };
    // Word immediately before the brace (or before the call's argument list).
    fn tail_word(head: &str) -> &str {
        head.rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()
            .unwrap_or("")
    }
    let is_block_keyword = |word: &str| -> bool {
        matches!(
            word,
            "if" | "for"
                | "while"
                | "when"
                | "catch"
                | "else"
                | "try"
                | "finally"
                | "do"
                | "init"
                | "constructor"
                | "class"
                | "object"
                | "interface"
                | "fun"
        )
    };
    match last {
        ')' => {
            let bytes = pre.as_bytes();
            let mut depth = 0i32;
            let mut open = None;
            for i in (0..bytes.len()).rev() {
                match bytes[i] {
                    b')' => depth += 1,
                    b'(' => {
                        depth -= 1;
                        if depth == 0 {
                            open = Some(i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(open) = open else {
                return false;
            };
            let head = pre[..open].trim_end();
            let word = tail_word(head);
            if is_block_keyword(word) {
                return false;
            }
            // `fun name(...)` / `class Name(...)`: the keyword is one word further left.
            let mut words = head.split_whitespace().rev();
            let _ = words.next();
            !words
                .next()
                .is_some_and(|kw| matches!(kw, "fun" | "class" | "interface" | "object"))
        }
        '=' | ',' | '(' | '[' | ':' | '>' => true,
        c if c.is_alphanumeric() || c == '_' => !is_block_keyword(tail_word(pre)),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn complete_identifier(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    enclosing: Option<u32>,
    cursor_byte: u32,
    prefix: &str,
    import_anchor: &ImportAnchor,
    code_mask: Option<&[bool]>,
    out: &mut CandidateCollector,
) {
    let file = idx.file(file_id);
    let prefix_lower = prefix.to_lowercase();
    // 0. Expected-type contextual values (enum entries, sealed subtypes, companion constants, booleans)
    let expected_type = infer_expected_type_at_cursor(
        idx,
        file_id,
        source_text,
        cursor_byte,
        enclosing,
        code_mask,
    );
    let expected_simple = expected_type.as_ref().map(|t| t.simple_base().to_string());
    out.set_expected_type(expected_simple.as_deref());
    if let Some(ref exp_ty) = expected_type {
        complete_expected_type_values(
            idx,
            file_id,
            enclosing,
            exp_ty,
            prefix,
            &prefix_lower,
            import_anchor,
            out,
        );
    }

    // 1. Locals & parameters in scope, ordered innermost-scope first and latest-declared first
    // within the same scope (#511). Distinct scope widths assign sub-tiers within 0..=11
    // (3 recency slots per depth across 4 depths; shifted to 20..=31 when an expected type is
    // present and does not match) so inner-scope locals always outrank outer-scope locals even
    // with many siblings, while staying strictly ahead of receivers (32+) and imports (65+).
    let mut visible_locals: Vec<&knav_syntax::LocalBinding> = file
        .summary
        .locals
        .iter()
        .filter(|lb| {
            lb.scope_span.contains_byte(cursor_byte)
                && cursor_byte >= lb.visible_from_byte
                && local_allowed_at(lb, cursor_byte)
                && matches_prefix(&lb.name, &prefix_lower)
        })
        .collect();
    visible_locals.sort_by_key(|lb| {
        (
            lb.scope_span.end_byte.saturating_sub(lb.scope_span.start_byte),
            std::cmp::Reverse(lb.decl_span.end_byte),
        )
    });
    let mut scope_lens: Vec<u32> = visible_locals
        .iter()
        .map(|lb| lb.scope_span.end_byte.saturating_sub(lb.scope_span.start_byte))
        .collect();
    scope_lens.dedup();
    let mut seen_in_depth = [0u16; 4];
    for lb in visible_locals {
        let lb_len = lb.scope_span.end_byte.saturating_sub(lb.scope_span.start_byte);
        let depth = scope_lens
            .iter()
            .position(|&len| len == lb_len)
            .unwrap_or(0)
            .min(3);
        let recency = seen_in_depth[depth].min(2);
        seen_in_depth[depth] = seen_in_depth[depth].saturating_add(1);
        let local_subtier = (depth as u16) * 3 + recency;
        let ty_expr = find_smart_cast(&file.summary.smart_casts, &lb.name, cursor_byte)
            .map(|sc| TypeExpr::parse(&sc.cast_type))
            .or_else(|| infer_local_binding_type(idx, file_id, lb, enclosing, 0));
        let ty_str = ty_expr.as_ref().map(|t| t.format());
        let prio = match (&expected_simple, &ty_expr) {
            (Some(exp_s), Some(t)) if t.simple_base() == exp_s => local_subtier,
            (Some(_), _) => 20 + local_subtier,
            (None, _) => local_subtier,
        };
        out.push(CompletionCandidate {
            label: lb.name.clone(),
            kind: if lb.is_param {
                CompletionKind::Parameter
            } else {
                CompletionKind::Variable
            },
            detail: ty_str,
            documentation: None,
            sort_priority: prio,
            is_local: true,
            is_extension: false,
            insert_text: None,
            is_snippet: false,
            is_deprecated: false,
            auto_import: None,
        });
    }

    // 1b. Implicit lambda `it` recovered textually for an incomplete buffer: the unclosed
    // lambda at EOF has no summary scope, but Kotlin still binds `it` inside it.
    let has_it_in_scope = file.summary.locals.iter().any(|l| {
        l.name == "it"
            && l.scope_span.contains_byte(cursor_byte)
            && cursor_byte >= l.visible_from_byte
            && local_allowed_at(l, cursor_byte)
    });
    if !has_it_in_scope
        && matches_prefix("it", &prefix_lower)
        && implicit_it_in_lambda(source_text, cursor_byte)
    {
        out.push(CompletionCandidate {
            label: "it".to_string(),
            kind: CompletionKind::Variable,
            detail: None,
            documentation: None,
            sort_priority: 0,
            is_local: true,
            is_extension: false,
            insert_text: None,
            is_snippet: false,
            is_deprecated: false,
            auto_import: None,
        });
    }

    // 2. Implicit lambda receivers in scope (`with(x) { }`, `x.apply/run { }`, Compose receiver
    // lambdas), innermost first with stride-3 depth tiers (32, 35, 38) so direct/supertype/Any
    // offsets (+0/+1/+2) never collide across depths or with enclosing-class members (44+) (#511).
    for (depth, recv) in enclosing_lambda_receiver_types(
        idx,
        file_id,
        enclosing,
        Some(cursor_byte),
        ResolveMode::Lenient,
    )
    .into_iter()
    .enumerate()
    {
        let base_prio = 32 + (depth.min(2) as u8) * 3;
        collect_members_for_type(
            idx,
            file_id,
            enclosing,
            cursor_byte,
            &recv,
            prefix,
            &prefix_lower,
            false,
            false,
            false,
            base_prio,
            import_anchor,
            expected_type.as_ref(),
            out,
        );
    }

    // 2b. Enclosing extension receiver (tier 41) & enclosing class/supertype members (tiers 44..=56)
    if let Some(ext_recv) = enclosing_extension_receiver(idx, file_id, enclosing) {
        let ty = TypeExpr::parse(&ext_recv);
        collect_members_for_type(
            idx,
            file_id,
            enclosing,
            cursor_byte,
            &ty,
            prefix,
            &prefix_lower,
            false,
            false,
            false,
            41,
            import_anchor,
            expected_type.as_ref(),
            out,
        );
    }
    let inst_chain = enclosing_instance_type_chain(idx, file_id, enclosing);
    for (depth, &enc_ty) in inst_chain.iter().enumerate() {
        let base_prio = 44 + (depth.min(2) as u8) * 3;
        collect_workspace_type_members(
            idx,
            file_id,
            enclosing,
            enc_ty,
            &prefix_lower,
            true,
            false,
            false,
            base_prio,
            expected_type.as_ref(),
            out,
        );
    }
    for (depth, outer) in enclosing_type_chain(idx, file_id, enclosing)
        .into_iter()
        .filter(|outer| !inst_chain.contains(outer))
        .enumerate()
    {
        let base_prio = 53 + (depth.min(1) as u8) * 3;
        collect_workspace_type_members(
            idx,
            file_id,
            enclosing,
            outer,
            &prefix_lower,
            true,
            true,
            false,
            base_prio,
            expected_type.as_ref(),
            out,
        );
    }

    // 3. Explicitly imported symbols & same-package declarations (tier 65; same-file 60)
    for imp in &file.summary.imports {
        if imp.is_wildcard {
            // Workspace symbols in wildcard-imported package
            for_each_pkg_matching_decl(idx, &imp.path, prefix, &prefix_lower, |did| {
                if is_decl_visible_from(idx, file_id, enclosing, did) {
                    let d = idx.decl(did);
                    if d.receiver_type.is_none() {
                        out.push(make_workspace_decl_candidate(d, 65, None, false, idx.file(file_id).summary.language));
                    }
                }
            });
            // Binary symbols in wildcard-imported package (O(1) map lookup)
            for cls in idx.binary.lookup_package_classes(&imp.path) {
                if matches_query(&cls.simple_name, prefix, &prefix_lower) {
                    out.push(make_binary_class_candidate(cls, 65, None));
                }
            }
            for (cls, m) in idx.binary.lookup_package_facade_members(&imp.path) {
                if m.receiver_type.is_none() && matches_query(&m.name, prefix, &prefix_lower) {
                    out.push(make_binary_member_candidate(cls, m, 65, None, false));
                }
            }
            continue;
        }
        let local_name = imp
            .alias
            .as_deref()
            .or_else(|| imp.path.rsplit('.').next())
            .unwrap_or("");
        if !matches_query(local_name, prefix, &prefix_lower) {
            continue;
        }
        if let Some(decls) = idx.fqn_to_decls.get(&imp.path) {
            if let Some(&did) = decls.first() {
                let d = idx.decl(did);
                out.push(apply_import_alias(
                    make_workspace_decl_candidate(d, 65, None, false, idx.file(file_id).summary.language),
                    local_name,
                ));
                continue;
            }
        }
        let n0 = out.items.len();
        if let Some(bcls) = idx.binary.lookup_fqn(&imp.path) {
            out.push(apply_import_alias(
                make_binary_class_candidate(bcls, 65, None),
                local_name,
            ));
        } else if let Some((pkg_or_owner, mname)) = imp.path.rsplit_once('.') {
            if let Some((bcls, bmem)) = idx.binary.lookup_facade_member(pkg_or_owner, mname).first()
            {
                out.push(apply_import_alias(
                    make_binary_member_candidate(bcls, bmem, 65, None, false),
                    local_name,
                ));
            } else if let Some(owner_cls) = idx.binary.lookup_fqn(pkg_or_owner) {
                if let Some(bmem) = owner_cls
                    .members
                    .iter()
                    .find(|m| &*m.name == mname && (m.is_static() || m.is_enum_entry()))
                {
                    out.push(apply_import_alias(
                        make_binary_member_candidate(owner_cls, bmem, 65, None, false),
                        local_name,
                    ));
                }
            }
        }
        if out.items.len() == n0 {
            fallback_import_candidate(local_name, &imp.path, 62, out);
        }
    }

    for_each_pkg_matching_decl(
        idx,
        &file.summary.package,
        prefix,
        &prefix_lower,
        |did| {
            if is_decl_visible_from(idx, file_id, enclosing, did) {
                let d = idx.decl(did);
                if d.receiver_type.is_none() {
                    // A declaration that lives in the file being edited is closer than an
                    // imported one: it needs no import and is the symbol the author is
                    // working on (`TestKeySecond` over an imported `Test`).
                    let prio = if did.file == file_id { 60 } else { 65 };
                    out.push(make_workspace_decl_candidate(d, prio, None, false, idx.file(file_id).summary.language));
                }
            }
        },
    );

    // 4. Implicit Kotlin stdlib builtins & core types / Java java.lang types (tier 65)
    if file.summary.language == SourceLanguage::Kotlin {
        for &pkg in default_import_packages(SourceLanguage::Kotlin) {
            if let Some(bcls) = idx.binary.lookup_fqn(&format!("{pkg}.BuiltinsKt")) {
                for m in &bcls.members {
                    if m.receiver_type.is_none() && matches_query(&m.name, prefix, &prefix_lower) {
                        out.push(make_binary_member_candidate(bcls, m, 65, None, false));
                    }
                }
            }
        }
        const KOTLIN_CORE_TYPES: &[(&str, &str)] = &[
            ("Any", "kotlin.Any"),
            ("Unit", "kotlin.Unit"),
            ("Nothing", "kotlin.Nothing"),
            ("Boolean", "kotlin.Boolean"),
            ("Byte", "kotlin.Byte"),
            ("Short", "kotlin.Short"),
            ("Int", "kotlin.Int"),
            ("Long", "kotlin.Long"),
            ("Float", "kotlin.Float"),
            ("Double", "kotlin.Double"),
            ("Char", "kotlin.Char"),
            ("String", "kotlin.String"),
            ("Number", "kotlin.Number"),
            ("CharSequence", "kotlin.CharSequence"),
            ("Comparable", "kotlin.Comparable"),
            ("Throwable", "kotlin.Throwable"),
            ("Exception", "kotlin.Exception"),
            ("RuntimeException", "kotlin.RuntimeException"),
            (
                "IllegalArgumentException",
                "kotlin.IllegalArgumentException",
            ),
            ("IllegalStateException", "kotlin.IllegalStateException"),
            ("Pair", "kotlin.Pair"),
            ("Triple", "kotlin.Triple"),
            ("Lazy", "kotlin.Lazy"),
            ("Result", "kotlin.Result"),
            ("Array", "kotlin.Array"),
            ("IntArray", "kotlin.IntArray"),
            ("LongArray", "kotlin.LongArray"),
            ("FloatArray", "kotlin.FloatArray"),
            ("DoubleArray", "kotlin.DoubleArray"),
            ("ByteArray", "kotlin.ByteArray"),
            ("BooleanArray", "kotlin.BooleanArray"),
            ("List", "kotlin.collections.List"),
            ("MutableList", "kotlin.collections.MutableList"),
            ("Set", "kotlin.collections.Set"),
            ("MutableSet", "kotlin.collections.MutableSet"),
            ("Map", "kotlin.collections.Map"),
            ("MutableMap", "kotlin.collections.MutableMap"),
            ("Collection", "kotlin.collections.Collection"),
            ("MutableCollection", "kotlin.collections.MutableCollection"),
            ("Iterable", "kotlin.collections.Iterable"),
            ("Sequence", "kotlin.sequences.Sequence"),
            ("Regex", "kotlin.text.Regex"),
            ("StringBuilder", "kotlin.text.StringBuilder"),
            ("IntRange", "kotlin.ranges.IntRange"),
        ];
        for &(name, fqn) in KOTLIN_CORE_TYPES {
            if matches_query(name, prefix, &prefix_lower) {
                out.push(CompletionCandidate {
                    label: name.to_string(),
                    kind: CompletionKind::Class,
                    detail: Some(fqn.to_string()),
                    documentation: None,
                    sort_priority: 65,
                    is_local: false,
                    is_extension: false,
                    insert_text: None,
                    is_snippet: false,
                    is_deprecated: false,
                    auto_import: None,
                });
            }
        }
    } else {
        const JAVA_LANG_TYPES: &[(&str, &str)] = &[
            ("Object", "java.lang.Object"),
            ("String", "java.lang.String"),
            ("Integer", "java.lang.Integer"),
            ("Long", "java.lang.Long"),
            ("Boolean", "java.lang.Boolean"),
            ("Double", "java.lang.Double"),
            ("Float", "java.lang.Float"),
            ("Character", "java.lang.Character"),
            ("Number", "java.lang.Number"),
            ("Throwable", "java.lang.Throwable"),
            ("Exception", "java.lang.Exception"),
            ("RuntimeException", "java.lang.RuntimeException"),
            ("Runnable", "java.lang.Runnable"),
            ("System", "java.lang.System"),
            ("Math", "java.lang.Math"),
            ("StringBuilder", "java.lang.StringBuilder"),
            ("Class", "java.lang.Class"),
            ("Override", "java.lang.Override"),
        ];
        for &(name, fqn) in JAVA_LANG_TYPES {
            if matches_query(name, prefix, &prefix_lower) {
                out.push(CompletionCandidate {
                    label: name.to_string(),
                    kind: CompletionKind::Class,
                    detail: Some(fqn.to_string()),
                    documentation: None,
                    sort_priority: 65,
                    is_local: false,
                    is_extension: false,
                    insert_text: None,
                    is_snippet: false,
                    is_deprecated: false,
                    auto_import: None,
                });
            }
        }
    }

    // 5. Auto-import workspace & binary candidates when user typed >= 2 chars (tier 75)
    if prefix_lower.len() >= 2 {
        let from_mod = file.module_id;
        let mut ws_hits: Vec<(u32, DeclId)> = Vec::new();
        for_each_matching_decl(idx, prefix, &prefix_lower, |did| {
            let d = idx.decl(did);
            if d.parent_idx.is_some() && !d.kind.is_type() {
                return;
            }
            if d.receiver_type.is_some() || !is_decl_visible_from(idx, file_id, enclosing, did) {
                return;
            }
            let rank = idx
                .project
                .module_rank(from_mod, idx.file(did.file).module_id);
            ws_hits.push((rank, did));
        });
        ws_hits.sort_by_key(|&(rank, _)| rank);
        for (_, did) in ws_hits.into_iter().take(60) {
            let d = idx.decl(did);
            let auto_imp = make_auto_import_if_needed(idx, file_id, &d.fqn, import_anchor);
            let prio = if auto_imp.is_some() { 75 } else { 65 };
            out.push(make_workspace_decl_candidate(d, prio, auto_imp, false, idx.file(file_id).summary.language));
        }

        // Kotlin/JVM default-import packages BEFORE the capped global prefix search so
        // `InterruptedException` / `AnnotationTarget` are never truncated out.
        for &pkg in default_import_packages(file.summary.language) {
            for bcls in idx.binary.lookup_package_classes(pkg) {
                if bcls.simple_name.contains('$') {
                    continue;
                }
                if matches_query(&bcls.simple_name, prefix, &prefix_lower) {
                    out.push(make_binary_class_candidate(bcls, 65, None));
                }
            }
        }

        // Binary classes via O(log N) prefix search (+ camelCase first-word fallback)
        let mut bin_classes = idx.binary.lookup_classes_by_prefix(&prefix_lower, 60);
        if bin_classes.len() < 15 {
            if let Some(first_word) = first_camel_word_lower(prefix) {
                for bcls in idx.binary.lookup_classes_by_prefix(&first_word, 250) {
                    if matches_query(&bcls.simple_name, prefix, &prefix_lower) {
                        bin_classes.push(bcls);
                    }
                }
            }
        }
        for bcls in bin_classes {
            if bcls.simple_name.contains('$') {
                continue;
            }
            let auto_imp = make_auto_import_if_needed(idx, file_id, &bcls.fqn, import_anchor);
            let prio = if auto_imp.is_some() { 75 } else { 65 };
            out.push(make_binary_class_candidate(bcls, prio, auto_imp));
        }

        // Binary FileFacade top-level functions (e.g. `Row`, `Column`, `Box`, `Text`, `LaunchedEffect`, `remember`)
        let mut bin_facades = idx.binary.lookup_facade_by_prefix(&prefix_lower, 60);
        if bin_facades.len() < 15 {
            if let Some(first_word) = first_camel_word_lower(prefix) {
                for (bcls, bmem) in idx.binary.lookup_facade_by_prefix(&first_word, 250) {
                    if matches_query(&bmem.name, prefix, &prefix_lower) {
                        bin_facades.push((bcls, bmem));
                    }
                }
            }
        }
        for (bcls, bmem) in bin_facades {
            if bmem.receiver_type.is_some() {
                continue;
            }
            let fqn = format!("{}.{}", bcls.package, bmem.name);
            let auto_imp = make_auto_import_if_needed(idx, file_id, &fqn, import_anchor);
            let prio = if auto_imp.is_some() { 75 } else { 65 };
            out.push(make_binary_member_candidate(
                bcls, bmem, prio, auto_imp, false,
            ));
        }
    }

    // 6. Language keywords (tier 85)
    if prefix_lower.len() >= 2 {
        let keywords: &[&str] = match file.summary.language {
            SourceLanguage::Kotlin => &[
                "val",
                "var",
                "fun",
                "class",
                "interface",
                "object",
                "data",
                "sealed",
                "enum",
                "override",
                "private",
                "internal",
                "protected",
                "public",
                "suspend",
                "inline",
                "return",
                "when",
                "if",
                "else",
                "for",
                "while",
                "try",
                "catch",
                "finally",
                "throw",
                "companion",
                "lateinit",
                "by",
                "typealias",
                "expect",
                "actual",
                "import",
                "package",
                "this",
                "super",
                "null",
                "true",
                "false",
            ],
            SourceLanguage::Java => &[
                "public",
                "private",
                "protected",
                "static",
                "final",
                "class",
                "interface",
                "enum",
                "record",
                "extends",
                "implements",
                "return",
                "void",
                "new",
                "try",
                "catch",
                "finally",
                "throw",
                "throws",
                "import",
                "package",
                "this",
                "super",
                "null",
                "true",
                "false",
                "switch",
                "case",
                "default",
                "while",
                "for",
                "if",
                "else",
            ],
        };
        for &kw in keywords {
            if matches_prefix(kw, &prefix_lower) {
                out.push(CompletionCandidate {
                    label: kw.to_string(),
                    kind: CompletionKind::Keyword,
                    detail: None,
                    documentation: None,
                    sort_priority: 85,
                    is_local: false,
                    is_extension: false,
                    insert_text: None,
                    is_snippet: false,
                    is_deprecated: false,
                    auto_import: None,
                });
            }
        }
    }
}

fn java_getter_to_prop(name: &str) -> Option<String> {
    if let Some(rest) = name.strip_prefix("get") {
        let mut chars = rest.chars();
        let first = chars.next()?;
        if first.is_ascii_uppercase() {
            let mut out = String::with_capacity(rest.len());
            out.push(first.to_ascii_lowercase());
            out.push_str(chars.as_str());
            return Some(out);
        }
    }
    None
}

fn strip_override_header(trimmed_line: &str) -> Option<CursorContext> {
    let mut s = trimmed_line;
    for vis in ["public ", "protected ", "internal ", "private "] {
        if let Some(r) = s.strip_prefix(vis) {
            s = r.trim_start();
            break;
        }
    }
    let rest = s.strip_prefix("override ")?.trim_start();
    // Do not trigger once user is past the member name (inside params, return type, or initializer)
    if rest.contains('(') || rest.contains(':') || rest.contains('=') || rest.contains('{') {
        return None;
    }
    let (has_suspend, rest) = if let Some(r) = rest.strip_prefix("suspend ") {
        (true, r.trim_start())
    } else {
        (false, rest)
    };
    let (filter, prefix) = if let Some(r) = rest.strip_prefix("fun ") {
        (OverrideFilter::FunOnly, r.trim_start())
    } else if let Some(r) = rest.strip_prefix("val ") {
        (OverrideFilter::ValOnly, r.trim_start())
    } else if let Some(r) = rest.strip_prefix("var ") {
        (OverrideFilter::VarOnly, r.trim_start())
    } else {
        (OverrideFilter::Any, rest)
    };
    if !prefix.bytes().all(is_ident_byte) {
        return None;
    }
    Some(CursorContext::Override {
        filter,
        has_suspend,
        prefix: prefix.to_string(),
    })
}

/// Java equivalent of `strip_override_header`: `@Override public ` (with any modifier order)
/// while typing an override stub. Only triggers at end-of-line to avoid hijacking return types.
fn strip_java_override_header(trimmed_line: &str) -> Option<CursorContext> {
    let mut s = trimmed_line;
    let mut saw_override = false;
    while let Some(rest) = s.trim_start().strip_prefix('@') {
        let name_end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
            .unwrap_or(rest.len());
        if rest[..name_end].ends_with("Override") {
            saw_override = true;
        }
        s = &rest[name_end..];
    }
    if !saw_override {
        return None;
    }
    let mut rest = s.trim_start();
    loop {
        let mut changed = false;
        for m in [
            "public",
            "protected",
            "private",
            "static",
            "final",
            "abstract",
            "synchronized",
            "native",
            "default",
            "strictfp",
        ] {
            if let Some(r) = rest.strip_prefix(m) {
                if r.is_empty() || r.starts_with(char::is_whitespace) {
                    rest = r.trim_start();
                    changed = true;
                    break;
                }
            }
        }
        if !changed {
            break;
        }
    }
    // Accept an optional return type and a partially typed member name:
    // `@Override public ` / `@Override public void ` / `@Override public void on` /
    // `@Override public List<String> ge`. A lone type token is not a member prefix.
    let rest = rest.trim();
    let last = rest.split_whitespace().next_back().unwrap_or("");
    let single_token = rest.split_whitespace().count() <= 1;
    let prefix = if last.is_empty()
        || !last.bytes().all(is_ident_byte)
        || is_java_type_word(last)
        || (single_token && last.starts_with(char::is_uppercase))
    {
        String::new()
    } else {
        last.to_string()
    };
    Some(CursorContext::Override {
        filter: OverrideFilter::Any,
        has_suspend: false,
        prefix,
    })
}

/// Java type/keyword tokens that are never a member-name prefix.
fn is_java_type_word(word: &str) -> bool {
    matches!(
        word,
        "void"
            | "int"
            | "long"
            | "short"
            | "byte"
            | "char"
            | "boolean"
            | "float"
            | "double"
    )
}

/// Kotlin display type -> Java display type for override stubs (`Int?` -> `int`, `Unit` -> `void`).
fn java_type_display(raw: &str) -> String {
    let s = raw.trim().trim_end_matches('?').trim();
    match s {
        "Unit" | "Void" => "void".to_string(),
        "Int" => "int".to_string(),
        "Long" => "long".to_string(),
        "Short" => "short".to_string(),
        "Byte" => "byte".to_string(),
        "Char" => "char".to_string(),
        "Boolean" => "boolean".to_string(),
        "Float" => "float".to_string(),
        "Double" => "double".to_string(),
        "Any" => "Object".to_string(),
        _ => s.to_string(),
    }
}

/// Render a Java method override stub: `public void onDraw(Canvas canvas) { ... }` (#348).
fn java_override_method(
    visibility: &str,
    name: &str,
    type_params: &[String],
    ret: &str,
    params: &[(String, String, bool)],
) -> String {
    let tp = if type_params.is_empty() {
        String::new()
    } else {
        format!("<{}> ", type_params.join(", "))
    };
    let params_str = params
        .iter()
        .map(|(ty, pname, vararg)| {
            if *vararg {
                format!("{ty}... {pname}")
            } else {
                format!("{ty} {pname}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("{visibility}{tp}{ret} {name}({params_str}) {{\n    $0\n}}")
}

/// Render a Java field override stub: `public Foo bar;` (#348).
fn java_override_field(visibility: &str, name: &str, ty: &str) -> String {
    format!("{visibility}{ty} {name};")
}
/// Identity of a member already declared in the class, used to suppress duplicate override
/// stubs. Overloads are distinct members, so the key carries the erased parameter type list
/// (arity alone would collapse `render(State)` and `render(State, Boolean)`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DeclaredMember {
    name: String,
    is_fn: bool,
    /// Erased parameter type bases. An empty entry is a wildcard (raw-text fallback).
    params: Vec<String>,
}

impl DeclaredMember {
    fn from_decl(md: &DeclSummary) -> Self {
        let is_fn = md.kind == DeclKind::Function;
        Self {
            name: md.name.clone(),
            is_fn,
            params: if is_fn {
                md.params
                    .iter()
                    .map(|p| erased_type_base(p.type_ref.as_deref().unwrap_or("Any")))
                    .collect()
            } else {
                Vec::new()
            },
        }
    }

    fn matches(
        &self,
        name: &str,
        is_fn: bool,
        params: &[String],
        type_params: &[String],
    ) -> bool {
        if self.name != name || self.is_fn != is_fn || self.params.len() != params.len() {
            return false;
        }
        self.params.iter().zip(params).all(|(declared, sup)| {
            declared.is_empty()
                || declared == sup
                || is_type_variable(declared, type_params)
                || is_type_variable(sup, type_params)
        })
    }
}

/// Base type name with generic arguments and nullability erased (`List<String>?` -> `List`).
fn erased_type_base(raw: &str) -> String {
    let base = TypeExpr::parse(raw).base;
    let base = base.trim().trim_end_matches('?').trim();
    base.rsplit('.').next().unwrap_or(base).to_string()
}

fn is_type_variable(name: &str, type_params: &[String]) -> bool {
    let t = name.trim_end_matches('?').trim();
    type_params
        .iter()
        .any(|tp| tp.split(':').next().unwrap_or(tp).trim() == t)
        || (t.len() == 1 && t.chars().next().is_some_and(|c| c.is_ascii_uppercase()))
}

/// Arity of a raw `fun name(...)` fragment, as wildcard parameter entries.
fn wildcard_params(after_fun: &str) -> Vec<String> {
    let Some(open) = after_fun.find('(') else {
        return Vec::new();
    };
    let bytes = after_fun.as_bytes();
    let mut depth = 0i32;
    let mut arity = if after_fun[open + 1..].trim_start().starts_with(')') {
        0
    } else {
        1
    };
    for i in open..bytes.len() {
        match bytes[i] {
            b'(' | b'<' | b'[' => depth += 1,
            b')' | b'>' | b']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            b',' if depth == 1 => arity += 1,
            _ => {}
        }
    }
    vec![String::new(); arity]
}

#[allow(clippy::too_many_arguments)]
fn complete_override(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    cursor_byte: u32,
    enclosing: Option<u32>,
    filter: OverrideFilter,
    has_suspend: bool,
    prefix: &str,
    lang: SourceLanguage,
    out: &mut CandidateCollector,
) {
    // Always find the innermost unclosed `{` before cursor to detect incomplete class headers
    // (when tree-sitter turns `class Foo : Bar { override \n }` into an ERROR node).
    let open_brace_byte: Option<u32> = {
        let bytes = source_text.as_bytes();
        let mut i = (cursor_byte as usize).min(bytes.len());
        let mut depth = 0i32;
        let mut found = None;
        while i > 0 {
            i -= 1;
            match bytes[i] {
                b'}' => depth += 1,
                b'{' => {
                    if depth == 0 {
                        found = Some(i as u32);
                        break;
                    }
                    depth -= 1;
                }
                _ => {}
            }
        }
        found
    };

    let enc_did = enclosing_type_decl(idx, file_id, enclosing);
    // Java stubs must use Java syntax and only add `public ` when the line has no visibility yet.
    let is_java = lang == SourceLanguage::Java;
    let line_start = source_text[..(cursor_byte as usize).min(source_text.len())]
        .rfind('\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    let line_before_cursor = &source_text[line_start..(cursor_byte as usize).min(source_text.len())];
    let java_visibility = if is_java
        && !["public ", "protected ", "private "]
            .iter()
            .any(|v| line_before_cursor.contains(v))
    {
        "public "
    } else {
        ""
    };
    let mut already_declared: FxHashSet<DeclaredMember> = FxHashSet::default();
    let mut visited_ws: FxHashSet<DeclId> = FxHashSet::default();
    let mut visited_bin: FxHashSet<String> = FxHashSet::default();
    let mut ws_queue: std::collections::VecDeque<(DeclId, TypeExpr)> =
        std::collections::VecDeque::new();
    let mut bin_queue: std::collections::VecDeque<(String, TypeExpr)> =
        std::collections::VecDeque::new();
    // Per-request source cache for the supertype walk: each file is read at most once.
    let mut supertype_text: SupertypeTextCache = SupertypeTextCache::default();
    let prefix_lower = prefix.to_lowercase();

    let mut supertype_names: Vec<String> = Vec::new();
    let mut supertype_scope: Option<u32> = enclosing;

    if let Some(edid) = enc_did {
        visited_ws.insert(edid);
        let enc_decl = idx.decl(edid);
        supertype_names.extend(enc_decl.supertypes.iter().cloned());
        supertype_scope = enc_decl.parent_idx;
        for &mid in idx.members_of(edid) {
            let md = idx.decl(mid);
            if matches!(
                md.kind,
                DeclKind::Function | DeclKind::Property | DeclKind::Field
            ) {
                already_declared.insert(DeclaredMember::from_decl(md));
            }
        }
    }

    // Extract raw supertypes (WITH generic arguments) from the class header text around
    // `open_brace_byte`: `DeclSummary.supertypes` stores only the base type name, but override
    // stubs need the type arguments written at the inheritance site (`I<String>`).
    let mut header_supertypes: Vec<String> = Vec::new();
    if let Some(brace_b) = open_brace_byte {
        let before_brace = &source_text[..brace_b as usize];
        // Scan back to the start of the class/object/interface declaration header
        let hdr_start = before_brace
            .rfind(|c| c == '}' || c == ';')
            .map(|p| p + 1)
            .unwrap_or(0);
        let hdr = before_brace[hdr_start..].trim();
        if let Some(colon_pos) = find_top_level_colon(hdr) {
            let supers_str = &hdr[colon_pos + 1..];
            for raw_sup in split_top_level_commas(supers_str) {
                let clean = raw_sup
                    .split('(')
                    .next()
                    .unwrap_or(raw_sup)
                    .split(" by ")
                    .next()
                    .unwrap_or(raw_sup)
                    .trim();
                if !clean.is_empty() {
                    header_supertypes.push(clean.to_string());
                }
            }
        }
        // Java `extends`/`implements` headers: recover the raw generic form of each recorded
        // supertype base (`Comparator` -> `Comparator<String>`) from the header text.
        if header_supertypes.is_empty() {
            for base in &supertype_names {
                let mut search = 0usize;
                while let Some(rel) = hdr[search..].find(base.as_str()) {
                    let at = search + rel;
                    let before_ok = at == 0
                        || !is_ident_byte(hdr.as_bytes()[at - 1]);
                    let after = at + base.len();
                    let after_ok = after == hdr.len()
                        || !is_ident_byte(hdr.as_bytes()[after]);
                    if before_ok && after_ok {
                        let mut end = after;
                        if hdr[after..].starts_with('<') {
                            let mut depth = 0i32;
                            for (off, ch) in hdr[after..].char_indices() {
                                match ch {
                                    '<' => depth += 1,
                                    '>' => {
                                        depth -= 1;
                                        if depth == 0 {
                                            end = after + off + 1;
                                            break;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        header_supertypes.push(hdr[at..end].to_string());
                        break;
                    }
                    search = at + base.len();
                }
            }
        }
    }

    // Fallback: extract supertypes & already-declared override names directly from the raw class
    // header/body text around `open_brace_byte` when tree-sitter error recovery dropped the class!
    if supertype_names.is_empty() {
        supertype_names.extend(header_supertypes.iter().cloned());
        if let Some(brace_b) = open_brace_byte {
            // Collect already-written `fun name(` / `val name` inside the body before cursor
            let body_before =
                &source_text[brace_b as usize + 1..(cursor_byte as usize).min(source_text.len())];
            for line in body_before.lines() {
                let t = line.trim_start();
                if let Some(after_fun) = t.split("fun ").nth(1) {
                    let name: String = after_fun
                        .trim_start()
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    if !name.is_empty() && after_fun.contains('(') {
                        already_declared.insert(DeclaredMember {
                            name,
                            is_fn: true,
                            params: wildcard_params(after_fun),
                        });
                    }
                } else if let Some(after_val) =
                    t.split("val ").nth(1).or_else(|| t.split("var ").nth(1))
                {
                    let name: String = after_val
                        .trim_start()
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .collect();
                    if !name.is_empty() && (after_val.contains(':') || after_val.contains('=')) {
                        already_declared.insert(DeclaredMember {
                            name,
                            is_fn: false,
                            params: Vec::new(),
                        });
                    }
                }
            }
        }
    }

    if supertype_names.is_empty() {
        return;
    }

    // Seed the walk with the enclosing type's direct supertypes. Recovering the raw header
    // form (with generic arguments) from the declaration text is shared with the resolver, so
    // `Mid<String>` keeps its `String` argument; the header scan below remains the fallback
    // for a class tree-sitter dropped into an ERROR node.
    let mut seed: Vec<(ResolvedTarget, Vec<String>)> = Vec::new();
    if let Some(edid) = enc_did {
        seed = resolved_supertype_bindings(idx, edid, ResolveMode::Lenient, &mut supertype_text);
    }
    if seed.is_empty() {
        for sup in &supertype_names {
            let ty = TypeExpr::parse(sup);
            // Prefer the raw header form carrying generic arguments (`ZqI<String>`).
            let ty = header_supertypes
                .iter()
                .map(|h| TypeExpr::parse(h))
                .find(|h| h.base == ty.base)
                .unwrap_or(ty);
            if let Some(target) = resolve_type_target_with_mode(
                idx,
                file_id,
                &ty.base,
                supertype_scope,
                ResolveMode::Lenient,
            ) {
                seed.push((target, ty.args.clone()));
            }
        }
    }
    for (target, sup_args) in seed {
        let ty = TypeExpr {
            base: match &target {
                ResolvedTarget::WorkspaceDecl(did) => idx.decl(*did).name.clone(),
                ResolvedTarget::BinarySymbol { fqn, .. } => fqn.clone(),
                _ => continue,
            },
            args: sup_args,
            nullable: false,
            is_array: false,
            outer_args: Vec::new(),
        };
        match target {
            ResolvedTarget::WorkspaceDecl(sdid) => ws_queue.push_back((sdid, ty)),
            ResolvedTarget::BinarySymbol { fqn, .. } => bin_queue.push_back((fqn, ty)),
            _ => {}
        }
    }

    // 1. Workspace supertypes & interfaces
    while let Some((curr, curr_ty)) = ws_queue.pop_front() {
        if !visited_ws.insert(curr) {
            continue;
        }
        let cd = idx.decl(curr);
        let is_interface = cd.kind == DeclKind::Interface;
        // Substitute the type arguments written at the inheritance site (`I<String>`) into
        // every inherited member signature (`m(t: T): T` -> `m(t: String): String`).
        let type_mapping: Vec<(String, String)> = cd
            .type_params
            .iter()
            .zip(curr_ty.args.iter())
            .map(|(tp, arg)| (tp.clone(), arg.clone()))
            .collect();
        for &mid in idx.members_of(curr) {
            let md = idx.decl(mid);
            let is_fn = md.kind == DeclKind::Function;
            let is_prop = md.kind == DeclKind::Property;
            if (!is_fn && !is_prop) || md.receiver_type.is_some() {
                continue;
            }
            if matches!(md.visibility, knav_syntax::Visibility::Private) || md.modifiers.is_static {
                continue;
            }
            if already_declared.iter().any(|d| {
                d.matches(
                    &md.name,
                    is_fn,
                    &md.params
                        .iter()
                        .map(|p| {
                            erased_type_base(p.type_ref.as_deref().unwrap_or("Any"))
                        })
                        .collect::<Vec<_>>(),
                    &cd.type_params,
                )
            }) {
                continue;
            }
            match filter {
                OverrideFilter::FunOnly if !is_fn => continue,
                OverrideFilter::ValOnly if !is_prop || md.modifiers.is_mutable => continue,
                OverrideFilter::VarOnly if !is_prop || !md.modifiers.is_mutable => continue,
                _ => {}
            }
            if !matches_query(&md.name, prefix, &prefix_lower) {
                continue;
            }
            let snippet = if is_java {
                let sig_mapping: Vec<(String, String)> = type_mapping
                    .iter()
                    .filter(|(k, _)| !md.type_params.contains(k))
                    .cloned()
                    .collect();
                if is_fn {
                    let ret = java_type_display(
                        &TypeExpr::parse(md.return_type.as_deref().unwrap_or("Unit"))
                            .substitute(&sig_mapping)
                            .format(),
                    );
                    let params = md
                        .params
                        .iter()
                        .map(|p| {
                            let ty = java_type_display(
                                &TypeExpr::parse(p.type_ref.as_deref().unwrap_or("Any"))
                                    .substitute(&sig_mapping)
                                    .format(),
                            );
                            (ty, p.name.clone(), p.is_vararg)
                        })
                        .collect::<Vec<_>>();
                    java_override_method(java_visibility, &md.name, &md.type_params, &ret, &params)
                } else {
                    let ty = java_type_display(
                        &TypeExpr::parse(md.return_type.as_deref().unwrap_or("Any"))
                            .substitute(&type_mapping)
                            .format(),
                    );
                    java_override_field(java_visibility, &md.name, &ty)
                }
            } else if is_fn {
                let susp = if md.modifiers.is_suspend && !has_suspend {
                    "suspend "
                } else {
                    ""
                };
                let kw = if filter == OverrideFilter::FunOnly {
                    ""
                } else {
                    "fun "
                };
                // The member's own type parameters shadow the supertype's type arguments.
                let sig_mapping: Vec<(String, String)> = type_mapping
                    .iter()
                    .filter(|(k, _)| !md.type_params.contains(k))
                    .cloned()
                    .collect();
                let type_params_str = if md.type_params.is_empty() {
                    String::new()
                } else {
                    format!("<{}> ", md.type_params.join(", "))
                };
                let params_str = md
                    .params
                    .iter()
                    .map(|p| {
                        let ty = p.type_ref.as_deref().unwrap_or("Any");
                        let ty = TypeExpr::parse(ty).substitute(&sig_mapping).format();
                        if p.is_vararg {
                            format!("vararg {}: {ty}", p.name)
                        } else {
                            format!("{}: {ty}", p.name)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let ret_str = md
                    .return_type
                    .as_deref()
                    .filter(|r| *r != "Unit")
                    .map(|r| {
                        format!(
                            ": {}",
                            TypeExpr::parse(r).substitute(&sig_mapping).format()
                        )
                    })
                    .unwrap_or_default();
                format!(
                    "{susp}{kw}{type_params_str}{}({params_str}){ret_str} {{\n    $0\n}}",
                    md.name
                )
            } else {
                let kw = match filter {
                    OverrideFilter::ValOnly | OverrideFilter::VarOnly => "",
                    _ => {
                        if md.modifiers.is_mutable {
                            "var "
                        } else {
                            "val "
                        }
                    }
                };
                let ty = TypeExpr::parse(md.return_type.as_deref().unwrap_or("Any"))
                    .substitute(&type_mapping)
                    .format();
                format!("{kw}{}: {ty} = $0", md.name)
            };
            let prio = if md.modifiers.is_abstract || is_interface {
                0
            } else {
                1
            };
            out.push(CompletionCandidate {
                label: md.name.clone(),
                kind: if is_fn {
                    CompletionKind::Method
                } else {
                    CompletionKind::Property
                },
                detail: Some(format!(
                    "override {} (from {})",
                    format_decl_signature_for_lang(md, idx.file(file_id).summary.language),
                    cd.name
                )),
                documentation: md.doc.as_deref().map(crate::hover::format_kdoc_markdown),
                sort_priority: prio,
                is_local: false,
                is_extension: false,
                insert_text: Some(snippet),
                is_snippet: true,
                is_deprecated: md.modifiers.is_deprecated,
                auto_import: None,
            });
        }
        // Recover the parent's raw supertype header form (with generic arguments) from its
        // declaration text: `DeclSummary.supertypes` keeps only the base name, so a transitive
        // `Mid<T> : Base<T>` hop would otherwise lose the `T -> String` mapping (#388).
        for (target, sup_args) in
            resolved_supertype_bindings(idx, curr, ResolveMode::Lenient, &mut supertype_text)
        {
            let (base, ty_target) = match target {
                ResolvedTarget::WorkspaceDecl(sdid) => (idx.decl(sdid).name.clone(), Some(sdid)),
                ResolvedTarget::BinarySymbol { fqn, .. } => (fqn, None),
                _ => continue,
            };
            let ty = TypeExpr {
                base: base.clone(),
                args: sup_args
                    .iter()
                    .map(|a| TypeExpr::parse(a).substitute(&type_mapping).format())
                    .collect(),
                nullable: false,
                is_array: false,
                outer_args: Vec::new(),
            };
            match ty_target {
                Some(sdid) => ws_queue.push_back((sdid, ty)),
                None => bin_queue.push_back((base, ty)),
            }
        }
    }

    // 2. Binary supertypes & interfaces (e.g. `Activity.onCreate`, `ViewModel.onCleared`, `Runnable.run`)
    while let Some((fqn, curr_ty)) = bin_queue.pop_front() {
        if !visited_bin.insert(fqn.clone()) {
            continue;
        }
        let Some(cls) = idx.binary.lookup_fqn(&fqn) else {
            continue;
        };
        let type_mapping: Vec<(String, String)> = cls
            .type_params
            .iter()
            .zip(curr_ty.args.iter())
            .map(|(tp, arg)| (tp.clone(), arg.clone()))
            .collect();
        for m in &cls.members {
            if m.is_static() || m.receiver_type.is_some() {
                continue;
            }
            if matches!(
                &*m.name,
                "wait" | "notify" | "notifyAll" | "getClass" | "finalize" | "clone"
            ) {
                continue;
            }
            let is_fn = m.is_method();
            if already_declared.iter().any(|d| {
                d.matches(
                    &m.name,
                    is_fn,
                    &m.param_types()
                        .iter()
                        .map(|t| {
                            erased_type_base(&knav_binary::format_binary_type_display(t))
                        })
                        .collect::<Vec<_>>(),
                    &cls.type_params,
                )
            }) {
                continue;
            }
            match filter {
                OverrideFilter::FunOnly if !is_fn => continue,
                OverrideFilter::ValOnly if is_fn || m.is_mutable() => continue,
                OverrideFilter::VarOnly if is_fn || !m.is_mutable() => continue,
                _ => {}
            }
            if !matches_query(&m.name, prefix, &prefix_lower) {
                continue;
            }
            let snippet = if is_java {
                let own_type_params = m.type_params.as_deref().unwrap_or(&[]);
                let sig_mapping: Vec<(String, String)> = type_mapping
                    .iter()
                    .filter(|(k, _)| !own_type_params.iter().any(|tp| tp.as_ref() == k.as_str()))
                    .cloned()
                    .collect();
                if is_fn {
                    let ret = java_type_display(&knav_binary::format_binary_type_display(
                        &TypeExpr::parse(&m.return_type)
                            .substitute(&sig_mapping)
                            .format(),
                    ));
                    let pnames = m.param_names();
                    let params = m
                        .param_types()
                        .iter()
                        .enumerate()
                        .map(|(i, ty)| {
                            let ty = java_type_display(&knav_binary::format_binary_type_display(
                                &TypeExpr::parse(ty).substitute(&sig_mapping).format(),
                            ));
                            let pname = pnames
                                .get(i)
                                .filter(|n| !n.is_empty())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| format!("p{i}"));
                            (ty, pname, m.param_is_vararg(i))
                        })
                        .collect::<Vec<_>>();
                    let type_params: Vec<String> =
                        own_type_params.iter().map(|s| s.to_string()).collect();
                    java_override_method(java_visibility, &m.name, &type_params, &ret, &params)
                } else {
                    let ty = java_type_display(&knav_binary::format_binary_type_display(
                        &TypeExpr::parse(&m.return_type)
                            .substitute(&type_mapping)
                            .format(),
                    ));
                    java_override_field(java_visibility, &m.name, &ty)
                }
            } else if is_fn {
                let susp = if m.is_suspend() && !has_suspend {
                    "suspend "
                } else {
                    ""
                };
                let kw = if filter == OverrideFilter::FunOnly {
                    ""
                } else {
                    "fun "
                };
                let own_type_params = m.type_params.as_deref().unwrap_or(&[]);
                let sig_mapping: Vec<(String, String)> = type_mapping
                    .iter()
                    .filter(|(k, _)| !own_type_params.iter().any(|tp| tp.as_ref() == k.as_str()))
                    .cloned()
                    .collect();
                let type_params_str = if own_type_params.is_empty() {
                    String::new()
                } else {
                    format!(
                        "<{}> ",
                        own_type_params
                            .iter()
                            .map(|s| s.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                let pnames = m.param_names();
                let params_str = m
                    .param_types()
                    .iter()
                    .enumerate()
                    .map(|(i, ty)| {
                        let short_ty = knav_binary::format_binary_type_display(
                            &TypeExpr::parse(ty).substitute(&sig_mapping).format(),
                        );
                        let pname = pnames
                            .get(i)
                            .filter(|n| !n.is_empty())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| format!("p{i}"));
                        if m.param_is_vararg(i) {
                            format!("vararg {pname}: {short_ty}")
                        } else {
                            format!("{pname}: {short_ty}")
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let ret_short = knav_binary::format_binary_type_display(
                    &TypeExpr::parse(&m.return_type).substitute(&sig_mapping).format(),
                );
                let ret_str = if ret_short == "Unit" || ret_short == "Void" {
                    String::new()
                } else {
                    format!(": {ret_short}")
                };
                format!(
                    "{susp}{kw}{type_params_str}{}({params_str}){ret_str} {{\n    $0\n}}",
                    m.name
                )
            } else {
                let kw = match filter {
                    OverrideFilter::ValOnly | OverrideFilter::VarOnly => "",
                    _ => {
                        if m.is_mutable() {
                            "var "
                        } else {
                            "val "
                        }
                    }
                };
                let ty = knav_binary::format_binary_type_display(
                    &TypeExpr::parse(&m.return_type).substitute(&type_mapping).format(),
                );
                format!("{kw}{}: {ty} = $0", m.name)
            };
            let prio = if cls.kind == BinaryClassKind::Interface {
                1
            } else {
                2
            };
            out.push(CompletionCandidate {
                label: m.name.to_string(),
                kind: if is_fn {
                    CompletionKind::Method
                } else {
                    CompletionKind::Property
                },
                detail: Some(format!("override from {}", cls.simple_name)),
                documentation: Some(format!("Overrides `{}.{}`", cls.fqn, m.name)),
                sort_priority: prio,
                is_local: false,
                is_extension: false,
                insert_text: Some(snippet),
                is_snippet: true,
                is_deprecated: false,
                auto_import: None,
            });
        }
        if let Some(ref sup) = cls.super_fqn {
            let ty = binary_supertype_type(idx, sup, &curr_ty.args, &type_mapping);
            bin_queue.push_back((sup.clone(), ty));
        }
        for iface in &cls.interfaces {
            let ty = binary_supertype_type(idx, iface, &curr_ty.args, &type_mapping);
            bin_queue.push_back((iface.clone(), ty));
        }
    }
}

/// Type expression for a binary supertype edge. The JVMS records only the erased supertype
/// name, so the generic arguments are recovered from the current class's parameter mapping
/// (by matching parameter names) or, when the class records no parameters at all (a Java
/// class or typealias stub), from the instantiation arguments positionally (#388).
fn binary_supertype_type(
    idx: &WorkspaceIndex,
    sup: &str,
    curr_args: &[String],
    type_mapping: &[(String, String)],
) -> TypeExpr {
    let mut ty = TypeExpr::parse(sup).substitute(type_mapping);
    if !ty.args.is_empty() {
        return ty;
    }
    let parent_params: &[String] = idx
        .binary
        .lookup_fqn(sup)
        .map(|c| c.type_params.as_slice())
        .unwrap_or(&[]);
    if parent_params.is_empty() {
        return ty;
    }
    if !type_mapping.is_empty() {
        ty.args = parent_params
            .iter()
            .map(|tp| {
                type_mapping
                    .iter()
                    .find(|(k, _)| k == tp)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_else(|| tp.clone())
            })
            .collect();
    } else if curr_args.len() == parent_params.len() {
        ty.args = curr_args.to_vec();
    }
    ty
}

fn find_top_level_colon(s: &str) -> Option<usize> {
    let mut dp = 0i32;
    let mut da = 0i32;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'(' => dp += 1,
            b')' => dp -= 1,
            b'<' => da += 1,
            b'>' => da -= 1,
            b':' if dp == 0 && da == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut dp = 0i32;
    let mut da = 0i32;
    let mut start = 0usize;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'(' => dp += 1,
            b')' => dp -= 1,
            b'<' => da += 1,
            b'>' => da -= 1,
            b',' if dp == 0 && da == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

/// Detect whether the cursor is in a type-only position (returns `Some(is_check_subject)` where
/// `is_check_subject` is `Some(chain)` for `feedState is <cursor>` / `when (feedState) { is <cursor> }`).
fn detect_type_position(
    before: &str,
    prefix_start: usize,
    p: usize,
    lang: SourceLanguage,
) -> Option<Option<Vec<String>>> {
    let bytes = before.as_bytes();
    if p == 0 {
        return None;
    }

    // 1. Kotlin `is `, `!is `, `as `, `as? ` (requires whitespace between operator and prefix)
    if lang == SourceLanguage::Kotlin && prefix_start > p {
        let head = &before[..p];
        if let Some(before_is) = strip_trailing_keyword(head, "is") {
            let before_is_trim = before_is.trim_end();
            let before_bang = before_is_trim.strip_suffix('!').unwrap_or(before_is_trim);
            let subj = extract_is_check_subject(before_bang);
            return Some(subj);
        }
        if head.ends_with("as?") {
            let b_idx = head.len() - 3;
            if b_idx == 0 || !is_ident_byte(bytes[b_idx - 1]) {
                return Some(None);
            }
        }
        if strip_trailing_keyword(head, "as").is_some() {
            return Some(None);
        }
    }

    // 2. Java `extends `, `implements `, `instanceof `, `new `
    if lang == SourceLanguage::Java && prefix_start > p {
        let head = &before[..p];
        if strip_trailing_keyword(head, "extends").is_some()
            || strip_trailing_keyword(head, "implements").is_some()
            || strip_trailing_keyword(head, "instanceof").is_some()
            || strip_trailing_keyword(head, "new").is_some()
        {
            return Some(None);
        }
    }

    // 3. Kotlin `:` type annotation / return type / supertype (not `::` and not the Elvis
    //    operator `?:`, whose right-hand side is a value expression) (#349)
    if lang == SourceLanguage::Kotlin
        && bytes[p - 1] == b':'
        && (p < 2 || (bytes[p - 2] != b':' && bytes[p - 2] != b'?'))
    {
        return Some(None);
    }

    // 4. Inside generic type arguments `List<In`, `Map<String, Ne`
    if bytes[p - 1] == b'<' || bytes[p - 1] == b',' {
        let mut i = p;
        let mut depth = 0i32;
        while i > 0 {
            i -= 1;
            match bytes[i] {
                b'>' => depth += 1,
                b'<' => {
                    if depth == 0 {
                        // A `<` adjacent to a callee identifier is a type-argument position even
                        // for lowercase generic functions (`listOf<`, `mapOf<`). Requiring
                        // adjacency keeps spaced comparisons (`a < b`) out.
                        let mut k = i;
                        while k > 0 && is_ident_byte(bytes[k - 1]) {
                            k -= 1;
                        }
                        if k < i {
                            return Some(None);
                        }
                        break;
                    }
                    depth -= 1;
                }
                b'(' | b'{' | b';' | b'\n' => break,
                _ => {}
            }
        }
    }

    None
}

fn strip_trailing_keyword<'a>(head: &'a str, kw: &str) -> Option<&'a str> {
    let rest = head.strip_suffix(kw)?;
    if rest.is_empty() || !is_ident_byte(*rest.as_bytes().last()?) {
        Some(rest)
    } else {
        None
    }
}

/// Extract the subject expression chain before `is` (`feedState is ` -> `["feedState"]`,
/// or `when (feedState) { is ` -> `["feedState"]`).
fn extract_is_check_subject(before_is: &str) -> Option<Vec<String>> {
    let trimmed = before_is.trim_end();
    let direct = scan_qualifier_chain_backward(trimmed, trimmed.len());
    if !direct.is_empty()
        && !matches!(
            direct.last().map(|s| s.as_str()),
            Some("if" | "while" | "when" | "return" | "val" | "var")
        )
    {
        return Some(direct);
    }
    // Check `when (<subject>) { ... is `
    let bytes = trimmed.as_bytes();
    let mut i = bytes.len();
    let mut depth = 0i32;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'}' => depth += 1,
            b'{' => {
                if depth == 0 {
                    let pre_brace = trimmed[..i].trim_end();
                    if pre_brace.ends_with(')') {
                        if let Some(open_p) = find_matching_open_backward(
                            pre_brace.as_bytes(),
                            pre_brace.len() - 1,
                            b'(',
                            b')',
                        ) {
                            let pre_when = pre_brace[..open_p].trim_end();
                            if strip_trailing_keyword(pre_when, "when").is_some() {
                                let inside = pre_brace[open_p + 1..pre_brace.len() - 1].trim();
                                let subj = scan_qualifier_chain_backward(inside, inside.len());
                                if !subj.is_empty() {
                                    return Some(subj);
                                }
                            }
                        }
                    }
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn complete_type_position(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    cursor_byte: u32,
    prefix: &str,
    is_check_subject: Option<&[String]>,
    import_anchor: &ImportAnchor,
    out: &mut CandidateCollector,
) {
    let file = idx.file(file_id);
    let prefix_lower = prefix.to_lowercase();

    // 0. For `subject is <prefix>` or `when (subject) { is <prefix> }`, surface direct subtypes
    //    of `subject`'s type (e.g. `NewsFeedUiState.Loading`, `NewsFeedUiState.Success`) at priority 0!
    if let Some(subj_chain) = is_check_subject {
        if let Some((subj_ty, _)) = infer_chain_type_ex(
            idx,
            file_id,
            subj_chain,
            cursor_byte,
            enclosing,
            ResolveMode::Lenient,
            0,
        ) {
            let expanded =
                expand_typealias(idx, file_id, &subj_ty, enclosing, ResolveMode::Lenient, 0);
            if let Some(ResolvedTarget::WorkspaceDecl(super_did)) = resolve_type_target_with_mode(
                idx,
                file_id,
                &expanded.base,
                enclosing,
                ResolveMode::Lenient,
            ) {
                let super_d = idx.decl(super_did);
                for &sub_did in idx.direct_subtypes_of(&super_d.name) {
                    if !is_subtype_of(idx, sub_did, super_did)
                        || !is_decl_visible_from(idx, file_id, enclosing, sub_did)
                    {
                        continue;
                    }
                    let sub_d = idx.decl(sub_did);
                    let nested = sub_d.parent_idx == Some(super_did.idx)
                        && sub_did.file == super_did.file;
                    let display_label = if nested {
                        format!("{}.{}", super_d.name, sub_d.name)
                    } else {
                        sub_d.name.clone()
                    };
                    if matches_query(&display_label, prefix, &prefix_lower)
                        || matches_query(&sub_d.name, prefix, &prefix_lower)
                    {
                        let lang = idx.file(file_id).summary.language;
                        if !nested {
                            let auto_imp = make_auto_import_if_needed(
                                idx,
                                file_id,
                                &sub_d.fqn,
                                import_anchor,
                            );
                            out.push(make_workspace_decl_candidate(
                                sub_d, 0, auto_imp, true, lang,
                            ));
                        } else {
                            // #520: the bare label inserts the simple name (`Sub`), so its
                            // import must be the nested FQN (`Outer.Sub`) - importing only
                            // `Outer` leaves `Sub` unresolvable. When no import can be
                            // produced (the use site already shares the nested type's
                            // package) the bare label is only useful if it is already in
                            // scope; otherwise the qualified item is the safe offer.
                            let bare_auto = make_auto_import_if_needed(
                                idx,
                                file_id,
                                &sub_d.fqn,
                                import_anchor,
                            );
                            if bare_auto.is_some()
                                || simple_type_name_in_scope(idx, file_id, sub_d)
                            {
                                out.push(make_workspace_decl_candidate(
                                    sub_d, 0, bare_auto, true, lang,
                                ));
                            }
                            // The qualified display label (`Outer.Sub`) is inserted as-is,
                            // so it needs `Outer` in scope instead.
                            let qualified_auto = make_auto_import_if_needed(
                                idx,
                                file_id,
                                &super_d.fqn,
                                import_anchor,
                            );
                            let mut qualified = make_workspace_decl_candidate(
                                sub_d,
                                0,
                                qualified_auto,
                                true,
                                lang,
                            );
                            qualified.label = display_label.clone();
                            qualified.detail = Some(match qualified.detail.take() {
                                Some(sig) => format!("{display_label} - {sig}"),
                                None => display_label,
                            });
                            out.push(qualified);
                        }
                    }
                }
            }
        }
    }

    // 1. Enclosing type parameters (`T`, `R`, ...)
    let mut cur = enclosing;
    while let Some(di) = cur {
        let d = &file.summary.decls[di as usize];
        for tp in &d.type_params {
            let clean = tp.split(':').next().unwrap_or(tp).trim();
            if !clean.is_empty() && matches_query(clean, prefix, &prefix_lower) {
                out.push(CompletionCandidate {
                    label: clean.to_string(),
                    kind: CompletionKind::TypeParameter,
                    detail: Some(format!("type parameter of {}", d.name)),
                    documentation: None,
                    sort_priority: 0,
                    is_local: false,
                    is_extension: false,
                    insert_text: None,
                    is_snippet: false,
                    is_deprecated: false,
                    auto_import: None,
                });
            }
        }
        cur = d.parent_idx;
    }

    // 2. Enclosing nested types
    for outer in enclosing_type_chain(idx, file_id, enclosing) {
        for &mid in idx.members_of(outer) {
            let md = idx.decl(mid);
            if md.kind.is_type()
                && md.kind != DeclKind::CompanionObject
                && is_decl_visible_from(idx, file_id, enclosing, mid)
                && matches_query(&md.name, prefix, &prefix_lower)
            {
                out.push(make_workspace_decl_candidate(md, 1, None, true, idx.file(file_id).summary.language));
            }
        }
    }

    // 3. Explicitly & wildcard imported types + same-package types
    for imp in &file.summary.imports {
        if imp.is_wildcard {
            for_each_pkg_matching_decl(idx, &imp.path, prefix, &prefix_lower, |did| {
                let d = idx.decl(did);
                if d.kind.is_type() && is_decl_visible_from(idx, file_id, enclosing, did) {
                    out.push(make_workspace_decl_candidate(d, 1, None, true, idx.file(file_id).summary.language));
                }
            });
            for cls in idx.binary.lookup_package_classes(&imp.path) {
                if !cls.simple_name.contains('$')
                    && matches_query(&cls.simple_name, prefix, &prefix_lower)
                {
                    out.push(make_binary_class_candidate(cls, 1, None));
                }
            }
            continue;
        }
        let local_name = imp
            .alias
            .as_deref()
            .or_else(|| imp.path.rsplit('.').next())
            .unwrap_or("");
        if !matches_query(local_name, prefix, &prefix_lower) {
            continue;
        }
        if let Some(decls) = idx.fqn_to_decls.get(&imp.path) {
            if let Some(&did) = decls.first() {
                let d = idx.decl(did);
                if d.kind.is_type() {
                    let mut cand = make_workspace_decl_candidate(d, 1, None, true, idx.file(file_id).summary.language);
                    cand.label = local_name.to_string();
                    out.push(cand);
                    continue;
                }
            }
        }
        if let Some(bcls) = idx.binary.lookup_fqn(&imp.path) {
            if bcls.kind != BinaryClassKind::FileFacade {
                let mut cand = make_binary_class_candidate(bcls, 1, None);
                cand.label = local_name.to_string();
                out.push(cand);
            }
        } else if idx.fqn_to_decls.get(&imp.path).is_none() {
            fallback_import_candidate(local_name, &imp.path, 0, out);
        }
    }

    for_each_pkg_matching_decl(
        idx,
        &file.summary.package,
        prefix,
        &prefix_lower,
        |did| {
            let d = idx.decl(did);
            if d.kind.is_type() && is_decl_visible_from(idx, file_id, enclosing, did) {
                out.push(make_workspace_decl_candidate(d, 1, None, true, idx.file(file_id).summary.language));
            }
        },
    );

    // 4. Implicit Kotlin / Java core types (priority 1 in type position!)
    let core_types: &[(&str, &str)] = if file.summary.language == SourceLanguage::Kotlin {
        &[
            ("Any", "kotlin.Any"),
            ("Unit", "kotlin.Unit"),
            ("Nothing", "kotlin.Nothing"),
            ("Boolean", "kotlin.Boolean"),
            ("Byte", "kotlin.Byte"),
            ("Short", "kotlin.Short"),
            ("Int", "kotlin.Int"),
            ("Long", "kotlin.Long"),
            ("Float", "kotlin.Float"),
            ("Double", "kotlin.Double"),
            ("Char", "kotlin.Char"),
            ("String", "kotlin.String"),
            ("Number", "kotlin.Number"),
            ("CharSequence", "kotlin.CharSequence"),
            ("Comparable", "kotlin.Comparable"),
            ("Throwable", "kotlin.Throwable"),
            ("Exception", "kotlin.Exception"),
            ("RuntimeException", "kotlin.RuntimeException"),
            (
                "IllegalArgumentException",
                "kotlin.IllegalArgumentException",
            ),
            ("IllegalStateException", "kotlin.IllegalStateException"),
            ("Pair", "kotlin.Pair"),
            ("Triple", "kotlin.Triple"),
            ("Lazy", "kotlin.Lazy"),
            ("Result", "kotlin.Result"),
            ("Array", "kotlin.Array"),
            ("IntArray", "kotlin.IntArray"),
            ("LongArray", "kotlin.LongArray"),
            ("FloatArray", "kotlin.FloatArray"),
            ("DoubleArray", "kotlin.DoubleArray"),
            ("ByteArray", "kotlin.ByteArray"),
            ("BooleanArray", "kotlin.BooleanArray"),
            ("List", "kotlin.collections.List"),
            ("MutableList", "kotlin.collections.MutableList"),
            ("Set", "kotlin.collections.Set"),
            ("MutableSet", "kotlin.collections.MutableSet"),
            ("Map", "kotlin.collections.Map"),
            ("MutableMap", "kotlin.collections.MutableMap"),
            ("Collection", "kotlin.collections.Collection"),
            ("MutableCollection", "kotlin.collections.MutableCollection"),
            ("Iterable", "kotlin.collections.Iterable"),
            ("Sequence", "kotlin.sequences.Sequence"),
            ("Regex", "kotlin.text.Regex"),
            ("StringBuilder", "kotlin.text.StringBuilder"),
            ("IntRange", "kotlin.ranges.IntRange"),
        ]
    } else {
        &[
            ("Object", "java.lang.Object"),
            ("String", "java.lang.String"),
            ("Integer", "java.lang.Integer"),
            ("Long", "java.lang.Long"),
            ("Boolean", "java.lang.Boolean"),
            ("Double", "java.lang.Double"),
            ("Float", "java.lang.Float"),
            ("Character", "java.lang.Character"),
            ("Number", "java.lang.Number"),
            ("Throwable", "java.lang.Throwable"),
            ("Exception", "java.lang.Exception"),
            ("RuntimeException", "java.lang.RuntimeException"),
            ("Runnable", "java.lang.Runnable"),
            ("StringBuilder", "java.lang.StringBuilder"),
            ("Class", "java.lang.Class"),
        ]
    };
    for &(name, fqn) in core_types {
        if matches_query(name, prefix, &prefix_lower) {
            out.push(CompletionCandidate {
                label: name.to_string(),
                kind: CompletionKind::Class,
                detail: Some(fqn.to_string()),
                documentation: None,
                sort_priority: 1,
                is_local: false,
                is_extension: false,
                insert_text: None,
                is_snippet: false,
                is_deprecated: false,
                auto_import: None,
            });
        }
    }

    // 5. Auto-import workspace & binary types (`prefix_lower.len() >= 1`)
    //    A single character is enough: the benchmark queries short names with half their
    //    length, and the `take(60)` cap below still bounds the emitted page.
    if !prefix_lower.is_empty() {
        let from_mod = file.module_id;
        let mut ws_hits: Vec<(u32, DeclId)> = Vec::new();
        for_each_matching_decl(idx, prefix, &prefix_lower, |did| {
            note_completion_index_visit(0);
            let d = idx.decl(did);
            if !d.kind.is_type()
                || d.kind == DeclKind::CompanionObject
                || !is_decl_visible_from(idx, file_id, enclosing, did)
            {
                return;
            }
            let rank = idx
                .project
                .module_rank(from_mod, idx.file(did.file).module_id);
            ws_hits.push((rank, did));
        });
        // `types` postings are DeclId-sorted and the old stable sort only reordered by
        // module rank, so sorting by (rank, DeclId) reproduces its exact order.
        ws_hits.sort_unstable_by_key(|&(rank, did)| (rank, did));
        for (_, did) in ws_hits.into_iter().take(60) {
            let d = idx.decl(did);
            let auto_imp = make_auto_import_if_needed(idx, file_id, &d.fqn, import_anchor);
            let prio = if auto_imp.is_some() { 3 } else { 1 };
            out.push(make_workspace_decl_candidate(d, prio, auto_imp, true, idx.file(file_id).summary.language));
        }

        // Kotlin/JVM default-import packages BEFORE the capped global prefix search.
        for &pkg in default_import_packages(file.summary.language) {
            for bcls in idx.binary.lookup_package_classes(pkg) {
                if bcls.simple_name.contains('$') {
                    continue;
                }
                if matches_query(&bcls.simple_name, prefix, &prefix_lower) {
                    out.push(make_binary_class_candidate(bcls, 2, None));
                }
            }
        }

        let mut bin_classes = idx.binary.lookup_classes_by_prefix(&prefix_lower, 60);
        if bin_classes.len() < 15 {
            if let Some(first_word) = first_camel_word_lower(prefix) {
                for bcls in idx.binary.lookup_classes_by_prefix(&first_word, 250) {
                    if matches_query(&bcls.simple_name, prefix, &prefix_lower) {
                        bin_classes.push(bcls);
                    }
                }
            }
        }
        for bcls in bin_classes {
            if bcls.simple_name.contains('$') || bcls.kind == BinaryClassKind::FileFacade {
                continue;
            }
            let auto_imp = make_auto_import_if_needed(idx, file_id, &bcls.fqn, import_anchor);
            let prio = if auto_imp.is_some() { 3 } else { 1 };
            out.push(make_binary_class_candidate(bcls, prio, auto_imp));
        }
    }
}

/// Extract the declared type from the text following `name:` in a property or
/// function header, dropping accessor annotations/modifiers and `where` clauses:
/// `E get()`, `E @Composable get()`, `E private set`, `E where T : Foo`.
fn declared_type_prefix(raw_ty: &str) -> &str {
    let raw_ty = raw_ty.split(" where ").next().unwrap_or(raw_ty);
    let bytes = raw_ty.as_bytes();
    let mut dp = 0i32;
    let mut da = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => dp += 1,
            b')' => dp -= 1,
            b'<' => da += 1,
            b'>' => {
                // `->` contains `>`: never treat the arrow's `>` as a generic close.
                if i == 0 || bytes[i - 1] != b'-' {
                    da -= 1;
                }
            }
            b'@' if dp == 0 && da == 0 && !raw_ty[..i].trim().is_empty() => {
                return raw_ty[..i].trim_end();
            }
            b'=' | b';' if dp == 0 && da == 0 => return raw_ty[..i].trim_end(),
            b if b.is_ascii_whitespace() && dp == 0 && da == 0 => {
                let rest = raw_ty[i..].trim_start();
                let word: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if matches!(
                    word.as_str(),
                    "get"
                        | "set"
                        | "private"
                        | "public"
                        | "internal"
                        | "protected"
                        | "override"
                        | "inline"
                        | "open"
                        | "final"
                        | "abstract"
                ) {
                    return raw_ty[..i].trim_end();
                }
            }
            _ => {}
        }
        i += 1;
    }
    raw_ty.trim_end()
}

/// Recover the declared type of the property whose accessor body contains the cursor when
/// that property is not reachable through the `enclosing` declaration chain, e.g.
/// `val p: E\n    @Composable get() = <cursor>`.
fn enclosing_property_type_from_text(before: &str) -> Option<String> {
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let current = before[line_start..].trim();
    // Only kick in on an accessor line, never on an ordinary expression continuation.
    if !(current.starts_with("get")
        || current.starts_with("set")
        || current.starts_with('@')
        || current.contains(" get(")
        || current.contains(" set("))
    {
        return None;
    }
    let mut end = line_start;
    while end > 0 {
        let start = before[..end.saturating_sub(1)]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        let line = before[start..end].trim();
        end = start;
        if line.is_empty() || line.starts_with('@') || line.starts_with("get") || line.starts_with("set") {
            continue;
        }
        let is_property = line
            .split_whitespace()
            .any(|w| w == "val" || w == "var");
        if !is_property {
            return None;
        }
        let colon = find_top_level_colon(line)?;
        let ty = declared_type_prefix(line[colon + 1..].trim());
        return (!ty.is_empty()).then(|| ty.to_string());
    }
    None
}

/// Strip a trailing partial receiver expression (`factory.`, `factory.make().`, `xs[0].`) so the
/// enclosing `= <expr>` initializer is visible again. Only identifier bytes, member dots and
/// balanced `(...)`/`[...]` groups are consumed; any operator stops the scan.
fn strip_trailing_receiver_expr(pre: &str) -> &str {
    let bytes = pre.as_bytes();
    let mut i = bytes.len();
    loop {
        // Never cross a line boundary: a previous statement's `=` must not be mistaken for the
        // initializer of the expression under the cursor (`return Load` after `val x: T = ...`).
        while i > 0 && matches!(bytes[i - 1], b' ' | b'\t') {
            i -= 1;
        }
        if i == 0 {
            break;
        }
        match bytes[i - 1] {
            b')' | b']' => {
                let (open, close) = if bytes[i - 1] == b')' {
                    (b'(', b')')
                } else {
                    (b'[', b']')
                };
                let mut depth = 1i32;
                i -= 1;
                while i > 0 {
                    if bytes[i - 1] == close {
                        depth += 1;
                    } else if bytes[i - 1] == open {
                        depth -= 1;
                        if depth == 0 {
                            i -= 1;
                            break;
                        }
                    }
                    i -= 1;
                }
            }
            b if is_ident_byte(b) => i -= 1,
            b'.' => i -= 1,
            // Elvis `?:` is an operator, not a type annotation: strip it and keep walking so the
            // declared expected type of the whole initializer survives (#349).
            b':' if i >= 2 && bytes[i - 2] == b'?' => i -= 2,
            _ => break,
        }
    }
    &pre[..i]
}

/// Infer the expected expression type at `cursor_byte` from surrounding syntax:
/// - `val x: ExpectedType = <prefix>` / `var x: ExpectedType = <prefix>`
/// - `return <prefix>` inside a typed function
/// - `callee(paramName = <prefix>)` or positional `callee(arg0, <prefix>)`
fn infer_expected_type_at_cursor(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    cursor_byte: u32,
    enclosing: Option<u32>,
    code_mask: Option<&[bool]>,
) -> Option<TypeExpr> {
    let end = (cursor_byte as usize).min(source_text.len());
    let before = &source_text[..end];
    let bytes = before.as_bytes();
    let mask = code_mask.filter(|m| m.len() >= end).map(|m| &m[..end]);

    // Strip the current partial identifier prefix
    let mut prefix_start = bytes.len();
    while prefix_start > 0 && is_ident_byte(bytes[prefix_start - 1]) {
        prefix_start -= 1;
    }
    let pre = before[..prefix_start].trim_end();
    // `val x: Foo = factory.` / `val x: Foo = factory.make` : the receiver expression between the
    // initializer `=` and the cursor must not hide the expected type of the whole initializer.
    let init_pre = strip_trailing_receiver_expr(pre);

    // 1. Inside a call argument (`callee(param = <prefix>)` or `callee(a, <prefix>)`)
    if let Some(exp) = infer_expected_call_arg_type(
        idx,
        file_id,
        before,
        prefix_start,
        cursor_byte,
        enclosing,
        mask,
    ) {
        return Some(exp);
    }

    // 1b. Branch of an enclosing `when` / `if-else`: inherit the expected type of the whole
    //     expression instead of treating `else` / `->` as an opaque prefix.
    if let Some(pos) = enclosing_branch_expected_type_position(before, mask) {
        if pos < end {
            if let Some(exp) = infer_expected_type_at_cursor(
                idx,
                file_id,
                source_text,
                pos as u32,
                enclosing,
                mask.map(|m| &m[..pos]),
            ) {
                return Some(exp);
            }
        }
    }

    // 2. Typed local/property initializer (or expression-bodied function/getter):
    //    `val/var name: Type = <prefix>`, `fun f(): Type = <prefix>`, `val p: Type get() = <prefix>`
    if let Some(before_eq) = init_pre.strip_suffix('=').filter(|s| {
        !s.ends_with('=') && !s.ends_with('!') && !s.ends_with('<') && !s.ends_with('>')
    }) {
        let line_start = before_eq.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let stmt = before_eq[line_start..].trim();
        if stmt.contains("val ") || stmt.contains("var ") {
            if let Some(colon) = find_top_level_colon(stmt) {
                let raw_ty = stmt[colon + 1..].trim();
                // `val p: E get() = ` / `var p: E set(v) = ` / `val p: E @Composable get() = `:
                // only the declared type matters.
                let ty_str = declared_type_prefix(raw_ty);
                if !ty_str.is_empty() {
                    return Some(TypeExpr::parse(ty_str));
                }
            }
        } else {
            // Expression-bodied function (`fun f(): E = `) or property getter with no
            // `val`/`var` on this line. The incomplete declaration may be dropped entirely by
            // tree-sitter error recovery, so read the declared return type from the raw text.
            if let Some(colon) = find_top_level_colon(stmt) {
                let raw_ty = stmt[colon + 1..].trim();
                let ty_str = declared_type_prefix(raw_ty);
                if !ty_str.is_empty() {
                    return Some(TypeExpr::parse(ty_str));
                }
            }
            // A getter/setter body on its own line (`val p: E\n    get() = `) is not
            // represented as a declaration, so recover the property header from raw text.
            if let Some(ty) = enclosing_property_type_from_text(before) {
                return Some(TypeExpr::parse(&ty));
            }
            // Assignment target (`lhs = <prefix>`): use the declared type of the LHS rather
            // than falling through to the enclosing function's return type.
            if let Some(ty) =
                infer_assignment_target_type(idx, file_id, stmt, cursor_byte, enclosing)
            {
                return Some(ty);
            }
            let file = idx.file(file_id);
            let mut cur = enclosing;
            while let Some(di) = cur {
                let d = &file.summary.decls[di as usize];
                if matches!(
                    d.kind,
                    DeclKind::Function | DeclKind::Property | DeclKind::Field
                ) {
                    if let Some(ref rt) = d.return_type {
                        if rt != "Unit" {
                            return Some(TypeExpr::parse(rt));
                        }
                    }
                    break;
                }
                cur = d.parent_idx;
            }
        }
    }

    // 3. `return <prefix>` inside a typed enclosing function
    if strip_trailing_keyword(pre, "return").is_some() {
        let file = idx.file(file_id);
        let mut cur = enclosing;
        while let Some(di) = cur {
            let d = &file.summary.decls[di as usize];
            if d.kind == DeclKind::Function {
                if let Some(ref rt) = d.return_type {
                    if rt != "Unit" {
                        return Some(TypeExpr::parse(rt));
                    }
                }
                break;
            }
            cur = d.parent_idx;
        }
    }

    None
}

/// If the caret sits in a `when` / `if-else` branch, return the byte offset of the `when` / `if`
/// keyword whose expected type the branch inherits.
fn enclosing_branch_expected_type_position(
    before: &str,
    mask: Option<&[bool]>,
) -> Option<usize> {
    let bytes = before.as_bytes();
    let owned;
    let mask = match mask {
        Some(m) if m.len() >= bytes.len() => Some(&m[..bytes.len()]),
        _ => {
            owned = optional_code_mask(bytes);
            owned.as_deref()
        }
    };
    let masked = |i: usize| mask.map_or(true, |m| m[i]);

    // `... else <caret>` without a block: the branch inherits the `if` expression's type.
    if let Some(head) = strip_trailing_keyword(before.trim_end(), "else") {
        if let Some(pos) = matching_if_position(head, mask) {
            return Some(pos);
        }
    }

    let mut depth = 0i32;
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        if !masked(i) {
            continue;
        }
        match bytes[i] {
            b'}' => depth += 1,
            b'{' => {
                if depth > 0 {
                    depth -= 1;
                    continue;
                }
                let pre_brace = before[..i].trim_end();
                // A branch body block (`1 -> { ... }`, `else { ... }`): keep walking outward to
                // the `when` / `if` that owns it.
                if pre_brace.ends_with("->") {
                    continue;
                }
                if let Some(pos) = trailing_keyword_header(pre_brace, "when", mask) {
                    return Some(pos);
                }
                if let Some(pos) = trailing_keyword_header(pre_brace, "if", mask) {
                    return Some(pos);
                }
                if let Some(head) = strip_trailing_keyword(pre_brace, "else") {
                    return matching_if_position(head, mask);
                }
                return None;
            }
            _ => {}
        }
    }
    None
}

/// Byte offset of the keyword ending `pre` (`when (x)` -> `when`, `if (c)` -> `if`).
fn trailing_keyword_header(pre: &str, kw: &str, mask: Option<&[bool]>) -> Option<usize> {
    let trimmed = pre.trim_end();
    if let Some(head) = strip_trailing_keyword(trimmed, kw) {
        // `when {` without a subject.
        return Some(head.len());
    }
    if !trimmed.ends_with(')') {
        return None;
    }
    let open = find_matching_open_backward_masked(
        trimmed.as_bytes(),
        trimmed.len() - 1,
        b'(',
        b')',
        mask,
    )?;
    let head = trimmed[..open].trim_end();
    strip_trailing_keyword(head, kw).map(|rest| rest.len())
}

/// Match each `else` in `text` with its nearest preceding unmatched `if`; return the last `if`
/// still unmatched (the one the next `else` belongs to).
fn matching_if_position(text: &str, mask: Option<&[bool]>) -> Option<usize> {
    let bytes = text.as_bytes();
    let masked = |i: usize| mask.map_or(true, |m| m[i]);
    let mut stack: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !masked(i) || !is_ident_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && masked(i) && is_ident_byte(bytes[i]) {
            i += 1;
        }
        match &text[start..i] {
            "if" => stack.push(start),
            "else" => {
                stack.pop();
            }
            _ => {}
        }
    }
    stack.pop()
}

/// Qualifier chain on the LHS of an assignment (`b`, `this.x`, `holder.state`), if the text is
/// a plain chain rather than a declaration or an expression.
fn assignment_target_chain(lhs: &str) -> Option<Vec<String>> {
    let lhs = lhs.trim_end();
    if lhs.is_empty() || !is_ident_byte(*lhs.as_bytes().last()?) {
        return None;
    }
    if !lhs
        .bytes()
        .all(|b| is_ident_byte(b) || b == b'.' || b == b'@')
    {
        return None;
    }
    let chain = scan_qualifier_chain_backward(lhs, lhs.len());
    let first = chain.first()?;
    if matches!(
        first.as_str(),
        "fun" | "val" | "var" | "return" | "if" | "when" | "else" | "class" | "object"
            | "for" | "while" | "is" | "as"
    ) {
        return None;
    }
    Some(chain)
}

/// Type of the assignment target (`lhs`) by resolving it exactly like a reference occurrence.
fn infer_assignment_target_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    lhs: &str,
    cursor_byte: u32,
    enclosing: Option<u32>,
) -> Option<TypeExpr> {
    let chain = assignment_target_chain(lhs)?;
    let name = chain.last()?.clone();
    let qualifiers = chain[..chain.len() - 1].to_vec();
    // Use the real occurrence span of the LHS name (resolution validates that the source text
    // at the span still matches the name); fall back to a zero-width span at the caret.
    let span = idx
        .file(file_id)
        .summary
        .occurrences
        .iter()
        .filter(|o| &*o.name == name && o.span.end_byte <= cursor_byte)
        .max_by_key(|o| o.span.end_byte)
        .map(|o| o.span)
        .unwrap_or(TextSpan {
            start_byte: cursor_byte,
            end_byte: cursor_byte,
            ..TextSpan::default()
        });
    let synth = IdentOccurrence {
        name: name.into(),
        span,
        kind: if qualifiers.is_empty() {
            OccKind::SimpleRef
        } else {
            OccKind::MemberAccess
        },
        qualifier_chain: qualifiers.into(),
        enclosing_decl: enclosing,
        arg_count: None,
        callee_hint: None,
        qualifier_segment: false,
    };
    match resolve_occurrence_with_mode(idx, file_id, &synth, ResolveMode::Lenient)? {
        ResolvedTarget::LocalVar { binding_idx, .. } => {
            let lb = idx.file(file_id).summary.locals.get(binding_idx)?;
            infer_local_binding_type(idx, file_id, lb, enclosing, 0)
        }
        ResolvedTarget::NamedParam { decl, param_name, .. } => {
            let d = idx.decl(decl);
            d.params
                .iter()
                .find(|p| p.name == param_name)
                .and_then(|p| p.type_ref.as_deref())
                .map(TypeExpr::parse)
        }
        ResolvedTarget::WorkspaceDecl(did) => {
            let d = idx.decl(did);
            d.return_type.as_deref().map(TypeExpr::parse)
        }
        ResolvedTarget::BinarySymbol {
            fqn,
            member_name,
            member_index,
        } => {
            let cls = idx.binary.lookup_fqn(&fqn)?;
            if let Some(mname) = member_name {
                let m = cls
                    .members
                    .iter()
                    .filter(|m| m.name.as_ref() == mname.as_str())
                    .nth(member_index.unwrap_or(0) as usize)?;
                Some(TypeExpr::parse(&knav_binary::format_binary_type_display(
                    &m.return_type,
                )))
            } else {
                Some(TypeExpr::parse(&fqn))
            }
        }
        _ => None,
    }
}

fn infer_expected_call_arg_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    before: &str,
    prefix_start: usize,
    cursor_byte: u32,
    enclosing: Option<u32>,
    code_mask: Option<&[bool]>,
) -> Option<TypeExpr> {
    let bytes = before.as_bytes();
    let limit = prefix_start.min(bytes.len());
    // Mask strings, char literals and comments: a comma inside `"a,b"` is not an argument
    // separator.
    let owned;
    let mask = match code_mask {
        Some(m) if m.len() >= limit => Some(&m[..limit]),
        _ => {
            owned = optional_code_mask(&bytes[..limit]);
            owned.as_deref()
        }
    };
    let mut i = prefix_start;
    let mut dp = 0i32;
    let mut db = 0i32;
    let mut dk = 0i32;
    let mut da = 0i32;
    let mut cur_arg_start = prefix_start;
    let mut found_comma = false;

    while i > 0 {
        i -= 1;
        if !mask.map_or(true, |m| m[i]) {
            continue;
        }
        match bytes[i] {
            b')' => dp += 1,
            b'}' => db += 1,
            b']' => dk += 1,
            b'{' => {
                if db == 0 {
                    return None;
                }
                db -= 1;
            }
            b'[' => {
                if dk == 0 {
                    return None;
                }
                dk -= 1;
            }
            b'>' => {
                // `->` is a function arrow, not a closing angle bracket.
                if i == 0 || bytes[i - 1] != b'-' {
                    da += 1;
                }
            }
            b'<' => {
                // `<=` is a comparison, and a lone `<` never closes an angle group.
                if bytes.get(i + 1) != Some(&b'=') && da > 0 {
                    da -= 1;
                }
            }
            b',' if dp == 0 && db == 0 && dk == 0 && da == 0 => {
                if !found_comma {
                    cur_arg_start = i + 1;
                    found_comma = true;
                }
            }
            b'(' => {
                if dp == 0 && db == 0 && dk == 0 {
                    if !found_comma {
                        cur_arg_start = i + 1;
                    }
                    let callee_chain = scan_qualifier_chain_backward_masked(before, i, mask);
                    let callee_raw = callee_chain.last()?;
                    let callee = callee_raw.trim_end_matches("()");
                    if matches!(
                        callee,
                        "if" | "while" | "for" | "when" | "catch" | "fun" | "class"
                    ) {
                        return None;
                    }
                    // A partial receiver before the cursor (`callee(16.d|)`) is not an extra
                    // token: strip it so the expected parameter type still reaches the member
                    // and extension candidates of the receiver expression.
                    let seg = strip_trailing_receiver_expr(
                        before.get(cur_arg_start..prefix_start).unwrap_or("").trim(),
                    );
                    let named_param: Option<&str> = seg
                        .strip_suffix('=')
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty() && s.bytes().all(is_ident_byte));
                    // Only infer positional arg type if there are no other tokens in the current arg
                    if named_param.is_none() && !seg.is_empty() {
                        return None;
                    }
                    // Which parameter slots the arguments before the cursor already filled.
                    // `pick(color = Color.RED, |)` must suggest `shape`, not parameter 1, and
                    // commas inside `Map<String, Int>` are not argument separators (#387).
                    let arg_segments = if named_param.is_none() {
                        extract_arg_segments_angle_aware(
                            before.get(i + 1..cur_arg_start).unwrap_or(""),
                            mask.map(|m| &m[i + 1..cur_arg_start]),
                        )
                    } else {
                        Vec::new()
                    };
                    let synth = IdentOccurrence {
                        name: (callee.to_string()).into(),
                        span: TextSpan {
                            start_byte: cursor_byte,
                            end_byte: cursor_byte,
                            ..TextSpan::default()
                        },
                        kind: if callee_chain.len() > 1 {
                            OccKind::MemberCall
                        } else {
                            OccKind::Call
                        },
                        qualifier_chain: (callee_chain[..callee_chain.len() - 1].to_vec()).into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    };
                    let resolved =
                        resolve_occurrence_with_mode(idx, file_id, &synth, ResolveMode::Lenient)?;
                    match resolved {
                        ResolvedTarget::WorkspaceDecl(did) => {
                            let d = idx.decl(did);
                            let param = if let Some(pname) = named_param {
                                d.params.iter().find(|p| p.name == pname)
                            } else {
                                let names: Vec<&str> =
                                    d.params.iter().map(|p| p.name.as_str()).collect();
                                CallArgContext::next_free_param_index(&arg_segments, &names)
                                    .and_then(|pi| d.params.get(pi))
                            }?;
                            return param.type_ref.as_deref().map(TypeExpr::parse);
                        }
                        ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
                            let cls = idx.binary.lookup_fqn(&fqn)?;
                            if let Some(mname) = member_name {
                                for m in cls
                                    .members
                                    .iter()
                                    .filter(|m| m.is_method() && &*m.name == mname)
                                {
                                    let p_idx = if let Some(pname) = named_param {
                                        m.param_names().iter().position(|n| &**n == pname)
                                    } else {
                                        let names: Vec<&str> =
                                            m.param_names().iter().map(|n| &**n).collect();
                                        CallArgContext::next_free_param_index(
                                            &arg_segments,
                                            &names,
                                        )
                                    };
                                    if let Some(pi) = p_idx {
                                        if let Some(ty) = m.param_types().get(pi) {
                                            return Some(TypeExpr::parse(ty));
                                        }
                                    }
                                }
                            } else {
                                for ctor in &cls.ctor_params {
                                    let p = if let Some(pname) = named_param {
                                        ctor.iter().find(|p| p.name == pname)
                                    } else {
                                        let names: Vec<&str> =
                                            ctor.iter().map(|p| p.name.as_str()).collect();
                                        CallArgContext::next_free_param_index(
                                            &arg_segments,
                                            &names,
                                        )
                                        .and_then(|pi| ctor.get(pi))
                                    };
                                    if let Some(bp) = p {
                                        return Some(TypeExpr::parse(&bp.ty));
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    return None;
                }
                dp -= 1;
            }
            b';' if dp == 0 && db == 0 && dk == 0 => return None,
            _ => {}
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn complete_expected_type_values(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    expected_type: &TypeExpr,
    prefix: &str,
    prefix_lower: &str,
    import_anchor: &ImportAnchor,
    out: &mut CandidateCollector,
) {
    let expanded = expand_typealias(
        idx,
        file_id,
        expected_type,
        enclosing,
        ResolveMode::Lenient,
        0,
    );
    let exp_simple = expanded.simple_base();

    if exp_simple == "Boolean" {
        for kw in ["true", "false"] {
            if matches_query(kw, prefix, prefix_lower) {
                out.push(CompletionCandidate {
                    label: kw.to_string(),
                    kind: CompletionKind::Keyword,
                    detail: Some("Boolean".to_string()),
                    documentation: None,
                    sort_priority: 0,
                    is_local: false,
                    is_extension: false,
                    insert_text: None,
                    is_snippet: false,
                    is_deprecated: false,
                    auto_import: None,
                });
            }
        }
        return;
    }

    match resolve_type_target_with_mode(
        idx,
        file_id,
        &expanded.base,
        enclosing,
        ResolveMode::Lenient,
    ) {
        Some(ResolvedTarget::WorkspaceDecl(tdid)) => {
            let td = idx.decl(tdid);
            if td.kind == DeclKind::EnumClass {
                for &mid in idx.members_of(tdid) {
                    let md = idx.decl(mid);
                    if md.kind == DeclKind::EnumEntry {
                        let qual = format!("{}.{}", td.name, md.name);
                        if matches_query(&md.name, prefix, prefix_lower)
                            || matches_query(&qual, prefix, prefix_lower)
                        {
                            out.push(CompletionCandidate {
                                label: qual,
                                kind: CompletionKind::EnumMember,
                                detail: Some(td.name.clone()),
                                documentation: md.doc.as_deref().map(crate::hover::format_kdoc_markdown),
                                sort_priority: 0,
                                is_local: false,
                                is_extension: false,
                                insert_text: None,
                                is_snippet: false,
                                is_deprecated: md.modifiers.is_deprecated,
                                auto_import: None,
                            });
                        }
                    }
                }
            } else if td.modifiers.is_sealed {
                for &sub_did in idx.direct_subtypes_of(&td.name) {
                    if !is_subtype_of(idx, sub_did, tdid)
                        || !is_decl_visible_from(idx, file_id, enclosing, sub_did)
                    {
                        continue;
                    }
                    let sd = idx.decl(sub_did);
                    let qual = if sd.parent_idx == Some(tdid.idx) && sub_did.file == tdid.file {
                        format!("{}.{}", td.name, sd.name)
                    } else {
                        sd.name.clone()
                    };
                    if matches_query(&sd.name, prefix, prefix_lower)
                        || matches_query(&qual, prefix, prefix_lower)
                    {
                        let (insert_text, is_snippet) = if sd.kind == DeclKind::Object {
                            (None, false)
                        } else if sd.params.is_empty() {
                            (Some(format!("{qual}()")), false)
                        } else {
                            (Some(format!("{qual}($0)")), true)
                        };
                        let auto_imp = if sd.parent_idx == Some(tdid.idx) && sub_did.file == tdid.file {
                            make_auto_import_if_needed(idx, file_id, &td.fqn, import_anchor)
                        } else {
                            make_auto_import_if_needed(idx, file_id, &sd.fqn, import_anchor)
                        };
                        out.push(CompletionCandidate {
                            label: qual,
                            kind: if sd.kind == DeclKind::Object {
                                CompletionKind::Constant
                            } else {
                                CompletionKind::Class
                            },
                            detail: Some(format_decl_signature_for_lang(sd, idx.file(file_id).summary.language)),
                            documentation: sd.doc.as_deref().map(crate::hover::format_kdoc_markdown),
                            sort_priority: 0,
                            is_local: false,
                            is_extension: false,
                            insert_text,
                            is_snippet,
                            is_deprecated: sd.modifiers.is_deprecated,
                            auto_import: auto_imp,
                        });
                    }
                }
            }
            // Companion constants whose return type matches `expected_type`
            for &mid in idx.members_of(tdid) {
                let md = idx.decl(mid);
                if md.kind == DeclKind::CompanionObject {
                    for &cmid in idx.members_of(mid) {
                        let cmd = idx.decl(cmid);
                        if !cmd.kind.is_type()
                            && cmd.receiver_type.is_none()
                            && cmd
                                .return_type
                                .as_deref()
                                .map(|r| TypeExpr::parse(r).simple_base() == exp_simple)
                                .unwrap_or(false)
                        {
                            let qual = format!("{}.{}", td.name, cmd.name);
                            if matches_query(&cmd.name, prefix, prefix_lower)
                                || matches_query(&qual, prefix, prefix_lower)
                            {
                                out.push(CompletionCandidate {
                                    label: qual,
                                    kind: CompletionKind::Constant,
                                    detail: Some(format_decl_signature_for_lang(cmd, idx.file(file_id).summary.language)),
                                    documentation: cmd.doc.clone(),
                                    sort_priority: 0,
                                    is_local: false,
                                    is_extension: false,
                                    insert_text: None,
                                    is_snippet: false,
                                    is_deprecated: cmd.modifiers.is_deprecated,
                                    auto_import: None,
                                });
                            }
                        }
                    }
                }
            }
        }
        Some(ResolvedTarget::BinarySymbol { fqn, .. }) => {
            if let Some(cls) = idx.binary.lookup_fqn(&fqn) {
                for m in &cls.members {
                    if m.is_enum_entry()
                        || (m.is_static()
                            && !m.is_method()
                            && TypeExpr::parse(&m.return_type).simple_base() == exp_simple)
                    {
                        let qual = format!("{}.{}", cls.simple_name, m.name);
                        if matches_query(&m.name, prefix, prefix_lower)
                            || matches_query(&qual, prefix, prefix_lower)
                        {
                            out.push(CompletionCandidate {
                                label: qual,
                                kind: if m.is_enum_entry() {
                                    CompletionKind::EnumMember
                                } else {
                                    CompletionKind::Constant
                                },
                                detail: Some(knav_binary::format_binary_type_display(
                                    &m.return_type,
                                )),
                                documentation: Some(format!("Declared in `{}`", cls.fqn)),
                                sort_priority: 0,
                                is_local: false,
                                is_extension: false,
                                insert_text: None,
                                is_snippet: false,
                                is_deprecated: m.is_deprecated(),
                                auto_import: None,
                            });
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod lexer_tests {
    use super::*;

    #[test]
    fn char_literals_and_interpolated_strings_do_not_poison_completion() {
        let src = "fun f(c: Char, s: String) {\n    if (c == '\"') s.le\n}";
        let pos = src.find("s.le").unwrap() + 4;
        assert!(!is_inside_comment_or_plain_string(
            src,
            pos as u32,
            SourceLanguage::Kotlin
        ));

        let plain = "val x = \"hello\"";
        assert!(is_inside_comment_or_plain_string(
            plain,
            12,
            SourceLanguage::Kotlin
        ));

        // A `"}"` inside `${...}` must not close the interpolation early.
        let interp = "val y = \"${f(\"}\")}\" + z";
        let after = interp.find(" + z").unwrap();
        assert!(!is_inside_comment_or_plain_string(
            interp,
            after as u32,
            SourceLanguage::Kotlin
        ));
    }

    #[test]
    fn call_arg_scanners_ignore_strings_and_brackets() {
        let before = "fun t() { render(\"a(b\", mod";
        let ctx = detect_call_arg_context(before, before.len() - 3).expect("call ctx");
        assert_eq!(ctx.callee_chain.last().map(|s| s.as_str()), Some("render"));
        assert!(ctx.used_named_args.is_empty(), "{:?}", ctx.used_named_args);

        // Cursor-truncated slice: commas inside `[...]` and strings must not split arguments.
        let used = extract_used_named_args(r#"a = [1, 2], b = "x,y", "#);
        assert!(used.contains("a"), "{used:?}");
        assert!(used.contains("b"), "{used:?}");
        assert_eq!(used.len(), 2, "{used:?}");
        // Commas inside brackets must not split arguments into bogus named args.
        let nested = extract_used_named_args("foo = [x = 1, y = 2], z = ");
        assert!(nested.contains("foo"), "{nested:?}");
        assert!(!nested.contains("x") && !nested.contains("y"), "{nested:?}");
    }

    #[test]
    fn java_text_blocks_are_plain_strings() {
        let src = "class A {\n    void f() {\n        String sql = \"\"\"\n            select * from t\n            where name = \n            \"\"\";\n    }\n}\n";
        let pos = src.find("where name = ").unwrap() + "where name = ".len();
        assert!(is_inside_comment_or_plain_string(
            src,
            pos as u32,
            SourceLanguage::Java
        ));
        // Code after the closing delimiter is code again.
        let after = src.rfind(";\n    }").unwrap();
        assert!(!is_inside_comment_or_plain_string(
            src,
            after as u32,
            SourceLanguage::Java
        ));
    }

    #[test]
    fn matching_open_backward_ignores_brackets_inside_strings() {
        let src = "sb.append(\"(\").ap";
        let expect = src.find("append(").unwrap() + "append".len();
        assert_eq!(
            find_matching_open_backward(src.as_bytes(), src.len() - 1, b'(', b')'),
            Some(expect)
        );
    }
}

#[cfg(test)]
mod ranking_tests {
    use super::*;

    fn cand(label: &str, priority: u16, auto_import: bool, deprecated: bool) -> CompletionCandidate {
        CompletionCandidate {
            label: label.to_string(),
            kind: CompletionKind::Function,
            detail: None,
            documentation: None,
            sort_priority: priority,
            is_local: false,
            is_extension: false,
            insert_text: None,
            is_snippet: false,
            is_deprecated: deprecated,
            auto_import: auto_import.then(|| AutoImportEdit {
                fqn: format!("pkg.{label}"),
                insert_line: 1,
                insert_text: format!("import pkg.{label}"),
            }),
        }
    }

    #[test]
    fn lsp_sort_key_matches_finish_order() {
        let mut c = CandidateCollector::new(100, "si".to_string(), None);
        // `size` (len 4) and `single` (len 6) tie on match rank and priority.
        c.push(cand("size", 1, false, false));
        c.push(cand("single", 1, false, false));
        // Equal priority/length: in-scope beats auto-import.
        c.push(cand("sizing", 1, false, false));
        c.push(cand("sizzle", 1, true, false));
        let items = c.finish().items;
        let labels: Vec<String> = items.iter().map(|i| i.label.clone()).collect();
        assert_eq!(labels, ["size", "single", "sizing", "sizzle"]);

        let mut by_key = items;
        by_key.sort_by_cached_key(|i| i.sort_key());
        let key_labels: Vec<String> = by_key.iter().map(|i| i.label.clone()).collect();
        assert_eq!(labels, key_labels);
    }

    #[test]
    fn published_sort_keys_stay_strictly_increasing_across_a_full_member_page() {
        // #521: 300 candidates is more than a `u8` rank can hold. The popularity reorder runs
        // after truncation, so the server order disagrees with the label tie-break inside a
        // saturated rank band: the published key must still increase with the server order.
        let mut c = CandidateCollector::new(
            MAX_MEMBER_COMPLETION_ITEMS,
            "m".to_string(),
            None,
        );
        for i in 0..MAX_MEMBER_COMPLETION_ITEMS {
            c.push(cand(&format!("m{i:03}"), 1, false, false));
        }
        let items = c
            .finish_with(|label| label[1..].parse::<u32>().unwrap_or(0))
            .items;
        assert_eq!(items.len(), MAX_MEMBER_COMPLETION_ITEMS);
        for pair in items.windows(2) {
            assert!(
                pair[0].sort_key() < pair[1].sort_key(),
                "published key {} does not precede {} for server order {} then {}",
                pair[0].sort_key(),
                pair[1].sort_key(),
                pair[0].label,
                pair[1].label
            );
        }
    }

    #[test]
    fn high_tier_prefix_match_still_beats_a_camel_case_match() {
        // #519: a rank-2 prefix match with a high tier (the named-argument band reaches 98)
        // must not saturate onto the same `u8` value as a rank-3 camelCase match.
        let mut c = CandidateCollector::new(100, "se".to_string(), None);
        c.push(cand("SExtraLongName", 90, false, false));
        c.push(cand("getSession", 1, false, false));
        let labels: Vec<String> = c.finish().items.into_iter().map(|i| i.label).collect();
        assert_eq!(labels, ["SExtraLongName", "getSession"]);
    }

    #[test]
    fn in_file_usage_outranks_an_alphabetical_sibling() {
        let mut c = CandidateCollector::new(100, "onNode".to_string(), None);
        c.file_names.insert("onNodeWithText".to_string());
        c.push(cand("onNodeWithTag", 1, false, false));
        c.push(cand("onNodeWithText", 1, false, false));
        let labels: Vec<String> = c.finish().items.into_iter().map(|i| i.label).collect();
        assert_eq!(labels, ["onNodeWithText", "onNodeWithTag"]);
    }

    #[test]
    fn popularity_outranks_an_alphabetical_sibling() {
        let mut c = CandidateCollector::new(100, "onNode".to_string(), None);
        c.push(cand("onNodeWithTag", 1, false, false));
        c.push(cand("onNodeWithText", 1, false, false));
        let labels: Vec<String> = c
            .finish_with(|label| if label == "onNodeWithText" { 7 } else { 1 })
            .items
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(labels, ["onNodeWithText", "onNodeWithTag"]);
    }

    #[test]
    fn constant_line_recency_is_a_total_order() {
        let mut used = cand("USED", 0, false, false);
        used.kind = CompletionKind::Constant;
        let mut unused = cand("UNUSED", 0, false, false);
        unused.kind = CompletionKind::Constant;
        let other = cand("other", 0, false, false);
        // Mixed kind pairs must stay consistent with constant/constant pairs.
        assert_eq!(
            constant_line_recency(&used, &unused, &true, &false),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            constant_line_recency(&used, &other, &true, &false),
            std::cmp::Ordering::Greater,
            "a used constant must also sort after a non-constant"
        );
        assert_eq!(
            constant_line_recency(&unused, &other, &false, &false),
            std::cmp::Ordering::Equal
        );
    }

    #[test]
    fn short_exact_local_demotes_mid_identifier() {
        let mut c = CandidateCollector::new(100, "run".to_string(), Some("runTest".to_string()));
        let mut local = cand("run", 0, false, false);
        local.is_local = true;
        c.push(local);
        c.push(cand("runTest", 1, false, false));
        let labels: Vec<String> = c.finish().items.into_iter().map(|i| i.label).collect();
        assert_eq!(labels[0], "runTest", "{labels:?}");
    }

    #[test]
    fn short_exact_demotes_mid_identifier_even_in_a_member_context() {
        let mut c = CandidateCollector::new(100, "run".to_string(), Some("runTest".to_string()));
        c.set_member_context(true);
        c.push(cand("run", 1, false, false));
        c.push(cand("runTest", 3, false, false));
        let labels: Vec<String> = c.finish().items.into_iter().map(|i| i.label).collect();
        assert_eq!(labels[0], "runTest", "{labels:?}");
    }

    #[test]
    fn short_exact_demotes_while_typing_the_middle_of_an_identifier() {
        // `run|Test`: the complete identifier is `runTest`, so the shorter exact `run` must
        // not win on its local tier.
        let mut c = CandidateCollector::new(100, "run".to_string(), Some("runTest".to_string()));
        c.push(cand("run", 0, false, false));
        c.push(cand("runTest", 2, false, false));
        let labels: Vec<String> = c.finish().items.into_iter().map(|i| i.label).collect();
        assert_eq!(labels[0], "runTest", "{labels:?}");
    }

    #[test]
    fn short_exact_local_keeps_the_exact_bucket_over_a_popular_longer_name() {
        // Regression: the 1-3 char demotion must not apply to an in-scope local. With both
        // names in the same tier, popularity used to push the longer `identity` above `id`.
        let mut c = CandidateCollector::new(100, "id".to_string(), None);
        let mut local = cand("id", 0, false, false);
        local.is_local = true;
        c.push(local);
        c.push(cand("identity", 0, false, false));
        let labels: Vec<String> = c
            .finish_with(|label| if label == "identity" { 9 } else { 1 })
            .items
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(labels[0], "id", "a local exact match must stay first: {labels:?}");
    }

    #[test]
    fn short_exact_receiver_extension_keeps_the_exact_bucket() {
        // Regression: in `16.dp|` the extension is `dp`; demoting it to the prefix bucket
        // let a lower-tier member such as `dpToPx` win.
        let mut c = CandidateCollector::new(100, "dp".to_string(), None);
        c.set_member_context(true);
        c.push(cand("dp", 3, false, false));
        c.push(cand("dpToPx", 1, false, false));
        let labels: Vec<String> = c.finish().items.into_iter().map(|i| i.label).collect();
        assert_eq!(labels[0], "dp", "an exact receiver member must stay first: {labels:?}");
    }

    #[test]
    fn short_exact_global_still_yields_to_a_longer_candidate() {
        // The demotion keeps its original purpose for unqualified globals (`run`, `exp`).
        let mut c = CandidateCollector::new(100, "run".to_string(), None);
        c.push(cand("run", 2, false, false));
        c.push(cand("runTest", 2, false, false));
        let labels: Vec<String> = c
            .finish_with(|label| if label == "runTest" { 9 } else { 1 })
            .items
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(labels[0], "runTest", "a generic global must still demote: {labels:?}");
    }

    #[test]
    fn reserved_extension_slots_survive_the_final_page_truncation() {
        let mut c = CandidateCollector::new(3, String::new(), None);
        c.set_member_context(true);
        c.reserve_for_extensions(2);
        for name in ["m0", "m1", "m2", "m3"] {
            c.push(cand(name, 1, false, false));
        }
        c.in_extension_pass = true;
        for name in ["e0", "e1"] {
            c.push(cand(name, 3, false, false));
        }
        let labels: Vec<String> = c.finish().items.into_iter().map(|i| i.label).collect();
        assert_eq!(labels.len(), 3, "{labels:?}");
        assert!(labels.iter().any(|l| l == "e0"), "{labels:?}");
        assert!(labels.iter().any(|l| l == "e1"), "{labels:?}");
    }

    #[test]
    fn empty_member_menu_uses_popularity_within_a_scope_tier() {
        let mut c = CandidateCollector::new(100, String::new(), None);
        c.set_member_context(true);
        c.push(cand("rare", 1, false, false));
        c.push(cand("common", 1, false, false));
        let labels: Vec<String> = c
            .finish_with(|label| if label == "common" { 9 } else { 1 })
            .items
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(labels, ["common", "rare"]);
    }

    #[test]
    fn empty_identifier_menu_keeps_declaration_order_without_popularity() {
        // The same popularity input must NOT reorder a non-member menu: popularity is only a
        // post-truncation tie-break there and the query is empty, so it is disabled.
        let mut c = CandidateCollector::new(100, String::new(), None);
        c.push(cand("rare", 1, false, false));
        c.push(cand("common", 1, false, false));
        let labels: Vec<String> = c
            .finish_with(|label| if label == "common" { 9 } else { 1 })
            .items
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(labels, ["rare", "common"]);
    }

    #[test]
    fn empty_member_menu_keeps_an_expected_type_match_first() {
        let mut c = CandidateCollector::new(100, String::new(), None);
        c.set_member_context(true);
        c.file_names.insert("used".to_string());
        c.push(cand("used", 1, false, false));
        c.push(cand("expected", 0, false, false));
        let labels: Vec<String> = c.finish().items.into_iter().map(|i| i.label).collect();
        assert_eq!(labels, ["expected", "used"]);
    }

    #[test]
    fn reserved_slots_survive_a_member_flood_for_extensions() {
        // Raw cap is `max_items * 3` = 3. One slot is reserved for the extension pass.
        let mut c = CandidateCollector::new(1, String::new(), None);
        c.reserve_for_extensions(1);
        c.push(cand("m0", 0, false, false));
        c.push(cand("m1", 0, false, false));
        assert!(
            c.is_full(),
            "members must stop before consuming the reserve"
        );
        c.push(cand("m2", 0, false, false));
        assert_eq!(c.items.len(), 2);
        c.release_reserved();
        c.push(cand("padding", 2, false, false));
        assert_eq!(c.items.len(), 3);
    }

    #[test]
    fn empty_prefix_member_page_keeps_a_common_extension() {
        use knav_index::BuildOptions;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        // A receiver with far more members than one page, plus an in-scope extension that a
        // user of `big.` would expect to see.
        let mut src = String::from("package com.app\n\nclass Big {\n");
        for i in 0..130 {
            src.push_str(&format!("    fun member{i:03}() {{}}\n"));
        }
        src.push_str(
            "}\n\nfun Big.padding(): Int = 1\n\nfun use(big: Big) {\n    val x = big.\n}\n",
        );
        let path = root.join("app/src/main/kotlin/com/app/Demo.kt");
        std::fs::write(&path, &src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let line = src.lines().position(|l| l.contains("big.")).unwrap() as u32;
        let line_text = src.lines().nth(line as usize).unwrap();
        let col = (line_text.find("big.").unwrap() + "big.".len()) as u32;
        let res = complete_at(&idx, fid, &src, line, col);
        let labels: Vec<&str> = res.items.iter().map(|i| i.label.as_str()).collect();
        assert!(
            labels.contains(&"padding"),
            "padding was truncated out of the {}-item page: {:?}",
            labels.len(),
            &labels[..labels.len().min(20)]
        );
    }

    #[test]
    fn empty_prefix_member_page_is_incomplete_past_the_member_page() {
        use knav_index::BuildOptions;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let mut src = String::from("package com.app\n\nclass Big {\n");
        for i in 0..350 {
            src.push_str(&format!("    fun member{i:03}() {{}}\n"));
        }
        src.push_str("}\n\nfun use(big: Big) {\n    val x = big.\n}\n");
        let path = root.join("app/src/main/kotlin/com/app/Demo.kt");
        std::fs::write(&path, &src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let line = src.lines().position(|l| l.contains("big.")).unwrap() as u32;
        let line_text = src.lines().nth(line as usize).unwrap();
        let col = (line_text.find("big.").unwrap() + "big.".len()) as u32;
        let res = complete_at(&idx, fid, &src, line, col);
        assert_eq!(res.items.len(), MAX_MEMBER_COMPLETION_ITEMS);
        assert!(res.is_incomplete, "a truncated page must stay incomplete");
    }

    #[test]
    fn empty_prefix_member_menu_ranks_an_in_file_extension_first() {
        use knav_index::BuildOptions;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        // The receiver type lives in another file, so its members are not "in file" merely
        // because they are declared next to the completion site.
        let mut big = String::from("package com.app\n\nclass Big {\n");
        for i in 0..350 {
            big.push_str(&format!("    fun member{i:03}() {{}}\n"));
        }
        big.push_str("}\n\nfun Big.padding(): Int = 1\n");
        std::fs::write(root.join("app/src/main/kotlin/com/app/Big.kt"), &big).unwrap();
        let src =
            "package com.app\n\nfun use(big: Big) {\n    val used = big.padding()\n    val x = big.\n}\n";
        let path = root.join("app/src/main/kotlin/com/app/Demo.kt");
        std::fs::write(&path, src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let line = src.lines().position(|l| l.contains("val x = big.")).unwrap() as u32;
        let line_text = src.lines().nth(line as usize).unwrap();
        let col = (line_text.find("big.").unwrap() + "big.".len()) as u32;
        let res = complete_at(&idx, fid, src, line, col);
        let pos = res.items.iter().position(|i| i.label == "padding");
        assert_eq!(
            pos,
            Some(0),
            "an extension already used in this file must outrank 350 never-used members"
        );
    }

    #[test]
    fn lsp_sort_key_matches_finish_order_for_non_ascii_labels() {
        // `İa`.to_lowercase() is `i` + combining dot + `a` (4 bytes) while both labels are
        // 3 bytes: a byte length in the key would invert the comparator's lowercase order.
        let mut c = CandidateCollector::new(100, String::new(), None);
        c.push(cand("İa", 1, false, false));
        c.push(cand("Zab", 1, false, false));
        let items = c.finish().items;
        let labels: Vec<String> = items.iter().map(|i| i.label.clone()).collect();
        let mut by_key = items;
        by_key.sort_by_cached_key(|i| i.sort_key());
        let key_labels: Vec<String> = by_key.iter().map(|i| i.label.clone()).collect();
        assert_eq!(labels, key_labels);
    }

    #[test]
    fn deprecated_candidates_are_demoted() {
        let mut c = CandidateCollector::new(100, "m".to_string(), None);
        c.push(cand("min", 0, false, true));
        c.push(cand("minOrNull", 0, false, false));
        let items = c.finish().items;
        let labels: Vec<String> = items.iter().map(|i| i.label.clone()).collect();
        assert_eq!(labels, ["minOrNull", "min"]);

        let mut by_key = items;
        by_key.sort_by_cached_key(|i| i.sort_key());
        let key_labels: Vec<String> = by_key.iter().map(|i| i.label.clone()).collect();
        assert_eq!(labels, key_labels);
    }

    #[test]
    fn deprecated_binary_member_is_flagged_and_sorts_after_replacement() {
        let cls = BinaryClass {
            fqn: "kotlin.collections.List".to_string(),
            simple_name: "List".to_string(),
            package: "kotlin.collections".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: 0,
            is_deprecated: false,
        };
        let mk = |name: &str, deprecated: bool| {
            knav_binary::BinaryMember::new(
                name,
                true,
                false,
                false,
                false,
                false,
                false,
                None,
                Vec::new(),
                Vec::new(),
                &[],
                "Any",
            )
            .with_deprecated(deprecated)
        };
        let min = mk("min", true);
        let min_or_null = mk("minOrNull", false);
        assert!(
            make_binary_member_candidate(&cls, &min, 0, None, false).is_deprecated,
            "binary @Deprecated must reach the completion candidate"
        );
        let mut c = CandidateCollector::new(100, "m".to_string(), None);
        c.push(make_binary_member_candidate(&cls, &min, 0, None, false));
        c.push(make_binary_member_candidate(&cls, &min_or_null, 0, None, false));
        let labels: Vec<String> = c.finish().items.into_iter().map(|i| i.label).collect();
        assert_eq!(labels, ["minOrNull", "min"]);
    }

    #[test]
    fn collector_is_full_at_the_raw_cap() {
        let mut c = CandidateCollector::new(1, String::new(), None);
        for i in 0..3 {
            c.push(cand(&format!("x{i}"), 0, false, false));
        }
        assert!(c.is_full());
        c.push(cand("extra", 0, false, false));
        assert_eq!(c.items.len(), 3);
        assert!(c.is_incomplete);
    }

    #[test]
    fn binary_member_formatting_stops_at_the_cap() {
        let members: Vec<knav_binary::BinaryMember> = (0..10)
            .map(|i| {
                knav_binary::BinaryMember::new(
                    format!("m{i}"),
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    Vec::new(),
                    Vec::new(),
                    &[],
                    "Unit",
                )
            })
            .collect();
        let cls = BinaryClass {
            fqn: "pkg.Big".to_string(),
            simple_name: "Big".to_string(),
            package: "pkg".to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members,
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: 0,
            is_deprecated: false,
        };
        let mut out = CandidateCollector::new(1, String::new(), None);
        for i in 0..3 {
            out.push(cand(&format!("x{i}"), 0, false, false));
        }
        assert!(out.is_full());
        push_binary_members(&cls, "pkg.Big", "", false, false, true, false, 1, None, &mut out);
        assert_eq!(out.items.len(), 3);
        assert!(out.is_incomplete);
    }

    #[test]
    fn named_args_keep_parameter_declaration_order() {
        use knav_index::BuildOptions;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let src = "package com.app\n\nfun configure(alpha: Int, zulu: Int, mid: Int) {}\nfun call() { configure() }\n";
        let path = root.join("app/src/main/kotlin/com/app/Demo.kt");
        std::fs::write(&path, src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let line = 3u32;
        let line_text = src.lines().nth(3).unwrap();
        let col = (line_text.find("configure(").unwrap() + "configure(".len()) as u32;
        let params: Vec<String> = complete_at(&idx, fid, src, line, col)
            .items
            .into_iter()
            .filter(|i| i.kind == CompletionKind::Parameter && i.label.ends_with(" ="))
            .map(|i| i.label)
            .collect();
        assert_eq!(params, ["alpha =", "zulu =", "mid ="]);
    }

    #[test]
    fn named_args_outrank_a_same_named_local() {
        use knav_index::BuildOptions;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let src = "package com.app\n\nfun configure(alpha: Int, alpine: Int, zulu: Int) {}\nfun call() {\n    val alpha = 1\n    configure(alpha = )\n}\n";
        let path = root.join("app/src/main/kotlin/com/app/Demo.kt");
        std::fs::write(&path, src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let line = 5u32;
        let line_text = src.lines().nth(5).unwrap();
        let col = (line_text.find("configure(").unwrap() + "configure(alpha".len()) as u32;
        // The full ordered list: the matching named parameter first, then the in-scope local
        // that shares `alpha`'s name (it may not outrank `alpha =`).
        let labels: Vec<String> = complete_at(&idx, fid, src, line, col)
            .items
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(labels, ["alpha =", "alpha"]);
    }

    #[test]
    fn named_arg_outranks_a_same_named_local_in_the_first_argument_token() {
        use knav_index::BuildOptions;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let src = "package com.app\n\nfun configure(alpha: Int, alpine: Int, zulu: Int) {}\nfun call() {\n    val alpha = 1\n    configure(alpha)\n}\n";
        let path = root.join("app/src/main/kotlin/com/app/Demo.kt");
        std::fs::write(&path, src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let line = 5u32;
        let line_text = src.lines().nth(5).unwrap();
        let col = (line_text.find("configure(").unwrap() + "configure(alpha".len()) as u32;
        // `alpha` is the first token of a call argument, so it is an argument-name slot even
        // before `=` is typed: the parameter is the intended next token and must outrank the
        // same-named local (#509).
        let labels: Vec<String> = complete_at(&idx, fid, src, line, col)
            .items
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert_eq!(labels, ["alpha =", "alpha"]);
    }

    #[test]
    fn named_arg_prefix_outranks_a_global_with_the_exact_typed_name() {
        use knav_index::BuildOptions;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let src = "package com.app\n\nfun exp(x: Double): Double = x\nfun configure(expanded: Boolean) {}\nfun call() {\n    configure(exp)\n}\n";
        let path = root.join("app/src/main/kotlin/com/app/Demo.kt");
        std::fs::write(&path, src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let line = 5u32;
        let line_text = src.lines().nth(5).unwrap();
        let col = (line_text.find("configure(").unwrap() + "configure(exp".len()) as u32;
        let labels: Vec<String> = complete_at(&idx, fid, src, line, col)
            .items
            .into_iter()
            .map(|i| i.label)
            .collect();
        // The global `exp` is an exact match for the typed text, but the caret is in an
        // argument-name slot: the callee's unfilled `expanded` parameter is the next token.
        assert_eq!(labels[..2], ["expanded =", "exp"]);
    }

    #[test]
    fn named_arg_prefix_coverage_beats_declaration_order() {
        // `windowA` covers 7 characters of `windowAdaptiveInfo` but only 6 of `windowSize`,
        // so the later declaration wins over the earlier one.
        assert!(
            named_arg_priority(3, "windowAdaptiveInfo", "windowA")
                < named_arg_priority(0, "windowSize", "windowA")
        );
        // Equal coverage falls back to declaration order.
        assert!(
            named_arg_priority(0, "windowAdaptiveInfo", "win")
                < named_arg_priority(3, "windowSize", "win")
        );
    }

    #[test]
    fn named_arg_equal_coverage_falls_back_to_declaration_order() {
        use knav_index::BuildOptions;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let src = "package com.app\n\nfun configure(windowAdaptiveInfo: Int, windowSize: Int) {}\nfun call() { configure(win) }\n";
        let path = root.join("app/src/main/kotlin/com/app/Demo.kt");
        std::fs::write(&path, src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let line = 3u32;
        let line_text = src.lines().nth(3).unwrap();
        let col = (line_text.find("configure(").unwrap() + "configure(win".len()) as u32;
        // Both names cover exactly `win`: the earlier parameter keeps the slot.
        let params: Vec<String> = complete_at(&idx, fid, src, line, col)
            .items
            .into_iter()
            .filter(|i| i.kind == CompletionKind::Parameter && i.label.ends_with(" ="))
            .map(|i| i.label)
            .collect();
        assert_eq!(params, ["windowAdaptiveInfo =", "windowSize ="]);
    }

    #[test]
    fn extension_reservation_keeps_the_best_members() {
        let mut c = CandidateCollector::new(4, String::new(), None);
        c.set_member_context(true);
        c.reserve_for_extensions(2);
        for name in ["m0", "m1", "m2", "m3", "m4", "m5"] {
            c.push(cand(name, 1, false, false));
        }
        c.in_extension_pass = true;
        for name in ["e0", "e1"] {
            c.push(cand(name, 3, false, false));
        }
        let labels: Vec<String> = c.finish().items.into_iter().map(|i| i.label).collect();
        eprintln!("PAGE: {labels:?}");
        assert!(
            labels.contains(&"m0".to_string()) && labels.contains(&"m1".to_string()),
            "the best members must survive the extension reservation: {labels:?}"
        );
    }
}

#[cfg(test)]
mod scope_regression_tests {
    use super::*;
    use knav_index::BuildOptions;

    /// Build a one-file project from `marked` (caret written as `|`) and return the labels
    /// offered at the caret, in completion order.
    fn complete_labels(marked: &str) -> Vec<String> {
        complete_items(marked)
            .into_iter()
            .map(|i| i.label)
            .collect()
    }

    /// Like [`complete_labels`], but keeps the full candidates (label, detail).
    fn complete_items(marked: &str) -> Vec<CompletionCandidate> {
        complete_items_in(marked, "app/src/main/kotlin/com/app/Demo.kt")
    }

    /// Like [`complete_items`], but indexes `marked` as `rel_path` (e.g. a `.java` file).
    fn complete_items_in(marked: &str, rel_path: &str) -> Vec<CompletionCandidate> {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let caret = marked.find('|').expect("caret marker");
        let src = marked.replacen('|', "", 1);
        let path = root.join(rel_path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let before = &src[..caret];
        let line = before.matches('\n').count() as u32;
        let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let col = (caret - line_start) as u32;
        complete_at(&idx, fid, &src, line, col).items
    }

    #[test]
    fn android_resource_from_the_current_module_outranks_a_dependency() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            "include(\":app\")\ninclude(\":lib\")\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
        std::fs::create_dir_all(root.join("lib/src/main/res/values")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            "dependencies { implementation(project(\":lib\")) }\n",
        )
        .unwrap();
        std::fs::write(root.join("lib/build.gradle.kts"), "").unwrap();
        // The dependency's resource sorts first alphabetically; only module distance can
        // put the caller's own resource before it.
        std::fs::write(
            root.join("app/src/main/res/values/strings.xml"),
            "<resources><string name=\"zzz_app\">app</string></resources>",
        )
        .unwrap();
        std::fs::write(
            root.join("lib/src/main/res/values/strings.xml"),
            "<resources><string name=\"aaa_lib\">lib</string></resources>",
        )
        .unwrap();
        let src = "package com.app\nfun f() { val x = R.string. }\n";
        let path = root.join("app/src/main/kotlin/com/app/Demo.kt");
        std::fs::write(&path, src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let caret = src.find("R.string.").unwrap() + "R.string.".len();
        let before = &src[..caret];
        let line = before.matches('\n').count() as u32;
        let col = before.rsplit('\n').next().map_or(0, |l| l.len()) as u32;
        let labels: Vec<String> = complete_at(&idx, fid, src, line, col)
            .items
            .into_iter()
            .map(|i| i.label)
            .collect();
        let app = labels.iter().position(|l| l == "zzz_app");
        let lib = labels.iter().position(|l| l == "aaa_lib");
        assert!(
            matches!((app, lib), (Some(a), Some(b)) if a < b),
            "{labels:?}"
        );
    }

    #[test]
    fn truncated_buffer_recovers_receiver_type_from_constructor_property() {
        // An unclosed class/function at EOF loses every declaration in tree-sitter recovery,
        // so `repo` has no indexed member to bind to. The explicit `: Repo` in the visible
        // text must still resolve the dot menu.
        let labels = complete_labels(
            "package com.app\n\
             interface Repo { suspend fun fetchItems(): Int }\n\
             class Helper(private val repo: Repo) {\n\
                 suspend fun f() {\n\
                     val items = repo.|",
        );
        assert!(labels.iter().any(|l| l == "fetchItems"), "{labels:?}");
    }

    #[test]
    fn truncated_buffer_recovers_local_type_through_an_initializer_chain() {
        let labels = complete_labels(
            "package com.app\n\
             class Bag { val size: Int = 0 }\n\
             interface Repo { fun makeBag(): Bag }\n\
             class Helper(private val repo: Repo) {\n\
                 fun f() {\n\
                     val items = repo.makeBag()\n\
                     items.|",
        );
        assert!(labels.iter().any(|l| l == "size"), "{labels:?}");
    }

    #[test]
    fn truncated_buffer_recovers_local_type_through_a_stdlib_step() {
        let labels = complete_labels(
            "package com.app\n\
             class Bag { val size: Int = 0 }\n\
             fun f(boxes: List<Bag>) {\n\
                 val first = boxes.first()\n\
                 first.|",
        );
        assert!(labels.iter().any(|l| l == "size"), "{labels:?}");
    }

    #[test]
    fn exact_prefix_outranks_a_camel_case_match() {
        // #519: `getSession` is only a camelCase match for `se`, while `session` is a literal
        // prefix and `SExtra` a case-insensitive one. The composite must not saturate and let
        // the weaker camelCase match win.
        let labels = complete_labels(
            "package com.app\n\
             class Session { fun session() {} fun getSession() {} fun SExtra() {} }\n\
             fun f(s: Session) { s.se| }\n",
        );
        let pos = |name: &str| {
            labels
                .iter()
                .position(|l| l == name)
                .unwrap_or_else(|| panic!("{name} missing from {labels:?}"))
        };
        assert!(pos("session") < pos("getSession"), "{labels:?}");
        assert!(pos("SExtra") < pos("getSession"), "{labels:?}");
    }

    #[test]
    fn override_stub_keeps_both_undeclared_overloads() {
        let items = complete_items(
            "package com.app\n\
             class State\n\
             interface Renderer { fun render(s: State); fun render(s: State, force: Boolean) }\n\
             class R : Renderer {\n\
                 override |\n\
             }\n",
        );
        let mut inserts: Vec<String> = items
            .iter()
            .filter(|i| i.label == "render")
            .filter_map(|i| i.insert_text.clone())
            .collect();
        inserts.sort();
        inserts.dedup();
        assert_eq!(inserts.len(), 2, "{inserts:?}");
    }

    /// Build a one-file project from `marked` (caret written as `|`) with extra binary
    /// classes pushed into the index, and return the completion candidates at the caret.
    fn complete_items_with_binary(
        marked: &str,
        classes: Vec<BinaryClass>,
    ) -> Vec<CompletionCandidate> {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let caret = marked.find('|').expect("caret marker");
        let src = marked.replacen('|', "", 1);
        let path = root.join("app/src/main/kotlin/com/app/Demo.kt");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &src).unwrap();
        let mut idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        idx.binary.classes.extend(classes);
        idx.binary.rebuild_maps();
        let fid = idx.file_id_for_path(&path).unwrap();
        let before = &src[..caret];
        let line = before.matches('\n').count() as u32;
        let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let col = (caret - line_start) as u32;
        complete_at(&idx, fid, &src, line, col).items
    }

    fn binary_class(
        fqn: &str,
        kind: BinaryClassKind,
        type_params: &[&str],
        super_fqn: Option<&str>,
        members: Vec<BinaryMember>,
    ) -> BinaryClass {
        let simple_name = fqn.rsplit('.').next().unwrap().to_string();
        let package = fqn.rsplit_once('.').map(|(p, _)| p.to_string()).unwrap_or_default();
        BinaryClass {
            fqn: fqn.to_string(),
            simple_name,
            package,
            kind,
            super_fqn: super_fqn.map(str::to_string),
            interfaces: Vec::new(),
            members,
            ctor_params: Vec::new(),
            type_params: type_params.iter().map(|s| s.to_string()).collect(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        }
    }

    #[test]
    fn override_stub_substitutes_transitive_generic_supertypes() {
        let items = complete_items(
            "package com.app\n\
             interface Base<T> { fun value(): T }\n\
             interface Mid<T> : Base<T>\n\
             class Impl : Mid<String> {\n\
                 override |\n\
             }\n",
        );
        let item = items
            .iter()
            .find(|i| i.label == "value")
            .unwrap_or_else(|| panic!("value missing: {:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>()));
        let ins = item.insert_text.as_deref().unwrap_or("");
        assert!(ins.contains(": String"), "transitive generic not substituted: {ins:?}");
    }

    #[test]
    fn override_stub_substitutes_binary_supertype_arguments() {
        let items = complete_items_with_binary(
            "package com.app\n\
             import java.util.ArrayList\n\
             class Impl : ArrayList<String> {\n\
                 override |\n\
             }\n",
            vec![
                binary_class(
                    "java.util.ArrayList",
                    BinaryClassKind::Class,
                    &["E"],
                    Some("java.util.AbstractList"),
                    Vec::new(),
                ),
                binary_class(
                    "java.util.AbstractList",
                    BinaryClassKind::Class,
                    &["E"],
                    None,
                    vec![BinaryMember::new(
                        "zqGet",
                        true,
                        false,
                        false,
                        false,
                        false,
                        false,
                        None,
                        vec![],
                        vec![],
                        &[],
                        "E",
                    )],
                ),
            ],
        );
        let item = items
            .iter()
            .find(|i| i.label == "zqGet")
            .unwrap_or_else(|| panic!("zqGet missing: {:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>()));
        let ins = item.insert_text.as_deref().unwrap_or("");
        assert!(ins.contains(": String"), "binary generic not substituted: {ins:?}");
    }

    /// #516: binary packages participate in package-segment completion too.
    #[test]
    fn package_qualifier_offers_binary_subpackage() {
        let items = complete_items_with_binary(
            "package com.app\n\nfun use() {\n    androidx.com|\n}\n",
            vec![binary_class(
                "androidx.compose.ui.Foo",
                BinaryClassKind::Class,
                &[],
                None,
                Vec::new(),
            )],
        );
        assert!(
            items
                .iter()
                .any(|i| i.label == "compose" && i.kind == CompletionKind::Module),
            "binary compose sub-package missing: {:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
    }

    #[test]
    fn sealed_subtype_expected_type_value_carries_auto_import() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let model = root.join("app/src/main/kotlin/com/model");
        let app = root.join("app/src/main/kotlin/com/app");
        std::fs::create_dir_all(&model).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            model.join("UiState.kt"),
            "package com.model\nsealed interface UiState\n",
        )
        .unwrap();
        std::fs::write(
            model.join("Loading.kt"),
            "package com.model\ndata object Loading : UiState\n",
        )
        .unwrap();
        let src = "package com.app\n\nimport com.model.UiState\n\nfun render(): UiState {\n    val x: UiState = \n}\n";
        let path = app.join("Demo.kt");
        std::fs::write(&path, src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let line = 5u32;
        let line_text = src.lines().nth(5).unwrap();
        let col = line_text.find('=').unwrap() as u32 + 2;
        let items = complete_at(&idx, fid, src, line, col).items;
        let item = items
            .iter()
            .find(|i| i.label == "Loading")
            .unwrap_or_else(|| panic!("Loading missing: {:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>()));
        let ai = item
            .auto_import
            .as_ref()
            .unwrap_or_else(|| panic!("Loading has no auto-import: {item:?}"));
        assert_eq!(ai.fqn, "com.model.Loading");
    }

    #[test]
    fn unqualified_completion_in_with_scope_includes_receiver_members() {
        let labels = complete_labels(
            "package com.app\n\
             class View { fun visibility() {} }\n\
             fun use(view: View) {\n\
                 with(view) {\n\
                     vis|\n\
                 }\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "visibility"), "{labels:?}");
    }

    #[test]
    fn unqualified_completion_in_receiver_lambda_includes_receiver_members() {
        let labels = complete_labels(
            "package com.app\n\
             class Scope { fun alpha() {} }\n\
             fun scope(content: Scope.() -> Unit) {}\n\
             fun use() {\n\
                 scope {\n\
                     al|\n\
                 }\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "alpha"), "{labels:?}");
    }

    /// #511: an inner shadowing local must rank above the shadowed outer parameter, and a
    /// shadowing `val` of the same kind must win deduplication with its inner type.
    #[test]
    fn inner_shadowing_local_ranks_above_outer_binding() {
        // Variable shadowing an outer Parameter (different CompletionKind -> both kept, inner first).
        let items = complete_items(
            "package com.app\n\
             fun demo(item: String) {\n\
                 run {\n\
                     val item: Int = 1\n\
                     it|\n\
                 }\n\
             }\n",
        );
        let inner_pos = items
            .iter()
            .position(|c| {
                c.label == "item"
                    && c.kind == CompletionKind::Variable
                    && c.detail.as_deref() == Some("Int")
            })
            .unwrap_or_else(|| panic!("inner shadowing `item: Int` missing: {items:#?}"));
        let outer_pos = items
            .iter()
            .position(|c| {
                c.label == "item"
                    && c.kind == CompletionKind::Parameter
                    && c.detail.as_deref() == Some("String")
            })
            .unwrap_or_else(|| panic!("outer `item: String` missing: {items:#?}"));
        assert!(
            inner_pos < outer_pos,
            "inner shadowing local (idx {inner_pos}) must rank above outer parameter (idx {outer_pos}): {items:#?}"
        );

        // Variable shadowing an outer Variable (same CompletionKind -> inner wins dedup with inner type).
        let items = complete_items(
            "package com.app\n\
             fun demo() {\n\
                 val value: String = \"outer\"\n\
                 run {\n\
                     val value: Int = 42\n\
                     valu|\n\
                 }\n\
             }\n",
        );
        let value = items
            .iter()
            .find(|c| c.label == "value")
            .unwrap_or_else(|| panic!("`value` missing: {items:#?}"));
        assert_eq!(
            value.detail.as_deref(),
            Some("Int"),
            "inner shadowing `val value: Int` must supersede outer `String`: {value:#?}"
        );
    }

    /// #511: inner-scope locals outrank outer-scope locals even when the inner scope declares
    /// many siblings, and deeper locals still outrank implicit receivers and imports.
    #[test]
    fn inner_scope_locals_rank_above_outer_scope_locals_and_imports() {
        let items = complete_items(
            "package com.app\n\
             val itemGlobal: Int = 0\n\
             fun demo(itemOuter: Int) {\n\
                 run {\n\
                     val itemA = 1\n\
                     val itemB = 2\n\
                     val itemC = 3\n\
                     val itemD = 4\n\
                     val itemInner = 5\n\
                     ite|\n\
                 }\n\
             }\n",
        );
        let pos = |name: &str| {
            items
                .iter()
                .position(|c| c.label == name)
                .unwrap_or_else(|| panic!("`{name}` missing: {items:#?}"))
        };
        assert!(
            pos("itemInner") < pos("itemA"),
            "more recently declared local in the same scope should rank first: {items:#?}"
        );
        assert!(
            pos("itemA") < pos("itemOuter"),
            "inner-scope local must outrank outer-scope local even with 5 inner siblings: {items:#?}"
        );
        assert!(
            pos("itemOuter") < pos("itemGlobal"),
            "outer-scope local must still outrank same-file top-level declarations: {items:#?}"
        );
    }

    /// #511: a Compose-style lambda receiver member ranks above an enclosing-class member of
    /// the same name (both when deduplicated and when signatures differ), and nested lambda
    /// receivers rank innermost before outer.
    #[test]
    fn compose_receiver_member_ranks_above_enclosing_class_member_of_same_name() {
        // Different arity -> both candidates survive dedup, Compose receiver member must rank first.
        let items = complete_items(
            "package com.app\n\
             interface BoxScope { fun align(spec: String): String }\n\
             fun Box(content: BoxScope.() -> Unit) {}\n\
             class MyScreen {\n\
                 fun align(): Int = 1\n\
                 fun render() {\n\
                     Box {\n\
                         al|\n\
                     }\n\
                 }\n\
             }\n",
        );
        let box_pos = items
            .iter()
            .position(|c| c.label == "align" && c.detail.as_deref().is_some_and(|d| d.contains("String")))
            .unwrap_or_else(|| panic!("BoxScope.align missing: {items:#?}"));
        let cls_pos = items
            .iter()
            .position(|c| c.label == "align" && c.detail.as_deref().is_some_and(|d| d.contains("Int")))
            .unwrap_or_else(|| panic!("MyScreen.align missing: {items:#?}"));
        assert!(
            box_pos < cls_pos,
            "BoxScope.align (idx {box_pos}) must rank above MyScreen.align (idx {cls_pos}): {items:#?}"
        );
        assert!(
            !items[cls_pos].is_extension,
            "enclosing class member after lambda receiver must not inherit is_extension=true"
        );

        // Nested receiver scopes: innermost receiver > outer receiver > enclosing class.
        let items = complete_items(
            "package com.app\n\
             interface OuterScope { fun slotOuter(): Int }\n\
             interface InnerScope { fun slotInner(): Int }\n\
             fun Outer(content: OuterScope.() -> Unit) {}\n\
             fun Inner(content: InnerScope.() -> Unit) {}\n\
             class Host {\n\
                 fun slotHost(): Int = 0\n\
                 fun draw() {\n\
                     Outer {\n\
                         Inner {\n\
                             slo|\n\
                         }\n\
                     }\n\
                 }\n\
             }\n",
        );
        let pos = |name: &str| {
            items
                .iter()
                .position(|c| c.label == name)
                .unwrap_or_else(|| panic!("`{name}` missing: {items:#?}"))
        };
        assert!(
            pos("slotInner") < pos("slotOuter"),
            "inner lambda receiver must outrank outer lambda receiver: {items:#?}"
        );
        assert!(
            pos("slotOuter") < pos("slotHost"),
            "outer lambda receiver must outrank enclosing class member: {items:#?}"
        );
    }

    #[test]
    fn non_ascii_identifiers_extend_prefix_and_qualifier_chain() {
        let labels = complete_labels(
            "package com.app\n\
             class Café { fun brew() {} }\n\
             fun f(café: Café) {\n\
                 café.|\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "brew"), "{labels:?}");

        let labels = complete_labels(
            "package com.app\n\
             fun f() {\n\
                 val café = 1\n\
                 val zzz = 2\n\
                 café|\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "café"), "{labels:?}");
        assert!(!labels.iter().any(|l| l == "zzz"), "{labels:?}");
    }

    #[test]
    fn named_args_resolve_the_call_inside_a_string_template() {
        let labels = complete_labels(
            "package com.app\n\
             fun render(name: String, count: Int) {}\n\
             fun check(label: String, flag: Boolean) {}\n\
             fun f() {\n\
                 check(\"value: ${render(|)}\", true)\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "name ="), "{labels:?}");
        assert!(labels.iter().any(|l| l == "count ="), "{labels:?}");
        assert!(!labels.iter().any(|l| l == "flag ="), "{labels:?}");
    }

    #[test]
    fn expected_type_ranks_member_completions() {
        let labels = complete_labels(
            "package com.app\n\
             interface Foo\n\
             interface Bar\n\
             class Factory {\n\
                 fun makeBar(): Bar = TODO()\n\
                 fun makeFoo(): Foo = TODO()\n\
             }\n\
             fun f(factory: Factory) {\n\
                 val x: Foo = factory.|\n\
             }\n",
        );
        let foo = labels.iter().position(|l| l == "makeFoo");
        let bar = labels.iter().position(|l| l == "makeBar");
        assert!(foo.is_some() && bar.is_some(), "{labels:?}");
        assert!(foo < bar, "{labels:?}");
    }

    /// #510: `Int.dp` is an extension while `Int.dec` is a member of the receiver, so without
    /// the expected type the member always wins. `padding(16.dp)` expects `Dp`, so `dp` must be
    /// promoted above the receiver's own members.
    #[test]
    fn expected_type_ranks_extension_above_receiver_members() {
        let items = complete_items_with_binary(
            "package com.app\n\
             class Dp\n\
             class Modifier { fun padding(value: Dp) {} }\n\
             fun Int.dp(): Dp = Dp()\n\
             fun use(m: Modifier) {\n\
                 m.padding(16.d|)\n\
             }\n",
            vec![binary_class(
                "kotlin.Int",
                BinaryClassKind::Class,
                &[],
                None,
                vec![BinaryMember::new(
                    "dec",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    vec![],
                    vec![],
                    &[],
                    "kotlin.Int",
                )],
            )],
        );
        let labels: Vec<String> = items.into_iter().map(|i| i.label).collect();
        let dp = labels
            .iter()
            .position(|l| l == "dp")
            .unwrap_or_else(|| panic!("dp missing: {labels:?}"));
        let dec = labels
            .iter()
            .position(|l| l == "dec")
            .unwrap_or_else(|| panic!("dec missing: {labels:?}"));
        assert!(dp < dec, "expected `dp` before `dec`: {labels:?}");
    }

    /// #510: the expected element type promotes the `Iterable.first` extension over an
    /// unrelated member of the receiver sharing the `fi` prefix.
    #[test]
    fn expected_type_ranks_extension_on_iterable_receiver() {
        let labels = complete_labels(
            "package com.app\n\
             interface Iterable<T> { fun find(): Int }\n\
             fun Iterable<String>.first(): String = \"\"\n\
             fun f(xs: Iterable<String>) {\n\
                 val s: String = xs.fi|\n\
             }\n",
        );
        let first = labels
            .iter()
            .position(|l| l == "first")
            .unwrap_or_else(|| panic!("first missing: {labels:?}"));
        let find = labels
            .iter()
            .position(|l| l == "find")
            .unwrap_or_else(|| panic!("find missing: {labels:?}"));
        assert!(first < find, "expected `first` before `find`: {labels:?}");
    }

    #[test]
    fn expected_type_is_propagated_into_when_branches() {
        let labels = complete_labels(
            "package com.app\n\
             sealed interface UiState { data object Loading : UiState; data class Ready(val n: Int) : UiState }\n\
             fun render(k: Int): Int {\n\
                 val state: UiState = when (k) {\n\
                     1 -> Lo|\n\
                     else -> Loading\n\
                 }\n\
                 return 0\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "Loading"), "{labels:?}");
    }

    #[test]
    fn expected_type_is_propagated_into_if_else_branches() {
        let labels = complete_labels(
            "package com.app\n\
             sealed interface A { data object A1 : A }\n\
             fun f(c: Boolean) {\n\
                 val a: A = if (c) A1 else |\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l.ends_with("A1")), "{labels:?}");
    }

    #[test]
    fn assignment_target_uses_declared_lhs_type_not_function_return_type() {
        let labels = complete_labels(
            "package com.app\n\
             sealed interface A { data object A1 : A }\n\
             sealed interface B { data object B1 : B }\n\
             fun f(): A {\n\
                 var b: B = B1\n\
                 b = |\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l.ends_with("B1")), "{labels:?}");
    }

    #[test]
    fn lowercase_generic_callee_opens_a_type_argument_position() {
        let labels = complete_labels(
            "package com.app\n\
             fun f() {\n\
                 val count = 1\n\
                 val xs = listOf<|\n\
             }\n",
        );
        assert!(!labels.iter().any(|l| l == "count"), "{labels:?}");
        assert!(labels.iter().any(|l| l == "Int"), "{labels:?}");
    }

    #[test]
    fn second_type_argument_of_lowercase_generic_callee_is_a_type_position() {
        let labels = complete_labels(
            "package com.app\n\
             fun f() {\n\
                 val count = 1\n\
                 val m = mapOf<String, |\n\
             }\n",
        );
        assert!(!labels.iter().any(|l| l == "count"), "{labels:?}");
        assert!(labels.iter().any(|l| l == "Int"), "{labels:?}");
    }

    #[test]
    fn override_stub_offers_the_remaining_overload_after_one_is_declared() {
        let items = complete_items(
            "package com.app\n\
             class State\n\
             interface Renderer { fun render(s: State); fun render(s: State, force: Boolean) }\n\
             class R : Renderer {\n\
                 override fun render(s: State) { }\n\
                 override |\n\
             }\n",
        );
        let renders: Vec<&CompletionCandidate> =
            items.iter().filter(|i| i.label == "render").collect();
        assert!(
            renders.iter().any(|i| i
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("force")),
            "{:?}",
            renders.iter().map(|i| &i.detail).collect::<Vec<_>>()
        );
    }

    #[test]
    fn named_argument_before_cursor_selects_the_next_free_parameter() {
        let labels = complete_labels(
            "package com.app\n\
             enum class Shape { CIRCLE }\n\
             enum class Color { RED }\n\
             fun pick(shape: Shape, color: Color) {}\n\
             fun f() {\n\
                 pick(color = Color.RED, |)\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "Shape.CIRCLE"), "{labels:?}");
    }

    #[test]
    fn generic_comma_does_not_advance_the_parameter_index() {
        let labels = complete_labels(
            "package com.app\n\
             enum class Second { B }\n\
             fun foo(value: Map<String, Int>, next: Second) {}\n\
             fun f() {\n\
                 foo(emptyMap() as Map<String, Int>, |)\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "Second.B"), "{labels:?}");
    }

    #[test]
    fn override_stub_keeps_same_name_members_with_different_arity() {
        let items = complete_items(
            "package com.app\n\
             class Bundle\n\
             open class Activity {\n\
                 open fun onSaveInstanceState(outState: Bundle) {}\n\
                 open fun onSaveInstanceState(outState: Bundle, p: Bundle) {}\n\
             }\n\
             class MyActivity : Activity() {\n\
                 override fun onSaveInstanceState(outState: Bundle) { }\n\
                 override |\n\
             }\n",
        );
        assert!(
            items.iter().any(|i| {
                i.label == "onSaveInstanceState"
                    && i.detail.as_deref().unwrap_or("").contains("p: Bundle")
            }),
            "{:?}",
            items
                .iter()
                .filter(|i| i.label == "onSaveInstanceState")
                .map(|i| &i.detail)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn unqualified_completion_in_apply_scope_includes_receiver_members() {
        let labels = complete_labels(
            "package com.app\n\
             class Builder { fun buildThing() {} }\n\
             fun use(b: Builder) {\n\
                 b.apply {\n\
                     build|\n\
                 }\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "buildThing"), "{labels:?}");
    }

    /// #349: `a ?: <caret>` is a value position, not a type annotation.
    #[test]
    fn elvis_rhs_is_a_value_position() {
        let labels = complete_labels(
            "package com.app\n\
             class Foo\n\
             fun use(a: Foo?, b: Foo?) {\n\
                 val x = a ?: |\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "b"), "{labels:?}");
    }

    /// #349: the declared expected type survives across the Elvis operator.
    #[test]
    fn elvis_rhs_keeps_the_declared_expected_type() {
        let labels = complete_labels(
            "package com.app\n\
             enum class Color { RED, GREEN }\n\
             fun use(c: Color?) {\n\
                 val x: Color = c ?: |\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l.ends_with("RED")), "{labels:?}");
        assert!(labels.iter().any(|l| l.ends_with("GREEN")), "{labels:?}");
    }

    /// #349: a parenthesized Elvis expression is a valid receiver.
    #[test]
    fn elvis_parenthesized_receiver_completes_members() {
        let labels = complete_labels(
            "package com.app\n\
             class Foo { fun member() {} }\n\
             fun use(a: Foo?, b: Foo?) {\n\
                 (a ?: b).|\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "member"), "{labels:?}");
    }

    /// #350: `return@` completes labels in scope, not annotations.
    #[test]
    fn return_at_completes_labels_not_annotations() {
        let labels = complete_labels(
            "package com.app\n\
             annotation class Composable\n\
             fun f() {\n\
                 listOf(1).forEach { return@| }\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "forEach"), "{labels:?}");
        assert!(!labels.iter().any(|l| l == "Composable"), "{labels:?}");
    }

    /// #350: `this@` completes enclosing class/function labels.
    #[test]
    fn this_at_completes_enclosing_labels() {
        let labels = complete_labels(
            "package com.app\n\
             class Outer {\n\
                 inner class Inner {\n\
                     fun f() { this@| }\n\
                 }\n\
             }\n",
        );
        assert!(labels.iter().any(|l| l == "Outer"), "{labels:?}");
    }

    /// #348: Java override stubs use Java syntax, not Kotlin `fun`/`name: Type`.
    #[test]
    fn java_override_stub_uses_java_syntax() {
        let items = complete_items_in(
            "package com.app;\n\
             class Base { public void onDraw(int canvas) {} }\n\
             class MyView extends Base {\n\
                 @Override public |\n\
             }\n",
            "app/src/main/java/com/app/Demo.java",
        );
        let stub = items
            .iter()
            .find(|i| i.label == "onDraw")
            .and_then(|i| i.insert_text.as_deref())
            .unwrap_or_else(|| panic!("onDraw stub: {items:?}"));
        assert!(stub.starts_with("void onDraw(int canvas)"), "{stub:?}");
        assert!(!stub.contains("fun "), "{stub:?}");
        assert!(!stub.contains(": "), "{stub:?}");
    }

    /// #348: a typed return type (`@Override public void |`) still triggers the stub.
    #[test]
    fn java_override_stub_triggers_after_typed_return_type() {
        let items = complete_items_in(
            "package com.app;\n\
             class Base { public void onDraw(int canvas) {} }\n\
             class MyView extends Base {\n\
                 @Override public void |\n\
             }\n",
            "app/src/main/java/com/app/Demo.java",
        );
        assert!(items.iter().any(|i| i.label == "onDraw"), "{items:?}");
    }

    /// #346: a chained receiver with brackets, call arguments and strings must lex the prefix
    /// once per request instead of once per bracket/argument segment.
    #[test]
    fn chained_receiver_lexes_the_prefix_once() {
        reset_code_mask_calls();
        let labels = complete_labels(
            "package com.app\n\
             class Qux { fun member() {} }\n\
             fun qux(): Qux = Qux()\n\
             fun f(foo: String) {\n\
                 val s = \"a(b,c)\"\n\
                 foo.substring(1, 2).trim()[0].toString().qux<Int>().|\n\
             }\n",
        );
        let _ = labels;
        assert!(
            code_mask_calls() <= 1,
            "code mask rebuilt {} times",
            code_mask_calls()
        );
    }

    /// #416: `import a.b.Widget as D` binds only `D`; it must not suppress the auto-import
    /// offered for the original name `Widget`.
    #[test]
    fn aliased_import_does_not_suppress_completion_auto_import() {
        let items = complete_items_with_binary(
            "package com.app\n\
             import a.b.Widget as D\n\
             fun f() { Wid| }\n",
            vec![binary_class(
                "a.b.Widget",
                BinaryClassKind::Class,
                &[],
                None,
                Vec::new(),
            )],
        );
        let widget = items
            .iter()
            .find(|i| i.label == "Widget")
            .unwrap_or_else(|| panic!("Widget missing: {:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>()));
        assert!(
            widget.auto_import.is_some(),
            "aliased import suppressed the auto-import: {widget:?}"
        );
    }

    /// #416: an aliased import's candidate must insert the alias, not the original name.
    #[test]
    fn aliased_import_completion_inserts_the_alias() {
        let items = complete_items_with_binary(
            "package com.app\n\
             import a.b.foo as bar\n\
             fun f() { ba| }\n",
            vec![binary_class(
                "a.b.Helper",
                BinaryClassKind::FileFacade,
                &[],
                None,
                vec![BinaryMember::new(
                    "foo",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    Vec::new(),
                    Vec::new(),
                    &[],
                    "Unit",
                )],
            )],
        );
        let item = items
            .iter()
            .find(|i| i.label == "bar")
            .unwrap_or_else(|| panic!("bar missing: {:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>()));
        assert_eq!(
            item.insert_text.as_deref(),
            Some("bar()"),
            "accepting the alias must insert the alias: {item:?}"
        );
    }

    /// #416: import completion must not re-offer a symbol that is already imported, either
    /// exactly or through a wildcard.
    #[test]
    fn import_completion_skips_already_imported_symbols() {
        let items = complete_items(
            "package com.app\nimport com.app.Widget\nimport com.app.Wi|\nclass Widget\n",
        );
        assert!(
            !items.iter().any(|i| i.label == "Widget"),
            "already imported exactly: {:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
    }

    /// #417: a Kotlin declaration in the root package has no dot in its FQN, but it still needs
    /// an `import RootThing` when used from a file in a named package.
    #[test]
    fn root_package_declaration_gets_auto_import_in_completion() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let lib = root.join("app/src/main/kotlin/RootThing.kt");
        let use_file = root.join("app/src/main/kotlin/com/app/Use.kt");
        std::fs::create_dir_all(use_file.parent().unwrap()).unwrap();
        std::fs::write(&lib, "class RootThing\n").unwrap();
        let src = "package com.app\nfun use() { Root| }\n";
        let caret = src.find('|').unwrap();
        let clean = src.replacen('|', "", 1);
        std::fs::write(&use_file, &clean).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&use_file).unwrap();
        let before = &clean[..caret];
        let line = before.matches('\n').count() as u32;
        let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let col = (caret - line_start) as u32;
        let items = complete_at(&idx, fid, &clean, line, col).items;
        let item = items
            .iter()
            .find(|i| i.label == "RootThing")
            .unwrap_or_else(|| panic!("RootThing missing: {:?}", items.iter().map(|i| &i.label).collect::<Vec<_>>()));
        let auto = item.auto_import.as_ref().unwrap_or_else(|| panic!("no auto-import: {item:?}"));
        assert!(
            auto.insert_text.contains("import RootThing"),
            "wrong auto-import: {auto:?}"
        );
    }

    /// #489: a 3-char type prefix must reach only the matching types through the
    /// CompletionIndex, not every type in the workspace.
    #[test]
    fn type_position_completion_uses_index_for_long_prefixes() {
        let mut src = String::from("package com.app\n\n");
        for i in 0..600 {
            src.push_str(&format!("class Zeta{i}\n"));
        }
        src.push_str("class TargetAlpha\nclass TargetBeta\nfun useIt() {\n    val x: Tar|\n}\n");
        reset_completion_index_visits();
        let labels = complete_labels(&src);
        let visits = completion_index_visits(0);
        assert!(labels.iter().any(|l| l == "TargetAlpha"), "{labels:?}");
        assert!(labels.iter().any(|l| l == "TargetBeta"), "{labels:?}");
        assert!(visits <= 8, "type completion examined {visits} candidates");
    }

    /// #489: annotation completion must go through the indexed matcher as well.
    #[test]
    fn annotation_completion_uses_index_for_long_prefixes() {
        let mut src = String::from("package com.app\n\n");
        for i in 0..600 {
            src.push_str(&format!("annotation class ZetaAnn{i}\n"));
        }
        src.push_str("annotation class TargetAnn\n@Tar|\nfun useIt() {}\n");
        reset_completion_index_visits();
        let labels = complete_labels(&src);
        let visits = completion_index_visits(1);
        assert!(labels.iter().any(|l| l == "TargetAnn"), "{labels:?}");
        assert!(
            visits <= 8,
            "annotation completion examined {visits} candidates"
        );
    }

    /// #517: a 1-char type prefix must still reach workspace types in other packages
    /// through the global type search (the benchmark queries short names with 1 char).
    #[test]
    fn one_char_type_prefix_reaches_workspace_types() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/com/other/Invoice.kt",
                "package com.other\n\nclass Invoice\n",
            )],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nfun useIt() {\n    val x: I|\n}\n",
        );
        assert!(
            items.iter().any(|i| i.label == "Invoice"),
            "{:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
    }

    /// #517: the subtype candidate must carry the bare simple name (`Circle`), since the
    /// benchmark compares `label` against the ground-truth name. The enclosing
    /// `Shape.` qualification stays available as a second, display-only candidate.
    #[test]
    fn is_check_subtype_candidate_label_is_bare() {
        let items = complete_items(
            "package com.app\n\
             sealed class Shape {\n\
                 class Circle : Shape()\n\
             }\n\
             fun use(s: Shape) {\n\
                 if (s is Shape|) {}\n\
             }\n",
        );
        assert!(
            items.iter().any(|i| i.label == "Circle"),
            "{:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
        assert!(
            items.iter().any(|i| i.label == "Shape.Circle"),
            "{:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
    }

    /// #520: the bare nested-subtype label inserts `Circle`, so its auto-import must be the
    /// nested FQN (`Shape.Circle`) - importing only the outer `Shape` leaves `Circle`
    /// unresolvable.
    #[test]
    fn nested_subtype_bare_candidate_imports_its_own_fqn() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/com/shape/Shape.kt",
                "package com.shape\n\nsealed class Shape {\n    class Circle : Shape()\n}\n",
            )],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nimport com.shape.Shape\n\nfun use(s: Shape) {\n    if (s is Shape|) {}\n}\n",
        );
        let bare = items
            .iter()
            .find(|i| i.label == "Circle")
            .unwrap_or_else(|| {
                panic!(
                    "bare Circle missing: {:?}",
                    items.iter().map(|i| &i.label).collect::<Vec<_>>()
                )
            });
        let auto = bare
            .auto_import
            .as_ref()
            .unwrap_or_else(|| panic!("bare Circle has no auto-import: {bare:?}"));
        assert_eq!(auto.fqn, "com.shape.Shape.Circle");
        assert!(
            auto.insert_text.ends_with("import com.shape.Shape.Circle\n"),
            "wrong edit: {:?}",
            auto.insert_text
        );
        // The qualified display item inserts `Shape.Circle`, so it only needs `Shape`.
        let qualified = items
            .iter()
            .find(|i| i.label == "Shape.Circle")
            .unwrap_or_else(|| panic!("Shape.Circle missing: {items:?}"));
        assert!(
            qualified.auto_import.is_none(),
            "Shape is already imported: {qualified:?}"
        );
    }

    /// #520: when the use site is in the nested type's own package the bare `Circle` needs
    /// no less than an explicit `import ...Shape.Circle`; without one (and with no top-level
    /// `Circle` in scope) only the qualified `Shape.Circle` item is offered.
    #[test]
    fn nested_subtype_bare_candidate_is_suppressed_when_not_in_scope() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/com/shape/Shape.kt",
                "package com.shape\n\nsealed class Shape {\n    class Circle : Shape()\n}\n",
            )],
            "app/src/main/kotlin/com/shape/Shape/Demo.kt",
            "package com.shape.Shape\n\nimport com.shape.Shape\n\nfun use(s: Shape) {\n    if (s is Shape|) {}\n}\n",
        );
        assert!(
            !items.iter().any(|i| i.label == "Circle"),
            "bare Circle is not resolvable here: {items:?}"
        );
        assert!(
            items.iter().any(|i| i.label == "Shape.Circle"),
            "{:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
    }

    /// #520: once `Circle` is imported, the bare label is in scope and is offered without
    /// a second import edit.
    #[test]
    fn nested_subtype_bare_candidate_is_kept_when_already_imported() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/com/shape/Shape.kt",
                "package com.shape\n\nsealed class Shape {\n    class Circle : Shape()\n}\n",
            )],
            "app/src/main/kotlin/com/shape/Shape/Demo.kt",
            "package com.shape.Shape\n\nimport com.shape.Shape\nimport com.shape.Shape.Circle\n\nfun use(s: Shape) {\n    if (s is Shape|) {}\n}\n",
        );
        let bare = items
            .iter()
            .find(|i| i.label == "Circle")
            .unwrap_or_else(|| {
                panic!(
                    "bare Circle missing: {:?}",
                    items.iter().map(|i| &i.label).collect::<Vec<_>>()
                )
            });
        assert!(
            bare.auto_import.is_none(),
            "Circle is already imported: {bare:?}"
        );
    }

    /// #489: empty-prefix extension completion queries only the receiver's buckets plus
    /// the generic list instead of walking every extension in the workspace.
    #[test]
    fn empty_prefix_extension_completion_uses_receiver_buckets() {
        let mut src = String::from("package com.app\n\nclass Target\nclass Other\n");
        for i in 0..600 {
            src.push_str(&format!("fun Other.ext{i}() {{}}\n"));
        }
        src.push_str("fun Target.hit() {}\nfun useIt(t: Target) {\n    t.|\n}\n");
        reset_completion_index_visits();
        let labels = complete_labels(&src);
        let visits = completion_index_visits(2);
        assert!(labels.iter().any(|l| l == "hit"), "{labels:?}");
        assert!(
            visits <= 8,
            "extension completion examined {visits} candidates"
        );
    }

    /// #489: the receiver-bucketed gather must return exactly the extensions (and order)
    /// the old full `extensions` scan produced after the same receiver filter.
    #[test]
    fn receiver_bucketed_extensions_match_full_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let src = "package com.app\n\
                   class Target\n\
                   class Other\n\
                   class Foo { companion object Companion }\n\
                   fun Target.alpha() {}\n\
                   fun Target.zeta() {}\n\
                   fun Other.beta() {}\n\
                   fun <T> T.generic() {}\n\
                   fun Foo.Companion.create() {}\n\
                   fun List<String>.listExt() {}\n";
        let path = root.join("app/src/main/kotlin/com/app/Demo.kt");
        std::fs::write(&path, src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();

        for recv in ["Target", "Other", "Foo", "List"] {
            let recv_names =
                collect_receiver_simple_names(&idx, fid, None, &TypeExpr::parse(recv));
            let mut bucketed: Vec<DeclId> = Vec::new();
            for_each_extension_matching_decl(&idx, "", "", &recv_names, |did| {
                bucketed.push(did)
            });
            let mut full_scan: Vec<DeclId> = Vec::new();
            for decls in idx.completion_index.extensions.values() {
                for &did in decls {
                    let d = idx.decl(did);
                    let Some(rt) = d.receiver_type.as_deref() else {
                        continue;
                    };
                    if ext_receiver_matches(&idx, Some(did.file), rt, &recv_names, true).is_some() {
                        full_scan.push(did);
                    }
                }
            }
            assert_eq!(bucketed, full_scan, "receiver {recv}");
        }
    }

    /// #411: camelCase verification must use the original-case query; `aBc` matches `AC` but
    /// not the lowercased `ac`.
    #[test]
    fn camel_case_extension_match_uses_original_prefix() {
        let labels = complete_labels(
            "package com.app\n\
             class Target\n\
             fun Target.abBc() {}\n\
             fun use(t: Target) { t.aBc| }\n",
        );
        assert!(
            labels.iter().any(|l| l == "abBc"),
            "camelCase extension missing: {labels:?}"
        );
    }

    /// Like [`complete_items`], but indexes several files so an extension can live in a
    /// different package from the use site, and completes in `caret_path` (caret written `|`).
    fn complete_items_in_files(
        files: &[(&str, &str)],
        caret_path: &str,
        marked: &str,
    ) -> Vec<CompletionCandidate> {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        for (rel_path, content) in files {
            let path = root.join(rel_path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
        }
        let caret = marked.find('|').expect("caret marker");
        let src = marked.replacen('|', "", 1);
        let path = root.join(caret_path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let before = &src[..caret];
        let line = before.matches('\n').count() as u32;
        let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let col = (caret - line_start) as u32;
        complete_at(&idx, fid, &src, line, col).items
    }

    /// #513: a member extension whose owner is not in scope must still be offered, with an
    /// auto-import, instead of being dropped by an early return.
    #[test]
    fn out_of_scope_member_extension_is_offered_with_auto_import() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/com/owner/Owner.kt",
                "package com.owner\n\nimport com.app.Foo\n\nobject Owner {\n    fun Foo.gamma(): String = \"g\"\n}\n",
            )],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nclass Foo\n\nfun use(foo: Foo) {\n    foo.|\n}\n",
        );
        let gamma = items.iter().find(|i| i.label == "gamma").unwrap_or_else(|| {
            panic!(
                "gamma missing: {:?}",
                items.iter().map(|i| &i.label).collect::<Vec<_>>()
            )
        });
        let auto = gamma
            .auto_import
            .as_ref()
            .unwrap_or_else(|| panic!("gamma has no auto-import: {gamma:?}"));
        assert_eq!(auto.fqn, "com.owner.Owner.gamma");
        assert!(
            auto.insert_text.ends_with("import com.owner.Owner.gamma\n"),
            "wrong edit: {:?}",
            auto.insert_text
        );
    }

    /// #513: an in-scope owner keeps priority 2 and no auto-import, and outranks the
    /// auto-import tier of an out-of-scope owner for the same receiver.
    #[test]
    fn in_scope_member_extension_has_no_auto_import_and_outranks_out_of_scope() {
        let items = complete_items_in_files(
            &[
                (
                    "app/src/main/kotlin/com/app/Foo.kt",
                    "package com.app\n\nclass Foo\n",
                ),
                (
                    "app/src/main/kotlin/com/other/Other.kt",
                    "package com.other\n\nimport com.app.Foo\n\nobject Other {\n    fun Foo.gamma(): String = \"g\"\n}\n",
                ),
            ],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nclass Owner {\n    fun Foo.alpha(): String = \"a\"\n    fun use(foo: Foo) {\n        foo.|\n    }\n}\n",
        );
        let pos = |label: &str| {
            items.iter().position(|i| i.label == label).unwrap_or_else(|| {
                panic!(
                    "{label} missing: {:?}",
                    items.iter().map(|i| &i.label).collect::<Vec<_>>()
                )
            })
        };
        let alpha = &items[pos("alpha")];
        assert!(
            alpha.auto_import.is_none(),
            "in-scope owner needs no import: {alpha:?}"
        );
        let gamma = &items[pos("gamma")];
        assert!(
            gamma.auto_import.is_some(),
            "out-of-scope owner needs an import: {gamma:?}"
        );
        assert!(
            pos("alpha") < pos("gamma"),
            "in-scope tier must outrank the auto-import tier"
        );
    }

    /// #513: the same member extension reachable through several owners (a subclass and its
    /// superclass both in the enclosing instance chain) is pushed exactly once.
    #[test]
    fn member_extension_reachable_through_several_owners_is_not_duplicated() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/com/app/Foo.kt",
                "package com.app\n\nclass Foo\n",
            )],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nopen class Base {\n    fun Foo.delta(): String = \"d\"\n}\n\nclass Sub : Base() {\n    fun use(foo: Foo) {\n        foo.|\n    }\n}\n",
        );
        let deltas: Vec<_> = items.iter().filter(|i| i.label == "delta").collect();
        assert_eq!(deltas.len(), 1, "delta duplicated: {deltas:?}");
    }

    #[test]
    fn same_file_declaration_outranks_an_imported_same_prefix_type() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/com/other/Topic.kt",
                "package com.other\n\nclass Topic\n",
            )],
            "app/src/main/kotlin/com/app/Use.kt",
            "package com.app\n\nimport com.other.Topic\n\nclass TopicEntity\n\nfun f() {\n    Top|\n}\n",
        );
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        let entity = labels.iter().position(|l| *l == "TopicEntity").unwrap();
        let topic = labels.iter().position(|l| *l == "Topic").unwrap();
        assert!(
            entity < topic,
            "same-file TopicEntity must outrank imported Topic: {labels:?}"
        );
    }

    #[test]
    fn short_exact_identifier_yields_to_a_longer_scoped_candidate() {
        let items = complete_items(
            "package p\n\nfun run() {}\n\nfun f() {\n    val runTest = 1\n    run|\n}\n",
        );
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(
            labels.first().copied(),
            Some("runTest"),
            "a 3-char exact match must not outrank a longer in-scope name: {labels:?}"
        );
    }

    #[test]
    fn expected_type_name_outranks_shorter_same_prefix_candidates() {
        let items = complete_items(
            "package p\n\nclass TextAlign\nclass TextDirection\n\nfun f() {\n    val x: TextDirection = Tex|\n}\n",
        );
        assert_eq!(items[0].label, "TextDirection");
    }

    #[test]
    fn for_loop_over_a_map_binds_an_entry() {
        let labels = complete_labels(
            "package p\n\nfun f(m: Map<String, Int>) {\n    for (entry in m) {\n        entry.va|\n    }\n}\n",
        );
        assert!(
            labels.iter().any(|l| l == "value"),
            "for (entry in map) must bind Map.Entry: {labels:?}"
        );
    }

    #[test]
    fn for_loop_map_destructuring_completes_the_value_type() {
        let labels = complete_labels(
            "package p\n\nclass Item(val iconTextId: Int)\nfun f(m: Map<String, Item>) {\n    for ((key, item) in m) {\n        item.ico|\n    }\n}\n",
        );
        assert!(
            labels.iter().any(|l| l == "iconTextId"),
            "for-loop map destructuring lost its type: {labels:?}"
        );
    }

    #[test]
    fn java_getter_and_field_chain_completes_infix_members() {
        let context = binary_class(
            "android.content.Context",
            BinaryClassKind::Class,
            &[],
            None,
            vec![BinaryMember::new(
                "getApplicationInfo",
                true,
                false,
                false,
                false,
                false,
                false,
                None,
                Vec::new(),
                Vec::new(),
                &[],
                "android.content.pm.ApplicationInfo",
            )],
        );
        let app_info = binary_class(
            "android.content.pm.ApplicationInfo",
            BinaryClassKind::Class,
            &[],
            None,
            vec![BinaryMember::new(
                "flags",
                false,
                false,
                false,
                false,
                false,
                false,
                None,
                Vec::new(),
                Vec::new(),
                &[],
                "kotlin.Int",
            )],
        );
        let int_class = binary_class(
            "kotlin.Int",
            BinaryClassKind::Class,
            &[],
            None,
            vec![BinaryMember::new(
                "and",
                true,
                false,
                false,
                false,
                false,
                false,
                None,
                vec!["kotlin.Int".to_string()],
                vec!["other".to_string()],
                &[],
                "kotlin.Int",
            )],
        );
        let first = complete_items_with_binary(
            "package p\nimport android.content.Context\nfun f(ctx: Context) {\n    ctx.applicationInfo.|\n}\n",
            vec![context.clone(), app_info.clone(), int_class.clone()],
        )
        .into_iter()
        .map(|i| i.label)
        .collect::<Vec<_>>();
        assert!(first.iter().any(|l| l == "flags"), "getter chain: {first:?}");
        let second = complete_items_with_binary(
            "package p\nimport android.content.Context\nfun f(ctx: Context) {\n    ctx.applicationInfo.flags.an|\n}\n",
            vec![context, app_info, int_class],
        )
        .into_iter()
        .map(|i| i.label)
        .collect::<Vec<_>>();
        assert!(second.iter().any(|l| l == "and"), "field chain: {second:?}");
    }

    #[test]
    fn inherited_binary_getter_and_field_chain_completes() {
        let ctx = binary_class(
            "android.content.Context",
            BinaryClassKind::Class,
            &[],
            None,
            vec![BinaryMember::new(
                "getApplicationInfo",
                true,
                false,
                false,
                false,
                false,
                false,
                None,
                Vec::new(),
                Vec::new(),
                &[],
                "android.content.pm.ApplicationInfo",
            )],
        );
        let app = binary_class(
            "android.app.Application",
            BinaryClassKind::Class,
            &[],
            Some("android.content.Context"),
            Vec::new(),
        );
        let nia = binary_class(
            "p.NiaApplication",
            BinaryClassKind::Class,
            &[],
            Some("android.app.Application"),
            Vec::new(),
        );
        let app_info = binary_class(
            "android.content.pm.ApplicationInfo",
            BinaryClassKind::Class,
            &[],
            None,
            vec![BinaryMember::new(
                "flags",
                false,
                false,
                false,
                false,
                false,
                false,
                None,
                Vec::new(),
                Vec::new(),
                &[],
                "kotlin.Int",
            )],
        );
        let int_class = binary_class(
            "kotlin.Int",
            BinaryClassKind::Class,
            &[],
            None,
            vec![BinaryMember::new(
                "and",
                true,
                false,
                false,
                false,
                false,
                false,
                None,
                vec!["kotlin.Int".to_string()],
                vec!["other".to_string()],
                &[],
                "kotlin.Int",
            )],
        );
        let labels = complete_items_with_binary(
            "package p\nimport android.app.Application\nclass NiaApplication : Application() {\n    fun f() {\n        applicationInfo.flags.an|\n    }\n}\n",
            vec![ctx, app, nia, app_info, int_class],
        )
        .into_iter()
        .map(|i| i.label)
        .collect::<Vec<_>>();
        assert!(labels.iter().any(|l| l == "and"), "{labels:?}");
    }

    #[test]
    fn map_destructuring_completes_the_value_type() {
        let labels = complete_labels(
            "package p\n\nclass Item(val iconTextId: Int)\nfun f(m: Map<String, Item>) {\n    m.forEach { (key, item) ->\n        item.ico|\n    }\n}\n",
        );
        assert!(
            labels.iter().any(|l| l == "iconTextId"),
            "map value destructuring lost its type: {labels:?}"
        );
    }

    #[test]
    fn delegated_state_completes_the_argument_type_members() {
        let labels = complete_labels(
            "package p\n\nclass ThemeSettings(val darkTheme: Boolean, val androidTheme: Boolean)\nfun <T> mutableStateOf(v: T): Any = v\n\nfun f() {\n    var themeSettings by mutableStateOf(ThemeSettings(true, false))\n    themeSettings.dar|\n}\n",
        );
        assert!(
            labels.iter().any(|l| l == "darkTheme"),
            "mutableStateOf delegate lost the argument type: {labels:?}"
        );
    }

    #[test]
    fn delegated_property_completes_the_get_value_type() {
        let labels = complete_labels(
            "package p\n\nclass Box<T>(val value: T)\nclass Settings(val darkTheme: Boolean)\noperator fun <T> Box<T>.getValue(thisRef: Any?, property: Any?): T = value\nfun mutableStateOf(v: Settings): Box<Settings> = Box(v)\n\nfun f() {\n    val s by mutableStateOf(Settings(darkTheme = true))\n    s.dar|\n}\n",
        );
        assert!(
            labels.iter().any(|l| l == "darkTheme"),
            "delegated property lost the getValue type: {labels:?}"
        );
    }

    #[test]
    fn named_arg_completes_a_constructor_inside_a_trailing_lambda() {
        let labels = complete_labels(
            "package p\n\nclass NiaAppState(val navigationState: Int, val coroutineScope: String)\nfun remember(block: () -> NiaAppState): NiaAppState = block()\n\nfun f() {\n    remember {\n        NiaAppState(navigationState = 1, cor|)\n    }\n}\n",
        );
        assert!(
            labels.iter().any(|l| l == "coroutineScope ="),
            "constructor named arg missing: {labels:?}"
        );
    }

    #[test]
    fn when_branch_smart_cast_completes_the_narrowed_member() {
        let labels = complete_labels(
            "package p\n\nsealed class Shape\nclass Circle : Shape() { fun radius() {} }\n\nfun f(s: Shape) {\n    when (s) {\n        is Circle -> s.r|\n    }\n}\n",
        );
        assert!(
            labels.iter().any(|l| l == "radius"),
            "when-branch smart cast lost the narrowed member: {labels:?}"
        );
    }

    #[test]
    fn textual_receiver_recovery_runs_for_a_non_empty_prefix() {
        // Unclosed function body at EOF: tree-sitter drops the enclosing declaration, so the
        // receiver has no summary binding and only the visible `val foo: Foo` can type it.
        let items = complete_items(
            "package p\n\nclass Foo { fun bar() {} }\n\nfun use() {\n    val foo: Foo = Foo()\n    foo.b|",
        );
        assert!(
            items.iter().any(|i| i.label == "bar"),
            "textual receiver recovery lost the member: {:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
    }

    #[test]
    fn unknown_receiver_gets_implicit_stdlib_extensions() {
        let items = complete_items_with_binary(
            "package p\n\nfun f() {\n    it.ma|\n}\n",
            vec![binary_class(
                "kotlin.collections.CollectionsKt",
                BinaryClassKind::FileFacade,
                &[],
                None,
                vec![BinaryMember::new(
                    "map",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    Some("kotlin.collections.Iterable".to_string()),
                    Vec::new(),
                    Vec::new(),
                    &[],
                    "kotlin.collections.List",
                )],
            )],
        );
        assert!(
            items.iter().any(|i| i.label == "map"),
            "implicit stdlib extension missing: {:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
    }

    #[test]
    fn numeric_receiver_prefers_an_imported_unit_extension_over_arithmetic_members() {
        let int_member = |name: &str| {
            BinaryMember::new(
                name,
                true,
                false,
                false,
                false,
                false,
                false,
                None,
                Vec::new(),
                Vec::new(),
                &[],
                "kotlin.Int",
            )
        };
        let items = complete_items_with_binary(
            "package p\n\nimport androidx.compose.ui.unit.dp\n\nfun f() {\n    val x = 16.d|\n}\n",
            vec![
                binary_class(
                    "kotlin.Int",
                    BinaryClassKind::Class,
                    &[],
                    None,
                    vec![int_member("dec"), int_member("div")],
                ),
                binary_class(
                    "androidx.compose.ui.unit.DpKt",
                    BinaryClassKind::FileFacade,
                    &[],
                    None,
                    vec![BinaryMember::new(
                        "dp",
                        true,
                        false,
                        false,
                        false,
                        false,
                        false,
                        Some("kotlin.Int".to_string()),
                        Vec::new(),
                        Vec::new(),
                        &[],
                        "androidx.compose.ui.unit.Dp",
                    )],
                ),
            ],
        );
        assert_eq!(
            items.first().map(|i| i.label.as_str()),
            Some("dp"),
            "imported Int.dp must outrank boxed arithmetic members: {:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
    }

    #[test]
    fn constant_already_used_on_the_line_is_demoted() {
        let items = complete_items(
            "package p\n\nclass Config {\n    companion object {\n        const val A_MASK = 1\n        const val A_NO = 2\n        const val A_YES = 3\n    }\n}\n\nfun f() {\n    if (Config.A_MASK == Config.A_|) {}\n}\n",
        );
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        let mask = labels.iter().position(|l| *l == "A_MASK").unwrap();
        let yes = labels.iter().position(|l| *l == "A_YES").unwrap();
        assert!(
            yes < mask,
            "A_MASK is already on the line and must be demoted: {labels:?}"
        );
    }
}

#[cfg(test)]
mod receiver_fallback_tests {
    use super::*;
    use knav_index::BuildOptions;

    /// Build a project with `files` plus the `marked` caret file (caret written as `|`) and
    /// return the completion candidates at the caret.
    fn complete_items_in_files(
        files: &[(&str, &str)],
        caret_path: &str,
        marked: &str,
    ) -> Vec<CompletionCandidate> {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        for (rel_path, content) in files {
            let path = root.join(rel_path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
        }
        let caret = marked.find('|').expect("caret marker");
        let src = marked.replacen('|', "", 1);
        let path = root.join(caret_path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        let before = &src[..caret];
        let line = before.matches('\n').count() as u32;
        let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
        let col = (caret - line_start) as u32;
        complete_at(&idx, fid, &src, line, col).items
    }

    fn labels(items: &[CompletionCandidate]) -> Vec<&str> {
        items.iter().map(|i| i.label.as_str()).collect()
    }

    /// #515: `foo.bar` where `foo`'s type cannot be inferred must still offer a workspace
    /// `bar()` from the name index, with an auto-import, instead of an empty menu.
    #[test]
    fn unknown_receiver_falls_back_to_name_index_with_auto_import() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/com/other/Util.kt",
                "package com.other\n\nfun qux(): Int = 1\n",
            )],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nfun use() {\n    mystery { item ->\n        item.qux|\n    }\n}\n",
        );
        let qux = items
            .iter()
            .find(|i| i.label == "qux")
            .unwrap_or_else(|| panic!("qux missing: {:?}", labels(&items)));
        let auto = qux
            .auto_import
            .as_ref()
            .unwrap_or_else(|| panic!("qux has no auto-import: {qux:?}"));
        assert_eq!(auto.fqn, "com.other.qux");
    }

    /// #523: an unknown receiver with NO typed prefix must return an empty menu instead of
    /// walking the whole name index and offering every global function.
    #[test]
    fn unknown_receiver_with_empty_prefix_gets_no_name_index_fallback() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/com/other/Util.kt",
                "package com.other\n\nfun qux(): Int = 1\n",
            )],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nfun use() {\n    mystery { item ->\n        item.|\n    }\n}\n",
        );
        assert!(
            items.is_empty(),
            "empty prefix on an unknown receiver must not list globals: {:?}",
            labels(&items)
        );
    }

    /// #523: a 2-char prefix still reaches the name-index fallback, with its auto-import.
    #[test]
    fn unknown_receiver_with_two_char_prefix_keeps_name_index_fallback() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/com/other/Util.kt",
                "package com.other\n\nfun qux(): Int = 1\n",
            )],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nfun use() {\n    mystery { item ->\n        item.qu|\n    }\n}\n",
        );
        let qux = items
            .iter()
            .find(|i| i.label == "qux")
            .unwrap_or_else(|| panic!("qux missing: {:?}", labels(&items)));
        let auto = qux
            .auto_import
            .as_ref()
            .unwrap_or_else(|| panic!("qux has no auto-import: {qux:?}"));
        assert_eq!(auto.fqn, "com.other.qux");
    }

    /// #515: a receiver whose type IS known must not gain unrelated global names.
    #[test]
    fn known_receiver_does_not_get_name_index_fallback() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/com/other/Util.kt",
                "package com.other\n\nfun qux(): Int = 1\n",
            )],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nclass Known { fun member(): Int = 1 }\n\nfun use(known: Known) {\n    known.qux|\n}\n",
        );
        assert!(
            !items.iter().any(|i| i.label == "qux"),
            "known receiver got a global fallback: {:?}",
            labels(&items)
        );
    }

    /// #516: a partially typed package path must offer the next package segment, not just
    /// declarations that happen to live directly in the already-typed package.
    #[test]
    fn package_qualifier_offers_workspace_subpackage() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/androidx/compose/ui/Widget.kt",
                "package androidx.compose.ui\n\nclass Widget\n",
            )],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nfun use() {\n    androidx.com|\n}\n",
        );
        let item = items
            .iter()
            .find(|i| i.label == "compose")
            .unwrap_or_else(|| panic!("compose missing: {:?}", labels(&items)));
        assert_eq!(item.kind, CompletionKind::Module);
        assert_eq!(item.detail.as_deref(), Some("androidx.compose"));
    }

    /// #516: a fully typed package path offers its direct sub-packages.
    #[test]
    fn fully_typed_package_path_offers_subpackages() {
        let items = complete_items_in_files(
            &[(
                "app/src/main/kotlin/androidx/compose/ui/Widget.kt",
                "package androidx.compose.ui\n\nclass Widget\n",
            )],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nfun use() {\n    androidx.compose.u|\n}\n",
        );
        assert!(
            items
                .iter()
                .any(|i| i.label == "ui" && i.kind == CompletionKind::Module),
            "ui sub-package missing: {:?}",
            labels(&items)
        );
    }

    /// #516: a class/declaration with the same label is the more specific answer, so the
    /// package segment must not be emitted twice.
    #[test]
    fn subpackage_candidate_is_deduplicated_against_declaration() {
        let items = complete_items_in_files(
            &[
                (
                    "app/src/main/kotlin/androidx/compose/ui/Widget.kt",
                    "package androidx.compose.ui\n\nclass Widget\n",
                ),
                (
                    "app/src/main/kotlin/androidx/compose.kt",
                    "package androidx\n\nobject compose\n",
                ),
            ],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nfun use() {\n    androidx.com|\n}\n",
        );
        let count = items.iter().filter(|i| i.label == "compose").count();
        assert_eq!(count, 1, "duplicate compose candidates: {:?}", labels(&items));
    }

    /// #522: a callable with the same label as a sub-package must not hide the package.
    /// The function inserts `compose()` while the package inserts the bare `compose`
    /// qualifier, so they are genuinely different answers and both belong in the menu.
    #[test]
    fn subpackage_candidate_is_not_hidden_by_callable_with_same_label() {
        let items = complete_items_in_files(
            &[
                (
                    "app/src/main/kotlin/androidx/compose/ui/Widget.kt",
                    "package androidx.compose.ui\n\nclass Widget\n",
                ),
                (
                    "app/src/main/kotlin/androidx/compose.kt",
                    "package androidx\n\nfun compose(): Int = 1\n",
                ),
            ],
            "app/src/main/kotlin/com/app/Demo.kt",
            "package com.app\n\nfun use() {\n    androidx.com|\n}\n",
        );
        let shown: Vec<(&str, CompletionKind, Option<&str>)> = items
            .iter()
            .map(|i| (i.label.as_str(), i.kind, i.insert_text.as_deref()))
            .collect();
        assert!(
            items
                .iter()
                .any(|i| i.label == "compose" && i.kind == CompletionKind::Module),
            "compose sub-package was hidden by the function: {shown:?}"
        );
        assert!(
            items.iter().any(|i| i.label == "compose"
                && i.kind == CompletionKind::Function
                && i.insert_text.as_deref() == Some("compose()")),
            "compose() function missing: {shown:?}"
        );
    }
}

