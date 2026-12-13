use crate::model::*;
use std::cell::RefCell;
use std::collections::HashMap;
use tree_sitter::{Node, Parser};

// CST recursion depth guard shared by the extractors. Deeply nested but legal source
// (`((((...))))` thousands deep) would otherwise overflow the stack and abort the process.
thread_local! {
    static CST_WALK_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}
const MAX_CST_WALK_DEPTH: u32 = 128;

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

pub fn parse_java(source: &str) -> ParsedFileSummary {
    let has_non_ascii = !source.is_ascii();
    let mut parser = Parser::new();
    let _ = parser.set_language(&tree_sitter_java::LANGUAGE.into());
    let Some(tree) = parser.parse(source, None) else {
        return ParsedFileSummary {
            language: SourceLanguage::Java,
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

    let mut ctx = JavaCtx {
        bytes: source.as_bytes(),
        package: String::new(),
        imports: Vec::new(),
        decls: Vec::new(),
        occurrences: Vec::new(),
        locals: Vec::new(),
        anon_counter: 0,
        switch_subject_hint: None,
        call_arg_type_hints: Vec::new(),
        labels: Vec::new(),
        local_name_index: RefCell::new((0, HashMap::new())),
    };
    ctx.walk_node(tree.root_node(), None);

    ParsedFileSummary {
        language: SourceLanguage::Java,
        package: ctx.package,
        imports: ctx.imports,
        decls: ctx.decls,
        occurrences: ctx.occurrences,
        locals: ctx.locals,
        smart_casts: Vec::new(),
        has_non_ascii,
        jvm_name_annotations: Vec::new(),
        labels: ctx.labels,
        call_arg_type_hints: ctx.call_arg_type_hints,
        where_bound_spans: Vec::new(),
    }
}

struct JavaCtx<'a> {
    bytes: &'a [u8],
    package: String,
    imports: Vec<ImportDecl>,
    decls: Vec<DeclSummary>,
    occurrences: Vec<IdentOccurrence>,
    locals: Vec<LocalBinding>,
    /// Monotonic counter for unique synthetic names of anonymous class bodies.
    anon_counter: usize,
    /// While walking a `switch_label`: the simple switch subject name, so unqualified enum
    /// constants (`case RED:`) can be bound to the subject's enum type.
    switch_subject_hint: Option<String>,
    /// Argument-expression type hints for Java calls, keyed by the callee span (#240).
    call_arg_type_hints: Vec<(TextSpan, Vec<ArgTypeHint>)>,
    /// Java statement labels (`outer:`) and their uses in `break` / `continue` (#439).
    labels: Vec<LabelSummary>,
    /// Lazily maintained `name -> local indices` index, so argument type hints never scan every
    /// local in the file for each identifier argument (#440). The `usize` is how many locals
    /// have been indexed so far; locals are appended during the walk, so the index is extended
    /// on demand and always matches the current prefix of `locals`.
    local_name_index: RefCell<(usize, HashMap<String, Vec<usize>>)>,
}

impl<'a> JavaCtx<'a> {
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

    fn make_fqn(&self, parent_idx: Option<u32>, name: &str) -> String {
        if let Some(pidx) = parent_idx {
            let pf = &self.decls[pidx as usize].fqn;
            if pf.is_empty() {
                name.to_string()
            } else {
                format!("{pf}.{name}")
            }
        } else if self.package.is_empty() {
            name.to_string()
        } else {
            format!("{}.{name}", self.package)
        }
    }

    fn walk_node(&mut self, node: Node, enclosing: Option<u32>) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        match node.kind() {
            "package_declaration" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "scoped_identifier" || ch.kind() == "identifier" {
                        self.package = self.text(ch).replace(|c: char| c.is_whitespace(), "");
                    } else if matches!(ch.kind(), "annotation" | "marker_annotation") {
                        self.walk_node(ch, enclosing);
                    }
                }
            }
            "import_declaration" => self.handle_import(node),
            "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "record_declaration"
            | "annotation_type_declaration" => self.handle_type_decl(node, enclosing),
            "enum_constant" => self.handle_enum_constant(node, enclosing),
            "object_creation_expression" => self.handle_object_creation(node, enclosing),
            "method_declaration" => self.handle_method(node, enclosing),
            "constructor_declaration" => self.handle_constructor(node, enclosing),
            "compact_constructor_declaration" => self.handle_compact_constructor(node, enclosing),
            "explicit_constructor_invocation" => {
                self.handle_explicit_constructor_invocation(node, enclosing)
            }
            "field_declaration" => self.handle_field(node, enclosing),
            // Interface / `@interface` members use different node kinds than class fields.
            "constant_declaration" => self.handle_constant(node, enclosing),
            "annotation_type_element_declaration" => {
                self.handle_annotation_element(node, enclosing)
            }
            "local_variable_declaration" => self.handle_local_var(node, enclosing),
            "try_with_resources_statement" => self.handle_try_with_resources(node, enclosing),
            "enhanced_for_statement" => self.handle_enhanced_for(node, enclosing),
            "catch_clause" => self.handle_catch_clause(node, enclosing),
            "instanceof_expression" => self.handle_instanceof(node, enclosing),
            "labeled_statement" => self.handle_labeled_statement(node, enclosing),
            "break_statement" | "continue_statement" => {
                self.handle_jump_statement(node, enclosing)
            }
            "type_pattern" => self.handle_type_pattern(node, enclosing),
            "record_pattern" => self.handle_record_pattern(node, enclosing),
            "lambda_expression" => self.handle_lambda(node, enclosing),
            "method_reference" => self.handle_method_ref(node, enclosing),
            "method_invocation" => self.handle_method_invocation(node, enclosing),
            "field_access" => self.handle_field_access(node, enclosing),
            "scoped_type_identifier" => self.handle_scoped_type(node, enclosing),
            "switch_expression" => self.handle_switch_expression(node, enclosing),
            "switch_label" => self.handle_switch_label(node, enclosing),
            "type_parameter" => {
                // Emit DeclName on the declared Java type parameter (`class Box<T extends Foo>`) and walk bounds!
                let mut seen_name = false;
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if !seen_name && ch.kind() == "type_identifier" {
                        seen_name = true;
                        self.occurrences.push(IdentOccurrence {
                            name: (self.text(ch).to_string()).into(),
                            span: self.span(ch),
                            kind: OccKind::DeclName,
                            qualifier_chain: Vec::new().into(),
                            enclosing_decl: enclosing,
                            arg_count: None,
                            callee_hint: None,
                            qualifier_segment: false,
                        });
                    } else {
                        self.walk_node(ch, enclosing);
                    }
                }
            }
            "type_identifier" => {
                let name = self.text(node);
                // Java 10+ `var` is inferred, not a real type reference.
                if name != "var" {
                    self.occurrences.push(IdentOccurrence {
                        name: (name.to_string()).into(),
                        span: self.span(node),
                        kind: OccKind::TypeRef,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                }
            }
            "element_value_pair" => {
                // `@Ann(count = 2)`: the element name is a named argument of the annotation,
                // not a plain identifier reference (#291). The annotation type is the callee.
                let key = node.child_by_field_name("key");
                let callee = node
                    .parent()
                    .and_then(|args| args.parent())
                    .filter(|a| matches!(a.kind(), "annotation" | "marker_annotation"))
                    .and_then(|a| a.child_by_field_name("name"))
                    .map(|n| self.text(n).to_string());
                let (callee_hint, callee_qual): (Option<String>, Vec<String>) = match callee {
                    Some(full) => match full.rsplit_once('.') {
                        Some((qual, simple)) => (
                            Some(simple.to_string()),
                            qual.split('.').map(str::to_string).collect(),
                        ),
                        None => (Some(full), Vec::new()),
                    },
                    None => (None, Vec::new()),
                };
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if Some(ch) == key {
                        let name = self.text(ch);
                        if !name.is_empty() {
                            self.occurrences.push(IdentOccurrence {
                                name: (name.to_string()).into(),
                                span: self.span(ch),
                                kind: OccKind::NamedArg,
                                qualifier_chain: (callee_qual.clone()).into(),
                                enclosing_decl: enclosing,
                                arg_count: None,
                                callee_hint: callee_hint.clone().map(Into::into),
                                qualifier_segment: false,
                            });
                        }
                    } else {
                        self.walk_node(ch, enclosing);
                    }
                }
            }
            "annotation" | "marker_annotation" => self.handle_annotation(node, enclosing),
            "identifier" => {
                let name = self.text(node);
                if !name.is_empty() && name != "this" && name != "super" {
                    self.occurrences.push(IdentOccurrence {
                        name: (name.to_string()).into(),
                        span: self.span(node),
                        kind: OccKind::SimpleRef,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: self.switch_subject_hint.as_deref().map(Into::into),
                        qualifier_segment: false,
                    });
                }
            }
            "string_literal" | "line_comment" | "block_comment" => {}
            _ => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    self.walk_node(ch, enclosing);
                }
            }
        }
    }

    fn handle_scoped_type(&mut self, node: Node, enclosing: Option<u32>) {
        // Flatten left-nested `scoped_type_identifier` (e.g. `com.ex.Outer.Inner`, `Outer<T>.Inner`)
        // so each segment carries its exact `qualifier_chain` (preventing `Outer.Inner` from
        // colliding with top-level `Inner`).
        let mut segments: Vec<(String, TextSpan)> = Vec::new();
        self.collect_scoped_type_segments(node, enclosing, &mut segments);
        let mut prefix: Vec<String> = Vec::with_capacity(segments.len());
        let last_idx = segments.len().saturating_sub(1);
        let mut seen_type_segment = false;
        for (i, (name, span)) in segments.into_iter().enumerate() {
            if !name.is_empty() {
                // #234: leading lowercase segments (`java.util` in `java.util.ArrayList`) are
                // package qualifiers, not type references. Keep `TypeRef` for resolution and
                // sampling, but mark them unscored.
                let is_type_like = name.chars().next().is_some_and(|c| c.is_uppercase());
                let qualifier_segment = i < last_idx && !seen_type_segment && !is_type_like;
                if is_type_like {
                    seen_type_segment = true;
                }
                self.occurrences.push(IdentOccurrence {
                    name: (name.clone()).into(),
                    span,
                    kind: OccKind::TypeRef,
                    qualifier_chain: (prefix.clone()).into(),
                    enclosing_decl: enclosing,
                    arg_count: None,
                    callee_hint: None,
                    qualifier_segment,
                });
                prefix.push(name);
            }
        }
    }

    fn handle_switch_expression(&mut self, node: Node, enclosing: Option<u32>) {
        // Only a bare identifier subject (`switch (c)`, `switch (color)`) is inferred; anything
        // more complex stays unresolved rather than guessing a type.
        let mut pc = node.walk();
        let subject = node
            .children(&mut pc)
            .find(|ch| ch.kind() == "parenthesized_expression")
            .and_then(|paren| {
                let mut qc = paren.walk();
                let named: Vec<Node> = paren.children(&mut qc).filter(|ch| ch.is_named()).collect();
                match named.as_slice() {
                    [only] if only.kind() == "identifier" => Some(self.text(*only).to_string()),
                    _ => None,
                }
            });
        let prev = std::mem::replace(&mut self.switch_subject_hint, subject);
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            self.walk_node(ch, enclosing);
        }
        self.switch_subject_hint = prev;
    }

    fn handle_switch_label(&mut self, node: Node, enclosing: Option<u32>) {
        // `case RED:` / `case RED, GREEN:`: only identifiers that are direct children are
        // unqualified enum constants. Nested expressions (`case Color.RED`, `case FOO + 1`)
        // keep their normal resolution and never inherit the enum hint.
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "identifier" {
                self.walk_node(ch, enclosing);
            } else {
                let saved = self.switch_subject_hint.take();
                self.walk_node(ch, enclosing);
                self.switch_subject_hint = saved;
            }
        }
    }

    fn collect_scoped_type_segments(
        &mut self,
        node: Node,
        enclosing: Option<u32>,
        out: &mut Vec<(String, TextSpan)>,
    ) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        match node.kind() {
            "scoped_type_identifier" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "." {
                        continue;
                    }
                    self.collect_scoped_type_segments(ch, enclosing, out);
                }
            }
            "generic_type" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "type_arguments" {
                        self.walk_node(ch, enclosing);
                    } else {
                        self.collect_scoped_type_segments(ch, enclosing, out);
                    }
                }
            }
            "type_identifier" | "identifier" => {
                out.push((self.text(node).to_string(), self.span(node)));
            }
            _ => {
                self.walk_node(node, enclosing);
            }
        }
    }

    fn collect_scoped_ident_segments<'b>(&self, node: Node<'b>, out: &mut Vec<Node<'b>>) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        match node.kind() {
            "scoped_identifier" => {
                if let Some(scope) = node.child_by_field_name("scope") {
                    self.collect_scoped_ident_segments(scope, out);
                }
                if let Some(name) = node.child_by_field_name("name") {
                    out.push(name);
                }
            }
            "identifier" => out.push(node),
            _ => {}
        }
    }

    /// `@Foo.Bar` / `@Nullable`: the annotation type is a type reference, not a bare
    /// `SimpleRef` (which would let a same-named local or member capture it). Only the final
    /// segment is `AnnotationRef`; qualifiers stay `TypeRef`, mirroring Kotlin (#438).
    fn handle_annotation(&mut self, node: Node, enclosing: Option<u32>) {
        let mut name_node = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "annotation_argument_list" {
                self.walk_node(ch, enclosing);
            } else if name_node.is_none() && ch.is_named() {
                name_node = Some(ch);
            }
        }
        let Some(name_node) = name_node else {
            return;
        };
        let mut segs = Vec::new();
        self.collect_scoped_ident_segments(name_node, &mut segs);
        let last_idx = segs.len().saturating_sub(1);
        let mut prefix: Vec<String> = Vec::with_capacity(segs.len());
        let mut seen_type_segment = false;
        for (i, seg) in segs.into_iter().enumerate() {
            let name = self.text(seg).to_string();
            if name.is_empty() {
                continue;
            }
            // #469: leading lowercase segments (`javax.inject` in `@javax.inject.Named`) are
            // package qualifiers, exactly like a dotted type name (#234).
            let is_type_like = name.chars().next().is_some_and(|c| c.is_uppercase());
            let qualifier_segment = i < last_idx && !seen_type_segment && !is_type_like;
            if is_type_like {
                seen_type_segment = true;
            }
            self.occurrences.push(IdentOccurrence {
                name: (name.clone()).into(),
                span: self.span(seg),
                kind: if i < last_idx {
                    OccKind::TypeRef
                } else {
                    OccKind::AnnotationRef
                },
                qualifier_chain: (prefix.clone()).into(),
                enclosing_decl: enclosing,
                arg_count: None,
                callee_hint: None,
                qualifier_segment,
            });
            prefix.push(name);
        }
    }

    fn handle_import(&mut self, node: Node) {
        let raw = self.text(node);
        let is_wildcard = raw.contains(".*");
        let is_static = raw.contains("import static");
        let mut path = String::new();
        let mut seg_nodes: Vec<Node> = Vec::new();

        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "scoped_identifier" || ch.kind() == "identifier" {
                path = self.text(ch).replace(|c: char| c.is_whitespace(), "");
                self.collect_scoped_ident_segments(ch, &mut seg_nodes);
            }
        }
        if !path.is_empty() {
            let last_idx = seg_nodes.len().saturating_sub(1);
            let mut prefix: Vec<String> = Vec::with_capacity(seg_nodes.len());
            for (i, seg) in seg_nodes.into_iter().enumerate() {
                let name = self.text(seg).to_string();
                if !name.is_empty() {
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
                alias: None,
                is_wildcard,
                is_static,
                span: self.span(node),
            });
        }
    }

    /// Java's default access level (no modifier) is package-private. Members declared directly
    /// in an interface or annotation type are the exception: they are implicitly `public`.
    fn default_visibility(&self, node: Node) -> Visibility {
        let mut cur = node.parent();
        while let Some(p) = cur {
            match p.kind() {
                "interface_declaration" | "annotation_type_declaration" => {
                    return Visibility::Public;
                }
                "class_declaration" | "enum_declaration" | "record_declaration" => break,
                _ => {}
            }
            cur = p.parent();
        }
        Visibility::Internal
    }

    fn extract_mods(&self, node: Node) -> (Visibility, DeclModifiers, bool) {
        let mut vis = self.default_visibility(node);
        let mut mods = DeclModifiers::default();
        let mut is_final = false;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "modifiers" {
                let mut mc = ch.walk();
                for m in ch.children(&mut mc) {
                    if matches!(m.kind(), "marker_annotation" | "annotation") {
                        let ann = self.text(m).trim();
                        if ann == "@Override" || ann.ends_with(".Override") {
                            mods.is_override = true;
                        }
                        if ann == "@Deprecated"
                            || ann.starts_with("@Deprecated(")
                            || ann.contains(".Deprecated")
                        {
                            mods.is_deprecated = true;
                        }
                    } else {
                        match self.text(m).trim() {
                            "public" => vis = Visibility::Public,
                            "private" => vis = Visibility::Private,
                            "protected" => vis = Visibility::Protected,
                            "abstract" => mods.is_abstract = true,
                            "static" => mods.is_static = true,
                            "sealed" => mods.is_sealed = true,
                            "final" => is_final = true,
                            _ => {}
                        }
                    }
                }
            }
        }
        (vis, mods, is_final)
    }

    fn handle_type_decl(&mut self, node: Node, enclosing: Option<u32>) {
        let (vis, mut mods, _) = self.extract_mods(node);
        let kind = match node.kind() {
            "interface_declaration" => DeclKind::Interface,
            "enum_declaration" => DeclKind::EnumClass,
            "annotation_type_declaration" => DeclKind::AnnotationClass,
            _ => DeclKind::Class,
        };
        if enclosing.is_some() && !mods.is_static && kind == DeclKind::Class {
            let enclosing_kind = enclosing
                .and_then(|idx| self.decls.get(idx as usize))
                .map(|d| d.kind);
            // Nested records and member classes of interfaces/annotation types are implicitly
            // static (JLS 8.10, 9.5), so they must not inherit an enclosing instance. A local
            // class in an instance method has a method as its immediate parent and stays inner.
            let implicitly_static = node.kind() == "record_declaration"
                || matches!(
                    enclosing_kind,
                    Some(DeclKind::Interface) | Some(DeclKind::AnnotationClass)
                );
            if !implicitly_static {
                mods.is_inner = true;
            }
        }
        let Some(name_node) = node.child_by_field_name("name") else {
            // Malformed header: still index the body so recovered members are not lost.
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if matches!(ch.kind(), "class_body" | "ERROR") {
                    self.walk_node(ch, enclosing);
                }
            }
            return;
        };
        let name = self.text(name_node).to_string();
        if name.is_empty() {
            // Guardrail: never emit an empty-name declaration; keep indexing the body instead.
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if matches!(ch.kind(), "class_body" | "ERROR") {
                    self.walk_node(ch, enclosing);
                }
            }
            return;
        }
        let name_span = self.span(name_node);
        let fqn = self.make_fqn(enclosing, &name);

        let mut supertypes = Vec::new();
        if let Some(sc) = node.child_by_field_name("superclass") {
            collect_java_type_names(sc, self.bytes, &mut supertypes);
        }
        if let Some(ifaces) = node.child_by_field_name("interfaces") {
            collect_java_type_names(ifaces, self.bytes, &mut supertypes);
        }
        // `extends_interfaces` on Java interfaces
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "extends_interfaces" {
                collect_java_type_names(ch, self.bytes, &mut supertypes);
            }
        }

        let (type_params, type_param_spans) = self.extract_java_type_params(node);

        // Java records: components are canonical-constructor params + accessor members.
        let mut record_params: Vec<ParamSummary> = Vec::new();
        let mut record_components: Vec<(String, Node)> = Vec::new();
        let params_node = if node.kind() == "record_declaration" {
            node.child_by_field_name("parameters")
        } else {
            None
        };
        if let Some(params) = params_node {
            let mut pc = params.walk();
            for fp in params.children(&mut pc) {
                if fp.kind() != "formal_parameter" {
                    continue;
                }
                let ty = fp
                    .child_by_field_name("type")
                    .map(|t| self.text(t).trim().to_string())
                    .unwrap_or_else(|| "Object".to_string());
                if let Some(nn) = fp.child_by_field_name("name") {
                    let nm = self.text(nn).to_string();
                    record_params.push(ParamSummary {
                        name: nm.clone(),
                        type_ref: Some(ty),
                        has_default: false,
                        is_vararg: false,
                        span: self.span(nn),
                    });
                    record_components.push((nm, fp));
                }
            }
        }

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
            params: record_params,
            return_type: None,
            init_hint: None,
            supertypes,
            doc: None,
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

        // #469: a record component whose accessor is declared explicitly in the body must not
        // also get a synthesized accessor declaration with the same FQN.
        let explicit_record_accessors: Vec<String> = if node.kind() == "record_declaration" {
            node.child_by_field_name("body")
                .map(|body| {
                    let mut names = Vec::new();
                    let mut bc = body.walk();
                    for m in body.children(&mut bc) {
                        if m.kind() != "method_declaration" {
                            continue;
                        }
                        let (Some(nn), Some(params)) = (
                            m.child_by_field_name("name"),
                            m.child_by_field_name("parameters"),
                        ) else {
                            continue;
                        };
                        let mut pc = params.walk();
                        let has_params = params
                            .children(&mut pc)
                            .any(|p| matches!(p.kind(), "formal_parameter" | "spread_parameter"));
                        if !has_params {
                            names.push(self.text(nn).to_string());
                        }
                    }
                    names
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let record_fqn = self.decls[decl_idx as usize].fqn.clone();
        for (cname, fp) in record_components {
            if let Some(ty_node) = fp.child_by_field_name("type") {
                self.walk_node(ty_node, Some(decl_idx));
            }
            // Annotations / modifiers on a record component (`record R(@JsonProperty("x") int a)`)
            // are not part of the component type, and the header's `formal_parameters` node is
            // skipped after this loop, so walk them here (#438).
            let mut fc = fp.walk();
            for sub in fp.children(&mut fc) {
                if sub.kind() == "modifiers" {
                    self.walk_node(sub, Some(decl_idx));
                }
            }
            if explicit_record_accessors.iter().any(|n| *n == cname) {
                continue;
            }
            let Some(nn) = fp.child_by_field_name("name") else {
                continue;
            };
            let ty = self
                .decls
                .get(decl_idx as usize)
                .and_then(|d| d.params.iter().find(|p| p.name == cname))
                .and_then(|p| p.type_ref.clone())
                .unwrap_or_else(|| "Object".to_string());
            let span = self.span(nn);
            let cidx = self.decls.len() as u32;
            self.decls.push(DeclSummary {
                name: cname.clone(),
                fqn: format!("{record_fqn}.{cname}"),
                kind: DeclKind::Function,
                visibility: Visibility::Public,
                modifiers: DeclModifiers::default(),
                parent_idx: Some(decl_idx),
                receiver_type: None,
                type_params: Vec::new(),
                type_param_spans: Vec::new(),
                params: Vec::new(),
                return_type: Some(ty),
                init_hint: None,
                supertypes: Vec::new(),
                doc: None,
                name_span: span,
                full_span: self.span(fp),
                context_receivers: Vec::new(),
            });
            self.occurrences.push(IdentOccurrence {
                name: (cname).into(),
                span,
                kind: OccKind::DeclName,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: Some(cidx),
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            });
        }

        let params_id = params_node.map(|n| n.id());
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.id() != name_node.id() && Some(ch.id()) != params_id {
                self.walk_node(ch, Some(decl_idx));
            }
        }
    }

    /// True when the pattern at `node` sits under a `!` (e.g. `if (!(o instanceof Foo f))`).
    fn pattern_is_negated(&self, node: Node) -> bool {
        let mut cur = node.parent();
        while let Some(p) = cur {
            if p.kind() == "unary_expression" {
                let mut c = p.walk();
                if p.children(&mut c).any(|ch| ch.kind() == "!") {
                    return true;
                }
            }
            if matches!(
                p.kind(),
                "if_statement"
                    | "while_statement"
                    | "do_statement"
                    | "for_statement"
                    | "enhanced_for_statement"
                    | "switch_rule"
                    | "switch_block_statement_group"
                    | "switch_expression"
                    | "guard"
                    | "block"
                    | "method_declaration"
                    | "constructor_declaration"
                    | "lambda_expression"
            ) {
                return false;
            }
            cur = p.parent();
        }
        false
    }

    /// Conservative JLS 16 "cannot complete normally" check used for flow-scoped patterns.
    fn statement_cannot_complete_normally(&self, node: Node) -> bool {
        match node.kind() {
            "return_statement" | "throw_statement" | "break_statement" | "continue_statement"
            | "yield_statement" => true,
            "block" => {
                let mut c = node.walk();
                let last = node
                    .children(&mut c)
                    .filter(|ch| {
                        ch.is_named() && !matches!(ch.kind(), "line_comment" | "block_comment")
                    })
                    .last();
                last.map_or(false, |l| self.statement_cannot_complete_normally(l))
            }
            "if_statement" => {
                let cons = node.child_by_field_name("consequence");
                let alt = node.child_by_field_name("alternative");
                match (cons, alt) {
                    (Some(c), Some(a)) => {
                        self.statement_cannot_complete_normally(c)
                            && self.statement_cannot_complete_normally(a)
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// Span from the end of `after` to the end of `container` (rest of the enclosing block).
    fn remainder_span(&self, after: Node, container: Node) -> TextSpan {
        let start = after.end_position();
        let end = container.end_position();
        TextSpan {
            start_byte: after.end_byte() as u32,
            end_byte: container.end_byte() as u32,
            start_line: start.row as u32,
            start_col: start.column as u32,
            end_line: end.row as u32,
            end_col: end.column as u32,
        }
    }

    fn pattern_scope_span(&self, node: Node) -> TextSpan {
        // #469: `!(x instanceof Foo f) && y` negates only one operand: the pattern is not
        // definitely matched when the whole condition fails, so it must not claim the rest of
        // the block. Only a negation of the entire condition does.
        let negated = self.pattern_is_negated(node) && self.negation_applies_to_whole_condition(node);
        let mut cur = node.parent();
        while let Some(p) = cur {
            if p.kind() == "if_statement" {
                let cons = p.child_by_field_name("consequence");
                if negated {
                    // `if (!(x instanceof T t)) return; ... t ...`: the pattern is definitely
                    // matched for the rest of the block (JLS 16), not just the then-branch.
                    if let Some(cons) = cons {
                        if self.statement_cannot_complete_normally(cons) {
                            if let Some(container) = p.parent() {
                                if container.kind() == "block" {
                                    return self.remainder_span(p, container);
                                }
                            }
                            return self.span(p);
                        }
                    }
                    if let Some(alt) = p.child_by_field_name("alternative") {
                        return self.span(alt);
                    }
                }
                // `if (o instanceof Foo f && f.bar())`: the pattern is in scope for the rest
                // of the condition, and in the consequence only when the condition's truth
                // definitely implies it matched (#439).
                let (extent_end, definitely_matched) = self.pattern_condition_extent(node);
                let end = if definitely_matched {
                    cons.unwrap_or(extent_end)
                } else {
                    extent_end
                };
                return self.span_between(node, end);
            }
            if matches!(
                p.kind(),
                "while_statement"
                    | "do_statement"
                    | "for_statement"
                    | "enhanced_for_statement"
                    | "switch_rule"
                    | "switch_block_statement_group"
                    | "switch_expression"
                    | "guard"
            ) {
                return self.span(p);
            }
            if matches!(
                p.kind(),
                "block" | "method_declaration" | "constructor_declaration" | "lambda_expression"
            ) {
                // No control-flow statement owns the pattern: JLS 16 bounds the binding by the
                // expression that establishes the match, never by the rest of the block.
                let (extent_end, _) = self.pattern_condition_extent(node);
                return self.span_between(node, extent_end);
            }
            cur = p.parent();
        }
        self.span(node)
    }

    /// True when the nearest enclosing `!` negates the whole condition of its `if`/`while`,
    /// rather than one operand of a `&&`/`||` expression.
    fn negation_applies_to_whole_condition(&self, node: Node) -> bool {
        let mut cur = node;
        let mut neg: Option<Node> = None;
        while let Some(p) = cur.parent() {
            if p.kind() == "unary_expression" {
                let mut c = p.walk();
                if p.children(&mut c).any(|ch| ch.kind() == "!") {
                    neg = Some(p);
                    break;
                }
            }
            if matches!(
                p.kind(),
                "if_statement"
                    | "while_statement"
                    | "do_statement"
                    | "for_statement"
                    | "enhanced_for_statement"
                    | "switch_rule"
                    | "switch_block_statement_group"
                    | "switch_expression"
                    | "guard"
                    | "block"
                    | "method_declaration"
                    | "constructor_declaration"
                    | "lambda_expression"
            ) {
                break;
            }
            cur = p;
        }
        let Some(neg) = neg else { return false };
        let mut cur = neg;
        while let Some(p) = cur.parent() {
            match p.kind() {
                "parenthesized_expression" => cur = p,
                "if_statement" => {
                    return p
                        .child_by_field_name("condition")
                        .is_some_and(|c| c.id() == cur.id())
                }
                _ => return false,
            }
        }
        false
    }

    /// Extent of the condition in which a pattern is in scope, and whether the enclosing
    /// condition being true definitely implies the pattern matched. `&&` extends the extent to
    /// its right operand (JLS 6.3.1); `||` / `!` make definite matching conservative.
    fn pattern_condition_extent<'b>(&self, node: Node<'b>) -> (Node<'b>, bool) {
        let mut cur = node;
        let mut end = node;
        let mut definitely_matched = true;
        while let Some(p) = cur.parent() {
            match p.kind() {
                "parenthesized_expression" => cur = p,
                "unary_expression" => {
                    let mut c = p.walk();
                    if p.children(&mut c).any(|ch| ch.kind() == "!") {
                        definitely_matched = false;
                    }
                    cur = p;
                }
                "binary_expression" => {
                    let op = p
                        .child_by_field_name("operator")
                        .map(|o| self.text(o))
                        .unwrap_or("");
                    match op {
                        "&&" => {
                            if definitely_matched {
                                end = p;
                            }
                            cur = p;
                        }
                        "||" => {
                            definitely_matched = false;
                            cur = p;
                        }
                        _ => break,
                    }
                }
                "if_statement"
                | "while_statement"
                | "do_statement"
                | "for_statement"
                | "enhanced_for_statement"
                | "switch_rule"
                | "switch_block_statement_group"
                | "switch_expression"
                | "guard"
                | "block"
                | "method_declaration"
                | "constructor_declaration"
                | "lambda_expression" => break,
                _ => cur = p,
            }
        }
        (end, definitely_matched)
    }

    fn span_between<'b>(&self, start: Node<'b>, end: Node<'b>) -> TextSpan {
        let s = start.start_position();
        let e = end.end_position();
        TextSpan {
            start_byte: start.start_byte() as u32,
            end_byte: end.end_byte() as u32,
            start_line: s.row as u32,
            start_col: s.column as u32,
            end_line: e.row as u32,
            end_col: e.column as u32,
        }
    }

    fn push_pattern_binding(
        &mut self,
        name_node: Node,
        declared_type: Option<String>,
        scope_span: TextSpan,
        enclosing: Option<u32>,
    ) {
        let name = self.text(name_node).to_string();
        if name.is_empty() || name == "_" {
            return;
        }
        let span = self.span(name_node);
        self.locals.push(LocalBinding {
            name: name.clone(),
            decl_span: span,
            scope_span,
            visible_from_byte: name_node.end_byte() as u32,
            declared_type,
            init_hint: None,
            is_param: false,
            is_implicit: false,
            is_mutable: false,
            allowed_spans: Vec::new(),
        });
        self.occurrences.push(IdentOccurrence {
            name: name.into(),
            span,
            kind: OccKind::DeclName,
            qualifier_chain: Vec::new().into(),
            enclosing_decl: enclosing,
            arg_count: None,
            callee_hint: None,
            qualifier_segment: false,
        });
    }

    /// `outer: for (...) { break outer; }`: record the label declaration and skip its
    /// identifier, which is not an ordinary variable reference (#439).
    fn handle_labeled_statement(&mut self, node: Node, enclosing: Option<u32>) {
        let mut label_id = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if label_id.is_none() && ch.kind() == "identifier" {
                label_id = Some(ch.id());
                self.labels.push(LabelSummary {
                    name: self.text(ch).to_string(),
                    span: self.span(ch),
                    scope_span: self.span(node),
                    is_declaration: true,
                });
            }
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if Some(ch.id()) != label_id {
                self.walk_node(ch, enclosing);
            }
        }
    }

    /// `break outer;` / `continue outer;`: the identifier is a label use, not a `SimpleRef`.
    fn handle_jump_statement(&mut self, node: Node, enclosing: Option<u32>) {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "identifier" {
                self.labels.push(LabelSummary {
                    name: self.text(ch).to_string(),
                    span: self.span(ch),
                    scope_span: self.span(ch),
                    is_declaration: false,
                });
            } else {
                self.walk_node(ch, enclosing);
            }
        }
    }

    /// `x instanceof Foo f` / `case Foo f ->`
    /// `x instanceof Foo f` (pattern variable is the `name` field of the expression).
    fn handle_instanceof(&mut self, node: Node, enclosing: Option<u32>) {
        let scope = self.pattern_scope_span(node);
        let ty = node
            .child_by_field_name("right")
            .map(|t| self.text(t).trim().to_string());
        if let Some(l) = node.child_by_field_name("left") {
            self.walk_node(l, enclosing);
        }
        if let Some(r) = node.child_by_field_name("right") {
            self.walk_node(r, enclosing);
        }
        if let Some(pat) = node.child_by_field_name("pattern") {
            self.walk_node(pat, enclosing);
        }
        if let Some(nn) = node.child_by_field_name("name") {
            self.push_pattern_binding(nn, ty, scope, enclosing);
        }
    }

    fn handle_type_pattern(&mut self, node: Node, enclosing: Option<u32>) {
        let scope = self.pattern_scope_span(node);
        let mut ty: Option<String> = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "identifier" => self.push_pattern_binding(ch, ty.clone(), scope, enclosing),
                _ => {
                    if ty.is_none() && ch.is_named() {
                        let t = self.text(ch).trim().to_string();
                        ty = if t == "var" { None } else { Some(t) };
                    }
                    self.walk_node(ch, enclosing);
                }
            }
        }
    }

    /// `x instanceof User(String name, int age)` / `case User(var name) ->`
    /// The FIRST child of `record_pattern` is the record type; bindings live in `record_pattern_body`.
    fn handle_record_pattern(&mut self, node: Node, enclosing: Option<u32>) {
        let scope = self.pattern_scope_span(node);
        let mut seen_type = false;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "generic_type" | "scoped_type_identifier" => {
                    seen_type = true;
                    self.walk_node(ch, enclosing);
                }
                "identifier" if !seen_type => {
                    seen_type = true;
                    self.occurrences.push(IdentOccurrence {
                        name: (self.text(ch).to_string()).into(),
                        span: self.span(ch),
                        kind: OccKind::TypeRef,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                }
                "record_pattern_body" => {
                    let mut bc = ch.walk();
                    for comp in ch.children(&mut bc) {
                        if comp.kind() == "record_pattern_component" {
                            let mut ty: Option<String> = None;
                            let mut cc = comp.walk();
                            for sub in comp.children(&mut cc) {
                                match sub.kind() {
                                    "identifier" => {
                                        self.push_pattern_binding(sub, ty.clone(), scope, enclosing)
                                    }
                                    "underscore_pattern" => {}
                                    "record_pattern" => self.walk_node(sub, enclosing),
                                    _ => {
                                        if ty.is_none() && sub.is_named() {
                                            let t = self.text(sub).trim().to_string();
                                            ty = if t == "var" { None } else { Some(t) };
                                        }
                                        self.walk_node(sub, enclosing);
                                    }
                                }
                            }
                        } else {
                            self.walk_node(comp, enclosing);
                        }
                    }
                }
                _ => self.walk_node(ch, enclosing),
            }
        }
    }

    fn handle_enum_constant(&mut self, node: Node, enclosing: Option<u32>) {
        let Some(nn) = node.child_by_field_name("name") else {
            return;
        };
        let name = self.text(nn).to_string();
        let name_span = self.span(nn);
        let fqn = self.make_fqn(enclosing, &name);
        let parent_type = enclosing.map(|p| self.decls[p as usize].name.clone());
        let decl_idx = self.decls.len() as u32;
        self.decls.push(DeclSummary {
            name: name.clone(),
            fqn,
            kind: DeclKind::EnumEntry,
            visibility: Visibility::Public,
            modifiers: DeclModifiers {
                is_static: true,
                ..Default::default()
            },
            parent_idx: enclosing,
            receiver_type: None,
            type_params: Vec::new(),
            type_param_spans: Vec::new(),
            params: Vec::new(),
            return_type: parent_type.clone(),
            init_hint: None,
            supertypes: Vec::new(),
            doc: None,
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
        // #468: `RED(255, 0, 0)` is a constructor call of the enum type. Emit it so positional
        // parameter hints and constructor references work, keeping the constant's DeclName as
        // the first occurrence on that span (rename dedups identical spans by that name).
        if let (Some(ty_name), Some(args)) = (parent_type, node.child_by_field_name("arguments"))
        {
            let arg_count = count_java_args(args);
            if arg_count > 0 {
                self.record_call_arg_hints(name_span, self.infer_java_call_arg_hints(Some(args)));
                self.occurrences.push(IdentOccurrence {
                    name: ty_name.into(),
                    span: name_span,
                    kind: OccKind::Call,
                    qualifier_chain: Vec::new().into(),
                    enclosing_decl: enclosing,
                    arg_count: Some(arg_count),
                    callee_hint: None,
                    qualifier_segment: false,
                });
            }
        }
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.id() != nn.id() {
                self.walk_node(ch, Some(decl_idx));
            }
        }
    }

    /// `new SomeType(args) { ... }` introduces an anonymous class whose body members belong to
    /// that anonymous type (subtype of the instantiated type), NOT to the enclosing method.
    fn handle_object_creation(&mut self, node: Node, enclosing: Option<u32>) {
        let mut type_node = None;
        let mut body = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "class_body" => body = Some(ch),
                k if type_node.is_none()
                    && (k == "type_identifier"
                        || k == "generic_type"
                        || k == "scoped_type_identifier") =>
                {
                    type_node = Some(ch)
                }
                _ => {}
            }
        }
        let (Some(ty), Some(body)) = (type_node, body) else {
            // No anonymous body: ordinary `new Foo(args)` expression.
            // Emit a Call occurrence for the constructor invocation so inlay hints can see it;
            // the plain type walk below only produces TypeRef occurrences (#92).
            if let Some(ty_node) = type_node {
                self.emit_java_object_creation_call(node, ty_node, enclosing);
            }
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                self.walk_node(ch, enclosing);
            }
            return;
        };

        self.emit_java_object_creation_call(node, ty, enclosing);

        let mut supertypes = Vec::new();
        collect_java_type_names(ty, self.bytes, &mut supertypes);
        let base = supertypes
            .last()
            .map(|s| s.rsplit('.').next().unwrap_or(s).to_string())
            .unwrap_or_else(|| "Anonymous".to_string());
        self.anon_counter += 1;
        let name = format!("{base}$anon{}", self.anon_counter);
        let fqn = self.make_fqn(enclosing, &name);
        let decl_idx = self.decls.len() as u32;
        let body_span = self.span(body);
        self.decls.push(DeclSummary {
            name,
            fqn,
            kind: DeclKind::Class,
            visibility: Visibility::Public,
            modifiers: DeclModifiers {
                is_inner: true,
                ..DeclModifiers::default()
            },
            parent_idx: enclosing,
            receiver_type: None,
            type_params: Vec::new(),
            type_param_spans: Vec::new(),
            params: Vec::new(),
            return_type: None,
            init_hint: None,
            supertypes,
            doc: None,
            name_span: body_span,
            full_span: self.span(node),
            context_receivers: Vec::new(),
        });

        // Walk the instantiated type & constructor arguments in the anonymous type's context,
        // then the body members as members of the anonymous type.
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.id() == body.id() {
                continue;
            }
            self.walk_node(ch, Some(decl_idx));
        }
        let mut bc = body.walk();
        for member in body.children(&mut bc) {
            self.walk_node(member, Some(decl_idx));
        }
    }

    fn emit_java_object_creation_call(&mut self, node: Node, ty: Node, enclosing: Option<u32>) {
        let mut segs: Vec<(String, TextSpan)> = Vec::new();
        self.collect_java_type_segments(ty, &mut segs);
        let Some((name, span)) = segs.pop() else {
            return;
        };
        let qualifier_chain: Vec<String> = segs.into_iter().map(|(n, _)| n).collect();
        let args = node.child_by_field_name("arguments");
        let arg_count = args.map(count_java_args);
        self.record_call_arg_hints(span, self.infer_java_call_arg_hints(args));
        self.occurrences.push(IdentOccurrence {
            name: name.into(),
            span,
            kind: if qualifier_chain.is_empty() {
                OccKind::Call
            } else {
                OccKind::MemberCall
            },
            qualifier_chain: qualifier_chain.into(),
            enclosing_decl: enclosing,
            arg_count,
            callee_hint: None,
            qualifier_segment: false,
        });
    }

    fn collect_java_type_segments(&self, node: Node, out: &mut Vec<(String, TextSpan)>) {
        let Some(_depth) = CstDepthGuard::enter() else {
            return;
        };
        match node.kind() {
            "scoped_type_identifier" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "." {
                        continue;
                    }
                    self.collect_java_type_segments(ch, out);
                }
            }
            "generic_type" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() != "type_arguments" {
                        self.collect_java_type_segments(ch, out);
                    }
                }
            }
            "type_identifier" | "identifier" => {
                out.push((self.text(node).to_string(), self.span(node)));
            }
            // #468: array types (`String[]::new`, `int[]::new`) and primitive element types
            // contribute their element type to the chain.
            "array_type" => {
                if let Some(el) = node.child_by_field_name("element") {
                    self.collect_java_type_segments(el, out);
                }
            }
            "integral_type" | "floating_point_type" | "boolean_type" | "void_type" => {
                out.push((self.text(node).to_string(), self.span(node)));
            }
            // `java.util.function.Supplier::new`: the lhs is a field access expression, not a
            // `_type` node, so keep each segment's exact span instead of the whole lhs span.
            "field_access" => {
                if let Some(o) = node.child_by_field_name("object") {
                    self.collect_java_type_segments(o, out);
                }
                if let Some(f) = node.child_by_field_name("field") {
                    out.push((self.text(f).to_string(), self.span(f)));
                }
            }
            _ => {}
        }
    }

    fn handle_method(&mut self, node: Node, enclosing: Option<u32>) {
        let (vis, mods, _) = self.extract_mods(node);
        let Some(nn) = node.child_by_field_name("name") else {
            // Malformed header: still index parameters and the body.
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                match ch.kind() {
                    "formal_parameters" => self.walk_formal_params_refs(ch, enclosing),
                    "block" | "ERROR" => self.walk_node(ch, enclosing),
                    _ => {}
                }
            }
            return;
        };
        let name = self.text(nn).to_string();
        if name.is_empty() {
            // `void ()` parses with a MISSING name: keep parameters/body indexed, emit no decl.
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                match ch.kind() {
                    "formal_parameters" => self.walk_formal_params_refs(ch, enclosing),
                    "block" | "ERROR" => self.walk_node(ch, enclosing),
                    _ => {}
                }
            }
            return;
        }
        let name_span = self.span(nn);
        let full_span = self.span(node);
        let fqn = self.make_fqn(enclosing, &name);
        let ret = node
            .child_by_field_name("type")
            .map(|t| self.text(t).trim().to_string());
        let params = node
            .child_by_field_name("parameters")
            .map(|p| self.extract_formal_params(p))
            .unwrap_or_default();

        let (type_params, type_param_spans) = self.extract_java_type_params(node);

        let decl_idx = self.decls.len() as u32;
        self.decls.push(DeclSummary {
            name: name.clone(),
            fqn,
            kind: DeclKind::Function,
            visibility: vis,
            modifiers: mods,
            parent_idx: enclosing,
            receiver_type: None,
            type_params,
            type_param_spans,
            params: params.clone(),
            return_type: ret,
            init_hint: None,
            supertypes: Vec::new(),
            doc: None,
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
            if ch.id() == nn.id() {
                continue;
            }
            if ch.kind() == "formal_parameters" {
                self.walk_formal_params_refs(ch, Some(decl_idx));
            } else {
                self.walk_node(ch, Some(decl_idx));
            }
        }
    }

    fn handle_constructor(&mut self, node: Node, enclosing: Option<u32>) {
        let (vis, mods, _) = self.extract_mods(node);
        let full_span = self.span(node);
        let nn = node.child_by_field_name("name");
        let name = nn
            .map(|n| self.text(n).to_string())
            .or_else(|| {
                enclosing
                    .and_then(|p| self.decls.get(p as usize))
                    .map(|d| d.name.clone())
            })
            .unwrap_or_else(|| "constructor".to_string());
        let name_span = nn.map(|n| self.span(n)).unwrap_or(full_span);
        let fqn = enclosing
            .and_then(|p| self.decls.get(p as usize))
            .map(|d| d.fqn.clone())
            .unwrap_or_else(|| self.make_fqn(enclosing, &name));
        let params = node
            .child_by_field_name("parameters")
            .map(|p| self.extract_formal_params(p))
            .unwrap_or_default();
        let (type_params, type_param_spans) = self.extract_java_type_params(node);
        let decl_idx = self.decls.len() as u32;
        self.decls.push(DeclSummary {
            name: name.clone(),
            fqn,
            kind: DeclKind::Constructor,
            visibility: vis,
            modifiers: mods,
            parent_idx: enclosing,
            receiver_type: None,
            type_params,
            type_param_spans,
            params: params.clone(),
            return_type: Some(name.clone()),
            init_hint: None,
            supertypes: Vec::new(),
            doc: None,
            name_span,
            full_span,
            context_receivers: Vec::new(),
        });
        if nn.is_some() {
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
        let nn_id = nn.map(|n| n.id());
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if Some(ch.id()) == nn_id {
                continue;
            }
            if ch.kind() == "formal_parameters" {
                self.walk_formal_params_refs(ch, Some(decl_idx));
            } else {
                self.walk_node(ch, Some(decl_idx));
            }
        }
    }

    /// `record Data(int a, String b) { public Data { ... } }`: the compact constructor has no
    /// parameter list in the CST, but its body can see all record components as parameters.
    fn handle_compact_constructor(&mut self, node: Node, enclosing: Option<u32>) {
        let full_span = self.span(node);
        let nn = node.child_by_field_name("name");
        let name = nn
            .map(|n| self.text(n).to_string())
            .or_else(|| {
                enclosing
                    .and_then(|p| self.decls.get(p as usize))
                    .map(|d| d.name.clone())
            })
            .unwrap_or_else(|| "constructor".to_string());
        let name_span = nn.map(|n| self.span(n)).unwrap_or(full_span);
        let fqn = enclosing
            .and_then(|p| self.decls.get(p as usize))
            .map(|d| d.fqn.clone())
            .unwrap_or_else(|| self.make_fqn(enclosing, &name));
        let params = enclosing
            .and_then(|p| self.decls.get(p as usize))
            .map(|d| d.params.clone())
            .unwrap_or_default();
        let (type_params, type_param_spans) = self.extract_java_type_params(node);
        let decl_idx = self.decls.len() as u32;
        self.decls.push(DeclSummary {
            name: name.clone(),
            fqn,
            kind: DeclKind::Constructor,
            visibility: Visibility::Public,
            modifiers: DeclModifiers::default(),
            parent_idx: enclosing,
            receiver_type: None,
            type_params,
            type_param_spans,
            params: params.clone(),
            return_type: Some(name.clone()),
            init_hint: None,
            supertypes: Vec::new(),
            doc: None,
            name_span,
            full_span,
            context_receivers: Vec::new(),
        });
        if nn.is_some() {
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
        // Bind the implicit parameters in the compact constructor body. The declaration site is
        // the record component in the header (there is no separate parameter token in the body).
        if let Some(body) = node.child_by_field_name("body") {
            let body_span = self.span(body);
            for p in &params {
                self.locals.push(LocalBinding {
                    name: p.name.clone(),
                    decl_span: p.span,
                    scope_span: body_span,
                    visible_from_byte: body_span.start_byte,
                    declared_type: p.type_ref.clone(),
                    init_hint: None,
                    is_param: true,
                    // The binding has no parameter token of its own in the body; its declaration
                    // is the record component. Mark it implicit so rename refuses instead of
                    // renaming only the body uses and leaving the component/accessor behind.
                    is_implicit: true,
                    is_mutable: false,
                    allowed_spans: Vec::new(),
                });
            }
        }
        let nn_id = nn.map(|n| n.id());
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if Some(ch.id()) == nn_id {
                continue;
            }
            self.walk_node(ch, Some(decl_idx));
        }
    }

    /// `super(x)` / `this(x)` constructor delegation. The existing resolver already handles
    /// `Call` occurrences named `super`/`this` (Kotlin #114), so emit the Java keyword occurrence.
    fn handle_explicit_constructor_invocation(&mut self, node: Node, enclosing: Option<u32>) {
        let mut ctor_kw = None;
        let mut args = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            match ch.kind() {
                "super" | "this" => ctor_kw = Some(ch),
                "argument_list" => args = Some(ch),
                _ => {}
            }
        }
        if let Some(kw) = ctor_kw {
            self.occurrences.push(IdentOccurrence {
                name: (self.text(kw).to_string()).into(),
                span: self.span(kw),
                kind: OccKind::Call,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: enclosing,
                arg_count: args.map(count_java_args),
                callee_hint: None,
                qualifier_segment: false,
            });
        }
        let kw_id = ctor_kw.map(|k| k.id());
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if Some(ch.id()) != kw_id {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn walk_formal_params_refs(&mut self, node: Node, enclosing: Option<u32>) {
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "formal_parameter" || ch.kind() == "spread_parameter" {
                let name_id = ch.child_by_field_name("name").map(|n| n.id());
                let mut pc = ch.walk();
                for sub in ch.children(&mut pc) {
                    if Some(sub.id()) == name_id {
                        continue;
                    }
                    if sub.kind() == "variable_declarator" {
                        // `spread_parameter` (`String... args`) has no `name` field: the name
                        // lives inside a `variable_declarator`, so skip it there instead of
                        // emitting a duplicate `SimpleRef` next to the parameter's `DeclName`.
                        let inner_name = sub.child_by_field_name("name").map(|n| n.id());
                        let mut vc = sub.walk();
                        for vsub in sub.children(&mut vc) {
                            if Some(vsub.id()) != inner_name {
                                self.walk_node(vsub, enclosing);
                            }
                        }
                    } else {
                        self.walk_node(sub, enclosing);
                    }
                }
            } else {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn handle_field(&mut self, node: Node, enclosing: Option<u32>) {
        self.handle_field_decl(node, enclosing, false);
    }

    /// Interface `constant_declaration` (also legal inside `annotation_type_body`): every field is
    /// implicitly `public static final`, so it is indexed as a non-mutable static member.
    fn handle_constant(&mut self, node: Node, enclosing: Option<u32>) {
        self.handle_field_decl(node, enclosing, true);
    }

    /// `@interface` element, e.g. `int count() default 0;`. Modeled as a method-like member so
    /// named annotation arguments (`@Marker(count = 2)`) resolve to it.
    fn handle_annotation_element(&mut self, node: Node, enclosing: Option<u32>) {
        let (vis, mut mods, _) = self.extract_mods(node);
        // Elements are implicitly abstract.
        mods.is_abstract = true;
        let Some(nn) = node.child_by_field_name("name") else {
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if ch.kind() == "ERROR" {
                    self.walk_node(ch, enclosing);
                }
            }
            return;
        };
        let name = self.text(nn).to_string();
        if name.is_empty() {
            return;
        }
        let name_span = self.span(nn);
        let fqn = self.make_fqn(enclosing, &name);
        let ret = node
            .child_by_field_name("type")
            .map(|t| self.text(t).trim().to_string());
        let decl_idx = self.decls.len() as u32;
        self.decls.push(DeclSummary {
            name: name.clone(),
            fqn,
            kind: DeclKind::Function,
            visibility: vis,
            modifiers: mods,
            parent_idx: enclosing,
            receiver_type: None,
            type_params: Vec::new(),
            type_param_spans: Vec::new(),
            params: Vec::new(),
            return_type: ret,
            init_hint: None,
            supertypes: Vec::new(),
            doc: None,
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
            if ch.id() != nn.id() {
                self.walk_node(ch, Some(decl_idx));
            }
        }
    }

    fn handle_field_decl(
        &mut self,
        node: Node,
        enclosing: Option<u32>,
        is_interface_constant: bool,
    ) {
        let (vis, mut mods, is_final) = self.extract_mods(node);
        mods.is_mutable = !is_final;
        if is_interface_constant {
            mods.is_static = true;
            mods.is_mutable = false;
        }
        let ty = node
            .child_by_field_name("type")
            .map(|t| self.text(t).trim().to_string());
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "variable_declarator" {
                if let Some(nn) = ch.child_by_field_name("name") {
                    let name = self.text(nn).to_string();
                    let name_span = self.span(nn);
                    let fqn = self.make_fqn(enclosing, &name);
                    let decl_idx = self.decls.len() as u32;
                    self.decls.push(DeclSummary {
                        name: name.clone(),
                        fqn,
                        kind: DeclKind::Field,
                        visibility: vis,
                        modifiers: mods.clone(),
                        parent_idx: enclosing,
                        receiver_type: None,
                        type_params: Vec::new(),
                        type_param_spans: Vec::new(),
                        params: Vec::new(),
                        return_type: ty.clone(),
                        init_hint: None,
                        supertypes: Vec::new(),
                        doc: None,
                        name_span,
                        // One field declaration can declare several variables
                        // (`int W = 2000, H = 400;`); each declarator owns its own span
                        // (name through initializer) so document symbols never overlap (#421).
                        full_span: self.span(ch),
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
                    if let Some(val) = ch.child_by_field_name("value") {
                        self.walk_node(val, Some(decl_idx));
                    }
                }
            } else {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn expr_is_call(&self, node: Node) -> bool {
        matches!(
            node.kind(),
            "method_invocation"
                | "object_creation_expression"
                | "explicit_constructor_invocation"
                | "array_creation_expression"
        )
    }

    fn handle_local_var(&mut self, node: Node, enclosing: Option<u32>) {
        let (_, _, is_final) = self.extract_mods(node);
        let is_mutable = !is_final;
        let ty = node
            .child_by_field_name("type")
            .map(|t| self.text(t).trim().to_string())
            .filter(|t| t != "var");
        let scope_span = node
            .parent()
            .map(|p| self.span(p))
            .unwrap_or_else(|| self.span(node));

        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "variable_declarator" {
                // `int a = 1, b = a + 1;`: each declarator becomes visible only after its own
                // initializer, not after the whole declaration, so `a` is in scope inside `b`.
                let visible_from = ch.end_byte() as u32;
                let value_node = ch.child_by_field_name("value");
                let last_is_call = value_node.map_or(false, |v| self.expr_is_call(v));
                let init_hint =
                    value_node
                        .and_then(|v| self.extract_java_chain(v))
                        .map(|segments| InitExprHint::Chain {
                            segments,
                            last_is_call,
                            type_args: Vec::new(),
                        });
                if let Some(nn) = ch.child_by_field_name("name") {
                    let name = self.text(nn).to_string();
                    let span = self.span(nn);
                    self.locals.push(LocalBinding {
                        name: name.clone(),
                        decl_span: span,
                        scope_span,
                        visible_from_byte: visible_from,
                        declared_type: ty.clone(),
                        init_hint,
                        is_param: false,
                        is_implicit: false,
                        is_mutable,
                        allowed_spans: Vec::new(),
                    });
                    self.occurrences.push(IdentOccurrence {
                        name: name.into(),
                        span,
                        kind: OccKind::DeclName,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                }
                if let Some(val) = ch.child_by_field_name("value") {
                    self.walk_node(val, enclosing);
                }
            } else {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn handle_try_with_resources(&mut self, node: Node, enclosing: Option<u32>) {
        let scope_span = self.span(node);
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "resource_specification" {
                let mut rc = ch.walk();
                for res in ch.children(&mut rc) {
                    if res.kind() == "resource" {
                        let (_, _, is_final) = self.extract_mods(res);
                        let ty = res
                            .child_by_field_name("type")
                            .map(|t| self.text(t).trim().to_string())
                            .filter(|t| t != "var");
                        let name_node = res.child_by_field_name("name");
                        let val_node = res.child_by_field_name("value");
                        let init_hint =
                            val_node
                                .and_then(|v| self.extract_java_chain(v))
                                .map(|segments| InitExprHint::Chain {
                                    segments,
                                    last_is_call: val_node.map_or(false, |v| self.expr_is_call(v)),
                                    type_args: Vec::new(),
                                });
                        let visible_from = res.end_byte() as u32;
                        if let Some(nn) = name_node {
                            let name = self.text(nn).to_string();
                            let span = self.span(nn);
                            self.locals.push(LocalBinding {
                                name: name.clone(),
                                decl_span: span,
                                scope_span,
                                visible_from_byte: visible_from.max(span.end_byte),
                                declared_type: ty,
                                init_hint,
                                is_param: false,
                                is_implicit: false,
                                is_mutable: !is_final,
                                allowed_spans: Vec::new(),
                            });
                            self.occurrences.push(IdentOccurrence {
                                name: name.into(),
                                span,
                                kind: OccKind::DeclName,
                                qualifier_chain: Vec::new().into(),
                                enclosing_decl: enclosing,
                                arg_count: None,
                                callee_hint: None,
                                qualifier_segment: false,
                            });
                        }
                        let name_id = name_node.map(|n| n.id());
                        let mut subc = res.walk();
                        for sub in res.children(&mut subc) {
                            if Some(sub.id()) != name_id {
                                self.walk_node(sub, enclosing);
                            }
                        }
                    } else {
                        self.walk_node(res, enclosing);
                    }
                }
            } else {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn handle_enhanced_for(&mut self, node: Node, enclosing: Option<u32>) {
        let scope_span = self.span(node);
        let ty = node
            .child_by_field_name("type")
            .map(|t| self.text(t).trim().to_string())
            .filter(|t| t != "var");
        let name_node = node.child_by_field_name("name");
        let iter_node = node.child_by_field_name("value");
        let iter_chain = iter_node.and_then(|v| self.extract_java_chain(v));
        let visible_from = iter_node
            .map(|v| v.end_byte() as u32)
            .or_else(|| name_node.map(|n| n.end_byte() as u32))
            .unwrap_or(scope_span.start_byte);

        if let Some(nn) = name_node {
            let name = self.text(nn).to_string();
            let span = self.span(nn);
            self.locals.push(LocalBinding {
                name: name.clone(),
                decl_span: span,
                scope_span,
                visible_from_byte: visible_from.max(span.end_byte),
                declared_type: ty,
                init_hint: iter_chain.map(|iterable_chain| InitExprHint::ForLoopElement {
                    iterable_chain,
                    destructured_index: None,
                }),
                is_param: false,
                is_implicit: false,
                is_mutable: false,
                allowed_spans: Vec::new(),
            });
            self.occurrences.push(IdentOccurrence {
                name: name.into(),
                span,
                kind: OccKind::DeclName,
                qualifier_chain: Vec::new().into(),
                enclosing_decl: enclosing,
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            });
        }

        let name_id = name_node.map(|n| n.id());
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if Some(ch.id()) != name_id {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn handle_catch_clause(&mut self, node: Node, enclosing: Option<u32>) {
        let scope_span = self.span(node);
        let mut name_id = None;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "catch_formal_parameter" {
                let mut catch_ty = None;
                let mut pc = ch.walk();
                for sub in ch.children(&mut pc) {
                    if sub.kind() == "catch_type" {
                        let raw = self.text(sub).trim();
                        catch_ty = raw.split('|').next().map(|s| s.trim().to_string());
                    }
                }
                if let Some(nn) = ch.child_by_field_name("name") {
                    name_id = Some(nn.id());
                    let name = self.text(nn).to_string();
                    let span = self.span(nn);
                    self.locals.push(LocalBinding {
                        name: name.clone(),
                        decl_span: span,
                        scope_span,
                        visible_from_byte: span.end_byte,
                        declared_type: catch_ty,
                        init_hint: None,
                        is_param: true,
                        is_implicit: false,
                        is_mutable: false,
                        allowed_spans: Vec::new(),
                    });
                    self.occurrences.push(IdentOccurrence {
                        name: name.into(),
                        span,
                        kind: OccKind::DeclName,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                }
                let mut pc = ch.walk();
                for sub in ch.children(&mut pc) {
                    if Some(sub.id()) != name_id {
                        self.walk_node(sub, enclosing);
                    }
                }
            } else {
                self.walk_node(ch, enclosing);
            }
        }
    }

    fn handle_lambda(&mut self, node: Node, enclosing: Option<u32>) {
        let scope_span = self.span(node);
        let params_node = node.child_by_field_name("parameters");
        if let Some(pn) = params_node {
            match pn.kind() {
                "identifier" => {
                    let name = self.text(pn).to_string();
                    let span = self.span(pn);
                    self.locals.push(LocalBinding {
                        name: name.clone(),
                        decl_span: span,
                        scope_span,
                        visible_from_byte: span.end_byte,
                        declared_type: None,
                        init_hint: None,
                        is_param: true,
                        is_implicit: false,
                        is_mutable: false,
                        allowed_spans: Vec::new(),
                    });
                    self.occurrences.push(IdentOccurrence {
                        name: name.into(),
                        span,
                        kind: OccKind::DeclName,
                        qualifier_chain: Vec::new().into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                }
                "inferred_parameters" => {
                    let mut pc = pn.walk();
                    for sub in pn.children(&mut pc) {
                        if sub.kind() == "identifier" {
                            let name = self.text(sub).to_string();
                            let span = self.span(sub);
                            self.locals.push(LocalBinding {
                                name: name.clone(),
                                decl_span: span,
                                scope_span,
                                visible_from_byte: span.end_byte,
                                declared_type: None,
                                init_hint: None,
                                is_param: true,
                                is_implicit: false,
                                is_mutable: false,
                                allowed_spans: Vec::new(),
                            });
                            self.occurrences.push(IdentOccurrence {
                                name: name.into(),
                                span,
                                kind: OccKind::DeclName,
                                qualifier_chain: Vec::new().into(),
                                enclosing_decl: enclosing,
                                arg_count: None,
                                callee_hint: None,
                                qualifier_segment: false,
                            });
                        }
                    }
                }
                "formal_parameters" => {
                    for p in self.extract_formal_params(pn) {
                        self.locals.push(LocalBinding {
                            name: p.name.clone(),
                            decl_span: p.span,
                            scope_span,
                            visible_from_byte: p.span.end_byte,
                            declared_type: p.type_ref,
                            init_hint: None,
                            is_param: true,
                            is_implicit: false,
                            is_mutable: false,
                            allowed_spans: Vec::new(),
                        });
                        self.occurrences.push(IdentOccurrence {
                            name: (p.name).into(),
                            span: p.span,
                            kind: OccKind::DeclName,
                            qualifier_chain: Vec::new().into(),
                            enclosing_decl: enclosing,
                            arg_count: None,
                            callee_hint: None,
                            qualifier_segment: false,
                        });
                    }
                    self.walk_formal_params_refs(pn, enclosing);
                }
                _ => {}
            }
        }
        if let Some(body) = node.child_by_field_name("body") {
            self.walk_node(body, enclosing);
        }
    }

    fn handle_method_ref(&mut self, node: Node, enclosing: Option<u32>) {
        // `Foo::bar` or `obj::run` or `Foo::new`
        let mut lhs = None;
        let mut rhs = None;
        let mut new_token = None;
        let mut seen_colons = false;
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "::" {
                seen_colons = true;
            } else if ch.kind() == "type_arguments" {
                // Explicit method type arguments (`Foo::<Bar>baz`) are not the receiver or
                // the member name, so they must be visited separately.
                self.walk_node(ch, enclosing);
            } else if !seen_colons && ch.is_named() {
                lhs = Some(ch);
            } else if seen_colons && ch.kind() == "new" {
                new_token = Some(ch);
            } else if seen_colons && ch.is_named() {
                rhs = Some(ch);
            }
        }
        // #468: `extract_java_chain` only understands expression shapes. A parameterized
        // (`Foo<T>::bar`) or array (`String[]::clone`) lhs is a `_type` node, so fall back to the
        // type-segment collector instead of dropping the qualifier.
        let chain = lhs
            .and_then(|l| {
                self.extract_java_chain(l).or_else(|| {
                    let mut segs: Vec<(String, TextSpan)> = Vec::new();
                    self.collect_java_type_segments(l, &mut segs);
                    if segs.is_empty() {
                        None
                    } else {
                        Some(segs.into_iter().map(|(n, _)| n).collect())
                    }
                })
            })
            .unwrap_or_default();
        if let Some(l) = lhs {
            self.walk_node(l, enclosing);
        }
        // `Foo::new`: the constructor reference lives on the type path. Anchor it on the last
        // type segment, NEVER on the `new` token: constructors are unified with their owner, so
        // renaming the type would otherwise rewrite `new` (`Sub::new` -> `Renamed::Renamed`).
        if new_token.is_some() {
            if let Some(l) = lhs {
                let mut segs: Vec<(String, TextSpan)> = Vec::new();
                self.collect_java_type_segments(l, &mut segs);
                if segs.is_empty() {
                    if let Some(chain) = self.extract_java_chain(l) {
                        segs = chain.into_iter().map(|n| (n, self.span(l))).collect();
                    }
                }
                // Drop package qualifiers (`java.util.function.Supplier::new`).
                let start = segs
                    .iter()
                    .position(|(n, _)| n.chars().next().map_or(false, |c| c.is_ascii_uppercase()))
                    .unwrap_or(0);
                let mut segs: Vec<(String, TextSpan)> = segs.split_off(start.min(segs.len()));
                if let Some((name, span)) = segs.pop() {
                    let qualifier_chain: Vec<String> = segs.into_iter().map(|(n, _)| n).collect();
                    self.occurrences.push(IdentOccurrence {
                        name: name.into(),
                        span,
                        kind: OccKind::CallableRef,
                        qualifier_chain: (qualifier_chain).into(),
                        enclosing_decl: enclosing,
                        arg_count: None,
                        callee_hint: None,
                        qualifier_segment: false,
                    });
                }
            }
            return;
        }
        if let Some(r) = rhs {
            let name = self.text(r).to_string();
            if !name.is_empty() && name != "new" {
                self.occurrences.push(IdentOccurrence {
                    name: name.into(),
                    span: self.span(r),
                    kind: if chain.is_empty() {
                        OccKind::SimpleRef
                    } else {
                        OccKind::CallableRef
                    },
                    qualifier_chain: (chain).into(),
                    enclosing_decl: enclosing,
                    arg_count: None,
                    callee_hint: None,
                    qualifier_segment: false,
                });
            }
        }
    }

    fn handle_method_invocation(&mut self, node: Node, enclosing: Option<u32>) {
        let obj = node.child_by_field_name("object");
        let name_node = node.child_by_field_name("name");
        let args = node.child_by_field_name("arguments");
        let arg_count = args.map(count_java_args);

        // #469: an object expression that could not be chained must not become an unqualified
        // `Call` (which could bind an unrelated same-named member of the enclosing class);
        // `MemberCall` keeps the lenient fallback restricted to callable declarations.
        let has_object = obj.is_some();
        let chain = obj
            .and_then(|o| self.extract_java_chain(o))
            .unwrap_or_default();

        if let Some(o) = obj {
            self.walk_node(o, enclosing);
        }
        if let Some(ta) = node.child_by_field_name("type_arguments") {
            // `Collections.<Foo>emptyList()`: explicit method type arguments are a field of
            // `method_invocation` and were previously never walked.
            self.walk_node(ta, enclosing);
        }
        if let Some(nn) = name_node {
            let span = self.span(nn);
            self.record_call_arg_hints(span, self.infer_java_call_arg_hints(args));
            self.occurrences.push(IdentOccurrence {
                name: (self.text(nn).to_string()).into(),
                span,
                kind: if chain.is_empty() && !has_object {
                    OccKind::Call
                } else {
                    OccKind::MemberCall
                },
                qualifier_chain: (chain).into(),
                enclosing_decl: enclosing,
                arg_count,
                callee_hint: None,
                qualifier_segment: false,
            });
        }
        if let Some(a) = args {
            self.walk_node(a, enclosing);
        }
    }

    /// Record best-effort argument types for a call, keyed by the callee span (#240). Java call
    /// sites previously produced no hints at all, so same-arity overloads fell back to
    /// declaration order.
    fn record_call_arg_hints(&mut self, span: TextSpan, hints: Vec<ArgTypeHint>) {
        if !hints.is_empty() {
            self.call_arg_type_hints.push((span, hints));
        }
    }

    fn infer_java_call_arg_hints(&self, args: Option<Node>) -> Vec<ArgTypeHint> {
        let Some(args) = args else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut c = args.walk();
        for ch in args.children(&mut c) {
            if ch.is_named() && !matches!(ch.kind(), "line_comment" | "block_comment") {
                out.push(self.infer_java_arg_hint(ch));
            }
        }
        out
    }

    fn infer_java_arg_hint(&self, node: Node) -> ArgTypeHint {
        let Some(_depth) = CstDepthGuard::enter() else {
            return ArgTypeHint::Unknown;
        };
        match node.kind() {
            "string_literal" => ArgTypeHint::Type("String".to_string()),
            "decimal_integer_literal" | "hex_integer_literal" | "octal_integer_literal"
            | "binary_integer_literal" => {
                // The grammar keeps the `l`/`L` suffix in the literal node.
                let t = self.text(node);
                if t.ends_with('l') || t.ends_with('L') {
                    ArgTypeHint::Type("Long".to_string())
                } else {
                    ArgTypeHint::Type("Int".to_string())
                }
            }
            "decimal_floating_point_literal" => {
                let t = self.text(node);
                if t.ends_with('f') || t.ends_with('F') {
                    ArgTypeHint::Type("Float".to_string())
                } else {
                    ArgTypeHint::Type("Double".to_string())
                }
            }
            "hex_floating_point_literal" => {
                let t = self.text(node);
                if t.ends_with('f') || t.ends_with('F') {
                    ArgTypeHint::Type("Float".to_string())
                } else {
                    ArgTypeHint::Type("Double".to_string())
                }
            }
            "true" | "false" => ArgTypeHint::Type("Boolean".to_string()),
            "character_literal" => ArgTypeHint::Type("Char".to_string()),
            "null_literal" => ArgTypeHint::Null,
            "identifier" => self.java_local_type_hint(node),
            "parenthesized_expression" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.is_named() {
                        let hint = self.infer_java_arg_hint(ch);
                        if hint != ArgTypeHint::Unknown {
                            return hint;
                        }
                    }
                }
                ArgTypeHint::Unknown
            }
            "cast_expression" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.kind() == "type_identifier" || ch.kind() == "scoped_type_identifier" {
                        return ArgTypeHint::Type(self.text(ch).to_string());
                    }
                }
                ArgTypeHint::Unknown
            }
            "object_creation_expression" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if matches!(
                        ch.kind(),
                        "type_identifier" | "generic_type" | "scoped_type_identifier"
                    ) {
                        let mut segs = Vec::new();
                        self.collect_java_type_segments(ch, &mut segs);
                        if let Some((name, _)) = segs.pop() {
                            return ArgTypeHint::Type(name);
                        }
                    }
                }
                ArgTypeHint::Unknown
            }
            "method_invocation" => {
                let obj = node.child_by_field_name("object");
                let name = node.child_by_field_name("name");
                let mut segments = obj
                    .and_then(|o| self.extract_java_chain(o))
                    .unwrap_or_default();
                if let Some(n) = name {
                    segments.push(self.text(n).to_string());
                }
                if segments.is_empty() {
                    ArgTypeHint::Unknown
                } else {
                    ArgTypeHint::Chain {
                        segments,
                        at_byte: node.end_byte() as u32,
                    }
                }
            }
            "field_access" => {
                let chain = self.extract_java_chain(node).unwrap_or_default();
                if chain.is_empty() {
                    ArgTypeHint::Unknown
                } else {
                    ArgTypeHint::Chain {
                        segments: chain,
                        at_byte: node.end_byte() as u32,
                    }
                }
            }
            "lambda_expression" => ArgTypeHint::Lambda {
                arity: self.java_lambda_arity(node),
                // Java lambdas are always arguments inside `(...)`: never trailing.
                trailing: false,
                return_hint: None,
            },
            _ => ArgTypeHint::Unknown,
        }
    }

    /// Explicit parameter count of a Java lambda (`x ->`, `(x, y) ->`, `() ->`).
    fn java_lambda_arity(&self, node: Node) -> Option<usize> {
        let params = node.child_by_field_name("parameters")?;
        match params.kind() {
            "identifier" => Some(1),
            "inferred_parameters" => {
                let mut c = params.walk();
                Some(params.children(&mut c).filter(|p| p.kind() == "identifier").count())
            }
            "formal_parameters" => {
                let mut c = params.walk();
                Some(
                    params
                        .children(&mut c)
                        .filter(|p| {
                            matches!(p.kind(), "formal_parameter" | "spread_parameter")
                        })
                        .count(),
                )
            }
            _ => None,
        }
    }

    fn java_local_type_hint(&self, node: Node) -> ArgTypeHint {
        let name = self.text(node);
        let start = node.start_byte() as u32;
        let end = node.end_byte() as u32;
        // Extend the name index over locals appended since the last query, then only scan
        // same-named candidates (innermost last), instead of every local in the file.
        let mut cache = self.local_name_index.borrow_mut();
        let (indexed, by_name) = &mut *cache;
        while *indexed < self.locals.len() {
            let i = *indexed;
            let lb = &self.locals[i];
            by_name.entry(lb.name.clone()).or_default().push(i);
            *indexed += 1;
        }
        let Some(candidates) = by_name.get(name) else {
            return ArgTypeHint::Unknown;
        };
        for &i in candidates.iter().rev() {
            let lb = &self.locals[i];
            if lb.visible_from_byte > start {
                continue;
            }
            if lb.scope_span.start_byte > start || end > lb.scope_span.end_byte {
                continue;
            }
            if let Some(t) = &lb.declared_type {
                return ArgTypeHint::Type(strip_java_type_args(t).to_string());
            }
            // `var x = api.fetch()` has no declared type: keep the initializer chain so the
            // resolver can infer the real type instead of collapsing to `Unknown` (#486).
            match &lb.init_hint {
                Some(InitExprHint::Chain { segments, .. }) => {
                    return ArgTypeHint::Chain {
                        segments: segments.clone(),
                        at_byte: lb.visible_from_byte,
                    };
                }
                Some(InitExprHint::KnownType(t)) => {
                    return ArgTypeHint::Type(strip_java_type_args(t).to_string());
                }
                _ => {}
            }
            return ArgTypeHint::Unknown;
        }
        ArgTypeHint::Unknown
    }

    fn handle_field_access(&mut self, node: Node, enclosing: Option<u32>) {
        let obj = node.child_by_field_name("object");
        let field = node.child_by_field_name("field");
        let chain = obj
            .and_then(|o| self.extract_java_chain(o))
            .unwrap_or_default();

        if let Some(o) = obj {
            self.walk_node(o, enclosing);
        }
        if let Some(f) = field {
            let fname = self.text(f);
            if !fname.is_empty() && fname != "this" && fname != "super" {
                self.occurrences.push(IdentOccurrence {
                    name: (fname.to_string()).into(),
                    span: self.span(f),
                    kind: OccKind::MemberAccess,
                    qualifier_chain: (chain).into(),
                    enclosing_decl: enclosing,
                    arg_count: None,
                    callee_hint: None,
                    qualifier_segment: false,
                });
            }
        }
    }

    fn extract_java_chain(&self, node: Node) -> Option<Vec<String>> {
        let Some(_depth) = CstDepthGuard::enter() else {
            return None;
        };
        match node.kind() {
            "identifier" | "type_identifier" => Some(vec![self.text(node).to_string()]),
            "this" => Some(vec!["this".to_string()]),
            "super" => Some(vec!["super".to_string()]),
            "field_access" => {
                let mut v = node
                    .child_by_field_name("object")
                    .and_then(|o| self.extract_java_chain(o))
                    .unwrap_or_default();
                if let Some(f) = node.child_by_field_name("field") {
                    let ft = self.text(f);
                    // Java qualified outer `this` (`JOuter.this.field`) -> `["this@JOuter"]`
                    if ft == "this" && !v.is_empty() {
                        if let Some(owner) = v.pop() {
                            v.clear();
                            v.push(format!("this@{owner}"));
                        }
                    } else {
                        v.push(ft.to_string());
                    }
                }
                if v.is_empty() { None } else { Some(v) }
            }
            "method_invocation" => {
                let mut v = node
                    .child_by_field_name("object")
                    .and_then(|o| self.extract_java_chain(o))
                    .unwrap_or_default();
                if let Some(n) = node.child_by_field_name("name") {
                    v.push(self.text(n).to_string());
                }
                if v.is_empty() { None } else { Some(v) }
            }
            "object_creation_expression" => {
                let ty = node.child_by_field_name("type")?;
                let mut parts = Vec::new();
                collect_scoped_java_type_parts(ty, self.bytes, &mut parts);
                if let Some(last) = parts.last_mut() {
                    last.push_str("()");
                    Some(parts)
                } else {
                    None
                }
            }
            "parenthesized_expression" => {
                let mut c = node.walk();
                for ch in node.children(&mut c) {
                    if ch.is_named() && !matches!(ch.kind(), "line_comment" | "block_comment") {
                        return self.extract_java_chain(ch);
                    }
                }
                None
            }
            // #469: `args[0]` is the array element, exactly like Kotlin's indexing (`get`).
            "array_access" => {
                let mut v = node
                    .child_by_field_name("array")
                    .and_then(|a| self.extract_java_chain(a))?;
                v.push("get".to_string());
                Some(v)
            }
            // #469: `Foo.class` still has `Foo` as its receiver path, so `Foo.class.getName()`
            // never degrades to an unqualified call that could bind an enclosing member.
            "class_literal" => {
                let mut c = node.walk();
                let ty = node.children(&mut c).find(|ch| ch.is_named())?;
                let mut segs: Vec<(String, TextSpan)> = Vec::new();
                self.collect_java_type_segments(ty, &mut segs);
                let parts: Vec<String> = segs.into_iter().map(|(n, _)| n).collect();
                if parts.is_empty() { None } else { Some(parts) }
            }
            "cast_expression" => {
                // `((Foo) o).bar()`: the cast narrows the receiver to the cast type (#196).
                let ty = node.child_by_field_name("type")?;
                let mut segs: Vec<(String, TextSpan)> = Vec::new();
                self.collect_java_type_segments(ty, &mut segs);
                let parts: Vec<String> = segs.into_iter().map(|(n, _)| n).collect();
                // Drop package qualifiers (`com.example`) and keep the type path (`Outer.Inner`).
                let start = parts
                    .iter()
                    .position(|s| s.chars().next().map_or(false, |c| c.is_ascii_uppercase()))
                    .unwrap_or(0);
                if start >= parts.len() {
                    return None;
                }
                let mut segs = parts[start..].to_vec();
                // Mark the cast as a type (not a variable) so members resolve on the instance
                // type, matching the Kotlin `as_expression` convention (#56).
                if let Some(last) = segs.last_mut() {
                    last.push_str("()");
                }
                Some(segs)
            }
            _ => None,
        }
    }

    fn extract_java_type_params(&self, node: Node) -> (Vec<String>, Vec<(String, TextSpan)>) {
        let mut names = Vec::new();
        let mut spans = Vec::new();
        let Some(tp_node) = node.child_by_field_name("type_parameters") else {
            return (names, spans);
        };
        let mut c = tp_node.walk();
        for ch in tp_node.children(&mut c) {
            if ch.kind() == "type_parameter" {
                let mut pc = ch.walk();
                for sub in ch.children(&mut pc) {
                    if sub.kind() == "type_identifier" {
                        let n = self.text(sub).to_string();
                        spans.push((n.clone(), self.span(sub)));
                        names.push(n);
                        break;
                    }
                }
            }
        }
        (names, spans)
    }

    fn extract_formal_params(&self, node: Node) -> Vec<ParamSummary> {
        let mut out = Vec::new();
        let mut c = node.walk();
        for ch in node.children(&mut c) {
            if ch.kind() == "formal_parameter" || ch.kind() == "spread_parameter" {
                let is_vararg = ch.kind() == "spread_parameter";
                let ty = ch
                    .child_by_field_name("type")
                    .map(|t| self.text(t).trim().to_string())
                    .or_else(|| {
                        let mut pc = ch.walk();
                        ch.children(&mut pc)
                            .find(|sub| {
                                matches!(
                                    sub.kind(),
                                    "type_identifier"
                                        | "scoped_type_identifier"
                                        | "generic_type"
                                        | "array_type"
                                        | "integral_type"
                                        | "floating_point_type"
                                        | "boolean_type"
                                )
                            })
                            .map(|t| self.text(t).trim().to_string())
                    });
                let name_node = ch.child_by_field_name("name").or_else(|| {
                    let mut pc = ch.walk();
                    ch.children(&mut pc)
                        .find(|sub| sub.kind() == "variable_declarator")
                        .and_then(|vd| vd.child_by_field_name("name"))
                });
                if let Some(nn) = name_node {
                    out.push(ParamSummary {
                        name: self.text(nn).to_string(),
                        type_ref: ty,
                        has_default: false,
                        is_vararg,
                        span: self.span(nn),
                    });
                }
            }
        }
        out
    }
}

fn collect_java_type_names(node: Node, bytes: &[u8], out: &mut Vec<String>) {
    let Some(_depth) = CstDepthGuard::enter() else {
        return;
    };
    match node.kind() {
        "scoped_type_identifier" => {
            let mut segs = Vec::new();
            collect_scoped_java_type_parts(node, bytes, &mut segs);
            if !segs.is_empty() {
                out.push(segs.join("."));
            }
        }
        "type_identifier" => {
            if let Ok(t) = node.utf8_text(bytes) {
                out.push(t.to_string());
            }
        }
        _ => {
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if ch.kind() != "type_arguments" {
                    collect_java_type_names(ch, bytes, out);
                }
            }
        }
    }
}

fn collect_scoped_java_type_parts(node: Node, bytes: &[u8], out: &mut Vec<String>) {
    let Some(_depth) = CstDepthGuard::enter() else {
        return;
    };
    match node.kind() {
        "scoped_type_identifier" | "generic_type" => {
            let mut c = node.walk();
            for ch in node.children(&mut c) {
                if ch.kind() != "." && ch.kind() != "type_arguments" {
                    collect_scoped_java_type_parts(ch, bytes, out);
                }
            }
        }
        "type_identifier" | "identifier" => {
            if let Ok(t) = node.utf8_text(bytes) {
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
        }
        _ => {}
    }
}

/// Strip Java generic type arguments (`List<Item>` -> `List`) for hint comparison.
fn strip_java_type_args(t: &str) -> &str {
    t.split('<').next().unwrap_or(t).trim()
}

fn count_java_args(args_node: Node) -> u16 {
    let mut count = 0u16;
    let mut c = args_node.walk();
    for ch in args_node.children(&mut c) {
        if ch.is_named() && !matches!(ch.kind(), "line_comment" | "block_comment") {
            count += 1;
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl<'a>(s: &'a ParsedFileSummary, name: &str) -> &'a DeclSummary {
        s.decls
            .iter()
            .find(|d| d.name == name)
            .unwrap_or_else(|| panic!("missing declaration {name}"))
    }

    /// #342: Java's default access level is package-private, not public.
    #[test]
    fn java_default_access_is_package_private() {
        let s = parse_java("package a;\nclass Helper { void secret() {} int field; }\n");
        assert_eq!(decl(&s, "Helper").visibility, Visibility::Internal);
        assert_eq!(decl(&s, "secret").visibility, Visibility::Internal);
        assert_eq!(decl(&s, "field").visibility, Visibility::Internal);
    }

    /// #421: each `variable_declarator` owns its own span, not the whole field declaration.
    #[test]
    fn java_multi_declarator_fields_have_distinct_spans() {
        let s = parse_java("class A { private static final int W = 2000, H = 400; }\n");
        let w = decl(&s, "W");
        let h = decl(&s, "H");
        assert_ne!(w.full_span, h.full_span, "W and H must not share the field span");
        assert_eq!(w.full_span.start_byte, w.name_span.start_byte);
        assert_eq!(h.full_span.start_byte, h.name_span.start_byte);
        assert!(w.full_span.end_byte <= h.name_span.start_byte, "W's span must end before H");
        assert!(h.full_span.end_byte > h.name_span.end_byte, "H's span must include its initializer");
    }

    /// #486: `var x = api.fetch()` has no declared type, so the argument hint must come from
    /// the initializer chain instead of collapsing to `Unknown`.
    #[test]
    fn java_var_local_hint_uses_initializer_chain() {
        let s = parse_java(
            "class A { void m(Api api) { var x = api.fetch(); use(x); } void use(Object o) {} }\n",
        );
        let hints: Vec<&ArgTypeHint> = s
            .call_arg_type_hints
            .iter()
            .flat_map(|(_, hs)| hs.iter())
            .collect();
        assert!(
            hints.iter().any(|h| matches!(h, ArgTypeHint::Chain { segments, .. } if segments == &["api", "fetch"])),
            "var initializer chain missing from argument hints: {hints:?}"
        );
    }

    /// #486: a declared local type still wins over the initializer hint.
    #[test]
    fn java_declared_local_type_wins_over_initializer() {
        let s = parse_java(
            "class A { void m(Api api) { String x = api.fetch(); use(x); } void use(Object o) {} }\n",
        );
        let hints: Vec<&ArgTypeHint> = s
            .call_arg_type_hints
            .iter()
            .flat_map(|(_, hs)| hs.iter())
            .collect();
        assert!(
            hints.iter().any(|h| matches!(h, ArgTypeHint::Type(t) if t == "String")),
            "declared type must win over the initializer: {hints:?}"
        );
        assert!(
            !hints.iter().any(|h| matches!(h, ArgTypeHint::Chain { segments, .. } if segments == &["api", "fetch"])),
            "initializer chain must not shadow the declared type: {hints:?}"
        );
    }

    /// #342: explicit `public` and implicitly-public interface / annotation members stay public.
    #[test]
    fn java_public_and_implicit_interface_members_are_public() {
        let s = parse_java(
            "package a;\npublic class P { public void ok() {} }\ninterface I { void m(); int X = 1; }\n@interface A { int value() default 0; }\n",
        );
        assert_eq!(decl(&s, "P").visibility, Visibility::Public);
        assert_eq!(decl(&s, "ok").visibility, Visibility::Public);
        assert_eq!(decl(&s, "m").visibility, Visibility::Public);
        assert_eq!(decl(&s, "X").visibility, Visibility::Public);
        assert_eq!(decl(&s, "value").visibility, Visibility::Public);
    }
}
