pub mod java;
pub mod kotlin;
pub mod model;

pub use model::*;
use std::path::Path;

pub fn parse_file(path: &Path, source: &str) -> Option<ParsedFileSummary> {
    match path.extension().and_then(|e| e.to_str()) {
        Some("kt" | "kts") => Some(kotlin::parse_kotlin(source)),
        Some("java") => Some(java::parse_java(source)),
        _ => None,
    }
}

/// Tree-sitter `ERROR` / missing-node syntax issues for one open buffer (#507).
///
/// Returns `(span, message)` pairs in source order. `span` carries UTF-8 byte columns like
/// every other [`TextSpan`]; the LSP layer converts it to UTF-16. Only Kotlin (`.kt`/`.kts`)
/// and Java (`.java`) buffers are parsed; other extensions yield no issues. This is cheap
/// syntax feedback for the open buffer only, never full compiler diagnostics.
pub fn syntax_errors(path: &Path, source: &str) -> Vec<(TextSpan, String)> {
    let language: tree_sitter::Language = match path.extension().and_then(|e| e.to_str()) {
        Some("kt" | "kts") => tree_sitter_kotlin::LANGUAGE.into(),
        Some("java") => tree_sitter_java::LANGUAGE.into(),
        _ => return Vec::new(),
    };
    let mut parser = tree_sitter::Parser::new();
    if parser.set_language(&language).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let root = tree.root_node();
    if !root.has_error() {
        return Vec::new();
    }
    let mut issues = Vec::new();
    collect_syntax_errors(root, &mut issues);
    issues
}

fn collect_syntax_errors(
    node: tree_sitter::Node<'_>,
    issues: &mut Vec<(TextSpan, String)>,
) {
    if node.is_missing() {
        issues.push((
            node_text_span(node),
            format!("Syntax error: missing `{}`", node.kind()),
        ));
        return;
    }
    if node.is_error() {
        issues.push((node_text_span(node), "Syntax error".to_string()));
        // Do not descend: nested ERROR/missing nodes inside an ERROR node would produce
        // overlapping diagnostics for the same broken region.
        return;
    }
    if !node.has_error() {
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_syntax_errors(child, issues);
    }
}

fn node_text_span(node: tree_sitter::Node<'_>) -> TextSpan {
    let start = node.start_position();
    let end = node.end_position();
    TextSpan {
        start_byte: node.start_byte() as u32,
        end_byte: node.end_byte() as u32,
        start_line: start.row as u32,
        start_col: start.column as u32,
        end_line: end.row as u32,
        end_col: end.column as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #126: occurrences must stay compact and repeated identifier strings must be interned.
    #[test]
    fn ident_occurrences_are_compact_and_interned() {
        assert!(
            std::mem::size_of::<IdentOccurrence>() <= 64,
            "IdentOccurrence grew to {} bytes",
            std::mem::size_of::<IdentOccurrence>()
        );
        let src = "package p\nclass Foo { fun bar(name: String) { println(name); val other = name } }\n";
        let p = kotlin::parse_kotlin(src);
        let names: Vec<&IdentOccurrence> = p.occurrences.iter().filter(|o| o.name == "name").collect();
        assert!(names.len() >= 2, "expected repeated `name` occurrences");
        assert!(names.windows(2).all(|w| w[0].name == w[1].name));
        assert_eq!(names[0].name.as_str(), Symbol::intern("name").as_str());

        let a = QualifierChain::from(vec!["a".to_string(), "b".to_string()]);
        let b = QualifierChain::from(vec!["a".to_string(), "b".to_string()]);
        assert_eq!(a, b);
        assert_eq!(a.as_slice().as_ptr(), b.as_slice().as_ptr());
    }

    #[test]
    fn extracts_kotlin_compose_decls_extensions_and_occurrences() {
        let src = r#"
package com.example.ui

import androidx.compose.runtime.Composable
import com.example.core.User as AppUser

/** KDoc for repo */
interface UserRepo {
    suspend fun getUser(id: String): AppUser
}

class DefaultUserRepo(private val source: DataSource) : UserRepo {
    override suspend fun getUser(id: String): AppUser = source.fetch(id)
}

@Composable
fun UserCard(repo: UserRepo, modifier: Modifier = Modifier) {
    val label = stringResource(R.string.user_title)
    val user = repo.getUser("1")
    user.name.let { it.length }
}

fun Modifier.customPad(dp: Int): Modifier = this
"#;
        let parsed = kotlin::parse_kotlin(src);
        assert_eq!(parsed.package, "com.example.ui");
        assert_eq!(parsed.imports.len(), 2);
        assert_eq!(parsed.imports[1].alias.as_deref(), Some("AppUser"));

        let repo = parsed.decls.iter().find(|d| d.name == "UserRepo").unwrap();
        assert_eq!(repo.kind, DeclKind::Interface);
        assert_eq!(repo.doc.as_deref(), Some("KDoc for repo"));

        let def_repo = parsed
            .decls
            .iter()
            .find(|d| d.name == "DefaultUserRepo")
            .unwrap();
        assert_eq!(def_repo.supertypes, vec!["UserRepo"]);

        let card = parsed.decls.iter().find(|d| d.name == "UserCard").unwrap();
        assert!(card.modifiers.is_composable);
        assert_eq!(card.params.len(), 2);

        let ext = parsed.decls.iter().find(|d| d.name == "customPad").unwrap();
        assert!(ext.modifiers.is_extension);
        assert_eq!(ext.receiver_type.as_deref(), Some("Modifier"));

        // Verify R.string.user_title occurrence has qualifier_chain ["R", "string"]
        let r_occ = parsed
            .occurrences
            .iter()
            .find(|o| o.name == "user_title")
            .unwrap();
        assert_eq!(r_occ.qualifier_chain, vec!["R", "string"]);
    }

    /// #115: literal receivers contribute a typed synthetic root segment so members and
    /// extensions on the literal's type resolve instead of an arbitrary same-name declaration.
    #[test]
    fn literal_receivers_contribute_typed_chain_segments() {
        let src = r#"
package p

fun useLiterals() {
    val a = "abc".length
    val b = 'c'.code
    val c = 42.toString()
    val d = 1L.inc()
    val e = 1.5f.rangeTo(2.5f)
    val f = 1.5.plus(2)
    val g = true.not()
    val h = 0xFF.xor(1)
}
"#;
        let parsed = kotlin::parse_kotlin(src);
        let chain = |name: &str, nth: usize| -> Vec<String> {
            parsed
                .occurrences
                .iter()
                .filter(|o| o.name == name)
                .nth(nth)
                .unwrap_or_else(|| panic!("missing occurrence {name}#{nth}"))
                .qualifier_chain
                .iter()
                .cloned()
                .collect()
        };
        assert_eq!(chain("length", 0), vec!["(lit:String)"]);
        assert_eq!(chain("code", 0), vec!["(lit:Char)"]);
        assert_eq!(chain("toString", 0), vec!["(lit:Int)"]);
        assert_eq!(chain("inc", 0), vec!["(lit:Long)"]);
        assert_eq!(chain("rangeTo", 0), vec!["(lit:Float)"]);
        assert_eq!(chain("plus", 0), vec!["(lit:Double)"]);
        assert_eq!(chain("not", 0), vec!["(lit:Boolean)"]);
        assert_eq!(chain("xor", 0), vec!["(lit:Int)"]);
    }

    #[test]
    fn extracts_java_decls_and_calls() {
        let src = r#"
package com.example.java;
import java.util.List;
public class Helper extends Base implements Runnable {
    private final String tag = "x";
    public void run() { System.out.println(tag); }
}
"#;
        let parsed = java::parse_java(src);
        assert_eq!(parsed.package, "com.example.java");
        let cls = parsed.decls.iter().find(|d| d.name == "Helper").unwrap();
        assert_eq!(cls.supertypes, vec!["Base", "Runnable"]);
        assert!(
            parsed
                .decls
                .iter()
                .any(|d| d.name == "tag" && d.kind == DeclKind::Field)
        );
        assert!(
            parsed
                .decls
                .iter()
                .any(|d| d.name == "run" && d.kind == DeclKind::Function)
        );
        let println = parsed
            .occurrences
            .iter()
            .find(|o| o.name == "println")
            .unwrap();
        assert_eq!(println.qualifier_chain, vec!["System", "out"]);
    }

    #[test]
    fn round2_kotlin_and_java_syntax_extractors() {
        let kt = r#"
package com.test

class Box(val id: String, raw: Int) {
    var count: Int = 0
        set(newVal) { field = newVal }
    constructor(alt: String) : this(alt, 0)
    init {
        val initLocal = 42
    }
    fun mutate(other: Box) {
        other.count = 1
        other.count += 2
        try {
            val p = other to id
        } catch (err: Exception) {
            err.message
        }
        when (other) {
            is SubBox -> other.extra
        }
        if (other is SubBox) {
            other.extra
        }
        this@Box.count
        super<Any>.toString()
    }
}

enum class Mode {
    FAST {
        override val speed: Int = 10
    };
    abstract val speed: Int
}
"#;
        let p = kotlin::parse_kotlin(kt);

        // C2: directly_assignable_expression preserves qualifier_chain
        let count_assigns: Vec<_> = p
            .occurrences
            .iter()
            .filter(|o| o.name == "count" && o.qualifier_chain == vec!["other"])
            .collect();
        assert_eq!(
            count_assigns.len(),
            2,
            "expected 2 qualified count assignments, got {count_assigns:?}"
        );

        // C3: no duplicate occurrences at the exact same span for params
        for name in ["alt", "other", "newVal", "err"] {
            let decls: Vec<_> = p
                .occurrences
                .iter()
                .filter(|o| o.name == name && o.kind == OccKind::DeclName)
                .collect();
            assert_eq!(
                decls.len(),
                1,
                "expected 1 DeclName for {name}, got {decls:?}"
            );
            let dup = p
                .occurrences
                .iter()
                .filter(|o| o.span == decls[0].span)
                .count();
            assert_eq!(dup, 1, "duplicate occurrence at exact same span for {name}");
        }

        // C4: primary ctor `val id` is a DeclKind::Property, NOT a LocalBinding
        assert!(
            p.decls
                .iter()
                .any(|d| d.name == "id" && d.kind == DeclKind::Property)
        );
        assert!(!p.locals.iter().any(|l| l.name == "id"));
        assert!(p.locals.iter().any(|l| l.name == "raw" && l.is_param));

        // H5: smart casts for both `when` and `if`
        assert!(
            p.smart_casts
                .iter()
                .filter(|sc| sc.var_name == "other" && sc.cast_type == "SubBox")
                .count()
                >= 2,
            "expected >= 2 smart casts for `other is SubBox`, got {:?}",
            p.smart_casts
        );

        // M1: initLocal is local, not decl; enum entry `speed` is decl, not local
        assert!(!p.decls.iter().any(|d| d.name == "initLocal"));
        assert!(p.locals.iter().any(|l| l.name == "initLocal"));
        assert!(p.decls.iter().filter(|d| d.name == "speed").count() == 2);
        assert!(!p.locals.iter().any(|l| l.name == "speed"));

        // M3: catch, setter, infix, this@Box, super<Any>
        assert!(
            p.locals
                .iter()
                .any(|l| l.name == "err" && l.declared_type.as_deref() == Some("Exception"))
        );
        assert!(p.locals.iter().any(|l| l.name == "newVal"));
        assert!(p.occurrences.iter().any(|o| o.name == "to"
            && o.kind == OccKind::MemberCall
            && o.qualifier_chain == vec!["other"]));
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "count" && o.qualifier_chain == vec!["this@Box"])
        );
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "toString" && o.qualifier_chain == vec!["super<Any>"])
        );

        // M4 + C3 Java
        let java_src = r#"
package com.test;
import java.util.List;
public class J {
    public J(String ctorArg) {}
    public void run(List<String> items) {
        for (String item : items) {
            items.forEach(elem -> System.out.println(elem));
        }
        try {
            Runnable r = J::helper;
        } catch (Exception ex) {
            ex.getMessage();
        }
    }
    static void helper() {}
}
"#;
        let jp = java::parse_java(java_src);
        for name in ["ctorArg", "items", "item", "elem", "ex"] {
            let decls: Vec<_> = jp
                .occurrences
                .iter()
                .filter(|o| o.name == name && o.kind == OccKind::DeclName)
                .collect();
            assert_eq!(decls.len(), 1, "Java expected 1 DeclName for {name}");
            let dup = jp
                .occurrences
                .iter()
                .filter(|o| o.span == decls[0].span)
                .count();
            assert_eq!(dup, 1, "Java duplicate occurrence at exact span for {name}");
            assert!(
                jp.locals.iter().any(|l| l.name == name),
                "Java missing LocalBinding for {name}"
            );
        }
        assert!(
            jp.occurrences
                .iter()
                .any(|o| o.name == "helper" && o.qualifier_chain == vec!["J"])
        );
    }

    /// #179: enum entry constructor calls emit their named arguments like any other ctor call.
    #[test]
    fn enum_entry_constructor_named_arguments_are_indexed() {
        let src = r#"
enum class Size(val dp: Int) {
    SMALL(dp = 8),
    LARGE(dp = 16),
}
"#;
        let p = kotlin::parse_kotlin(src);
        let named: Vec<_> = p
            .occurrences
            .iter()
            .filter(|o| o.name == "dp" && o.kind == OccKind::NamedArg)
            .collect();
        assert_eq!(named.len(), 2, "expected 2 enum-entry NamedArgs: {named:?}");
        assert!(
            named
                .iter()
                .all(|o| o.callee_hint.as_deref() == Some("Size")),
            "enum entry named arg must hint the enum class: {named:?}"
        );
    }

    /// #507: the open-buffer syntax helper reports Tree-sitter ERROR/missing nodes and
    /// stays silent for a valid buffer or a non-source extension.
    #[test]
    fn syntax_errors_report_error_and_missing_nodes() {
        let broken = "package p\nfun f() {\n    val x = 1\n";
        let issues = syntax_errors(Path::new("Broken.kt"), broken);
        assert!(!issues.is_empty(), "unbalanced brace must produce a syntax issue");
        assert!(
            issues.iter().all(|(span, _)| span.start_line >= 1),
            "issue must point into the broken function body: {issues:?}"
        );
        assert!(syntax_errors(Path::new("Valid.kt"), "package p\nfun f() {}\n").is_empty());
        assert!(syntax_errors(Path::new("Notes.txt"), broken).is_empty());
        assert!(!syntax_errors(Path::new("Broken.java"), "class A { void f() {").is_empty());
    }

    #[test]
    fn zed_kotlin_highlights_query_compiles_cleanly() {
        let query_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../editors/zed-extension/languages/kotlin/highlights.scm");
        let query_src = std::fs::read_to_string(&query_path)
            .expect("editors/zed-extension/languages/kotlin/highlights.scm must exist");
        let lang: tree_sitter::Language = tree_sitter_kotlin::LANGUAGE.into();
        let query = tree_sitter::Query::new(&lang, &query_src)
            .expect("highlights.scm must compile cleanly against Kotlin Tree-sitter grammar");
        assert!(
            query.pattern_count() >= 50,
            "expected >= 50 highlight patterns"
        );

        // Verify labeled jump (`return@forEach`) actually captures `@keyword.return`
        let sample = "fun demo(xs: List<Int>) { xs.forEach { if (it == 0) return@forEach } }";
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&lang).unwrap();
        let tree = parser.parse(sample, None).unwrap();
        let mut cursor = tree_sitter::QueryCursor::new();
        let mut captures = Vec::new();
        use tree_sitter::StreamingIterator;
        let mut matches = cursor.matches(&query, tree.root_node(), sample.as_bytes());
        while let Some(m) = matches.next() {
            for cap in m.captures {
                let cname = query.capture_names()[cap.index as usize];
                let text = &sample[cap.node.byte_range()];
                captures.push((cname, text));
            }
        }
        assert!(
            captures
                .iter()
                .any(|&(c, t)| c == "keyword.return" && t == "return@"),
            "expected `return@` to capture @keyword.return, got {captures:?}"
        );
    }

    #[test]
    fn batch4_syntax_context_params_callable_refs_type_params_and_ctors() {
        let kt = r#"package com.demo

context(context: IrMetroContext, _: IrBuilderWithScope)
fun convert(): String = context.name

context(MyScope)
fun legacyCtx() {}

class Box<State : Any>(val value: State) {
    fun <R> map(fn: (State) -> R): Box<R> = TODO()
}

val <T> List<T>.secondOrNull: T? get() = getOrNull(1)

class Person(val name: String, val age: Int) {
    constructor(name: String) : this(name = name, age = 0)
}

fun demo() {
    val c1 = Foo::class.java
    val c2 = Outer.Inner::class.simpleName
    val c3 = List<String>::class
    val fn = holder.service::execute
    val listener = object : OnClickListener {
        override fun onClick() {}
    }
    val repo by lazy { UserRepo() }
}
"#;
        let p = kotlin::parse_kotlin(kt);

        // #13: Kotlin 2.2 context parameters & legacy context receivers
        assert!(
            p.locals.iter().any(|l| l.name == "context"
                && l.declared_type.as_deref() == Some("IrMetroContext")
                && l.is_param),
            "expected context parameter LocalBinding, got {:?}",
            p.locals
        );
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "IrMetroContext" && o.kind == OccKind::TypeRef)
        );
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "IrBuilderWithScope" && o.kind == OccKind::TypeRef)
        );
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "MyScope" && o.kind == OccKind::TypeRef)
        );

        // #14: ::class.java, Outer.Inner::class.simpleName, List<String>::class, holder.service::execute
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "java" && o.qualifier_chain == vec!["KClass()"]),
            "expected Foo::class.java to have KClass() receiver, got {:?}",
            p.occurrences
                .iter()
                .filter(|o| o.name == "java")
                .collect::<Vec<_>>()
        );
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "simpleName" && o.qualifier_chain == vec!["KClass()"]),
            "expected Outer.Inner::class.simpleName to have KClass() receiver, got {:?}",
            p.occurrences
                .iter()
                .filter(|o| o.name == "simpleName")
                .collect::<Vec<_>>()
        );
        assert!(
            p.occurrences.iter().any(|o| o.name == "String"
                && o.kind == OccKind::TypeRef
                && o.span.start_line == 21),
            "expected List<String>::class to emit TypeRef(String), got {:?}",
            p.occurrences
                .iter()
                .filter(|o| o.span.start_line == 21)
                .collect::<Vec<_>>()
        );
        assert!(
            p.occurrences.iter().any(|o| o.name == "execute"
                && o.kind == OccKind::CallableRef
                && o.qualifier_chain == vec!["holder", "service"]),
            "expected holder.service::execute to emit CallableRef, got {:?}",
            p.occurrences
                .iter()
                .filter(|o| o.name == "execute")
                .collect::<Vec<_>>()
        );

        // #15: Generic type parameter DeclNames + spans + handle_property type_params
        let box_decl = p.decls.iter().find(|d| d.name == "Box").unwrap();
        assert_eq!(box_decl.type_params, vec!["State"]);
        assert_eq!(box_decl.type_param_spans.len(), 1);
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "State" && o.kind == OccKind::DeclName)
        );
        let sec_prop = p.decls.iter().find(|d| d.name == "secondOrNull").unwrap();
        assert_eq!(sec_prop.type_params, vec!["T"]);
        assert_eq!(sec_prop.type_param_spans.len(), 1);

        // #16: Secondary constructor DeclKind::Constructor + NamedArg in `: this(name = name)` + anonymous object + by lazy
        assert!(
            p.decls.iter().any(|d| d.kind == DeclKind::Constructor
                && d.name == "Person"
                && d.params.len() == 1),
            "expected DeclKind::Constructor for Person"
        );
        assert!(
            p.occurrences.iter().any(|o| o.name == "name"
                && o.kind == OccKind::NamedArg
                && o.callee_hint.as_deref() == Some("Person")),
            "expected NamedArg in `: this(name = name)`, got {:?}",
            p.occurrences
                .iter()
                .filter(|o| o.span.start_line == 15)
                .collect::<Vec<_>>()
        );
        let anon_obj = p
            .decls
            .iter()
            .find(|d| d.name == "AnonymousObject")
            .unwrap();
        assert_eq!(
            anon_obj.name_span.start_line, anon_obj.name_span.end_line,
            "anonymous object name_span must be the `object` keyword, not full body"
        );
        let listener = p.locals.iter().find(|l| l.name == "listener").unwrap();
        assert_eq!(
            listener.init_hint,
            Some(InitExprHint::KnownType("OnClickListener".to_string()))
        );
        let repo = p.locals.iter().find(|l| l.name == "repo").unwrap();
        assert_eq!(
            repo.init_hint,
            Some(InitExprHint::Chain {
                segments: vec!["UserRepo()".to_string()],
                last_is_call: true,
                type_args: Vec::new(),
            })
        );

        // Java #15 + #16: Java type parameter DeclName + DeclKind::Constructor
        let java_src = r#"package com.demo;
public class JBox<T> {
    public JBox(T item) {}
}
"#;
        let jp = java::parse_java(java_src);
        assert!(
            jp.occurrences
                .iter()
                .any(|o| o.name == "T" && o.kind == OccKind::DeclName)
        );
        assert!(
            jp.decls.iter().any(|d| d.kind == DeclKind::Constructor
                && d.name == "JBox"
                && d.params.len() == 1)
        );
    }

    #[test]
    fn issue13_context_parameters_are_extracted_from_modifiers() {
        let kt = r#"package com.demo

context(context: IrMetroContext, _: IrBuilderWithScope)
fun convert(): String = context.name

context(MyScope)
fun legacyCtx() {}

context(ClassCtx)
class Owner

context(PropCtx)
val prop: Int get() = 0
"#;
        let p = kotlin::parse_kotlin(kt);

        let ctx = p
            .locals
            .iter()
            .find(|l| l.name == "context")
            .expect("context parameter binding");
        assert_eq!(ctx.declared_type.as_deref(), Some("IrMetroContext"));
        assert!(ctx.is_param);
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "context" && o.kind == OccKind::DeclName)
        );
        assert!(
            !p.locals.iter().any(|l| l.name == "_"),
            "underscore context parameters must not be bound"
        );

        for ty in ["IrMetroContext", "IrBuilderWithScope", "MyScope", "ClassCtx", "PropCtx"] {
            assert!(
                p.occurrences
                    .iter()
                    .any(|o| o.name == ty && o.kind == OccKind::TypeRef),
                "expected TypeRef for {ty}, got {:?}",
                p.occurrences
                    .iter()
                    .filter(|o| o.kind == OccKind::TypeRef)
                    .map(|o| o.name.as_str())
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn issue15_type_parameter_declarations_have_decl_names_and_spans() {
        let kt = r#"package com.demo

annotation class MyAnn

class Box<State : Any> {
    fun <R> map(fn: (State) -> R): Box<R> = TODO()
}

fun <T> pick(x: T): T where T : @MyAnn Comparable<T> = x

val <T> List<T>.secondOrNull: T? get() = getOrNull(1)

typealias Pair2<A, B> = Pair<A, B>
"#;
        let p = kotlin::parse_kotlin(kt);

        for (decl_name, tp) in [
            ("Box", "State"),
            ("map", "R"),
            ("secondOrNull", "T"),
            ("Pair2", "A"),
        ] {
            let d = p.decls.iter().find(|d| d.name == decl_name).unwrap();
            assert!(
                d.type_params.iter().any(|t| t == tp),
                "{decl_name} should own type parameter {tp}, got {:?}",
                d.type_params
            );
            assert!(
                d.type_param_spans.iter().any(|(n, _)| n == tp),
                "{decl_name} should record a span for {tp}"
            );
            assert!(
                p.occurrences
                    .iter()
                    .any(|o| o.name == tp && o.kind == OccKind::DeclName),
                "{tp} declaration should emit DeclName"
            );
        }
        let pair2 = p.decls.iter().find(|d| d.name == "Pair2").unwrap();
        assert_eq!(pair2.type_params, vec!["A", "B"]);
        assert_eq!(pair2.type_param_spans.len(), 2);
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "Any" && o.kind == OccKind::TypeRef),
            "type parameter bounds must still emit TypeRef"
        );
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "MyAnn" && o.kind == OccKind::AnnotationRef),
            "annotations on where-clause type constraints must be indexed"
        );
    }

    #[test]
    fn issue16_constructors_anonymous_objects_and_lazy_delegates() {
        let kt = r#"package com.demo

class Person(val name: String, val age: Int) {
    constructor(name: String) : this(name = name, age = 0)
}

val listener = object : OnClickListener {
    override fun onClick() {}
}

val repo by lazy { UserRepo() }
"#;
        let p = kotlin::parse_kotlin(kt);

        assert!(
            p.decls.iter().any(|d| d.kind == DeclKind::Constructor
                && d.name == "Person"
                && d.params.len() == 1),
            "secondary constructor should be a DeclKind::Constructor"
        );
        assert!(
            p.occurrences.iter().any(|o| o.name == "name"
                && o.kind == OccKind::NamedArg
                && o.callee_hint.as_deref() == Some("Person")),
            "`: this(name = name)` should emit NamedArg"
        );

        let anon = p
            .decls
            .iter()
            .find(|d| d.name == "AnonymousObject")
            .unwrap();
        assert_eq!(
            anon.name_span.start_line, anon.name_span.end_line,
            "anonymous object name_span must be just the `object` keyword"
        );
        let listener = p.decls.iter().find(|d| d.name == "listener").unwrap();
        assert_eq!(
            listener.init_hint,
            Some(InitExprHint::KnownType("OnClickListener".to_string()))
        );
        let repo = p.decls.iter().find(|d| d.name == "repo").unwrap();
        assert_eq!(
            repo.init_hint,
            Some(InitExprHint::Chain {
                segments: vec!["UserRepo()".to_string()],
                last_is_call: true,
                type_args: Vec::new(),
            })
        );
    }

    #[test]
    fn issue44_primary_constructor_annotations_are_indexed() {
        let kt = r#"package probe

annotation class MyAnn

class Foo @MyAnn constructor(val x: Int)

class Bar {
    @MyAnn
    constructor(y: Int)
}

class Baz {
    @MyAnn
    lateinit var z: String
}
"#;
        let p = kotlin::parse_kotlin(kt);

        let ann_refs: Vec<_> = p
            .occurrences
            .iter()
            .filter(|o| o.name == "MyAnn" && o.kind == OccKind::AnnotationRef)
            .collect();
        assert_eq!(
            ann_refs.len(),
            3,
            "primary, secondary and property annotations must all be indexed, got {ann_refs:?}"
        );
        let primary_line = kt
            .lines()
            .position(|l| l.contains("class Foo"))
            .unwrap() as u32;
        assert!(
            ann_refs.iter().any(|o| o.span.start_line == primary_line),
            "primary constructor annotation must be indexed at its own line"
        );
    }

    #[test]
    fn issue14_callable_ref_receivers_keep_their_chain() {
        let src = r#"package p
fun demo() {
    val a = ::topLevel.name
    val b = holder.service::execute.name
    val c = Foo::class.java.name
    val d = List<String>::class.java
}
"#;
        let p = kotlin::parse_kotlin(src);
        let chain_on_line = |name: &str, line: u32| {
            p.occurrences
                .iter()
                .find(|o| o.name == name && o.span.start_line == line)
                .map(|o| o.qualifier_chain.clone())
                .unwrap_or_else(|| panic!("missing {name} on line {line}: {:?}", p.occurrences))
        };
        // `::topLevel.name` must keep the callable-ref segment as its receiver chain (#14).
        assert_eq!(chain_on_line("name", 2), vec!["topLevel"]);
        assert_eq!(
            chain_on_line("name", 3),
            vec!["holder", "service", "execute"]
        );
        // `::class` yields a `KClass` receiver that survives further navigation.
        assert_eq!(chain_on_line("java", 4), vec!["KClass()"]);
        assert_eq!(chain_on_line("name", 4), vec!["KClass()", "java"]);
        assert_eq!(chain_on_line("java", 5), vec!["KClass()"]);
        // Type arguments of a generic `::class` receiver are still indexed as TypeRefs.
        assert!(p
            .occurrences
            .iter()
            .any(|o| o.name == "String" && o.kind == OccKind::TypeRef));
    }

    #[test]
    fn issue56_cast_receiver_preserves_qualifier_chain() {
        let src = r#"package p
open class Base { val prop: Int = 1 }
fun g(x: Any) {
    val a = (x as Base).prop
    val b = (x as? Base)?.prop
    val c = (x).prop
    val d = (x as AbstractMapFactory<K, V, *>).contributingMap
    val e = (x as com.example.Outer.Inner).nested
}
"#;
        let p = kotlin::parse_kotlin(src);
        let chains = |name: &str| {
            p.occurrences
                .iter()
                .filter(|o| o.name == name && o.kind == OccKind::MemberAccess)
                .map(|o| o.qualifier_chain.clone())
                .collect::<Vec<_>>()
        };
        // The cast type narrows the receiver: `as Base` and `as? Base` both become `Base()`,
        // while a plain parenthesized receiver still propagates `x` (#56).
        assert_eq!(
            chains("prop"),
            vec![
                vec!["Base()".to_string()],
                vec!["Base()".to_string()],
                vec!["x".to_string()],
            ]
        );
        // Generic casts erase to the base type but still resolve members on it.
        assert_eq!(
            chains("contributingMap"),
            vec![vec!["AbstractMapFactory()".to_string()]]
        );
        // Package qualifiers are dropped, nested type segments are kept.
        assert_eq!(
            chains("nested"),
            vec![vec!["Outer".to_string(), "Inner()".to_string()]]
        );
    }

    #[test]
    fn issue67_implicit_it_is_bound_for_non_trailing_lambdas() {
        let src = r#"package p
fun demo(other: Int) {
    padZip(other, { it to null }, { it to 1 })
    fold({ it }, { it + 1 })
    run(block = { it })
    list.map { it }
}
"#;
        let p = kotlin::parse_kotlin(src);
        let its: Vec<&LocalBinding> = p
            .locals
            .iter()
            .filter(|l| l.name == "it" && l.is_implicit)
            .collect();
        // 2 lambdas on line 3, 2 on line 4, 1 named argument on line 5, 1 trailing lambda on line 6.
        assert_eq!(
            its.len(),
            6,
            "expected implicit `it` for every lambda, got {:?}",
            p.locals
        );
        // Every implicit `it` binding must be scoped to the lambda that contains an `it` use.
        for lb in &its {
            assert!(
                p.occurrences
                    .iter()
                    .any(|o| o.name == "it" && lb.scope_span.contains_byte(o.span.start_byte)),
                "no `it` occurrence inside lambda scope {:?}",
                lb.scope_span
            );
        }
        // Non-trailing lambdas on the same line get distinct scopes (not one whole-call scope).
        let mut scopes: Vec<_> = its.iter().map(|l| l.scope_span).collect();
        scopes.sort_by_key(|s| s.start_byte);
        scopes.dedup();
        assert_eq!(scopes.len(), its.len(), "lambda scopes must not be merged");
    }

    /// #392: the for-loop variable must be visible from the body even when the iterable is
    /// not a plain chain (`extract_chain_segments` returns None for ranges, infix, `+`, `if`).
    #[test]
    fn for_loop_variable_is_visible_in_body_for_all_iterable_shapes() {
        for iterable in ["0..10", "0 until n", "xs + ys", "if (c) a else b"] {
            let src = format!("fun f() {{ for (i in {iterable}) {{ println(i) }} }}");
            let p = kotlin::parse_kotlin(&src);
            let binding = p
                .locals
                .iter()
                .find(|l| l.name == "i")
                .unwrap_or_else(|| panic!("no `i` binding for iterable `{iterable}`"));
            let use_pos = src.find("println").unwrap() as u32;
            assert!(
                binding.visible_from_byte <= use_pos,
                "`i` from `{iterable}` is only visible at {} but the body starts at {use_pos}",
                binding.visible_from_byte
            );
        }
    }

    /// #392: `fun(x: Int) { ... }` parameters are declarations, not plain references.
    #[test]
    fn anonymous_function_parameters_are_bound_locals() {
        let src = r#"fun f() {
    val g = fun(x: Int, y: String = "a"): Int { return x + 1 }
}"#;
        let p = kotlin::parse_kotlin(src);
        let x = p
            .locals
            .iter()
            .find(|l| l.name == "x")
            .expect("anonymous function parameter `x` must be a local binding");
        assert!(x.is_param);
        assert_eq!(x.declared_type.as_deref(), Some("Int"));
        let y = p
            .locals
            .iter()
            .find(|l| l.name == "y")
            .expect("`y` binding");
        assert_eq!(y.declared_type.as_deref(), Some("String"));

        let x_occs: Vec<&IdentOccurrence> =
            p.occurrences.iter().filter(|o| o.name == "x").collect();
        assert_eq!(x_occs[0].kind, OccKind::DeclName, "declaration occurrence");
        assert!(
            x_occs[1..].iter().all(|o| o.kind == OccKind::SimpleRef),
            "uses stay SimpleRef: {x_occs:?}"
        );

        // The binding is scoped to the anonymous function, not to the enclosing function.
        let anon_start = src.find("fun(x").unwrap() as u32;
        assert!(x.scope_span.start_byte <= anon_start);
        assert!(x.scope_span.start_byte >= src.find("val g").unwrap() as u32);
    }

    /// #392: the grammar emits `null_literal` / `prefix_expression`, not `null` /
    /// `unary_expression`, so these hints were previously always `Unknown`.
    #[test]
    fn arg_type_hints_cover_null_and_prefix_numeric_literals() {
        let src = "fun f() { g(null); g(-1); g(!true) }";
        let p = kotlin::parse_kotlin(src);
        let calls: Vec<&IdentOccurrence> = p
            .occurrences
            .iter()
            .filter(|o| o.name == "g" && o.kind == OccKind::Call)
            .collect();
        assert_eq!(calls.len(), 3);
        assert_eq!(p.call_arg_hints(calls[0].span), &[ArgTypeHint::Null]);
        assert_eq!(
            p.call_arg_hints(calls[1].span),
            &[ArgTypeHint::Type("Int".to_string())]
        );
        assert_eq!(
            p.call_arg_hints(calls[2].span),
            &[ArgTypeHint::Type("Boolean".to_string())],
            "prefix operand recursion still finds the boolean literal"
        );
    }

    /// #393: `spread_parameter` has no `name` field (the name lives in a nested
    /// `variable_declarator`), so the parameter identifier was emitted as a `SimpleRef` on top of
    /// the `DeclName` produced from the parameter summary.
    #[test]
    fn java_varargs_parameter_name_is_not_duplicated() {
        let p = java::parse_java("class A { void f(String... args) {} }");
        let args: Vec<&IdentOccurrence> =
            p.occurrences.iter().filter(|o| o.name == "args").collect();
        assert_eq!(
            args.len(),
            1,
            "expected exactly one `args` occurrence, got {:?}",
            args.iter().map(|o| o.kind).collect::<Vec<_>>()
        );
        assert_eq!(args[0].kind, OccKind::DeclName);
    }

    /// #393: explicit method type arguments (`Collections.<Foo>emptyList()`) are a
    /// `type_arguments` field that `handle_method_invocation` never walked.
    #[test]
    fn java_explicit_method_type_arguments_are_walked() {
        let p = java::parse_java(
            "class A { void f() { java.util.Collections.<Foo>emptyList(); } }",
        );
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "Foo" && o.kind == OccKind::TypeRef),
            "missing Foo TypeRef: {:?}",
            p.occurrences
                .iter()
                .map(|o| (o.name.as_str(), o.kind))
                .collect::<Vec<_>>()
        );
    }
    /// #452: `super@Label` / `super<T>@Label` must produce an occurrence (mirroring
    /// `this@Label`) and keep the full label text in the qualifier chain.
    #[test]
    fn kotlin_super_labels_are_occurrences_and_chain_segments() {
        let src = r#"package p
open class Base
class Outer : Base() {
    fun f() {
        super@Outer.ping()
        super<Base>@Outer.pong()
    }
}
"#;
        let p = kotlin::parse_kotlin(src);
        for name in ["super@Outer", "super<Base>@Outer"] {
            let occ: Vec<&IdentOccurrence> =
                p.occurrences.iter().filter(|o| o.name == name).collect();
            assert_eq!(occ.len(), 1, "expected exactly one {name}: {occ:?}");
            assert_eq!(
                &src[occ[0].span.start_byte as usize..occ[0].span.end_byte as usize],
                "Outer",
                "the span must cover only the label after @"
            );
            assert_eq!(occ[0].kind, OccKind::SimpleRef);
        }
        let chain = |name: &str| {
            p.occurrences
                .iter()
                .find(|o| o.name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
                .qualifier_chain
                .iter()
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(chain("ping"), vec!["super@Outer"]);
        assert_eq!(chain("pong"), vec!["super<Base>@Outer"]);
    }

    /// #452: the implicit `field` of a getter/setter is a local binding typed as the
    /// property, so `field.size` and `field = value` resolve instead of dangling.
    #[test]
    fn kotlin_accessor_field_is_an_implicit_local() {
        let src = r#"package p
class A {
    var size: Int = 0
        get() = field
        set(value) { field = value }
}
"#;
        let p = kotlin::parse_kotlin(src);
        let fields: Vec<&LocalBinding> = p.locals.iter().filter(|l| l.name == "field").collect();
        assert_eq!(
            fields.len(),
            2,
            "getter and setter each bind `field`: {fields:?}"
        );
        for lb in &fields {
            assert!(lb.is_implicit);
            assert_eq!(lb.declared_type.as_deref(), Some("Int"));
        }
        for occ in p
            .occurrences
            .iter()
            .filter(|o| o.name == "field" && o.kind == OccKind::SimpleRef)
        {
            assert!(
                fields
                    .iter()
                    .any(|lb| lb.scope_span.contains_byte(occ.span.start_byte)),
                "`field` at {:?} has no binding in scope",
                occ.span
            );
        }
    }

    /// #452: annotations on a `typealias` are walked like on every other declaration.
    #[test]
    fn kotlin_typealias_modifiers_are_walked() {
        let src = "@Deprecated(\"old\") typealias Old = New\n";
        let p = kotlin::parse_kotlin(src);
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "Deprecated" && o.kind == OccKind::AnnotationRef),
            "missing AnnotationRef for the typealias annotation: {:?}",
            p.occurrences
                .iter()
                .map(|o| (o.name.as_str(), o.kind))
                .collect::<Vec<_>>()
        );
    }

    /// #453: a member call's own explicit type arguments must reach the chain hint.
    #[test]
    fn kotlin_member_call_type_arguments_reach_the_chain_hint() {
        let src = r#"package p
fun f() {
    val x = repo.get<Item>()
    val y = list.map<Int> { it }
}
"#;
        let p = kotlin::parse_kotlin(src);
        for (name, expected) in [("x", "Item"), ("y", "Int")] {
            let lb = p
                .locals
                .iter()
                .find(|l| l.name == name)
                .unwrap_or_else(|| panic!("missing local {name}"));
            match lb.init_hint.as_ref() {
                Some(InitExprHint::Chain { type_args, .. }) => {
                    assert_eq!(type_args, &[expected.to_string()], "local {name}")
                }
                other => panic!("local {name} has no chain hint: {other:?}"),
            }
        }
    }

    /// #453: an untyped setter parameter takes the property's type, not the enclosing
    /// function's return type.
    #[test]
    fn kotlin_local_setter_parameter_uses_property_type() {
        let src = r#"package p
fun f(): String {
    var n: Int = 0
    set(value) { field = value }
    return ""
}
"#;
        let p = kotlin::parse_kotlin(src);
        let value = p
            .locals
            .iter()
            .find(|l| l.name == "value")
            .expect("setter parameter");
        assert_eq!(value.declared_type.as_deref(), Some("Int"));
    }

    /// #454: a function declared in an `init` block is scoped to that block, not class-wide.
    #[test]
    fn kotlin_init_block_declarations_have_their_own_scope() {
        let src = r#"package p
class A {
    init { fun helper() {} }
    fun other() { helper() }
}
"#;
        let p = kotlin::parse_kotlin(src);
        let helper = p
            .decls
            .iter()
            .find(|d| d.name == "helper")
            .expect("local helper");
        assert_ne!(
            helper.fqn, "p.A.helper",
            "helper must not be a class member"
        );
        let parent = helper
            .parent_idx
            .map(|i| (p.decls[i as usize].name.clone(), p.decls[i as usize].kind));
        assert!(
            !matches!(parent, Some((_, k)) if k.is_type()),
            "helper must not be parented to the class: {parent:?}"
        );
    }

    /// #454: `fun Foo.() {}` emits the receiver type and registers a dispatch scope.
    #[test]
    fn kotlin_anonymous_function_receiver_is_emitted_and_scoped() {
        let src = "package p\nfun use() { val x = fun Foo.() { length } }\n";
        let p = kotlin::parse_kotlin(src);
        let foo: Vec<&IdentOccurrence> = p.occurrences.iter().filter(|o| o.name == "Foo").collect();
        assert_eq!(
            foo.len(),
            1,
            "receiver must be emitted exactly once: {foo:?}"
        );
        assert_eq!(foo[0].kind, OccKind::TypeRef);
        assert!(
            p.locals
                .iter()
                .any(|l| l.name == "$lambda_receiver" && l.declared_type.as_deref() == Some("Foo")),
            "missing implicit receiver scope: {:?}",
            p.locals
        );
    }

    /// #454: an outermost `(Foo)` still yields the declared type and the TypeRef.
    #[test]
    fn kotlin_parenthesized_types_are_extracted() {
        let src = r#"package p
class C(x: (Baz)) {
    val y: (Foo) = make()
    fun g(): (Bar) = h()
}
"#;
        let p = kotlin::parse_kotlin(src);
        let y = p.decls.iter().find(|d| d.name == "y").expect("property y");
        assert_eq!(y.return_type.as_deref(), Some("Foo"));
        let g = p.decls.iter().find(|d| d.name == "g").expect("function g");
        assert_eq!(g.return_type.as_deref(), Some("Bar"));
        let c = p.decls.iter().find(|d| d.name == "C").expect("class C");
        assert_eq!(
            c.params.first().and_then(|p| p.type_ref.as_deref()),
            Some("Baz")
        );
        for name in ["Foo", "Bar", "Baz"] {
            assert!(
                p.occurrences
                    .iter()
                    .any(|o| o.name == name && o.kind == OccKind::TypeRef),
                "missing TypeRef {name}: {:?}",
                p.occurrences
                    .iter()
                    .map(|o| (o.name.as_str(), o.kind))
                    .collect::<Vec<_>>()
            );
        }
    }

    /// #478: an untyped setter parameter must not inherit the enclosing function's return type.
    #[test]
    fn kotlin_setter_parameter_does_not_inherit_enclosing_return_type() {
        let src = r#"package p
fun f(): String {
    var items = mutableListOf<Int>()
    set(value) { field = value }
    return ""
}
"#;
        let p = kotlin::parse_kotlin(src);
        let value = p
            .locals
            .iter()
            .find(|l| l.name == "value")
            .expect("setter parameter");
        assert_ne!(
            value.declared_type.as_deref(),
            Some("String"),
            "setter parameter inherited the enclosing return type"
        );
    }

    /// #478: each destructured member property gets its own span and component hint.
    #[test]
    fn kotlin_destructured_member_components_have_distinct_spans_and_hints() {
        let src = "package p\nclass C(p: Pair<Int, String>) { val (a, b) = p }\n";
        let p = kotlin::parse_kotlin(src);
        let a = p.decls.iter().find(|d| d.name == "a").expect("a");
        let b = p.decls.iter().find(|d| d.name == "b").expect("b");
        assert_ne!(a.full_span, b.full_span, "components share one full_span");
        let index = |d: &DeclSummary| match d.init_hint.as_ref() {
            Some(InitExprHint::DestructuredComponent { index, .. }) => Some(*index),
            _ => None,
        };
        assert_eq!(index(a), Some(0), "a hint: {:?}", a.init_hint);
        assert_eq!(index(b), Some(1), "b hint: {:?}", b.init_hint);
    }

    /// #478: Kotlin 2.2 `field = expr` backing fields are initializers.
    #[test]
    fn kotlin_backing_field_is_an_initializer() {
        let src = "package p\nclass C { val x field = compute() }\n";
        let p = kotlin::parse_kotlin(src);
        let x = p.decls.iter().find(|d| d.name == "x").expect("x");
        match x.init_hint.as_ref() {
            Some(InitExprHint::Chain { segments, .. }) => {
                assert_eq!(segments, &["compute".to_string()])
            }
            other => panic!("backing field produced no initializer hint: {other:?}"),
        }
    }

    /// An infix call is a one-argument call on the left operand: both the initializer hint and
    /// the argument hint keep the left chain and append the operator (`key to value`).
    #[test]
    fn kotlin_infix_expression_keeps_the_left_chain() {
        let src = "package p\nfun f(key: K, value: V) {\n    val pair = key to value\n    consume(key to value)\n}\n";
        let p = kotlin::parse_kotlin(src);
        let pair = p.locals.iter().find(|l| l.name == "pair").expect("pair");
        match pair.init_hint.as_ref() {
            Some(InitExprHint::Chain {
                segments,
                last_is_call,
                ..
            }) => {
                assert_eq!(segments, &["key".to_string(), "to".to_string()]);
                assert!(last_is_call, "the operator segment is a call");
            }
            other => panic!("infix initializer produced no chain hint: {other:?}"),
        }
        let consume = p
            .occurrences
            .iter()
            .find(|o| o.name == "consume")
            .expect("consume occurrence");
        match p.call_arg_hints(consume.span).first() {
            Some(ArgTypeHint::Chain { segments, .. }) => {
                assert_eq!(segments, &["key".to_string(), "to".to_string()]);
            }
            other => panic!("infix argument produced no chain hint: {other:?}"),
        }
    }

    /// #478: a primary-constructor parameter used by a backing field is in scope.
    #[test]
    fn kotlin_primary_ctor_param_is_allowed_in_backing_field() {
        let src = "package p\nclass C(p: Int) { val x: Int field = p }\n";
        let p = kotlin::parse_kotlin(src);
        let occ = p
            .occurrences
            .iter()
            .find(|o| o.name == "p" && o.kind == OccKind::SimpleRef)
            .expect("p reference");
        let param = p
            .locals
            .iter()
            .find(|l| l.name == "p")
            .expect("constructor parameter");
        assert!(
            param
                .allowed_spans
                .iter()
                .any(|sp| sp.contains_byte(occ.span.start_byte)),
            "constructor parameter is not allowed at its backing-field use: {:?}",
            param.allowed_spans
        );
    }

    /// #478: a destructured lambda parameter's type annotation is walked.
    #[test]
    fn kotlin_destructured_lambda_parameter_type_is_walked() {
        let src = "package p\nfun f() { list.map { (k, v): Map.Entry<K, V> -> k } }\n";
        let p = kotlin::parse_kotlin(src);
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "Entry" && o.kind == OccKind::TypeRef),
            "missing TypeRef for the destructured lambda parameter annotation: {:?}",
            p.occurrences
                .iter()
                .map(|o| (o.name.as_str(), o.kind))
                .collect::<Vec<_>>()
        );
    }

    /// #505: parameter names inside a function type are type syntax, not references. If they
    /// were indexed, a same-named symbol in scope could resolve to them and rename would
    /// rewrite the name inside the type annotation.
    #[test]
    fn kotlin_function_type_parameter_names_are_not_occurrences() {
        let src = r#"package demo
import androidx.compose.foundation.layout.PaddingValues
fun configure(cb: (innerPadding: Int, outerMargin: PaddingValues) -> Unit) { cb(1, 2) }
class Holder { fun run(content: (innerPadding: Int) -> Unit) = content(0) }
fun nested(outer: ((deep: Int) -> Unit) -> Unit) {}
val handler: (slot: Int) -> Unit = {}
"#;
        let p = kotlin::parse_kotlin(src);
        let indexed: Vec<(&str, OccKind)> = p
            .occurrences
            .iter()
            .filter(|o| matches!(o.name.as_str(), "innerPadding" | "outerMargin" | "deep" | "slot"))
            .map(|o| (o.name.as_str(), o.kind))
            .collect();
        assert!(
            indexed.is_empty(),
            "function-type parameter names were indexed as occurrences: {indexed:?}"
        );
        for name in ["Int", "PaddingValues"] {
            assert!(
                p.occurrences
                    .iter()
                    .any(|o| o.name == name && o.kind == OccKind::TypeRef),
                "missing TypeRef {name}: {:?}",
                p.occurrences
                    .iter()
                    .map(|o| (o.name.as_str(), o.kind))
                    .collect::<Vec<_>>()
            );
        }
        // The declared parameters/properties are still bound, and `cb` is still callable.
        for name in ["cb", "content", "outer"] {
            assert!(
                p.locals.iter().any(|l| l.name == name),
                "parameter {name} is no longer bound: {:?}",
                p.locals.iter().map(|l| l.name.as_str()).collect::<Vec<_>>()
            );
        }
        assert!(p.decls.iter().any(|d| d.name == "handler"));
    }

    /// #505: a function type used as a lambda parameter type must still bind the parameter.
    #[test]
    fn kotlin_lambda_param_with_function_type_still_binds() {
        let src = "package p\nfun f() { val g = { cb: (Int) -> Unit -> cb(1) } }\n";
        let p = kotlin::parse_kotlin(src);
        assert!(
            p.locals.iter().any(|l| l.name == "cb"),
            "lambda parameter `cb` is not bound: {:?}",
            p.locals.iter().map(|l| l.name.as_str()).collect::<Vec<_>>()
        );
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "Int" && o.kind == OccKind::TypeRef),
            "lambda parameter function type lost its TypeRef: {:?}",
            p.occurrences
                .iter()
                .map(|o| (o.name.as_str(), o.kind))
                .collect::<Vec<_>>()
        );
    }

    /// #484: a destructured lambda parameter is ONE parameter: every component shares the
    /// same `param_index`, and the next parameter increments it only once.
    #[test]
    fn kotlin_lambda_destructured_params_share_one_param_index() {
        let src = "package p\nfun f() { list.forEach { (a, b), c -> a } }\n";
        let p = kotlin::parse_kotlin(src);
        let hint = |name: &str| {
            p.locals
                .iter()
                .find(|l| l.name == name)
                .unwrap_or_else(|| panic!("missing {name}: {:?}", p.locals))
                .init_hint
                .clone()
        };
        for (name, expected_index) in [("a", 0usize), ("b", 1)] {
            match hint(name) {
                Some(InitExprHint::DestructuredComponent { inner, index }) => {
                    assert_eq!(index, expected_index, "{name} component index");
                    match *inner {
                        InitExprHint::LambdaParam { param_index, .. } => assert_eq!(
                            param_index, 0,
                            "{name} must share the first parameter index"
                        ),
                        other => panic!("{name} inner hint: {other:?}"),
                    }
                }
                other => panic!("{name} hint: {other:?}"),
            }
        }
        match hint("c") {
            Some(InitExprHint::LambdaParam { param_index, .. }) => {
                assert_eq!(param_index, 1, "the parameter after a destructuring increments once")
            }
            other => panic!("c hint: {other:?}"),
        }
    }

    /// #484: a standalone `destructuring_declaration` binds its components like the lambda case.
    #[test]
    fn kotlin_standalone_destructuring_declaration_binds_components() {
        let src = "package p\nfun f() { (a, b) = pair }\n";
        let p = kotlin::parse_kotlin(src);
        for (name, expected_index) in [("a", 0usize), ("b", 1)] {
            let lb = p
                .locals
                .iter()
                .find(|l| l.name == name)
                .unwrap_or_else(|| panic!("missing local {name}: {:?}", p.locals));
            match lb.init_hint.as_ref() {
                Some(InitExprHint::DestructuredComponent { index, .. }) => {
                    assert_eq!(*index, expected_index)
                }
                other => panic!("{name} hint: {other:?}"),
            }
            assert_eq!(
                p.occurrences
                    .iter()
                    .filter(|o| o.name == name && o.kind == OccKind::DeclName)
                    .count(),
                1,
                "{name} must be declared exactly once"
            );
        }
    }

    /// #484: a lambda argument carries the type hint of its last expression.
    #[test]
    fn kotlin_lambda_argument_has_return_hint() {
        let src = "package p\nfun f() { run { 42 } }\n";
        let p = kotlin::parse_kotlin(src);
        let call = p
            .occurrences
            .iter()
            .find(|o| o.name == "run")
            .expect("run occurrence");
        let hints = p.call_arg_hints(call.span);
        assert!(
            hints.iter().any(|h| matches!(
                h.value(),
                ArgTypeHint::Lambda { return_hint: Some(r), .. }
                    if **r == ArgTypeHint::Type("Int".to_string())
            )),
            "missing lambda return hint: {hints:?}"
        );
    }

    /// #486: explicit context receivers are recorded on the declaration.
    #[test]
    fn kotlin_context_receivers_are_recorded_on_decls() {
        let src = "package p\n\ncontext(A, B)\nfun foo() {}\n\ncontext(MyScope)\nfun legacy() {}\n";
        let p = kotlin::parse_kotlin(src);
        let foo = p.decls.iter().find(|d| d.name == "foo").expect("foo");
        assert_eq!(foo.context_receivers, vec!["A".to_string(), "B".to_string()]);
        let legacy = p.decls.iter().find(|d| d.name == "legacy").expect("legacy");
        assert_eq!(legacy.context_receivers, vec!["MyScope".to_string()]);
    }

    /// #485: a Kotlin 2.1 `when` guard is inside the smart-cast scope.
    #[test]
    fn kotlin_when_guard_is_smart_cast_scoped() {
        let src = "package p\nfun f(x: Any) { when (x) { is String if x.length > 0 -> x } }\n";
        let p = kotlin::parse_kotlin(src);
        let guard_x = p
            .occurrences
            .iter()
            .filter(|o| o.name == "x" && o.kind == OccKind::SimpleRef)
            .find(|o| o.span.start_byte > src.find("if ").unwrap() as u32)
            .expect("x in the guard");
        assert!(
            p.smart_casts.iter().any(|c| c.cast_type == "String"
                && c.scope_span.contains_byte(guard_x.span.start_byte)),
            "guard occurrence is outside the smart-cast scope: {:?}",
            p.smart_casts
        );
    }

    /// #486: `@JvmOverloads`, `fun interface` and explicit getters are recorded as modifiers.
    #[test]
    fn kotlin_jvm_overloads_fun_interface_and_custom_getter() {
        let src = "package p\n\n@JvmOverloads\nfun overloaded(a: Int = 1) {}\n\nfun interface Callback { fun invoke(x: Int) }\n\nval custom: Int get() = 0\nval plain: Int = 1\nval sibling: Int\n    get() = 2\n";
        let p = kotlin::parse_kotlin(src);
        let overloaded = p.decls.iter().find(|d| d.name == "overloaded").expect("overloaded");
        assert!(overloaded.modifiers.is_jvm_overloads, "@JvmOverloads not recorded");
        let callback = p.decls.iter().find(|d| d.name == "Callback").expect("Callback");
        assert_eq!(callback.kind, DeclKind::Interface);
        assert!(callback.modifiers.is_fun_interface, "fun interface not recorded");
        let custom = p.decls.iter().find(|d| d.name == "custom").expect("custom");
        assert!(custom.modifiers.has_custom_getter, "custom getter not recorded");
        let plain = p.decls.iter().find(|d| d.name == "plain").expect("plain");
        assert!(!plain.modifiers.has_custom_getter, "default getter must not be custom");
        let sibling = p.decls.iter().find(|d| d.name == "sibling").expect("sibling");
        assert!(
            sibling.modifiers.has_custom_getter,
            "ASI sibling getter not recorded"
        );
    }

    /// #479: KDoc on enum entries after the first is separated by a visible comma.
    #[test]
    fn kotlin_enum_entry_kdoc_after_the_first_entry_is_kept() {
        let src = "package p\nenum class E { /** red */ RED, /** green */ GREEN }\n";
        let p = kotlin::parse_kotlin(src);
        let red = p.decls.iter().find(|d| d.name == "RED").expect("RED");
        let green = p.decls.iter().find(|d| d.name == "GREEN").expect("GREEN");
        assert_eq!(red.doc.as_deref(), Some("red"));
        assert_eq!(green.doc.as_deref(), Some("green"));
    }

    /// #479: `val (local = source)` keeps a reference to the renamed source property.
    #[test]
    fn kotlin_destructuring_renaming_source_is_a_reference() {
        for src in [
            "package p\nfun f() { val (name = personName, age = personAge) = person }\n",
            "package p\nclass C { val (name = personName, age = personAge) = person }\n",
        ] {
            let p = kotlin::parse_kotlin(src);
            for name in ["personName", "personAge"] {
                let occs: Vec<_> = p.occurrences.iter().filter(|o| o.name == name).collect();
                assert_eq!(occs.len(), 1, "{name} in {src:?}: {occs:?}");
                assert_eq!(occs[0].kind, OccKind::SimpleRef, "{name} in {src:?}");
            }
            for name in ["name", "age"] {
                assert_eq!(
                    p.occurrences
                        .iter()
                        .filter(|o| o.name == name && o.kind == OccKind::DeclName)
                        .count(),
                    1,
                    "{name} in {src:?}"
                );
            }
        }
    }

    /// #408: `a.b[i] = 1` is a `directly_assignable_expression` whose `indexing_suffix` was
    /// dropped by the navigation walker, so the index expression `i` vanished entirely.
    #[test]
    fn kotlin_assignment_lhs_indexing_suffix_emits_index_once() {
        let src = "fun g(a: A, i: Int) { a.b[i] = 1 }";
        let p = kotlin::parse_kotlin(src);
        let index_start = src.find("a.b[").unwrap() as u32;
        let index_occs: Vec<&IdentOccurrence> = p
            .occurrences
            .iter()
            .filter(|o| o.name == "i" && o.span.start_byte > index_start)
            .collect();
        assert_eq!(
            index_occs.len(),
            1,
            "index expression must be emitted exactly once: {:?}",
            p.occurrences
                .iter()
                .map(|o| (o.name.as_str(), o.kind, o.span.start_byte))
                .collect::<Vec<_>>()
        );
        assert_eq!(index_occs[0].kind, OccKind::SimpleRef);
        assert!(index_occs[0].qualifier_chain.as_slice().is_empty());
    }

    /// #408: an index in the middle of the assignment LHS must keep the following member bound
    /// to the element type (`get` sentinel) and still emit the index exactly once.
    #[test]
    fn kotlin_assignment_lhs_indexing_suffix_mid_chain_models_element_receiver() {
        let src = "fun g(a: A, i: Int) { a.b[i].c = 1 }";
        let p = kotlin::parse_kotlin(src);
        let index_occs: Vec<&IdentOccurrence> = p
            .occurrences
            .iter()
            .filter(|o| o.name == "i" && o.kind == OccKind::SimpleRef)
            .collect();
        assert_eq!(index_occs.len(), 1, "index expression emitted once: {index_occs:?}");
        let c_occs: Vec<&IdentOccurrence> = p.occurrences.iter().filter(|o| o.name == "c").collect();
        assert_eq!(c_occs.len(), 1, "`c` emitted once: {c_occs:?}");
        assert_eq!(
            c_occs[0].qualifier_chain.as_slice(),
            &["a".to_string(), "b".to_string(), "get".to_string()],
            "`a.b[i].c` receiver must be the element type"
        );
    }

    /// #408 read side: `a.b[i]` is an `indexing_expression`, already walked generically. Keep it
    /// pinned so the assignment-LHS fix can never introduce a duplicate on the read path.
    #[test]
    fn kotlin_read_side_indexing_expression_emits_index_once() {
        for src in [
            "fun g(a: A, i: Int) { val x = a.b[i] }",
            "fun g(a: A, i: Int) { a.b[i].c() }",
            "fun g(a: A, i: Int) { a.b[i]++ }",
        ] {
            let p = kotlin::parse_kotlin(src);
            let index_occs: Vec<&IdentOccurrence> = p
                .occurrences
                .iter()
                .filter(|o| o.name == "i" && o.kind == OccKind::SimpleRef)
                .collect();
            assert_eq!(index_occs.len(), 1, "index emitted once in {src:?}: {index_occs:?}");
        }
    }

    /// #488: a mid-keystroke buffer ends a line with a dangling `.` right before the next
    /// member declaration. Tree-sitter folds that declaration into the previous expression as
    /// an `infix_expression`/`ERROR`, so it must be recovered as a member property (never a
    /// local) while the genuinely local `u` stays a local binding.
    #[test]
    fn kotlin_error_resilient_member_property_recovery() {
        let src = r#"class Repo(val api: Api) { val broken = api.
 val healthy: String = "ok"
 fun load() { val u = api. } }"#;
        let p = kotlin::parse_kotlin(src);

        let healthy = p
            .decls
            .iter()
            .find(|d| d.name == "healthy")
            .unwrap_or_else(|| {
                panic!(
                    "healthy must be a declaration, got {:?}",
                    p.decls.iter().map(|d| &d.name).collect::<Vec<_>>()
                )
            });
        assert_eq!(healthy.kind, DeclKind::Property);
        assert_eq!(
            healthy.parent_idx.map(|i| p.decls[i as usize].name.as_str()),
            Some("Repo"),
            "recovered member must hang off the class, not the broken property"
        );
        assert!(
            p.locals.iter().all(|l| l.name != "healthy"),
            "member property must not be evicted to locals"
        );
        assert!(p.locals.iter().any(|l| l.name == "u"), "u must stay a local");

        // No duplicate declarations / DeclName occurrences for a recovered member.
        let healthy_decls = p.decls.iter().filter(|d| d.name == "healthy").count();
        assert_eq!(healthy_decls, 1, "healthy declared exactly once");
        let healthy_names = p
            .occurrences
            .iter()
            .filter(|o| o.name == "healthy" && o.kind == OccKind::DeclName)
            .count();
        assert_eq!(healthy_names, 1, "one DeclName occurrence for healthy");
    }

    /// #535: recovery must only fire for genuinely broken dots. An unrelated unbalanced `(`
    /// already puts the file in error state; a valid `stateFlow.` continuation before a line
    /// starting with the soft keyword `value` must keep its qualifier chain instead of being
    /// rewritten to a space (which would silently unqualify `value`).
    #[test]
    fn kotlin_valid_dangling_dot_before_soft_keyword_keeps_qualifier() {
        let src = "fun f() {\n    val broken = (\n    val v = stateFlow.\n        value\n}\n";
        let p = kotlin::parse_kotlin(src);
        let value = p
            .occurrences
            .iter()
            .find(|o| o.name == "value")
            .unwrap_or_else(|| {
                panic!(
                    "value occurrence missing: {:?}",
                    p.occurrences.iter().map(|o| (o.name, o.kind)).collect::<Vec<_>>()
                )
            });
        assert_eq!(
            value.qualifier_chain,
            vec!["stateFlow"],
            "a valid navigation dot must never be recovered away"
        );
    }

    /// #488: a malformed Java header (`void ()`) parses with a MISSING name. The body must
    /// still be indexed and no empty-name declaration may be emitted.
    #[test]
    fn java_error_resilient_body_recovery() {
        let src = "class Repo { void () { int u = 1; } int healthy = 2; }";
        let p = java::parse_java(src);
        assert!(
            p.decls.iter().all(|d| !d.name.is_empty()),
            "no empty-name declarations: {:?}",
            p.decls.iter().map(|d| &d.name).collect::<Vec<_>>()
        );
        assert!(
            p.decls.iter().any(|d| d.name == "healthy" && d.kind == DeclKind::Field),
            "healthy field recovered: {:?}",
            p.decls.iter().map(|d| (&d.name, d.kind)).collect::<Vec<_>>()
        );
        assert!(p.locals.iter().any(|l| l.name == "u"), "u local recovered");
    }

}

#[cfg(test)]
mod java17_tests {
    use crate::java::parse_java;
    use crate::model::*;

    #[test]
    fn java17_records_var_and_instanceof_patterns() {
        let src = r#"package com.demo;
public record User(String name, int age) {}
class Demo {
    void run(Object o) {
        var u = new User("Ada", 30);
        if (o instanceof User casted) { casted.name(); }
    }
}
"#;
        let p = parse_java(src);

        let rec = p.decls.iter().find(|d| d.name == "User").unwrap();
        assert_eq!(
            rec.params.len(),
            2,
            "record components must become ctor params"
        );
        assert_eq!(rec.params[0].name, "name");
        assert_eq!(rec.params[1].name, "age");
        assert!(
            p.decls.iter().any(|d| d.name == "name"
                && d.parent_idx == Some(0)
                && d.return_type.as_deref() == Some("String")),
            "record accessor User.name missing: {:?}",
            p.decls
                .iter()
                .map(|d| (&d.name, d.parent_idx))
                .collect::<Vec<_>>()
        );

        // `var` must not emit a spurious TypeRef.
        assert!(
            !p.occurrences.iter().any(|o| o.name == "var"),
            "spurious TypeRef(var): {:?}",
            p.occurrences
                .iter()
                .filter(|o| o.name == "var")
                .collect::<Vec<_>>()
        );
        let u = p.locals.iter().find(|l| l.name == "u").unwrap();
        assert_eq!(u.declared_type, None, "var must be inferred");
        match &u.init_hint {
            Some(InitExprHint::Chain {
                segments,
                last_is_call,
                ..
            }) => {
                assert!(
                    segments.iter().any(|s| s.trim_end_matches("()") == "User"),
                    "{segments:?}"
                );
                assert!(*last_is_call, "new User(...) must be a call");
            }
            other => panic!("expected Chain init hint, got {other:?}"),
        }

        let casted = p
            .locals
            .iter()
            .find(|l| l.name == "casted")
            .expect("instanceof pattern binding");
        assert_eq!(casted.declared_type.as_deref(), Some("User"));
    }

    #[test]
    fn java_record_pattern_binds_components_not_the_type() {
        let src = r#"package com.demo;
record User(String name, int age) {}
class Demo {
    void run(Object o) {
        switch (o) {
            case User(String n, int a) -> n.length();
            default -> {}
        }
    }
}
"#;
        let p = parse_java(src);
        let locals: Vec<&str> = p.locals.iter().map(|l| l.name.as_str()).collect();
        assert!(locals.contains(&"n"), "{locals:?}");
        assert!(locals.contains(&"a"), "{locals:?}");
        assert!(
            !locals.contains(&"User"),
            "record type bound as a variable: {locals:?}"
        );
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "User" && o.kind == OccKind::TypeRef),
            "record type should be a TypeRef"
        );
        let n = p.locals.iter().find(|l| l.name == "n").unwrap();
        assert_eq!(n.declared_type.as_deref(), Some("String"));
    }

    #[test]
    fn java_var_in_for_and_try_resources_is_inferred() {
        let src = r#"package com.demo;
class Demo {
    void run(java.util.List<String> xs) {
        for (var x : xs) { x.length(); }
        try (var in = open()) { in.read(); }
    }
    java.io.InputStream open() { return null; }
}
"#;
        let p = parse_java(src);
        assert!(
            !p.occurrences.iter().any(|o| o.name == "var"),
            "spurious TypeRef(var): {:?}",
            p.occurrences
                .iter()
                .filter(|o| o.name == "var")
                .collect::<Vec<_>>()
        );
        let x = p.locals.iter().find(|l| l.name == "x").unwrap();
        assert_eq!(x.declared_type, None, "enhanced-for var must be inferred");
        assert!(matches!(
            x.init_hint,
            Some(InitExprHint::ForLoopElement { .. })
        ));
        let in_res = p.locals.iter().find(|l| l.name == "in").unwrap();
        assert_eq!(
            in_res.declared_type, None,
            "try-with-resources var must be inferred"
        );
        match &in_res.init_hint {
            Some(InitExprHint::Chain {
                segments,
                last_is_call,
                ..
            }) => {
                assert_eq!(segments, &vec!["open".to_string()]);
                assert!(*last_is_call, "open() must be a call");
            }
            other => panic!("expected Chain init hint, got {other:?}"),
        }
    }

    #[test]
    fn java_interface_constants_and_annotation_elements_are_indexed() {
        let src = r#"package p;
public interface Consts {
    int LIMIT = 10;
}
@interface Marker {
    String value();
    int count() default 0;
    int NESTED = 1;
}
"#;
        let p = parse_java(src);
        let idx = |name: &str| p.decls.iter().position(|d| d.name == name).unwrap();
        let consts = idx("Consts");
        let marker = idx("Marker");

        let limit = &p.decls[idx("LIMIT")];
        assert_eq!(limit.kind, DeclKind::Field);
        assert_eq!(limit.parent_idx, Some(consts as u32));
        assert_eq!(limit.visibility, Visibility::Public);
        assert!(limit.modifiers.is_static, "interface constant is static");
        assert!(
            !limit.modifiers.is_mutable,
            "interface constant is implicitly final"
        );
        assert_eq!(limit.return_type.as_deref(), Some("int"));
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "LIMIT" && o.kind == OccKind::DeclName)
        );

        let value = &p.decls[idx("value")];
        assert_eq!(value.kind, DeclKind::Function);
        assert_eq!(value.parent_idx, Some(marker as u32));
        assert_eq!(value.return_type.as_deref(), Some("String"));
        let count = &p.decls[idx("count")];
        assert_eq!(count.kind, DeclKind::Function);
        assert_eq!(count.parent_idx, Some(marker as u32));
        assert_eq!(count.return_type.as_deref(), Some("int"));
        assert!(
            p.occurrences
                .iter()
                .any(|o| o.name == "count" && o.kind == OccKind::DeclName)
        );

        // A constant nested in `@interface` is still a static final member.
        let nested = &p.decls[idx("NESTED")];
        assert_eq!(nested.kind, DeclKind::Field);
        assert_eq!(nested.parent_idx, Some(marker as u32));
        assert!(nested.modifiers.is_static && !nested.modifiers.is_mutable);
    }

    #[test]
    fn java_cast_receiver_keeps_the_cast_type() {
        let src = r#"package p;
class A {
    int f(Object o) { return ((Foo) o).bar(); }
    int g(Object o) { return ((com.example.Foo) o).baz(); }
}
"#;
        let p = parse_java(src);
        let bar = p.occurrences.iter().find(|o| o.name == "bar").unwrap();
        assert_eq!(
            bar.kind,
            OccKind::MemberCall,
            "cast receiver must be a member call"
        );
        assert_eq!(bar.qualifier_chain, vec!["Foo()"]);
        let baz = p.occurrences.iter().find(|o| o.name == "baz").unwrap();
        assert_eq!(baz.kind, OccKind::MemberCall);
        assert_eq!(
            baz.qualifier_chain,
            vec!["Foo()"],
            "package qualifiers must be stripped from the cast type"
        );
    }

    #[test]
    fn java_negated_pattern_guard_scopes_the_binding_after_the_if() {
        let src = r#"package p;
class A {
    int f(Object o) {
        if (!(o instanceof Foo f)) return 0;
        return f.bar();
    }
    int g(Object o) {
        if (!(o instanceof Foo f)) throw new IllegalStateException();
        return f.bar();
    }
}
"#;
        let p = parse_java(src);
        let use_byte = src.find("f.bar()").unwrap() as u32;
        let f = p
            .locals
            .iter()
            .find(|l| l.name == "f")
            .expect("pattern binding f");
        assert!(
            f.scope_span.contains_byte(use_byte),
            "negated guard binding must be in scope after the if: {:?}",
            f.scope_span
        );
        assert!(
            f.scope_span.start_byte >= src.find("if (").unwrap() as u32,
            "scope must not start before the guard"
        );
    }

    #[test]
    fn java_record_compact_constructor_binds_record_components() {
        let src = r#"package p;
record Data(int a, String b) {
    public Data {
        if (a < 0) throw new IllegalArgumentException();
        b = b.trim();
    }
}
"#;
        let p = parse_java(src);
        let rec_idx = p
            .decls
            .iter()
            .position(|d| d.name == "Data" && d.kind == DeclKind::Class)
            .unwrap() as u32;
        let ctor = p
            .decls
            .iter()
            .find(|d| d.kind == DeclKind::Constructor && d.parent_idx == Some(rec_idx))
            .expect("compact constructor decl");
        assert_eq!(ctor.params.len(), 2);
        let a = p
            .locals
            .iter()
            .find(|l| l.name == "a")
            .expect("compact ctor parameter a");
        assert!(a.is_param);
        assert_eq!(a.declared_type.as_deref(), Some("int"));
        let a_use = src.find("a < 0").unwrap() as u32;
        assert!(a.scope_span.contains_byte(a_use));
        let b = p.locals.iter().find(|l| l.name == "b").unwrap();
        let b_use = src.rfind("b.trim()").unwrap() as u32;
        assert!(b.scope_span.contains_byte(b_use));
    }

    #[test]
    fn java_constructor_delegation_and_method_reference_are_indexed() {
        let src = r#"package p;
class Base { Base(int x) {} }
class Sub extends Base {
    Sub(int x) { super(x); }
    Sub() { this(1); }
    void f() { java.util.function.Supplier<Sub> s = Sub::new; }
}
"#;
        let p = parse_java(src);
        let sup = p
            .occurrences
            .iter()
            .find(|o| o.name == "super")
            .expect("super(...) occurrence");
        assert_eq!(sup.kind, OccKind::Call);
        assert_eq!(sup.arg_count, Some(1));
        let thi = p
            .occurrences
            .iter()
            .find(|o| o.name == "this")
            .expect("this(...) occurrence");
        assert_eq!(thi.kind, OccKind::Call);
        assert_eq!(thi.arg_count, Some(1));
        let ctor_ref = p
            .occurrences
            .iter()
            .find(|o| o.kind == OccKind::CallableRef && o.name == "Sub")
            .expect("Sub::new constructor reference");
        assert_eq!(
            &src[ctor_ref.span.start_byte as usize..ctor_ref.span.end_byte as usize],
            "Sub",
            "the constructor reference must be anchored on the type, not on `new`"
        );
    }

    /// Deeply nested (but legal) source must not overflow the stack and abort the process.
    #[test]
    fn deeply_nested_source_does_not_overflow_the_stack() {
        let depth = 4000;
        let kt = format!("package p\nval x = {}{}\n", "(".repeat(depth), ")".repeat(depth));
        let summary = crate::kotlin::parse_kotlin(&kt);
        assert_eq!(summary.language, SourceLanguage::Kotlin);
        let jv = format!("package p; class A {{ int x = {}{}; }}\n", "(".repeat(depth), ")".repeat(depth));
        let summary = crate::java::parse_java(&jv);
        assert_eq!(summary.language, SourceLanguage::Java);
    }
    /// Non-ASCII text in an annotation outside a string literal must not panic the @JvmName scan.
    #[test]
    fn non_ascii_annotation_text_does_not_panic() {
        let summary = crate::kotlin::parse_kotlin("@Suppress(/* café */ \"unused\")\nclass Foo\n");
        assert!(summary.jvm_name_annotations.is_empty());
        let summary = crate::java::parse_java("@Deprecated(/* café */)\nclass Foo {}\n");
        assert!(summary.jvm_name_annotations.is_empty());
    }

    /// #234: package qualifier segments of a dotted type name stay `TypeRef` (resolution and
    /// sampling are unchanged) but are flagged as unscored. `Outer.Inner` keeps both segments
    /// scored because the first type-like segment opens the type part of the name.
    #[test]
    fn package_qualifier_segments_of_dotted_types_are_flagged() {
        let src = "package p\nclass Dog\nclass Inner\nclass Outer { class Inner }\nfun use() {\n    val a: com.probe.Dog = Dog()\n    val b: Outer.Inner<Dog>? = null\n    @kotlinx.coroutines.ExperimentalCoroutinesApi val c = 1\n}\n";
        let p = crate::kotlin::parse_kotlin(src);
        let flagged = |name: &str, prefix: &[&str]| {
            p.occurrences
                .iter()
                .find(|o| {
                    o.name == name
                        && o.qualifier_chain
                            .as_slice()
                            .iter()
                            .map(String::as_str)
                            .eq(prefix.iter().copied())
                })
                .map(|o| o.qualifier_segment)
        };
        assert_eq!(flagged("com", &[]), Some(true), "`com` is a package qualifier");
        assert_eq!(flagged("probe", &["com"]), Some(true), "`probe` is a package qualifier");
        assert_eq!(flagged("Dog", &["com", "probe"]), Some(false), "`Dog` is the type");
        assert_eq!(flagged("Outer", &[]), Some(false), "`Outer` is a type");
        assert_eq!(flagged("Inner", &["Outer"]), Some(false), "`Inner` is a type");
        assert_eq!(
            flagged("kotlinx", &[]),
            Some(true),
            "annotation package qualifier"
        );
        assert_eq!(
            flagged("coroutines", &["kotlinx"]),
            Some(true),
            "annotation package qualifier"
        );
        assert_eq!(
            flagged("ExperimentalCoroutinesApi", &["kotlinx", "coroutines"]),
            Some(false),
            "the annotation type itself stays scored"
        );

        let jp = crate::java::parse_java(
            "package p; class J { private java.util.ArrayList<Dog> xs; }\n",
        );
        let jflagged = |name: &str, prefix: &[&str]| {
            jp.occurrences
                .iter()
                .find(|o| {
                    o.name == name
                        && o.qualifier_chain
                            .as_slice()
                            .iter()
                            .map(String::as_str)
                            .eq(prefix.iter().copied())
                })
                .map(|o| o.qualifier_segment)
        };
        assert_eq!(jflagged("java", &[]), Some(true), "`java` is a package qualifier");
        assert_eq!(jflagged("util", &["java"]), Some(true), "`util` is a package qualifier");
        assert_eq!(
            jflagged("ArrayList", &["java", "util"]),
            Some(false),
            "`ArrayList` is the type"
        );
    }

    /// #394: `visible_from` was taken from the end of the whole
    /// `local_variable_declaration`, so in `int a = 1, b = a + 1;` the use of `a` inside
    /// `b`'s initializer was considered out of scope.
    #[test]
    fn java_multi_declarator_locals_are_visible_per_declarator() {
        let src = "class A { void f() { int a = 1, b = a + 1; } }";
        let p = parse_java(src);
        let a = p.locals.iter().find(|l| l.name == "a").expect("local a");
        let b = p.locals.iter().find(|l| l.name == "b").expect("local b");
        let a_use = p
            .occurrences
            .iter()
            .find(|o| {
                o.name == "a"
                    && o.kind == OccKind::SimpleRef
                    && o.span.start_byte > b.decl_span.start_byte
            })
            .expect("use of a in b's initializer");
        assert!(
            a.visible_from_byte <= a_use.span.start_byte,
            "a is not visible from its use: visible_from={} use={}",
            a.visible_from_byte,
            a_use.span.start_byte
        );
    }

    /// #438: annotations are type references with a qualifier chain, not bare `SimpleRef`s,
    /// and annotations on record components / the package declaration are walked too.
    #[test]
    fn java_annotations_are_annotation_refs_and_record_package_annotations_are_walked() {
        let src = r#"@ParametersAreNonnullByDefault
package com.example;

class A {
    int Nullable = 0;
    @Foo.Bar @Nullable String field;
}

record R(@JsonProperty("x") int a) {}
"#;
        let p = parse_java(src);
        assert_eq!(p.package, "com.example");
        let ann = |name: &str| {
            p.occurrences
                .iter()
                .find(|o| o.name == name && o.kind == OccKind::AnnotationRef)
                .unwrap_or_else(|| {
                    panic!(
                        "missing AnnotationRef {name}: {:?}",
                        p.occurrences
                            .iter()
                            .map(|o| (o.name.as_str(), o.kind))
                            .collect::<Vec<_>>()
                    )
                })
        };
        assert_eq!(
            ann("Bar").qualifier_chain.as_slice(),
            ["Foo"],
            "@Foo.Bar must keep its qualifier"
        );
        ann("Nullable");
        ann("ParametersAreNonnullByDefault");
        ann("JsonProperty");
        assert!(
            !p.occurrences
                .iter()
                .any(|o| o.name == "Nullable" && o.kind == OccKind::SimpleRef),
            "annotation names must not stay plain SimpleRefs"
        );
    }

    /// #439: a pattern variable is in scope in the right operand of `&&`, not only in the
    /// `if` consequence.
    #[test]
    fn java_instanceof_pattern_is_in_scope_in_the_rest_of_the_condition() {
        let src = r#"class A {
    void f(Object o) {
        if (o instanceof Foo foo && foo.bar()) { foo.baz(); }
    }
}
"#;
        let p = parse_java(src);
        let use_byte = src.find("foo.bar()").unwrap() as u32;
        let foo = p
            .locals
            .iter()
            .find(|l| l.name == "foo")
            .expect("pattern binding foo");
        assert!(
            foo.scope_span.contains_byte(use_byte),
            "pattern variable must be in scope in the && right operand: {:?}",
            foo.scope_span
        );
    }

    /// #439: Java labels are recorded and their identifiers are not plain `SimpleRef`s (a
    /// same-named local must never capture `break outer;` during rename).
    #[test]
    fn java_labels_are_recorded_and_not_simple_refs() {
        let src = r#"class A {
    void f() {
        int outer = 0;
        outer: for (;;) { break outer; }
    }
}
"#;
        let p = parse_java(src);
        let decl_byte = src.find("outer:").unwrap() as u32;
        let use_byte = (src.find("break outer").unwrap() + "break ".len()) as u32;
        assert!(
            p.labels
                .iter()
                .any(|l| l.name == "outer" && l.is_declaration && l.span.start_byte == decl_byte),
            "missing label declaration: {:?}",
            p.labels
        );
        assert!(
            p.labels
                .iter()
                .any(|l| l.name == "outer" && !l.is_declaration && l.span.start_byte == use_byte),
            "missing label use: {:?}",
            p.labels
        );
        let decl = p
            .labels
            .iter()
            .find(|l| l.name == "outer" && l.is_declaration)
            .unwrap();
        assert!(
            decl.scope_span.contains_byte(use_byte),
            "label scope must contain break: {:?}",
            decl.scope_span
        );
        assert!(
            !p.occurrences
                .iter()
                .any(|o| o.name == "outer" && o.kind == OccKind::SimpleRef),
            "label identifiers must not be plain SimpleRefs"
        );
    }

    /// #440: integer literals with an `L` suffix are `long`, and hex floats keep their
    /// Float/Double distinction.
    #[test]
    fn java_numeric_argument_hints_respect_suffixes() {
        let src = r#"class A {
    void f(long x) {}
    void g() { f(10L); f(10); f(0x1.0p1); f(0x1.0p1f); }
}
"#;
        let p = parse_java(src);
        let hints: Vec<&ArgTypeHint> = p
            .call_arg_type_hints
            .iter()
            .flat_map(|(_, hs)| hs.iter())
            .collect();
        assert!(
            hints.contains(&&ArgTypeHint::Type("Long".to_string())),
            "{hints:?}"
        );
        assert!(
            hints.contains(&&ArgTypeHint::Type("Int".to_string())),
            "{hints:?}"
        );
        assert!(
            hints.contains(&&ArgTypeHint::Type("Double".to_string())),
            "{hints:?}"
        );
        assert!(
            hints.contains(&&ArgTypeHint::Type("Float".to_string())),
            "{hints:?}"
        );
    }

    /// #440: the local type hint must still pick the innermost shadowing declaration once
    /// locals are bucketized by name.
    #[test]
    fn java_local_argument_hint_picks_the_innermost_shadowing_local() {
        let src = r#"class A {
    void f() {
        String s = "";
        { int s = 0; g(s); }
        g(s);
    }
    void g(String x) {}
    void g(int x) {}
}
"#;
        let p = parse_java(src);
        let hints: Vec<&ArgTypeHint> = p
            .call_arg_type_hints
            .iter()
            .flat_map(|(_, hs)| hs.iter())
            .collect();
        assert!(
            hints.contains(&&ArgTypeHint::Type("int".to_string())),
            "{hints:?}"
        );
        assert!(
            hints.contains(&&ArgTypeHint::Type("String".to_string())),
            "{hints:?}"
        );
    }

    /// #394: nested records and member classes of interfaces are implicitly static (JLS), but
    /// they were marked `is_inner`, leaking outer type parameters into their scope. A local
    /// class declared in an instance method must stay inner.
    #[test]
    fn nested_records_and_interface_member_classes_are_not_inner() {
        let src = "interface I<T> { class C {} } class O<T> { record R(int x) {} } class Outer { void m() { class Local {} } }";
        let p = parse_java(src);
        let c = p.decls.iter().find(|d| d.name == "C").expect("interface member class C");
        assert!(
            !c.modifiers.is_inner,
            "a member class of an interface is implicitly static"
        );
        let r = p.decls.iter().find(|d| d.name == "R").expect("nested record R");
        assert!(!r.modifiers.is_inner, "a nested record is implicitly static");
        let local = p
            .decls
            .iter()
            .find(|d| d.name == "Local")
            .expect("local class Local");
        assert!(
            local.modifiers.is_inner,
            "a local class in an instance method stays inner"
        );
    }

}

#[cfg(test)]
mod java_468_tests {
    use crate::java::parse_java;
    use crate::model::*;

    fn occ_span<'a>(src: &'a str, o: &IdentOccurrence) -> &'a str {
        &src[o.span.start_byte as usize..o.span.end_byte as usize]
    }

    /// #468.1: `Foo::new` must anchor the constructor reference on the type name, never on the
    /// `new` token (rename unifies constructors with their owner and would rewrite `new`).
    #[test]
    fn java_constructor_reference_spans_the_type_not_new() {
        let src = r#"package p;
class Base { Base(int x) {} }
class Sub extends Base {
    Sub(int x) { super(x); }
    void f() {
        java.util.function.Supplier<Sub> s = Sub::new;
        java.util.function.Supplier<Sub> q = java.util.function.Supplier::new;
    }
}
"#;
        let p = parse_java(src);
        let refs: Vec<&IdentOccurrence> = p
            .occurrences
            .iter()
            .filter(|o| o.kind == OccKind::CallableRef)
            .collect();
        assert!(
            refs.iter().all(|o| occ_span(src, o) != "new"),
            "a CallableRef must never span the `new` token: {:?}",
            refs.iter().map(|o| (o.name.as_str(), occ_span(src, o))).collect::<Vec<_>>()
        );
        let sub = refs
            .iter()
            .find(|o| o.name == "Sub")
            .expect("Sub::new constructor reference");
        assert_eq!(occ_span(src, sub), "Sub");
        assert!(sub.qualifier_chain.is_empty());
        let supplier = refs
            .iter()
            .find(|o| o.name == "Supplier")
            .expect("Supplier::new constructor reference");
        assert_eq!(occ_span(src, supplier), "Supplier");
    }

    /// #468.2: method references on parameterized and array types keep their qualifier (or the
    /// occurrence at all) instead of degrading to a bare SimpleRef / nothing.
    #[test]
    fn java_method_references_keep_generic_and_array_qualifiers() {
        let src = r#"package p;
class A {
    void f() {
        Fn<Foo<T>, Bar> a = Foo<T>::bar;
        IntFunction<String[]> b = String[]::new;
        IntFunction<int[]> c = int[]::new;
        Fn<Outer.Inner, Bar> d = Outer.Inner::bar;
    }
}
"#;
        let p = parse_java(src);
        let callable = |name: &str| {
            p.occurrences
                .iter()
                .find(|o| o.name == name && o.kind == OccKind::CallableRef)
        };
        let bar = p
            .occurrences
            .iter()
            .find(|o| {
                o.name == "bar"
                    && o.kind == OccKind::CallableRef
                    && o.qualifier_chain.as_slice() == ["Foo"]
            })
            .unwrap_or_else(|| {
                panic!(
                    "Foo<T>::bar must stay qualified: {:?}",
                    p.occurrences
                        .iter()
                        .filter(|o| o.name == "bar")
                        .map(|o| (o.kind, o.qualifier_chain.as_slice()))
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!(bar.kind, OccKind::CallableRef);
        assert!(
            p.occurrences
                .iter()
                .filter(|o| o.name == "bar" && o.kind == OccKind::SimpleRef)
                .count()
                == 0,
            "method ref member must not be a bare SimpleRef"
        );
        let snew = callable("String").expect("String[]::new CallableRef");
        assert_eq!(occ_span(src, snew), "String");
        let inew = callable("int").expect("int[]::new CallableRef");
        assert_eq!(occ_span(src, inew), "int");
    }

    /// #468.3: enum constant constructor arguments are a constructor call for the enum type,
    /// so parameter hints and constructor references work for every constant.
    #[test]
    fn java_enum_constant_arguments_are_a_constructor_call() {
        let src = r#"package p;
enum Color {
    RED(255, 0, 0),
    GREEN(0, 255, 0);
    Color(int r, int g, int b) {}
}
"#;
        let p = parse_java(src);
        let calls: Vec<&IdentOccurrence> = p
            .occurrences
            .iter()
            .filter(|o| o.name == "Color" && o.kind == OccKind::Call)
            .collect();
        assert_eq!(calls.len(), 2, "one constructor call per enum constant: {calls:?}");
        for call in &calls {
            assert_eq!(call.arg_count, Some(3));
            let hints = p
                .call_arg_type_hints
                .iter()
                .find(|(span, _)| *span == call.span)
                .map(|(_, hints)| hints)
                .expect("enum constant argument hints");
            assert_eq!(
                hints,
                &vec![
                    ArgTypeHint::Type("Int".to_string()),
                    ArgTypeHint::Type("Int".to_string()),
                    ArgTypeHint::Type("Int".to_string()),
                ]
            );
        }
        assert_eq!(
            p.occurrences
                .iter()
                .filter(|o| o.name == "RED" && o.kind == OccKind::DeclName)
                .count(),
            1,
            "the constant keeps exactly one DeclName"
        );
    }

}

#[cfg(test)]
mod java_469_tests {
    use crate::java::parse_java;
    use crate::model::*;

    /// #469.1: array-access and class-literal receivers stay in the qualifier chain, and an
    /// object expression that cannot be chained never degrades to an unqualified Call.
    #[test]
    fn java_array_class_and_opaque_receivers_do_not_become_unqualified_calls() {
        let src = r#"package p;
class A {
    void f(String[] args, Item[] items, int i, boolean cond, Foo a, Foo b) {
        int n = args[0].length();
        String s = items[i].getName();
        String cn = Foo.class.getName();
        int t = (cond ? a : b).foo();
        int sw = (switch (i) { case 1 -> a; default -> b; }).bar();
    }
}
"#;
        let p = parse_java(src);
        let member = |name: &str| {
            p.occurrences
                .iter()
                .find(|o| o.name == name && matches!(o.kind, OccKind::Call | OccKind::MemberCall))
                .unwrap_or_else(|| panic!("missing {name}"))
        };
        let length = member("length");
        assert_eq!(length.kind, OccKind::MemberCall);
        assert_eq!(length.qualifier_chain.as_slice(), ["args", "get"]);
        let get_name = p
            .occurrences
            .iter()
            .find(|o| o.name == "getName" && o.qualifier_chain.as_slice() == ["items", "get"])
            .expect("items[i].getName() must keep its receiver");
        assert_eq!(get_name.kind, OccKind::MemberCall);
        let class_name = p
            .occurrences
            .iter()
            .filter(|o| o.name == "getName")
            .find(|o| !o.qualifier_chain.is_empty())
            .expect("Foo.class.getName() must keep a receiver");
        assert_eq!(class_name.kind, OccKind::MemberCall);
        for name in ["foo", "bar"] {
            let o = member(name);
            assert_eq!(
                o.kind,
                OccKind::MemberCall,
                "{name} had an object expression that could not be chained, so it must not be an unqualified Call"
            );
        }
    }

    /// #469.2: a record component whose accessor is declared explicitly in the body must not
    /// synthesize a second declaration with the same FQN.
    #[test]
    fn java_record_explicit_accessor_is_not_duplicated() {
        let src = r#"package p;
record Point(int x) {
    @Override public int x() { return x; }
}
"#;
        let p = parse_java(src);
        let point = p
            .decls
            .iter()
            .position(|d| d.name == "Point" && d.kind == DeclKind::Class)
            .unwrap() as u32;
        let accessors: Vec<&DeclSummary> = p
            .decls
            .iter()
            .filter(|d| d.name == "x" && d.parent_idx == Some(point))
            .collect();
        assert_eq!(
            accessors.len(),
            1,
            "explicit accessor must replace the synthetic one: {accessors:?}"
        );
        assert_eq!(accessors[0].kind, DeclKind::Function);
        assert!(
            accessors[0].name_span.start_byte > src.find("Point(int x)").unwrap() as u32,
            "the surviving accessor is the explicit body method"
        );
    }

    /// #469.3: a pattern binding's scope ends with the expression/statement that establishes
    /// the match; it must not leak to the rest of the block.
    #[test]
    fn java_pattern_binding_scope_is_bounded_without_a_control_flow_statement() {
        let src = r#"package p;
class A {
    void f(Object o) {
        boolean b = o instanceof String s && !s.isEmpty();
        use(s);
    }
}
"#;
        let p = parse_java(src);
        let s = p
            .locals
            .iter()
            .find(|l| l.name == "s")
            .expect("pattern binding s");
        let in_condition = src.find("!s.isEmpty()").unwrap() as u32;
        let after = src.find("use(s)").unwrap() as u32;
        assert!(
            s.scope_span.contains_byte(in_condition),
            "s is in scope in the && right operand: {:?}",
            s.scope_span
        );
        assert!(
            !s.scope_span.contains_byte(after),
            "s must not be in scope after the statement: {:?}",
            s.scope_span
        );
    }

    /// #469.3: a negation that applies to only one operand of `&&` does not make the pattern
    /// definitely matched when the whole condition fails.
    #[test]
    fn java_partially_negated_condition_does_not_scope_after_if() {
        let src = r#"package p;
class A {
    void f(Object x, boolean y) {
        if (!(x instanceof Foo f) && y) return;
        use(f);
    }
}
"#;
        let p = parse_java(src);
        let f = p
            .locals
            .iter()
            .find(|l| l.name == "f")
            .expect("pattern binding f");
        let after = src.find("use(f)").unwrap() as u32;
        assert!(
            !f.scope_span.contains_byte(after),
            "f is not definitely matched when `y` is false: {:?}",
            f.scope_span
        );
    }

    /// #469.4: annotation package segments are qualifier segments (unscored), mirroring dotted
    /// type names; the annotation type itself stays scored.
    #[test]
    fn java_annotation_package_segments_are_qualifiers() {
        let src = "package p;\n@javax.inject.Named\nclass A {}\n";
        let p = parse_java(src);
        let flagged = |name: &str, prefix: &[&str]| {
            p.occurrences
                .iter()
                .find(|o| {
                    o.name == name
                        && o.qualifier_chain
                            .as_slice()
                            .iter()
                            .map(String::as_str)
                            .eq(prefix.iter().copied())
                })
                .map(|o| (o.kind, o.qualifier_segment))
        };
        assert_eq!(flagged("javax", &[]), Some((OccKind::TypeRef, true)));
        assert_eq!(flagged("inject", &["javax"]), Some((OccKind::TypeRef, true)));
        assert_eq!(
            flagged("Named", &["javax", "inject"]),
            Some((OccKind::AnnotationRef, false))
        );
    }
}
