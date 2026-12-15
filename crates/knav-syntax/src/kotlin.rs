use crate::model::*;
use tree_sitter::{InputEdit, Node, Parser, Point};

// CST recursion depth guard shared by the extractors. Deeply nested but legal source
// (`((((...))))` thousands deep) would otherwise overflow the stack and abort the process.
thread_local! {
    static CST_WALK_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}
const MAX_CST_WALK_DEPTH: u32 = 128;

/// Marker stored in `SmartCast::cast_type` for null-check narrowing (`if (x != null) ...`,
/// `if (x == null) return`, `x?.let { ... }`): the narrowed variable keeps its declared type but
/// loses nullability. No Kotlin type can be named this (`-` is not an identifier character), so
/// it can never collide with a real `is`-check cast type.
pub const NON_NULL_SMART_CAST: &str = "non-null";

struct CstDepthGuard;

impl CstDepthGuard {
    fn enter() -> Option<Self> {
        CST_WALK_DEPTH.with(|d| {
            if d.get() >= MAX_CST_WALK_DEPTH {
                None
            } else {
                d.set(d.get() + 1);
                Some(CstDepthGuard)
            }
        })
    }
}

impl Drop for CstDepthGuard {
    fn drop(&mut self) {
        CST_WALK_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

pub fn parse_kotlin(source: &str) -> ParsedFileSummary {
    let has_non_ascii = !source.is_ascii();
    let mut parser = Parser::new();
    let _ = parser.set_language(&tree_sitter_kotlin::LANGUAGE.into());
    let Some(tree) = parser.parse(source, None) else {
        return ParsedFileSummary {
            language: SourceLanguage::Kotlin,
            package: String::new(),
            imports: Vec::new(),
            decls: Vec::new(),
            occurrences: Vec::new(),
            locals: Vec::new(),
            smart_casts: Vec::new(),
            has_non_ascii,
            jvm_name_annotations: Vec::new(),
            labels: Vec::new(),
            call_arg_type_hints: Vec::new(),
            where_bound_spans: Vec::new(),
        };
    };
    let tree = recover_error_tree(&mut parser, source, tree);

    let mut ctx = KtCtx {
        bytes: source.as_bytes(),
        package: String::new(),
        imports: Vec::new(),
        decls: Vec::new(),
        occurrences: Vec::new(),
        locals: Vec::new(),
        smart_casts: Vec::new(),
        jvm_name_annotations: Vec::new(),
        labels: Vec::new(),
        call_arg_type_hints: Vec::new(),
        where_bound_spans: Vec::new(),
        enum_subject_hint: None,
    };
    ctx.walk_root(tree.root_node());
    ctx.call_arg_type_hints
        .sort_by_key(|(s, _)| (s.start_byte, s.end_byte));

    ParsedFileSummary {
        language: SourceLanguage::Kotlin,
        package: ctx.package,
        imports: ctx.imports,
        decls: ctx.decls,
        occurrences: ctx.occurrences,
        locals: ctx.locals,
        smart_casts: ctx.smart_casts,
        has_non_ascii,
        jvm_name_annotations: ctx.jvm_name_annotations,
        labels: ctx.labels,
        call_arg_type_hints: ctx.call_arg_type_hints,
        where_bound_spans: ctx.where_bound_spans,
    }
}

/// Declaration-leading words that can follow a dangling `.` at end of line in a mid-keystroke
/// buffer. Only *hard* Kotlin keywords are listed: soft keywords and modifiers (`value`, `data`,
/// `init`, `final`, `open`, `override`, ...) are legal member names after a dot, so a line that
/// merely starts with one must never trigger the recovery (#535). `recover_error_tree` applies a
/// second, semantic gate (the re-parse must strictly reduce the error count).
const DECLARATION_STARTERS: &[&str] = &[
    "val",
    "var",
    "fun",
    "class",
    "object",
    "interface",
    "typealias",
];

fn starts_declaration_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with('@') {
        return true;
    }
    let word = trimmed
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    DECLARATION_STARTERS.contains(&word)
}

/// Byte offsets (with their tree-sitter `Point`) of end-of-line dots that are almost certainly
/// an unfinished navigation expression rather than a real continuation: the next non-empty line
/// starts a declaration. Dots inside strings/comments are never rewritten.
fn dangling_dot_edits(source: &str, tree: &tree_sitter::Tree) -> Vec<(usize, Point)> {
    let mut lines: Vec<(usize, &str)> = Vec::new();
    let mut offset = 0usize;
    for line in source.split('\n') {
        lines.push((offset, line));
        offset += line.len() + 1;
    }
    let root = tree.root_node();
    let mut edits = Vec::new();
    for i in 0..lines.len().saturating_sub(1) {
        let (start, line) = lines[i];
        let trimmed = line.trim_end();
        if !trimmed.ends_with('.') {
            continue;
        }
        let Some((_, next_line)) = lines[i + 1..].iter().find(|(_, l)| !l.trim().is_empty()) else {
            continue;
        };
        if !starts_declaration_line(next_line) {
            continue;
        }
        let dot = start + trimmed.len() - 1;
        if root.descendant_for_byte_range(dot, dot + 1).is_some_and(|n| {
            matches!(
                n.kind(),
                "string_content" | "line_comment" | "multiline_comment" | "character_literal"
            )
        }) {
            continue;
        }
        edits.push((
            dot,
            Point {
                row: i,
                column: trimmed.len() - 1,
            },
        ));
    }
    edits
}

/// #488: mid-keystroke buffers often end a line with a dangling `.` right before the next
/// declaration (`val broken = api.\n val healthy = ...`). Tree-sitter then folds the following
/// declaration into the previous expression as an `infix_expression`/`ERROR`, losing it entirely.
/// Re-parse an equal-length sanitized copy (the dot becomes a space) using the first tree as the
/// incremental base, so every node byte offset and line/column position stays identical and the
/// extractor can keep reading the original source bytes.
fn recover_error_tree(
    parser: &mut Parser,
    source: &str,
    tree: tree_sitter::Tree,
) -> tree_sitter::Tree {
    if !tree.root_node().has_error() {
        return tree;
    }
    let edits = dangling_dot_edits(source, &tree);
    if edits.is_empty() {
        return tree;
    }
    // `has_error()` is file-wide: an unrelated unbalanced `(` must not license rewriting a dot
    // that actually terminates a valid navigation expression (#535). Apply the candidate edits
    // one by one and keep only those whose equal-length re-parse strictly reduces the number of
    // ERROR/MISSING nodes. Every accepted edit keeps byte offsets and line/column positions
    // identical, so the extractor can keep reading the original source bytes.
    let mut sanitized = source.to_string();
    let mut current = tree;
    let mut current_errors = error_node_count(current.root_node());
    for (byte, point) in edits {
        if current_errors == 0 {
            break;
        }
        let mut candidate_source = sanitized.clone();
        candidate_source.replace_range(byte..byte + 1, " ");
        let end = Point {
            row: point.row,
            column: point.column + 1,
        };
        let mut edited = current.clone();
        edited.edit(&InputEdit {
            start_byte: byte,
            old_end_byte: byte + 1,
            new_end_byte: byte + 1,
            start_position: point,
            old_end_position: end,
            new_end_position: end,
        });
        let Some(candidate) = parser.parse(&candidate_source, Some(&edited)) else {
            continue;
        };
        let candidate_errors = error_node_count(candidate.root_node());
        if candidate_errors < current_errors {
            sanitized = candidate_source;
            current = candidate;
            current_errors = candidate_errors;
        }
    }
    current
}

/// Number of `ERROR` and `MISSING` nodes in a tree, used to decide whether a recovery edit is a
/// genuine improvement. Iterative so a pathologically deep CST cannot overflow the stack.
fn error_node_count(root: Node) -> usize {
    let mut count = 0;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.is_error() || node.is_missing() {
            count += 1;
        }
        let mut cursor = node.walk();
        stack.extend(node.children(&mut cursor));
    }
    count
}

/// Climb past `ERROR` wrapper nodes produced by Tree-sitter error recovery. A real member
/// declaration wrapped in an `ERROR` must still be classified against its logical parent
/// (`class_body` / `enum_class_body` / `source_file`), not against the wrapper.
fn first_non_error_ancestor(node: Node) -> Node {
    let mut cur = node;
    loop {
        if cur.kind() != "ERROR" {
            return cur;
        }
        match cur.parent() {
            Some(parent) => cur = parent,
            None => return cur,
        }
    }
}

struct KtCtx<'a> {
    bytes: &'a [u8],
    package: String,
    imports: Vec<ImportDecl>,
    decls: Vec<DeclSummary>,
    occurrences: Vec<IdentOccurrence>,
    locals: Vec<LocalBinding>,
    smart_casts: Vec<SmartCast>,
    jvm_name_annotations: Vec<(TextSpan, String, Option<u32>)>,
    labels: Vec<LabelSummary>,
    call_arg_type_hints: Vec<(TextSpan, Vec<ArgTypeHint>)>,
    where_bound_spans: Vec<TextSpan>,
    /// While walking the conditions of a `when` entry: the simple subject expression name, so
    /// unqualified enum entries (`when (c) { RED -> }`) can be bound to the subject's enum type.
    enum_subject_hint: Option<String>,
}

impl<'a> KtCtx<'a> {
    fn text(&self, node: Node) -> &'a str {
        node.utf8_text(self.bytes).unwrap_or("")
    }

    fn span(&self, node: Node) -> TextSpan {
        let s = node.start_position();
        let e = node.end_position();
        TextSpan {
            start_byte: node.start_byte() as u32,
            end_byte: node.end_byte() as u32,
            start_line: s.row as u32,
            start_col: s.column as u32,
            end_line: e.row as u32,
            end_col: e.column as u32,
        }
    }

    /// Scope of a declaring label: the construct it names. A statement/loop label owns the
    /// following statement, while a lambda label (`run Foo@ { ... }`) owns its `annotated_lambda`
    /// (or the labeled `prefix_expression`). Jump labels (`return@foo`) are uses, not bindings,
    /// so their scope is just the label token itself.
    fn label_scope_span(&self, node: Node, label_span: TextSpan, is_declaration: bool) -> TextSpan {
        if !is_declaration {
            return label_span;
        }
        if let Some(parent) = node.parent() {
            if matches!(parent.kind(), "annotated_lambda" | "prefix_expression") {
                return self.span(parent);
            }
        }
        // Statement label: extend from the label token through the labeled statement, skipping
        // any further leading labels/annotations (`a@ b@ for (...) { ... }`).
        let mut sibling = node.next_named_sibling();
        while let Some(s) = sibling {
            if !matches!(s.kind(), "label" | "annotation") {
                let end = self.span(s);
                return TextSpan {
                    start_byte: label_span.start_byte,
                    start_line: label_span.start_line,
                    start_col: label_span.start_col,
                    end_byte: end.end_byte,
                    end_line: end.end_line,
                    end_col: end.end_col,
                };
            }
            sibling = s.next_named_sibling();
        }
        label_span
    }

    fn make_fqn(&self, parent_idx: Option<u32>, name: &str) -> String {
        if let Some(pidx) = parent_idx {
            let parent_fqn = &self.decls[pidx as usize].fqn;
            if parent_fqn.is_empty() {
                name.to_string()
            } else {
                format!("{parent_fqn}.{name}")
            }
        } else if self.package.is_empty() {
            name.to_string()
        } else {
            format!("{}.{name}", self.package)
        }
    }

    fn walk_root(&mut self, root: Node) {
        let mut cursor = root.walk();
        for child in root.children(&mut cursor) {
            match child.kind() {
                "package_header" => self.handle_package(child),
                "import_list" => {
                    let mut ic = child.walk();
                    for imp in child.children(&mut ic) {
                        if imp.kind() == "import_header" {
                            self.handle_import(imp);
                        }
                    }
                }
                "import_header" => self.handle_import(child),
                _ => self.walk_node(child, None),
            }
        }
    }

    fn handle_package(&mut self, node: Node) {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "identifier" {
                self.package = self.text(child).replace(|c: char| c.is_whitespace(), "");
                break;
            }
        }
    }

    fn handle_import(&mut self, node: Node) {
        let raw = self.text(node);
        let is_wildcard = raw.contains(".*");
        let mut path = String::new();
        let mut alias = None;
        let mut seg_nodes: Vec<Node> = Vec::new();

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "identifier" => {
                    path = self.text(child).replace(|c: char| c.is_whitespace(), "");
                    // Record every simple_identifier segment so intermediate & wildcard import
                    // targets (`import a.Outer.Inner`, `import a.Outer.*`) resolve & rename!
                    let mut sc = child.walk();
                    for sub in child.children(&mut sc) {
                        if sub.kind() == "simple_identifier" {
                            seg_nodes.push(sub);
                        }
                    }
                }
                "import_alias" => {
                    let mut ac = child.walk();
                    for sub in child.children(&mut ac) {
                        if sub.kind() == "type_identifier" || sub.kind() == "simple_identifier" {
                            alias = Some(self.text(sub).to_string());
                            // The alias token is itself a navigable reference to the imported
                            // declaration (`import a.Widget as W`: `W` -> `a.Widget`).
                            self.occurrences.push(IdentOccurrence {
                                name: (self.text(sub).to_string()).into(),
                                span: self.span(sub),
                                kind: OccKind::ImportRef,
                                qualifier_chain: Vec::new().into(),
                                enclosing_decl: None,
                                arg_count: None,
                                callee_hint: None,
                                qualifier_segment: false,
                            });
                        }
                    }
                }
                _ => {}
            }
        }

        if !path.is_empty() {
            let last_idx = seg_nodes.len().saturating_sub(1);
            let mut prefix: Vec<String> = Vec::with_capacity(seg_nodes.len());
            for (i, seg) in seg_nodes.into_iter().enumerate() {
                let name = self.text(seg).to_string();
                if !name.is_empty() {
                    // Always emit the final segment of a non-wildcard import (covers types, top-level
                    // functions/properties like `padding`), and emit uppercase intermediate/wildcard
                    // type qualifiers (`Outer` in `import a.Outer.Inner` or `import a.Outer.*`),
                    // skipping lowercase package prefixes (`com`, `androidx`, ...).
                    let is_type_like = name.chars().next().map_or(false, |c| c.is_uppercase());
                    let emit = (!is_wildcard && i == last_idx) || is_type_like;
                    if emit {
                        self.occurrences.push(IdentOccurrence {
                            name: (name.clone()).into(),
                            span: self.span(seg),
                            kind: OccKind::ImportRef,
                            qualifier_chain: (prefix.clone()).into(),
                            enclosing_decl: None,
                            arg_count: None,
                            callee_hint: None,
                            qualifier_segment: false,
                        });
                    }
                    prefix.push(name);
                }
            }
            self.imports.push(ImportDecl {
                path,
                alias,
                is_wildcard,
                is_static: false,
                span: self.span(node),
            });
        }
    }

    fn walk_node(&mut self, node: Node, enclosing: Option<u32>) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        match node.kind() {
            "class_declaration" => self.handle_class(node, enclosing),
            "object_declaration" => self.handle_object(node, enclosing, false, false),
            "object_literal" => self.handle_object(node, enclosing, false, true),
            "companion_object" => self.handle_object(node, enclosing, true, false),
            "type_alias" => self.handle_type_alias(node, enclosing),
            "function_declaration" => self.handle_function(node, enclosing),
            "property_declaration" => self.handle_property(node, enclosing),
            "destructuring_declaration" => self.handle_destructuring_declaration(node, enclosing),
            "secondary_constructor" => self.handle_secondary_ctor(node, enclosing),
            "enum_entry" => self.handle_enum_entry(node, enclosing),
            "call_expression" => self.handle_call_expr(node, enclosing),
            "navigation_expression" => self.handle_nav_expr(node, enclosing, None, None),
            "directly_assignable_expression" => self.handle_directly_assignable(node, enclosing),
            "infix_expression" => self.handle_infix_expr(node, enclosing),
            "callable_reference" => self.handle_callable_ref(node, enclosing),
            "when_expression" => self.handle_when_expr(node, enclosing),
            "if_expression" => self.handle_if_expr(node, enclosing),
            "conjunction_expression" => self.handle_conjunction_expr(node, enclosing),
            "catch_block" => self.handle_catch_block(node, enclosing),
            "setter" => {
                let prop_type = self.accessor_owner_property_type(node);
                self.handle_setter(node, enclosing, prop_type.as_deref());
            }
            "getter" => {
                // Accessors are siblings of their property in the CST (ASI), not children, so
                // recover the owner property before binding the implicit `field`.
                self.mark_owner_custom_getter(node);
                let prop_type = self.accessor_owner_property_type(node);
                self.register_accessor_field(node, prop_type.as_deref());
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    self.walk_node(ch, enclosing);
                }
            }
            "anonymous_initializer" => self.handle_anonymous_initializer(node, enclosing),
            "user_type" => self.handle_user_type(node, enclosing, OccKind::TypeRef),
            "function_type" => self.handle_function_type(node, enclosing),
            "context_parameters" => self.handle_context_parameters(node, enclosing),
            "annotation" => self.handle_annotation(node, enclosing),
            // `@file:JvmName("Utils")`: a file-level annotation has no owning declaration, but
            // pins the JVM facade class name Java sees (#163).
            "file_annotation" => self.handle_annotation(node, None),
            "for_statement" => self.handle_for_statement(node, enclosing),
            "lambda_literal" => self.handle_lambda(node, enclosing, None, None, None),
            "anonymous_function" => self.handle_anonymous_function(node, enclosing),
            "simple_identifier" | "interpolated_identifier" => {
                let name = self.text(node);
                if !name.is_empty() && !is_kotlin_keyword(name) {
                    self.occurrences.push(IdentOccurrence {
                        name: (name.to_string()).into(),
                        span: self.span(node),
                        kind: OccKind::SimpleRef,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: self.enum_subject_hint.as_deref().map(Into::into),
                        qualifier_segment: false,
                    });
                }
            }
            "string_literal" => {
                // Inside string templates `$foo` / `${foo.bar}`, visit interpolated expressions & identifiers!
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if matches!(
                        ch.kind(),
                        "interpolated_expression" | "interpolated_identifier" | "string_content"
                    ) {
                        self.walk_node(ch, enclosing);
                    }
                }
            }
            "this_expression" => {
                // Bare/labeled `this@Outer` (not the LHS of a navigation expression, which is
                // handled via the qualifier chain): keep the label attached to `this` so the
                // resolver can find the labeled enclosing declaration (#66).
                let raw = self.text(node).trim();
                if raw.contains('@') {
                    let name = raw.replace(char::is_whitespace, "");
                    // The referenced identifier is only the label after `@`: `this@` is syntax
                    // that rename preserves. Report the label's own span so references, rename
                    // edits and the completeness oracle all agree (#165).
                    let mut span = self.span(node);
                    let label_len = name.strip_prefix("this@").map_or(0, |l| l.len() as u32);
                    if label_len > 0 && label_len <= span.end_byte - span.start_byte {
                        span.start_byte = span.end_byte - label_len;
                        span.start_col = span.end_col - label_len;
                        span.start_line = span.end_line;
                    }
                    self.occurrences.push(IdentOccurrence {
                        name: name.into(),
                        span,
                        kind: OccKind::SimpleRef,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                } else {
                    let mut cursor = node.walk();
                    for child in node.children(&mut cursor) {
                        self.walk_node(child, enclosing);
                    }
                }
            }
            "super_expression" => {
                // Labeled `super@Outer` / `super<T>@Outer` (the `this@` mirror): emit one
                // occurrence named with the full normalized text and span only the label.
                let raw = self.text(node).trim();
                if raw.contains('@') {
                    let name = raw.replace(char::is_whitespace, "");
                    let mut span = self.span(node);
                    let label_len = name.rsplit('@').next().map_or(0, |l| l.len() as u32);
                    if label_len > 0 && label_len <= span.end_byte - span.start_byte {
                        span.start_byte = span.end_byte - label_len;
                        span.start_col = span.end_col - label_len;
                        span.start_line = span.end_line;
                    }
                    self.occurrences.push(IdentOccurrence {
                        name: name.into(),
                        span,
                        kind: OccKind::SimpleRef,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                } else {
                    let mut cursor = node.walk();
                    for child in node.children(&mut cursor) {
                        self.walk_node(child, enclosing);
                    }
                }
            }
            "label" => {
                // `foo@` (lambda / loop / `return@foo`): record the bare label name so rename
                // can see labels that are not otherwise indexed as occurrences.
                let raw = self.text(node);
                let trimmed = raw.trim();
                let is_declaration = trimmed.ends_with('@');
                let name = trimmed.trim_end_matches('@').trim();
                if !name.is_empty() {
                    let span = self.span(node);
                    let scope_span = self.label_scope_span(node, span, is_declaration);
                    self.labels.push(LabelSummary {
                        name: name.to_string(),
                        span,
                        scope_span,
                        is_declaration,
                    });
                }
            }
            "line_comment" | "multiline_comment" => {}
            _ => {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    self.walk_node(child, enclosing);
                }
            }
        }
    }

    fn extract_modifiers(&self, node: Node) -> (Visibility, DeclModifiers) {
        let mut vis = Visibility::Public;
        let mut mods = DeclModifiers::default();
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.kind() == "modifiers" {
                let mut mc = child.walk();
                for m in child.children(&mut mc) {
                    match m.kind() {
                        "visibility_modifier" => match self.text(m).trim() {
                            "private" => vis = Visibility::Private,
                            "internal" => vis = Visibility::Internal,
                            "protected" => vis = Visibility::Protected,
                            _ => {}
                        },
                        "class_modifier" => match self.text(m).trim() {
                            "sealed" => mods.is_sealed = true,
                            "data" => mods.is_data = true,
                            "inner" => mods.is_inner = true,
                            _ => {}
                        },
                        "inheritance_modifier" => match self.text(m).trim() {
                            "abstract" => mods.is_abstract = true,
                            "sealed" => mods.is_sealed = true,
                            _ => {}
                        },
                        "member_modifier" => {
                            if self.text(m).trim() == "override" {
                                mods.is_override = true;
                            }
                        }
                        "property_modifier" => {
                            if self.text(m).trim() == "const" {
                                mods.is_static = true;
                                mods.is_const = true;
                            }
                        }
                        "function_modifier" => match self.text(m).trim() {
                            "suspend" => mods.is_suspend = true,
                            "operator" => mods.is_operator = true,
                            _ => {}
                        },
                        "platform_modifier" => match self.text(m).trim() {
                            "expect" => mods.is_expect = true,
                            "actual" => mods.is_actual = true,
                            _ => {}
                        },
                        "annotation" => {
                            let ann_name = annotation_simple_name(self.text(m));
                            let tokens: Vec<&str> = ann_name.split_whitespace().collect();
                            if tokens.contains(&"Composable") {
                                mods.is_composable = true;
                            }
                            if tokens.contains(&"Deprecated") || tokens.contains(&"DeprecatedSinceKotlin")
                            {
                                mods.is_deprecated = true;
                            }
                            if tokens.contains(&"JvmField") {
                                mods.is_jvm_field = true;
                            }
                            if tokens.contains(&"JvmOverloads") {
                                mods.is_jvm_overloads = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        (vis, mods)
    }

    fn extract_kdoc(&self, node: Node) -> Option<String> {
        // Enum entries are a `sep1(enum_entry, ",")`, so the visible `,` can sit between the
        // entry and its KDoc (`RED, /** green */ GREEN` in some grammar shapes). Skip the
        // separator before looking for the comment (#479).
        let mut prev = node.prev_sibling()?;
        while matches!(prev.kind(), "," | ";") {
            prev = prev.prev_sibling()?;
        }
        match prev.kind() {
            "multiline_comment" => {
                let txt = self.text(prev);
                if txt.trim_start().starts_with("/**") {
                    return Some(clean_kdoc(txt));
                }
            }
            "line_comment" => {
                // Consecutive `///` line KDoc comments (Kotlin's line-based KDoc form).
                let mut lines = Vec::new();
                let mut cur = Some(prev);
                while let Some(n) = cur {
                    if n.kind() != "line_comment" {
                        break;
                    }
                    let txt = self.text(n).trim();
                    if !txt.starts_with("///") {
                        break;
                    }
                    lines.push(txt);
                    cur = n.prev_sibling();
                }
                if !lines.is_empty() {
                    lines.reverse();
                    return Some(clean_line_kdoc(&lines));
                }
            }
            _ => {}
        }
        None
    }

    fn extract_type_params(&self, node: Node) -> (Vec<String>, Vec<(String, TextSpan)>) {
        let mut names = Vec::new();
        let mut spans = Vec::new();
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "type_parameters" {
                let mut tc = ch.walk();
                for tp in ch.children(&mut tc) {
                    if tp.kind() == "type_parameter" {
                        let mut pc = tp.walk();
                        for sub in tp.children(&mut pc) {
                            if sub.kind() == "type_identifier" || sub.kind() == "simple_identifier"
                            {
                                let n = self.text(sub).to_string();
                                spans.push((n.clone(), self.span(sub)));
                                names.push(n);
                                break;
                            }
                        }
                    }
                }
            }
        }
        (names, spans)
    }

    fn handle_class(&mut self, node: Node, enclosing: Option<u32>) {
        let (vis, mut mods) = self.extract_modifiers(node);
        let doc = self.extract_kdoc(node);
        let (type_params, type_param_spans) = self.extract_type_params(node);

        let raw_head = self.text(node);
        let mut kind = DeclKind::Class;
        let mut name_node = None;
        let mut supertypes = Vec::new();
        let mut params = Vec::new();
        let mut ctor_props: Vec<(Node, String, Option<String>, Visibility, DeclModifiers)> =
            Vec::new();

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "interface" => kind = DeclKind::Interface,
                // `fun interface` is a SAM interface: the `fun` token is a direct child.
                "fun" => mods.is_fun_interface = true,
                "enum" => kind = DeclKind::EnumClass,
                "modifiers" => {
                    let mut mc = child.walk();
                    for m in child.children(&mut mc) {
                        if m.kind() == "class_modifier" {
                            match self.text(m).trim() {
                                "enum" => kind = DeclKind::EnumClass,
                                "annotation" => kind = DeclKind::AnnotationClass,
                                _ => {}
                            }
                        }
                    }
                }
                "type_identifier" if name_node.is_none() => name_node = Some(child),
                "primary_constructor" => {
                    self.extract_primary_ctor(child, &mut params, &mut ctor_props);
                }
                "delegation_specifier" => {
                    if let Some(st) = self.extract_delegation_type(child) {
                        supertypes.push(st);
                    }
                }
                _ => {}
            }
        }

        let _ = raw_head;
        let Some(nn) = name_node else {
            // Recover body declarations from a malformed header instead of dropping the class.
            let mut c = node.walk();
            for child in node.children(&mut c) {
                if matches!(child.kind(), "class_body" | "enum_class_body" | "ERROR") {
                    self.walk_node(child, enclosing);
                }
            }
            return;
        };
        let name = self.text(nn).to_string();
        let fqn = self.make_fqn(enclosing, &name);
        let name_span = self.span(nn);
        let full_span = self.span(node);

        let decl_idx = self.decls.len() as u32;
        self.decls.push(DeclSummary {
            name: name.clone(),
            fqn,
            kind,
            visibility: vis,
            modifiers: mods,
            parent_idx: enclosing,
            receiver_type: None,
            type_params,
            type_param_spans,
            params,
            return_type: None,
            init_hint: None,
            supertypes,
            doc,
            name_span,
            full_span,
            context_receivers: Vec::new(),
        });

        self.occurrences.push(IdentOccurrence {
            name: name.into(),
            span: name_span,
            kind: OccKind::DeclName,
            qualifier_chain: Vec::new().into(),
            enclosing_decl: Some(decl_idx),
            arg_count: None,
            callee_hint: None,
            qualifier_segment: false,
        });

        // Register primary constructor `val`/`var` properties as member declarations ONLY
        // (not as duplicate LocalBindings, so internal & external uses share one DeclId identity).
        let mut ctor_prop_names: Vec<String> = Vec::with_capacity(ctor_props.len());
        for (pnode, pname, ptype, pvis, pmods) in ctor_props {
            let pfqn = self.make_fqn(Some(decl_idx), &pname);
            let pspan = self.span(pnode);
            let pidx = self.decls.len() as u32;
            ctor_prop_names.push(pname.clone());
            self.decls.push(DeclSummary {
                name: pname.clone(),
                fqn: pfqn,
                kind: DeclKind::Property,
                visibility: pvis,
                modifiers: pmods,
                parent_idx: Some(decl_idx),
                receiver_type: None,
                type_params: Vec::new(),
                type_param_spans: Vec::new(),
                params: Vec::new(),
                return_type: ptype,
                init_hint: None,
                supertypes: Vec::new(),
                doc: None,
                name_span: pspan,
                full_span: pspan,
                context_receivers: Vec::new(),
            });
            self.occurrences.push(IdentOccurrence {
                name: (pname).into(),
                span: pspan,
                kind: OccKind::DeclName,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: Some(pidx),
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            });
        }

        // Collect exact allowed spans for non-val/var primary constructor parameters:
        // Kotlin allows them ONLY in the primary constructor itself (default values),
        // delegation specifiers, `init` blocks (`anonymous_initializer`), and member property
        // initializers/delegates (NEVER in getters/setters, secondary constructors, methods, or nested classes).
        let mut ctor_param_allowed_spans: Vec<TextSpan> = Vec::new();
        {
            let mut sc = node.walk();
            for ch in node.children(&mut sc) {
                match ch.kind() {
                    "primary_constructor" | "delegation_specifier" => {
                        ctor_param_allowed_spans.push(self.span(ch));
                    }
                    "class_body" | "enum_class_body" => {
                        let mut bc = ch.walk();
                        for member in ch.children(&mut bc) {
                            match member.kind() {
                                "anonymous_initializer" => {
                                    ctor_param_allowed_spans.push(self.span(member));
                                }
                                "property_declaration" => {
                                    let mut seen_eq_or_by = false;
                                    let mut pc = member.walk();
                                    for sub in member.children(&mut pc) {
                                        match sub.kind() {
                                            "=" | "by" => seen_eq_or_by = true,
                                            "backing_field" => {
                                                if let Some(v) = self.backing_field_value(sub) {
                                                    ctor_param_allowed_spans.push(self.span(v));
                                                }
                                                break;
                                            }
                                            "property_delegate" => {
                                                ctor_param_allowed_spans.push(self.span(sub));
                                                break;
                                            }
                                            "getter" | "setter" => break,
                                            _ if seen_eq_or_by && is_code_node(sub) => {
                                                ctor_param_allowed_spans.push(self.span(sub));
                                                break;
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Register non-val/var primary constructor parameters as locals in class scope + emit DeclName
        for p in self.decls[decl_idx as usize].params.clone() {
            if !ctor_prop_names.contains(&p.name)
                && !self
                    .locals
                    .iter()
                    .any(|l| l.name == p.name && l.scope_span == full_span)
            {
                let mut allowed = ctor_param_allowed_spans.clone();
                if allowed.is_empty() {
                    allowed.push(p.span);
                }
                self.occurrences.push(IdentOccurrence {
                    name: (p.name.clone()).into(),
                    span: p.span,
                    kind: OccKind::DeclName,
                    qualifier_chain: Vec::new().into(),
                    enclosing_decl: Some(decl_idx),
                    arg_count: None,
                    callee_hint: None,
                    qualifier_segment: false,
                });
                self.locals.push(LocalBinding {
                    name: p.name,
                    decl_span: p.span,
                    scope_span: full_span,
                    visible_from_byte: p.span.end_byte,
                    declared_type: p.type_ref,
                    init_hint: None,
                    is_param: true,
                    is_implicit: false,
                    is_mutable: false,
                    allowed_spans: allowed,
                });
            }
        }

        // Visit modifiers (annotations), type parameter bounds, primary_constructor types, delegation_specifiers, and body
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "type_identifier" => {}
                "modifiers" => {
                    self.walk_modifiers_annotations(child, Some(decl_idx), self.span(node))
                }
                "type_parameters" | "type_constraints" => {
                    self.walk_type_params_bounds(child, Some(decl_idx));
                }
                "delegation_specifier" => self.walk_delegation_specifier(child, Some(decl_idx)),
                "primary_constructor" => self.walk_primary_ctor_refs(child, Some(decl_idx)),
                "class_body" | "enum_class_body" => {
                    let mut bc = child.walk();
                    for member in child.children(&mut bc) {
                        self.walk_node(member, Some(decl_idx));
                    }
                }
                "ERROR" => self.walk_node(child, Some(decl_idx)),
                _ => {}
            }
        }
    }

    fn handle_object(
        &mut self,
        node: Node,
        enclosing: Option<u32>,
        is_companion: bool,
        is_anonymous: bool,
    ) {
        let (vis, mut mods) = self.extract_modifiers(node);
        if is_anonymous {
            mods.is_inner = true;
        }
        let doc = self.extract_kdoc(node);
        let mut name_node = None;
        let mut supertypes = Vec::new();

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "type_identifier" if name_node.is_none() => name_node = Some(child),
                "delegation_specifier" => {
                    if let Some(st) = self.extract_delegation_type(child) {
                        supertypes.push(st);
                    }
                }
                _ => {}
            }
        }

        let name = name_node
            .map(|n| self.text(n).to_string())
            .unwrap_or_else(|| {
                if is_companion {
                    "Companion".to_string()
                } else {
                    "AnonymousObject".to_string()
                }
            });
        let kw_span = {
            let mut kc = node.walk();
            node.children(&mut kc)
                .find(|ch| matches!(ch.kind(), "object" | "companion"))
                .map(|n| self.span(n))
        };
        let name_span = name_node
            .map(|n| self.span(n))
            .or(kw_span)
            .unwrap_or_else(|| self.span(node));
        let fqn = self.make_fqn(enclosing, &name);
        let decl_idx = self.decls.len() as u32;

        self.decls.push(DeclSummary {
            name: name.clone(),
            fqn,
            kind: if is_companion {
                DeclKind::CompanionObject
            } else {
                DeclKind::Object
            },
            visibility: vis,
            modifiers: mods,
            parent_idx: enclosing,
            receiver_type: None,
            type_params: Vec::new(),
            type_param_spans: Vec::new(),
            params: Vec::new(),
            return_type: None,
            init_hint: None,
            supertypes,
            doc,
            name_span,
            full_span: self.span(node),
            context_receivers: Vec::new(),
        });

        if name_node.is_some() {
            self.occurrences.push(IdentOccurrence {
                name: name.into(),
                span: name_span,
                kind: OccKind::DeclName,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: Some(decl_idx),
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            });
        }

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "modifiers" => {
                    self.walk_modifiers_annotations(child, Some(decl_idx), self.span(node))
                }
                "delegation_specifier" => self.walk_delegation_specifier(child, Some(decl_idx)),
                "class_body" => {
                    let mut bc = child.walk();
                    for member in child.children(&mut bc) {
                        self.walk_node(member, Some(decl_idx));
                    }
                }
                "ERROR" => self.walk_node(child, Some(decl_idx)),
                _ => {}
            }
        }
    }

    /// An `init { ... }` block is a lexical scope of its own: declarations inside it (local
    /// functions in particular) must not become class members. A synthetic function-like
    /// declaration gives the block a scope the resolver does not treat as a member scope,
    /// while its parent chain still reaches the class for `this`/member lookup.
    fn handle_anonymous_initializer(&mut self, node: Node, enclosing: Option<u32>) {
        let full_span = self.span(node);
        let decl_idx = self.decls.len() as u32;
        self.decls.push(DeclSummary {
            name: "$init".to_string(),
            fqn: self.make_fqn(enclosing, "$init"),
            kind: DeclKind::Function,
            visibility: Visibility::Private,
            modifiers: DeclModifiers::default(),
            parent_idx: enclosing,
            receiver_type: None,
            type_params: Vec::new(),
            type_param_spans: Vec::new(),
            params: Vec::new(),
            return_type: None,
            init_hint: None,
            supertypes: Vec::new(),
            doc: None,
            name_span: full_span,
            full_span,
            context_receivers: Vec::new(),
        });
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            self.walk_node(ch, Some(decl_idx));
        }
    }

    fn handle_type_alias(&mut self, node: Node, enclosing: Option<u32>) {
        let (vis, mods) = self.extract_modifiers(node);
        let doc = self.extract_kdoc(node);
        let mut name_node = None;
        let mut rhs_type = None;

        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "type_identifier" if name_node.is_none() => name_node = Some(ch),
                "user_type" | "nullable_type" | "function_type" | "not_nullable_type" => {
                    rhs_type = Some(self.text(ch).to_string());
                }
                _ => {}
            }
        }

        let Some(nn) = name_node else {
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if matches!(ch.kind(), "ERROR" | "user_type" | "nullable_type" | "function_type" | "not_nullable_type") {
                    self.walk_node(ch, enclosing);
                }
            }
            return;
        };
        let name = self.text(nn).to_string();
        let name_span = self.span(nn);
        let fqn = self.make_fqn(enclosing, &name);
        let decl_idx = self.decls.len() as u32;

        let (ta_tps, ta_tp_spans) = self.extract_type_params(node);
        self.decls.push(DeclSummary {
            name: name.clone(),
            fqn,
            kind: DeclKind::TypeAlias,
            visibility: vis,
            modifiers: mods,
            parent_idx: enclosing,
            receiver_type: None,
            type_params: ta_tps,
            type_param_spans: ta_tp_spans,
            params: Vec::new(),
            return_type: rhs_type,
            init_hint: None,
            supertypes: Vec::new(),
            doc,
            name_span,
            full_span: self.span(node),
            context_receivers: Vec::new(),
        });
        self.occurrences.push(IdentOccurrence {
            name: name.into(),
            span: name_span,
            kind: OccKind::DeclName,
            qualifier_chain: Vec::new().into(),
            enclosing_decl: Some(decl_idx),
            arg_count: None,
            callee_hint: None,
            qualifier_segment: false,
        });

        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "modifiers" => self.walk_modifiers_annotations(ch, Some(decl_idx), self.span(node)),
                "type_parameters" | "type_constraints" => {
                    self.walk_type_params_bounds(ch, Some(decl_idx));
                }
                "user_type" | "nullable_type" | "function_type" | "not_nullable_type" => {
                    self.walk_node(ch, Some(decl_idx));
                }
                "ERROR" => self.walk_node(ch, Some(decl_idx)),
                _ => {}
            }
        }
    }

    fn handle_enum_entry(&mut self, node: Node, enclosing: Option<u32>) {
        let mut name_node = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "simple_identifier" {
                name_node = Some(ch);
                break;
            }
        }
        let Some(nn) = name_node else { return };
        let name = self.text(nn).to_string();
        let name_span = self.span(nn);
        let fqn = self.make_fqn(enclosing, &name);
        let parent_type = enclosing.map(|p| self.decls[p as usize].name.clone());
        let enum_callee = parent_type.clone();
        let decl_idx = self.decls.len() as u32;

        self.decls.push(DeclSummary {
            name: name.clone(),
            fqn,
            kind: DeclKind::EnumEntry,
            visibility: Visibility::Public,
            modifiers: DeclModifiers::default(),
            parent_idx: enclosing,
            receiver_type: None,
            type_params: Vec::new(),
            type_param_spans: Vec::new(),
            params: Vec::new(),
            return_type: parent_type,
            init_hint: None,
            supertypes: Vec::new(),
            doc: self.extract_kdoc(node),
            name_span,
            full_span: self.span(node),
            context_receivers: Vec::new(),
        });
        self.occurrences.push(IdentOccurrence {
            name: name.into(),
            span: name_span,
            kind: OccKind::DeclName,
            qualifier_chain: Vec::new().into(),
            enclosing_decl: Some(decl_idx),
            arg_count: None,
            callee_hint: None,
            qualifier_segment: false,
        });

        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "simple_identifier" {
                continue;
            }
            // `enum_entry` is one of the grammar's `value_arguments` parents: `SMALL(dp = 8)`
            // is a constructor call, so its named arguments need the same NamedArg emission as
            // `walk_constructor_invocation` (#179).
            if ch.kind() == "value_arguments" {
                let mut arg_count = 0u16;
                let mut ac = ch.walk();
                for arg in ch.children(&mut ac) {
                    if arg.kind() == "value_argument" {
                        arg_count = arg_count.saturating_add(1);
                    }
                }
                let callee_chain: Option<Vec<String>> =
                    enum_callee.as_ref().map(|n| vec![n.clone()]);
                let hints = self.infer_value_arguments_hints(ch);
                let mut ac = ch.walk();
                let mut arg_index = 0usize;
                for arg in ch.children(&mut ac) {
                    if arg.kind() == "value_argument" {
                        self.walk_value_argument(
                            arg,
                            Some(decl_idx),
                            enum_callee.as_deref(),
                            &[],
                            callee_chain.as_deref(),
                            Some(arg_count),
                            arg_index,
                            &hints,
                        );
                        arg_index += 1;
                    }
                }
            } else {
                self.walk_node(ch, Some(decl_idx));
            }
        }
    }

    fn handle_function(&mut self, node: Node, enclosing: Option<u32>) {
        let (vis, mut mods) = self.extract_modifiers(node);
        let doc = self.extract_kdoc(node);
        let (type_params, type_param_spans) = self.extract_type_params(node);

        let mut name_node = None;
        let mut receiver_type = None;
        let mut return_type = None;
        let mut params = Vec::new();
        let mut seen_params = false;
        let mut body_node = None;

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "receiver_type" => {
                    receiver_type = Some(clean_type_text(self.text(child)));
                    mods.is_extension = true;
                }
                "simple_identifier" if name_node.is_none() => {
                    name_node = Some(child);
                }
                "function_value_parameters" => {
                    seen_params = true;
                    self.extract_fn_params(child, &mut params);
                }
                "user_type" | "nullable_type" | "function_type" | "not_nullable_type"
                | "parenthesized_type"
                    if seen_params && return_type.is_none() =>
                {
                    return_type = Some(self.declared_type_text(child));
                }
                "function_body" => body_node = Some(child),
                _ => {}
            }
        }

        let Some(nn) = name_node else {
            // Malformed header: still index the body (locals, calls, nested declarations).
            let mut c = node.walk();
            for child in node.children(&mut c) {
                if matches!(child.kind(), "function_body" | "ERROR") {
                    self.walk_node(child, enclosing);
                }
            }
            return;
        };
        let name = self.text(nn).to_string();
        let name_span = self.span(nn);
        let full_span = self.span(node);
        let fqn = self.make_fqn(enclosing, &name);

        // If expression body `fun foo() = Bar(...)` or `fun Target.getH() = this.helper`,
        // extract both simple return type and chained `init_hint` for Strict-mode inference!
        let mut init_hint = None;
        if return_type.is_none() {
            if let Some(bn) = body_node {
                return_type = self.infer_simple_expr_type(bn);
                if return_type.is_none() {
                    let mut seen_eq = false;
                    let mut bc = bn.walk();
                    for sub in bn.children(&mut bc) {
                        if sub.kind() == "=" {
                            seen_eq = true;
                        } else if seen_eq && is_code_node(sub) {
                            init_hint = self.extract_init_hint(sub);
                            break;
                        }
                    }
                }
            }
        }

        let decl_idx = self.decls.len() as u32;
        self.decls.push(DeclSummary {
            name: name.clone(),
            fqn,
            kind: DeclKind::Function,
            visibility: vis,
            modifiers: mods,
            parent_idx: enclosing,
            receiver_type,
            type_params,
            type_param_spans,
            params: params.clone(),
            return_type,
            init_hint,
            supertypes: Vec::new(),
            doc,
            name_span,
            full_span,
            context_receivers: Vec::new(),
        });

        self.occurrences.push(IdentOccurrence {
            name: name.into(),
            span: name_span,
            kind: OccKind::DeclName,
            qualifier_chain: Vec::new().into(),
            enclosing_decl: Some(decl_idx),
            arg_count: None,
            callee_hint: None,
            qualifier_segment: false,
        });

        // Register parameters as local bindings scoped to function + emit DeclName for rename/hover/refs!
        for p in &params {
            self.occurrences.push(IdentOccurrence {
                name: (p.name.clone()).into(),
                span: p.span,
                kind: OccKind::DeclName,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: Some(decl_idx),
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            });
            self.locals.push(LocalBinding {
                name: p.name.clone(),
                decl_span: p.span,
                scope_span: full_span,
                visible_from_byte: p.span.end_byte,
                declared_type: p.type_ref.clone(),
                init_hint: None,
                is_param: true,
                is_implicit: false,
                is_mutable: false,
                allowed_spans: Vec::new(),
            });
        }

        // Walk children for type refs, bounds, annotations, default args, and body expressions
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "simple_identifier" => {}
                "modifiers" => {
                    self.walk_modifiers_annotations(child, Some(decl_idx), self.span(node))
                }
                "type_parameters" | "type_constraints" => {
                    self.walk_type_params_bounds(child, Some(decl_idx));
                }
                "receiver_type" | "user_type" | "nullable_type" | "function_type"
                | "not_nullable_type" | "parenthesized_type" => {
                    self.walk_node(child, Some(decl_idx));
                }
                "function_value_parameters" => {
                    self.walk_fn_params_refs(child, Some(decl_idx));
                }
                "function_body" => {
                    self.walk_node(child, Some(decl_idx));
                }
                "ERROR" => self.walk_node(child, Some(decl_idx)),
                _ => {}
            }
        }
    }

    fn handle_secondary_ctor(&mut self, node: Node, enclosing: Option<u32>) {
        let (vis, mods) = self.extract_modifiers(node);
        let doc = self.extract_kdoc(node);
        let mut params = Vec::new();
        let mut kw_node = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "function_value_parameters" {
                self.extract_fn_params(ch, &mut params);
            } else if ch.kind() == "constructor" && kw_node.is_none() {
                kw_node = Some(ch);
            }
        }
        let full_span = self.span(node);
        let name_span = kw_node.map(|n| self.span(n)).unwrap_or(full_span);
        let (type_params, type_param_spans) = self.extract_type_params(node);
        let parent_name = enclosing
            .and_then(|p| self.decls.get(p as usize))
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "constructor".to_string());
        let parent_super = enclosing
            .and_then(|p| self.decls.get(p as usize))
            .and_then(|d| d.supertypes.first().cloned());
        let fqn = enclosing
            .and_then(|p| self.decls.get(p as usize))
            .map(|d| d.fqn.clone())
            .unwrap_or_else(|| self.make_fqn(enclosing, &parent_name));
        let decl_idx = self.decls.len() as u32;
        self.decls.push(DeclSummary {
            name: parent_name.clone(),
            fqn,
            kind: DeclKind::Constructor,
            visibility: vis,
            modifiers: mods,
            parent_idx: enclosing,
            receiver_type: None,
            type_params,
            type_param_spans,
            params: params.clone(),
            return_type: Some(parent_name.clone()),
            init_hint: None,
            supertypes: Vec::new(),
            doc,
            name_span,
            full_span,
            context_receivers: Vec::new(),
        });

        for p in &params {
            self.occurrences.push(IdentOccurrence {
                name: (p.name.clone()).into(),
                span: p.span,
                kind: OccKind::DeclName,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: Some(decl_idx),
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            });
            self.locals.push(LocalBinding {
                name: p.name.clone(),
                decl_span: p.span,
                scope_span: full_span,
                visible_from_byte: p.span.end_byte,
                declared_type: p.type_ref.clone(),
                init_hint: None,
                is_param: true,
                is_implicit: false,
                is_mutable: false,
                allowed_spans: Vec::new(),
            });
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "modifiers" => self.walk_modifiers_annotations(ch, Some(decl_idx), full_span),
                "function_value_parameters" => self.walk_fn_params_refs(ch, Some(decl_idx)),
                "type_parameters" => self.walk_type_params_bounds(ch, Some(decl_idx)),
                "constructor_delegation_call" => {
                    // `: this(name = x)` or `: super(name = x)` -> emit NamedArg with parent/super callee hint!
                    let mut is_super = false;
                    let mut kw_node = None;
                    let mut val_args = None;
                    let mut dc = ch.walk();
                    for sub in ch.children(&mut dc) {
                        if sub.kind() == "super" {
                            is_super = true;
                            kw_node = Some(sub);
                        } else if sub.kind() == "this" {
                            kw_node = Some(sub);
                        } else if sub.kind() == "value_arguments" {
                            val_args = Some(sub);
                        }
                    }
                    let target_name = if is_super {
                        parent_super.as_deref()
                    } else {
                        Some(parent_name.as_str())
                    };
                    let args: Vec<Node> = val_args
                        .map(|va| {
                            let mut ac = va.walk();
                            va.children(&mut ac)
                                .filter(|a| a.kind() == "value_argument")
                                .collect()
                        })
                        .unwrap_or_default();
                    let argc = Some(args.len() as u16);
                    let hints: Vec<ArgTypeHint> = args
                        .iter()
                        .map(|a| self.infer_value_argument_hint(*a))
                        .collect();
                    // The delegation keyword itself is a reference to the delegated constructor (#114).
                    if let Some(kw) = kw_node {
                        let span = self.span(kw);
                        self.occurrences.push(IdentOccurrence {
                            name: (if is_super { "super" } else { "this" }.to_string()).into(),
                            span,
                            kind: OccKind::Call,
                            qualifier_chain: Vec::new().into(),
                            enclosing_decl: Some(decl_idx),
                            arg_count: argc,
                            callee_hint: target_name.map(|s| s.into()),
                            qualifier_segment: false,
                        });
                        self.record_call_arg_hints(span, Some(&hints));
                    }
                    for (arg_index, a) in args.into_iter().enumerate() {
                        self.walk_value_argument(
                            a,
                            Some(decl_idx),
                            target_name,
                            &[],
                            None,
                            argc,
                            arg_index,
                            &hints,
                        );
                    }
                }
                _ => self.walk_node(ch, Some(decl_idx)),
            }
        }
    }

    fn handle_property(&mut self, node: Node, enclosing: Option<u32>) {
        // Distinguish top-level / class / object / enum-entry member properties from local `val`/`var`
        // inside function bodies, `init` blocks, getters/setters, lambdas, etc.
        let is_local = node
            .parent()
            .map(|p| {
                !matches!(
                    first_non_error_ancestor(p).kind(),
                    "source_file" | "class_body" | "enum_class_body"
                )
            })
            .unwrap_or(false);

        let (vis, mut mods) = self.extract_modifiers(node);
        let doc = self.extract_kdoc(node);
        let mut var_decls: Vec<(Node, Option<String>)> = Vec::new();
        let mut is_destructured = false;
        let mut receiver_type = None;
        let mut init_node = None;
        let mut seen_eq_or_by = false;
        let mut is_mutable = false;

        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            match child.kind() {
                "binding_pattern_kind" | "var" => {
                    if self.text(child).trim() == "var" {
                        is_mutable = true;
                        mods.is_mutable = true;
                    }
                }
                "receiver_type" => {
                    receiver_type = Some(clean_type_text(self.text(child)));
                    mods.is_extension = true;
                }
                "variable_declaration" => {
                    if let Some(pair) = self.extract_var_decl(child) {
                        var_decls.push(pair);
                    }
                }
                "multi_variable_declaration" => {
                    is_destructured = true;
                    let mut mc = child.walk();
                    for sub in child.children(&mut mc) {
                        if sub.kind() == "variable_declaration" {
                            if let Some(pair) = self.extract_var_decl(sub) {
                                var_decls.push(pair);
                            }
                        }
                    }
                }
                "getter" => {
                    mods.has_custom_getter = true;
                    let (_, gmods) = self.extract_modifiers(child);
                    mods.is_composable |= gmods.is_composable;
                    mods.is_deprecated |= gmods.is_deprecated;
                    let mut gc = child.walk();
                    for gch in child.children(&mut gc) {
                        if gch.kind() == "annotation" {
                            let ann_name = annotation_simple_name(self.text(gch));
                            if ann_name == "Composable" {
                                mods.is_composable = true;
                            }
                            if ann_name == "Deprecated" || ann_name == "DeprecatedSinceKotlin" {
                                mods.is_deprecated = true;
                            }
                        }
                    }
                }
                "=" | "by" => seen_eq_or_by = true,
                // Kotlin 2.2 explicit backing field (`field = expr`) wraps its initializer in
                // a `backing_field` node; treat that expression like any other initializer (#478).
                "backing_field" if init_node.is_none() => {
                    init_node = self.backing_field_value(child);
                }
                _ if seen_eq_or_by && init_node.is_none() && is_code_node(child) => {
                    init_node = Some(child);
                }
                "property_delegate" if init_node.is_none() => {
                    init_node = Some(child);
                }
                _ => {}
            }
        }

        let init_hint = init_node.and_then(|n| self.extract_init_hint(n));
        let inferred_type = init_node.and_then(|n| self.infer_simple_expr_type(n));

        if is_local {
            let scope_span = node
                .parent()
                .map(|p| self.span(p))
                .unwrap_or_else(|| self.span(node));
            let visible_from = node.end_byte() as u32;
            for (comp_idx, (vnode, vtype)) in var_decls.iter().enumerate() {
                let vname = self.text(*vnode).to_string();
                let vspan = self.span(*vnode);
                let (decl_ty, bind_hint) = if is_destructured {
                    let base_hint = init_hint
                        .clone()
                        .or_else(|| inferred_type.clone().map(InitExprHint::KnownType));
                    (
                        vtype.clone(),
                        base_hint.map(|inner| InitExprHint::DestructuredComponent {
                            inner: Box::new(inner),
                            index: comp_idx,
                        }),
                    )
                } else {
                    (
                        vtype.clone().or_else(|| inferred_type.clone()),
                        init_hint.clone(),
                    )
                };
                self.locals.push(LocalBinding {
                    name: vname.clone(),
                    decl_span: vspan,
                    scope_span,
                    visible_from_byte: visible_from,
                    declared_type: decl_ty,
                    init_hint: bind_hint,
                    is_param: false,
                    is_implicit: false,
                    is_mutable,
                    allowed_spans: Vec::new(),
                });
                self.occurrences.push(IdentOccurrence {
                    name: (vname).into(),
                    span: vspan,
                    kind: OccKind::DeclName,
                    qualifier_chain: Vec::new().into(),
                    enclosing_decl: enclosing,
                    arg_count: None,
                    callee_hint: None,
                    qualifier_segment: false,
                });
            }
            // Walk type refs and initializer expressions
            let local_decl_type = var_decls
                .first()
                .and_then(|(_, t)| t.clone())
                .or_else(|| inferred_type.clone());
            let init_id = init_node.map(|n| n.id());
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                match ch.kind() {
                    "variable_declaration" | "multi_variable_declaration" => {
                        self.walk_var_decl_types(ch, enclosing);
                    }
                    "modifiers" => self.walk_modifiers_annotations(ch, enclosing, self.span(node)),
                    _ => {
                        if Some(ch.id()) == init_id && ch.kind() == "lambda_literal" {
                            if let Some(dt) = local_decl_type.as_deref() {
                                self.register_lambda_receiver(ch, dt);
                            }
                        }
                        self.walk_node(ch, enclosing);
                    }
                }
            }
            return;
        }

        // Top-level or class/object member property
        let (prop_tps, prop_tp_spans) = self.extract_type_params(node);
        let prop_full_span = self.span(node);
        let is_object_literal_init = init_node
            .map(|n| n.kind() == "object_literal")
            .unwrap_or(false);
        let mut primary_decl = enclosing;
        for (comp_idx, (vnode, vtype)) in var_decls.into_iter().enumerate() {
            let vname = self.text(vnode).to_string();
            let name_span = self.span(vnode);
            let fqn = self.make_fqn(enclosing, &vname);
            let decl_idx = self.decls.len() as u32;
            primary_decl = Some(decl_idx);

            // Mirror the local path: each destructured component carries its own hint (the
            // whole initializer plus its index) and its own span instead of the property's
            // full span, so both components do not look like the un-destructured value (#478).
            let base_hint = init_hint
                .clone()
                .or_else(|| inferred_type.clone().map(InitExprHint::KnownType));
            let (ret_ty, bind_hint) = if is_destructured {
                (
                    vtype.clone(),
                    base_hint.map(|inner| InitExprHint::DestructuredComponent {
                        inner: Box::new(inner),
                        index: comp_idx,
                    }),
                )
            } else {
                (
                    vtype.clone().or_else(|| inferred_type.clone()),
                    init_hint.clone(),
                )
            };
            self.decls.push(DeclSummary {
                name: vname.clone(),
                fqn,
                kind: DeclKind::Property,
                visibility: vis,
                modifiers: mods.clone(),
                parent_idx: enclosing,
                receiver_type: receiver_type.clone(),
                type_params: prop_tps.clone(),
                type_param_spans: prop_tp_spans.clone(),
                params: Vec::new(),
                return_type: ret_ty.clone(),
                // An object literal carries its anonymous-object type in `return_type` but keeps
                // the declared supertype hint too, so hover/tests still see the supertype (#313).
                init_hint: if is_destructured || ret_ty.is_none() || is_object_literal_init {
                    bind_hint
                } else {
                    None
                },
                supertypes: Vec::new(),
                doc: doc.clone(),
                name_span,
                full_span: if is_destructured { name_span } else { prop_full_span },
                context_receivers: Vec::new(),
            });
            self.occurrences.push(IdentOccurrence {
                name: (vname).into(),
                span: name_span,
                kind: OccKind::DeclName,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: Some(decl_idx),
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            });
        }

        let mut c = node.walk();
        let member_decl_type = primary_decl
            .and_then(|d| self.decls.get(d as usize))
            .and_then(|s| s.return_type.clone());
        let init_id = init_node.map(|n| n.id());
        for ch in node.children(&mut c) {
            match ch.kind() {
                "variable_declaration" | "multi_variable_declaration" => {
                    self.walk_var_decl_types(ch, primary_decl);
                }
                "type_parameters" | "type_constraints" => {
                    self.walk_type_params_bounds(ch, primary_decl);
                }
                "modifiers" => self.walk_modifiers_annotations(ch, primary_decl, prop_full_span),
                _ => {
                    if Some(ch.id()) == init_id && ch.kind() == "lambda_literal" {
                        if let Some(dt) = member_decl_type.as_deref() {
                            self.register_lambda_receiver(ch, dt);
                        }
                    }
                    self.walk_node(ch, primary_decl);
                }
            }
        }
    }

    /// `(a, b) = expr` without `val`/`var`: the grammar emits a standalone
    /// `destructuring_declaration`. Bind every component with its own
    /// `DestructuredComponent` hint, mirroring the lambda-parameter path (#484).
    fn handle_destructuring_declaration(&mut self, node: Node, enclosing: Option<u32>) {
        let scope_span = node
            .parent()
            .map(|p| self.span(p))
            .unwrap_or_else(|| self.span(node));
        let mut var_decls: Vec<(Node, Option<String>)> = Vec::new();
        let mut init_node = None;
        let mut seen_eq = false;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "multi_variable_declaration" => {
                    let mut mc = ch.walk();
                    for sub in ch.children(&mut mc) {
                        if sub.kind() == "variable_declaration" {
                            if let Some(pair) = self.extract_var_decl(sub) {
                                var_decls.push(pair);
                            }
                        }
                    }
                }
                "modifiers" => {
                    self.walk_modifiers_annotations(ch, enclosing, self.span(node))
                }
                "=" => seen_eq = true,
                _ if seen_eq && init_node.is_none() && is_code_node(ch) => init_node = Some(ch),
                _ => {}
            }
        }

        let init_hint = init_node.and_then(|n| self.extract_init_hint(n));
        let inferred_type = init_node.and_then(|n| self.infer_simple_expr_type(n));
        let base_hint = init_hint.or_else(|| inferred_type.map(InitExprHint::KnownType));
        let visible_from = node.end_byte() as u32;
        for (comp_idx, (vn, vt)) in var_decls.iter().enumerate() {
            let vname = self.text(*vn).to_string();
            if vname.is_empty() {
                continue;
            }
            let vspan = self.span(*vn);
            self.locals.push(LocalBinding {
                name: vname.clone(),
                decl_span: vspan,
                scope_span,
                visible_from_byte: visible_from,
                declared_type: vt.clone(),
                init_hint: base_hint.clone().map(|inner| InitExprHint::DestructuredComponent {
                    inner: Box::new(inner),
                    index: comp_idx,
                }),
                is_param: false,
                is_implicit: false,
                is_mutable: false,
                allowed_spans: Vec::new(),
            });
            self.occurrences.push(IdentOccurrence {
                name: (vname).into(),
                span: vspan,
                kind: OccKind::DeclName,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: enclosing,
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            });
        }

        let init_id = init_node.map(|n| n.id());
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "multi_variable_declaration" => self.walk_var_decl_types(ch, enclosing),
                "modifiers" => {
                    self.walk_modifiers_annotations(ch, enclosing, self.span(node))
                }
                _ => {
                    if Some(ch.id()) == init_id {
                        self.walk_node(ch, enclosing);
                    }
                }
            }
        }
    }

    /// Record the declared function type of a lambda-literal initializer so the resolver can
    /// treat its receiver (`val content: Scope.() -> Unit = { ... }`) as a dispatch scope. The
    /// binding is intentionally non-referenceable (`$lambda_receiver`): it must never satisfy an
    /// unqualified identifier, only the lambda-scope scan.
    fn register_lambda_receiver(&mut self, lambda: Node, type_text: &str) {
        let scope_span = self.span(lambda);
        self.locals.push(LocalBinding {
            name: "$lambda_receiver".to_string(),
            decl_span: scope_span,
            scope_span,
            visible_from_byte: scope_span.start_byte,
            declared_type: Some(type_text.to_string()),
            init_hint: Some(InitExprHint::LambdaReceiver {
                type_text: type_text.to_string(),
            }),
            is_param: true,
            is_implicit: true,
            is_mutable: false,
            allowed_spans: Vec::new(),
        });
    }

    /// Bind the implicit `field` identifier inside a getter/setter to the property's type, so
    /// `field.size` / `field = value` resolve to a local instead of an unrelated symbol.
    fn register_accessor_field(&mut self, accessor: Node, prop_type: Option<&str>) {
        let scope_span = self.span(accessor);
        self.locals.push(LocalBinding {
            name: "field".to_string(),
            decl_span: scope_span,
            scope_span,
            visible_from_byte: scope_span.start_byte,
            declared_type: prop_type.map(str::to_string),
            init_hint: None,
            is_param: false,
            is_implicit: true,
            is_mutable: true,
            allowed_spans: Vec::new(),
        });
    }

    /// Type of the property owning a getter/setter, whether the accessor is a child of the
    /// `property_declaration` or a following sibling (the grammar allows both via ASI).
    fn accessor_owner_property_type(&self, node: Node) -> Option<String> {
        if let Some(parent) = node.parent() {
            if parent.kind() == "property_declaration" {
                return self.property_type_from_node(parent);
            }
        }
        let mut cur = node.prev_sibling();
        while let Some(p) = cur {
            match p.kind() {
                ";" | "line_comment" | "multiline_comment" | "getter" | "setter" => {
                    cur = p.prev_sibling();
                }
                "property_declaration" => return self.property_type_from_node(p),
                _ => return None,
            }
        }
        None
    }

    /// Mark the owning property declaration(s) as having an explicit getter. The grammar can
    /// place a `getter` as a sibling of its `property_declaration` (ASI), so the modifier is
    /// recovered from the CST instead of relying on the property walk alone (#486).
    fn mark_owner_custom_getter(&mut self, node: Node) {
        let owner = if let Some(parent) = node.parent() {
            if parent.kind() == "property_declaration" {
                Some(parent)
            } else {
                None
            }
        } else {
            None
        };
        let owner = owner.or_else(|| {
            let mut cur = node.prev_sibling();
            while let Some(p) = cur {
                match p.kind() {
                    ";" | "line_comment" | "multiline_comment" | "getter" | "setter" => {
                        cur = p.prev_sibling();
                    }
                    "property_declaration" => return Some(p),
                    _ => return None,
                }
            }
            None
        });
        let Some(owner) = owner else {
            return;
        };
        let span = self.span(owner);
        for d in &mut self.decls {
            if d.kind == DeclKind::Property && span.contains_byte(d.name_span.start_byte) {
                d.modifiers.has_custom_getter = true;
            }
        }
    }

    /// The initializer expression of a Kotlin 2.2 explicit backing field
    /// (`field = expr` / `field: Type = expr`), if it has one.
    fn backing_field_value<'b>(&self, node: Node<'b>) -> Option<Node<'b>> {
        let mut seen_eq = false;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "=" {
                seen_eq = true;
            } else if seen_eq && is_code_node(ch) {
                return Some(ch);
            }
        }
        None
    }

    fn property_type_from_node(&self, node: Node) -> Option<String> {
        let mut init_node = None;
        let mut seen_eq_or_by = false;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "variable_declaration" => {
                    if let Some((_, Some(t))) = self.extract_var_decl(ch) {
                        return Some(t);
                    }
                }
                "multi_variable_declaration" => {
                    let mut mc = ch.walk();
                    for sub in ch.children(&mut mc) {
                        if sub.kind() == "variable_declaration" {
                            if let Some((_, Some(t))) = self.extract_var_decl(sub) {
                                return Some(t);
                            }
                        }
                    }
                }
                "getter" | "setter" => {}
                "=" | "by" => seen_eq_or_by = true,
                "backing_field" if init_node.is_none() => {
                    init_node = self.backing_field_value(ch)
                }
                "property_delegate" if init_node.is_none() => init_node = Some(ch),
                _ if seen_eq_or_by && init_node.is_none() && is_code_node(ch) => {
                    init_node = Some(ch)
                }
                _ => {}
            }
        }
        let n = init_node?;
        self.infer_simple_expr_type(n)
            .or_else(|| match self.extract_init_hint(n) {
                Some(InitExprHint::KnownType(t)) => Some(t),
                _ => None,
            })
    }

    fn handle_for_statement(&mut self, node: Node, enclosing: Option<u32>) {
        let scope_span = self.span(node);
        let mut var_decls: Vec<(Node, Option<String>, Option<usize>)> = Vec::new();
        let mut iter_chain = None;
        let mut seen_in = false;
        let mut seen_iterable = false;
        let mut body_start = node.start_byte() as u32;

        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "variable_declaration" => {
                    if let Some((vn, vt)) = self.extract_var_decl(ch) {
                        var_decls.push((vn, vt, None));
                    }
                }
                "multi_variable_declaration" => {
                    let mut mc = ch.walk();
                    let mut didx = 0usize;
                    for sub in ch.children(&mut mc) {
                        if sub.kind() == "variable_declaration" {
                            if let Some((vn, vt)) = self.extract_var_decl(sub) {
                                var_decls.push((vn, vt, Some(didx)));
                                didx += 1;
                            }
                        }
                    }
                }
                "in" => seen_in = true,
                // The first code node after `in` is the iterable expression; everything after
                // it is the loop body. Set this exactly once: `extract_chain_segments` returns
                // None for `range_expression` / `infix_expression` / `additive_expression` /
                // `if_expression`, and re-matching the body would push `body_start` past the
                // closing brace so every use of the loop variable looks out of scope (#392).
                _ if seen_in && !seen_iterable && is_code_node(ch) => {
                    seen_iterable = true;
                    iter_chain = self.extract_chain_segments(ch);
                    body_start = ch.end_byte() as u32;
                }
                _ => {}
            }
        }

        for (vn, var_type, destructured_index) in var_decls {
            let vname = self.text(vn).to_string();
            let vspan = self.span(vn);
            self.locals.push(LocalBinding {
                name: vname.clone(),
                decl_span: vspan,
                scope_span,
                visible_from_byte: body_start.max(vspan.end_byte),
                declared_type: var_type,
                init_hint: iter_chain.as_ref().map(|ic| InitExprHint::ForLoopElement {
                    iterable_chain: ic.clone(),
                    destructured_index,
                }),
                is_param: false,
                is_implicit: false,
                is_mutable: false,
                allowed_spans: Vec::new(),
            });
            self.occurrences.push(IdentOccurrence {
                name: (vname).into(),
                span: vspan,
                kind: OccKind::DeclName,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: enclosing,
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            });
        }

        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "variable_declaration" || ch.kind() == "multi_variable_declaration" {
                self.walk_var_decl_types(ch, enclosing);
            } else {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn handle_when_expr(&mut self, node: Node, enclosing: Option<u32>) {
        let scope_span = self.span(node);
        let mut subject_var: Option<String> = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "when_subject" {
                let mut var_node = None;
                let mut var_type = None;
                let mut init_node = None;
                let mut seen_eq = false;
                let mut simple_subject = None;
                let mut sc = ch.walk();
                for sub in ch.children(&mut sc) {
                    match sub.kind() {
                        "variable_declaration" => {
                            if let Some((vn, vt)) = self.extract_var_decl(sub) {
                                var_node = Some(vn);
                                var_type = vt;
                            }
                        }
                        "=" => seen_eq = true,
                        _ if seen_eq && init_node.is_none() && is_code_node(sub) => {
                            init_node = Some(sub);
                        }
                        "simple_identifier" if !seen_eq && var_node.is_none() => {
                            simple_subject = Some(self.text(sub).to_string());
                        }
                        _ => {}
                    }
                }
                if let Some(vn) = var_node {
                    let vname = self.text(vn).to_string();
                    subject_var = Some(vname.clone());
                    let vspan = self.span(vn);
                    let init_hint = init_node.and_then(|n| self.extract_init_hint(n));
                    self.locals.push(LocalBinding {
                        name: vname.clone(),
                        decl_span: vspan,
                        scope_span,
                        visible_from_byte: ch.end_byte() as u32,
                        declared_type: var_type,
                        init_hint,
                        is_param: false,
                        is_implicit: false,
                        is_mutable: false,
                        allowed_spans: Vec::new(),
                    });
                    self.occurrences.push(IdentOccurrence {
                        name: (vname).into(),
                        span: vspan,
                        kind: OccKind::DeclName,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                } else if let Some(sv) = simple_subject {
                    subject_var = Some(sv);
                }
                let mut sc = ch.walk();
                for sub in ch.children(&mut sc) {
                    if sub.kind() == "variable_declaration" {
                        self.walk_var_decl_types(sub, enclosing);
                    } else {
                        self.walk_node(sub, enclosing);
                    }
                }
            } else if ch.kind() == "when_entry" {
                if let Some(ref sv) = subject_var {
                    if let Some((cast_type, body_span)) = self.extract_when_entry_smart_cast(ch) {
                        self.smart_casts.push(SmartCast {
                            var_name: sv.clone(),
                            cast_type,
                            scope_span: body_span,
                        });
                    }
                    self.walk_when_entry_with_subject(ch, enclosing, sv);
                } else {
                    self.walk_node(ch, enclosing);
                }
            } else {
                self.walk_node(ch, enclosing);
            }
        }
    }

    /// Walk a `when_entry` while tagging bare enum-entry conditions with the subject name.
    fn walk_when_entry_with_subject(&mut self, entry: Node, enclosing: Option<u32>, subject: &str) {
        let mut c = entry.walk();
        for ch in entry.children(&mut c) {
            if ch.kind() == "when_condition" {
                let mut cc = ch.walk();
                for sub in ch.children(&mut cc) {
                    if sub.kind() == "simple_identifier" {
                        let prev = self.enum_subject_hint.replace(subject.to_string());
                        self.walk_node(sub, enclosing);
                        self.enum_subject_hint = prev;
                    } else {
                        self.walk_node(sub, enclosing);
                    }
                }
            } else {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn extract_when_entry_smart_cast(&self, entry: Node) -> Option<(String, TextSpan)> {
        let mut conds = Vec::new();
        let mut body_node = None;
        let mut guard_node = None;
        let mut c = entry.walk();
        for ch in entry.children(&mut c) {
            match ch.kind() {
                "when_condition" => conds.push(ch),
                "guard_condition" => guard_node = Some(ch),
                "control_structure_body" => body_node = Some(ch),
                _ => {}
            }
        }
        // Only smart-cast when there is a single positive `is Type` condition
        if conds.len() != 1 {
            return None;
        }
        let body = body_node?;
        // Kotlin 2.1 guards (`is Foo if x.bar > 0 ->`) are evaluated under the same
        // smart cast as the entry body, so the scope starts at the guard (#485).
        let mut body_span = self.span(body);
        if let Some(guard) = guard_node {
            body_span.start_byte = guard.start_byte() as u32;
            body_span.start_line = guard.start_position().row as u32;
            body_span.start_col = guard.start_position().column as u32;
        }
        let cond = conds[0];
        let mut cc = cond.walk();
        for sub in cond.children(&mut cc) {
            if sub.kind() == "type_test" {
                let raw = self.text(sub).trim();
                if raw.starts_with("!is") {
                    return None;
                }
                let mut tc = sub.walk();
                for t in sub.children(&mut tc) {
                    if matches!(
                        t.kind(),
                        "user_type" | "nullable_type" | "not_nullable_type"
                    ) {
                        return Some((clean_type_text(self.text(t)), body_span));
                    }
                }
            }
        }
        None
    }

    fn handle_if_expr(&mut self, node: Node, enclosing: Option<u32>) {
        // Detect:
        // 1. `if (x is SubType) { ... }` (including `if (x is SubType && ...)`)
        // 2. `if (x !is SubType) { ... } else { ... }` -> narrows `x` in `else` branch
        // 3. `if (x !is SubType) return` -> narrows `x` for the remainder of the enclosing `statements` block
        let mut cond_node = None;
        let mut then_body = None;
        let mut else_body = None;
        let mut seen_else = false;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "else" => seen_else = true,
                "control_structure_body" if !seen_else && then_body.is_none() => {
                    then_body = Some(ch);
                }
                "control_structure_body" if seen_else && else_body.is_none() => {
                    else_body = Some(ch);
                }
                _ if !seen_else
                    && then_body.is_none()
                    && cond_node.is_none()
                    && is_code_node(ch) =>
                {
                    cond_node = Some(ch);
                }
                _ => {}
            }
        }
        if let (Some(cond), Some(body)) = (cond_node, then_body) {
            let body_span = self.span(body);
            self.collect_positive_type_checks(cond, body_span);

            if let Some(eb) = else_body {
                let else_span = self.span(eb);
                self.collect_negative_type_checks(cond, else_span);
            } else if self.is_terminating_body(body) {
                if let Some(parent) = node.parent() {
                    if matches!(
                        parent.kind(),
                        "statements" | "function_body" | "control_structure_body"
                    ) {
                        let parent_span = self.span(parent);
                        let after_span = TextSpan {
                            start_byte: node.end_byte() as u32,
                            end_byte: parent_span.end_byte,
                            start_line: node.end_position().row as u32,
                            start_col: node.end_position().column as u32,
                            end_line: parent_span.end_line,
                            end_col: parent_span.end_col,
                        };
                        if after_span.end_byte > after_span.start_byte {
                            self.collect_negative_type_checks(cond, after_span);
                        }
                    }
                }
            }
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            self.walk_node(ch, enclosing);
        }
    }

    fn handle_conjunction_expr(&mut self, node: Node, enclosing: Option<u32>) {
        // For `x is Loaded && x.payload.isNotEmpty()`, narrow `x` on the RHS of `&&`!
        let mut operands = Vec::new();
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if is_code_node(ch) {
                operands.push(ch);
            }
        }
        if operands.len() == 2 {
            let rhs_span = self.span(operands[1]);
            self.collect_positive_type_checks(operands[0], rhs_span);
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            self.walk_node(ch, enclosing);
        }
    }

    fn is_terminating_body(&self, body: Node) -> bool {
        let mut c = body.walk();
        let mut last_stmt = None;
        for ch in body.children(&mut c) {
            if ch.kind() == "statements" {
                let mut sc = ch.walk();
                for s in ch.children(&mut sc) {
                    if is_code_node(s) {
                        last_stmt = Some(s);
                    }
                }
            } else if is_code_node(ch) {
                last_stmt = Some(ch);
            }
        }
        let Some(stmt) = last_stmt else {
            return false;
        };
        if stmt.kind() == "jump_expression" {
            return true;
        }
        let txt = self.text(stmt).trim_start();
        for kw in ["return", "throw", "break", "continue"] {
            if let Some(rest) = txt.strip_prefix(kw) {
                let next_is_ident = rest
                    .chars()
                    .next()
                    .map_or(false, |c| c.is_alphanumeric() || c == '_');
                if !next_is_ident {
                    return true;
                }
            }
        }
        false
    }

    fn collect_positive_type_checks(&mut self, node: Node, body_span: TextSpan) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        match node.kind() {
            "check_expression" => {
                if let Some((vn, ct, false)) = self.extract_check_expr(node) {
                    self.smart_casts.push(SmartCast {
                        var_name: vn,
                        cast_type: ct,
                        scope_span: body_span,
                    });
                }
            }
            "conjunction_expression" | "parenthesized_expression" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if is_code_node(ch) {
                        self.collect_positive_type_checks(ch, body_span);
                    }
                }
            }
            "equality_expression" => {
                // `if (x != null) { ... }`: in the positive branch `x` is provably non-null.
                // `x == null` in the positive branch only narrows to `null`, which we skip.
                if let Some((vn, is_eq_null)) = self.extract_null_check(node) {
                    if !is_eq_null {
                        self.smart_casts.push(SmartCast {
                            var_name: vn,
                            cast_type: NON_NULL_SMART_CAST.to_string(),
                            scope_span: body_span,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    fn collect_negative_type_checks(&mut self, node: Node, target_span: TextSpan) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        match node.kind() {
            "check_expression" => {
                if let Some((vn, ct, true)) = self.extract_check_expr(node) {
                    self.smart_casts.push(SmartCast {
                        var_name: vn,
                        cast_type: ct,
                        scope_span: target_span,
                    });
                }
            }
            "parenthesized_expression" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if is_code_node(ch) {
                        self.collect_negative_type_checks(ch, target_span);
                    }
                }
            }
            "equality_expression" => {
                // `if (x == null) return` / `else`: when the condition is false, `x` is non-null.
                // (`x != null` being false means `x` is null - no non-null narrowing.)
                if let Some((vn, is_eq_null)) = self.extract_null_check(node) {
                    if is_eq_null {
                        self.smart_casts.push(SmartCast {
                            var_name: vn,
                            cast_type: NON_NULL_SMART_CAST.to_string(),
                            scope_span: target_span,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    /// Recognize a bare `x == null` / `x != null` (either operand order).
    /// Returns `(name, is_eq_null)` only for a plain identifier compared against the `null`
    /// literal, so `holder.state != null` (a member chain) is never mis-narrowed.
    fn extract_null_check(&self, node: Node) -> Option<(String, bool)> {
        let ops = self.code_children(node);
        if ops.len() != 2 {
            return None;
        }
        if !ops.iter().any(|n| n.kind() == "null_literal") {
            return None;
        }
        let ident = ops.iter().find(|n| n.kind() == "simple_identifier")?;
        match self.binary_operator_text(node)?.as_str() {
            "==" => Some((self.text(*ident).to_string(), true)),
            "!=" => Some((self.text(*ident).to_string(), false)),
            _ => None,
        }
    }

    fn extract_check_expr(&self, node: Node) -> Option<(String, String, bool)> {
        let mut is_negated = false;
        let mut var_name = None;
        let mut cast_type = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "simple_identifier" if var_name.is_none() => {
                    var_name = Some(self.text(ch).to_string());
                }
                "user_type" | "nullable_type" | "not_nullable_type" if cast_type.is_none() => {
                    cast_type = Some(clean_type_text(self.text(ch)));
                }
                "type_test" => {
                    if self.text(ch).trim_start().starts_with("!is") {
                        is_negated = true;
                    }
                    let mut tc = ch.walk();
                    for t in ch.children(&mut tc) {
                        if matches!(
                            t.kind(),
                            "user_type" | "nullable_type" | "not_nullable_type"
                        ) && cast_type.is_none()
                        {
                            cast_type = Some(clean_type_text(self.text(t)));
                        }
                    }
                }
                "!is" | "!" => is_negated = true,
                _ => {
                    let t = self.text(ch).trim();
                    if t == "!is" || t.starts_with("!is") {
                        is_negated = true;
                    }
                }
            }
        }
        Some((var_name?, cast_type?, is_negated))
    }

    fn handle_catch_block(&mut self, node: Node, enclosing: Option<u32>) {
        let scope_span = self.span(node);
        let mut var_node = None;
        let mut var_type = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "simple_identifier" if var_node.is_none() => var_node = Some(ch),
                "user_type" | "nullable_type" | "not_nullable_type" if var_type.is_none() => {
                    var_type = Some(clean_type_text(self.text(ch)));
                }
                _ => {}
            }
        }
        if let Some(vn) = var_node {
            let vname = self.text(vn).to_string();
            let vspan = self.span(vn);
            self.locals.push(LocalBinding {
                name: vname.clone(),
                decl_span: vspan,
                scope_span,
                visible_from_byte: vspan.end_byte,
                declared_type: var_type,
                init_hint: None,
                is_param: true,
                is_implicit: false,
                is_mutable: false,
                allowed_spans: Vec::new(),
            });
            self.occurrences.push(IdentOccurrence {
                name: (vname).into(),
                span: vspan,
                kind: OccKind::DeclName,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: enclosing,
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            });
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if Some(ch.id()) == var_node.map(|n| n.id()) {
                continue;
            }
            self.walk_node(ch, enclosing);
        }
    }

    fn handle_setter(&mut self, node: Node, enclosing: Option<u32>, prop_type: Option<&str>) {
        let scope_span = self.span(node);
        self.register_accessor_field(node, prop_type);
        let mut param_node = None;
        let mut param_type = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "parameter_with_optional_type" {
                let mut pc = ch.walk();
                for sub in ch.children(&mut pc) {
                    match sub.kind() {
                        "simple_identifier" if param_node.is_none() => param_node = Some(sub),
                        "user_type" | "nullable_type" | "function_type" | "not_nullable_type"
                        | "parenthesized_type"
                            if param_type.is_none() =>
                        {
                            param_type = Some(self.declared_type_text(sub));
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Some(pn) = param_node {
            let pname = self.text(pn).to_string();
            let pspan = self.span(pn);
            self.locals.push(LocalBinding {
                name: pname.clone(),
                decl_span: pspan,
                scope_span,
                visible_from_byte: pspan.end_byte,
                // Never fall back to the enclosing declaration's return type: an untyped
                // setter parameter belongs to the property (the resolver infers it from there).
                declared_type: param_type.or_else(|| prop_type.map(str::to_string)),
                init_hint: None,
                is_param: true,
                is_implicit: false,
                is_mutable: false,
                allowed_spans: Vec::new(),
            });
            self.occurrences.push(IdentOccurrence {
                name: (pname).into(),
                span: pspan,
                kind: OccKind::DeclName,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: enclosing,
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            });
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "parameter_with_optional_type" {
                let mut pc = ch.walk();
                for sub in ch.children(&mut pc) {
                    if sub.kind() != "simple_identifier" {
                        self.walk_node(sub, enclosing);
                    }
                }
            } else {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn handle_infix_expr(&mut self, node: Node, enclosing: Option<u32>) {
        let mut named = Vec::new();
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if is_code_node(ch) {
                named.push(ch);
            }
        }
        if named.len() == 3 && named[1].kind() == "simple_identifier" {
            let lhs = named[0];
            let op = named[1];
            let rhs = named[2];
            let chain = self.extract_chain_segments(lhs).unwrap_or_default();
            let hint = self.infer_arg_hint(rhs);
            self.walk_node(lhs, enclosing);
            let span = self.span(op);
            self.occurrences.push(IdentOccurrence {
                name: (self.text(op).to_string()).into(),
                span,
                kind: OccKind::MemberCall,
                qualifier_chain: (chain).into(),
                enclosing_decl: enclosing,
                arg_count: Some(1),
                callee_hint: None,
                qualifier_segment: false,
            });
            self.record_call_arg_hints(span, Some(&[hint]));
            self.walk_node(rhs, enclosing);
            return;
        }
        for ch in named {
            self.walk_node(ch, enclosing);
        }
    }

    fn handle_directly_assignable(&mut self, node: Node, enclosing: Option<u32>) {
        let mut has_nav_suffix = false;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "navigation_suffix" {
                has_nav_suffix = true;
                break;
            }
        }
        if has_nav_suffix {
            self.handle_nav_expr(node, enclosing, None, None);
        } else {
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn handle_callable_ref(&mut self, node: Node, enclosing: Option<u32>) {
        // `receiver::member` or `::topLevelFun`
        let mut lhs = None;
        let mut rhs = None;
        let mut seen_colons = false;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "::" {
                seen_colons = true;
            } else if !seen_colons && is_code_node(ch) {
                lhs = Some(ch);
            } else if seen_colons && is_code_node(ch) {
                rhs = Some(ch);
            }
        }
        let chain = lhs
            .and_then(|l| self.extract_chain_segments(l))
            .unwrap_or_default();
        if let Some(l) = lhs {
            if l.kind() == "type_identifier" {
                let name = self.text(l).to_string();
                if !name.is_empty() {
                    self.occurrences.push(IdentOccurrence {
                        name: name.into(),
                        span: self.span(l),
                        kind: OccKind::SimpleRef,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                }
            } else {
                self.walk_node(l, enclosing);
            }
        }
        if let Some(r) = rhs {
            let name = self.text(r).to_string();
            if !name.is_empty() && name != "class" {
                self.occurrences.push(IdentOccurrence {
                    name: name.into(),
                    span: self.span(r),
                    kind: OccKind::CallableRef,
                    qualifier_chain: (chain).into(),
                    enclosing_decl: enclosing,
                    arg_count: None,
                    callee_hint: None,
                    qualifier_segment: false,
                });
            }
        }
    }

    fn handle_call_expr(&mut self, node: Node, enclosing: Option<u32>) {
        let mut callee = None;
        let mut suffix = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "call_suffix" {
                suffix = Some(ch);
            } else if callee.is_none() && is_code_node(ch) {
                callee = Some(ch);
            }
        }

        let arg_count = suffix.map(|s| self.count_call_args(s));
        let arg_hints = suffix.map(|s| self.infer_call_arg_hints(s));
        let callee_chain = callee.and_then(|cn| self.extract_chain_segments(cn));
        let callee_name = callee_chain
            .as_ref()
            .and_then(|v| v.last().map(|s| s.trim_end_matches("()").to_string()));

        if let Some(cn) = callee {
            match cn.kind() {
                "simple_identifier" => {
                    let name = self.text(cn).to_string();
                    let span = self.span(cn);
                    self.occurrences.push(IdentOccurrence {
                        name: name.into(),
                        span,
                        kind: OccKind::Call,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                    self.record_call_arg_hints(span, arg_hints.as_deref());
                }
                "navigation_expression" => {
                    self.handle_nav_expr(cn, enclosing, arg_count, arg_hints.as_deref());
                }
                _ => self.walk_node(cn, enclosing),
            }
        }

        if let Some(suf) = suffix {
            self.walk_call_suffix(
                suf,
                enclosing,
                callee_name.as_deref(),
                callee_chain.as_deref(),
                arg_count,
                arg_hints.as_deref().unwrap_or(&[]),
            );
            if let (Some(cn), Some(chain)) = (callee, callee_chain.as_deref()) {
                self.record_safe_call_lambda_narrowing(cn, suf, chain);
            }
        }
    }

    /// `x?.let { it ... }` / `x?.also { it ... }`: a safe call `?.` unwraps the receiver, so the
    /// lambda's single parameter is provably non-null inside the lambda body. Recorded as a
    /// null-narrowing `SmartCast` on that parameter (never a synthetic `LocalBinding`).
    /// Anything we cannot prove (declared parameter type, multiple parameters, other safe-call
    /// functions whose lambda parameter is not the receiver, e.g. `x?.forEach { it }`) is left
    /// alone.
    fn record_safe_call_lambda_narrowing(
        &mut self,
        callee: Node,
        suffix: Node,
        callee_chain: &[String],
    ) {
        let Some(name) = callee_chain.last() else {
            return;
        };
        if (name != "let" && name != "also") || !self.has_safe_call_to(callee, name) {
            return;
        }
        let mut lambda = None;
        let mut c = suffix.walk();
        for ch in suffix.children(&mut c) {
            match ch.kind() {
                "lambda_literal" => lambda = Some(ch),
                "annotated_lambda" => {
                    let mut ac = ch.walk();
                    for sub in ch.children(&mut ac) {
                        if sub.kind() == "lambda_literal" {
                            lambda = Some(sub);
                        }
                    }
                }
                _ => {}
            }
        }
        let Some(lambda) = lambda else {
            return;
        };
        let mut params: Vec<(String, bool)> = Vec::new();
        let mut body = None;
        let mut lc = lambda.walk();
        for ch in lambda.children(&mut lc) {
            match ch.kind() {
                "lambda_parameters" => {
                    let mut pc = ch.walk();
                    for p in ch.children(&mut pc) {
                        match p.kind() {
                            "variable_declaration" => {
                                if let Some((vn, vt)) = self.extract_var_decl(p) {
                                    params.push((self.text(vn).to_string(), vt.is_some()));
                                }
                            }
                            "multi_variable_declaration" => return,
                            _ => {}
                        }
                    }
                }
                "statements" => body = Some(ch),
                _ => {}
            }
        }
        let Some(body) = body else {
            return;
        };
        let scope_span = self.span(body);
        let narrowed = if params.is_empty() {
            // Implicit `it` (`handle_lambda` binds it because the callee chain is known).
            Some("it".to_string())
        } else if params.len() == 1 && !params[0].1 {
            Some(params[0].0.clone())
        } else {
            None
        };
        if let Some(var_name) = narrowed {
            self.smart_casts.push(SmartCast {
                var_name,
                cast_type: NON_NULL_SMART_CAST.to_string(),
                scope_span,
            });
        }
    }

    /// True when `name` is reached through a safe call (`?.name`) somewhere in `callee`.
    fn has_safe_call_to(&self, callee: Node, name: &str) -> bool {
        let mut stack = vec![callee];
        while let Some(node) = stack.pop() {
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                match ch.kind() {
                    "navigation_expression" => stack.push(ch),
                    "navigation_suffix" => {
                        let mut ident = None;
                        let mut safe = false;
                        let mut sc = ch.walk();
                        for sub in ch.children(&mut sc) {
                            match sub.kind() {
                                "simple_identifier" => ident = Some(self.text(sub)),
                                "?." => safe = true,
                                _ => {}
                            }
                        }
                        if safe && ident == Some(name) {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
        }
        false
    }

    fn walk_call_suffix(
        &mut self,
        suffix: Node,
        enclosing: Option<u32>,
        callee_name: Option<&str>,
        callee_chain: Option<&[String]>,
        arg_count: Option<u16>,
        arg_hints: &[ArgTypeHint],
    ) {
        let mut c = suffix.walk();
        for ch in suffix.children(&mut c) {
            match ch.kind() {
                "value_arguments" => {
                    let callee_qual: &[String] = callee_chain
                        .filter(|cc| cc.len() > 1)
                        .map(|cc| &cc[..cc.len() - 1])
                        .unwrap_or(&[]);
                    let mut ac = ch.walk();
                    let mut arg_index = 0usize;
                    for arg in ch.children(&mut ac) {
                        if arg.kind() == "value_argument" {
                            self.walk_value_argument(
                                arg,
                                enclosing,
                                callee_name,
                                callee_qual,
                                callee_chain,
                                arg_count,
                                arg_index,
                                arg_hints,
                            );
                            arg_index += 1;
                        }
                    }
                }
                "annotated_lambda" => {
                    let mut lc = ch.walk();
                    for sub in ch.children(&mut lc) {
                        if sub.kind() == "lambda_literal" {
                            self.handle_lambda(sub, enclosing, callee_chain, None, None);
                        } else {
                            self.walk_node(sub, enclosing);
                        }
                    }
                }
                "lambda_literal" => self.handle_lambda(ch, enclosing, callee_chain, None, None),
                _ => self.walk_node(ch, enclosing),
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_value_argument(
        &mut self,
        arg: Node,
        enclosing: Option<u32>,
        callee_name: Option<&str>,
        callee_qual: &[String],
        callee_chain: Option<&[String]>,
        arg_count: Option<u16>,
        arg_index: usize,
        arg_hints: &[ArgTypeHint],
    ) {
        // Check for named argument: `simple_identifier = expr`
        let mut children = Vec::new();
        let mut c = arg.walk();
        for ch in arg.children(&mut c) {
            children.push(ch);
        }
        let has_eq = children.iter().any(|ch| ch.kind() == "=");
        let mut skipped_label = false;
        let mut arg_name: Option<&str> = None;
        for ch in children {
            if has_eq && !skipped_label && ch.kind() == "simple_identifier" {
                skipped_label = true;
                arg_name = Some(self.text(ch));
                let span = self.span(ch);
                self.occurrences.push(IdentOccurrence {
                    name: (self.text(ch).to_string()).into(),
                    span,
                    kind: OccKind::NamedArg,
                    qualifier_chain: (callee_qual.to_vec()).into(),
                    enclosing_decl: enclosing,
                    arg_count,
                    callee_hint: callee_name.map(|s| s.into()),
                    qualifier_segment: false,
                });
                // The named-argument occurrence stands in for the callee during named-arg
                // resolution, so it carries the call's argument hints under its own span (#369).
                self.record_call_arg_hints(span, Some(arg_hints));
            } else if ch.kind() == "lambda_literal" {
                // Lambdas passed as regular (positional or named) arguments still bind implicit `it` (#67)
                self.handle_lambda(ch, enclosing, callee_chain, Some(arg_index), arg_name);
            } else if ch.kind() == "annotated_lambda" {
                let mut lc = ch.walk();
                for sub in ch.children(&mut lc) {
                    if sub.kind() == "lambda_literal" {
                        self.handle_lambda(
                            sub,
                            enclosing,
                            callee_chain,
                            Some(arg_index),
                            arg_name,
                        );
                    } else {
                        self.walk_node(sub, enclosing);
                    }
                }
            } else {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn handle_anonymous_function(&mut self, node: Node, enclosing: Option<u32>) {
        let scope_span = self.span(node);
        let mut params = Vec::new();
        let mut receiver_nodes: Vec<Node> = Vec::new();
        let mut seen_params = false;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "function_value_parameters" => {
                    seen_params = true;
                    self.extract_fn_params(ch, &mut params);
                }
                "type_identifier" | "user_type" | "nullable_type" | "not_nullable_type"
                | "parenthesized_type" | "function_type" | "type_arguments"
                    if !seen_params =>
                {
                    receiver_nodes.push(ch);
                }
                _ => {}
            }
        }

        // `fun Foo.() { ... }`: the receiver before the parameters is an extension receiver.
        // Emit its type occurrence and register the implicit dispatch scope (mirrors
        // `register_lambda_receiver`, so `length` inside `fun String.() {}` sees String).
        if !receiver_nodes.is_empty() {
            let start = receiver_nodes[0].start_byte();
            let end = receiver_nodes
                .iter()
                .map(|n| n.end_byte())
                .max()
                .unwrap_or(start);
            let recv_text = std::str::from_utf8(&self.bytes[start..end])
                .map(clean_type_text)
                .unwrap_or_default();
            if !recv_text.is_empty() {
                self.register_lambda_receiver(node, &recv_text);
            }
            let mut prefix: Vec<String> = Vec::new();
            let mut seen_type_segment = false;
            for rn in &receiver_nodes {
                match rn.kind() {
                    "type_identifier" => {
                        let name = self.text(*rn).to_string();
                        let is_type_like = name.chars().next().is_some_and(|c| c.is_uppercase());
                        let qualifier_segment = !seen_type_segment && !is_type_like;
                        if is_type_like {
                            seen_type_segment = true;
                        }
                        self.occurrences.push(IdentOccurrence {
                            name: name.clone().into(),
                            span: self.span(*rn),
                            kind: OccKind::TypeRef,
                            qualifier_chain: prefix.clone().into(),
                            enclosing_decl: enclosing,
                            arg_count: None,
                            callee_hint: None,
                            qualifier_segment,
                        });
                        prefix.push(name);
                    }
                    "user_type" => self.handle_user_type(*rn, enclosing, OccKind::TypeRef),
                    _ => self.walk_node(*rn, enclosing),
                }
            }
        }

        // `fun(x: Int): Int { ... }` binds `x` exactly like a named function parameter, but
        // scoped to the anonymous function expression itself (#392).
        for p in &params {
            self.locals.push(LocalBinding {
                name: p.name.clone(),
                decl_span: p.span,
                scope_span,
                visible_from_byte: p.span.end_byte,
                declared_type: p.type_ref.clone(),
                init_hint: None,
                is_param: true,
                is_implicit: false,
                is_mutable: false,
                allowed_spans: Vec::new(),
            });
            self.occurrences.push(IdentOccurrence {
                name: (p.name.clone()).into(),
                span: p.span,
                kind: OccKind::DeclName,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: enclosing,
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            });
        }

        // Parameter types/default values, the optional return type and the body.
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if receiver_nodes.iter().any(|r| r.id() == ch.id()) {
                continue;
            }
            match ch.kind() {
                "function_value_parameters" => self.walk_fn_params_refs(ch, enclosing),
                _ if is_code_node(ch) => self.walk_node(ch, enclosing),
                _ => {}
            }
        }
    }

    fn handle_lambda(
        &mut self,
        node: Node,
        enclosing: Option<u32>,
        callee_chain: Option<&[String]>,
        arg_index: Option<usize>,
        arg_name: Option<&str>,
    ) {
        let scope_span = self.span(node);
        let mut has_param_list = false;
        let mut has_arrow = false;
        let mut param_count = 0usize;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            // `{ -> ... }` carries the arrow token but NO `lambda_parameters` node: its
            // explicit parameter list is empty, so `it` must not be bound (#547).
            if ch.kind() == "->" {
                has_arrow = true;
            }
            if ch.kind() == "lambda_parameters" {
                has_param_list = true;
                let mut pc = ch.walk();
                let mut pidx = 0usize;
                for p in ch.children(&mut pc) {
                    if p.kind() == "variable_declaration" {
                        if let Some((vn, vt)) = self.extract_var_decl(p) {
                            let vname = self.text(vn).to_string();
                            let vspan = self.span(vn);
                            self.locals.push(LocalBinding {
                                name: vname.clone(),
                                decl_span: vspan,
                                scope_span,
                                visible_from_byte: vspan.end_byte,
                                declared_type: vt,
                                init_hint: callee_chain.map(|cc| InitExprHint::LambdaParam {
                                    callee_chain: cc.to_vec(),
                                    param_index: pidx,
                                    arg_index,
                                    arg_name: arg_name.map(|n| n.into()),
                                }),
                                is_param: true,
                                is_implicit: false,
                                is_mutable: false,
                                allowed_spans: Vec::new(),
                            });
                            self.occurrences.push(IdentOccurrence {
                                name: (vname).into(),
                                span: vspan,
                                kind: OccKind::DeclName,
                                qualifier_chain: Vec::new().into(),
                                enclosing_decl: enclosing,
                                arg_count: None,
                                callee_hint: None,
                                qualifier_segment: false,
                            });
                            pidx += 1;
                        }
                    } else if p.kind() == "multi_variable_declaration" {
                        let mut mc = p.walk();
                        let mut comp_idx = 0usize;
                        for sub in p.children(&mut mc) {
                            if sub.kind() == "variable_declaration" {
                                if let Some((vn, vt)) = self.extract_var_decl(sub) {
                                    let vname = self.text(vn).to_string();
                                    let vspan = self.span(vn);
                                    // A destructuring parameter is ONE lambda parameter: every
                                    // component shares `param_index` and indexes its own
                                    // `component{N}()` position (#484).
                                    self.locals.push(LocalBinding {
                                        name: vname.clone(),
                                        decl_span: vspan,
                                        scope_span,
                                        visible_from_byte: vspan.end_byte,
                                        declared_type: vt,
                                        init_hint: callee_chain.map(|cc| {
                                            InitExprHint::DestructuredComponent {
                                                inner: Box::new(InitExprHint::LambdaParam {
                                                    callee_chain: cc.to_vec(),
                                                    param_index: pidx,
                                                    arg_index,
                                                    arg_name: arg_name.map(|n| n.into()),
                                                }),
                                                index: comp_idx,
                                            }
                                        }),
                                        is_param: true,
                                        is_implicit: false,
                                        is_mutable: false,
                                        allowed_spans: Vec::new(),
                                    });
                                    self.occurrences.push(IdentOccurrence {
                                        name: (vname).into(),
                                        span: vspan,
                                        kind: OccKind::DeclName,
                                        qualifier_chain: Vec::new().into(),
                                        enclosing_decl: enclosing,
                                        arg_count: None,
                                        callee_hint: None,
                                        qualifier_segment: false,
                                    });
                                    comp_idx += 1;
                                }
                            }
                        }
                        pidx += 1;
                    }
                }
                param_count = pidx;
            }
        }
        let explicit_params = has_param_list || has_arrow;

        // Register implicit `it` parameter when no explicit lambda parameters are given
        if !explicit_params {
            if let Some(cc) = callee_chain {
                self.locals.push(LocalBinding {
                    name: "it".to_string(),
                    decl_span: scope_span,
                    scope_span,
                    visible_from_byte: scope_span.start_byte,
                    declared_type: None,
                    init_hint: Some(InitExprHint::LambdaParam {
                        callee_chain: cc.to_vec(),
                        param_index: 0,
                        arg_index,
                        arg_name: arg_name.map(|n| n.into()),
                    }),
                    is_param: true,
                    is_implicit: true,
                    is_mutable: false,
                    allowed_spans: Vec::new(),
                });
            }
        } else if param_count == 0 {
            // An explicit-but-empty parameter list still introduces the lambda's receiver
            // scope (`buildString { -> append("x") }`). Register a scope-only, never
            // referenceable marker so `enclosing_lambda_receiver_types` can see it (#547).
            if let Some(cc) = callee_chain {
                let already_marked = self
                    .locals
                    .iter()
                    .any(|l| l.name == "$lambda_receiver" && l.scope_span == scope_span);
                if !already_marked {
                    self.locals.push(LocalBinding {
                        name: "$lambda_receiver".to_string(),
                        decl_span: scope_span,
                        scope_span,
                        visible_from_byte: scope_span.start_byte,
                        declared_type: None,
                        init_hint: Some(InitExprHint::LambdaParam {
                            callee_chain: cc.to_vec(),
                            param_index: 0,
                            arg_index,
                            arg_name: arg_name.map(|n| n.into()),
                        }),
                        is_param: true,
                        is_implicit: true,
                        is_mutable: false,
                        allowed_spans: Vec::new(),
                    });
                }
            }
        }

        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "lambda_parameters" {
                let mut pc = ch.walk();
                for p in ch.children(&mut pc) {
                    match p.kind() {
                        "variable_declaration" | "multi_variable_declaration" => {
                            self.walk_var_decl_types(p, enclosing);
                        }
                        // `{ (k, v): Map.Entry<K, V> -> }`: the annotation is a sibling of the
                        // destructuring declaration, not one of its children (#478).
                        "user_type" | "nullable_type" | "function_type" | "not_nullable_type"
                        | "parenthesized_type" => self.walk_node(p, enclosing),
                        _ => {}
                    }
                }
            } else {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn handle_nav_expr(
        &mut self,
        node: Node,
        enclosing: Option<u32>,
        call_arg_count: Option<u16>,
        call_arg_hints: Option<&[ArgTypeHint]>,
    ) {
        // Flatten both left-nested navigation_expression chains AND flat sequences of navigation_suffixes
        // (including `::class`, qualified callable refs `a.b::c`, and `type_arguments` like `List<String>::class`!).
        let mut lhs = None;
        struct NavSuffix<'a> {
            ident: Option<Node<'a>>,
            is_callable_ref: bool,
            is_class_ref: bool,
            type_args: Vec<Node<'a>>,
        }
        // `indexing_suffix` participates in source order: `a.b[i].c` is `a.b` -> index -> `.c`,
        // and the receiver of `.c` is the element type, not `a.b` (#408).
        enum NavPart<'a> {
            Suffix(NavSuffix<'a>),
            Index(Node<'a>),
        }
        let mut parts: Vec<NavPart> = Vec::new();
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "navigation_suffix" {
                let mut ident = None;
                let mut is_callable_ref = false;
                let mut is_class_ref = false;
                let mut type_args = Vec::new();
                let mut sc = ch.walk();
                for sub in ch.children(&mut sc) {
                    match sub.kind() {
                        "::" => is_callable_ref = true,
                        "class" => is_class_ref = true,
                        "simple_identifier" => ident = Some(sub),
                        "type_arguments" => type_args.push(sub),
                        _ => {
                            if self.text(sub).trim() == "::" {
                                is_callable_ref = true;
                            } else if self.text(sub).trim() == "class" {
                                is_class_ref = true;
                            }
                        }
                    }
                }
                parts.push(NavPart::Suffix(NavSuffix {
                    ident,
                    is_callable_ref,
                    is_class_ref,
                    type_args,
                }));
            } else if ch.kind() == "indexing_suffix" {
                parts.push(NavPart::Index(ch));
            } else if ch.kind() == "type_arguments" {
                self.walk_node(ch, enclosing);
            } else if lhs.is_none() && is_code_node(ch) {
                lhs = Some(ch);
            }
        }

        let mut qual_chain = lhs
            .and_then(|l| self.extract_chain_segments(l))
            .unwrap_or_default();

        if let Some(l) = lhs {
            if l.kind() == "type_identifier" {
                let name = self.text(l).to_string();
                if !name.is_empty() {
                    self.occurrences.push(IdentOccurrence {
                        name: name.into(),
                        span: self.span(l),
                        kind: OccKind::SimpleRef,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                }
            } else {
                self.walk_node(l, enclosing);
            }
        }

        let last_suffix_idx = parts
            .iter()
            .rposition(|p| matches!(p, NavPart::Suffix(_)));
        for (i, part) in parts.into_iter().enumerate() {
            let suf = match part {
                NavPart::Index(index) => {
                    // Walk the whole suffix so the index expression (and any nested call or
                    // identifier) is emitted exactly once, then model the result as `get`.
                    self.walk_node(index, enclosing);
                    qual_chain.push("get".to_string());
                    continue;
                }
                NavPart::Suffix(suf) => suf,
            };
            for ta in suf.type_args {
                self.walk_node(ta, enclosing);
            }
            if suf.is_class_ref {
                qual_chain = vec!["KClass()".to_string()];
                continue;
            }
            let Some(si) = suf.ident else { continue };
            let name = self.text(si).to_string();
            let is_last = Some(i) == last_suffix_idx;
            let argc = if is_last && !suf.is_callable_ref {
                call_arg_count
            } else {
                None
            };
            let kind = if suf.is_callable_ref {
                OccKind::CallableRef
            } else if argc.is_some() {
                OccKind::MemberCall
            } else {
                OccKind::MemberAccess
            };
            let span = self.span(si);
            self.occurrences.push(IdentOccurrence {
                name: (name.clone()).into(),
                span,
                kind,
                qualifier_chain: (qual_chain.clone()).into(),
                enclosing_decl: enclosing,
                arg_count: argc,
                callee_hint: None,
                qualifier_segment: false,
            });
            if argc.is_some() {
                self.record_call_arg_hints(span, call_arg_hints);
            }
            qual_chain.push(name);
        }

    }

    fn handle_user_type(&mut self, node: Node, enclosing: Option<u32>, kind: OccKind) {
        let mut segs: Vec<Node> = Vec::new();
        let mut type_args: Vec<Node> = Vec::new();
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "simple_user_type" => {
                    let mut sc = ch.walk();
                    for sub in ch.children(&mut sc) {
                        if sub.kind() == "type_identifier" || sub.kind() == "simple_identifier" {
                            segs.push(sub);
                        } else if sub.kind() == "type_arguments" {
                            type_args.push(sub);
                        }
                    }
                }
                "type_identifier" | "simple_identifier" => segs.push(ch),
                "type_arguments" => type_args.push(ch),
                _ => {}
            }
        }

        let mut prefix = Vec::new();
        let last_idx = segs.len().saturating_sub(1);
        let mut seen_type_segment = false;
        for (i, seg) in segs.into_iter().enumerate() {
            let name = self.text(seg).to_string();
            // For qualified annotations `@com.ex.MyAnn`, only mark the final segment as AnnotationRef!
            let seg_kind = if kind == OccKind::AnnotationRef && i < last_idx {
                OccKind::TypeRef
            } else {
                kind
            };
            // #234: leading lowercase segments of `com.probe.Dog` are package qualifiers, not
            // type references. Keep them as `TypeRef` (so resolution and sampling are unchanged)
            // but mark them unscored. Mirrors the import extractor's type-like rule.
            let is_type_like = name.chars().next().is_some_and(|c| c.is_uppercase());
            let qualifier_segment = i < last_idx && !seen_type_segment && !is_type_like;
            if is_type_like {
                seen_type_segment = true;
            }
            self.occurrences.push(IdentOccurrence {
                name: (name.clone()).into(),
                span: self.span(seg),
                kind: seg_kind,
                qualifier_chain: (prefix.clone()).into(),
                enclosing_decl: enclosing,
                arg_count: None,
                callee_hint: None,
                qualifier_segment,
            });
            prefix.push(name);
        }

        for ta in type_args {
            self.walk_node(ta, enclosing);
        }
    }

    fn handle_annotation(&mut self, node: Node, enclosing: Option<u32>) {
        // Record `@JvmName(...)` while parsing: it pins a JVM accessor name that rename cannot
        // rewrite, and the literal is only reliably available from the buffer being parsed.
        let raw = self.text(node);
        for name in jvm_name_literals(raw) {
            let span = self.span(node);
            if !self
                .jvm_name_annotations
                .iter()
                .any(|(s, n, _)| *s == span && n == &name)
            {
                self.jvm_name_annotations.push((span, name, enclosing));
            }
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "user_type" => self.handle_user_type(ch, enclosing, OccKind::AnnotationRef),
                "constructor_invocation" => {
                    self.walk_constructor_invocation(ch, enclosing, OccKind::AnnotationRef);
                }
                _ => self.walk_node(ch, enclosing),
            }
        }
    }

    fn walk_modifiers_annotations(
        &mut self,
        modifiers: Node,
        enclosing: Option<u32>,
        owner_span: TextSpan,
    ) {
        let mut c = modifiers.walk();
        for ch in modifiers.children(&mut c) {
            if ch.kind() == "annotation" {
                self.handle_annotation(ch, enclosing);
            } else if ch.kind().starts_with("context_") {
                self.extract_context_params(ch, enclosing, owner_span);
            }
        }
    }

    /// Extract Kotlin 2.2 `context(name: Type, _: Type)` parameters and legacy `context(Type)` receivers (#13).
    fn extract_context_params(&mut self, node: Node, enclosing: Option<u32>, owner_span: TextSpan) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "parameter" | "class_parameter" => {
                    let mut pname_node = None;
                    let mut ptype = None;
                    let mut pc = ch.walk();
                    for sub in ch.children(&mut pc) {
                        match sub.kind() {
                            "simple_identifier" if pname_node.is_none() => pname_node = Some(sub),
                            "user_type" | "nullable_type" | "function_type" | "type_reference"
                            | "not_nullable_type" => {
                                if ptype.is_none() {
                                    ptype = Some(clean_type_text(self.text(sub)));
                                }
                                self.walk_node(sub, enclosing);
                            }
                            "annotation" => self.handle_annotation(sub, enclosing),
                            "modifiers" => {
                                self.walk_modifiers_annotations(sub, enclosing, owner_span)
                            }
                            _ => self.walk_node(sub, enclosing),
                        }
                    }
                    if let Some(pn) = pname_node {
                        let name = self.text(pn).to_string();
                        if let Some(ty) = ptype.as_ref() {
                            self.record_context_receiver(enclosing, ty.clone());
                        }
                        if !name.is_empty() && name != "_" {
                            let pspan = self.span(pn);
                            self.occurrences.push(IdentOccurrence {
                                name: (name.clone()).into(),
                                span: pspan,
                                kind: OccKind::DeclName,
                                qualifier_chain: Vec::new().into(),
                                enclosing_decl: enclosing,
                                arg_count: None,
                                callee_hint: None,
                                qualifier_segment: false,
                            });
                            self.locals.push(LocalBinding {
                                name,
                                decl_span: pspan,
                                scope_span: owner_span,
                                visible_from_byte: pspan.end_byte,
                                declared_type: ptype,
                                init_hint: None,
                                is_param: true,
                                is_implicit: false,
                                is_mutable: false,
                                allowed_spans: Vec::new(),
                            });
                        }
                    }
                }
                "user_type" | "nullable_type" | "function_type" | "type_reference"
                | "not_nullable_type" => {
                    // Legacy `context(MyScope)` bare receiver type
                    self.record_context_receiver(enclosing, clean_type_text(self.text(ch)));
                    self.walk_node(ch, enclosing);
                }
                "annotation" => self.handle_annotation(ch, enclosing),
                _ => {
                    if ch.named_child_count() > 0 {
                        self.extract_context_params(ch, enclosing, owner_span);
                    }
                }
            }
        }
    }

    /// Record one explicit `context(...)` receiver type on its owning declaration, keeping
    /// source order and dropping duplicates (#486).
    fn record_context_receiver(&mut self, enclosing: Option<u32>, ty: String) {
        let ty = ty.trim().to_string();
        if ty.is_empty() {
            return;
        }
        let Some(idx) = enclosing else {
            return;
        };
        let Some(decl) = self.decls.get_mut(idx as usize) else {
            return;
        };
        if !decl.context_receivers.iter().any(|t| t == &ty) {
            decl.context_receivers.push(ty);
        }
    }

    fn walk_type_params_bounds(&mut self, node: Node, enclosing: Option<u32>) {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "type_parameter" | "type_constraint" => {
                    let is_decl = ch.kind() == "type_parameter";
                    let occ_start = self.occurrences.len();
                    let mut pc = ch.walk();
                    let mut seen_name = false;
                    for sub in ch.children(&mut pc) {
                        match sub.kind() {
                            "type_parameter_modifiers" | "modifiers" | "type_modifiers" => {
                                self.walk_modifiers_annotations(sub, enclosing, self.span(ch));
                            }
                            "annotation" => self.handle_annotation(sub, enclosing),
                            "type_identifier" | "simple_identifier" if !seen_name => {
                                seen_name = true;
                                self.occurrences.push(IdentOccurrence {
                                    name: (self.text(sub).to_string()).into(),
                                    span: self.span(sub),
                                    kind: if is_decl {
                                        OccKind::DeclName
                                    } else {
                                        OccKind::TypeRef
                                    },
                                    qualifier_chain: Vec::new().into(),
                                    enclosing_decl: enclosing,
                                    arg_count: None,
                                    callee_hint: None,
                                    qualifier_segment: false,
                                });
                            }
                            "user_type" | "nullable_type" | "function_type" | "not_nullable_type" => {
                                self.walk_node(sub, enclosing);
                            }
                            _ => {}
                        }
                    }
                    if !is_decl {
                        // `where T : Bound<Arg>` TypeRefs are bounds, not supertype arguments.
                        let spans: Vec<TextSpan> = self.occurrences[occ_start..]
                            .iter()
                            .filter(|o| o.kind == OccKind::TypeRef)
                            .map(|o| o.span)
                            .collect();
                        self.where_bound_spans.extend(spans);
                    }
                }
                _ => {}
            }
        }
    }

    fn walk_constructor_invocation(&mut self, node: Node, enclosing: Option<u32>, kind: OccKind) {
        let mut callee_chain: Vec<String> = Vec::new();
        let mut arg_count: Option<u16> = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "user_type" => {
                    let clean = strip_type_args(self.text(ch));
                    callee_chain = clean
                        .split('.')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                "value_arguments" => {
                    let mut count = 0u16;
                    let mut ac = ch.walk();
                    for a in ch.children(&mut ac) {
                        if a.kind() == "value_argument" {
                            count = count.saturating_add(1);
                        }
                    }
                    arg_count = Some(count);
                }
                _ => {}
            }
        }
        let callee_name = callee_chain.last().cloned();
        let callee_qual: &[String] = if callee_chain.len() > 1 {
            &callee_chain[..callee_chain.len() - 1]
        } else {
            &[]
        };

        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "user_type" => self.handle_user_type(ch, enclosing, kind),
                "value_arguments" => {
                    let hints = self.infer_value_arguments_hints(ch);
                    let mut ac = ch.walk();
                    let mut arg_index = 0usize;
                    for arg in ch.children(&mut ac) {
                        if arg.kind() == "value_argument" {
                            self.walk_value_argument(
                                arg,
                                enclosing,
                                callee_name.as_deref(),
                                callee_qual,
                                Some(callee_chain.as_slice()),
                                arg_count,
                                arg_index,
                                &hints,
                            );
                            arg_index += 1;
                        }
                    }
                }
                _ => self.walk_node(ch, enclosing),
            }
        }
    }

    fn walk_delegation_specifier(&mut self, node: Node, enclosing: Option<u32>) {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "user_type" => self.handle_user_type(ch, enclosing, OccKind::SupertypeRef),
                "constructor_invocation" => {
                    self.walk_constructor_invocation(ch, enclosing, OccKind::SupertypeRef);
                }
                _ => self.walk_node(ch, enclosing),
            }
        }
    }

    fn extract_delegation_type(&self, node: Node) -> Option<String> {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "user_type" => return Some(strip_type_args(self.text(ch))),
                "constructor_invocation" => {
                    let mut cc = ch.walk();
                    for sub in ch.children(&mut cc) {
                        if sub.kind() == "user_type" {
                            return Some(strip_type_args(self.text(sub)));
                        }
                    }
                }
                "explicit_delegation" => {
                    let mut ec = ch.walk();
                    for sub in ch.children(&mut ec) {
                        if sub.kind() == "user_type" {
                            return Some(strip_type_args(self.text(sub)));
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn extract_primary_ctor<'b>(
        &self,
        node: Node<'b>,
        params: &mut Vec<ParamSummary>,
        ctor_props: &mut Vec<(Node<'b>, String, Option<String>, Visibility, DeclModifiers)>,
    ) {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "class_parameter" {
                let (vis, mut pmods) = self.extract_modifiers(ch);
                let is_vararg = self.has_vararg_modifier(ch);
                let mut is_prop = false;
                let mut pname_node = None;
                let mut ptype = None;
                let mut has_default = false;

                let mut pc = ch.walk();
                for sub in ch.children(&mut pc) {
                    match sub.kind() {
                        "binding_pattern_kind" => {
                            is_prop = true;
                            if self.text(sub).trim() == "var" {
                                pmods.is_mutable = true;
                            }
                        }
                        "simple_identifier" if pname_node.is_none() => pname_node = Some(sub),
                        "user_type" | "nullable_type" | "function_type" | "not_nullable_type"
                        | "parenthesized_type"
                            if ptype.is_none() =>
                        {
                            ptype = Some(self.declared_type_text(sub));
                        }
                        "=" => has_default = true,
                        _ => {}
                    }
                }
                if let Some(pn) = pname_node {
                    let pname = self.text(pn).to_string();
                    params.push(ParamSummary {
                        name: pname.clone(),
                        type_ref: ptype.clone(),
                        has_default,
                        is_vararg,
                        span: self.span(pn),
                    });
                    if is_prop {
                        ctor_props.push((pn, pname, ptype, vis, pmods));
                    }
                }
            }
        }
    }

    fn walk_primary_ctor_refs(&mut self, node: Node, enclosing: Option<u32>) {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "modifiers" {
                // #44: annotations on the primary constructor itself, e.g. `class Foo @Inject constructor()`.
                self.walk_modifiers_annotations(ch, enclosing, self.span(node));
            } else if ch.kind() == "class_parameter" {
                let mut seen_eq = false;
                let mut pc = ch.walk();
                for sub in ch.children(&mut pc) {
                    match sub.kind() {
                        "modifiers" => {
                            self.walk_modifiers_annotations(sub, enclosing, self.span(ch))
                        }
                        "user_type" | "nullable_type" | "function_type" | "not_nullable_type"
                        | "parenthesized_type" => {
                            self.walk_node(sub, enclosing);
                        }
                        "=" => seen_eq = true,
                        _ if seen_eq => self.walk_node(sub, enclosing),
                        _ => {}
                    }
                }
            }
        }
    }

    fn extract_fn_params(&self, node: Node, params: &mut Vec<ParamSummary>) {
        let mut children = Vec::new();
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            children.push(ch);
        }
        let mut i = 0;
        while i < children.len() {
            let ch = children[i];
            if ch.kind() == "parameter" || ch.kind() == "function_value_parameter" {
                let mut pname_node = None;
                let mut ptype = None;
                let mut has_default = false;
                let mut is_vararg = self.has_vararg_modifier(ch);
                if !is_vararg && i > 0 && children[i - 1].kind() == "parameter_modifiers" {
                    is_vararg = self.has_vararg_modifier(children[i - 1]);
                }
                self.collect_param_fields(ch, &mut pname_node, &mut ptype, &mut has_default);
                // In brokk-tree-sitter-kotlin, default value sometimes sits as next sibling after `=`
                if i + 1 < children.len() && children[i + 1].kind() == "=" {
                    has_default = true;
                }
                if let Some(pn) = pname_node {
                    params.push(ParamSummary {
                        name: self.text(pn).to_string(),
                        type_ref: ptype,
                        has_default,
                        is_vararg,
                        span: self.span(pn),
                    });
                }
            }
            i += 1;
        }
    }

    fn has_vararg_modifier(&self, node: Node) -> bool {
        let Some(_depth) = CstDepthGuard::enter() else {
            return false;
        };
        match node.kind() {
            "parameter_modifier" => self.text(node).trim() == "vararg",
            "parameter_modifiers"
            | "modifiers"
            | "function_value_parameter"
            | "class_parameter"
            | "parameter" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() != "annotation" && self.has_vararg_modifier(ch) {
                        return true;
                    }
                }
                false
            }
            _ => false,
        }
    }

    fn collect_param_fields<'b>(
        &self,
        node: Node<'b>,
        pname_node: &mut Option<Node<'b>>,
        ptype: &mut Option<String>,
        has_default: &mut bool,
    ) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        let mut pc = node.walk();
        for sub in node.children(&mut pc) {
            match sub.kind() {
                "parameter" => self.collect_param_fields(sub, pname_node, ptype, has_default),
                "simple_identifier" if pname_node.is_none() => *pname_node = Some(sub),
                "user_type" | "nullable_type" | "function_type" | "not_nullable_type"
                | "parenthesized_type"
                    if ptype.is_none() =>
                {
                    *ptype = Some(self.declared_type_text(sub));
                }
                "=" => *has_default = true,
                _ => {}
            }
        }
    }

    fn walk_fn_params_refs(&mut self, node: Node, enclosing: Option<u32>) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "parameter" | "function_value_parameter" => {
                    let mut pc = ch.walk();
                    for sub in ch.children(&mut pc) {
                        match sub.kind() {
                            "simple_identifier" => {}
                            "parameter" => self.walk_fn_params_refs(sub, enclosing),
                            "modifiers" => {
                                self.walk_modifiers_annotations(sub, enclosing, self.span(ch))
                            }
                            _ => self.walk_node(sub, enclosing),
                        }
                    }
                }
                "simple_identifier" if node.kind() == "parameter" => {}
                "modifiers" if node.kind() == "parameter" => {
                    self.walk_modifiers_annotations(ch, enclosing, self.span(node));
                }
                _ => self.walk_node(ch, enclosing),
            }
        }
    }

    /// #505: a function type's parameter names (`(innerPadding: Int) -> Unit`) are type
    /// syntax, not references: skip them but keep walking parameter types, annotations,
    /// receivers and nested function types via the shared parameter walker.
    fn handle_function_type(&mut self, node: Node, enclosing: Option<u32>) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "function_type_parameters" => self.walk_fn_params_refs(ch, enclosing),
                _ => self.walk_node(ch, enclosing),
            }
        }
    }

    /// #505: `context(greeting: Int)` parameters have the same shape as function-type
    /// parameters, so their names must not be indexed either.
    fn handle_context_parameters(&mut self, node: Node, enclosing: Option<u32>) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "context_parameter" => self.walk_fn_params_refs(ch, enclosing),
                _ => self.walk_node(ch, enclosing),
            }
        }
    }

    /// Declared type text for a type node, unwrapping an outermost `parenthesized_type`
    /// (`val x: (Foo)` -> `Foo`) while leaving nested shapes intact.
    fn declared_type_text(&self, node: Node) -> String {
        let mut n = node;
        loop {
            if n.kind() != "parenthesized_type" {
                break;
            }
            let mut c = n.walk();
            let Some(inner) = n.children(&mut c).find(|ch| is_code_node(*ch)) else {
                break;
            };
            n = inner;
        }
        clean_type_text(self.text(n))
    }

    fn extract_var_decl<'b>(&self, node: Node<'b>) -> Option<(Node<'b>, Option<String>)> {
        let mut name_node = None;
        let mut ty = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "simple_identifier" if name_node.is_none() => name_node = Some(ch),
                "user_type" | "nullable_type" | "function_type" | "not_nullable_type"
                | "parenthesized_type"
                    if ty.is_none() =>
                {
                    ty = Some(self.declared_type_text(ch));
                }
                _ => {}
            }
        }
        name_node.map(|n| (n, ty))
    }

    fn walk_var_decl_types(&mut self, node: Node, enclosing: Option<u32>) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        // Name-based destructuring renames (`val (local = source) = expr`): the second
        // identifier is a reference to the source property, not a declaration (#479).
        if node.kind() == "variable_declaration" {
            let mut seen_name = false;
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if ch.kind() != "simple_identifier" {
                    continue;
                }
                if seen_name {
                    self.occurrences.push(IdentOccurrence {
                        name: self.text(ch).to_string().into(),
                        span: self.span(ch),
                        kind: OccKind::SimpleRef,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                } else {
                    seen_name = true;
                }
            }
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "user_type" | "nullable_type" | "function_type" | "not_nullable_type"
                | "parenthesized_type" => self.walk_node(ch, enclosing),
                "variable_declaration" | "multi_variable_declaration" => {
                    self.walk_var_decl_types(ch, enclosing)
                }
                _ => {}
            }
        }
    }

    fn extract_chain_segments(&self, node: Node) -> Option<Vec<String>> {
        let Some(_depth) = CstDepthGuard::enter() else {
            return None;
        };
        match node.kind() {
            "simple_identifier" | "type_identifier" => Some(vec![self.text(node).to_string()]),
            "this_expression" => {
                let raw = self.text(node).trim();
                if raw.contains('@') {
                    Some(vec![raw.replace(char::is_whitespace, "")])
                } else {
                    Some(vec!["this".to_string()])
                }
            }
            "super_expression" => {
                let raw = self.text(node).trim();
                if raw.contains('@') || raw.contains('<') {
                    Some(vec![raw.replace(char::is_whitespace, "")])
                } else {
                    Some(vec!["super".to_string()])
                }
            }
            "callable_reference" => {
                // `Foo::class` -> `KClass()` receiver so `Foo::class.java` / `.simpleName` resolve on `KClass` (#14)!
                let mut is_class_ref = false;
                let mut lhs = None;
                let mut rhs = None;
                let mut seen_colons = false;
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "::" {
                        seen_colons = true;
                    } else if seen_colons && is_code_node(ch) {
                        rhs = Some(ch);
                    } else if !seen_colons && is_code_node(ch) {
                        lhs = Some(ch);
                    }
                    if ch.kind() == "class" || self.text(ch).trim() == "class" {
                        is_class_ref = true;
                    }
                }
                if is_class_ref {
                    return Some(vec!["KClass()".to_string()]);
                }
                // Qualified/bare callable refs used as receivers keep their receiver chain (#14):
                // `a.b::c.d` -> `["a", "b", "c"]`, `::topLevel.name` -> `["topLevel"]`.
                let mut segs = lhs
                    .and_then(|l| self.extract_chain_segments(l))
                    .unwrap_or_default();
                let r = rhs?;
                let rname = self.text(r).trim();
                if rname.is_empty() {
                    None
                } else {
                    segs.push(rname.to_string());
                    Some(segs)
                }
            }
            "navigation_expression" | "directly_assignable_expression" => {
                let mut lhs = None;
                let mut suffixes = Vec::new();
                let mut reset_to_kclass = false;
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "navigation_suffix" {
                        let mut sc = ch.walk();
                        for sub in ch.children(&mut sc) {
                            if sub.kind() == "class" || self.text(sub).trim() == "class" {
                                reset_to_kclass = true;
                                suffixes.clear();
                            } else if sub.kind() == "simple_identifier" {
                                suffixes.push(self.text(sub).to_string());
                            }
                        }
                    } else if lhs.is_none() && is_code_node(ch) {
                        lhs = Some(ch);
                    }
                }
                let mut segs = if reset_to_kclass {
                    vec!["KClass()".to_string()]
                } else {
                    lhs.and_then(|l| self.extract_chain_segments(l))
                        .unwrap_or_default()
                };
                segs.extend(suffixes);
                if segs.is_empty() { None } else { Some(segs) }
            }
            "call_expression" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() != "call_suffix" && is_code_node(ch) {
                        let mut segs = self.extract_chain_segments(ch)?;
                        if let Some(last) = segs.last_mut() {
                            if last
                                .chars()
                                .next()
                                .map_or(false, |c| c.is_ascii_uppercase())
                                && !last.ends_with("()")
                            {
                                last.push_str("()");
                            }
                        }
                        return Some(segs);
                    }
                }
                None
            }
            "parenthesized_expression" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if is_code_node(ch) {
                        return self.extract_chain_segments(ch);
                    }
                }
                None
            }
            "as_expression" => {
                // `(x as Base).prop` / `(x as? Base)?.prop`: the cast narrows the receiver to the
                // cast type, so the chain root must be that type (not the operand `x`) (#56).
                let mut cast = None;
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if matches!(
                        ch.kind(),
                        "user_type" | "nullable_type" | "not_nullable_type" | "type_reference"
                            | "dynamic_type"
                    ) {
                        cast = Some(ch);
                        break;
                    }
                }
                let raw = clean_type_text(self.text(cast?));
                let base = strip_type_args(&raw);
                let base = base.trim().trim_end_matches('?').trim();
                let parts: Vec<&str> = base
                    .split('.')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                // Drop package qualifiers (`com.example`) and keep the type path (`Outer.Inner`).
                let start = parts
                    .iter()
                    .position(|s| s.chars().next().map_or(false, |c| c.is_ascii_uppercase()))
                    .unwrap_or(0);
                let mut segs: Vec<String> = parts[start..].iter().map(|s| s.to_string()).collect();
                let last = segs.last_mut()?;
                last.push_str("()");
                Some(segs)
            }
            "postfix_expression" => {
                // Handle `foo!!`
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if is_code_node(ch) {
                        return self.extract_chain_segments(ch);
                    }
                }
                None
            }
            // Literal receivers (`"x".length`, `1.toString()`, `'c'.code`, `true.not()`,
            // `1.5f.rangeTo()`): the resolver types the synthetic `(lit:T)` root segment, so
            // members and extensions on the literal's type are found instead of falling back
            // to an arbitrary same-name declaration (#115).
            "string_literal" => Some(vec!["(lit:String)".to_string()]),
            "character_literal" => Some(vec!["(lit:Char)".to_string()]),
            "integer_literal" | "hex_literal" | "bin_literal" => {
                Some(vec!["(lit:Int)".to_string()])
            }
            "long_literal" => Some(vec!["(lit:Long)".to_string()]),
            "real_literal" => {
                let t = self.text(node);
                Some(vec![if t.ends_with('f') || t.ends_with('F') {
                    "(lit:Float)".to_string()
                } else {
                    "(lit:Double)".to_string()
                }])
            }
            "boolean_literal" => Some(vec!["(lit:Boolean)".to_string()]),
            _ => None,
        }
    }

    fn extract_init_hint(&self, node: Node) -> Option<InitExprHint> {
        let Some(_depth) = CstDepthGuard::enter() else {
            return None;
        };
        if let Some(hint) = self.extract_operator_init_hint(node) {
            return Some(hint);
        }
        if node.kind() == "property_delegate" {
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if is_code_node(ch) {
                    // `val repo by lazy { UserRepo() }` -> unwrap lambda body directly (do NOT double-unwrap!) (#16)
                    if ch.kind() == "call_expression" {
                        if let Some(segs) = self.extract_chain_segments(ch) {
                            if segs.last().map(|s| s.as_str()) == Some("lazy") {
                                if let Some(body_hint) = self.extract_remember_body_hint(ch) {
                                    return Some(body_hint);
                                }
                            }
                            // `val s by mutableStateOf(Settings())`: the value type is the
                            // argument type itself. `DelegatedValue` deliberately skips the
                            // element-type unwrap, so `mutableStateOf(List<Foo>())` stays
                            // `List<Foo>` instead of becoming `Foo`.
                            if matches!(
                                segs.last().map(|s| s.as_str()),
                                Some(
                                    "mutableStateOf"
                                        | "mutableIntStateOf"
                                        | "mutableLongStateOf"
                                        | "mutableFloatStateOf"
                                        | "mutableDoubleStateOf"
                                )
                            ) {
                                // A lambda argument is a function value; inferring the value
                                // type from its body would confidently claim `Settings` for
                                // `mutableStateOf { Settings() }`. Leave the type unknown.
                                if self.first_arg_is_lambda(ch) {
                                    return None;
                                }
                                if let Some(mut arg_hint) = self.first_arg_init_hint(ch) {
                                    if let InitExprHint::Chain { segments, .. } = &mut arg_hint {
                                        if let Some(last) = segments.last_mut() {
                                            *last = last
                                                .split('(')
                                                .next()
                                                .unwrap_or(last.as_str())
                                                .to_string();
                                        }
                                    }
                                    return Some(InitExprHint::DelegatedValue {
                                        inner: Box::new(arg_hint),
                                    });
                                }
                            }
                        }
                    }
                    if let Some(inner) = self.extract_init_hint(ch) {
                        return Some(InitExprHint::Delegated {
                            inner: Box::new(inner),
                        });
                    }
                }
            }
            return None;
        }
        if node.kind() == "object_literal" {
            // `val listener = object : OnClickListener { ... }` -> infer first supertype (#16)
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if ch.kind() == "delegation_specifier" {
                    if let Some(st) = self.extract_delegation_type(ch) {
                        return Some(InitExprHint::KnownType(st));
                    }
                }
            }
            return None;
        }
        // `val x = if (c) Loaded("a") else Loaded("b")` / `when` / `try`: keep the type when
        // every branch agrees on the same named chain (constructor, factory or navigation).
        // Primitive-literal agreement is deliberately NOT enough: a branch-derived primitive
        // receiver would let Strict-mode extension lookup bind a same-name extension on an
        // otherwise unknown receiver (the safety invariant of the LSP regression test
        // `pkg_strict_extension_lookup_guards_when_receiver_inference_fails`).
        if let Some(hint) = self.extract_branch_init_hint(node) {
            return Some(hint);
        }
        if matches!(
            node.kind(),
            "lambda_literal" | "annotated_lambda" | "anonymous_function"
        ) {
            return Some(InitExprHint::KnownType("kotlin.Function".to_string()));
        }
        if node.kind() == "call_expression" {
            if let Some(segs) = self.extract_chain_segments(node) {
                if matches!(segs.last().map(|s| s.as_str()), Some("remember" | "rememberSaveable" | "lazy")) {
                    if let Some(inner_hint) = self.extract_remember_body_hint(node) {
                        return Some(inner_hint);
                    }
                }
            }
        }
        // `val p = key to value`: keep the left chain and append the operator as its last
        // (call) segment.
        if node.kind() == "infix_expression" {
            let mut named = Vec::new();
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if is_code_node(ch) {
                    named.push(ch);
                }
            }
            if named.len() == 3 && named[1].kind() == "simple_identifier" {
                if let Some(mut segments) = self.extract_chain_segments(named[0]) {
                    segments.push(self.text(named[1]).to_string());
                    return Some(InitExprHint::Chain {
                        segments,
                        last_is_call: true,
                        type_args: Vec::new(),
                    });
                }
            }
        }
        if let Some(t) = self.infer_simple_expr_type(node) {
            return Some(InitExprHint::KnownType(t));
        }
        let last_is_call = node.kind() == "call_expression";
        let type_args = self.root_call_type_args(node);
        self.extract_chain_segments(node)
            .map(|segments| InitExprHint::Chain {
                segments,
                last_is_call,
                type_args,
            })
    }

    /// #314: type of an `if` / `when` / `try` expression used as an initializer, but only when
    /// every value-producing branch agrees exactly and the agreed hint is a named chain.
    /// Branch hints are produced by `extract_init_hint` itself, so constructors, factory calls
    /// and nested branch expressions are covered uniformly. Returning `None` leaves the local
    /// untyped, which is what keeps Strict-mode extension lookup from binding an arbitrary
    /// same-name extension on an unknown receiver.
    fn extract_branch_init_hint(&self, node: Node) -> Option<InitExprHint> {
        if !matches!(
            node.kind(),
            "if_expression" | "when_expression" | "try_expression"
        ) {
            return None;
        }
        let branches = self.branch_value_nodes(node)?;
        let mut agreed: Option<InitExprHint> = None;
        for branch in branches {
            let hint = self.extract_init_hint(branch)?;
            match &agreed {
                Some(prev) if *prev != hint => return None,
                Some(_) => {}
                None => agreed = Some(hint),
            }
        }
        match agreed {
            Some(hint @ InitExprHint::Chain { .. }) => Some(hint),
            _ => None,
        }
    }

    /// Value-producing branch expressions of an `if` / `when` / `try` used as an expression.
    /// Returns `None` when a branch is missing (a non-exhaustive `if`/`when` has no single
    /// value type) or when a branch body has no tail expression.
    fn branch_value_nodes<'b>(&self, node: Node<'b>) -> Option<Vec<Node<'b>>> {
        let mut out = Vec::new();
        match node.kind() {
            "if_expression" => {
                let consequence = node.child_by_field_name("consequence")?;
                let alternative = node.child_by_field_name("alternative")?;
                out.push(self.tail_expr_of(consequence)?);
                out.push(self.tail_expr_of(alternative)?);
            }
            "when_expression" => {
                let mut c = node.walk();
                for entry in node.children(&mut c) {
                    if entry.kind() != "when_entry" {
                        continue;
                    }
                    let mut ec = entry.walk();
                    let body = entry
                        .children(&mut ec)
                        .find(|ch| ch.kind() == "control_structure_body")?;
                    out.push(self.tail_expr_of(body)?);
                }
            }
            "try_expression" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    match ch.kind() {
                        "statements" => out.push(self.tail_expr_of(ch)?),
                        "catch_block" => {
                            let mut cc = ch.walk();
                            let body = ch
                                .children(&mut cc)
                                .find(|sub| sub.kind() == "statements")?;
                            out.push(self.tail_expr_of(body)?);
                        }
                        // `finally` never contributes the expression's value.
                        _ => {}
                    }
                }
            }
            _ => return None,
        }
        (!out.is_empty()).then_some(out)
    }

    /// Last value expression of a branch body (`{ stmt; expr }` -> `expr`).
    fn tail_expr_of<'b>(&self, node: Node<'b>) -> Option<Node<'b>> {
        if node.kind() == "statements" {
            let mut last = None;
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if is_code_node(ch) {
                    last = Some(ch);
                }
            }
            return last;
        }
        let mut found = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "statements" {
                return self.tail_expr_of(ch);
            }
            if is_code_node(ch) {
                found = Some(ch);
            }
        }
        found
    }

    /// Explicit type arguments of the leftmost call in a chain (`viewModel<Vm>()`,
    /// `makeList<Item>().first()`), in declaration order (#237).
    fn root_call_type_args(&self, node: Node) -> Vec<String> {
        let Some(_depth) = CstDepthGuard::enter() else {
            return Vec::new();
        };
        match node.kind() {
            "navigation_expression" => {
                let mut c = node.walk();
                let lhs = node.children(&mut c).find(|ch| is_code_node(*ch));
                lhs.map(|l| self.root_call_type_args(l)).unwrap_or_default()
            }
            "call_expression" => {
                // Recurse into the callee first: the ROOT call is the leftmost one, so
                // `makeList<Item>().first<Other>()` keeps `<Item>`.
                let mut c = node.walk();
                let first = node.children(&mut c).find(|ch| is_code_node(*ch));
                if let Some(f) = first {
                    if matches!(f.kind(), "navigation_expression" | "call_expression") {
                        let root = self.root_call_type_args(f);
                        if !root.is_empty() {
                            return root;
                        }
                    }
                }
                // Then scan THIS call's own suffix: `repo.get<Item>()` has the type
                // arguments on the outer call, not on the navigation callee (#453).
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "call_suffix" {
                        let mut sc = ch.walk();
                        for sub in ch.children(&mut sc) {
                            if sub.kind() == "type_arguments" {
                                return self.type_arguments_text(sub);
                            }
                        }
                    }
                }
                // Constructor type arguments (`ZD<Int>()`) live on the callee's type node,
                // not in a call_suffix. They bind the class type parameters (#442).
                let mut c = node.walk();
                if let Some(first) = node.children(&mut c).find(|ch| is_code_node(*ch)) {
                    if let Some(args) = self.find_type_arguments(first) {
                        return self.type_arguments_text(args);
                    }
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn find_type_arguments<'b>(&self, node: Node<'b>) -> Option<Node<'b>> {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "type_arguments" {
                return Some(ch);
            }
            if let Some(found) = self.find_type_arguments(ch) {
                return Some(found);
            }
        }
        None
    }

    fn type_arguments_text(&self, node: Node) -> Vec<String> {
        let mut out = Vec::new();
        let mut tc = node.walk();
        for ty in node.children(&mut tc) {
            if is_code_node(ty) && ty.kind() != "<" && ty.kind() != ">" {
                let text = self.text(ty).trim();
                let text = text
                    .strip_prefix("out ")
                    .or_else(|| text.strip_prefix("in "))
                    .unwrap_or(text);
                if !text.is_empty() && text != "," {
                    out.push(text.to_string());
                }
            }
        }
        out
    }

    fn code_children<'b>(&self, node: Node<'b>) -> Vec<Node<'b>> {
        let mut out = Vec::new();
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if is_code_node(ch) {
                out.push(ch);
            }
        }
        out
    }

    fn binary_operator_text(&self, node: Node) -> Option<String> {
        let ops = self.code_children(node);
        if ops.len() < 2 {
            return None;
        }
        let raw = self.text(node);
        let start = (ops[0].end_byte() - node.start_byte()) as usize;
        let end = (ops[1].start_byte() - node.start_byte()) as usize;
        raw.get(start..end)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Infer the result of Kotlin operator conventions from the syntax shape alone, keeping the
    /// initializer hint schema unchanged: `a + b` becomes the member chain `a.plus`, `a[0]` becomes
    /// `a.get`, `-a` becomes `a.unaryMinus`, while comparisons are statically `Boolean` (#111).
    fn extract_operator_init_hint(&self, node: Node) -> Option<InitExprHint> {
        match node.kind() {
            "comparison_expression" | "equality_expression" | "conjunction_expression"
            | "disjunction_expression" | "check_expression" => {
                Some(InitExprHint::KnownType("Boolean".to_string()))
            }
            "elvis_expression" => {
                let ops = self.code_children(node);
                let left = ops.first().and_then(|n| self.extract_init_hint(*n));
                let right = ops.get(1).and_then(|n| self.extract_init_hint(*n));
                match left {
                    Some(InitExprHint::Chain {
                        mut segments,
                        last_is_call,
                        ..
                    }) => {
                        // Sentinel segment: the resolver strips nullability at this point.
                        segments.push("?:".to_string());
                        Some(InitExprHint::Chain {
                            segments,
                            last_is_call,
                            type_args: Vec::new(),
                        })
                    }
                    Some(h) => Some(h),
                    None => right,
                }
            }
            "indexing_expression" => {
                let base = self
                    .code_children(node)
                    .into_iter()
                    .find(|n| n.kind() != "indexing_suffix")?;
                let mut segments = self.extract_chain_segments(base)?;
                segments.push("get".to_string());
                Some(InitExprHint::Chain {
                    segments,
                    last_is_call: true,
                    type_args: Vec::new(),
                })
            }
            "prefix_expression" => {
                let operand = *self.code_children(node).first()?;
                let raw = self.text(node);
                let off = (operand.start_byte() - node.start_byte()) as usize;
                let op = raw.get(..off)?.trim();
                match op {
                    "!" => Some(InitExprHint::KnownType("Boolean".to_string())),
                    "-" | "+" => {
                        let mut segments = self.extract_chain_segments(operand)?;
                        segments.push(if op == "-" { "unaryMinus" } else { "unaryPlus" }.to_string());
                        Some(InitExprHint::Chain {
                            segments,
                            last_is_call: true,
                            type_args: Vec::new(),
                        })
                    }
                    _ => None,
                }
            }
            "additive_expression" | "multiplicative_expression" | "range_expression" => {
                let op = self.binary_operator_text(node)?;
                let convention = operator_convention(&op)?;
                let base = *self.code_children(node).first()?;
                let mut segments = self.extract_chain_segments(base)?;
                segments.push(convention.to_string());
                Some(InitExprHint::Chain {
                    segments,
                    last_is_call: true,
                    type_args: Vec::new(),
                })
            }
            _ => None,
        }
    }

    fn extract_remember_body_hint(&self, call_node: Node) -> Option<InitExprHint> {
        let mut c = call_node.walk();
        for ch in call_node.children(&mut c) {
            if ch.kind() == "call_suffix" {
                let mut sc = ch.walk();
                for sub in ch.children(&mut sc) {
                    let lambda = if sub.kind() == "lambda_literal" {
                        Some(sub)
                    } else if sub.kind() == "annotated_lambda" {
                        let mut ac = sub.walk();
                        sub.children(&mut ac).find(|n| n.kind() == "lambda_literal")
                    } else {
                        None
                    };
                    if let Some(lam) = lambda {
                        let mut lc = lam.walk();
                        for stmts in lam.children(&mut lc) {
                            if stmts.kind() == "statements" {
                                let mut last_named = None;
                                let mut stc = stmts.walk();
                                for s in stmts.children(&mut stc) {
                                    if is_code_node(s) {
                                        last_named = Some(s);
                                    }
                                }
                                if let Some(expr) = last_named {
                                    if expr.kind() == "call_expression" {
                                        if let Some(segs) = self.extract_chain_segments(expr) {
                                            if matches!(
                                                segs.last().map(|s| s.as_str()),
                                                Some(
                                                    "mutableStateOf"
                                                        | "mutableIntStateOf"
                                                        | "mutableLongStateOf"
                                                        | "mutableFloatStateOf"
                                                        | "mutableDoubleStateOf"
                                                        | "derivedStateOf"
                                                )
                                            ) {
                                                if let Some(arg_ty) =
                                                    self.first_arg_simple_type(expr)
                                                {
                                                    return Some(InitExprHint::KnownType(format!(
                                                        "State<{arg_ty}>"
                                                    )));
                                                }
                                            }
                                        }
                                    }
                                    return self.extract_init_hint(expr);
                                }
                            }
                        }
                    }
                }
            }
        }
        None
    }

    /// Last expression of a lambda literal body (`{ a; b }` -> `b`), used to type
    /// lambda-taking stdlib calls like `derivedStateOf { ... }` (#442).
    fn lambda_last_expression<'b>(&self, node: Node<'b>) -> Option<Node<'b>> {
        let lambda = if node.kind() == "lambda_literal" {
            node
        } else {
            let mut c = node.walk();
            node.children(&mut c).find(|n| n.kind() == "lambda_literal")?
        };
        let mut c = lambda.walk();
        for stmts in lambda.children(&mut c) {
            if stmts.kind() == "statements" {
                let mut sc = stmts.walk();
                return stmts.children(&mut sc).filter(|s| is_code_node(*s)).last();
            }
        }
        None
    }

    /// Whether the first positional argument (or a trailing lambda) is a lambda literal.
    fn first_arg_is_lambda(&self, call_node: Node) -> bool {
        let mut c = call_node.walk();
        for ch in call_node.children(&mut c) {
            if ch.kind() != "call_suffix" {
                continue;
            }
            let mut sc = ch.walk();
            for sub in ch.children(&mut sc) {
                if matches!(sub.kind(), "lambda_literal" | "annotated_lambda") {
                    return true;
                }
                if sub.kind() == "value_arguments" {
                    let mut ac = sub.walk();
                    for arg in sub.children(&mut ac) {
                        if arg.kind() != "value_argument" {
                            continue;
                        }
                        let mut vc = arg.walk();
                        for v in arg.children(&mut vc) {
                            if !is_code_node(v) {
                                continue;
                            }
                            return matches!(v.kind(), "lambda_literal" | "annotated_lambda");
                        }
                    }
                }
            }
        }
        false
    }

    /// The init hint of the first positional argument (or trailing lambda body), so
    /// `mutableStateOf(Settings())` can unwrap to the argument's own type.
    fn first_arg_init_hint(&self, call_node: Node) -> Option<InitExprHint> {
        let mut c = call_node.walk();
        for ch in call_node.children(&mut c) {
            if ch.kind() != "call_suffix" {
                continue;
            }
            let mut sc = ch.walk();
            for sub in ch.children(&mut sc) {
                // A lambda argument has a function type, not its body's type: leave
                // `by mutableStateOf { ... }` to the ordinary State<T> unwrap.
                if matches!(sub.kind(), "lambda_literal" | "annotated_lambda") {
                    return None;
                }
                if sub.kind() == "value_arguments" {
                    let mut ac = sub.walk();
                    for arg in sub.children(&mut ac) {
                        if arg.kind() != "value_argument" {
                            continue;
                        }
                        let mut vc = arg.walk();
                        for v in arg.children(&mut vc) {
                            if !is_code_node(v) {
                                continue;
                            }
                            if matches!(v.kind(), "lambda_literal" | "annotated_lambda") {
                                return None;
                            }
                            return self.extract_init_hint(v);
                        }
                    }
                }
            }
        }
        None
    }

    /// The init hint of the first positional argument (or trailing lambda body), so
    /// `mutableStateOf(Settings())` can unwrap to the argument's own type.
    fn first_arg_simple_type(&self, call_node: Node) -> Option<String> {
        let mut c = call_node.walk();
        for ch in call_node.children(&mut c) {
            if ch.kind() == "call_suffix" {
                let mut sc = ch.walk();
                for sub in ch.children(&mut sc) {
                    // Trailing lambda argument (`derivedStateOf { ... }`).
                    if matches!(sub.kind(), "lambda_literal" | "annotated_lambda") {
                        if let Some(last) = self.lambda_last_expression(sub) {
                            if let Some(t) = self.infer_simple_expr_type(last) {
                                return Some(t);
                            }
                        }
                        continue;
                    }
                    if sub.kind() == "value_arguments" {
                        let mut ac = sub.walk();
                        for arg in sub.children(&mut ac) {
                            if arg.kind() == "value_argument" {
                                let mut vc = arg.walk();
                                for v in arg.children(&mut vc) {
                                    if !is_code_node(v) {
                                        continue;
                                    }
                                    // `derivedStateOf { ... }` takes a lambda, so inspect the
                                    // lambda body's last expression instead of the lambda
                                    // literal itself (#442).
                                    if matches!(v.kind(), "lambda_literal" | "annotated_lambda") {
                                        if let Some(last) = self.lambda_last_expression(v) {
                                            if let Some(t) = self.infer_simple_expr_type(last) {
                                                return Some(t);
                                            }
                                        }
                                        continue;
                                    }
                                    if let Some(t) = self.infer_simple_expr_type(v) {
                                        return Some(t);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        None
    }

    fn record_call_arg_hints(&mut self, span: TextSpan, hints: Option<&[ArgTypeHint]>) {
        if let Some(hints) = hints.filter(|h| !h.is_empty()) {
            // Entries are normally recorded in source order; keep the list sorted by span
            // unconditionally because lookups binary-search it.
            let key = (span.start_byte, span.end_byte);
            let pos = self
                .call_arg_type_hints
                .partition_point(|(s, _)| (s.start_byte, s.end_byte) < key);
            if self
                .call_arg_type_hints
                .get(pos)
                .is_some_and(|(s, _)| (s.start_byte, s.end_byte) == key)
            {
                return;
            }
            self.call_arg_type_hints.insert(pos, (span, hints.to_vec()));
        }
    }

    /// Best-effort argument types for a `value_arguments` node.
    fn infer_value_arguments_hints(&self, node: Node) -> Vec<ArgTypeHint> {
        let mut out = Vec::new();
        let mut ac = node.walk();
        for arg in node.children(&mut ac) {
            if arg.kind() == "value_argument" {
                out.push(self.infer_value_argument_hint(arg));
            }
        }
        out
    }

    /// Best-effort argument types for a call suffix (parenthesized args and trailing lambdas).
    fn infer_call_arg_hints(&self, suffix: Node) -> Vec<ArgTypeHint> {
        let mut out = Vec::new();
        let mut c = suffix.walk();
        for ch in suffix.children(&mut c) {
            match ch.kind() {
                "value_arguments" => out.extend(self.infer_value_arguments_hints(ch)),
                "lambda_literal" | "annotated_lambda" => out.push(ArgTypeHint::Lambda {
                    arity: self.lambda_arity(ch),
                    // A direct child of the call suffix is by definition the trailing lambda.
                    trailing: true,
                    return_hint: self.lambda_return_hint(ch).map(Box::new),
                }),
                _ => {}
            }
        }
        out
    }

    /// Explicit parameter count of a lambda literal, or `None` when it has no parameter list
    /// (the implicit `it` form adapts to either zero or one parameter, so it stays unknown).
    fn lambda_arity(&self, node: Node) -> Option<usize> {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "lambda_parameters" {
                let mut pc = ch.walk();
                let count = ch
                    .children(&mut pc)
                    .filter(|p| {
                        matches!(p.kind(), "variable_declaration" | "multi_variable_declaration")
                    })
                    .count();
                return Some(count);
            }
            if ch.kind() == "lambda_literal" {
                return self.lambda_arity(ch);
            }
        }
        None
    }

    /// Type hint of a lambda's last expression (its implicit return value), unwrapping
    /// `annotated_lambda` and the `statements` body.
    fn lambda_return_hint(&self, node: Node) -> Option<ArgTypeHint> {
        let Some(_depth) = CstDepthGuard::enter() else {
            return None;
        };
        let mut lit = node;
        if lit.kind() == "annotated_lambda" {
            let mut c = lit.walk();
            lit = lit
                .children(&mut c)
                .find(|ch| ch.kind() == "lambda_literal")?;
        }
        let mut c = lit.walk();
        let stmts = lit
            .children(&mut c)
            .find(|ch| ch.kind() == "statements")?;
        let mut sc = stmts.walk();
        let last = stmts.children(&mut sc).filter(|ch| is_code_node(*ch)).last()?;
        let hint = self.infer_arg_hint(last);
        if matches!(hint, ArgTypeHint::Unknown) {
            None
        } else {
            Some(hint)
        }
    }

    fn infer_value_argument_hint(&self, arg: Node) -> ArgTypeHint {
        let mut has_eq = false;
        let mut c = arg.walk();
        for ch in arg.children(&mut c) {
            if ch.kind() == "=" {
                has_eq = true;
                break;
            }
        }
        let mut name: Option<String> = None;
        let mut expr = None;
        let mut c = arg.walk();
        for ch in arg.children(&mut c) {
            if ch.kind() == "=" {
                continue;
            }
            if !is_code_node(ch) {
                continue;
            }
            if has_eq && name.is_none() && ch.kind() == "simple_identifier" {
                name = Some(self.text(ch).to_string());
                continue;
            }
            expr = Some(ch);
        }
        let hint = expr
            .map(|e| self.infer_arg_hint(e))
            .unwrap_or(ArgTypeHint::Unknown);
        match name {
            Some(name) => ArgTypeHint::Named(name, Box::new(hint)),
            None => hint,
        }
    }

    fn infer_arg_hint(&self, node: Node) -> ArgTypeHint {
        let Some(_depth) = CstDepthGuard::enter() else {
            return ArgTypeHint::Unknown;
        };
        match node.kind() {
            "string_literal" => ArgTypeHint::Type("String".to_string()),
            "integer_literal" | "hex_literal" | "bin_literal" => {
                ArgTypeHint::Type("Int".to_string())
            }
            "long_literal" => ArgTypeHint::Type("Long".to_string()),
            "real_literal" => {
                let t = self.text(node);
                if t.ends_with('f') || t.ends_with('F') {
                    ArgTypeHint::Type("Float".to_string())
                } else {
                    ArgTypeHint::Type("Double".to_string())
                }
            }
            "boolean_literal" => ArgTypeHint::Type("Boolean".to_string()),
            "character_literal" => ArgTypeHint::Type("Char".to_string()),
            "null_literal" => ArgTypeHint::Null,
            "lambda_literal" | "annotated_lambda" => ArgTypeHint::Lambda {
                arity: self.lambda_arity(node),
                // An expression-level lambda (e.g. inside `f({ ... })`) is never trailing.
                trailing: false,
                return_hint: self.lambda_return_hint(node).map(Box::new),
            },
            "simple_identifier" => self.local_type_hint(node),
            "parenthesized_expression" | "prefix_expression" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if is_code_node(ch) {
                        let hint = self.infer_arg_hint(ch);
                        if hint != ArgTypeHint::Unknown {
                            return hint;
                        }
                    }
                }
                ArgTypeHint::Unknown
            }
            "call_expression" => {
                let mut c = node.walk();
                let callee = node.children(&mut c).find(|ch| is_code_node(*ch));
                let Some(callee) = callee else {
                    return ArgTypeHint::Unknown;
                };
                let chain = self.extract_chain_segments(callee).unwrap_or_default();
                let Some(last) = chain.last() else {
                    return ArgTypeHint::Unknown;
                };
                if last.chars().next().is_some_and(|c| c.is_uppercase()) {
                    ArgTypeHint::Type(strip_type_args(last).to_string())
                } else {
                    // Non-constructor call result (`nameOf()`, `h.name()`): let the resolver
                    // infer the return type from the chain (#232).
                    ArgTypeHint::Chain {
                        segments: chain,
                        at_byte: node.end_byte() as u32,
                    }
                }
            }
            "navigation_expression" | "directly_assignable_expression" => {
                let chain = self.extract_chain_segments(node).unwrap_or_default();
                if chain.is_empty() {
                    ArgTypeHint::Unknown
                } else {
                    // Member access (`h.name`): only the index-aware resolver knows the type.
                    ArgTypeHint::Chain {
                        segments: chain,
                        at_byte: node.end_byte() as u32,
                    }
                }
            }
            // `key to value`: an infix operator is a one-argument call on the left operand, so
            // the resolver can follow the left chain and the operator segment.
            "infix_expression" => {
                let mut named = Vec::new();
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if is_code_node(ch) {
                        named.push(ch);
                    }
                }
                if named.len() == 3 && named[1].kind() == "simple_identifier" {
                    if let Some(mut segments) = self.extract_chain_segments(named[0]) {
                        segments.push(self.text(named[1]).to_string());
                        ArgTypeHint::Chain {
                            segments,
                            at_byte: node.end_byte() as u32,
                        }
                    } else {
                        ArgTypeHint::Unknown
                    }
                } else {
                    ArgTypeHint::Unknown
                }
            }
            _ => ArgTypeHint::Unknown,
        }
    }

    fn local_type_hint(&self, node: Node) -> ArgTypeHint {
        let name = self.text(node);
        let start = node.start_byte() as u32;
        let end = node.end_byte() as u32;
        for lb in self.locals.iter().rev() {
            if lb.name != name || lb.visible_from_byte > start {
                continue;
            }
            if lb.scope_span.start_byte > start || end > lb.scope_span.end_byte {
                continue;
            }
            if let Some(t) = &lb.declared_type {
                return ArgTypeHint::Type(strip_type_args(t).to_string());
            }
            match &lb.init_hint {
                Some(InitExprHint::KnownType(t)) => {
                    return ArgTypeHint::Type(strip_type_args(t).to_string())
                }
                // `val x = repo.getUser()`: keep the initializer chain so the resolver can
                // bind `x` to the real return type when ranking same-arity overloads (#232).
                Some(InitExprHint::Chain { segments, .. }) => {
                    return ArgTypeHint::Chain {
                        segments: segments.clone(),
                        at_byte: end,
                    }
                }
                _ => {}
            }
            return ArgTypeHint::Unknown;
        }
        ArgTypeHint::Unknown
    }

    fn infer_simple_expr_type(&self, node: Node) -> Option<String> {
        let Some(_depth) = CstDepthGuard::enter() else {
            return None;
        };
        match node.kind() {
            "string_literal" => Some("String".to_string()),
            "integer_literal" | "hex_literal" | "bin_literal" => Some("Int".to_string()),
            "long_literal" => Some("Long".to_string()),
            "real_literal" => {
                let t = self.text(node);
                if t.ends_with('f') || t.ends_with('F') {
                    Some("Float".to_string())
                } else {
                    Some("Double".to_string())
                }
            }
            "boolean_literal" => Some("Boolean".to_string()),
            "character_literal" => Some("Char".to_string()),
            // An anonymous object literal has its own nominal type (the object body plus its
            // declared supertypes), not just its first supertype. Encode the `object` keyword
            // offset so the resolver can bind the marker to the exact `AnonymousObject` decl
            // (#313).
            "object_literal" => Some(format!("(anon:{})", node.start_byte())),
            "function_body" => {
                // Expression body `= expr`
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if is_code_node(ch) && ch.kind() != "statements" {
                        return self.infer_simple_expr_type(ch);
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn count_call_args(&self, suffix: Node) -> u16 {
        let mut count = 0u16;
        let mut c = suffix.walk();
        for ch in suffix.children(&mut c) {
            match ch.kind() {
                "value_arguments" => {
                    let mut ac = ch.walk();
                    for a in ch.children(&mut ac) {
                        if a.kind() == "value_argument" {
                            count = count.saturating_add(1);
                        }
                    }
                }
                "annotated_lambda" | "lambda_literal" => {
                    count = count.saturating_add(1);
                }
                _ => {}
            }
        }
        count
    }
}

fn operator_convention(op: &str) -> Option<&'static str> {
    match op {
        "+" => Some("plus"),
        "-" => Some("minus"),
        "*" => Some("times"),
        "/" => Some("div"),
        "%" => Some("rem"),
        ".." => Some("rangeTo"),
        "..<" => Some("rangeUntil"),
        _ => None,
    }
}

fn is_code_node(node: Node) -> bool {
    node.is_named() && !matches!(node.kind(), "line_comment" | "multiline_comment")
}

fn clean_type_text(s: &str) -> String {
    s.trim().replace('\n', " ")
}

/// Every `JvmName("...")` pinned name in an annotation's raw text. Scans outside string
/// literals so `@Suppress("JvmName")` or grouped `@get:[Suppress("x") JvmName("y")]` are handled.
fn jvm_name_literals(raw: &str) -> Vec<String> {
    let bytes = raw.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
            }
            _ => {
                // Iterating bytes can land inside a multi-byte char (e.g. `/* café */`):
                // slicing there would panic.
                if !raw.is_char_boundary(i) {
                    i += 1;
                    continue;
                }
                if raw[i..].starts_with("JvmName")
                    && (i == 0 || !is_ident(bytes[i - 1]))
                    && bytes
                        .get(i + "JvmName".len())
                        .is_none_or(|b| !is_ident(*b))
                {
                    let after = i + "JvmName".len();
                    if let Some(name) = parse_jvm_name_literal(&raw[after..]) {
                        if !out.contains(&name) {
                            out.push(name);
                        }
                    }
                    i = after;
                } else {
                    i += 1;
                }
            }
        }
    }
    out
}

/// Extract the pinned name from `("x")` / `(name = "x")` following a `JvmName` token.
fn parse_jvm_name_literal(raw: &str) -> Option<String> {
    let open = raw.find('(')?;
    let after = &raw[open + 1..];
    let close = after.find(')')?;
    let inner = after[..close].trim();
    let mut parts = inner.split('"');
    parts.next();
    parts.next().filter(|n| !n.is_empty()).map(|n| n.to_string())
}

fn annotation_simple_name(raw: &str) -> &str {
    let s = raw.trim().trim_start_matches('@');
    let s = match s.split_once(':') {
        Some((target, rest))
            if !target.is_empty() && target.chars().all(|c| c.is_ascii_alphabetic()) =>
        {
            rest.trim_start()
        }
        _ => s,
    };
    let s = s.split(|c| c == '(' || c == '<').next().unwrap_or(s).trim();
    // Grouped annotations: `@[JvmField]`, `@field:[JvmField VisibleForTesting]`.
    let s = s.trim_matches(|c| c == '[' || c == ']');
    s.rsplit('.').next().unwrap_or(s)
}

fn strip_type_args(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0i32;
    let mut prev = '\0';
    for ch in s.trim().chars() {
        match ch {
            '<' => depth += 1,
            '>' if prev != '-' && depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
        prev = ch;
    }
    out.trim().to_string()
}

fn clean_kdoc(raw: &str) -> String {
    let trimmed = raw.trim();
    let inner = trimmed.strip_prefix("/**").unwrap_or(trimmed);
    let inner = inner.strip_suffix("*/").unwrap_or(inner);
    let mut lines: Vec<String> = inner
        .lines()
        .map(|line| {
            let line = line.trim_end().trim_start();
            let line = line.strip_prefix('*').unwrap_or(line);
            // Drop at most one space after the leading `*` so Markdown code blocks keep
            // their relative indentation.
            line.strip_prefix(' ').unwrap_or(line).to_string()
        })
        .collect();
    trim_blank_edges(&mut lines);
    lines.join("\n")
}

fn clean_line_kdoc(lines: &[&str]) -> String {
    let mut out: Vec<String> = lines
        .iter()
        .map(|line| {
            let rest = line.strip_prefix("///").unwrap_or(line);
            rest.strip_prefix(' ')
                .unwrap_or(rest)
                .trim_end()
                .to_string()
        })
        .collect();
    trim_blank_edges(&mut out);
    out.join("\n")
}

fn trim_blank_edges(lines: &mut Vec<String>) {
    while lines.first().is_some_and(|l| l.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
}

fn is_kotlin_keyword(s: &str) -> bool {
    matches!(
        s,
        "this"
            | "super"
            | "null"
            | "true"
            | "false"
            | "return"
            | "if"
            | "else"
            | "when"
            | "for"
            | "while"
            | "do"
            | "try"
            | "catch"
            | "finally"
            | "throw"
            | "is"
            | "as"
            | "in"
    )
}

#[cfg(test)]
mod intersection_and_lambda_hint_tests {
    use super::*;

    /// #266: definitely-non-nullable intersection types (`A & B`) are `not_nullable_type`
    /// nodes; every bound must still be emitted as a `TypeRef` and the whole intersection kept
    /// as the declared type.
    #[test]
    fn not_nullable_intersection_types_emit_type_refs_and_declared_types() {
        let src = r#"package p
interface A { fun a() }
interface B
fun <T> f(x: T & Any) where T : A & B { x.a() }
fun <T> g(x: T & Any) { x.hashCode() }
"#;
        let p = parse_kotlin(src);
        for name in ["A", "B"] {
            let refs = p
                .occurrences
                .iter()
                .filter(|o| o.name == name && o.kind == OccKind::TypeRef)
                .count();
            assert!(refs >= 1, "expected a TypeRef for intersection bound {name}, got none");
        }
        for param in ["x"] {
            let locals: Vec<_> = p.locals.iter().filter(|l| l.name == param).collect();
            assert_eq!(locals.len(), 2, "both `{param}` parameters must be locals");
            for l in locals {
                assert_eq!(
                    l.declared_type.as_deref(),
                    Some("T & Any"),
                    "intersection parameter type must be captured"
                );
            }
        }
    }

    /// #268: lambdas inside parentheses (`f({ })`) and named arguments (`f(cb = { })`) must
    /// produce the same `Lambda` hint (and arity) as the trailing form.
    #[test]
    fn lambda_argument_hints_cover_parenthesized_and_named_lambdas() {
        let src = r#"package p
fun run(callback: String) {}
fun run(callback: () -> Unit) {}
fun pick(cb: () -> Unit) {}
fun pick(cb: (Int) -> Unit) {}
fun probe() {
    run({ })
    run(callback = { })
    pick({ x -> })
}
"#;
        let p = parse_kotlin(src);
        // Query the hints per call through the span-keyed accessor: named-argument occurrences
        // also carry their call's hints under their own span.
        let calls: Vec<&IdentOccurrence> = p
            .occurrences
            .iter()
            .filter(|o| matches!(o.kind, OccKind::Call) && matches!(o.name.as_str(), "run" | "pick"))
            .collect();
        let hints: Vec<&ArgTypeHint> = calls
            .iter()
            .flat_map(|o| p.call_arg_hints(o.span).iter())
            .collect();
        let zero_arity = hints
            .iter()
            .filter(|h| matches!(h.value(), ArgTypeHint::Lambda { arity: None, .. }))
            .count();
        assert_eq!(zero_arity, 2, "both `run` lambda forms must yield a Lambda hint: {hints:?}");
        assert!(
            hints
                .iter()
                .any(|h| matches!(h.value(), ArgTypeHint::Lambda { arity: Some(1), .. })),
            "`pick({{ x -> }})` must carry the explicit lambda arity: {hints:?}"
        );
    }

    /// #297: null checks narrow like `is` checks. `if (x != null)`, `if (x == null) return` and
    /// `x?.let { it }` (a safe call unwraps the receiver) record a non-null `SmartCast`; the
    /// `else` of `x != null`, the code after `if (x != null) return`, and `x?.forEach { it }`
    /// (whose parameter is an element, not the receiver) must NOT be narrowed.
    #[test]
    fn null_check_smart_casts_are_recorded() {
        let src = r#"package p
class Widget { fun draw() {} }
fun positive(x: Widget?) {
    if (x != null) {
        x.draw()
    } else {
        x.hashCode()
    }
}
fun earlyReturn(x: Widget?) {
    if (x == null) return
    x.draw()
}
fun negativeAfterReturn(x: Widget?) {
    if (x != null) return
    x.hashCode()
}
fun safeCall(x: Widget?) {
    x?.let { it.draw() }
    x?.let { y -> y.draw() }
    x?.forEach { it.hashCode() }
}
"#;
        let p = parse_kotlin(src);
        let nth = |needle: &str, n: usize| -> u32 {
            let mut from = 0;
            let mut pos = 0;
            for _ in 0..=n {
                pos = from + src[from..].find(needle).unwrap();
                from = pos + needle.len();
            }
            pos as u32 + 1
        };
        let narrowed = |name: &str, at: u32| {
            p.smart_casts.iter().any(|sc| {
                sc.var_name == name
                    && sc.cast_type == NON_NULL_SMART_CAST
                    && sc.scope_span.contains_byte(at)
            })
        };
        assert!(
            narrowed("x", nth("x.draw()", 0)),
            "if (x != null) body: {:?}",
            p.smart_casts
        );
        assert!(
            narrowed("x", nth("x.draw()", 1)),
            "after `if (x == null) return`: {:?}",
            p.smart_casts
        );
        assert!(
            !narrowed("x", nth("x.hashCode()", 0)),
            "the else of `x != null` is the null branch: {:?}",
            p.smart_casts
        );
        assert!(
            !narrowed("x", nth("x.hashCode()", 1)),
            "after `if (x != null) return` x is null: {:?}",
            p.smart_casts
        );
        assert!(
            narrowed("it", nth("it.draw()", 0)),
            "?.let implicit it: {:?}",
            p.smart_casts
        );
        assert!(
            narrowed("y", nth("y.draw()", 0)),
            "?.let explicit y: {:?}",
            p.smart_casts
        );
        assert!(
            !narrowed("it", nth("it.hashCode()", 0)),
            "?.forEach parameter is an element, never the receiver: {:?}",
            p.smart_casts
        );
        // Narrowing is never modelled as a synthetic local binding.
        assert!(!p.locals.iter().any(|lb| lb.name == NON_NULL_SMART_CAST));
    }

    /// A local initialized by a call chain (`val x = repo.getUser()`) must surface that chain
    /// as the argument hint for `f(x)`, so overload ranking can bind `x` to the real type.
    #[test]
    fn local_chain_initializer_is_an_arg_type_hint() {
        let src = r#"package p
fun probe() {
    val x = repo.getUser()
    f(x)
}
"#;
        let p = parse_kotlin(src);
        let call = p
            .occurrences
            .iter()
            .find(|o| o.name == "f" && matches!(o.kind, OccKind::Call))
            .expect("f(x) call occurrence");
        let hints = p.call_arg_hints(call.span);
        assert!(
            hints.iter().any(|h| matches!(
                h.value(),
                ArgTypeHint::Chain { segments, .. } if segments == &["repo", "getUser"]
            )),
            "x must carry the initializer chain hint, got {hints:?}"
        );
    }

    /// #547: `{ -> ... }` is an explicit EMPTY parameter list (`brokk-tree-sitter-kotlin`
    /// emits the arrow token but no `lambda_parameters` node). It must not bind implicit `it`
    /// (which would shadow an outer `it`), yet it must still register a scope-only marker so
    /// the lambda's receiver scope survives. `{ ... }` keeps `it`; `{ it -> }` / `{ a, b -> }`
    /// keep their explicit bindings and get no marker.
    #[test]
    fn empty_explicit_lambda_parameters_keep_the_scope_marker() {
        let src = r#"package p
fun a() = Row { -> hasRow() }
fun b() = Row { hasRow() }
fun c() = Row { it -> hasRow() }
fun d() = Row { x, y -> hasRow() }
fun e() {
    val it = 1
    run { -> println(it) }
}
"#;
        let p = parse_kotlin(src);
        let markers: Vec<&LocalBinding> = p
            .locals
            .iter()
            .filter(|l| l.name == "$lambda_receiver")
            .collect();
        assert_eq!(
            markers.len(),
            2,
            "only the two `{{ -> }}` lambdas need a scope marker: {markers:?}"
        );
        for m in &markers {
            assert!(
                matches!(m.init_hint, Some(InitExprHint::LambdaParam { .. })),
                "the marker must carry the call chain so the receiver can be inferred: {m:?}"
            );
            assert!(m.is_implicit && m.decl_span == m.scope_span);
        }
        // `{ -> }` must NOT bind `it` (it would shadow the outer `val it`): the only `it`
        // bindings are the implicit one of `{ ... }`, the explicit one of `{ it -> }`, and
        // the outer property.
        let its: Vec<&LocalBinding> = p.locals.iter().filter(|l| l.name == "it").collect();
        assert_eq!(
            its.len(),
            3,
            "`{{ -> }}` must not bind `it` (only `{{ ... }}` and `{{ it -> }}` do): {its:?}"
        );
        for m in &markers {
            assert!(
                !its.iter().any(|l| l.scope_span == m.scope_span),
                "`{{ -> }}` lambda must not bind `it` in its own scope: {its:?}"
            );
        }
        assert!(
            its.iter().any(|l| l.is_implicit),
            "`{{ ... }}` must keep implicit `it`: {its:?}"
        );
        assert!(
            its.iter()
                .any(|l| !l.is_implicit && !l.name.starts_with('$')),
            "`{{ it -> }}` must keep its explicit `it`: {its:?}"
        );
        let outer_it = its
            .iter()
            .find(|l| matches!(l.init_hint, Some(InitExprHint::KnownType(_))))
            .expect("the outer `val it` binding");
        let arrow_span = markers
            .iter()
            .map(|m| m.scope_span)
            .find(|sp| sp.start_byte > outer_it.scope_span.start_byte)
            .expect("the `run {{ -> }}` lambda inside the outer `it` scope");
        assert!(
            outer_it.scope_span.start_byte <= arrow_span.start_byte
                && outer_it.scope_span.end_byte >= arrow_span.end_byte,
            "the outer `it` must stay visible inside `{{ -> }}`: {outer_it:?} vs {arrow_span:?}"
        );
        // Explicit parameters keep their own bindings (and never become markers).
        for name in ["x", "y"] {
            assert!(
                p.locals.iter().any(|l| l.name == name && !l.is_implicit),
                "explicit lambda parameter `{name}` lost its binding: {:?}",
                p.locals
            );
        }
    }

    /// A lambda argument must not be typed from its body: that would claim `Settings` for
    /// `mutableStateOf { Settings() }` instead of the function type.
    #[test]
    fn mutable_state_lambda_argument_has_no_confident_type() {
        let src = r#"package p
class Settings
fun probe() {
    val s by mutableStateOf { Settings() }
}
"#;
        let p = parse_kotlin(src);
        let hint = p
            .locals
            .iter()
            .find(|l| l.name == "s")
            .and_then(|l| l.init_hint.as_ref());
        assert!(hint.is_none(), "lambda body type leaked: {hint:?}");
    }


    /// `val s by mutableStateOf(Settings())` keeps the argument type as the value type.
    #[test]
    fn direct_mutable_state_delegates_to_the_argument_type() {
        let src = r#"package p
class Settings
val s by mutableStateOf(Settings())
"#;
        let p = parse_kotlin(src);
        let hint = p
            .decls
            .iter()
            .find(|d| d.name == "s")
            .and_then(|d| d.init_hint.as_ref())
            .expect("init hint for `s`");
        assert_eq!(
            hint,
            &InitExprHint::DelegatedValue {
                inner: Box::new(InitExprHint::Chain {
                    segments: vec!["Settings".to_string()],
                    last_is_call: true,
                    type_args: Vec::new(),
                }),
            }
        );
    }

    /// #442.1/#442.2: `rememberSaveable`, primitive `mutable*StateOf` factories and the
    /// lambda-taking `derivedStateOf` all unwrap to `State<T>`.
    #[test]
    fn remember_variants_and_primitive_state_factories_unwrap() {
        let src = r#"package p
val a by rememberSaveable { mutableStateOf(false) }
val b by remember { mutableLongStateOf(0L) }
val c by remember { derivedStateOf { 0 } }
"#;
        let p = parse_kotlin(src);
        let hint = |name: &str| {
            p.decls
                .iter()
                .find(|d| d.name == name)
                .and_then(|d| d.init_hint.as_ref())
                .unwrap_or_else(|| panic!("init hint for `{name}`"))
        };
        for (name, state) in [
            ("a", "State<Boolean>"),
            ("b", "State<Long>"),
            ("c", "State<Int>"),
        ] {
            assert_eq!(
                hint(name),
                &InitExprHint::Delegated {
                    inner: Box::new(InitExprHint::KnownType(state.to_string())),
                },
                "{name} must delegate to {state}"
            );
        }
    }
}
