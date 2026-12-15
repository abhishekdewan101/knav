pub mod code_actions;
pub mod completion;
pub mod hover;
pub mod imports;
pub mod references;
pub mod resolve;
pub mod semantic_tokens;
pub mod signature_help;
pub mod types;

pub use code_actions::{
    CodeActionEdit, CodeActionSuggestion, SuggestionKind, code_actions_at,
    code_actions_at_with_overlays, safe_delete_action, safe_delete_title,
};
pub use completion::{
    AutoImportEdit, CompletionCandidate, CompletionKind, CompletionResult, complete_at,
};
pub use hover::{
    HoverInfo, InlayTypeHint, format_decl_signature, format_decl_signature_for_lang, hover_at,
    inlay_hints, inlay_hints_with_source,
};
pub use references::{
    CallHierarchyEdge, ReferenceLocation, RenameEdit, android_resource_at_xml,
    android_xml_rename_span, call_hierarchy_incoming, call_hierarchy_outgoing, can_rename_at,
    find_android_xml_references, find_implementations, find_implementations_for_decl,
    find_references, find_references_for_decl, plan_android_resource_rename, plan_rename,
    resolve_android_xml_at, type_hierarchy_subtypes, type_hierarchy_supertypes,
};
pub use resolve::{
    ResolveMode, ResolvedTarget, TargetIdentity, resolve_at, resolve_at_with_mode,
    resolve_occurrence, resolve_occurrence_with_mode, resolve_type_definition, resolve_type_target,
};
pub use semantic_tokens::{
    SEMANTIC_TOKEN_MODIFIERS, SEMANTIC_TOKEN_TYPES, SemanticTokenSpan, collect_semantic_tokens,
};
pub use signature_help::{
    SignatureHelpResult, SignatureItem, SignatureParamInfo, signature_help_at,
};
pub use types::TypeExpr;

#[cfg(test)]
mod tests {
    use super::*;
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember, BinaryTypeAlias};
    use knav_index::{BuildOptions, WorkspaceIndex, canonicalize_best_effort};
    use tempfile::tempdir;

    fn build_multi_module_fixture() -> (tempfile::TempDir, WorkspaceIndex) {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"
            enableFeaturePreview("TYPESAFE_PROJECT_ACCESSORS")
            include(":core:model", ":core:data", ":feature:home")
            "#,
        )
        .unwrap();

        // :core:model (Kotlin + Java)
        let m_model = root.join("core/model");
        std::fs::create_dir_all(m_model.join("src/main/kotlin/com/ex/model")).unwrap();
        std::fs::create_dir_all(m_model.join("src/main/java/com/ex/model")).unwrap();
        std::fs::write(
            m_model.join("build.gradle.kts"),
            r#"android { namespace = "com.ex.model" }"#,
        )
        .unwrap();
        std::fs::write(
            m_model.join("src/main/kotlin/com/ex/model/Article.kt"),
            r#"package com.ex.model

data class Article(val id: String, val title: String)

data class OtherItem(val id: String, val title: String)
"#,
        )
        .unwrap();
        std::fs::write(
            m_model.join("src/main/java/com/ex/model/JavaTag.java"),
            r#"package com.ex.model;
public class JavaTag {
    public String getLabel() { return "tag"; }
}
"#,
        )
        .unwrap();

        // :core:data
        let m_data = root.join("core/data");
        std::fs::create_dir_all(m_data.join("src/main/kotlin/com/ex/data")).unwrap();
        std::fs::write(
            m_data.join("build.gradle.kts"),
            r#"
android { namespace = "com.ex.data" }
dependencies { api(projects.core.model) }
"#,
        )
        .unwrap();
        std::fs::write(
            m_data.join("src/main/kotlin/com/ex/data/ArticleRepo.kt"),
            r#"package com.ex.data

import com.ex.model.Article

interface ArticleRepo {
    suspend fun loadArticles(): List<Article>
}

class OfflineArticleRepo : ArticleRepo {
    override suspend fun loadArticles(): List<Article> = emptyList()
}

fun Article.displayHeading(): String = title
"#,
        )
        .unwrap();

        // :feature:home (Compose + R.string + cross-module calls + Java interop)
        let m_home = root.join("feature/home");
        std::fs::create_dir_all(m_home.join("src/main/kotlin/com/ex/home")).unwrap();
        std::fs::create_dir_all(m_home.join("src/main/res/values")).unwrap();
        std::fs::write(
            m_home.join("build.gradle.kts"),
            r#"
android { namespace = "com.ex.home" }
dependencies {
    implementation(projects.core.data)
    implementation(projects.core.model)
}
"#,
        )
        .unwrap();
        std::fs::write(
            m_home.join("src/main/res/values/strings.xml"),
            r#"<resources>
    <string name="home_header">Welcome Home</string>
</resources>"#,
        )
        .unwrap();
        std::fs::write(
            m_home.join("src/main/kotlin/com/ex/home/HomeScreen.kt"),
            r#"package com.ex.home

import com.ex.data.ArticleRepo
import com.ex.data.displayHeading
import com.ex.model.Article
import com.ex.model.JavaTag
import com.ex.model.OtherItem

@Composable
fun HomeScreen(repo: ArticleRepo, tag: JavaTag, other: OtherItem) {
    val header = stringResource(R.string.home_header)
    val items = repo.loadArticles()
    val first = items.first()
    val heading = first.displayHeading()
    val t = first.title
    val otherTitle = other.title
    val lbl = tag.label
}
"#,
        )
        .unwrap();

        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        (tmp, idx)
    }

    /// Writes a single-module Kotlin fixture. `<|>` marks the cursor and is stripped before
    /// indexing; returns the clean text plus the cursor's 0-based `(line, utf8_col)`.
    fn build_cursor_fixture(
        marked: &str,
    ) -> (
        tempfile::TempDir,
        WorkspaceIndex,
        knav_index::FileId,
        String,
        u32,
        u32,
    ) {
        let at = marked.find("<|>").expect("cursor marker");
        let line = marked[..at].matches('\n').count() as u32;
        let line_start = marked[..at].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let col = (at - line_start) as u32;
        let clean = marked.replace("<|>", "");
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let path = root.join("app/src/main/kotlin/com/app/Demo.kt");
        std::fs::write(&path, &clean).unwrap();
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
        (tmp, idx, fid, clean, line, col)
    }

    fn signature_at_marker(marked: &str) -> Option<SignatureHelpResult> {
        let (_tmp, idx, fid, clean, line, col) = build_cursor_fixture(marked);
        signature_help_at(&idx, fid, &clean, line, col)
    }

    #[test]
    fn resolves_cross_module_chains_extensions_java_and_r_xml() {
        let (tmp, idx) = build_multi_module_fixture();
        let home_path = tmp
            .path()
            .join("feature/home/src/main/kotlin/com/ex/home/HomeScreen.kt");
        let home_fid = idx.file_id_for_path(&home_path).unwrap();

        // 1. R.string.home_header -> strings.xml line 1
        let r_target = resolve_at(&idx, home_fid, 10, 42).expect("R.string.home_header");
        match r_target {
            ResolvedTarget::AndroidResource { name, entries, .. } => {
                assert_eq!(name, "home_header");
                assert_eq!(entries[0].line, 1);
                assert_eq!(entries[0].value_preview.as_deref(), Some("Welcome Home"));
            }
            other => panic!("expected AndroidResource, got {other:?}"),
        }

        // 2. repo.loadArticles() -> ArticleRepo.loadArticles
        let load_target = resolve_at(&idx, home_fid, 11, 24).expect("loadArticles");
        match load_target {
            ResolvedTarget::WorkspaceDecl(did) => {
                assert_eq!(idx.decl(did).fqn, "com.ex.data.ArticleRepo.loadArticles");
            }
            other => panic!("expected loadArticles decl, got {other:?}"),
        }

        // 3. first.displayHeading() -> extension function Article.displayHeading in :core:data
        let ext_target = resolve_at(&idx, home_fid, 13, 28).expect("displayHeading");
        match ext_target {
            ResolvedTarget::WorkspaceDecl(did) => {
                assert_eq!(idx.decl(did).fqn, "com.ex.data.displayHeading");
            }
            other => panic!("expected displayHeading, got {other:?}"),
        }

        // 4. first.title -> Article.title (NOT OtherItem.title!)
        let art_title = resolve_at(&idx, home_fid, 14, 20).expect("first.title");
        match art_title {
            ResolvedTarget::WorkspaceDecl(did) => {
                assert_eq!(idx.decl(did).fqn, "com.ex.model.Article.title");
            }
            other => panic!("expected Article.title, got {other:?}"),
        }

        // 5. other.title -> OtherItem.title (proving receiver-disambiguated resolution!)
        let other_title = resolve_at(&idx, home_fid, 15, 29).expect("other.title");
        match other_title {
            ResolvedTarget::WorkspaceDecl(did) => {
                assert_eq!(idx.decl(did).fqn, "com.ex.model.OtherItem.title");
            }
            other => panic!("expected OtherItem.title, got {other:?}"),
        }

        // 6. tag.label -> Java getter JavaTag.getLabel()!
        let java_lbl = resolve_at(&idx, home_fid, 16, 20).expect("tag.label");
        match java_lbl {
            ResolvedTarget::WorkspaceDecl(did) => {
                assert_eq!(idx.decl(did).fqn, "com.ex.model.JavaTag.getLabel");
            }
            other => panic!("expected JavaTag.getLabel, got {other:?}"),
        }
    }

    #[test]
    fn find_references_separates_colliding_property_names_and_finds_implementations() {
        let (tmp, idx) = build_multi_module_fixture();
        let article_path = tmp
            .path()
            .join("core/model/src/main/kotlin/com/ex/model/Article.kt");
        let article_fid = idx.file_id_for_path(&article_path).unwrap();

        // Find references of `Article.title` (line 2, col 40)
        let refs = find_references(&idx, article_fid, 2, 40, false);
        // Should match `title` in Article.displayHeading() AND `first.title` in HomeScreen,
        // and MUST NOT match `other.title` (OtherItem.title)!
        assert_eq!(refs.len(), 2, "got refs: {refs:?}");
        assert!(refs.iter().all(|r| r.span.start_line != 15));

        // Go-to-implementation on ArticleRepo -> OfflineArticleRepo
        let repo_path = tmp
            .path()
            .join("core/data/src/main/kotlin/com/ex/data/ArticleRepo.kt");
        let repo_fid = idx.file_id_for_path(&repo_path).unwrap();
        let impls = find_implementations(&idx, repo_fid, 4, 12);
        assert_eq!(impls.len(), 1);
        assert_eq!(idx.decl(impls[0]).name, "OfflineArticleRepo");

        // Call hierarchy incoming on ArticleRepo.loadArticles -> HomeScreen
        let load_decl = idx
            .fqn_to_decls
            .get("com.ex.data.ArticleRepo.loadArticles")
            .unwrap()[0];
        let incoming = call_hierarchy_incoming(&idx, load_decl);
        assert_eq!(incoming.len(), 1);
        assert_eq!(idx.decl(incoming[0].caller_or_callee).name, "HomeScreen");

        // Semantic rename of Article.title only touches Article.title sites (decl + 2 refs = 3)
        let edits = plan_rename(&idx, article_fid, 2, 40, "headline").unwrap();
        assert_eq!(edits.len(), 3, "edits: {edits:?}");
    }

    /// Batch 4 #15 + #21: generic type parameters shadow imports and are first-class targets;
    /// `= apply { }` fluent setters preserve the receiver type through the chain.
    #[test]
    fn batch4_type_params_and_receiver_preserving_scope_functions() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let kt = root.join("app/src/main/kotlin/com/ex");
        std::fs::create_dir_all(&kt).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        std::fs::create_dir_all(kt.join("other")).unwrap();
        std::fs::write(
            kt.join("other/Other.kt"),
            "package com.other\nclass State\n",
        )
        .unwrap();
        std::fs::write(
            kt.join("Gen.kt"),
            r#"package com.ex

import com.other.State

class Box<State : Any>(val value: State) {
    fun <R> map(fn: (State) -> R): Box<R> = Box(fn(value))
}

val <T> List<T>.secondOrNull: T? get() = getOrNull(1)

class Request(val body: String) {
    class Builder {
        fun header(k: String, v: String) = apply { }
        fun build(): Request = Request("ok")
    }
}

fun test(req: Request) {
    val b = Request.Builder().header("a", "b").build()
    val body = b.body
    val second = listOf(1, 2).secondOrNull
}
"#,
        )
        .unwrap();

        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&kt.join("Gen.kt")).unwrap();

        // #15: `<State>` declaration & uses are TypeParam, NOT the imported `com.other.State`.
        for (line, col) in [(4u32, 10u32), (4, 35), (5, 21)] {
            assert!(
                matches!(
                    resolve_at(&idx, fid, line, col),
                    Some(ResolvedTarget::TypeParam { ref name, .. }) if name == "State"
                ),
                "expected TypeParam(State) at {line}:{col}, got {:?}",
                resolve_at(&idx, fid, line, col)
            );
        }
        // `<T>` on a generic extension property: decl, `List<T>` and return `T`.
        for (line, col) in [(8u32, 5u32), (8, 13), (8, 30)] {
            assert!(
                matches!(
                    resolve_at(&idx, fid, line, col),
                    Some(ResolvedTarget::TypeParam { ref name, .. }) if name == "T"
                ),
                "expected TypeParam(T) at {line}:{col}, got {:?}",
                resolve_at(&idx, fid, line, col)
            );
        }

        // #21: `header(...)` returns `apply { }` -> still Builder, so `.build()` resolves.
        match resolve_at(&idx, fid, 18, 47).expect("build after apply-chain") {
            ResolvedTarget::WorkspaceDecl(did) => assert_eq!(idx.decl(did).name, "build"),
            other => panic!("expected build decl, got {other:?}"),
        }
        // `b.body` must resolve to Request.body through the preserved chain.
        match resolve_at(&idx, fid, 19, 17).expect("body") {
            ResolvedTarget::WorkspaceDecl(did) => assert_eq!(idx.decl(did).name, "body"),
            other => panic!("expected body decl, got {other:?}"),
        }
        // Generic extension property still resolves on a concrete receiver.
        match resolve_at(&idx, fid, 20, 30).expect("secondOrNull") {
            ResolvedTarget::WorkspaceDecl(did) => assert_eq!(idx.decl(did).name, "secondOrNull"),
            other => panic!("expected secondOrNull decl, got {other:?}"),
        }
    }

    /// Review follow-up: #13 context parameter member resolution and #15 safe type-param rename.
    #[test]
    fn batch4_context_param_members_and_type_param_rename_guard() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let kt = root.join("app/src/main/kotlin/com/ex");
        std::fs::create_dir_all(kt.join("other")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        std::fs::write(
            kt.join("other/State.kt"),
            "package com.other\nclass State\n",
        )
        .unwrap();
        std::fs::write(
            kt.join("Ctx.kt"),
            r#"package com.ex

import com.other.State

class IrMetroContext(val name: String)

context(context: IrMetroContext)
fun convert(): String = context.name

class Box<State>(val v: State)
"#,
        )
        .unwrap();

        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&kt.join("Ctx.kt")).unwrap();

        // #13: `context.name` resolves through the context parameter to the real member.
        match resolve_at(&idx, fid, 7, 32).expect("context.name") {
            ResolvedTarget::WorkspaceDecl(did) => assert_eq!(idx.decl(did).name, "name"),
            other => panic!("expected IrMetroContext.name, got {other:?}"),
        }

        // #15: renaming `<State>` to an in-scope type is rejected (would capture references).
        assert!(plan_rename(&idx, fid, 9, 10, "IrMetroContext").is_err());
        // A fresh name is fine.
        assert!(plan_rename(&idx, fid, 9, 10, "Element").is_ok());
    }

    /// Audit blockers: a bare `R` must never shadow real bindings, and outer type parameters
    /// are not in scope inside companion objects / non-inner nested classes.
    #[test]
    fn android_r_does_not_shadow_bindings_and_type_params_respect_static_boundaries() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let kt = root.join("app/src/main/kotlin/com/ex");
        std::fs::create_dir_all(&kt).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"android { namespace = "com.ex.app" }"#,
        )
        .unwrap();
        std::fs::write(
            kt.join("Main.kt"),
            r#"package com.ex

class Box<T> {
    companion object {
        fun f(x: T) {}
    }
}

fun <R> genericR(): R = TODO()

fun localR() {
    val R = 1
    val y = R
}

fun androidR() {
    val z = R.string.app_name
}
"#,
        )
        .unwrap();

        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&kt.join("Main.kt")).unwrap();

        // `<R>` declaration and use are TypeParam, NOT AndroidNamespace.
        assert!(matches!(
            resolve_at(&idx, fid, 8, 5),
            Some(ResolvedTarget::TypeParam { ref name, .. }) if name == "R"
        ));
        assert!(
            matches!(
                resolve_at(&idx, fid, 8, 20),
                Some(ResolvedTarget::TypeParam { ref name, .. }) if name == "R"
            ),
            "return type R was hijacked: {:?}",
            resolve_at(&idx, fid, 8, 20)
        );
        // Local `R` wins over AndroidNamespace.
        assert!(matches!(
            resolve_at(&idx, fid, 12, 12),
            Some(ResolvedTarget::LocalVar { ref name, .. }) if name == "R"
        ));
        // Companion object does not see the outer class type parameter `T`.
        assert!(
            !matches!(
                resolve_at(&idx, fid, 4, 17),
                Some(ResolvedTarget::TypeParam { ref name, .. }) if name == "T"
            ),
            "outer T leaked into companion: {:?}",
            resolve_at(&idx, fid, 4, 17)
        );
        // Real Android `R` still resolves when nothing shadows it.
        assert!(matches!(
            resolve_at(&idx, fid, 16, 12),
            Some(ResolvedTarget::AndroidNamespace { .. })
        ));
    }

    /// Audit blocker: `T::class` occurrences must stay part of the type parameter's identity.
    #[test]
    fn type_param_class_reference_is_found_by_references_and_rename() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let kt = root.join("app/src/main/kotlin/com/ex");
        std::fs::create_dir_all(&kt).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        std::fs::write(
            kt.join("Kind.kt"),
            r#"package com.ex
fun <T> kind(x: T): Any = T::class
class Box<T>(val v: T) {
    fun k(): Any = T::class
}
"#,
        )
        .unwrap();

        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&kt.join("Kind.kt")).unwrap();

        assert!(matches!(
            resolve_at(&idx, fid, 1, 26),
            Some(ResolvedTarget::TypeParam { ref name, .. }) if name == "T"
        ));
        // Function type parameter T.
        let refs = find_references(&idx, fid, 1, 5, true);
        assert!(
            refs.iter()
                .any(|r| r.span.start_line == 1 && r.span.start_col == 26),
            "T::class in function missed: {refs:?}"
        );
        let edits = plan_rename(&idx, fid, 1, 5, "U").expect("rename function T -> U");
        assert!(
            edits
                .iter()
                .any(|e| e.span.start_line == 1 && e.span.start_col == 26)
        );

        // Class type parameter T (distinct from the function's T).
        let crefs = find_references(&idx, fid, 2, 10, true);
        assert!(
            crefs
                .iter()
                .any(|r| r.span.start_line == 3 && r.span.start_col == 19),
            "T::class in class member missed: {crefs:?}"
        );
        let cedits = plan_rename(&idx, fid, 2, 10, "U").expect("rename class T -> U");
        assert!(
            cedits
                .iter()
                .any(|e| e.span.start_line == 3 && e.span.start_col == 19)
        );
    }

    /// Audit blocker: a secondary constructor shares its owner's FQN, so renaming at a
    /// constructor call and at the class declaration must both rename the whole class.
    #[test]
    fn constructor_rename_unifies_with_owner_class() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let kt = root.join("app/src/main/kotlin/com/ex");
        std::fs::create_dir_all(&kt).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        std::fs::write(
            kt.join("Foo.kt"),
            r#"package com.ex
class Foo(val a: Int) {
    constructor(s: String) : this(0)
}
fun make() = Foo("x")
"#,
        )
        .unwrap();

        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&kt.join("Foo.kt")).unwrap();

        let from_call = plan_rename(&idx, fid, 4, 13, "Bar").expect("rename from ctor call");
        assert!(
            from_call.iter().any(|e| e.span.start_line == 1),
            "ctor-call rename missed the class declaration: {from_call:?}"
        );
        assert!(
            from_call.iter().any(|e| e.span.start_line == 4),
            "ctor-call rename missed the call site: {from_call:?}"
        );

        let from_decl = plan_rename(&idx, fid, 1, 6, "Bar").expect("rename from class decl");
        assert!(
            from_decl.iter().any(|e| e.span.start_line == 4),
            "class rename missed the constructor call site: {from_decl:?}"
        );
    }

    fn mk_binary_class(
        fqn: &str,
        kind: BinaryClassKind,
        members: Vec<BinaryMember>,
    ) -> BinaryClass {
        let (package, simple) = fqn.rsplit_once('.').unwrap_or(("", fqn));
        BinaryClass {
            fqn: fqn.to_string(),
            simple_name: simple.to_string(),
            package: package.to_string(),
            kind,
            super_fqn: None,
            interfaces: Vec::new(),
            members,
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        }
    }

    fn mk_binary_member(
        name: &str,
        is_method: bool,
        receiver: Option<&str>,
        params: &[(&str, &str)],
        defaults: &[bool],
        ret: &str,
    ) -> BinaryMember {
        BinaryMember::new(
            name,
            is_method,
            false,
            false,
            false,
            false,
            false,
            receiver.map(str::to_string),
            params.iter().map(|(_, t)| t.to_string()).collect(),
            params.iter().map(|(n, _)| n.to_string()).collect(),
            defaults,
            ret,
        )
    }

    fn add_binary_classes(idx: &mut WorkspaceIndex, classes: Vec<BinaryClass>) {
        idx.binary.classes.extend(classes);
        idx.binary.rebuild_maps();
    }

    fn complete_after_marker(
        idx: &WorkspaceIndex,
        path_suffix: &str,
        source: &str,
        marker: &str,
    ) -> Vec<String> {
        let fid = *idx
            .path_to_file
            .iter()
            .find(|(p, _)| p.to_string_lossy().ends_with(path_suffix))
            .map(|(_, id)| id)
            .expect("indexed file");
        let line_idx = source
            .lines()
            .position(|l| l.contains(marker))
            .expect("marker line") as u32;
        let line = source.lines().nth(line_idx as usize).unwrap();
        let col = (line.find(marker).unwrap() + marker.len()) as u32;
        complete_at(idx, fid, source, line_idx, col)
            .items
            .into_iter()
            .map(|i| i.label)
            .collect()
    }

    /// Complete at a `|` caret placed *inside* a word (`toS|tring`), returning labels in rank order.
    fn complete_at_caret(
        idx: &WorkspaceIndex,
        path_suffix: &str,
        source: &str,
        caret_marker: &str,
    ) -> Vec<String> {
        let fid = *idx
            .path_to_file
            .iter()
            .find(|(p, _)| p.to_string_lossy().ends_with(path_suffix))
            .map(|(_, id)| id)
            .expect("indexed file");
        let line_idx = source
            .lines()
            .position(|l| l.contains(caret_marker))
            .expect("marker line") as u32;
        let line = source.lines().nth(line_idx as usize).unwrap();
        let caret_col = (line.find(caret_marker).unwrap()
            + caret_marker.find('|').expect("caret")) as u32;
        let clean_source = source.replacen(caret_marker, &caret_marker.replace('|', ""), 1);
        complete_at(idx, fid, &clean_source, line_idx, caret_col)
            .items
            .into_iter()
            .map(|i| i.label)
            .collect()
    }

    /// #125: name completion must keep the same prefix / camelCase / substring / package
    /// results while using the sorted index instead of scanning `name_to_decls`.
    #[test]
    fn completion_name_index_preserves_prefix_camel_substring_and_package_sets() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/q/Models.kt",
                r#"package q

class QueueItem
class QueryBuilder
class NiaIconToggleButton
class ContentPadding
"#,
            ),
            (
                "app/src/main/kotlin/p/Local.kt",
                r#"package p

class LocalThing
"#,
            ),
            (
                "app/src/main/kotlin/p/Use.kt",
                r#"package p
import q.*

fun use() {
    val a = Qu
    val b = NiaBtn
    val c = ggle
    val d = zzz
    val e = Loc
}
"#,
            ),
        ]);
        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();

        let prefix = complete_after_marker(&idx, "p/Use.kt", &source, "val a = Qu");
        assert!(prefix.iter().any(|l| l == "QueueItem"), "{prefix:?}");
        assert!(prefix.iter().any(|l| l == "QueryBuilder"), "{prefix:?}");

        let camel = complete_after_marker(&idx, "p/Use.kt", &source, "val b = NiaBtn");
        assert!(camel.iter().any(|l| l == "NiaIconToggleButton"), "{camel:?}");

        let substring = complete_after_marker(&idx, "p/Use.kt", &source, "val c = ggle");
        assert!(
            substring.iter().any(|l| l == "NiaIconToggleButton"),
            "{substring:?}"
        );

        let none = complete_after_marker(&idx, "p/Use.kt", &source, "val d = zzz");
        for l in [
            "QueueItem",
            "QueryBuilder",
            "NiaIconToggleButton",
            "ContentPadding",
            "LocalThing",
        ] {
            assert!(!none.iter().any(|n| n == l), "unexpected {l} in {none:?}");
        }
        // The no-match prefix takes the O(1) empty range, never the full declaration map.
        let next = idx
            .completion_index
            .names
            .range::<str, _>((
                std::ops::Bound::Included("zzz"),
                std::ops::Bound::Unbounded,
            ))
            .next();
        assert!(next.is_none() || !next.unwrap().0.starts_with("zzz"));

        let same_pkg = complete_after_marker(&idx, "p/Use.kt", &source, "val e = Loc");
        assert!(same_pkg.iter().any(|l| l == "LocalThing"), "{same_pkg:?}");
    }

    /// #125: the completion prefix/bigram/char indexes must follow incremental
    /// file edits (add then remove a declaration) just like `name_to_decls`.
    #[test]
    fn completion_index_tracks_incremental_updates() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            "package p\n\nclass AlphaOne\n",
        )]);
        let path = canonicalize_best_effort(&tmp.path().join("app/src/main/kotlin/p/A.kt"));

        let added = "package p\n\nclass AlphaOne\nclass BetaTwo\nfun use() {\n    val b = Bet\n}\n";
        idx.update_file(&path, added).unwrap();
        let labels = complete_after_marker(&idx, "p/A.kt", added, "val b = Bet");
        assert!(labels.iter().any(|l| l == "BetaTwo"), "{labels:?}");

        let removed = "package p\n\nclass AlphaOne\nfun use() {\n    val b = Bet\n}\n";
        idx.update_file(&path, removed).unwrap();
        let labels = complete_after_marker(&idx, "p/A.kt", removed, "val b = Bet");
        assert!(!labels.iter().any(|l| l == "BetaTwo"), "{labels:?}");
    }

    /// #180: a workspace class with no explicit supertype still inherits `Any`,
    /// so member completion must offer `toString`/`hashCode`/`equals` (after its own members).
    #[test]
    fn completion_member_offers_implicit_any_members_for_workspace_types() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
class Foo {
    fun bar() = 1
}
fun f(foo: Foo) {
    foo.toStr
    foo.hashC
    foo.eq
    foo.
}
"#,
        )]);
        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();

        let all = complete_after_marker(&idx, "p/Use.kt", &source, "foo.");
        let bar = all.iter().position(|l| l == "bar").expect("own member bar");
        let to_string = all
            .iter()
            .position(|l| l == "toString")
            .expect("implicit Any.toString");
        assert!(bar < to_string, "own members must rank first: {all:?}");

        let ts = complete_after_marker(&idx, "p/Use.kt", &source, "foo.toStr");
        assert!(ts.iter().any(|l| l == "toString"), "{ts:?}");
        let hc = complete_after_marker(&idx, "p/Use.kt", &source, "foo.hashC");
        assert!(hc.iter().any(|l| l == "hashCode"), "{hc:?}");
        let eq = complete_after_marker(&idx, "p/Use.kt", &source, "foo.eq");
        assert!(eq.iter().any(|l| l == "equals"), "{eq:?}");
    }

    /// #508/#512: on an empty member prefix (`expr.|`) a real extension must outrank the
    /// universal `Any`/`Object` boilerplate.
    #[test]
    fn completion_empty_prefix_ranks_extension_above_any_boilerplate() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
class Foo
fun Foo.padding() = this
fun use(foo: Foo) {
    foo.
}
"#,
        )]);
        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();
        let labels = complete_after_marker(&idx, "p/Use.kt", &source, "foo.");
        let padding = labels
            .iter()
            .position(|l| l == "padding")
            .unwrap_or_else(|| panic!("extension padding missing: {labels:?}"));
        for boilerplate in ["toString", "hashCode", "equals"] {
            if let Some(pos) = labels.iter().position(|l| l == boilerplate) {
                assert!(
                    padding < pos,
                    "{boilerplate} must rank below padding: {labels:?}"
                );
            }
        }
    }

    /// #180: jar classes lose their `java/lang/Object` super during indexing, so binary
    /// member completion must still offer `Any.toString`/`hashCode`/`equals`. Kotlin source can
    /// never call JVM `Object`-only members (`getClass`, `wait`, ...), so those stay hidden.
    #[test]
    fn completion_member_offers_universal_members_for_binary_types() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
fun g(sb: java.lang.StringBuilder) {
    sb.toStr
    sb.hashC
    sb.eq
    sb.getCl
    sb.wai
}
"#,
        )]);
        let object = mk_binary_class(
            "java.lang.Object",
            BinaryClassKind::Class,
            vec![
                mk_binary_member("getClass", true, None, &[], &[], "java.lang.Class"),
                mk_binary_member("wait", true, None, &[], &[], "Unit"),
            ],
        );
        let builder = mk_binary_class("java.lang.StringBuilder", BinaryClassKind::Class, Vec::new());
        add_binary_classes(&mut idx, vec![object, builder]);

        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();
        for (marker, expected) in [
            ("sb.toStr", "toString"),
            ("sb.hashC", "hashCode"),
            ("sb.eq", "equals"),
        ] {
            let labels = complete_after_marker(&idx, "p/Use.kt", &source, marker);
            assert!(labels.iter().any(|l| l == expected), "{marker}: {labels:?}");
        }
        for (marker, hidden) in [("sb.getCl", "getClass"), ("sb.wai", "wait")] {
            let labels = complete_after_marker(&idx, "p/Use.kt", &source, marker);
            assert!(!labels.iter().any(|l| l == hidden), "{marker}: {labels:?}");
        }
    }

    /// P2: the universal `java.lang.Object` pass is only valid for Java sources - a Kotlin
    /// receiver sees `Any` members, never `Object.getClass`.
    #[test]
    fn completion_member_hides_jvm_object_members_from_kotlin_receivers() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
class Foo
fun f(foo: Foo) {
    foo.getCl
    foo.toStr
}
"#,
        )]);
        let object = mk_binary_class(
            "java.lang.Object",
            BinaryClassKind::Class,
            vec![mk_binary_member(
                "getClass",
                true,
                None,
                &[],
                &[],
                "java.lang.Class",
            )],
        );
        add_binary_classes(&mut idx, vec![object]);
        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();
        let gc = complete_after_marker(&idx, "p/Use.kt", &source, "foo.getCl");
        assert!(!gc.iter().any(|l| l == "getClass"), "{gc:?}");
        let ts = complete_after_marker(&idx, "p/Use.kt", &source, "foo.toStr");
        assert!(ts.iter().any(|l| l == "toString"), "{ts:?}");
    }

    /// P2: a Java source keeps the full `java.lang.Object` surface.
    #[test]
    fn completion_member_keeps_jvm_object_members_for_java_sources() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/java/p/Use.java",
            r#"package p;
public class Use {
    void f(java.lang.StringBuilder sb) {
        sb.getCl
    }
}
"#,
        )]);
        let object = mk_binary_class(
            "java.lang.Object",
            BinaryClassKind::Class,
            vec![mk_binary_member(
                "getClass",
                true,
                None,
                &[],
                &[],
                "java.lang.Class",
            )],
        );
        let builder = mk_binary_class("java.lang.StringBuilder", BinaryClassKind::Class, Vec::new());
        add_binary_classes(&mut idx, vec![object, builder]);

        let source = std::fs::read_to_string(tmp.path().join("app/src/main/java/p/Use.java")).unwrap();
        let gc = complete_after_marker(&idx, "p/Use.java", &source, "sb.getCl");
        assert!(gc.iter().any(|l| l == "getClass"), "{gc:?}");
    }

    /// P2: `object Registry` is an instance, so `Registry.toString()` is legal - the universal
    /// `Any` pass must not filter its instance members away on an object type qualifier.
    #[test]
    fn completion_object_qualifier_offers_inherited_any_members() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Registry.kt",
            r#"package p
object Registry {
    fun own() = 1
}
fun use() {
    Registry.toStr
    Registry.hashC
    Registry.own
}
"#,
        )]);
        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Registry.kt"))
            .unwrap();
        let ts = complete_after_marker(&idx, "p/Registry.kt", &source, "Registry.toStr");
        assert!(ts.iter().any(|l| l == "toString"), "{ts:?}");
        let hc = complete_after_marker(&idx, "p/Registry.kt", &source, "Registry.hashC");
        assert!(hc.iter().any(|l| l == "hashCode"), "{hc:?}");
        let own = complete_after_marker(&idx, "p/Registry.kt", &source, "Registry.own");
        assert!(own.iter().any(|l| l == "own"), "{own:?}");
    }

    /// P2: a plain *class* qualifier is not an instance - `Foo.toString` must stay out.
    #[test]
    fn completion_class_qualifier_hides_instance_any_members() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Foo.kt",
            r#"package p
class Foo {
    companion object {
        fun make() = Foo()
    }
}
fun use() {
    Foo.toStr
    Foo.ma
}
"#,
        )]);
        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Foo.kt")).unwrap();
        let ts = complete_after_marker(&idx, "p/Foo.kt", &source, "Foo.toStr");
        assert!(!ts.iter().any(|l| l == "toString"), "{ts:?}");
        let mk = complete_after_marker(&idx, "p/Foo.kt", &source, "Foo.ma");
        assert!(mk.iter().any(|l| l == "make"), "{mk:?}");
    }

    /// #181: completing inside a word ranks the whole identifier under the caret first,
    /// while the backward prefix still collects every same-prefix candidate.
    #[test]
    fn completion_mid_identifier_ranks_the_full_word_first() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
class Words {
    fun toSet() = 1
    fun toShortArray() = 2
    fun toSortedSet() = 3
    override fun toString(): String = "w"
}
fun use(w: Words) {
    w.toS|tring
}
"#,
        )]);
        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();
        let labels = complete_at_caret(&idx, "p/Use.kt", &source, "w.toS|tring");
        assert_eq!(labels.first().map(String::as_str), Some("toString"), "{labels:?}");
        for other in ["toSet", "toShortArray", "toSortedSet"] {
            assert!(labels.iter().any(|l| l == other), "missing {other}: {labels:?}");
        }
    }

    /// #155: candidates with the same scope tier and the same match rank must prefer the
    /// closer (shorter) name instead of falling back to alphabetical order.
    #[test]
    fn completion_equal_score_prefers_shorter_label_over_alphabetical() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
fun use() {
    val PlaylistPlayQueue = 1
    val PlayQueue = 2
    val x = Pla
}
"#,
        )]);
        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();
        let labels = complete_after_marker(&idx, "p/Use.kt", &source, "val x = Pla");
        let long = labels
            .iter()
            .position(|l| l == "PlaylistPlayQueue")
            .expect("PlaylistPlayQueue missing");
        let short = labels
            .iter()
            .position(|l| l == "PlayQueue")
            .expect("PlayQueue missing");
        assert!(
            short < long,
            "shorter same-score candidate must rank first: {labels:?}"
        );
    }

    /// #156: an exact-case prefix match must outrank a case-insensitive one even when the
    /// latter sits in a nearer scope tier.
    #[test]
    fn completion_exact_case_match_outranks_case_insensitive_match() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
fun use() {
    val stringResource = 1
    val x = Str
}
"#,
        )]);
        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();
        let labels = complete_after_marker(&idx, "p/Use.kt", &source, "val x = Str");
        let insensitive = labels
            .iter()
            .position(|l| l == "stringResource")
            .expect("stringResource missing");
        let exact = labels
            .iter()
            .position(|l| l == "String")
            .expect("String missing");
        assert!(
            exact < insensitive,
            "exact-case String must outrank case-insensitive stringResource: {labels:?}"
        );
    }

    /// #94: string/char literal receivers - plain, escaped, interpolated, raw and
    /// `!!`-asserted - must resolve like a `String`/`Char` receiver instead of falling back
    /// to the unqualified top-level symbol list.
    #[test]
    fn completion_literal_receivers_resolve_stdlib_members() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            concat!(
                "package p\n",
                "fun f() {\n",
                "    \"x\".\n",
                "    \"x\".len\n",
                "    'c'.\n",
                "    \"a\\\"b\".\n",
                "    \"${1}\".\n",
                "    \"\"\"raw\"\"\".\n",
                "    \"x\"!!.\n",
                "}\n",
            ),
        )]);
        let source =
            std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();

        for marker in [
            "    \"x\".",
            "    \"a\\\"b\".",
            "    \"${1}\".",
            "    \"\"\"raw\"\"\".",
            "    \"x\"!!.",
        ] {
            let labels = complete_after_marker(&idx, "p/Use.kt", &source, marker);
            assert!(labels.iter().any(|l| l == "length"), "{marker}: {labels:?}");
            assert!(
                labels.iter().any(|l| l == "substring"),
                "{marker}: {labels:?}"
            );
        }

        let prefixed = complete_after_marker(&idx, "p/Use.kt", &source, "    \"x\".len");
        assert!(prefixed.iter().any(|l| l == "length"), "{prefixed:?}");

        let char_members = complete_after_marker(&idx, "p/Use.kt", &source, "    'c'.");
        assert!(
            char_members.iter().any(|l| l == "toInt"),
            "{char_members:?}"
        );
        assert!(
            char_members.iter().any(|l| l == "toString"),
            "{char_members:?}"
        );
    }

    /// #97: expected-type completion for expression-bodied functions and property getters
    /// (single line, multi-line, annotated getter and prefixed), while `val x: T = ` and
    /// `return ` keep working.
    #[test]
    fn completion_expected_type_for_expression_body_and_getter() {
        let cases: &[(&str, &str, &[&str])] = &[
            (
                "fun f(): ZqE = ",
                "fun f(): ZqE = ",
                &["ZqE.AAA", "ZqE.BBB"],
            ),
            (
                "val p: ZqE get() = ",
                "val p: ZqE get() = ",
                &["ZqE.AAA", "ZqE.BBB"],
            ),
            (
                "fun f(): ZqE =\n    \n",
                "fun f(): ZqE =",
                &["ZqE.AAA", "ZqE.BBB"],
            ),
            (
                "val p: ZqE\n    get() = \n",
                "    get() = ",
                &["ZqE.AAA", "ZqE.BBB"],
            ),
            (
                "val p: ZqE @Composable get() = ",
                "val p: ZqE @Composable get() = ",
                &["ZqE.AAA", "ZqE.BBB"],
            ),
            ("fun f(): ZqE = AA", "fun f(): ZqE = AA", &["ZqE.AAA"]),
            (
                "fun f(): Boolean = ",
                "fun f(): Boolean = ",
                &["true", "false"],
            ),
            (
                "fun f(): ZqE { return  }",
                "return  ",
                &["ZqE.AAA", "ZqE.BBB"],
            ),
            ("val x: ZqE = ", "val x: ZqE = ", &["ZqE.AAA", "ZqE.BBB"]),
        ];
        for (body, marker, expected) in cases {
            let src = format!("package p\nenum class ZqE {{ AAA, BBB }}\n{body}");
            let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/Use.kt", src.as_str())]);
            let source =
                std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();
            let labels = complete_after_marker(&idx, "p/Use.kt", &source, marker);
            for exp in *expected {
                assert!(
                    labels.iter().any(|l| l == exp),
                    "{marker:?} missing {exp}: {labels:?}"
                );
            }
        }
    }

    /// #184: override stubs must keep the member's own generic type parameters and `vararg`.
    #[test]
    fn completion_override_stub_keeps_vararg_and_method_type_params() {
        let src = "package p\ninterface Repo {\n    fun <T> pick(vararg items: T): T\n}\nclass Impl : Repo {\n    override \n}\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/Use.kt", src)]);
        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();
        let fid = *idx
            .path_to_file
            .iter()
            .find(|(p, _)| p.to_string_lossy().ends_with("p/Use.kt"))
            .map(|(_, id)| id)
            .unwrap();
        let line_idx = source.lines().position(|l| l.contains("override")).unwrap() as u32;
        let line = source.lines().nth(line_idx as usize).unwrap();
        let col = line.find("override").unwrap() + "override ".len();
        let items = complete_at(&idx, fid, &source, line_idx, col as u32).items;
        let item = items.iter().find(|i| i.label == "pick").expect("pick stub");
        let insert = item.insert_text.as_deref().unwrap_or("");
        assert!(insert.contains("fun <T> pick"), "missing type parameter: {insert:?}");
        assert!(
            insert.contains("vararg items: T"),
            "missing vararg: {insert:?}"
        );
    }

    /// #185: named-argument completion must not re-offer parameters already passed positionally.
    #[test]
    fn completion_named_args_skips_positionally_filled_parameters() {
        let src = r#"package p
fun render(id: Int, animated: Boolean = false) {}
fun test() {
    render(1, )
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/Use.kt", src)]);
        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();
        let labels = complete_after_marker(&idx, "p/Use.kt", &source, "render(1, ");
        assert!(!labels.iter().any(|l| l == "id ="), "{labels:?}");
        assert!(labels.iter().any(|l| l == "animated ="), "{labels:?}");
    }

    /// #186: expected-type inference must ignore commas inside string/char literals.
    #[test]
    fn completion_expected_type_ignores_commas_inside_string_literals() {
        let src = r#"package p
enum class Mode { AAA, BBB }
fun open(path: String, mode: Mode) {}
fun test() {
    open("a,b", )
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/Use.kt", src)]);
        let source = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/Use.kt")).unwrap();
        let labels = complete_after_marker(&idx, "p/Use.kt", &source, "open(\"a,b\", ");
        assert!(labels.iter().any(|l| l == "Mode.AAA"), "{labels:?}");
        assert!(labels.iter().any(|l| l == "Mode.BBB"), "{labels:?}");
    }

    /// `(line, column)` of the `nth` (0-based) occurrence of `needle` in `source`.
    fn line_col_of(source: &str, needle: &str, nth: usize) -> (u32, u32) {
        let byte = source
            .match_indices(needle)
            .nth(nth)
            .unwrap_or_else(|| panic!("missing occurrence {nth} of {needle:?}"))
            .0;
        let before = &source[..byte];
        let line = before.matches('\n').count() as u32;
        let col = before.rsplit('\n').next().map_or(0, |l| l.len()) as u32;
        (line, col)
    }

    /// #183: renaming an enum entry must also rewrite the unqualified forms the language
    /// requires/allows: Kotlin `when` branches and Java `switch` case labels.
    #[test]
    fn enum_entry_references_include_unqualified_when_and_java_switch_labels() {
        let kt = r#"package p

enum class Color { RED, GREEN }

fun ktQualified(c: Color): String = when (c) {
    Color.RED -> "q"
    else -> "e"
}

fun ktUnqualified(c: Color): String = when (c) {
    RED -> "u"
    else -> "e"
}
"#;
        let java = r#"package p;

public class UseColor {
    String describe(Color c) {
        switch (c) {
            case RED: return "r";
            default: return "d";
        }
    }
}
"#;
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/p/Color.kt", kt),
            ("app/src/main/java/p/UseColor.java", java),
        ]);
        let kt_path = tmp.path().join("app/src/main/kotlin/p/Color.kt");
        let java_path = tmp.path().join("app/src/main/java/p/UseColor.java");
        let kt_fid = idx.file_id_for_path(&kt_path).unwrap();
        let java_fid = idx.file_id_for_path(&java_path).unwrap();
        let (line, col) = line_col_of(kt, "RED", 0);

        let refs = find_references(&idx, kt_fid, line, col, false);
        assert_eq!(
            refs.len(),
            3,
            "expected Color.RED, unqualified RED and case RED: {refs:?}"
        );
        assert!(
            refs.iter().any(|r| r.file_id == Some(java_fid)),
            "Java case RED missing: {refs:?}"
        );
        let unqualified = line_col_of(kt, "RED", 2);
        assert!(
            refs.iter().any(
                |r| r.file_id == Some(kt_fid) && (r.span.start_line, r.span.start_col) == unqualified
            ),
            "unqualified when RED missing: {refs:?}"
        );

        let edits = plan_rename(&idx, kt_fid, line, col, "CRIMSON").expect("rename enum entry");
        assert_eq!(edits.len(), 4, "declaration + 3 references: {edits:?}");
        assert!(
            edits.iter().any(|e| e.path.ends_with("UseColor.java")),
            "Java case RED not renamed: {edits:?}"
        );
    }

    /// Resolve at the first occurrence of `marker` in `source` (the marker's start column).
    fn resolve_at_marker(
        idx: &WorkspaceIndex,
        path_suffix: &str,
        source: &str,
        marker: &str,
    ) -> Option<ResolvedTarget> {
        let fid = *idx
            .path_to_file
            .iter()
            .find(|(p, _)| p.to_string_lossy().ends_with(path_suffix))
            .map(|(_, id)| id)
            .expect("indexed file");
        let (line, text) = source
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains(marker))
            .expect("marker line");
        let col = text.find(marker).expect("marker column") as u32;
        resolve_at(idx, fid, line as u32, col)
    }

    fn build_single_file(files: &[(&str, &str)]) -> (tempfile::TempDir, WorkspaceIndex) {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        for (rel, content) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        (tmp, idx)
    }

    /// #88: an arity-mismatched synthetic binary member (`List.map()` with zero params) must not
    /// shadow the real `Iterable.map(transform)` extension.
    #[test]
    fn binary_member_lookup_is_arity_aware() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

fun takes(xs: List<Int>) {
    xs.map { it + 1 }
    xs.forEach { println(it) }
}
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "kotlin.collections.CollectionsKt",
                BinaryClassKind::FileFacade,
                vec![
                    mk_binary_member(
                        "map",
                        true,
                        Some("Iterable"),
                        &[("transform", "kotlin.Function1<T, R>")],
                        &[false],
                        "List<R>",
                    ),
                    mk_binary_member(
                        "forEach",
                        true,
                        Some("Iterable"),
                        &[("action", "kotlin.Function1<T, Unit>")],
                        &[false],
                        "Unit",
                    ),
                ],
            )],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for (line, name) in [(3u32, "map"), (4, "forEach")] {
            match resolve_at(&idx, fid, line, 7).expect(name) {
                ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
                    assert_eq!(fqn, "kotlin.collections.CollectionsKt", "{name}");
                    assert_eq!(member_name.as_deref(), Some(name));
                }
                other => panic!("expected CollectionsKt.{name}, got {other:?}"),
            }
        }
    }

    /// #115: a literal receiver must type the qualifier chain, so a member on the literal's
    /// type wins over a same-name extension and is never left unresolved.
    #[test]
    fn literal_receiver_members_resolve_on_the_literal_type() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

fun probe() {
    val a = "abc".length
    val b = "abc".isEmpty()
}
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class(
                    "kotlin.String",
                    BinaryClassKind::Class,
                    vec![
                        mk_binary_member("length", false, None, &[], &[], "Int"),
                        mk_binary_member("isEmpty", true, None, &[], &[], "Boolean"),
                    ],
                ),
                mk_binary_class(
                    "kotlin.collections.ArraysKt___ArraysKt",
                    BinaryClassKind::FileFacade,
                    vec![mk_binary_member(
                        "isEmpty",
                        true,
                        Some("Array<Int>"),
                        &[],
                        &[],
                        "Boolean",
                    )],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_nth(&idx, fid, "length", 0) {
            Some(ResolvedTarget::BinarySymbol { fqn, member_name, ..}) => {
                assert_eq!(fqn, "kotlin.String");
                assert_eq!(member_name.as_deref(), Some("length"));
            }
            other => panic!("expected kotlin.String.length, got {other:?}"),
        }
        match resolve_nth(&idx, fid, "isEmpty", 0) {
            Some(ResolvedTarget::BinarySymbol { fqn, member_name, ..}) => {
                assert_eq!(fqn, "kotlin.String");
                assert_eq!(member_name.as_deref(), Some("isEmpty"));
            }
            other => panic!("expected kotlin.String.isEmpty, got {other:?}"),
        }
    }

    /// #173: an arity-mismatched member on a nearer binary class must not shadow an
    /// exact-arity inherited overload from a binary supertype.
    #[test]
    fn binary_member_lookup_continues_bfs_for_exact_arity_overload() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

fun probe(s: Sub) = s.greet(1)
"#,
        )]);
        let mut sub = mk_binary_class(
            "p.Sub",
            BinaryClassKind::Class,
            vec![mk_binary_member(
                "greet",
                true,
                None,
                &[("x", "Int"), ("y", "Int")],
                &[false, false],
                "String",
            )],
        );
        sub.super_fqn = Some("p.Base".to_string());
        let base = mk_binary_class(
            "p.Base",
            BinaryClassKind::Class,
            vec![mk_binary_member(
                "greet",
                true,
                None,
                &[("x", "Int")],
                &[false],
                "String",
            )],
        );
        add_binary_classes(&mut idx, vec![sub, base]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_at(&idx, fid, 2, 22).expect("greet(1)") {
            ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
                assert_eq!(fqn, "p.Base");
                assert_eq!(member_name.as_deref(), Some("greet"));
            }
            other => panic!("expected p.Base.greet, got {other:?}"),
        }
    }

    /// #173: a workspace class's arity-mismatched member must not suppress the binary-supertype
    /// lookup when an exact-arity inherited overload exists.
    #[test]
    fn workspace_member_does_not_shadow_binary_supertype_exact_arity() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

open class Sub : Base() {
    fun greet(x: Int, y: Int) = "yo"
}

fun probe(s: Sub) = s.greet(1)
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "p.Base",
                BinaryClassKind::Class,
                vec![mk_binary_member(
                    "greet",
                    true,
                    None,
                    &[("x", "Int")],
                    &[false],
                    "String",
                )],
            )],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_at(&idx, fid, 6, 22).expect("greet(1)") {
            ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
                assert_eq!(fqn, "p.Base");
                assert_eq!(member_name.as_deref(), Some("greet"));
            }
            other => panic!("expected p.Base.greet, got {other:?}"),
        }
    }

    /// #173: when BOTH the workspace member and the inherited binary member have the wrong
    /// arity, the better-arity binary candidate must win the fallback arbitration - this reaches
    /// the penalty comparison, not the exact-arity early return.
    #[test]
    fn workspace_member_loses_fallback_arbitration_to_better_arity_binary() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

open class Sub : Base() {
    fun greet(x: Int) = "one"
}

fun probe(s: Sub) = s.greet(1, 2, 3)
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "p.Base",
                BinaryClassKind::Class,
                vec![mk_binary_member(
                    "greet",
                    true,
                    None,
                    &[("a", "Int"), ("b", "Int"), ("c", "Int"), ("d", "Int")],
                    &[false, false, false, false],
                    "String",
                )],
            )],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        // Workspace `Sub.greet` is 1-param (penalty 3 for 3 args); inherited `Base.greet` is
        // 4-param (penalty 1) - both mismatch, so the fallback comparison decides.
        match resolve_at(&idx, fid, 6, 22).expect("greet(1, 2, 3)") {
            ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
                assert_eq!(fqn, "p.Base");
                assert_eq!(member_name.as_deref(), Some("greet"));
            }
            other => panic!("expected p.Base.greet, got {other:?}"),
        }
    }

    /// #428: `kotlin.Any` is queued after real binary supertypes, so a nearer override
    /// (`Base.toString`) is not shadowed by `Any.toString`.
    #[test]
    fn binary_supertypes_rank_nearer_override_before_any() {
        let src = r#"package p

open class MyEx : p.Base()

fun probe(x: MyEx) = x.toString()
"#;
        let (_tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let mut base = mk_binary_class(
            "p.Base",
            BinaryClassKind::Class,
            vec![mk_binary_member(
                "toString",
                true,
                None,
                &[],
                &[],
                "String",
            )],
        );
        base.super_fqn = Some("kotlin.Any".to_string());
        let any = mk_binary_class(
            "kotlin.Any",
            BinaryClassKind::Class,
            vec![mk_binary_member(
                "toString",
                true,
                None,
                &[],
                &[],
                "String",
            )],
        );
        add_binary_classes(&mut idx, vec![base, any]);
        match resolve_at_marker(&idx, "A.kt", src, "toString()").expect("toString()") {
            ResolvedTarget::BinarySymbol { fqn, .. } => assert_eq!(fqn, "p.Base"),
            other => panic!("expected p.Base.toString, got {other:?}"),
        }
    }

    /// #428: a binary member lookup must not return on the first argument-type match; the
    /// cross-BFS `best_exact` ranking (default penalty, then depth) decides.
    #[test]
    fn binary_member_lookup_ranks_default_penalty_across_bfs() {
        let src = r#"package p

open class A : p.Sub()

fun probe(x: A, y: Int) = x.f(y)
"#;
        let (_tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let mut sub = mk_binary_class(
            "p.Sub",
            BinaryClassKind::Class,
            vec![mk_binary_member(
                "f",
                true,
                None,
                &[("a", "Int"), ("b", "Int")],
                &[false, true],
                "String",
            )],
        );
        sub.super_fqn = Some("p.Base".to_string());
        let base = mk_binary_class(
            "p.Base",
            BinaryClassKind::Class,
            vec![mk_binary_member(
                "f",
                true,
                None,
                &[("a", "Int")],
                &[false],
                "String",
            )],
        );
        add_binary_classes(&mut idx, vec![sub, base]);
        match resolve_at_marker(&idx, "A.kt", src, "f(y)").expect("f(y)") {
            ResolvedTarget::BinarySymbol { fqn, .. } => assert_eq!(fqn, "p.Base"),
            other => panic!("expected p.Base.f, got {other:?}"),
        }
    }

    /// #428: a mismatched binary member fallback keeps priority over a mismatched binary
    /// extension, mirroring the workspace-member guard.
    #[test]
    fn binary_extension_does_not_beat_mismatched_binary_member_fallback() {
        let src = r#"package p

class A : p.Base()

fun probe(x: A) = x.f(1, 2, 3)
"#;
        let (_tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class(
                    "p.Base",
                    BinaryClassKind::Class,
                    vec![mk_binary_member(
                        "f",
                        true,
                        None,
                        &[("a", "Int"), ("b", "Int")],
                        &[false, false],
                        "String",
                    )],
                ),
                mk_binary_class(
                    "p.ExtensionsKt",
                    BinaryClassKind::FileFacade,
                    vec![mk_binary_member(
                        "f",
                        true,
                        Some("A"),
                        &[("x", "Int")],
                        &[false],
                        "String",
                    )],
                ),
            ],
        );
        match resolve_at_marker(&idx, "A.kt", src, "f(1").expect("f(1, 2, 3)") {
            ResolvedTarget::BinarySymbol { fqn, .. } => assert_eq!(fqn, "p.Base"),
            other => panic!("expected p.Base.f, got {other:?}"),
        }
    }

    /// #428: an exact-arity workspace member must not block a better-typed inherited binary
    /// overload - full `(arity, type)` penalties are compared across both.
    #[test]
    fn exact_arity_workspace_member_yields_to_better_typed_binary_overload() {
        let src = r#"package p

class MyContext : p.Context() {
    fun getString(id: String) = "mine"
}

fun probe(ctx: MyContext) = ctx.getString(1)
"#;
        let (_tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "p.Context",
                BinaryClassKind::Class,
                vec![mk_binary_member(
                    "getString",
                    true,
                    None,
                    &[("id", "Int")],
                    &[false],
                    "String",
                )],
            )],
        );
        match resolve_at_marker(&idx, "A.kt", src, "getString(1)").expect("getString(1)") {
            ResolvedTarget::BinarySymbol { fqn, .. } => assert_eq!(fqn, "p.Context"),
            other => panic!("expected p.Context.getString, got {other:?}"),
        }
    }

    /// #430: an inherited companion member must not shadow an exact member declared directly
    /// on the companion (the recursive inherited lookup must fold into `best_exact`).
    #[test]
    fn inherited_companion_member_does_not_shadow_exact_companion_member() {
        let src = r#"package p

open class Base {
    fun greet() = "base"
}

class Host {
    companion object : Base() {
        fun greet() = "host"
    }
}

fun probe() = Host.greet()
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(src, ".greet()", 0);
        match resolve_at(&idx, fid, line, col + 1).expect("Host.greet()") {
            ResolvedTarget::WorkspaceDecl(did) => {
                assert_eq!(idx.decl(did).fqn, "p.Host.Companion.greet")
            }
            other => panic!("expected p.Host.Companion.greet, got {other:?}"),
        }
    }

    /// #430: members of a `private companion object` are inaccessible from outside the owner,
    /// both through `Host.secret()` and through the `Host.Companion` qualifier walk.
    #[test]
    fn private_companion_members_do_not_resolve_from_outside() {
        let src = r#"package p

class Host {
    private companion object {
        fun secret() = "s"
    }
}

fun probe() = Host.secret()

fun probeQualified() = Host.Companion.secret()
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for (needle, nth) in [(".secret()", 0usize), (".Companion.secret", 0)] {
            let (line, col) = line_col_of(src, needle, nth);
            let offset = if needle.starts_with(".Companion") { 11 } else { 1 };
            assert!(
                resolve_at(&idx, fid, line, col + offset).is_none(),
                "private companion member leaked for {needle}"
            );
        }
    }

    /// #430: Kotlin `protected` is subclass-only - same-package non-subclasses must not see it,
    /// unlike Java where protected implies package access.
    #[test]
    fn kotlin_protected_is_not_visible_to_same_package_non_subclass() {
        let kt = r#"package p

open class Base {
    protected fun guarded() = 1
}

class NotSub {
    fun probe(b: Base) = b.guarded()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", kt)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(kt, ".guarded()", 0);
        assert!(
            resolve_at(&idx, fid, line, col + 1).is_none(),
            "Kotlin protected leaked to a same-package non-subclass"
        );
    }

    /// #430 follow-up: `protected` is `private` + subclasses, so the owning class's companion
    /// object (and nested objects) can still access it.
    #[test]
    fn kotlin_protected_is_visible_from_owning_companion() {
        let kt = r#"package p

open class Base {
    protected fun guarded() = 1

    companion object {
        fun probe(b: Base) = b.guarded()
    }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", kt)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(kt, ".guarded()", 0);
        match resolve_at(&idx, fid, line, col + 1).expect("companion protected access") {
            ResolvedTarget::WorkspaceDecl(did) => assert_eq!(idx.decl(did).fqn, "p.Base.guarded"),
            other => panic!("expected p.Base.guarded, got {other:?}"),
        }
    }

    /// #430: Java `protected` still implies same-package access.
    #[test]
    fn java_protected_is_visible_to_same_package_non_subclass() {
        let java_base = r#"package p;

public class Base {
    protected int guarded() { return 1; }
}
"#;
        let java_use = r#"package p;

public class NotSub {
    int probe(Base b) { return b.guarded(); }
}
"#;
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/java/p/Base.java", java_base),
            ("app/src/main/java/p/NotSub.java", java_use),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/NotSub.java"))
            .unwrap();
        let (line, col) = line_col_of(java_use, ".guarded()", 0);
        assert!(
            resolve_at(&idx, fid, line, col + 1).is_some(),
            "Java protected should be visible in the same package"
        );
    }

    /// #429: `@JvmName` attribution is built once per file per request, not once per property
    /// per BFS node. The counter would be 21 (one per property) without the memo.
    #[test]
    fn property_jvm_names_are_memoized_per_file() {
        let mut props = String::new();
        for i in 0..20 {
            props.push_str(&format!("    val p{i} = {i}\n"));
        }
        let src = format!(
            r#"package p

class Host {{
    @get:JvmName("alphaName")
    val alpha = 1
{props}}}

fun probe(h: Host) = h.missingMember()
"#
        );
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", &src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        crate::resolve::reset_jvm_name_scan_count();
        let target = crate::resolve::resolve_member_on_type_with_mode(
            &idx,
            fid,
            &TypeExpr::parse("p.Host"),
            "missingMember",
            Some(0),
            None,
            ResolveMode::Lenient,
            true,
            true,
        );
        assert!(target.is_none(), "no member is named missingMember");
        assert_eq!(
            crate::resolve::jvm_name_scan_count(),
            1,
            "the per-file @JvmName map must be built once, not once per property"
        );
    }

    /// #129: named args on binary members/facades bind to the parameter's real overload, and the
    /// lenient fallback never jumps to an unrelated same-named member.
    #[test]
    fn binary_named_arguments_resolve_to_matching_parameter() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

fun f() {
    val re = Regex("a")
    val m = re.find(input = "abc")
    println(message = "hi")
}
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class(
                    "kotlin.text.Regex",
                    BinaryClassKind::Class,
                    vec![mk_binary_member(
                        "find",
                        true,
                        None,
                        &[("input", "CharSequence"), ("startIndex", "Int")],
                        &[false, true],
                        "MatchResult?",
                    )],
                ),
                mk_binary_class(
                    "kotlin.io.ConsoleKt",
                    BinaryClassKind::FileFacade,
                    vec![mk_binary_member(
                        "println",
                        true,
                        None,
                        &[("message", "Any?")],
                        &[false],
                        "Unit",
                    )],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_at(&idx, fid, 4, 19).expect("named arg input") {
            ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
                assert_eq!(fqn, "kotlin.text.Regex");
                assert_eq!(member_name.as_deref(), Some("find"));
            }
            other => panic!("expected Regex.find, got {other:?}"),
        }
        match resolve_at(&idx, fid, 5, 12).expect("named arg message") {
            ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
                assert_eq!(fqn, "kotlin.io.ConsoleKt");
                assert_eq!(member_name.as_deref(), Some("println"));
            }
            other => panic!("expected ConsoleKt.println, got {other:?}"),
        }
    }

    /// #177: annotation elements are methods, not constructor parameters, so `@Ann(value = ...)`
    /// must resolve the named argument to the element method (workspace and binary annotations).
    #[test]
    fn annotation_element_named_arguments_resolve() {
        let kt = r#"package p

@Ann(value = "x")
fun f() {}
"#;
        let (tmp, mut idx) = build_single_file(&[
            (
                "app/src/main/java/p/Ann.java",
                "package p;\npublic @interface Ann { String value(); }\n",
            ),
            ("app/src/main/kotlin/p/Use.kt", kt),
        ]);
        match resolve_at_marker(&idx, "Use.kt", kt, "value").expect("workspace annotation element") {
            ResolvedTarget::WorkspaceDecl(did) => {
                assert_eq!(idx.decl(did).name, "value");
                assert_eq!(idx.decl(did).kind, knav_syntax::DeclKind::Function);
            }
            other => panic!("expected Ann.value, got {other:?}"),
        }

        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "p.Marker",
                BinaryClassKind::Annotation,
                vec![mk_binary_member(
                    "count",
                    true,
                    None,
                    &[],
                    &[],
                    "Int",
                )],
            )],
        );
        let kt2 = "package p\n\n@Marker(count = 2)\nfun g() {}\n";
        let path = tmp.path().join("app/src/main/kotlin/p/Use2.kt");
        std::fs::write(&path, kt2).unwrap();
        idx.update_file(&path, kt2).unwrap();
        match resolve_at_marker(&idx, "Use2.kt", kt2, "count").expect("binary annotation element")
        {
            ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
                assert_eq!(fqn, "p.Marker");
                assert_eq!(member_name.as_deref(), Some("count"));
            }
            other => panic!("expected Marker.count, got {other:?}"),
        }
    }

    /// #178: function-type parameter labels (`(input: String) -> Unit`) are source-level names,
    /// not `FunctionN.invoke(p1)`, and must resolve as named arguments.
    #[test]
    fn function_type_parameter_labels_resolve_as_named_args() {
        let source = r#"package p

fun use(block: (input: String) -> Unit) {
    block(input = "hello")
}

val callback: (name: String, count: Int) -> Unit = { _, _ -> }

fun call() {
    callback(count = 1, name = "x")
}
"#;
        let (_tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", source)]);
        for (marker, expected) in [("input =", "input"), ("count =", "count"), ("name =", "name")] {
            match resolve_at_marker(&idx, "A.kt", source, marker).expect(marker) {
                ResolvedTarget::NamedParam { param_name, .. } => {
                    assert_eq!(param_name, expected, "{marker}");
                }
                other => panic!("expected named parameter {expected}, got {other:?}"),
            }
        }
    }

    /// #179: enum entry constructor calls (`SMALL(dp = 8)`) are named arguments too.
    #[test]
    fn enum_entry_named_argument_unifies_with_primary_ctor_property() {
        let source = r#"package p

enum class Size(val dp: Int) {
    SMALL(dp = 8),
    LARGE(dp = 16),
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/Size.kt", source)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Size.kt"))
            .unwrap();
        let occ = idx
            .file(fid)
            .summary
            .occurrence_at(3, 10)
            .map(|(_, o)| o)
            .expect("NamedArg occurrence for dp");
        assert_eq!(occ.kind, knav_syntax::OccKind::NamedArg);
        assert_eq!(occ.callee_hint.as_deref(), Some("Size"));
        match resolve_at_marker(&idx, "Size.kt", source, "dp =").expect("enum entry named arg") {
            ResolvedTarget::WorkspaceDecl(did) => {
                assert_eq!(idx.decl(did).name, "dp");
                assert_eq!(idx.decl(did).kind, knav_syntax::DeclKind::Property);
            }
            other => panic!("expected Size.dp property, got {other:?}"),
        }
        let edits = plan_rename(&idx, fid, 3, 10, "dpSize").expect("rename from enum entry label");
        assert!(
            edits.iter().any(|e| e.span.start_line == 3),
            "rename missed the enum entry label: {edits:?}"
        );
    }

    /// #505: a function-type parameter label (`(input: String) -> Unit`) is type syntax, not
    /// a reference. It must not be an occurrence, so it can never resolve to a same-named
    /// symbol and rename can never rewrite it inside the type annotation.
    #[test]
    fn function_type_parameter_labels_are_not_references() {
        let source = r#"package p

fun use(block: (input: String) -> Unit) {
    block(input = "hello")
}

val callback: (name: String, count: Int) -> Unit = { _, _ -> }

fun call() {
    callback(count = 1, name = "x")
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", source)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();

        for (label, label_line) in [("input", 2u32), ("name", 6), ("count", 6)] {
            assert!(
                !idx.file(fid)
                    .summary
                    .occurrences
                    .iter()
                    .any(|o| o.name == label && o.kind == knav_syntax::OccKind::SimpleRef),
                "function-type parameter label {label} is indexed as a reference"
            );
            // The named argument is still a NamedArg occurrence, and renaming from it must
            // never edit the label inside the function type.
            let (al, ac) = occ_pos(
                &idx,
                fid,
                label,
                Some(knav_syntax::OccKind::NamedArg),
                None,
                0,
            );
            if can_rename_at(&idx, fid, al, ac).is_ok() {
                let edits = plan_rename(&idx, fid, al, ac, "renamed")
                    .unwrap_or_else(|e| panic!("rename from named arg {label}: {e}"));
                assert!(
                    !edits.iter().any(|e| e.span.start_line == label_line),
                    "rename from named arg {label} rewrote the function-type label: {edits:?}"
                );
            }
        }
    }

    /// #22: explicitly and wildcard-imported binary object/Companion member extensions resolve on
    /// their import line and on literal/named receivers.
    #[test]
    fn binary_companion_member_extensions_resolve() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
import okio.ByteString.Companion.encodeUtf8
import okio.ByteString.Companion.*
fun test(s: String) {
    val a = "hello".encodeUtf8()
    val b = s.decodeHex()
}
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class("okio.ByteString", BinaryClassKind::Class, Vec::new()),
                mk_binary_class(
                    "okio.ByteString.Companion",
                    BinaryClassKind::Object,
                    vec![
                        mk_binary_member(
                            "encodeUtf8",
                            true,
                            Some("String"),
                            &[],
                            &[],
                            "okio.ByteString",
                        ),
                        mk_binary_member(
                            "decodeHex",
                            true,
                            Some("String"),
                            &[],
                            &[],
                            "okio.ByteString",
                        ),
                    ],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        // Import line: `import okio.ByteString.Companion.encodeUtf8` (final segment at col 33).
        match resolve_at(&idx, fid, 1, 33).expect("import encodeUtf8") {
            ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
                assert_eq!(fqn, "okio.ByteString.Companion");
                assert_eq!(member_name.as_deref(), Some("encodeUtf8"));
            }
            other => panic!("expected Companion.encodeUtf8 import, got {other:?}"),
        }
        // Literal receiver through the explicit import.
        match resolve_at(&idx, fid, 4, 20).expect("\"hello\".encodeUtf8()") {
            ResolvedTarget::BinarySymbol { member_name, .. } => {
                assert_eq!(member_name.as_deref(), Some("encodeUtf8"))
            }
            other => panic!("expected encodeUtf8, got {other:?}"),
        }
        // Named receiver through the wildcard import.
        match resolve_at(&idx, fid, 5, 14).expect("s.decodeHex()") {
            ResolvedTarget::BinarySymbol { member_name, .. } => {
                assert_eq!(member_name.as_deref(), Some("decodeHex"))
            }
            other => panic!("expected decodeHex, got {other:?}"),
        }
    }

    /// #131: a generic extension call result substitutes the function's own type parameters from
    /// the receiver's type arguments, so members on the result resolve (including references/rename).
    #[test]
    fn generic_call_result_substitutes_receiver_type_arguments() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Thing { val member = 1 }
class Box<K, V>(val key: K, val value: V)

fun <K, V> Box<K, V>.extract(): V = value

fun f(b: Box<String, Thing>) {
    val x = b.extract()
    val y = x.member
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_at(&idx, fid, 9, 14).expect("x.member") {
            ResolvedTarget::WorkspaceDecl(did) => {
                assert_eq!(idx.decl(did).fqn, "p.Thing.member")
            }
            other => panic!("expected Thing.member, got {other:?}"),
        }
    }

    /// #131: a generic call result binds its type parameter from a single argument expression so
    /// `CompositionLocal.current` keeps the provided type and member navigation works.
    #[test]
    fn generic_single_argument_call_result_keeps_provided_type() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class ProvidableCompositionLocal<T> {
    val current: T = TODO()
}
class BackgroundTheme {
    val color = 1
    val tonalElevation = 2
}
fun <T> staticCompositionLocalOf(default: () -> T): ProvidableCompositionLocal<T> = TODO()

val LocalBackgroundTheme = staticCompositionLocalOf { BackgroundTheme() }

fun f() {
    val c = LocalBackgroundTheme.current.color
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_at(&idx, fid, 14, 41).expect("LocalBackgroundTheme.current.color") {
            ResolvedTarget::WorkspaceDecl(did) => {
                assert_eq!(idx.decl(did).fqn, "p.BackgroundTheme.color")
            }
            other => panic!("expected BackgroundTheme.color, got {other:?}"),
        }
    }

    /// #131: a generic *binary* call result (`staticCompositionLocalOf { BackgroundTheme() }`)
    /// binds its type parameter from the argument expression so `.current.color` resolves.
    #[test]
    fn binary_generic_call_result_keeps_provided_type() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

import androidx.compose.runtime.staticCompositionLocalOf

class BackgroundTheme {
    val color = 1
    val tonalElevation = 2
}

val LocalBackgroundTheme = staticCompositionLocalOf { BackgroundTheme() }

fun f() {
    val c = LocalBackgroundTheme.current.color
}
"#,
        )]);
        let mut local = mk_binary_class(
            "androidx.compose.runtime.ProvidableCompositionLocal",
            BinaryClassKind::Class,
            vec![mk_binary_member("current", false, None, &[], &[], "T")],
        );
        local.type_params = vec!["T".to_string()];
        let mut facade = mk_binary_class(
            "androidx.compose.runtime.CompositionLocalKt",
            BinaryClassKind::FileFacade,
            vec![mk_binary_member(
                "staticCompositionLocalOf",
                true,
                None,
                &[("default", "() -> T")],
                &[],
                "androidx.compose.runtime.ProvidableCompositionLocal<T>",
            )],
        );
        facade.type_params = vec!["T".to_string()];
        add_binary_classes(&mut idx, vec![local, facade]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "color",
            None,
            Some("LocalBackgroundTheme"),
            0,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.BackgroundTheme.color")
            }
            other => panic!("expected BackgroundTheme.color, got {other:?}"),
        }
    }

    #[test]
    fn multi_param_generic_call_result_binds_each_argument() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Thing { val member = 1 }
class Other { val otherMember = 2 }
class Pair<A, B>(val first: A, val second: B)
fun <A, B> pairOf(a: A, b: B): Pair<A, B> = TODO()
val p = pairOf(Thing(), Other())
fun f() {
    val x = p.second.otherMember
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "otherMember",
            None,
            Some("p"),
            0,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Other.otherMember")
            }
            other => panic!("expected Other.otherMember, got {other:?}"),
        }
    }

    /// #149 follow-up: repeated enclosing segment names must reattach their recorded type
    /// arguments positionally instead of greedily matching a later same-named segment.
    #[test]
    fn outer_type_arguments_reattach_to_the_right_repeated_segment() {
        assert_eq!(
            TypeExpr::parse("Outer.Inner<B>.Outer<C>.Leaf<D>").format(),
            "Outer.Inner<B>.Outer<C>.Leaf<D>"
        );
    }

    /// #113: star projections erase recursively, including nested containers, so hover never
    /// renders the literal `*` as a type.
    #[test]
    fn star_projection_container_arguments_erase_to_any() {
        assert_eq!(TypeExpr::parse("Map<*, *>").format(), "Map<Any?, Any?>");
        assert_eq!(TypeExpr::parse("List<*>").format(), "List<Any?>");
        assert_eq!(
            TypeExpr::parse("Map<String, List<*>>").format(),
            "Map<String, List<Any?>>"
        );
        assert!(!TypeExpr::parse("Map<*, *>").format().contains('*'));
    }

    fn cached_stdlib_jar() -> Option<std::path::PathBuf> {
        let home = std::env::var("HOME").ok()?;
        let root = std::path::PathBuf::from(home)
            .join(".gradle/caches/modules-2/files-2.1/org.jetbrains.kotlin/kotlin-stdlib");
        let vers = std::fs::read_dir(root).ok()?;
        let mut jars: Vec<std::path::PathBuf> = vers
            .flatten()
            .filter_map(|v| std::fs::read_dir(v.path()).ok())
            .flatten()
            .flatten()
            .filter_map(|h| std::fs::read_dir(h.path()).ok())
            .flatten()
            .flatten()
            .map(|f| f.path())
            .filter(|p| {
                let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                n.ends_with(".jar") && !n.ends_with("-sources.jar") && !n.ends_with("-all.jar")
            })
            .collect();
        jars.sort();
        jars.pop()
    }

    /// #46: a local `val` initialized from a default-imported stdlib top-level function must
    /// keep the stdlib return type so member accesses on it resolve.
    #[test]
    fn infers_default_imported_stdlib_call_receivers() {
        let Some(stdlib) = cached_stdlib_jar() else {
            return;
        };
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")").unwrap();
        let app = root.join("app");
        std::fs::create_dir_all(app.join("src/main/kotlin/p")).unwrap();
        std::fs::write(app.join("build.gradle.kts"), "").unwrap();
        let kt = app.join("src/main/kotlin/p/A.kt");
        std::fs::write(
            &kt,
            r#"package p

fun f() {
    val xs = listOf(1, 2, 3)
    val a = xs.size
    val n = maxOf(1, 2)
    val b = n.toLong()
    println("$a $b")
}
"#,
        )
        .unwrap();

        let mut idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        idx.binary = knav_binary::BinaryIndex::build(&[(stdlib, None)], None, None);
        let fid = idx.file_id_for_path(&kt).unwrap();

        for (line, col, name) in [(4u32, 15u32, "size"), (6, 14, "toLong")] {
            match resolve_at(&idx, fid, line, col) {
                Some(ResolvedTarget::BinarySymbol {
                    member_name: Some(ref m),
                    ..
                }) => assert_eq!(m, name, "wrong member at {line}:{col}"),
                other => panic!("expected binary {name} at {line}:{col}, got {other:?}"),
            }
        }
    }

    /// A binary extension whose declared receiver is its own type parameter binds the actual
    /// receiver type: `fun <A, B> A.to(that: B): Pair<A, B>` on `KeyA` is `Pair<KeyA, ...>`.
    #[test]
    fn binary_extension_receiver_binds_its_type_parameter() {
        let Some(stdlib) = cached_stdlib_jar() else {
            return;
        };
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")").unwrap();
        let app = root.join("app");
        std::fs::create_dir_all(app.join("src/main/kotlin/p")).unwrap();
        std::fs::write(app.join("build.gradle.kts"), "").unwrap();
        let kt = app.join("src/main/kotlin/p/A.kt");
        std::fs::write(
            &kt,
            r#"package p

class Item(val iconTextId: Int)
class KeyA

fun f() {
    val pc = KeyA().to(Item(1))
    println(pc)
}
"#,
        )
        .unwrap();
        let mut idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        idx.binary = knav_binary::BinaryIndex::build(&[(stdlib, None)], None, None);
        let fid = idx.file_id_for_path(&kt).unwrap();
        let ty = local_type(&idx, fid, "pc").expect("inferred type of `pc`");
        assert!(
            ty.format().starts_with("kotlin.Pair<p.KeyA"),
            "the extension receiver must bind A: {}",
            ty.format()
        );
    }

    /// #149: same-arity workspace overloads must be chosen by argument expression types,
    /// never by declaration/insertion order.
    #[test]
    fn workspace_same_arity_overloads_use_argument_types() {
        for int_first in [true, false] {
            let convs = if int_first {
                "fun conv(x: Int) = x\nfun conv(x: String) = x\n"
            } else {
                "fun conv(x: String) = x\nfun conv(x: Int) = x\n"
            };
            let src = format!(
                "package p\n{convs}fun probe() {{\n    val a = conv(1)\n    val b = conv(\"s\")\n}}\n"
            );
            let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src.as_str())]);
            let fid = idx
                .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
                .unwrap();
            for (line, expected) in [(4u32, "Int"), (5, "String")] {
                let hover = hover_at(&idx, fid, line, 14).expect("conv call");
                assert!(
                    hover.markdown.contains(&format!("x: {expected}")),
                    "int_first={int_first}: conv at line {line} must pick {expected}, got {}",
                    hover.markdown
                );
            }
        }
    }

    /// #229: calling a function-typed value must yield its return type, so member access on
    /// the call result (`f().get()`, `g(1).get()`) resolves on the returned type.
    #[test]
    fn call_result_of_function_typed_value_uses_return_type() {
        let src = r#"package p

class Box { fun get(): Int = 1 }

fun use(f: () -> Box) {
    f().get()
}

fun useVal() {
    val g: (Int) -> Box = TODO()
    g(1).get()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for nth in [1usize, 2] {
            match resolve_nth(&idx, fid, "get", nth) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).fqn, "p.Box.get", "get occurrence {nth}");
                }
                other => panic!("expected p.Box.get for occurrence {nth}, got {other:?}"),
            }
        }
    }

    /// #230: an exact-arity subclass member must not shadow an inherited overload that is the
    /// only applicable one for the argument types (`Sub.greet(String)` vs `Base.greet(Int)`).
    #[test]
    fn subclass_member_does_not_shadow_applicable_inherited_overload() {
        let src = r#"package p

open class Base {
    fun greet(x: Int) = 1
}

class Sub : Base() {
    fun greet(s: String) = 2
}

fun probe(sub: Sub) {
    sub.greet(1)
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_nth(&idx, fid, "greet", 2) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Base.greet")
            }
            other => panic!("expected p.Base.greet, got {other:?}"),
        }
    }

    /// #231: an overload that needs no default arguments is more specific than one that does,
    /// so `set("a")` binds `set(k: String)` instead of declaration order.
    #[test]
    fn exact_arity_overload_beats_default_argument_overload() {
        let src = r#"package p

class D {
    fun set(k: String, v: Int = 0) = 0
    fun set(k: String) = 1
}

fun greetTie(name: String, punctuation: String = "!") = 0
fun greetTie(name: String) = 1

fun probe(d: D) {
    d.set("a")
    greetTie("hi")
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for name in ["set", "greetTie"] {
            match resolve_nth(&idx, fid, name, 2) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                    idx.decl(did).params.len(),
                    1,
                    "{name} must bind the no-default overload, got {}",
                    idx.decl(did).fqn
                ),
                other => panic!("expected workspace {name} overload, got {other:?}"),
            }
        }
    }

    /// #239: an applicable overload that fills a parameter from its default must beat an
    /// inapplicable no-default overload. Kotlin only prefers "no defaults" among applicable
    /// candidates.
    #[test]
    fn applicable_default_overload_beats_inapplicable_exact_overload() {
        let src = r#"package p

class C {
    fun f(x: String) {}
    fun f(x: Int, y: Int = 0) {}
}

fun g(c: C) {
    c.f(1)
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_nth(&idx, fid, "f", 2) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(
                    idx.decl(did)
                        .params
                        .first()
                        .and_then(|p| p.type_ref.as_deref()),
                    Some("Int"),
                    "c.f(1) must bind f(x: Int, y: Int = 0), got {}",
                    idx.decl(did).fqn
                );
            }
            other => panic!("expected workspace f overload, got {other:?}"),
        }
    }

    /// #241: argument hints must survive enclosing-class member lookup and `super.member`.
    #[test]
    fn argument_hints_reach_enclosing_class_and_super_member_lookup() {
        let src = r#"package p

open class B {
    fun f(x: Int) {}
    fun f(x: String) {}
}

class C : B() {
    fun f(x: Int) {}
    fun f(x: String) {}
    fun g() {
        f("s")
        super.f("s")
    }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for (nth, owner) in [(4usize, "p.C.f"), (5, "p.B.f")] {
            match resolve_nth(&idx, fid, "f", nth) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).fqn, owner, "occurrence {nth}");
                    assert_eq!(
                        idx.decl(did)
                            .params
                            .first()
                            .and_then(|p| p.type_ref.as_deref()),
                        Some("String"),
                        "occurrence {nth} must bind the String overload"
                    );
                }
                other => panic!("expected {owner} for occurrence {nth}, got {other:?}"),
            }
        }
    }

    /// #240: Java call sites must produce argument-type hints so same-arity overloads bind by
    /// argument types instead of declaration order.
    #[test]
    fn java_call_sites_produce_argument_type_hints() {
        let src = r#"package p;

class Sink {
    void put(String key, String value) {}
    void put(String key, int value) {}
    void call() { put("k", 1); }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/java/p/Sink.java", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/Sink.java"))
            .unwrap();
        match resolve_nth(&idx, fid, "put", 2) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                idx.decl(did)
                    .params
                    .get(1)
                    .and_then(|p| p.type_ref.as_deref()),
                Some("int"),
                "put(\"k\", 1) must bind put(String, int), got {}",
                idx.decl(did).fqn
            ),
            other => panic!("expected workspace put overload, got {other:?}"),
        }
    }

    /// #237: explicit call-site type arguments (`viewModel<Vm>()`, `makeList<Item>()`) bind
    /// the callee's type parameters so member access on the result resolves.
    #[test]
    fn explicit_call_site_type_arguments_bind_result_type() {
        let src = r#"package p

class Vm { fun load() {} }
class Item { fun title(): String = "" }

fun <T> viewModel(): T = TODO()
fun <T> makeList(): List<T> = TODO()

fun use() {
    val vm = viewModel<Vm>()
    vm.load()
    val xs = makeList<Item>()
    xs.first().title()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for (needle, expected) in [("load()", "p.Vm.load"), ("title()", "p.Item.title")] {
            let (line, col) = line_col_of(src, needle, 0);
            resolve_ws_strict(&idx, fid, line, col, expected);
        }
        for (needle, ty) in [("vm.load", "Vm"), ("xs.first", "List<Item>")] {
            let (line, col) = line_col_of(src, needle, 0);
            let h = hover_at(&idx, fid, line, col).unwrap_or_else(|| panic!("no hover at {needle}"));
            assert!(
                h.markdown.contains(ty),
                "{needle} hover must mention {ty}: {}",
                h.markdown
            );
        }
    }

    /// #235: a lambda parameter type comes from the callee's declared function type with the
    /// callee's type parameters substituted from the receiver and argument hints, not from a
    /// hardcoded stdlib name list.
    #[test]
    fn generic_lambda_param_types_are_substituted() {
        let src = r#"package p

class Item { fun title(): String = "" }

class Box<T> {
    fun <R> fold(initial: R, op: (acc: R, item: T) -> Unit) {}
}

fun use(b: Box<Item>) {
    b.fold(Item()) { acc, item ->
        acc.title()
        item.title()
    }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for nth in [0usize, 1] {
            match resolve_nth(&idx, fid, "title", nth) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).fqn, "p.Item.title", "title occurrence {nth}")
                }
                other => panic!("expected p.Item.title for occurrence {nth}, got {other:?}"),
            }
        }
    }

    /// #235 perf follow-up: resolving inside nested lambdas whose member-call receiver cannot be
    /// inferred must not re-enter inference while resolving the synthetic callee. That path used
    /// to fan out exponentially (minutes for a single occurrence on NowInAndroid).
    #[test]
    fn unresolved_member_lambda_receiver_does_not_explode() {
        let src = r#"package p
class Dsl
class Prefs
fun Prefs.updateData(block: (Mystery) -> Unit) {}
private fun Dsl.updateShouldHideOnboardingIfNecessary() {}
fun setShouldHideOnboarding(p: Prefs) {
    p.updateData {
        it.copy {
            updateShouldHideOnboardingIfNecessary()
        }
    }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let start = std::time::Instant::now();
        for name in ["copy", "updateShouldHideOnboardingIfNecessary"] {
            for nth in 0..4 {
                let _ = resolve_nth(&idx, fid, name, nth);
            }
        }
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "nested lambda resolution took {:?}; the member-lambda prune is missing",
            start.elapsed()
        );
    }

    /// #232: argument-type hints must cover navigation expressions (`h.name`) and call results
    /// (`nameOf()`), not just literals, locals and constructors.
    #[test]
    fn argument_hints_cover_navigation_and_call_results() {
        let src = r#"package p

class Holder { val name: String = "" }

fun take(v: Int) = 0
fun take(v: String) = 1

fun nameOf(): String = ""

fun probe(h: Holder) {
    take(h.name)
    take(nameOf())
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for nth in [2usize, 3] {
            match resolve_nth(&idx, fid, "take", nth) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                    idx.decl(did)
                        .params
                        .first()
                        .and_then(|p| p.type_ref.as_deref()),
                    Some("String"),
                    "take occurrence {nth} must bind take(v: String), got {}",
                    idx.decl(did).fqn
                ),
                other => panic!("expected workspace take overload, got {other:?}"),
            }
        }
    }

    /// #233: argument-type applicability must outrank module distance when ranking extensions,
    /// otherwise a nearer but type-inapplicable extension wins.
    #[test]
    fn extension_ranking_prefers_argument_type_over_module_distance() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":app", ":ui-common", ":ui-widgets")"#,
        )
        .unwrap();
        for m in ["app", "ui-common", "ui-widgets"] {
            std::fs::create_dir_all(root.join(m).join("src/main/kotlin/ui")).unwrap();
            std::fs::write(root.join(m).join("build.gradle.kts"), "").unwrap();
        }
        std::fs::write(
            root.join("app/build.gradle.kts"),
            "dependencies { implementation(project(\":ui-common\")) }",
        )
        .unwrap();
        std::fs::write(
            root.join("ui-common/build.gradle.kts"),
            "dependencies { api(project(\":ui-widgets\")) }",
        )
        .unwrap();
        std::fs::write(
            root.join("ui-common/src/main/kotlin/ui/Common.kt"),
            "package ui\n\nopen class Ctx\nfun Ctx.toast(message: String) {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("ui-widgets/src/main/kotlin/ui/Widgets.kt"),
            "package ui\n\nfun Ctx.toast(resId: Int) {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/kotlin/ui/App.kt"),
            "package ui\n\nimport ui.*\n\nfun show(ctx: Ctx) {\n    ctx.toast(1)\n}\n",
        )
        .unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx
            .file_id_for_path(&root.join("app/src/main/kotlin/ui/App.kt"))
            .unwrap();
        match resolve_nth(&idx, fid, "toast", 0) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                idx.decl(did)
                    .params
                    .first()
                    .and_then(|p| p.type_ref.as_deref()),
                Some("Int"),
                "Int argument must pick toast(resId: Int), got {}",
                idx.decl(did).fqn
            ),
            other => panic!("expected toast extension, got {other:?}"),
        }
    }

    /// #149: same-arity binary facade overloads (`maxOf(1L, 2L)`) and member overloads
    /// (`String.substring(1)`) must be chosen by argument expression types.
    #[test]
    fn binary_same_arity_overloads_use_argument_types() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

fun probe() {
    val a = maxOf(1L, 2L)
    val s: p.Str = TODO()
    val b = s.substring(1)
}
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class(
                    "kotlin.comparisons.ComparisonsKt",
                    BinaryClassKind::FileFacade,
                    vec![
                        mk_binary_member(
                            "maxOf",
                            true,
                            None,
                            &[("a", "kotlin.Double"), ("b", "kotlin.Double")],
                            &[false, false],
                            "kotlin.Double",
                        ),
                        mk_binary_member(
                            "maxOf",
                            true,
                            None,
                            &[("a", "kotlin.Long"), ("b", "kotlin.Long")],
                            &[false, false],
                            "kotlin.Long",
                        ),
                        mk_binary_member(
                            "maxOf",
                            true,
                            None,
                            &[("a", "kotlin.Int"), ("b", "kotlin.Int")],
                            &[false, false],
                            "kotlin.Int",
                        ),
                    ],
                ),
                mk_binary_class(
                    "p.Str",
                    BinaryClassKind::Class,
                    vec![
                        mk_binary_member(
                            "substring",
                            true,
                            None,
                            &[("range", "kotlin.ranges.IntRange")],
                            &[false],
                            "kotlin.String",
                        ),
                        mk_binary_member(
                            "substring",
                            true,
                            None,
                            &[("startIndex", "kotlin.Int")],
                            &[false],
                            "kotlin.String",
                        ),
                    ],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let max_hover = hover_at(&idx, fid, 3, 14).expect("maxOf call");
        assert!(
            max_hover.markdown.contains("Long"),
            "maxOf(1L, 2L) must pick the Long overload, got {}",
            max_hover.markdown
        );
        let sub_target = resolve_at(&idx, fid, 5, 16);
        let sub_hover =
            hover_at(&idx, fid, 5, 16).unwrap_or_else(|| panic!("substring call: {sub_target:?}"));
        assert!(
            sub_hover.markdown.contains("startIndex"),
            "substring(1) must pick startIndex: Int, got {}",
            sub_hover.markdown
        );
    }

    /// #149 follow-up: named arguments must bind hints to parameters BY NAME, not by call
    /// order, otherwise `g(y = "s", x = 1)` picks the overload whose positional types happen
    /// to line up with the call order.
    #[test]
    fn named_argument_hints_bind_to_parameter_names() {
        let src = r#"package p

fun g(x: Int, y: String): String = y
fun g(x: String, y: Int): Int = y

fun probe() {
    val a = g(y = "s", x = 1)
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_at(&idx, fid, 6, 12) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                let d = idx.decl(did);
                assert_eq!(
                    d.params.first().and_then(|p| p.type_ref.as_deref()),
                    Some("Int"),
                    "named args must select g(x: Int, y: String), got {}",
                    d.fqn
                );
            }
            other => panic!("expected workspace g overload, got {other:?}"),
        }
    }

    /// #149 follow-up: a subtype argument is compatible with a supertype parameter, so a
    /// specific `Base` overload must beat a generic `Any` one instead of being scored as a
    /// definite mismatch.
    #[test]
    fn subtype_argument_is_compatible_with_supertype_parameter() {
        let src = r#"package p

interface Base
class Sub : Base

fun pick(x: Any): String = "any"
fun pick(x: Base): Int = 1

fun probe() {
    val a = pick(Sub())
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_at(&idx, fid, 9, 12) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                let d = idx.decl(did);
                assert_eq!(
                    d.params.first().and_then(|p| p.type_ref.as_deref()),
                    Some("Base"),
                    "Sub() must prefer pick(x: Base) over pick(x: Any), got {}",
                    d.fqn
                );
            }
            other => panic!("expected workspace pick overload, got {other:?}"),
        }
    }

    /// #149 follow-up: `class Leaf<T> : Root<List<T>>` must recover `List<T>` (not the bare
    /// `List` head) as Root's type argument, so inherited generic returns still unwrap.
    #[test]
    fn nested_generic_supertype_argument_keeps_inner_type() {
        let src = r#"package p

interface Root<R> { fun rootGet(): R }
class Marker { fun markerOnly(): Marker = this }
class Leaf<T> : Root<List<T>> where T : Any
fun useLeaf(l: Leaf<Marker>): Marker = l.rootGet().first().markerOnly()
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "markerOnly")
            .nth(1)
            .cloned()
            .expect("markerOnly call");
        match resolve_occurrence_with_mode(&idx, fid, &occ, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Marker.markerOnly")
            }
            other => panic!("nested supertype argument was truncated, got {other:?}"),
        }
    }

    /// #176: Kotlin default imports (`kotlin.sequences`, `kotlin.comparisons`,
    /// `kotlin.ranges`, ...) must resolve identically in Strict and Lenient modes.
    #[test]
    fn strict_and_lenient_agree_on_kotlin_default_imports() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

fun f(): Sequence<Int> = sequenceOf(1, 2)
fun g(xs: List<Int>) = xs.sortedWith(compareBy { it })
fun h(r: IntRange) = r
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class(
                    "kotlin.sequences.Sequence",
                    BinaryClassKind::Interface,
                    Vec::new(),
                ),
                mk_binary_class(
                    "kotlin.ranges.IntRange",
                    BinaryClassKind::Class,
                    Vec::new(),
                ),
                mk_binary_class(
                    "kotlin.sequences.SequencesKt",
                    BinaryClassKind::FileFacade,
                    vec![mk_binary_member(
                        "sequenceOf",
                        false,
                        None,
                        &[("elements", "kotlin.Array<out T>")],
                        &[true],
                        "Sequence<T>",
                    )],
                ),
                mk_binary_class(
                    "kotlin.comparisons.ComparisonsKt",
                    BinaryClassKind::FileFacade,
                    vec![mk_binary_member(
                        "compareBy",
                        false,
                        None,
                        &[("selector", "kotlin.Function1<T, K>")],
                        &[false],
                        "Comparator<T>",
                    )],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for name in ["Sequence", "sequenceOf", "compareBy", "IntRange"] {
            let occ = idx
                .file(fid)
                .summary
                .occurrences
                .iter()
                .find(|o| o.name == name)
                .unwrap_or_else(|| panic!("missing occurrence {name}"));
            let strict = resolve_occurrence_with_mode(&idx, fid, occ, ResolveMode::Strict);
            let lenient = resolve_occurrence_with_mode(&idx, fid, occ, ResolveMode::Lenient);
            assert!(lenient.is_some(), "{name} must resolve in Lenient mode");
            assert_eq!(
                format!("{strict:?}"),
                format!("{lenient:?}"),
                "{name}: Strict and Lenient must agree"
            );
        }
    }

    fn resolve_ws(
        idx: &WorkspaceIndex,
        fid: knav_index::FileId,
        line: u32,
        col: u32,
        expected: &str,
    ) {
        match resolve_at(idx, fid, line, col) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, expected, "wrong target at {line}:{col}")
            }
            other => panic!("expected {expected} at {line}:{col}, got {other:?}"),
        }
    }

    /// Like [`resolve_ws`] but in Strict mode (the mode used by references / rename), so a
    /// Lenient-only name fallback can never make a scoping test pass spuriously.
    fn resolve_ws_strict(
        idx: &WorkspaceIndex,
        fid: knav_index::FileId,
        line: u32,
        col: u32,
        expected: &str,
    ) {
        match resolve_at_with_mode(idx, fid, line, col, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, expected, "wrong target at {line}:{col}")
            }
            other => panic!("expected {expected} at {line}:{col}, got {other:?}"),
        }
    }

    /// #49 / #104: `apply`, `run` and `with` introduce workspace receivers as implicit dispatch
    /// scopes, for both regular members and member extensions.
    #[test]
    fn apply_run_with_workspace_receivers_are_dispatch_scopes() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Host {
    fun member(): Int = 1
}
fun Host.extMember(): Int = 2

fun use(h: Host) {
    h.apply {
        member()
        extMember()
    }
    h.run {
        member()
    }
    with(h) {
        member()
        extMember()
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws(&idx, fid, 9, 8, "p.Host.member");
        resolve_ws(&idx, fid, 10, 8, "p.extMember");
        resolve_ws(&idx, fid, 13, 8, "p.Host.member");
        resolve_ws(&idx, fid, 16, 8, "p.Host.member");
        resolve_ws(&idx, fid, 17, 8, "p.extMember");
    }

    /// #171: `this` inside a receiver lambda must be the innermost lambda receiver, so
    /// `this.member()` resolves exactly like the unqualified `member()`.
    #[test]
    fn this_in_receiver_lambda_resolves_to_lambda_receiver() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Host {
    fun member(): Int = 1
}
fun Host.extMember(): Int = 2

fun use(h: Host) {
    h.apply {
        member()
        this.member()
        this.extMember()
    }
    with(h) {
        this.member()
    }
}

class A { fun member(): Int = 1 }
class Outer {
    fun member(): Int = 2
    fun use(a: A) {
        a.apply { this.member() }
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws_strict(&idx, fid, 10, 13, "p.Host.member");
        resolve_ws_strict(&idx, fid, 11, 13, "p.extMember");
        resolve_ws_strict(&idx, fid, 14, 13, "p.Host.member");
        // The lambda receiver (`A`) shadows the enclosing class (`Outer`) for `this`.
        resolve_ws_strict(&idx, fid, 22, 23, "p.A.member");
    }

    /// #172: a lambda argument must use the parameter it is actually bound to (named or
    /// positional), not the callee's last parameter.
    #[test]
    fn lambda_argument_scope_uses_bound_parameter_not_last() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class A { fun a(): Int = 1 }
class B { fun b(): Int = 2 }

fun both(first: A.() -> Unit, second: B.() -> Unit) {}

fun use() {
    both(first = { a() })
    both(second = { b() })
    both({ a() }, { b() })
}

fun take(first: (A) -> Unit, second: (Int) -> Unit) {}
fun use2() {
    take(first = { x -> x.a() }, second = { n -> })
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws_strict(&idx, fid, 8, 19, "p.A.a");
        resolve_ws_strict(&idx, fid, 9, 20, "p.B.b");
        resolve_ws_strict(&idx, fid, 10, 11, "p.A.a");
        resolve_ws_strict(&idx, fid, 10, 20, "p.B.b");
        resolve_ws_strict(&idx, fid, 15, 26, "p.A.a");
    }

    /// Follow-up to #175: a trailing receiver lambda of a workspace function must keep the
    /// callee's last parameter as its receiver, normalized in the declaration's scope. The
    /// caller imports only `buildMarkdown`, never `Document`, so normalizing the receiver at
    /// the call site loses it (`MarkdownDSL.buildMarkdown { text(...) }` in catchup).
    #[test]
    fn trailing_receiver_lambda_of_workspace_function_is_dispatch_scope() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/dsl/Dsl.kt",
                r#"package p.dsl

class Document {
    fun text(t: String) {}
    fun newline(count: Int = 1) {}
    fun h4(text: String) {}
    fun codeBlock(text: String, language: String = "") {}
    fun link(url: String, text: String) {}
}
inline fun buildMarkdown(init: Document.() -> Unit): String {
    val d = Document()
    d.init()
    return ""
}
"#,
            ),
            (
                "app/src/main/kotlin/p/ui/Use.kt",
                r#"package p.ui

import p.dsl.buildMarkdown

fun use() {
    buildMarkdown {
        text("x")
        newline(2)
        h4("d")
        codeBlock("c")
        link("u", "t")
    }
}
"#,
            ),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/ui/Use.kt"))
            .unwrap();
        resolve_ws_strict(&idx, fid, 6, 8, "p.dsl.Document.text");
        resolve_ws_strict(&idx, fid, 7, 8, "p.dsl.Document.newline");
        resolve_ws_strict(&idx, fid, 8, 8, "p.dsl.Document.h4");
        resolve_ws_strict(&idx, fid, 9, 8, "p.dsl.Document.codeBlock");
        resolve_ws_strict(&idx, fid, 10, 8, "p.dsl.Document.link");
    }

    /// #175: a lambda receiver declared in the function type of a parameter or property is a
    /// dispatch scope even when the callee is not a workspace function declaration.
    #[test]
    fn declared_receiver_function_type_is_dispatch_scope() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Scope { fun member(): Int = 1 }

fun runBlock(block: Scope.() -> Unit) {
    block { member() }
}

fun declare() {
    val content: Scope.() -> Unit = { member() }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws_strict(&idx, fid, 5, 12, "p.Scope.member");
        resolve_ws_strict(&idx, fid, 9, 38, "p.Scope.member");
    }

    /// Regression: the `with(x)` dispatch receiver must come from `x`, not from the last
    /// occurrence before the cursor. `val x = o` inside the lambda used to hijack the receiver
    /// and make `member()` resolve to `Other.member` (which also corrupted rename).
    #[test]
    fn with_receiver_is_not_hijacked_by_lambda_body_statements() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Host {
    fun member(): Int = 1
}
class Other {
    fun member(): Int = 2
}
fun use(h: Host, o: Other) {
    with(h) {
        val x = o
        member()
    }
    with(o) {
        val y = h
        member()
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws(&idx, fid, 11, 8, "p.Host.member");
        resolve_ws(&idx, fid, 15, 8, "p.Other.member");
    }

    /// Reading on-disk text while slicing with in-memory spans must never panic on a
    /// non-ASCII boundary after an unsaved edit (nor return garbage).
    #[test]
    fn code_actions_tolerate_stale_disk_text_with_non_ascii() {
        let src = "package p\ninterface Greeter {\n    fun hi(): String\n}\nclass Impl : Greeter\n// é\n";
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let path = tmp.path().join("app/src/main/kotlin/p/A.kt");
        let fid = idx.file_id_for_path(&path).unwrap();
        let impl_did = (0..idx.file(fid).summary.decls.len())
            .map(|i| knav_index::DeclId { file: fid, idx: i as u32 })
            .find(|d| idx.decl(*d).name == "Impl")
            .unwrap();
        // Insert ASCII bytes inside the declaration so its in-memory end span walks into the
        // on-disk `é` (two bytes) one byte at a time.
        for k in 1..=6 {
            let edited = src.replace("class Impl : Greeter", &format!("class Impl{} : Greeter", " ".repeat(k)));
            idx.update_file(&path, &edited).unwrap();
            let mut cache = rustc_hash::FxHashMap::default();
            let _ = crate::code_actions::supertype_exprs_with_args(&idx, impl_did, &mut cache);
            let _ = crate::code_actions::code_actions_at(&idx, fid, &edited, 4, 10);
        }
    }

    /// On-disk text sliced with in-memory spans must never panic when an unsaved edit shifts
    /// offsets across a multi-byte character.
    #[test]
    fn stale_buffer_with_non_ascii_does_not_panic_during_resolution() {
        let src = "package p\nclass Lit { fun name(): Int = 1 }\nfun use() { val é = 1; true.name(); \"x\".name() }\n";
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let path = tmp.path().join("app/src/main/kotlin/p/A.kt");
        let fid = idx.file_id_for_path(&path).unwrap();
        for k in 1..=10 {
            for edited in [
                // Shift every later span left by deleting ASCII bytes before it.
                src.replace("package p\n", &format!("package {}\n", "p".repeat(1))),
                src.replace("class Lit ", &format!("class L{}it ", "x".repeat(k))),
                src.replace("val é", &format!("v{}al é", "x".repeat(k))),
                // Shift right by inserting ASCII bytes.
                src.replace("fun use()", &format!("fun use{}()", " ".repeat(k))),
            ] {
                idx.update_file(&path, &edited).unwrap();
                let occs: Vec<_> = idx.file(fid).summary.occurrences.clone();
                for occ in &occs {
                    let _ = resolve_occurrence(&idx, fid, occ);
                }
            }
        }
    }

    /// A nested declaration's @JvmName must not be attributed to the enclosing property.
    #[test]
    fn jvm_name_annotations_are_attributed_to_their_owner() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Holder {
    val outer: Any = object {
        @get:JvmName("getInner")
        val inner: Int = 1
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let names = |target: &str| -> Vec<String> {
            let did = (0..idx.file(fid).summary.decls.len())
                .map(|i| knav_index::DeclId { file: fid, idx: i as u32 })
                .find(|d| idx.decl(*d).name == target)
                .unwrap_or_else(|| panic!("missing {target}"));
            crate::resolve::property_jvm_names(&idx, did)
        };
        assert!(names("outer").is_empty(), "outer: {:?}", names("outer"));
        assert_eq!(names("inner"), vec!["getInner".to_string()]);
    }

    /// `this(prop = ...)` in a secondary constructor must unify with the primary-ctor property.
    #[test]
    fn secondary_ctor_delegation_named_arg_unifies_with_ctor_property() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            "package p\n\nclass C(var displayIndex: Int) {\n    constructor(s: String) : this(displayIndex = s.length)\n    fun read(): Int = displayIndex\n}\n",
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for mode in [ResolveMode::Lenient, ResolveMode::Strict] {
            match resolve_at_with_mode(&idx, fid, 3, 34, mode) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).fqn, "p.C.displayIndex", "{mode:?}")
                }
                other => panic!("{mode:?}: {other:?}"),
            }
        }
    }

    /// The `with(x)` receiver is the argument EXPRESSION, not its last identifier:
    /// `with(make(o))` dispatches on `make`'s return type.
    #[test]
    fn with_receiver_uses_the_whole_argument_expression() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Host {
    fun alpha(): Int = 1
}
class Other {
    fun alpha(): Int = 2
}
fun make(x: Other): Host = Host()
fun use(o: Other) {
    with(make(o)) {
        alpha()
    }
    with(o) {
        alpha()
    }
    with((make(o))) {
        alpha()
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws(&idx, fid, 11, 8, "p.Host.alpha");
        resolve_ws(&idx, fid, 14, 8, "p.Other.alpha");
        resolve_ws(&idx, fid, 17, 8, "p.Host.alpha");
    }

    /// The Strict unknown-receiver guard must not reject an arity-unambiguous extension.
    #[test]
    fn strict_unknown_receiver_keeps_arity_unambiguous_extension() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

fun <T> T.tag(): Int = 1
fun String.tag(x: Int): Int = x

fun use(v: Opaque) {
    v.tag()
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_at_with_mode(&idx, fid, 6, 6, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                let recv = idx.decl(did).receiver_type.clone().unwrap_or_default();
                assert!(
                    recv.contains('T'),
                    "expected the 0-arg generic extension, got receiver {recv}"
                );
            }
            other => panic!("expected a workspace decl, got {other:?}"),
        }
    }

    /// #65: a user-defined receiver-lambda parameter is a dispatch scope and wins over an outer
    /// receiver with a same-named member.
    #[test]
    fn user_defined_receiver_lambda_is_dispatch_scope() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Builder {
    fun logging(block: () -> Unit) {}
    fun rules(block: () -> Unit) {}
    fun config(block: () -> Unit) {}
}

fun build(init: Builder.() -> Unit): Unit = Builder().apply(init)

class Outer {
    fun config() {}
    fun use() {
        build {
            logging { }
            rules { }
            config { }
        }
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws(&idx, fid, 14, 12, "p.Builder.logging");
        resolve_ws(&idx, fid, 15, 12, "p.Builder.rules");
        resolve_ws(&idx, fid, 16, 12, "p.Builder.config");
    }

    /// #484: three nested custom DSL builders resolve each level against the receivers of the
    /// enclosing builders (outermost-first), and the innermost applicable member wins.
    #[test]
    fn three_level_nested_custom_dsl_scopes_resolve_innermost() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class OuterScope {
    fun mid(block: MidScope.() -> Unit) {}
    fun helper() {}
}
class MidScope {
    fun inner(block: InnerScope.() -> Unit) {}
    fun helper() {}
}
class InnerScope {
    fun helper() {}
}
fun outer(block: OuterScope.() -> Unit) {}
fun use() {
    outer {
        mid {
            inner {
                helper()
            }
        }
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws_strict(&idx, fid, 18, 16, "p.InnerScope.helper");
    }

    /// #484: a generic receiver-lambda parameter is substituted from the enclosing receiver
    /// (`MyScope<String>.section(block: SubScope<T>.() -> Unit)` binds `T = String`).
    #[test]
    fn nested_generic_dsl_scope_substitutes_outer_receiver_argument() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class SubScope<T> {
    fun value(): T = TODO()
}

class MyScope<T> {
    fun section(block: SubScope<T>.() -> Unit) {}
}

fun use(scope: MyScope<String>) {
    scope.apply {
        section {
            value()
        }
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "value" && o.kind != knav_syntax::OccKind::DeclName)
            .expect("value occurrence");
        assert!(
            resolve_occurrence_with_mode(&idx, fid, occ, ResolveMode::Strict).is_some(),
            "SubScope.value must resolve inside the nested generic DSL"
        );
        let receivers = crate::resolve::enclosing_lambda_receiver_types(
            &idx,
            fid,
            occ.enclosing_decl,
            Some(occ.span.start_byte),
            ResolveMode::Strict,
        );
        assert!(
            receivers.iter().any(|t| t.format().contains("SubScope<String>")),
            "expected SubScope<String> receiver, got {receivers:?}"
        );
    }

    /// #485: an expression-bodied function is evaluated in its own scope, not inside a
    /// trailing lambda whose parameter shadows a root of the initializer chain.
    #[test]
    fn expression_body_function_uses_own_scope_not_trailing_lambda_param() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Repo {
    fun load(): Loaded = Loaded()
}
class Loaded {
    fun map(block: (Int) -> Int): String = ""
}
class Host {
    val repository: Repo = Repo()
    fun compute() = repository.load().map { repository -> repository }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let did = idx
            .file(fid)
            .summary
            .decls
            .iter()
            .position(|d| d.name == "compute")
            .map(|i| knav_index::DeclId {
                file: fid,
                idx: i as u32,
            })
            .expect("compute");
        assert_eq!(
            crate::resolve::infer_decl_type(&idx, did, 0).map(|t| t.format()),
            Some("kotlin.String".to_string())
        );
    }

    /// #485: a generic factory at the root of a multi-step chain binds its type parameters from
    /// the call arguments before the chain continues (`make(Item()).value.title`).
    #[test]
    fn multi_step_chain_refines_root_generic_call() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Item {
    val title: String = ""
}
class Box<T>(val value: T)
fun <T> make(v: T): Box<T> = Box(v)
fun use() {
    val x = make(Item()).value.title
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "title" && o.kind != knav_syntax::OccKind::DeclName)
            .expect("title occurrence");
        match resolve_occurrence_with_mode(&idx, fid, occ, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Item.title")
            }
            other => panic!("expected p.Item.title, got {other:?}"),
        }
    }

    /// #485: a lambda argument's inferred return type binds the callee's type parameter, so the
    /// rest of the chain sees `List<Item>` instead of `List<T>` (`build { Item() }.first().title`).
    #[test]
    fn lambda_return_hint_refines_generic_call_in_chain() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Item {
    val title: String = ""
}
fun <T> build(block: () -> T): List<T> = listOf(block())
fun use() {
    val x = build { Item() }.first().title
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "title" && o.kind != knav_syntax::OccKind::DeclName)
            .expect("title occurrence");
        match resolve_occurrence_with_mode(&idx, fid, occ, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Item.title")
            }
            other => panic!("expected p.Item.title, got {other:?}"),
        }
    }

    /// #485: destructuring a binary `Pair`-like value reads `component{N}()` from bytecode and
    /// substitutes the receiver's type arguments.
    #[test]
    fn destructured_binary_component_resolves() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Item { val title: String = "" }
fun use(pair: kotlin.Pair<Item, Int>) {
    val (a, b) = pair
    a.title
}
"#,
        )]);
        let mut pair = mk_binary_class("kotlin.Pair", BinaryClassKind::Class, vec![
            mk_binary_member("component1", true, None, &[], &[], "A"),
            mk_binary_member("component2", true, None, &[], &[], "B"),
        ]);
        pair.type_params = vec!["A".to_string(), "B".to_string()];
        add_binary_classes(&mut idx, vec![pair]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws_strict(&idx, fid, 5, 6, "p.Item.title");
    }

    /// #486: a lambda passed where a workspace `fun interface` is expected gets the SAM
    /// method's parameter types.
    #[test]
    fn workspace_fun_interface_sam_lambda_param_is_typed() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class View { fun touch() {} }
fun interface OnClick { fun onClick(v: View) }
fun setListener(l: OnClick) {}
fun use() {
    setListener { v ->
        v.touch()
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws_strict(&idx, fid, 7, 10, "p.View.touch");
    }

    /// #486: a lambda passed to a binary Java SAM interface gets the SAM method's parameter
    /// types (`Consumer.consume(Item)`).
    #[test]
    fn binary_java_sam_lambda_param_is_typed() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Item { val title: String = "" }
fun setConsumer(c: Consumer) {}
fun use() {
    setConsumer { item ->
        item.title
    }
}
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "p.Consumer",
                BinaryClassKind::Interface,
                vec![mk_binary_member(
                    "consume",
                    true,
                    None,
                    &[("item", "p.Item")],
                    &[false],
                    "Unit",
                )],
            )],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws_strict(&idx, fid, 6, 13, "p.Item.title");
    }

    /// #486: a Java `import static p.UtilKt.*;` resolves Kotlin top-level members of the
    /// `UtilKt` file facade.
    #[test]
    fn java_wildcard_static_facade_import_resolves_kotlin_top_level() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/Util.kt",
                "package p\n\nfun helper() {}\n",
            ),
            (
                "app/src/main/java/q/Use.java",
                r#"package q;

import static p.UtilKt.*;

public class Use {
    void use() {
        helper();
    }
}
"#,
            ),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/q/Use.java"))
            .unwrap();
        resolve_ws_strict(&idx, fid, 6, 8, "p.helper");
    }

    /// #486: a Java caller sees exactly the JVM overloads that exist: `@JvmOverloads`
    /// generates one per trailing default, while a plain Kotlin function has only the full
    /// parameter list.
    #[test]
    fn java_signature_help_lists_only_real_jvm_overloads() {
        let kotlin = "package p\n\n@JvmOverloads\nfun foo(a: Int = 1, b: Int = 2) {}\n\nfun bar(a: Int = 1, b: Int = 2) {}\n";
        let java = "package q;\n\nimport static p.UtilKt.*;\n\npublic class Use {\n    void use() {\n        foo(\n    }\n}\n";
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/p/Util.kt", kotlin),
            ("app/src/main/java/q/Use.java", java),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/q/Use.java"))
            .unwrap();
        let foo = signature_help_at(&idx, fid, java, 6, 12).expect("foo signature help");
        let mut foo_lens: Vec<usize> = foo.signatures.iter().map(|s| s.parameters.len()).collect();
        foo_lens.sort_unstable();
        assert_eq!(foo_lens, vec![0, 1, 2], "@JvmOverloads overloads: {:?}", foo.signatures);
        assert!(
            foo.signatures.iter().all(|s| !s.label.contains("= ...")),
            "Java cannot omit defaults: {:?}",
            foo.signatures
        );

        let bar_src = java.replace("foo(", "bar(");
        let bar = signature_help_at(&idx, fid, &bar_src, 6, 12).expect("bar signature help");
        assert_eq!(
            bar.signatures.len(),
            1,
            "without @JvmOverloads Java only sees the full signature: {:?}",
            bar.signatures
        );
        assert_eq!(bar.signatures[0].parameters.len(), 2);
    }

    /// #50: context parameters and legacy context receivers are implicit dispatch scopes.
    #[test]
    fn context_parameters_and_legacy_context_receivers_are_dispatch_scopes() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Ctx {
    fun hi(): Int = 1
}

context(c: Ctx)
fun newContextParams() {
    hi()
}

context(Ctx)
fun legacyContextReceivers() {
    hi()
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws(&idx, fid, 8, 4, "p.Ctx.hi");
        resolve_ws(&idx, fid, 13, 4, "p.Ctx.hi");
    }

    /// #502: a binary `context(Logger) fun log()` is callable from `with(logger) { }` /
    /// `logger.run { }`, and the matching context overload wins over an unrelated one.
    #[test]
    fn binary_context_receiver_member_resolves_from_dispatch_scope() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

fun use(logger: Logger) {
    with(logger) {
        log()
    }
    logger.run {
        log()
    }
}
"#,
        )]);
        let ctx_member = |ctx: &str| {
            let mut m = mk_binary_member("log", true, None, &[], &[], "kotlin.Unit");
            m.context_receiver_types =
                vec![std::sync::Arc::<str>::from(ctx)].into_boxed_slice();
            m
        };
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class("p.Logger", BinaryClassKind::Class, Vec::new()),
                mk_binary_class("p.Other", BinaryClassKind::Class, Vec::new()),
                mk_binary_class(
                    "p.LogKt",
                    BinaryClassKind::FileFacade,
                    // The unrelated context overload is first: name/arity alone would pick it.
                    vec![ctx_member("p.Other"), ctx_member("p.Logger")],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for (line, col) in [(4, 8), (7, 8)] {
            match resolve_at_with_mode(&idx, fid, line, col, ResolveMode::Strict) {
                Some(ResolvedTarget::BinarySymbol {
                    fqn,
                    member_name,
                    member_index,
                }) => {
                    assert_eq!(fqn, "p.LogKt");
                    assert_eq!(member_name.as_deref(), Some("log"));
                    let member = &idx.binary.classes
                        [idx.binary.by_fqn["p.LogKt"] as usize]
                        .members[member_index.unwrap() as usize];
                    assert_eq!(
                        member.context_receiver_types[0].as_ref(),
                        "p.Logger",
                        "wrong context overload at {line}:{col}"
                    );
                }
                other => panic!("expected p.LogKt.log at {line}:{col}, got {other:?}"),
            }
        }
    }

    /// #546: EVERY context receiver of a binary function must be in scope, not just one.
    /// `context(Logger, Db) fun save()` is not callable from `with(logger) { }` alone, and is
    /// callable once both receivers are in scope.
    #[test]
    fn binary_context_receiver_requires_every_context_in_scope() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

fun use(logger: Logger, db: Db) {
    with(logger) {
        save(1)
    }
    with(logger) {
        with(db) {
            save(1)
        }
    }
}
"#,
        )]);
        let mut m = mk_binary_member(
            "save",
            true,
            None,
            &[("x", "kotlin.Int")],
            &[],
            "kotlin.Unit",
        );
        m.context_receiver_types = vec![
            std::sync::Arc::<str>::from("p.Logger"),
            std::sync::Arc::<str>::from("p.Db"),
        ]
        .into_boxed_slice();
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class("p.Logger", BinaryClassKind::Class, Vec::new()),
                mk_binary_class("p.Db", BinaryClassKind::Class, Vec::new()),
                mk_binary_class("lib.SaveKt", BinaryClassKind::FileFacade, vec![m]),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        // Only Logger is in scope: Db is missing, so `save` must not resolve.
        let partial = resolve_at_with_mode(&idx, fid, 4, 8, ResolveMode::Strict);
        assert!(
            !matches!(
                &partial,
                Some(ResolvedTarget::BinarySymbol { fqn, member_name, .. })
                    if fqn == "lib.SaveKt" && member_name.as_deref() == Some("save")
            ),
            "context(Logger, Db) must not resolve with only Logger in scope, got {partial:?}"
        );
        // Both are in scope: it resolves.
        match resolve_at_with_mode(&idx, fid, 8, 12, ResolveMode::Strict) {
            Some(ResolvedTarget::BinarySymbol {
                fqn, member_name, ..
            }) => {
                assert_eq!(fqn, "lib.SaveKt");
                assert_eq!(member_name.as_deref(), Some("save"));
            }
            other => panic!(
                "expected lib.SaveKt.save with both context receivers in scope, got {other:?}"
            ),
        }
    }

    /// #161: a `context(...)` lambda parameter type (`context(Raise<E>) () -> A`) is an
    /// implicit receiver scope, so `either { bind() }` resolves `Raise.bind`.
    #[test]
    fn context_parameter_lambda_type_is_dispatch_scope() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Raise<E> {
    fun bind(): E = TODO()
    fun raise(e: E): Nothing = TODO()
}

fun <E> either(block: context(Raise<E>) () -> Unit) {
    block()
}

fun use() {
    either {
        bind()
        raise(TODO())
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws_strict(&idx, fid, 13, 8, "p.Raise.bind");
        resolve_ws_strict(&idx, fid, 14, 8, "p.Raise.raise");
    }

    /// #105: regular members (not only member extensions) of a receiver-lambda scope resolve.
    #[test]
    fn regular_members_of_receiver_lambda_scope_resolve() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class BoxScope {
    val maxWidth: Int = 1
}
fun BoxWithConstraints(content: BoxScope.() -> Unit) {}

fun use() {
    BoxWithConstraints {
        val w = maxWidth
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws(&idx, fid, 9, 17, "p.BoxScope.maxWidth");
    }

    /// #106: `item` in a lazy scope resolves to `LazyListScope.item`, so `LazyItemScope`
    /// members are in scope even when an unrelated same-named function exists.
    #[test]
    fn lazy_item_scope_members_resolve_despite_unrelated_item_function() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

fun use() {
    LazyColumn {
        item {
            val w = fillParentMaxWidth
        }
    }
}
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class(
                    "androidx.compose.foundation.lazy.LazyListScope",
                    BinaryClassKind::Interface,
                    vec![mk_binary_member(
                        "item",
                        true,
                        None,
                        &[("content", "androidx.compose.foundation.lazy.LazyItemScope.() -> Unit")],
                        &[],
                        "Unit",
                    )],
                ),
                mk_binary_class(
                    "androidx.compose.foundation.lazy.LazyItemScope",
                    BinaryClassKind::Interface,
                    vec![mk_binary_member(
                        "fillParentMaxWidth",
                        false,
                        None,
                        &[],
                        &[],
                        "Int",
                    )],
                ),
                mk_binary_class(
                    "androidx.compose.foundation.text.contextmenu.builder.TextContextMenuBuilderScope",
                    BinaryClassKind::Interface,
                    vec![mk_binary_member("item", true, None, &[], &[], "Unit")],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_at(&idx, fid, 4, 8) {
            Some(ResolvedTarget::BinarySymbol {
                ref fqn,
                ref member_name,

                ..}) => {
                assert_eq!(fqn, "androidx.compose.foundation.lazy.LazyListScope");
                assert_eq!(member_name.as_deref(), Some("item"));
            }
            other => panic!("expected LazyListScope.item, got {other:?}"),
        }
        match resolve_at(&idx, fid, 5, 21) {
            Some(ResolvedTarget::BinarySymbol {
                ref fqn,
                ref member_name,

                ..}) => {
                assert_eq!(fqn, "androidx.compose.foundation.lazy.LazyItemScope");
                assert_eq!(member_name.as_deref(), Some("fillParentMaxWidth"));
            }
            other => panic!("expected LazyItemScope.fillParentMaxWidth, got {other:?}"),
        }
    }

    /// #106: a grid `item { }` must expose `LazyGridItemScope`, not the list's
    /// `LazyItemScope`: the hardcoded lazy `item` mapping must follow the enclosing builder.
    #[test]
    fn lazy_grid_item_scope_does_not_inherit_list_item_scope() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
fun use() {
    LazyVerticalGrid {
        item {
            val g = gridMember
            val w = fillParentMaxWidth
        }
    }
}
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class(
                    "androidx.compose.foundation.lazy.grid.LazyGridScope",
                    BinaryClassKind::Interface,
                    vec![mk_binary_member(
                        "item",
                        true,
                        None,
                        &[("content", "androidx.compose.foundation.lazy.grid.LazyGridItemScope.() -> Unit")],
                        &[],
                        "Unit",
                    )],
                ),
                mk_binary_class(
                    "androidx.compose.foundation.lazy.grid.LazyGridItemScope",
                    BinaryClassKind::Interface,
                    vec![mk_binary_member("gridMember", false, None, &[], &[], "Int")],
                ),
                mk_binary_class(
                    "androidx.compose.foundation.lazy.LazyItemScope",
                    BinaryClassKind::Interface,
                    vec![mk_binary_member("fillParentMaxWidth", false, None, &[], &[], "Int")],
                ),
                mk_binary_class(
                    "androidx.compose.foundation.lazy.grid.LazyGridDslKt",
                    BinaryClassKind::FileFacade,
                    vec![mk_binary_member(
                        "LazyVerticalGrid",
                        false,
                        None,
                        &[("content", "androidx.compose.foundation.lazy.grid.LazyGridScope.() -> Unit")],
                        &[],
                        "Unit",
                    )],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_at(&idx, fid, 4, 20) {
            Some(ResolvedTarget::BinarySymbol {
                ref fqn,
                ref member_name,

                ..}) => {
                assert_eq!(fqn, "androidx.compose.foundation.lazy.grid.LazyGridItemScope");
                assert_eq!(member_name.as_deref(), Some("gridMember"));
            }
            other => panic!("expected LazyGridItemScope.gridMember, got {other:?}"),
        }
        match resolve_at(&idx, fid, 5, 20) {
            Some(ResolvedTarget::BinarySymbol {
                ref fqn,
                ref member_name,

                ..}) => panic!(
                "list-only LazyItemScope member leaked into a grid item: {fqn}.{member_name:?}"
            ),
            other => assert!(other.is_none(), "expected unresolved, got {other:?}"),
        }
    }

    /// #110: inherited instance members of `object` / `companion object` qualifiers resolve.
    #[test]
    fn object_and_companion_inherited_members_resolve_via_type_qualifier() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

open class Base0 { open fun hello(): String = "base" }

object Singleton : Base0() {
    fun own() {}
}

class Host {
    companion object : Base0()
}

fun use() {
    Singleton.hello()
    Host.hello()
    Host.Companion.hello()
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws(&idx, fid, 13, 14, "p.Base0.hello");
        resolve_ws(&idx, fid, 14, 9, "p.Base0.hello");
        resolve_ws(&idx, fid, 15, 19, "p.Base0.hello");
    }

    /// #64: source enums expose the implicit `Enum` members and generated statics.
    #[test]
    fn source_enum_exposes_enum_members_and_generated_statics() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

enum class Color {
    RED, GREEN;
    fun ordinalPlus(): Int = this.ordinal
}

fun test(c: Color) {
    val n = c.name
    val o = c.ordinal
    val cmp = c.compareTo(Color.RED)
    val vs = Color.values()
    val vo = Color.valueOf("RED")
    val es = Color.entries
    val names = Color.entries.map { it.name }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let expect_member =
            |line: u32, col: u32, member: &str| match resolve_at(&idx, fid, line, col) {
                Some(ResolvedTarget::BinarySymbol {
                    member_name: Some(ref m),
                    ..
                }) => assert_eq!(m, member, "wrong member at {line}:{col}"),
                other => panic!("expected {member} at {line}:{col}, got {other:?}"),
            };
        expect_member(4, 36, "ordinal");
        expect_member(8, 14, "name");
        expect_member(9, 14, "ordinal");
        expect_member(10, 16, "compareTo");
        expect_member(11, 19, "values");
        expect_member(12, 19, "valueOf");
        expect_member(13, 19, "entries");
        // `entries` carries the enum element type, so `it.name` resolves to the enum's implicit member.
        expect_member(14, 40, "name");
    }

    /// #105: regular binary members of a decoded lambda receiver (`flow { emit(...) }`) resolve.
    #[test]
    fn regular_binary_members_of_lambda_receiver_scope_resolve() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
import kotlinx.coroutines.flow.flow

fun use() {
    flow {
        emit(1)
    }
}
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class(
                    "kotlinx.coroutines.flow.FlowCollector",
                    BinaryClassKind::Interface,
                    vec![mk_binary_member(
                        "emit",
                        true,
                        None,
                        &[("value", "Any?")],
                        &[],
                        "Unit",
                    )],
                ),
                mk_binary_class(
                    "kotlinx.coroutines.flow.FlowKt",
                    BinaryClassKind::FileFacade,
                    vec![mk_binary_member(
                        "flow",
                        true,
                        None,
                        &[(
                            "block",
                            "kotlinx.coroutines.flow.FlowCollector<T>.() -> Unit",
                        )],
                        &[],
                        "kotlinx.coroutines.flow.Flow<T>",
                    )],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_at(&idx, fid, 5, 8) {
            Some(ResolvedTarget::BinarySymbol {
                ref fqn,
                ref member_name,

                ..}) => {
                assert_eq!(fqn, "kotlinx.coroutines.flow.FlowCollector");
                assert_eq!(member_name.as_deref(), Some("emit"));
            }
            other => panic!("expected FlowCollector.emit, got {other:?}"),
        }
    }
    /// Rename/reference correctness package: secondary-constructor named arguments and Java
    /// anonymous class bodies (subtype of the instantiated type).
    #[test]
    fn rename_package_secondary_ctor_named_args_and_java_anonymous_body() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let kt = root.join("app/src/main/kotlin/p");
        let jv = root.join("app/src/main/java/p");
        std::fs::create_dir_all(&kt).unwrap();
        std::fs::create_dir_all(&jv).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let sec = r#"package p

class Sec {
    constructor(name: String) {
        println(name)
    }
}

fun makeSec() = Sec(name = "x")
"#;
        std::fs::write(kt.join("Sec.kt"), sec).unwrap();
        std::fs::write(
            jv.join("JavaShape.java"),
            "package p;\n\npublic interface JavaShape {\n    double area();\n}\n",
        )
        .unwrap();
        let anon = r#"package p;

public class JavaAnon {
    public JavaShape make() {
        return new JavaShape() {
            @Override
            public double area() { return 3.0; }
        };
    }
}
"#;
        std::fs::write(jv.join("JavaAnon.java"), anon).unwrap();

        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let sfid = idx.file_id_for_path(&kt.join("Sec.kt")).unwrap();
        let afid = idx.file_id_for_path(&jv.join("JavaAnon.java")).unwrap();

        // Secondary-constructor named argument is renamed together with the parameter.
        let edits = plan_rename(&idx, sfid, 3, 16, "label").expect("secondary ctor param rename");
        assert!(
            edits.iter().any(|e| e.span.start_line == 8),
            "named argument site missing: {edits:?}"
        );

        // Java anonymous class body is a subtype of JavaShape, so its override is referenced.
        let shape_fid = idx.file_id_for_path(&jv.join("JavaShape.java")).unwrap();
        let refs = find_references(&idx, shape_fid, 3, 11, true);
        assert!(
            refs.iter().any(|r| r.file_id == Some(afid)),
            "anonymous Java override missing: {refs:?}"
        );
    }



    fn resolve_nth(
        idx: &WorkspaceIndex,
        fid: knav_index::FileId,
        name: &str,
        nth: usize,
    ) -> Option<ResolvedTarget> {
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == name)
            .nth(nth)?
            .clone();
        resolve_occurrence(idx, fid, &occ)
    }

    fn expect_binary(
        idx: &WorkspaceIndex,
        fid: knav_index::FileId,
        name: &str,
        nth: usize,
        expected_fqn: &str,
        expected_member: &str,
    ) {
        match resolve_nth(idx, fid, name, nth) {
            Some(ResolvedTarget::BinarySymbol { fqn, member_name, ..}) => {
                assert_eq!(fqn, expected_fqn, "{name} owner");
                assert_eq!(member_name.as_deref(), Some(expected_member), "{name} member");
            }
            other => panic!("expected binary {expected_fqn}.{expected_member}, got {other:?}"),
        }
    }

    /// #256: a binary overload selected by exact arity must keep its identity, so a same-named
    /// workspace extension cannot shadow it and go-to-definition lands on the right overload.
    #[test]
    fn binary_overload_identity_survives_same_named_extension() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
fun StringBuilder.append(value: String): StringBuilder = this
fun use(s: StringBuilder) { s.append("x") }
"#,
        )]);
        let sb = mk_binary_class(
            "java.lang.StringBuilder",
            BinaryClassKind::Class,
            vec![
                // Deliberately 3-arg overload FIRST: name-only consumers would pick this one.
                mk_binary_member(
                    "append",
                    true,
                    None,
                    &[
                        ("data", "kotlin.CharArray"),
                        ("offset", "kotlin.Int"),
                        ("len", "kotlin.Int"),
                    ],
                    &[],
                    "java.lang.StringBuilder",
                ),
                mk_binary_member(
                    "append",
                    true,
                    None,
                    &[("value", "kotlin.String")],
                    &[],
                    "java.lang.StringBuilder",
                ),
            ],
        );
        add_binary_classes(&mut idx, vec![any_class(), sb]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| {
                o.name == "append"
                    && matches!(
                        o.kind,
                        knav_syntax::OccKind::Call | knav_syntax::OccKind::MemberCall
                    )
            })
            .expect("append call occurrence")
            .clone();
        match resolve_occurrence(&idx, fid, &occ) {
            Some(ResolvedTarget::BinarySymbol {
                fqn,
                member_name,
                member_index,
            }) => {
                assert_eq!(fqn, "java.lang.StringBuilder");
                assert_eq!(member_name.as_deref(), Some("append"));
                let cls = idx.binary.lookup_fqn(&fqn).expect("binary class");
                let m = &cls.members[member_index.expect("overload identity") as usize];
                assert_eq!(
                    m.param_types().len(),
                    1,
                    "must select append(String), not the 3-arg overload"
                );
            }
            other => panic!("exact binary overload lost to {other:?}"),
        }
    }

    fn any_class() -> BinaryClass {
        mk_binary_class(
            "kotlin.Any",
            BinaryClassKind::Class,
            vec![
                mk_binary_member("hashCode", true, None, &[], &[], "kotlin.Int"),
                mk_binary_member("toString", true, None, &[], &[], "kotlin.String"),
                mk_binary_member(
                    "equals",
                    true,
                    None,
                    &[("other", "kotlin.Any?")],
                    &[],
                    "kotlin.Boolean",
                ),
            ],
        )
    }

    /// #134: workspace classes have the implicit `Any` supertype, so `hashCode`/`toString`/`equals`
    /// resolve just like on binary classes.
    #[test]
    fn workspace_classes_expose_implicit_any_members() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class UserRepo
fun f(u: UserRepo) {
    u.hashCode()
    u.toString()
    u.equals(u)
}
"#,
        )]);
        add_binary_classes(&mut idx, vec![any_class()]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        expect_binary(&idx, fid, "hashCode", 0, "kotlin.Any", "hashCode");
        expect_binary(&idx, fid, "toString", 0, "kotlin.Any", "toString");
        expect_binary(&idx, fid, "equals", 0, "kotlin.Any", "equals");
    }

    /// #51: member lookup on a generic type parameter consults its upper bound (workspace and
    /// binary), falling back to the implicit `Any?` bound.
    #[test]
    fn type_parameter_members_use_upper_bounds_and_any() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

interface Animal {
    fun speak(): String
}

fun <A : Animal> hello(a: A): String = a.speak()
fun <T> identityHash(x: T): Int = x.hashCode()
fun <T : CharSequence> firstLen(s: T): Int = s.length

class Box<K>(val k: K) {
    fun describe(): String = k.toString()
}
"#,
        )]);
        let mut char_seq = mk_binary_class("kotlin.CharSequence", BinaryClassKind::Interface, vec![
            mk_binary_member("length", false, None, &[], &[], "kotlin.Int"),
        ]);
        char_seq.super_fqn = Some("kotlin.Any".to_string());
        add_binary_classes(&mut idx, vec![any_class(), char_seq]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();

        match resolve_nth(&idx, fid, "speak", 1) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Animal.speak")
            }
            other => panic!("expected Animal.speak, got {other:?}"),
        }
        expect_binary(&idx, fid, "hashCode", 0, "kotlin.Any", "hashCode");
        expect_binary(&idx, fid, "length", 0, "kotlin.CharSequence", "length");
        // Class-level type parameter `Box<K>`.
        expect_binary(&idx, fid, "toString", 0, "kotlin.Any", "toString");
    }

    /// #168: upper bounds declared inline on the LAST type parameter or in a `where` clause
    /// must be consulted for member lookup on that parameter.
    #[test]
    fn type_parameter_members_use_last_inline_and_where_bounds() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Marker { fun markerOnly(): Marker = this }

interface WhereBound { fun whereOnlyMember(): Marker }

class InlineHolder<T : WhereBound> {
    fun use(t: T): Marker = t.whereOnlyMember()
}

class WhereHolder<T> where T : WhereBound {
    fun use(t: T): Marker = t.whereOnlyMember()
}

class MultiHolder<T> where T : WhereBound, T : CharSequence {
    fun use(t: T): Marker = t.whereOnlyMember()
}

fun <T> fnWhere(t: T): Marker where T : WhereBound = t.whereOnlyMember()

class NoBound<T> : WhereBound {
    fun use(t: T): Marker = t.whereOnlyMember()
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for nth in 1..=4 {
            match resolve_nth(&idx, fid, "whereOnlyMember", nth) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).fqn, "p.WhereBound.whereOnlyMember", "nth {nth}")
                }
                other => panic!("expected WhereBound.whereOnlyMember for nth {nth}, got {other:?}"),
            }
        }
        // The supertype `WhereBound` is NOT an upper bound of `T`.
        assert!(
            !matches!(
                resolve_nth(&idx, fid, "whereOnlyMember", 5),
                Some(ResolvedTarget::WorkspaceDecl(_))
            ),
            "supertype must not be treated as a type-parameter bound"
        );
    }

    /// #169: inherited generic member return types are substituted along the supertype path
    /// (concrete subclass with no args, and reordered supertype arguments).
    #[test]
    fn inherited_generic_member_return_types_follow_supertype_path() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Marker { fun markerOnly(): Marker = this }
class Other

fun Marker.leafOnly(): Marker = this
fun Marker.subOnly(): Marker = this

interface Root<R> { fun rootGet(): R }
interface Mid<M> : Root<M>
class Leaf : Mid<Marker>
fun useLeaf(l: Leaf): Marker = l.rootGet().markerOnly()

abstract class BaseG<A> { abstract fun baseGet(): A }
abstract class SubG<X, Y> : BaseG<Y>()
fun useSub(s: SubG<Other, Marker>): Marker = s.baseGet().markerOnly()
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for nth in 1..=2 {
            match resolve_nth(&idx, fid, "markerOnly", nth) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).fqn, "p.Marker.markerOnly", "nth {nth}")
                }
                other => panic!("expected Marker.markerOnly for nth {nth}, got {other:?}"),
            }
        }
    }

    /// #170: `Outer<T>.Inner` keeps the outer type argument so inner-class members
    /// returning `T` are substituted with it.
    #[test]
    fn inner_class_member_return_uses_outer_type_argument() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Marker { fun markerOnly(): Marker = this }
fun Marker.outerOnly(): Marker = this

class OuterBox<T> {
    inner class InnerBox(private val v: T) {
        fun innerValue(): T = v
    }
}

fun useOuter(o: OuterBox<Marker>.InnerBox): Marker = o.innerValue().markerOnly()
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_nth(&idx, fid, "markerOnly", 1) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Marker.markerOnly")
            }
            other => panic!("expected Marker.markerOnly, got {other:?}"),
        }
    }

    /// #23: a workspace subclass of a binary class resolves inherited binary members both
    /// qualified (`e.printStackTrace()`) and unqualified inside the class (`message`).
    #[test]
    fn workspace_subclass_resolves_inherited_binary_members() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class MyEx(msg: String) : RuntimeException(msg) {
    fun info() = message
}
fun use(e: MyEx) { e.printStackTrace() }
"#,
        )]);
        let throwable = mk_binary_class(
            "java.lang.Throwable",
            BinaryClassKind::Class,
            vec![
                mk_binary_member("message", false, None, &[], &[], "kotlin.String"),
                mk_binary_member("printStackTrace", true, None, &[], &[], "kotlin.Unit"),
            ],
        );
        let mut runtime = mk_binary_class(
            "java.lang.RuntimeException",
            BinaryClassKind::Class,
            vec![],
        );
        runtime.super_fqn = Some("java.lang.Throwable".to_string());
        add_binary_classes(&mut idx, vec![throwable, runtime]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        expect_binary(&idx, fid, "message", 0, "java.lang.Throwable", "message");
        expect_binary(
            &idx,
            fid,
            "printStackTrace",
            0,
            "java.lang.Throwable",
            "printStackTrace",
        );
    }

    /// #192: `catch (e: Exception)` members resolve through the synthetic builtin hierarchy
    /// (`kotlin.Exception` -> `kotlin.Throwable` -> `kotlin.Any`).
    #[test]
    fn catch_block_exception_resolves_throwable_members() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

fun probe() {
    try {
        println("x")
    } catch (e: Exception) {
        val msg = e.message
        val c = e.cause
        println("$msg $c")
    }
}
"#,
        )]);
        let builtins = knav_binary::BinaryIndex::build(&[], None, None);
        add_binary_classes(&mut idx, builtins.classes);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        expect_binary(&idx, fid, "message", 0, "kotlin.Throwable", "message");
        expect_binary(&idx, fid, "cause", 0, "kotlin.Throwable", "cause");
    }

    /// #59: static/companion access through an `actual typealias` follows the alias RHS.
    #[test]
    fn actual_typealias_static_member_resolves() {
        let (tmp, mut idx) = build_single_file(&[
            (
                "app/src/commonMain/kotlin/p/Date.kt",
                "package p\nexpect class Date\n",
            ),
            (
                "app/src/jvmMain/kotlin/p/Date.jvm.kt",
                r#"package p
import java.util.GregorianCalendar
actual typealias Date = GregorianCalendar
fun use() { Date.getInstance() }
"#,
            ),
        ]);
        let mut cal = mk_binary_class(
            "java.util.GregorianCalendar",
            BinaryClassKind::Class,
            vec![BinaryMember::new(
                "getInstance",
                true,
                true,
                false,
                false,
                false,
                false,
                None,
                vec![],
                vec![],
                &[],
                "java.util.GregorianCalendar",
            )],
        );
        cal.super_fqn = Some("kotlin.Any".to_string());
        add_binary_classes(&mut idx, vec![any_class(), cal]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/jvmMain/kotlin/p/Date.jvm.kt"))
            .unwrap();
        expect_binary(
            &idx,
            fid,
            "getInstance",
            0,
            "java.util.GregorianCalendar",
            "getInstance",
        );
    }

    /// #174: `tag(1)` must not bind the same-package extension `String.tag` when no `String`
    /// receiver is in scope, while a receiverless `tag` is callable.
    #[test]
    fn unqualified_call_prefers_receiverless_over_out_of_scope_extension() {
        // The extension is declared first so `pick_best_decl`'s stable tie-break would prefer it.
        let source = r#"package p

fun String.tag(x: Int): String = "ext"
fun tag(x: Int): String = "plain"

fun use() = tag(1)
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", source)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(source, "tag(1)", 0);
        for mode in [ResolveMode::Lenient, ResolveMode::Strict] {
            match resolve_at_with_mode(&idx, fid, line, col, mode) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => assert!(
                    idx.decl(did).receiver_type.is_none(),
                    "{mode:?} bound tag(1) to the out-of-scope String.tag"
                ),
                other => panic!("{mode:?}: expected p.tag, got {other:?}"),
            }
        }
        // Strict references of `String.tag` must not claim the receiverless `tag(1)` call site.
        let (dline, dcol) = line_col_of(source, "tag(x: Int)", 0);
        let refs = find_references(&idx, fid, dline, dcol, false);
        let (call_line, call_col) = line_col_of(source, "tag(1)", 0);
        assert!(
            !refs
                .iter()
                .any(|r| (r.span.start_line, r.span.start_col) == (call_line, call_col)),
            "String.tag references include the receiverless tag(1) call: {refs:?}"
        );
    }

    /// #174: the wildcard-import path prefers the receiverless declaration too.
    #[test]
    fn unqualified_call_prefers_receiverless_over_wildcard_imported_extension() {
        let lib = "package q\n\nfun String.label(x: Int): String = \"ext\"\nfun label(x: Int): String = \"plain\"\n";
        let caller = "package p\n\nimport q.*\n\nfun use() = label(1)\n";
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/q/Lib.kt", lib),
            ("app/src/main/kotlin/p/Use.kt", caller),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        let (line, col) = line_col_of(caller, "label(1)", 0);
        for mode in [ResolveMode::Lenient, ResolveMode::Strict] {
            match resolve_at_with_mode(&idx, fid, line, col, mode) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => assert!(
                    idx.decl(did).receiver_type.is_none(),
                    "{mode:?} bound label(1) to the out-of-scope String.label"
                ),
                other => panic!("{mode:?}: expected q.label, got {other:?}"),
            }
        }
    }

    /// #174/#548: an out-of-scope extension with no callable alternative is kept as a last
    /// resort in Lenient mode only. Implicit-receiver inference cannot see every scope (binary
    /// DSL lambdas, annotated lambda types), so hover/definition must not lose the call - but
    /// Strict consumers (references, rename, semantic tokens) must never bind the cross-receiver
    /// guess.
    #[test]
    fn out_of_scope_extension_is_kept_only_in_lenient_mode_when_nothing_else_is_callable() {
        let source = r#"package p

fun String.only(x: Int): String = "ext"

fun use() = only(1)
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", source)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(source, "only(1)", 0);
        match resolve_at_with_mode(&idx, fid, line, col, ResolveMode::Lenient) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                idx.decl(did).receiver_type.as_deref(),
                Some("String"),
                "Lenient: expected the String.only fallback, got {}",
                idx.decl(did).fqn
            ),
            other => panic!("Lenient: expected String.only fallback, got {other:?}"),
        }
        assert!(
            resolve_at_with_mode(&idx, fid, line, col, ResolveMode::Strict).is_none(),
            "Strict must not return the out-of-scope extension guess: {:?}",
            resolve_at_with_mode(&idx, fid, line, col, ResolveMode::Strict)
        );
    }

    /// #174: a same-package extension whose receiver is the enclosing extension receiver is
    /// still in scope.
    #[test]
    fn same_package_extension_with_enclosing_receiver_still_resolves() {
        let source = r#"package p

fun String.tint(x: Int): String = "ext"

fun String.use() = tint(1)
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", source)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(source, "tint(1)", 0);
        match resolve_at_with_mode(&idx, fid, line, col, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "tint");
                assert_eq!(idx.decl(did).receiver_type.as_deref(), Some("String"));
            }
            other => panic!("expected p.String.tint, got {other:?}"),
        }
    }

    /// #174: explicitly imported extensions keep binding when the receiver is in scope.
    #[test]
    fn explicitly_imported_extension_with_receiver_in_scope_still_resolves() {
        let lib = "package q\n\nfun String.label(x: Int): String = \"ext\"\n";
        let caller =
            "package p\n\nimport q.label\n\nfun String.use() = label(1)\n";
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/q/Lib.kt", lib),
            ("app/src/main/kotlin/p/Use.kt", caller),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        let (line, col) = line_col_of(caller, "label(1)", 0);
        match resolve_at_with_mode(&idx, fid, line, col, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).fqn, "q.label"),
            other => panic!("expected q.label, got {other:?}"),
        }
    }

    /// #174: wildcard-imported extensions keep binding when the receiver is in scope.
    #[test]
    fn wildcard_imported_extension_with_receiver_in_scope_still_resolves() {
        let lib = "package q\n\nfun String.label(x: Int): String = \"ext\"\n";
        let caller = "package p\n\nimport q.*\n\nfun String.use() = label(1)\n";
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/q/Lib.kt", lib),
            ("app/src/main/kotlin/p/Use.kt", caller),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        let (line, col) = line_col_of(caller, "label(1)", 0);
        match resolve_at_with_mode(&idx, fid, line, col, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).fqn, "q.label"),
            other => panic!("expected q.label, got {other:?}"),
        }
    }

    /// #174: a dispatch receiver (enclosing class instance) counts as an implicit receiver.
    #[test]
    fn same_package_extension_with_dispatch_receiver_still_resolves() {
        let source = r#"package p

class Builder {
    fun run() = tint(1)
}

fun Builder.tint(x: Int): String = "b"
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", source)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(source, "tint(1)", 0);
        match resolve_at_with_mode(&idx, fid, line, col, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "tint");
                assert_eq!(idx.decl(did).receiver_type.as_deref(), Some("Builder"));
            }
            other => panic!("expected p.Builder.tint, got {other:?}"),
        }
    }

    /// #174: an out-of-scope same-package extension must not shadow a default-imported stdlib
    /// function: the extension is only a last resort, not an early return.
    #[test]
    fn out_of_scope_extension_does_not_shadow_default_stdlib() {
        let Some(stdlib) = cached_stdlib_jar() else {
            return;
        };
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")").unwrap();
        let app = root.join("app");
        std::fs::create_dir_all(app.join("src/main/kotlin/p")).unwrap();
        std::fs::write(app.join("build.gradle.kts"), "").unwrap();
        let kt = app.join("src/main/kotlin/p/A.kt");
        let source = r#"package p

fun String.println(x: Int): String = "ext"

fun use() = println(1)
"#;
        std::fs::write(&kt, source).unwrap();
        let mut idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        idx.binary = knav_binary::BinaryIndex::build(&[(stdlib, None)], None, None);
        let fid = idx.file_id_for_path(&kt).unwrap();
        let (line, col) = line_col_of(source, "println(1)", 0);
        match resolve_at_with_mode(&idx, fid, line, col, ResolveMode::Strict) {
            Some(ResolvedTarget::BinarySymbol {
                member_name: Some(ref m),
                ..
            }) => assert_eq!(m, "println"),
            other => panic!("expected stdlib println, got {other:?}"),
        }
    }

    /// #24: an unimported cross-package extension `fun <T> T.check(...)` must never shadow an
    /// explicitly imported `check(...)` inside a class (enclosing-type extension lookup must
    /// enforce strict imports).
    #[test]
    fn unimported_extension_does_not_shadow_imported_function_in_class() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/q/Checks.kt",
                "package q\n\nfun check(flag: Boolean): Int = if (flag) 1 else 0\n",
            ),
            (
                "app/src/main/kotlin/r/Ext.kt",
                "package r\n\nfun <T> T.check(flag: Boolean) {}\n",
            ),
            (
                "app/src/main/kotlin/p/Host.kt",
                "package p\n\nimport q.check\n\nclass Host {\n    fun use() {\n        check(true)\n    }\n}\n",
            ),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Host.kt"))
            .unwrap();
        // Occurrence 0 is the `check` import reference, occurrence 1 is the call site.
        match resolve_nth(&idx, fid, "check", 1) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "q.check", "unimported r.check shadowed q.check")
            }
            other => panic!("expected q.check, got {other:?}"),
        }
    }

    /// A local `val transformations` shadowing the name of an imported extension must not make
    /// `transformations(transformations)` bind to an unrelated, non-imported generic extension
    /// `fun <T> T.invoke(...)` (Gradle Kotlin DSL jars ship exactly such an extension). Strict and
    /// Lenient resolution must agree on the imported `q.transformations`.
    #[test]
    fn non_imported_generic_invoke_does_not_hijack_shadowed_extension_call() {
        let source = r#"package p

import q.Builder
import q.transformations

fun Builder.use() {
    val transformations = listOf(1)
    transformations(transformations)
}
"#;
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/q/Ext.kt",
                "package q\n\nclass Builder\n\nfun Builder.transformations(x: List<Int>) {}\n",
            ),
            (
                "app/src/main/kotlin/r/Generic.kt",
                "package r\n\nfun <T> T.invoke(x: Int) {}\n",
            ),
            ("app/src/main/kotlin/p/Use.kt", source),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        let (line, col) = line_col_of(source, "transformations(transformations)", 0);
        for mode in [ResolveMode::Lenient, ResolveMode::Strict] {
            match resolve_at_with_mode(&idx, fid, line, col, mode) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                    idx.decl(did).fqn,
                    "q.transformations",
                    "{mode:?} bound the call to the wrong declaration"
                ),
                other => panic!("{mode:?}: expected q.transformations, got {other:?}"),
            }
        }
    }

    /// #60: an explicit import that cannot be resolved must not fall back to an unrelated
    /// same-named binary symbol in another package.
    #[test]
    fn unresolvable_explicit_import_does_not_fall_back_globally() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

import com.squareup.kotlinpoet.BOOLEAN

val x = BOOLEAN
"#,
        )]);
        let mut primitive = mk_binary_class(
            "org.jetbrains.kotlin.gradle.internal.descriptors.PrimitiveKind",
            BinaryClassKind::Object,
            vec![mk_binary_member("BOOLEAN", false, None, &[], &[], "kotlin.Any")],
        );
        primitive.super_fqn = Some("kotlin.Any".to_string());
        add_binary_classes(&mut idx, vec![any_class(), primitive]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        assert!(
            resolve_nth(&idx, fid, "BOOLEAN", 1).is_none(),
            "explicit unresolved import must not jump to PrimitiveKind.BOOLEAN"
        );
    }

    /// #61: Java calling a Kotlin top-level extension through `<File>Kt` binds to the workspace
    /// facade, not an unrelated same-named binary facade.
    #[test]
    fn java_call_to_workspace_kotlin_file_facade_resolves() {
        let (tmp, mut idx) = build_single_file(&[
            (
                "app/src/main/kotlin/net/ext/Context.kt",
                r#"package net.ext

fun navigateTo(destination: String) = destination.length
"#,
            ),
            (
                "app/src/main/java/use/Helper.java",
                r#"package use;
import net.ext.ContextKt;
public class Helper {
    int go() { return ContextKt.navigateTo("x"); }
}
"#,
            ),
        ]);
        let mut androidx_facade = mk_binary_class(
            "androidx.core.content.ContextKt",
            BinaryClassKind::FileFacade,
            vec![mk_binary_member(
                "navigateTo",
                true,
                None,
                &[("destination", "android.content.Context")],
                &[],
                "kotlin.Unit",
            )],
        );
        androidx_facade.super_fqn = Some("kotlin.Any".to_string());
        add_binary_classes(&mut idx, vec![any_class(), androidx_facade]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/use/Helper.java"))
            .unwrap();
        match resolve_nth(&idx, fid, "navigateTo", 0) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                idx.decl(did).fqn,
                "net.ext.navigateTo",
                "must not bind androidx ContextKt"
            ),
            other => panic!("expected workspace facade member, got {other:?}"),
        }
    }

    /// #163: Java naming a Kotlin file facade class (`ContextKt`) resolves the qualifier and the
    /// import line themselves, in both Lenient and Strict mode, not just the member call.
    #[test]
    fn java_kotlin_file_facade_qualifier_resolves() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/net/ext/Context.kt",
                "package net.ext\n\nfun navigateTo(destination: String) = destination.length\n",
            ),
            (
                "app/src/main/java/use/Helper.java",
                "package use;\nimport net.ext.ContextKt;\npublic class Helper {\n    int go() { return ContextKt.navigateTo(\"x\"); }\n}\n",
            ),
        ]);
        let java_fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/use/Helper.java"))
            .unwrap();
        let kt_fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/net/ext/Context.kt"))
            .unwrap();
        let qualifier = idx
            .file(java_fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "ContextKt" && o.kind == knav_syntax::OccKind::SimpleRef)
            .expect("facade qualifier occurrence");
        for mode in [ResolveMode::Lenient, ResolveMode::Strict] {
            match resolve_occurrence_with_mode(&idx, java_fid, qualifier, mode) {
                Some(ResolvedTarget::FileFacade { file }) => assert_eq!(file, kt_fid, "{mode:?}"),
                other => panic!("expected file facade in {mode:?}, got {other:?}"),
            }
        }
        match resolve_nth(&idx, java_fid, "navigateTo", 0) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "net.ext.navigateTo")
            }
            other => panic!("expected workspace facade member, got {other:?}"),
        }
        let import = idx
            .file(java_fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "ContextKt" && o.kind == knav_syntax::OccKind::ImportRef)
            .expect("facade import occurrence");
        assert!(matches!(
            resolve_occurrence_with_mode(&idx, java_fid, import, ResolveMode::Strict),
            Some(ResolvedTarget::FileFacade { file }) if file == kt_fid
        ));
    }

    /// #163: a `@file:JvmName("Utils")` facade resolves from Java under the pinned name,
    /// including synthesized property accessors (`Utils.getTopProp()`).
    #[test]
    fn java_jvm_name_file_facade_resolves() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/net/ext/UtilsFile.kt",
                "@file:JvmName(\"Utils\")\npackage net.ext\n\nval topProp: Int = 1\nfun helper(): Int = topProp\n",
            ),
            (
                "app/src/main/java/use/Helper.java",
                "package use;\nimport net.ext.Utils;\npublic class Helper {\n    int go() { return Utils.getTopProp() + Utils.helper(); }\n}\n",
            ),
        ]);
        let java_fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/use/Helper.java"))
            .unwrap();
        let kt_fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/net/ext/UtilsFile.kt"))
            .unwrap();
        let qualifiers: Vec<_> = idx
            .file(java_fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "Utils" && o.kind == knav_syntax::OccKind::SimpleRef)
            .collect();
        assert_eq!(qualifiers.len(), 2, "both Utils qualifiers");
        for qualifier in qualifiers {
            for mode in [ResolveMode::Lenient, ResolveMode::Strict] {
                match resolve_occurrence_with_mode(&idx, java_fid, qualifier, mode) {
                    Some(ResolvedTarget::FileFacade { file }) => {
                        assert_eq!(file, kt_fid, "{mode:?}")
                    }
                    other => panic!("expected @file:JvmName facade in {mode:?}, got {other:?}"),
                }
            }
        }
        match resolve_nth(&idx, java_fid, "getTopProp", 0) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "net.ext.topProp")
            }
            other => panic!("expected top-level property accessor, got {other:?}"),
        }
        match resolve_nth(&idx, java_fid, "helper", 0) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).fqn, "net.ext.helper"),
            other => panic!("expected top-level function, got {other:?}"),
        }
    }

    /// #63: Java array `.length` resolves for declared fields and locals (`String[]`, `int[]`).
    #[test]
    fn java_array_length_resolves() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/java/p/Arrays.java",
            r#"package p;
public class Arrays {
    String[] urls;
    int[] counts;
    int size() {
        int[] local = counts;
        return urls.length + counts.length + local.length;
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/Arrays.java"))
            .unwrap();
        for nth in 0..3 {
            match resolve_nth(&idx, fid, "length", nth) {
                Some(ResolvedTarget::BinarySymbol { fqn, member_name, ..}) => {
                    assert_eq!(fqn, "kotlin.Array");
                    assert_eq!(member_name.as_deref(), Some("size"));
                }
                other => panic!("array length {nth} unresolved: {other:?}"),
            }
        }
    }

    /// #102: Java -> Kotlin JVM synthetic members (`getX`/`setX`/`isX`, `INSTANCE`,
    /// `componentN`, `@get:JvmName`).
    #[test]
    fn java_to_kotlin_synthetic_members_resolve() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/Model.kt",
                r#"package p

class Box {
    val value: Int = 1
    var mut: String = "m"
    val active: Boolean = true
}

object Singleton {
    fun hello(): Int = 1
}

data class Data(val a: Int, val b: String)

class Props {
    @get:JvmName("renamed")
    val original: Int = 2
}

val topProp: Int = 3
"#,
            ),
            (
                "app/src/main/java/p/User.java",
                r#"package p;
public class User {
    int use() {
        Box b = new Box();
        int v = b.getValue();
        b.setMut("x");
        String m = b.getMut();
        boolean on = b.isActive();
        int h = Singleton.INSTANCE.hello();
        Data d = new Data(1, "b");
        int a = d.getA();
        int c = d.component1();
        int r = new Props().renamed();
        int tp = ModelKt.getTopProp();
        return v + m.length() + h + a + c + r + tp + (on ? 1 : 0);
    }
}
"#,
            ),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/User.java"))
            .unwrap();
        for (name, expected) in [
            ("getValue", "p.Box.value"),
            ("setMut", "p.Box.mut"),
            ("getMut", "p.Box.mut"),
            ("isActive", "p.Box.active"),
            ("getA", "p.Data.a"),
            ("component1", "p.Data.a"),
            ("renamed", "p.Props.original"),
            ("getTopProp", "p.topProp"),
        ] {
            match resolve_nth(&idx, fid, name, 0) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).fqn, expected, "{name}")
                }
                other => panic!("expected {expected} for {name}, got {other:?}"),
            }
        }
        match resolve_nth(&idx, fid, "INSTANCE", 0) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Singleton")
            }
            other => panic!("expected p.Singleton for INSTANCE, got {other:?}"),
        }
        match resolve_nth(&idx, fid, "hello", 0) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Singleton.hello")
            }
            other => panic!("expected Singleton.hello, got {other:?}"),
        }

        // Java getter call sites participate in references and rename of the Kotlin property.
        let kfid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Model.kt"))
            .unwrap();
        let value_decl = idx
            .file(kfid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "value" && o.kind == knav_syntax::OccKind::DeclName)
            .cloned()
            .expect("value declaration occurrence");
        let refs = find_references(
            &idx,
            kfid,
            value_decl.span.start_line,
            value_decl.span.start_col,
            true,
        );
        assert!(
            refs.iter().any(|r| r.file_id == Some(fid)),
            "Java getValue caller missing from references: {refs:?}"
        );
        let edits = plan_rename(
            &idx,
            kfid,
            value_decl.span.start_line,
            value_decl.span.start_col,
            "amount",
        )
        .expect("rename Kotlin property with Java getter caller");
        assert!(
            edits.iter().any(|e| e.new_text == "getAmount"),
            "Java accessor not renamed: {edits:?}"
        );
        assert!(edits.len() >= 2, "expected Kotlin + Java edits: {edits:?}");

        // Renaming a property whose Java call site uses @get:JvmName must be refused, not
        // silently leave the Java accessor behind.
        let original_decl = idx
            .file(kfid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "original" && o.kind == knav_syntax::OccKind::DeclName)
            .cloned()
            .expect("original declaration occurrence");
        assert!(
            plan_rename(
                &idx,
                kfid,
                original_decl.span.start_line,
                original_decl.span.start_col,
                "renamedProp",
            )
            .is_err(),
            "@JvmName accessor rename must be refused"
        );
    }

    /// #224: a binary-symbol reference search must consider every spelling of the member
    /// (Java accessor <-> Kotlin synthetic property) and import aliases of a binary type,
    /// while Strict resolution keeps unrelated same-named members out.
    #[test]
    fn binary_accessor_references_include_cursor_property_and_import_alias() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

import java.io.File as F

fun f(t: Thread): String = t.name

fun g(file: F): String = file.name

fun h(o: Other): String = o.name
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class(
                    "java.lang.Thread",
                    BinaryClassKind::Class,
                    vec![
                        mk_binary_member("getName", true, None, &[], &[], "kotlin.String"),
                        mk_binary_member(
                            "setName",
                            true,
                            None,
                            &[("name", "kotlin.String")],
                            &[false],
                            "kotlin.Unit",
                        ),
                    ],
                ),
                mk_binary_class(
                    "java.io.File",
                    BinaryClassKind::Class,
                    vec![mk_binary_member(
                        "getName",
                        true,
                        None,
                        &[],
                        &[],
                        "kotlin.String",
                    )],
                ),
                mk_binary_class(
                    "java.lang.Other",
                    BinaryClassKind::Class,
                    vec![mk_binary_member(
                        "getName",
                        true,
                        None,
                        &[],
                        &[],
                        "kotlin.String",
                    )],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let span_of = |qual: &str| {
            idx.file(fid)
                .summary
                .occurrences
                .iter()
                .find(|o| {
                    o.name == "name"
                        && o.qualifier_chain.first().map(String::as_str) == Some(qual)
                })
                .map(|o| o.span)
                .unwrap_or_else(|| panic!("missing {qual}.name"))
        };
        let thread_span = span_of("t");

        // Cursor on `t.name` (a Kotlin synthetic-property access of `Thread.getName`).
        let refs = find_references(
            &idx,
            fid,
            thread_span.start_line,
            thread_span.start_col,
            true,
        );
        assert!(
            refs.iter().any(|r| r.file_id == Some(fid) && r.span == thread_span),
            "cursor occurrence t.name dropped from its own references: {refs:?}"
        );
        assert!(
            !refs.iter().any(|r| r.span == span_of("o")),
            "unrelated Other.name leaked into Thread.getName references"
        );

        // The aliased binary type `F` is a reference to `java.io.File`.
        let alias_occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "F")
            .last()
            .cloned()
            .expect("aliased type occurrence");
        let alias_refs = find_references(
            &idx,
            fid,
            alias_occ.span.start_line,
            alias_occ.span.start_col,
            true,
        );
        assert!(
            alias_refs
                .iter()
                .any(|r| r.file_id == Some(fid) && r.span == alias_occ.span),
            "aliased binary type occurrence dropped from its own references: {alias_refs:?}"
        );
    }

    /// #225: Java accesses a Kotlin `object` through `Foo.INSTANCE`; that occurrence must be
    /// part of the object's reference set (including when the cursor is on it).
    #[test]
    fn object_references_include_java_instance_field() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/S.kt",
                "package p\nobject Singleton { fun hello(): Int = 1 }\n",
            ),
            (
                "app/src/main/java/p/J.java",
                "package p;\nclass J { int h = Singleton.INSTANCE.hello(); }\n",
            ),
        ]);
        let kfid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/S.kt"))
            .unwrap();
        let jfid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/J.java"))
            .unwrap();
        let instance = idx
            .file(jfid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "INSTANCE")
            .cloned()
            .expect("INSTANCE occurrence");

        let (line, col) = occ_pos(
            &idx,
            kfid,
            "Singleton",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let refs = find_references(&idx, kfid, line, col, true);
        assert!(
            refs.iter()
                .any(|r| r.file_id == Some(jfid) && r.span == instance.span),
            "Java Singleton.INSTANCE missing from object references: {refs:?}"
        );

        let from_instance = find_references(
            &idx,
            jfid,
            instance.span.start_line,
            instance.span.start_col,
            true,
        );
        assert!(
            from_instance
                .iter()
                .any(|r| r.file_id == Some(jfid) && r.span == instance.span),
            "cursor INSTANCE occurrence dropped from its own references: {from_instance:?}"
        );
    }

    /// #102: a Java setter call can only target a mutable Kotlin property. `setActive` is the
    /// JVM setter of BOTH `var active` and `var isActive`, but when `active` is a `val` only
    /// `isActive` has a setter - resolving to the `val` makes rename/refs follow a method that
    /// does not exist in the bytecode.
    #[test]
    fn java_setter_accessor_only_targets_mutable_kotlin_property() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/Model.kt",
                r#"package p

class Flags {
    val active: Boolean = true
    var isActive: Boolean = false
}
"#,
            ),
            (
                "app/src/main/java/p/User.java",
                r#"package p;
public class User {
    int use() {
        Flags f = new Flags();
        f.setActive(true);
        boolean a = f.getActive();
        boolean b = f.isActive();
        return (a ? 1 : 0) + (b ? 1 : 0);
    }
}
"#,
            ),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/User.java"))
            .unwrap();
        match resolve_nth(&idx, fid, "setActive", 0) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Flags.isActive")
            }
            other => panic!("expected p.Flags.isActive for setActive, got {other:?}"),
        }
        match resolve_nth(&idx, fid, "getActive", 0) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Flags.active")
            }
            other => panic!("expected p.Flags.active for getActive, got {other:?}"),
        }
        match resolve_nth(&idx, fid, "isActive", 0) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Flags.isActive")
            }
            other => panic!("expected p.Flags.isActive for isActive, got {other:?}"),
        }
    }

    /// #102: `const val` and `@JvmField val` are exposed to Java as FIELDS - there is no
    /// `getX()` accessor in the bytecode, so resolving one would make references/rename follow a
    /// method that cannot exist. The field names themselves must keep resolving.
    #[test]
    fn java_accessor_does_not_resolve_const_or_jvm_field() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/Model.kt",
                r#"package p

object Consts {
    const val limit: Int = 3
    @JvmField val field: Int = 4
}
"#,
            ),
            (
                "app/src/main/java/p/User.java",
                r#"package p;
public class User {
    int use() {
        int a = Consts.getLimit();
        int b = Consts.getField();
        return a + b + Consts.limit + Consts.field;
    }
}
"#,
            ),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/User.java"))
            .unwrap();
        assert!(
            resolve_nth(&idx, fid, "getLimit", 0).is_none(),
            "const val has no Java getter: {:?}",
            resolve_nth(&idx, fid, "getLimit", 0)
        );
        assert!(
            resolve_nth(&idx, fid, "getField", 0).is_none(),
            "@JvmField val has no Java getter: {:?}",
            resolve_nth(&idx, fid, "getField", 0)
        );
        for (name, expected) in [("limit", "p.Consts.limit"), ("field", "p.Consts.field")] {
            match resolve_nth(&idx, fid, name, 0) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).fqn, expected, "{name}")
                }
                other => panic!("expected {expected} for {name}, got {other:?}"),
            }
        }
    }

    /// #166: findReferences on a Java getter must include Kotlin synthetic-property accesses
    /// (`helper.badge` for `JavaHelper.getBadge()`) in BOTH directions, and must keep the
    /// cursor occurrence. An unrelated type's same-named accessor must never be pulled in.
    #[test]
    fn java_getter_references_include_kotlin_synthetic_property_access() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/java/p/JavaHelper.java",
                r#"package p;
public class JavaHelper {
    public String getBadge() { return "b"; }
    public void setBadge(String b) {}
}
"#,
            ),
            (
                "app/src/main/java/p/OtherHelper.java",
                r#"package p;
public class OtherHelper {
    public String getBadge() { return "o"; }
}
"#,
            ),
            (
                "app/src/main/kotlin/p/Use.kt",
                r#"package p

fun use(helper: JavaHelper, other: OtherHelper) {
    val badge = helper.badge
    val unrelated = other.badge
    println(badge + unrelated)
    helper.badge = "x"
}
"#,
            ),
        ]);
        let jfid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/JavaHelper.java"))
            .unwrap();
        let kfid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();

        let kotlin_access_spans = |qual: &str| -> Vec<knav_syntax::TextSpan> {
            idx.file(kfid)
                .summary
                .occurrences
                .iter()
                .filter(|o| {
                    o.name == "badge"
                        && o.qualifier_chain.first().map(String::as_str) == Some(qual)
                })
                .map(|o| o.span)
                .collect()
        };
        let helper_spans = kotlin_access_spans("helper");
        assert!(!helper_spans.is_empty(), "missing helper.badge occurrences");
        let unrelated_spans = kotlin_access_spans("other");
        assert!(!unrelated_spans.is_empty(), "missing other.badge occurrences");

        // Direction 1: from the Java getter declaration to the Kotlin synthetic accesses.
        let (jl, jc) = occ_pos(
            &idx,
            jfid,
            "getBadge",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let refs = find_references(&idx, jfid, jl, jc, true);
        let use_src = idx.file_text(kfid).unwrap();
        let is_write = |span: &knav_syntax::TextSpan| {
            use_src[span.end_byte as usize..]
                .trim_start()
                .starts_with('=')
        };
        for span in &helper_spans {
            if is_write(span) {
                // #338: a pure write belongs to the setter, never to the getter.
                assert!(
                    !refs.iter().any(|r| r.file_id == Some(kfid) && r.span == *span),
                    "Kotlin write at {span:?} must not be a getter reference: {refs:?}"
                );
                continue;
            }
            assert!(
                refs.iter().any(|r| r.file_id == Some(kfid) && r.span == *span),
                "Kotlin synthetic access at {span:?} missing from Java getter references: {refs:?}"
            );
        }
        for span in &unrelated_spans {
            assert!(
                !refs.iter().any(|r| r.file_id == Some(kfid) && r.span == *span),
                "unrelated other.badge at {span:?} leaked into Java getter references"
            );
        }

        // Direction 2: from the Kotlin synthetic access, keep the cursor occurrence and find
        // the Java getter declaration.
        let cursor = helper_spans[0];
        let krefs = find_references(&idx, kfid, cursor.start_line, cursor.start_col, true);
        assert!(
            krefs.iter().any(|r| r.file_id == Some(kfid) && r.span == cursor),
            "cursor occurrence at {cursor:?} dropped from its own references: {krefs:?}"
        );
        assert!(
            krefs
                .iter()
                .any(|r| r.file_id == Some(jfid) && r.is_declaration),
            "Java getter declaration missing from Kotlin access references: {krefs:?}"
        );
        for span in &unrelated_spans {
            assert!(
                !krefs.iter().any(|r| r.file_id == Some(kfid) && r.span == *span),
                "unrelated other.badge at {span:?} leaked into Kotlin access references"
            );
        }

        // Rename across the Java/Kotlin accessor boundary stays refused, but the reason must be
        // accurate (not the misleading "import alias" message) from both directions.
        let err = can_rename_at(&idx, kfid, cursor.start_line, cursor.start_col)
            .expect_err("rename at synthetic property access must be refused");
        assert!(err.contains("synthetic-property access"), "{err}");
        let err = can_rename_at(&idx, jfid, jl, jc)
            .expect_err("rename of a Java accessor used as a Kotlin property must be refused");
        assert!(
            err.contains("used as Kotlin synthetic property"),
            "{err}"
        );
    }

    /// #238: a Java accessor override (`getTitle`) is part of the reference family of the
    /// Kotlin property it implements (`val title`). References must include the Java
    /// declaration and every call site, and rename must rewrite the accessor (or refuse) -
    /// never emit a Kotlin-only edit set that leaves the Java override dangling.
    #[test]
    fn java_accessor_override_joins_kotlin_property_reference_family() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/Model.kt",
                "package p\ninterface Named { val title: String }\n",
            ),
            (
                "app/src/main/java/p/JavaImpl.java",
                r#"package p;
public class JavaImpl implements Named {
    @Override public String getTitle() { return "j"; }
}
"#,
            ),
            (
                "app/src/main/java/p/JavaUse.java",
                r#"package p;
public class JavaUse { void use(JavaImpl j) { String s = j.getTitle(); } }
"#,
            ),
            (
                "app/src/main/kotlin/p/Unrelated.kt",
                "package p\nclass Unrelated { val title: String = \"u\" }\n",
            ),
            (
                "app/src/main/java/p/UnrelatedJava.java",
                r#"package p;
public class UnrelatedJava { public String getTitle() { return "u"; } }
"#,
            ),
        ]);
        let kfid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Model.kt"))
            .unwrap();
        let jfid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/JavaImpl.java"))
            .unwrap();
        let ufid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/JavaUse.java"))
            .unwrap();
        let unrelated_fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/UnrelatedJava.java"))
            .unwrap();

        let java_accessor_spans = |fid: knav_index::FileId| -> Vec<knav_syntax::TextSpan> {
            idx.file(fid)
                .summary
                .occurrences
                .iter()
                .filter(|o| o.name == "getTitle")
                .map(|o| o.span)
                .collect()
        };
        let impl_spans = java_accessor_spans(jfid);
        let use_spans = java_accessor_spans(ufid);
        assert!(!impl_spans.is_empty() && !use_spans.is_empty());

        let (line, col) = occ_pos(
            &idx,
            kfid,
            "title",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let refs = find_references(&idx, kfid, line, col, true);
        for (fid, spans) in [(jfid, &impl_spans), (ufid, &use_spans)] {
            for span in spans {
                assert!(
                    refs.iter().any(|r| r.file_id == Some(fid) && r.span == *span),
                    "Java accessor occurrence {span:?} in {fid:?} missing from Kotlin property references: {refs:?}"
                );
            }
        }
        for span in java_accessor_spans(unrelated_fid) {
            assert!(
                !refs.iter().any(|r| r.file_id == Some(unrelated_fid) && r.span == span),
                "unrelated getTitle at {span:?} leaked into the property family"
            );
        }

        match plan_rename(&idx, kfid, line, col, "heading") {
            Ok(edits) => {
                for (fid, spans) in [(jfid, &impl_spans), (ufid, &use_spans)] {
                    let path = &idx.file(fid).path;
                    for span in spans {
                        let edit = edits
                            .iter()
                            .find(|e| e.path == *path && e.span == *span)
                            .unwrap_or_else(|| {
                                panic!(
                                    "rename left Java accessor occurrence {span:?} in {path:?} dangling: {edits:?}"
                                )
                            });
                        assert_eq!(edit.new_text, "getHeading");
                    }
                }
            }
            // Refusing is safe (no dangling edit set), but the reason must be explicit.
            Err(err) => assert!(
                err.contains("Java accessor") || err.contains("synthetic"),
                "rename refused for an unrelated reason: {err}"
            ),
        }
    }

    fn occ_pos(
        idx: &WorkspaceIndex,
        fid: knav_index::FileId,
        name: &str,
        kind: Option<knav_syntax::OccKind>,
        qual: Option<&str>,
        nth: usize,
    ) -> (u32, u32) {
        idx.file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| {
                o.name == name
                    && kind.map_or(true, |k| o.kind == k)
                    && qual.map_or(true, |q| {
                        o.qualifier_chain.first().map(String::as_str) == Some(q)
                    })
            })
            .nth(nth)
            .map(|o| (o.span.start_line, o.span.start_col))
            .unwrap_or_else(|| panic!("missing occurrence {name} kind={kind:?} qual={qual:?}"))
    }

    fn resolve_occ(
        idx: &WorkspaceIndex,
        fid: knav_index::FileId,
        name: &str,
        kind: Option<knav_syntax::OccKind>,
        qual: Option<&str>,
        nth: usize,
        mode: ResolveMode,
    ) -> Option<ResolvedTarget> {
        let (line, col) = occ_pos(idx, fid, name, kind, qual, nth);
        resolve_at_with_mode(idx, fid, line, col, mode)
    }

    fn local_type(
        idx: &WorkspaceIndex,
        fid: knav_index::FileId,
        name: &str,
    ) -> Option<TypeExpr> {
        let file = idx.file(fid);
        let lb = file.summary.locals.iter().rev().find(|l| l.name == name)?;
        let enclosing = file
            .summary
            .decls
            .iter()
            .enumerate()
            .filter(|(_, d)| d.full_span.contains_byte(lb.decl_span.start_byte))
            .min_by_key(|(_, d)| d.full_span.len())
            .map(|(i, _)| i as u32);
        resolve::infer_local_binding_type(idx, fid, lb, enclosing, 0)
    }

    /// #113: star projections erase to `Any?` instead of leaking the literal `*`.
    #[test]
    fn star_projection_members_erase_to_any() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Box<out T>(val value: T)
fun use(b: Box<*>) {
    val sv = b.value
    sv.toString()
}
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "kotlin.Any",
                BinaryClassKind::Class,
                vec![
                    mk_binary_member("toString", true, None, &[], &[], "String"),
                    mk_binary_member("hashCode", true, None, &[], &[], "Int"),
                ],
            )],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let ty = local_type(&idx, fid, "sv").expect("sv inferred type");
        assert_eq!(ty.simple_base(), "Any");
        assert!(ty.nullable, "star projection should be Any?: {}", ty.format());
        assert!(!ty.format().contains('*'));
        assert_eq!(TypeExpr::parse("*").format(), "Any?");
        assert_eq!(
            TypeExpr::parse("List<*>").unwrap_element_type().unwrap().format(),
            "Any?"
        );
        assert_eq!(
            TypeExpr::parse("Map<*, *>").unwrap_element_type().unwrap().format(),
            "Any?"
        );
        match resolve_occ(
            &idx,
            fid,
            "toString",
            Some(knav_syntax::OccKind::MemberCall),
            Some("sv"),
            0,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::BinarySymbol { member_name, .. }) => {
                assert_eq!(member_name.as_deref(), Some("toString"))
            }
            other => panic!("expected Any.toString, got {other:?}"),
        }
    }

    /// #69: an explicit receiver argument counts toward the arity of `Receiver.() -> A`.
    #[test]
    fn receiver_function_type_call_counts_receiver_arity() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Rec
fun call(fa: Rec.() -> Int) {
    fa(Rec())
}
fun call2(fb: Rec.(Int) -> String) {
    fb(Rec(), 1)
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for name in ["fa", "fb"] {
            match resolve_occ(
                &idx,
                fid,
                name,
                Some(knav_syntax::OccKind::Call),
                None,
                0,
                ResolveMode::Lenient,
            ) {
                Some(ResolvedTarget::LocalVar { name: n, .. }) => assert_eq!(n, name),
                other => panic!("expected local {name}, got {other:?}"),
            }
        }
    }

    /// #57: member access on function-type sugar (`cb.invoke(1)`, `cb?.invoke()`) must resolve
    /// through the JVM `FunctionN` interface exactly like an explicit `Function1<Int, Unit>`.
    #[test]
    fn function_type_sugar_receiver_resolves_invoke_member() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
fun g(cb: (Int) -> Unit, f1: Function1<Int, Unit>) {
    cb.invoke(1)
    f1.invoke(1)
}
fun h(cb: (() -> Unit)?) {
    cb?.invoke()
}
fun multi(cb: (String, Int) -> Boolean) {
    cb.invoke("x", 1)
}
fun withReceiver(block: Receiver.(Int) -> String) {
    block.invoke(Receiver(), 1)
}
class Receiver
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class(
                    "kotlin.Function0",
                    BinaryClassKind::Interface,
                    vec![mk_binary_member("invoke", true, None, &[], &[], "R")],
                ),
                mk_binary_class(
                    "kotlin.Function1",
                    BinaryClassKind::Interface,
                    vec![mk_binary_member(
                        "invoke",
                        true,
                        None,
                        &[("p1", "P1")],
                        &[false],
                        "R",
                    )],
                ),
                mk_binary_class(
                    "kotlin.Function2",
                    BinaryClassKind::Interface,
                    vec![mk_binary_member(
                        "invoke",
                        true,
                        None,
                        &[("p1", "P1"), ("p2", "P2")],
                        &[false, false],
                        "R",
                    )],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        // `(Int) -> Unit` (nth 0), `Function1<Int, Unit>` control (qualifier f1),
        // nullable `(() -> Unit)?` (nth 1), `(String, Int) -> Boolean` (nth 2), and
        // `Receiver.(Int) -> String` (nth 3) all expose `invoke`.
        let cases: [(Option<&str>, usize, &str); 5] = [
            (Some("cb"), 0, "(Int) -> Unit"),
            (Some("f1"), 0, "Function1<Int, Unit> control"),
            (Some("cb"), 1, "(() -> Unit)?"),
            (Some("cb"), 2, "(String, Int) -> Boolean"),
            (Some("block"), 0, "Receiver.(Int) -> String"),
        ];
        for (qual, nth, label) in cases {
            match resolve_occ(
                &idx,
                fid,
                "invoke",
                Some(knav_syntax::OccKind::MemberCall),
                qual,
                nth,
                ResolveMode::Lenient,
            ) {
                Some(ResolvedTarget::BinarySymbol {
                    member_name: Some(m),
                    ..
                }) => assert_eq!(m, "invoke", "{label}"),
                other => panic!("expected invoke for {label}, got {other:?}"),
            }
        }
    }

    /// #62: kotlinx.serialization's compiler plugin synthesizes `serializer()` and `Companion`
    /// on `@Serializable` classes (no source declaration exists), while other classes get
    /// nothing and the synthetic member is never renameable.
    #[test]
    fn serializable_class_synthesizes_serializer_member() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
import kotlinx.serialization.Serializable

@Serializable
data class Settings(val host: String)

class Other(val host: String)

fun use() {
    Settings.serializer()
    Settings.Companion
    Other.serializer()
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "serializer",
            Some(knav_syntax::OccKind::MemberCall),
            Some("Settings"),
            0,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "Settings")
            }
            other => panic!("expected Settings.serializer(), got {other:?}"),
        }
        match resolve_occ(
            &idx,
            fid,
            "Companion",
            Some(knav_syntax::OccKind::MemberAccess),
            Some("Settings"),
            0,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "Settings")
            }
            other => panic!("expected Settings.Companion, got {other:?}"),
        }
        assert!(
            resolve_occ(
                &idx,
                fid,
                "serializer",
                Some(knav_syntax::OccKind::MemberCall),
                Some("Other"),
                0,
                ResolveMode::Lenient,
            )
            .is_none(),
            "non-@Serializable classes must not synthesize serializer()"
        );
        let (line, col) = occ_pos(
            &idx,
            fid,
            "serializer",
            Some(knav_syntax::OccKind::MemberCall),
            Some("Settings"),
            0,
        );
        let err = can_rename_at(&idx, fid, line, col)
            .expect_err("synthesized serializer must not be renameable");
        assert!(err.contains("synthesized"), "{err}");
    }

    /// #71: `nullable ?: fallback` infers the non-null left type, never an unrelated global.
    #[test]
    fn elvis_initializer_infers_non_null_receiver() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Account { val id: String = "a" }
class Other { val id: Int = 0 }
class Holder {
    val account: Account? = null
    fun f() {
        val a = account ?: return
        println(a.id)
        val b = account ?: Other()
        println(b.id)
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for local in ["a", "b"] {
            let ty = local_type(&idx, fid, local).expect("elvis local type");
            assert_eq!(ty.simple_base(), "Account", "{local}: {}", ty.format());
            assert!(!ty.nullable, "{local} should be non-null: {}", ty.format());
            match resolve_occ(
                &idx,
                fid,
                "id",
                Some(knav_syntax::OccKind::MemberAccess),
                Some(local),
                0,
                ResolveMode::Lenient,
            ) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).fqn, "p.Account.id")
                }
                other => panic!("expected Account.id for {local}, got {other:?}"),
            }
        }
    }

    /// #68: a bean-getter alias must never shadow an exact same-package declaration.
    #[test]
    fn bean_getter_fallback_does_not_shadow_real_declarations() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Option {
    fun isNone(): Boolean = true
    fun f() { println(None) }
}
object None
class Result {
    companion object { val failure: Result = Result() }
    fun isFailure(): Boolean = false
    fun g() { println(failure) }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "None",
            Some(knav_syntax::OccKind::SimpleRef),
            None,
            0,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).fqn, "p.None"),
            other => panic!("None must resolve to p.None, got {other:?}"),
        }
        match resolve_occ(
            &idx,
            fid,
            "failure",
            Some(knav_syntax::OccKind::SimpleRef),
            None,
            0,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "failure")
            }
            other => panic!("failure must resolve to the companion property, got {other:?}"),
        }
    }

    /// #70: Strict mode resolves `it.member()` inside `also { }` exactly like Lenient.
    #[test]
    fn strict_resolves_implicit_it_of_also() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Option {
    fun isNone(): Boolean = true
    fun f() { also { it.isNone() } }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let strict = resolve_occ(
            &idx,
            fid,
            "isNone",
            Some(knav_syntax::OccKind::MemberCall),
            Some("it"),
            0,
            ResolveMode::Strict,
        );
        let lenient = resolve_occ(
            &idx,
            fid,
            "isNone",
            Some(knav_syntax::OccKind::MemberCall),
            Some("it"),
            0,
            ResolveMode::Lenient,
        );
        match (strict, lenient) {
            (Some(ResolvedTarget::WorkspaceDecl(a)), Some(ResolvedTarget::WorkspaceDecl(b))) => {
                assert_eq!(a, b);
                assert_eq!(idx.decl(a).fqn, "p.Option.isNone");
            }
            other => panic!("Strict/Lenient mismatch for also {{ it.isNone() }}: {other:?}"),
        }
    }

    /// #48: local function calls resolve, so references/rename include every call site.
    #[test]
    fn local_function_calls_resolve_and_rename() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
fun host(): Int {
    fun compute(a: Int): Int = a + 1
    return compute(1)
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "compute",
            Some(knav_syntax::OccKind::Call),
            None,
            0,
            ResolveMode::Strict,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "compute")
            }
            other => panic!("local function call unresolved: {other:?}"),
        }
        let (line, col) = occ_pos(
            &idx,
            fid,
            "compute",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let edits = plan_rename(&idx, fid, line, col, "compute2").expect("rename local fn");
        assert!(edits.len() >= 2, "rename missed call site: {edits:?}");
        assert!(
            edits.iter().any(|e| e.new_text == "compute2" && e.span.start_line != line),
            "rename did not touch the call site: {edits:?}"
        );
    }

    /// #458 (1): a local `fun` is block-scoped: it is invisible after its block, and a later
    /// sibling-block declaration never shadows an earlier visible one.
    #[test]
    fn local_function_is_block_scoped() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

fun use(): Int {
    if (true) { fun helper() = 1 }
    return helper()
}

fun g() = 1

fun h(): Int {
    if (false) { fun g() = 2 }
    return g()
}

fun k(): Int {
    if (false) { fun g() = 2; return g() }
    return 0
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let helper = resolve_occ(
            &idx,
            fid,
            "helper",
            Some(knav_syntax::OccKind::Call),
            None,
            0,
            ResolveMode::Strict,
        );
        assert!(
            helper.is_none(),
            "out-of-block local function must not resolve: {helper:?}"
        );
        for (nth, expected) in [(0, "p.g"), (1, "p.k.g")] {
            match resolve_occ(
                &idx,
                fid,
                "g",
                Some(knav_syntax::OccKind::Call),
                None,
                nth,
                ResolveMode::Strict,
            ) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).fqn, expected, "g call #{nth}")
                }
                other => panic!("g call #{nth} unresolved: {other:?}"),
            }
        }
    }

    /// #458 (2): a local class captures the enclosing dispatch receiver (`this`), while a
    /// non-`inner` nested class still does not.
    #[test]
    fn local_class_keeps_enclosing_dispatch_receiver() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Host {
    val x = 1
    fun f(): Int {
        class Local { fun h() = x }
        return Local().h()
    }
}

class Outer {
    val y = 1
    class Nested { fun n() = y }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "x",
            Some(knav_syntax::OccKind::SimpleRef),
            None,
            0,
            ResolveMode::Strict,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Host.x")
            }
            other => panic!("local class lost enclosing this: {other:?}"),
        }
        let nested = resolve_occ(
            &idx,
            fid,
            "y",
            Some(knav_syntax::OccKind::SimpleRef),
            None,
            0,
            ResolveMode::Strict,
        );
        assert!(
            nested.is_none(),
            "non-inner nested class must not capture Outer.this: {nested:?}"
        );
    }

    /// #66: labeled `this@Label` references resolve to their labeled declaration/receiver.
    #[test]
    fn labeled_this_references_resolve() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Outer {
    inner class Inner {
        fun f() {
            println(this@Outer)
            println(this@Inner)
        }
    }
    fun g() { println(this@Outer) }
}
fun String.ext() { println(this@ext) }
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for (label, expected) in [
            ("this@Outer", "p.Outer"),
            ("this@Inner", "p.Outer.Inner"),
            ("this@ext", "p.ext"),
        ] {
            match resolve_occ(
                &idx,
                fid,
                label,
                Some(knav_syntax::OccKind::SimpleRef),
                None,
                0,
                ResolveMode::Lenient,
            ) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).fqn, expected, "{label}")
                }
                other => panic!("{label} unresolved: {other:?}"),
            }
        }
    }

    /// #459 (1): a bare `this@<lambdaLabel>` resolves to the lambda receiver type, like the
    /// qualified `this@parZip.member` form already does.
    #[test]
    fn bare_this_at_lambda_label_resolves_to_receiver_type() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Scope { fun launch() {} }

fun parZip(block: Scope.() -> Unit) { block(Scope()) }

fun use() {
    parZip {
        this@parZip.launch()
        val s = this@parZip
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "this@parZip",
            Some(knav_syntax::OccKind::SimpleRef),
            None,
            1,
            ResolveMode::Strict,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Scope")
            }
            other => panic!("bare this@parZip unresolved: {other:?}"),
        }
    }

    /// #459 (2): `super` skips interface supertypes (both the constructor delegation and the
    /// receiver-inference path).
    #[test]
    fn super_skips_interface_supertypes() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

interface Marker

open class Base(val n: Int)

class Sub : Marker, Base(1) {
    constructor() : super(2)
    fun get(): Int = super.n
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "super",
            Some(knav_syntax::OccKind::Call),
            None,
            0,
            ResolveMode::Strict,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Base")
            }
            other => panic!("super delegation unresolved: {other:?}"),
        }
        match resolve_occ(
            &idx,
            fid,
            "n",
            Some(knav_syntax::OccKind::MemberAccess),
            Some("super"),
            0,
            ResolveMode::Strict,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Base.n")
            }
            other => panic!("super.n unresolved: {other:?}"),
        }
    }

    /// #459 (3): an import naming a companion member or a companion-nested type through the
    /// class name (`import pkg.Cls.member`) resolves for workspace owners.
    #[test]
    fn import_through_workspace_class_name_resolves_companion_members() {
        let (_tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/probe/Cls.kt",
                r#"package probe

class Cls {
    companion object {
        const val cmember = 1
        class Helper
    }
}
"#,
            ),
            (
                "app/src/main/kotlin/use/Use.kt",
                r#"package use

import probe.Cls
import probe.Cls.cmember
import probe.Cls.Helper

fun f(): Int = cmember

fun g(h: Cls.Helper) {}
"#,
            ),
        ]);
        let fid = idx
            .path_to_file
            .iter()
            .find(|(p, _)| p.to_string_lossy().ends_with("Use.kt"))
            .map(|(_, id)| *id)
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "cmember",
            Some(knav_syntax::OccKind::ImportRef),
            None,
            0,
            ResolveMode::Strict,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "probe.Cls.Companion.cmember")
            }
            other => panic!("companion member import unresolved: {other:?}"),
        }
        match resolve_occ(
            &idx,
            fid,
            "Helper",
            Some(knav_syntax::OccKind::ImportRef),
            None,
            0,
            ResolveMode::Strict,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "probe.Cls.Companion.Helper")
            }
            other => panic!("companion nested type import unresolved: {other:?}"),
        }
        match resolve_occ(
            &idx,
            fid,
            "Helper",
            Some(knav_syntax::OccKind::TypeRef),
            Some("Cls"),
            0,
            ResolveMode::Strict,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "probe.Cls.Companion.Helper")
            }
            other => panic!("companion nested type in type position unresolved: {other:?}"),
        }
    }

    /// #165: `this@Label` occurrences belong to the references of the labeled type/extension,
    /// and rename rewrites ONLY the label suffix (never the `this@` prefix).
    #[test]
    fn labeled_this_is_referenced_and_renamed_by_label_only() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Outer {
    inner class Inner {
        fun f(): Outer = this@Outer
        fun g(): Inner = this@Inner
        fun h(): Int = this@Outer.member
    }
    fun member(): Int = 1
}
fun String.ext(): String = this@ext
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();

        // Both the bare `this@Outer` and the `this@Outer` qualifier of `this@Outer.member`
        // are emitted as occurrences with a span covering exactly `this@Outer`.
        // Both the bare `this@Outer` and the `this@Outer` qualifier of `this@Outer.member`
        // are emitted as occurrences whose span covers only the label `Outer` (#165).
        let outer_spans: Vec<_> = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "this@Outer")
            .map(|o| o.span)
            .collect();
        assert_eq!(outer_spans.len(), 2, "expected bare + qualified this@Outer");
        for span in &outer_spans {
            let text = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/A.kt")).unwrap();
            assert_eq!(
                &text[span.start_byte as usize..span.end_byte as usize],
                "Outer",
                "labeled this occurrence must span only the label"
            );
        }

        let (line, col) = occ_pos(
            &idx,
            fid,
            "Outer",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let refs = find_references(&idx, fid, line, col, true);
        for span in &outer_spans {
            assert!(
                refs.iter().any(|r| r.span == *span),
                "references missed this@Outer at {span:?}: {refs:?}"
            );
        }

        let edits = plan_rename(&idx, fid, line, col, "Renamed").expect("rename Outer");
        for span in &outer_spans {
            assert!(
                edits
                    .iter()
                    .any(|e| e.span == *span && e.new_text == "Renamed"),
                "rename must replace exactly the label of this@Outer: {edits:?}"
            );
        }

        // Extension function label: `this@ext` references/renames `fun String.ext`.
        let ext_span = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "this@ext")
            .map(|o| o.span)
            .expect("this@ext occurrence");
        let (eline, ecol) = occ_pos(
            &idx,
            fid,
            "ext",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let erefs = find_references(&idx, fid, eline, ecol, true);
        assert!(
            erefs.iter().any(|r| r.span == ext_span),
            "references missed this@ext: {erefs:?}"
        );
        let eedits = plan_rename(&idx, fid, eline, ecol, "ext2").expect("rename ext");
        assert!(
            eedits
                .iter()
                .any(|e| e.span == ext_span && e.new_text == "ext2"),
            "rename must replace exactly the label of this@ext: {eedits:?}"
        );
    }

    /// #165 (NowInAndroid): `this@Outer` inside a MEMBER EXTENSION of `Outer` (the
    /// `Synchronizer` shape) must belong to `Outer`'s references and rename only its label.
    #[test]
    fn labeled_this_in_member_extension_is_referenced() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
interface Synchronizer {
    suspend fun Syncable.sync() = this@sync.syncWith(this@Synchronizer)
}
interface Syncable {
    suspend fun syncWith(synchronizer: Synchronizer): Boolean
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();

        let label_span = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "this@Synchronizer")
            .map(|o| o.span)
            .expect("this@Synchronizer occurrence");
        // The occurrence span is the label itself, not the `this@` syntax: references and
        // rename both target it, matching the completeness oracle's word hit (#165).
        let src = std::fs::read_to_string(tmp.path().join("app/src/main/kotlin/p/A.kt")).unwrap();
        assert_eq!(
            &src[label_span.start_byte as usize..label_span.end_byte as usize],
            "Synchronizer",
            "this@Synchronizer occurrence must span only the label"
        );

        // It Strict-resolves to the interface...
        match resolve_occ(
            &idx,
            fid,
            "this@Synchronizer",
            Some(knav_syntax::OccKind::SimpleRef),
            None,
            0,
            ResolveMode::Strict,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Synchronizer")
            }
            other => panic!("this@Synchronizer unresolved in Strict mode: {other:?}"),
        }

        // ...and references/rename on the interface must include it.
        let (line, col) = occ_pos(
            &idx,
            fid,
            "Synchronizer",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let refs = find_references(&idx, fid, line, col, true);
        assert!(
            refs.iter().any(|r| r.span == label_span),
            "references missed this@Synchronizer at {label_span:?}: {refs:?}"
        );
        let edits = plan_rename(&idx, fid, line, col, "Sync").expect("rename Synchronizer");
        assert!(
            edits
                .iter()
                .any(|e| e.span == label_span && e.new_text == "Sync"),
            "rename must replace exactly the label of this@Synchronizer: {edits:?}"
        );
    }

    /// #114: `this(...)` / `super(...)` constructor delegation keywords are references.
    #[test]
    fn constructor_delegation_keywords_resolve() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Person(val name: String) {
    val age: Int
    constructor(name: String, age: Int) : this(name) {
        this.age = age
    }
}
open class B0 { constructor(x: Int) {} constructor() {} }
class S0 : B0 {
    constructor(y: Int) : super(y)
    constructor() : super()
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "this",
            Some(knav_syntax::OccKind::Call),
            None,
            0,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).name, "Person"),
            other => panic!("this(...) delegation unresolved: {other:?}"),
        }
        for nth in [0, 1] {
            match resolve_occ(
                &idx,
                fid,
                "super",
                Some(knav_syntax::OccKind::Call),
                None,
                nth,
                ResolveMode::Lenient,
            ) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).name, "B0")
                }
                other => panic!("super(...) delegation {nth} unresolved: {other:?}"),
            }
        }
    }

    /// I1: `super(...)` / `this(...)` constructor delegation sites are references to the
    /// delegated type, so `findReferences` on that type must include them (Java & Kotlin).
    #[test]
    fn constructor_delegation_sites_are_references() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/java/p/Base.java",
                r#"package p;
public class Base {
    public Base(int x) {}
}
"#,
            ),
            (
                "app/src/main/java/p/Sub.java",
                r#"package p;
public class Sub extends Base {
    public Sub(int x) {
        super(x);
    }
}
"#,
            ),
            (
                "app/src/main/kotlin/p/K.kt",
                r#"package p
open class KBase { constructor(x: Int) {} constructor() {} }
class KSub : KBase {
    constructor(y: Int) : super(y)
    constructor() : super()
}
class KThis {
    constructor(x: Int) {}
    constructor() : this(0)
}
"#,
            ),
        ]);
        let sub = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/Sub.java"))
            .unwrap();
        let kt = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/K.kt"))
            .unwrap();

        let assert_delegation_is_reference =
            |fid, name: &str, nth: usize, owner: &str| -> knav_syntax::TextSpan {
                let (line, col) =
                    occ_pos(&idx, fid, name, Some(knav_syntax::OccKind::Call), None, nth);
                let occ_span = idx
                    .file(fid)
                    .summary
                    .occurrences
                    .iter()
                    .filter(|o| o.name == name && o.kind == knav_syntax::OccKind::Call)
                    .nth(nth)
                    .unwrap()
                    .span;
                let target = resolve_at_with_mode(&idx, fid, line, col, ResolveMode::Strict)
                    .unwrap_or_else(|| panic!("{name}(...) {nth} unresolved in {fid:?}"));
                let ResolvedTarget::WorkspaceDecl(d) = target else {
                    panic!("{name}(...) {nth} did not resolve to a workspace decl: {target:?}");
                };
                assert_eq!(idx.decl(d).name, owner);
                let refs = find_references(&idx, fid, line, col, false);
                assert!(
                    refs.iter().any(|r| r.file_id == Some(fid) && r.span == occ_span),
                    "{name}(...) at {occ_span:?} missing from references of {owner}: {refs:?}"
                );
                occ_span
            };

        let java_super = assert_delegation_is_reference(sub, "super", 0, "Base");
        let kotlin_super = assert_delegation_is_reference(kt, "super", 0, "KBase");
        let kotlin_this = assert_delegation_is_reference(kt, "this", 0, "KThis");

        // Rename must never rewrite the delegation keyword itself (`super`/`this` are not the
        // type's name) even though the sites are now references of the type.
        let base = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/Base.java"))
            .unwrap();
        let (line, col) =
            occ_pos(&idx, base, "Base", Some(knav_syntax::OccKind::DeclName), None, 0);
        let edits = plan_rename(&idx, base, line, col, "RenamedBase").expect("class rename");
        assert!(
            !edits
                .iter()
                .any(|e| e.path == idx.file(sub).path && e.span == java_super),
            "rename rewrote the super(...) keyword: {edits:?}"
        );

        let k_this = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/K.kt"))
            .unwrap();
        let (line, col) =
            occ_pos(&idx, k_this, "KThis", Some(knav_syntax::OccKind::DeclName), None, 0);
        let edits = plan_rename(&idx, k_this, line, col, "RenamedThis").expect("class rename");
        for span in [kotlin_super, kotlin_this] {
            assert!(
                !edits.iter().any(|e| e.path == idx.file(k_this).path && e.span == span),
                "rename rewrote a constructor delegation keyword at {span:?}: {edits:?}"
            );
        }
    }

    /// #111: operator conventions (`plus`, `get`, `compareTo`, `unaryMinus`, `iterator`/`next`)
    /// are inferred from their convention member's result type.
    #[test]
    fn operator_convention_results_are_inferred() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Vec(val x: Int, val y: Int) {
    operator fun plus(o: Vec): Vec = this
    operator fun get(i: Int): Int = i
    operator fun compareTo(o: Vec): Int = 0
    operator fun unaryMinus(): Vec = this
    operator fun iterator(): Iter = Iter()
}
class Iter {
    fun hasNext(): Boolean = false
    fun next(): Int = 0
}
fun Int.describe(): String = "i"
fun Boolean.flip(): Boolean = !this
fun use(a: Vec, b: Vec) {
    val c = a + b
    val d = a[0]
    val f = a < b
    val g = -a
    for (item in a) {
        item.describe()
    }
    c.y
    d.describe()
    f.flip()
    g.x
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for (local, expected) in [
            ("c", "Vec"),
            ("d", "Int"),
            ("f", "Boolean"),
            ("g", "Vec"),
            ("item", "Int"),
        ] {
            let ty = local_type(&idx, fid, local)
                .unwrap_or_else(|| panic!("{local} type not inferred"));
            assert_eq!(ty.simple_base(), expected, "{local}: {}", ty.format());
        }
        for (member, qual, expected) in [
            ("y", "c", "y"),
            ("describe", "d", "describe"),
            ("flip", "f", "flip"),
            ("x", "g", "x"),
        ] {
            match resolve_occ(
                &idx,
                fid,
                member,
                None,
                Some(qual),
                0,
                ResolveMode::Lenient,
            ) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).name, expected, "{qual}.{member}")
                }
                other => panic!("{qual}.{member} unresolved: {other:?}"),
            }
        }
    }

    /// #75: the backward qualifier scanner must be UTF-8-safe when a non-ASCII identifier
    /// immediately precedes `<...>` or `@label` (previously panicked on a non-char boundary).
    #[test]
    fn qualifier_scanner_is_utf8_safe_before_angle_and_at() {
        // `ééé<Int>(` -- the `super` lookback is 5 bytes wide, which used to land inside `é`.
        // Non-ASCII identifier bytes are now consumed as a whole segment (#324), so the scanner
        // returns the complete `ééé` receiver instead of splitting a multi-byte character.
        let chain = crate::completion::scan_qualifier_chain_backward("ééé<Int>(", 11);
        assert_eq!(chain, vec!["ééé".to_string()]);
        // `éés@x(` -- the `this@` lookback is 4 bytes wide, which used to land inside `é`.
        let chain = crate::completion::scan_qualifier_chain_backward("éés@x(", 7);
        assert_eq!(chain, vec!["x".to_string()]);
        // Sanity: ASCII forms still work.
        assert_eq!(
            crate::completion::scan_qualifier_chain_backward("super<Base>(", 11),
            vec!["super<Base>".to_string()]
        );
        assert_eq!(
            crate::completion::scan_qualifier_chain_backward("this@Outer.x(", 12),
            vec!["this@Outer".to_string(), "x".to_string()]
        );
    }

    fn decl_named(
        idx: &WorkspaceIndex,
        fid: knav_index::FileId,
        name: &str,
        nth: usize,
    ) -> knav_index::DeclId {
        idx.file(fid)
            .summary
            .decls
            .iter()
            .enumerate()
            .filter(|(_, d)| d.name == name)
            .nth(nth)
            .map(|(i, _)| knav_index::DeclId {
                file: fid,
                idx: i as u32,
            })
            .unwrap_or_else(|| panic!("missing declaration {name}#{nth}"))
    }

    /// #117: `actual typealias Clock = RealClock` unifies Clock/RealClock members, and
    /// `actual class Widget` is an implementation of `expect class Widget`.
    #[test]
    fn kmp_actual_typealias_and_actual_members_unify() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/commonMain/kotlin/p/Clock.kt",
                r#"package p

expect class Clock {
    fun tick(): Long
}

fun readClock(c: Clock): Long = c.tick()

expect class Widget {
    fun draw(): String
}
"#,
            ),
            (
                "app/src/jvmMain/kotlin/p/ClockJvm.kt",
                r#"package p

class RealClock {
    fun tick(): Long = 7L
}

actual typealias Clock = RealClock

actual class Widget {
    actual fun draw(): String = "w"
}
"#,
            ),
        ]);
        let common = idx
            .file_id_for_path(&tmp.path().join("app/src/commonMain/kotlin/p/Clock.kt"))
            .unwrap();
        let jvm = idx
            .file_id_for_path(&tmp.path().join("app/src/jvmMain/kotlin/p/ClockJvm.kt"))
            .unwrap();
        let expect_tick = decl_named(&idx, common, "tick", 0);
        let real_tick = decl_named(&idx, jvm, "tick", 0);
        let expect_draw = decl_named(&idx, common, "draw", 0);
        let actual_draw = decl_named(&idx, jvm, "draw", 0);

        assert!(
            find_implementations_for_decl(&idx, expect_tick).contains(&real_tick),
            "expect Clock.tick must be implemented by RealClock.tick"
        );
        let refs = find_references_for_decl(&idx, real_tick, false);
        assert!(
            refs.iter().any(|r| r.file_id == Some(common)),
            "RealClock.tick references must include commonMain c.tick(): {refs:?}"
        );
        assert!(
            find_implementations_for_decl(&idx, expect_draw).contains(&actual_draw),
            "expect Widget.draw must be implemented by actual Widget.draw"
        );
    }

    /// #118: hierarchy and implementation on a typealias follow the alias target.
    #[test]
    fn typealias_root_hierarchy_and_implementations_follow_target() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Alias.kt",
            r#"package p

interface Named {
    fun render(): String
}

typealias NamedAlias = Named

class AliasNamed : NamedAlias {
    override fun render(): String = "a"
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Alias.kt"))
            .unwrap();
        let named = decl_named(&idx, fid, "Named", 0);
        let alias = decl_named(&idx, fid, "NamedAlias", 0);
        let alias_named = decl_named(&idx, fid, "AliasNamed", 0);

        assert!(
            type_hierarchy_supertypes(&idx, alias).contains(&named),
            "typealias supertypes must expand to Named"
        );
        assert!(
            type_hierarchy_subtypes(&idx, alias).contains(&alias_named),
            "typealias subtypes must include AliasNamed"
        );
        assert!(
            find_implementations_for_decl(&idx, alias)
                .iter()
                .any(|d| idx.decl(*d).name == "render"),
            "typealias implementations must include Named.render overrides"
        );
    }

    /// #162: binary `@Metadata` typealiases expand during resolution, including generic
    /// substitution in function types (`typealias CtxContent<T> = T.() -> Unit`).
    #[test]
    fn binary_typealias_expands_in_dispatch_scope() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
import com.lib.RowScopeAlias
import com.lib.Wrapper
import com.lib.WithCtx

fun use() {
    Wrapper {
        Modifier.weight(1f)
    }
    WithCtx {
        Modifier.weight(1f)
    }
}

fun useAlias(x: RowScopeAlias) {
    x.apply {
        Modifier.weight(1f)
    }
}
"#,
        )]);
        let mut wrapper_facade = mk_binary_class(
            "com.lib.WrapperKt",
            BinaryClassKind::FileFacade,
            vec![mk_binary_member(
                "Wrapper",
                true,
                None,
                &[("content", "RowContent")],
                &[],
                "Unit",
            )],
        );
        wrapper_facade.typealiases = vec![
            BinaryTypeAlias {
                name: "RowContent".to_string(),
                target: "androidx.compose.foundation.layout.RowScope.() -> Unit".to_string(),
                type_params: Vec::new(),
            },
            BinaryTypeAlias {
                name: "RowScopeAlias".to_string(),
                target: "androidx.compose.foundation.layout.RowScope".to_string(),
                type_params: Vec::new(),
            },
        ];
        let mut ctx_facade = mk_binary_class(
            "com.lib.WithCtxKt",
            BinaryClassKind::FileFacade,
            vec![mk_binary_member(
                "WithCtx",
                true,
                None,
                &[("content", "CtxContent<RowScope>")],
                &[],
                "Unit",
            )],
        );
        ctx_facade.typealiases = vec![BinaryTypeAlias {
            name: "CtxContent".to_string(),
            target: "T.() -> Unit".to_string(),
            type_params: vec!["T".to_string()],
        }];
        add_binary_classes(
            &mut idx,
            vec![
                wrapper_facade,
                ctx_facade,
                mk_binary_class(
                    "androidx.compose.foundation.layout.RowScope",
                    BinaryClassKind::Interface,
                    vec![mk_binary_member(
                        "weight",
                        true,
                        Some("androidx.compose.ui.Modifier"),
                        &[("weight", "Float")],
                        &[],
                        "androidx.compose.ui.Modifier",
                    )],
                ),
                mk_binary_class("androidx.compose.ui.Modifier", BinaryClassKind::Class, vec![]),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        for nth in 0..3 {
            match resolve_occ(
                &idx,
                fid,
                "weight",
                Some(knav_syntax::OccKind::MemberCall),
                Some("Modifier"),
                nth,
                ResolveMode::Lenient,
            ) {
                Some(ResolvedTarget::BinarySymbol { fqn, member_name, ..}) => {
                    assert_eq!(fqn, "androidx.compose.foundation.layout.RowScope");
                    assert_eq!(member_name.as_deref(), Some("weight"));
                }
                other => panic!("expected RowScope.weight via binary typealias, got {other:?}"),
            }
        }
    }

    /// #262: the inferred type of a binary member call must be the return type of the
    /// overload resolution actually picked (`member_index`), not the first same-named member.
    /// `pick` is a member extension listed before the regular `pick(): Int`, so the name-only
    /// re-lookup would wrongly infer `String`.
    #[test]
    fn binary_member_return_type_uses_resolved_overload_identity() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p

fun probe(h: p.Holder) {
    val v = h.pick()
    v.inc()
}
"#,
        )]);
        let holder = mk_binary_class(
            "p.Holder",
            BinaryClassKind::Class,
            vec![
                // Member extension (`Holder.pick`) listed first: never a regular member of
                // `Holder`, so lookup skips it and selects the `pick(): Int` below.
                mk_binary_member("pick", true, Some("p.Holder"), &[], &[], "kotlin.String"),
                mk_binary_member("pick", true, None, &[], &[], "kotlin.Int"),
            ],
        );
        let int = mk_binary_class(
            "kotlin.Int",
            BinaryClassKind::Class,
            vec![mk_binary_member("inc", true, None, &[], &[], "kotlin.Int")],
        );
        add_binary_classes(&mut idx, vec![holder, int]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        let ty = local_type(&idx, fid, "v").expect("v inferred");
        assert_eq!(ty.simple_base(), "Int", "v must be Int: {}", ty.format());
    }

    /// #263: a workspace class extending a generic binary supertype
    /// (`class Strings : Box<String>()`) must bind the supertype's type parameters along the
    /// supertype path before substituting an inherited member's return type (`Box.get(): T`).
    #[test]
    fn workspace_subclass_binds_binary_supertype_type_arguments() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p

class Strings : com.lib.Box<String>() {
    fun probeInherited() {
        val u = get(0)
        u.length
    }
}

fun probe(s: Strings) {
    val v = s.get(0)
    v.length
}
"#,
        )]);
        let mut box_ = mk_binary_class(
            "com.lib.Box",
            BinaryClassKind::Class,
            vec![mk_binary_member(
                "get",
                true,
                None,
                &[("index", "kotlin.Int")],
                &[],
                "T",
            )],
        );
        box_.type_params = vec!["T".to_string()];
        let string = mk_binary_class(
            "kotlin.String",
            BinaryClassKind::Class,
            vec![mk_binary_member("length", false, None, &[], &[], "kotlin.Int")],
        );
        add_binary_classes(&mut idx, vec![box_, string]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        let ty = local_type(&idx, fid, "v").expect("v inferred");
        assert_eq!(ty.simple_base(), "String", "v must be String: {}", ty.format());
        let uty = local_type(&idx, fid, "u").expect("u inferred");
        assert_eq!(uty.simple_base(), "String", "u must be String: {}", uty.format());
    }

    /// #404: a binary extension receiver (`Iterable<T>.firstOrNull()`) must be unified
    /// against the workspace supertype graph instead of zipping the receiver's own
    /// arguments positionally.
    #[test]
    fn binary_extension_receiver_unifies_through_workspace_supertypes() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p

class Impl : Iterable<Pair<String, Int>>

class Box<T> : Iterable<Pair<T, Int>>

fun probe(impl: Impl, box: Box<String>) {
    val fromImpl = impl.secondOrNull()
    val fromBox = box.secondOrNull()
}
"#,
        )]);
        let mut iterable = mk_binary_class(
            "kotlin.collections.Iterable",
            BinaryClassKind::Interface,
            vec![],
        );
        iterable.type_params = vec!["T".to_string()];
        let collections = mk_binary_class(
            "kotlin.collections.CollectionsKt",
            BinaryClassKind::FileFacade,
            vec![mk_binary_member(
                "secondOrNull",
                true,
                Some("Iterable<T>"),
                &[],
                &[],
                "T?",
            )],
        );
        add_binary_classes(&mut idx, vec![iterable, collections]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        let impl_ty = local_type(&idx, fid, "fromImpl").expect("fromImpl inferred");
        assert_eq!(
            impl_ty.format(),
            "Pair<String, Int>?",
            "Impl must bind Iterable.T through its supertype"
        );
        let box_ty = local_type(&idx, fid, "fromBox").expect("fromBox inferred");
        assert_eq!(
            box_ty.format(),
            "Pair<String, Int>?",
            "Box<T> must bind T through Iterable<Pair<T, Int>>, not zip"
        );
    }

    fn active_cast_type(
        idx: &WorkspaceIndex,
        fid: knav_index::FileId,
        source: &str,
        marker: &str,
    ) -> Option<String> {
        let (line, col) = line_col_of(source, marker, 0);
        let file = idx.file(fid);
        let (_, occ) = file.summary.occurrence_at(line, col)?;
        let target = resolve_at(idx, fid, line, col)?;
        resolve::active_smart_cast(idx, fid, occ, &target).map(|sc| sc.cast_type.clone())
    }

    /// #404: a smart cast must not narrow a same-named property declared inside the branch,
    /// a mutable property, or a property with a custom getter - and it must still narrow an
    /// immutable `val` property.
    #[test]
    fn smart_cast_only_narrows_the_same_immutable_property() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Casts.kt",
            r#"package p

class Holder {
    val aVal: Any = 1
    var aVar: Any = 1
    val aCustom: Any get() = 1

    fun use() {
        if (aVal is String) { aVal.length }
        if (aVar is String) { aVar.length }
        if (aCustom is String) { aCustom.length }
    }
}

val x: Any = 1

fun probe() {
    if (x is String) {
        class Inner {
            val x: Any = 1
            fun use() = x.length
        }
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Casts.kt"))
            .unwrap();
        let file = idx.file(fid);
        let src = std::fs::read_to_string(&file.path).unwrap();
        assert_eq!(
            active_cast_type(&idx, fid, &src, "aVal.length").as_deref(),
            Some("String"),
            "an immutable val property must still be narrowed"
        );
        assert_eq!(
            active_cast_type(&idx, fid, &src, "aVar.length"),
            None,
            "a var property must never be narrowed"
        );
        assert_eq!(
            active_cast_type(&idx, fid, &src, "aCustom.length"),
            None,
            "a property with a custom getter must never be narrowed"
        );
        assert_eq!(
            active_cast_type(&idx, fid, &src, "x.length"),
            None,
            "Inner.x must not inherit the outer parameter's smart cast"
        );
    }

    /// #404: `x is Animal && x is Flyer` must prefer the later cast on equal scopes.
    #[test]
    fn smart_cast_prefers_the_later_cast_on_equal_scopes() {
        let src = r#"package p

interface Animal { fun move() }
interface Flyer { fun fly() }

fun probe(x: Any) {
    if (x is Animal && x is Flyer) {
        x.fly()
    }
}
"#;
        let (tmp, idx) =
            build_single_file(&[("app/src/main/kotlin/p/Conj.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Conj.kt"))
            .unwrap();
        assert_eq!(
            active_cast_type(&idx, fid, src, "x.fly()").as_deref(),
            Some("Flyer"),
            "the later cast of a conjunction must win on equal scopes"
        );
    }

    /// #236: binary member return types must substitute EVERY receiver type argument,
    /// not just the single-argument heuristic (`Pair.first`, `Map.Entry.value`,
    /// `Map.getValue`, `Function2.invoke`).
    #[test]
    fn binary_member_return_types_substitute_all_type_arguments() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
class Item { fun title(): String = "" }

fun usePair(p: com.lib.Pair<Item, Int>) {
    val a = p.first
    a.title()
}

fun useEntry(e: com.lib.Map.Entry<String, Item>) {
    val b = e.value
    b.title()
}

fun useGetValue(m: com.lib.Map<String, Item>) {
    val c = m.getValue("k")
    c.title()
}

fun useInvoke(cb: com.lib.Function2<Int, Int, Item>) {
    val d = cb.invoke(1, 2)
    d.title()
}
"#,
        )]);
        let mut pair = mk_binary_class(
            "com.lib.Pair",
            BinaryClassKind::Class,
            vec![
                mk_binary_member("first", false, None, &[], &[], "A"),
                mk_binary_member("second", false, None, &[], &[], "B"),
            ],
        );
        pair.type_params = vec!["A".to_string(), "B".to_string()];
        let mut entry = mk_binary_class(
            "com.lib.Map.Entry",
            BinaryClassKind::Interface,
            vec![mk_binary_member("value", false, None, &[], &[], "V")],
        );
        entry.type_params = vec!["K".to_string(), "V".to_string()];
        let map = mk_binary_class("com.lib.Map", BinaryClassKind::Interface, vec![]);
        let maps_kt = mk_binary_class(
            "com.lib.MapsKt",
            BinaryClassKind::FileFacade,
            vec![mk_binary_member(
                "getValue",
                true,
                Some("com.lib.Map<K, V>"),
                &[("key", "K")],
                &[],
                "V",
            )
            .with_type_params(&["K".to_string(), "V".to_string()])],
        );
        let mut function2 = mk_binary_class(
            "com.lib.Function2",
            BinaryClassKind::Interface,
            vec![mk_binary_member(
                "invoke",
                true,
                None,
                &[("p1", "P1"), ("p2", "P2")],
                &[],
                "R",
            )],
        );
        function2.type_params = vec![
            "P1".to_string(),
            "P2".to_string(),
            "R".to_string(),
        ];
        add_binary_classes(&mut idx, vec![pair, entry, map, maps_kt, function2]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        for local in ["a", "b", "c", "d"] {
            let ty =
                local_type(&idx, fid, local).unwrap_or_else(|| panic!("{local} inferred no type"));
            assert_eq!(ty.simple_base(), "Item", "{local}: {}", ty.format());
        }
    }

    /// #242: a binary `@Metadata` typealias referenced from a type position
    /// (`import kotlin.test.Test` + `@Test`) resolves to its target in both modes.
    #[test]
    fn binary_typealias_resolves_in_type_positions() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
import kotlin.test.Test

class Example {
    @Test fun works() {}
}
"#,
        )]);
        let junit = mk_binary_class("org.junit.Test", BinaryClassKind::Annotation, Vec::new());
        // `@file:JvmPackageName("kotlin.test.junit.annotations")` puts the JVM facade in a
        // subpackage even though the Kotlin declaration is `kotlin.test.Test`.
        let mut facade = mk_binary_class(
            "kotlin.test.junit.annotations.AnnotationsKt",
            BinaryClassKind::FileFacade,
            Vec::new(),
        );
        facade.typealiases = vec![BinaryTypeAlias {
            name: "Test".to_string(),
            target: "org.junit.Test".to_string(),
            type_params: Vec::new(),
        }];
        add_binary_classes(&mut idx, vec![junit, facade]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        for mode in [ResolveMode::Lenient, ResolveMode::Strict] {
            match resolve_occ(
                &idx,
                fid,
                "Test",
                Some(knav_syntax::OccKind::AnnotationRef),
                None,
                0,
                mode,
            ) {
                Some(ResolvedTarget::BinarySymbol { fqn, .. }) => {
                    assert_eq!(fqn, "org.junit.Test", "mode {mode:?}")
                }
                other => panic!("expected kotlin.test.Test -> org.junit.Test, got {other:?}"),
            }
        }
    }

    /// #203: a generic typealias whose RHS is a function type (or an annotated type argument)
    /// must substitute its type parameters structurally.
    #[test]
    fn generic_typealias_substitutes_inside_function_types_and_annotations() {
        let mapping = vec![("T".to_string(), "Scope".to_string())];
        let ctx = TypeExpr::parse("T.() -> Unit").substitute(&mapping);
        assert_eq!(ctx.format(), "Scope.() -> Unit");
        assert_eq!(
            ctx.function_receiver_type().map(|t| t.format()),
            Some("Scope".to_string())
        );
        assert_eq!(
            TypeExpr::parse("(T) -> Boolean").substitute(&mapping).format(),
            "(Scope) -> Boolean"
        );
        assert_eq!(
            TypeExpr::parse("Box<@JvmSuppressWildcards T>")
                .substitute(&mapping)
                .format(),
            "Box<Scope>"
        );
        // No raw substring replacement: `TreeNode` must not become `ScopeNode`.
        assert_eq!(
            TypeExpr::parse("TreeNode<T>").substitute(&mapping).format(),
            "TreeNode<Scope>"
        );

        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Probe.kt",
            r#"package p

class Scope {
    fun memberA(): Int = 1
    fun memberC(): Int = 3
    fun memberD(): Int = 4
}

typealias Ctx<T> = T.() -> Unit

fun host(block: Ctx<Scope>) {}

fun useHost() {
    host {
        memberA()
    }
}

class Box<T>(val value: T)

typealias BoxOf<T> = Box<T>

fun useBox(b: BoxOf<Scope>) {
    b.value.memberC()
}

typealias Annotated<T> = Box<@JvmSuppressWildcards T>

fun useAnnotated(a: Annotated<Scope>) {
    a.value.memberD()
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Probe.kt"))
            .unwrap();
        for member in ["memberA", "memberC", "memberD"] {
            match resolve_occ(&idx, fid, member, None, None, 0, ResolveMode::Lenient) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).name, member)
                }
                other => panic!("expected p.Scope.{member} via expanded typealias, got {other:?}"),
            }
        }
    }

    /// #204: an extension declared on a typealias receiver must be found from the underlying
    /// type (and the reverse direction must keep working).
    #[test]
    fn extension_on_typealias_receiver_matches_underlying_type() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Alias.kt",
            r#"package p

typealias Name = String

fun Name.shout(): String = this.uppercase()

fun useName(s: String): String = s.shout()

typealias Nick = String

fun String.quiet(): String = this.lowercase()

fun useQuiet(n: Nick): String = n.quiet()
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Alias.kt"))
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "shout",
            Some(knav_syntax::OccKind::MemberCall),
            Some("s"),
            0,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).name, "shout"),
            other => panic!("expected extension on typealias receiver, got {other:?}"),
        }
        // Control: extension declared on the underlying type, value typed as the alias.
        match resolve_occ(
            &idx,
            fid,
            "quiet",
            Some(knav_syntax::OccKind::MemberCall),
            Some("n"),
            0,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).name, "quiet"),
            other => panic!("expected extension on underlying receiver, got {other:?}"),
        }
    }

    /// #205: same-FQN typealiases in different KMP source sets must prefer the query file's
    /// own source set (jvmMain call must see the jvmMain alias).
    #[test]
    fn kmp_same_fqn_typealias_prefers_query_source_set() {
        assert_eq!(
            resolve::source_set_name(std::path::Path::new("/w/app/src/jvmMain/kotlin/p/X.kt")),
            Some("jvmMain")
        );
        assert_eq!(
            resolve::source_set_name(std::path::Path::new("/w/app/jvmMain/src/kotlin/p/X.kt")),
            Some("jvmMain")
        );
        assert_eq!(
            resolve::source_set_name(std::path::Path::new("/w/app/src/main/kotlin/p/X.kt")),
            Some("main")
        );
        assert_eq!(
            resolve::source_set_name(std::path::Path::new("/w/app/src/kotlin/p/X.kt")),
            None
        );
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/jvmMain/kotlin/p/PlatformJvm.kt",
                r#"package p

typealias Platform = JvmPlatform

class JvmPlatform {
    fun jvmOnly(): Int = 1
}
"#,
            ),
            (
                "app/src/androidMain/kotlin/p/PlatformAndroid.kt",
                r#"package p

typealias Platform = AndroidPlatform

class AndroidPlatform {
    fun androidOnly(): Int = 2
}
"#,
            ),
            (
                "app/src/jvmMain/kotlin/p/UsePlatform.kt",
                r#"package p

fun usePlatform(p: Platform): Int = p.jvmOnly()
"#,
            ),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/jvmMain/kotlin/p/UsePlatform.kt"))
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "jvmOnly",
            Some(knav_syntax::OccKind::MemberCall),
            Some("p"),
            0,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).name, "jvmOnly"),
            other => panic!("expected jvmMain Platform alias to win, got {other:?}"),
        }
    }

    /// #124: R references are one global namespace per resource name, not per caller module.
    #[test]
    fn android_resource_references_are_not_partitioned_by_namespace() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app", ":lib")"#)
            .unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/a")).unwrap();
        std::fs::create_dir_all(root.join("lib/src/main/kotlin/b")).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
        std::fs::create_dir_all(root.join("lib/src/main/res/values")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"android { namespace = "com.example.app" }
dependencies { implementation(project(":lib")) }
"#,
        )
        .unwrap();
        std::fs::write(
            root.join("lib/build.gradle.kts"),
            r#"android { namespace = "com.example.lib" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/values/strings.xml"),
            r#"<resources><string name="cancel">Cancel</string></resources>"#,
        )
        .unwrap();
        std::fs::write(
            root.join("lib/src/main/res/values/strings.xml"),
            r#"<resources><string name="cancel">Cancel</string></resources>"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/kotlin/a/A.kt"),
            "package a\nfun use() = R.string.cancel\n",
        )
        .unwrap();
        std::fs::write(
            root.join("lib/src/main/kotlin/b/B.kt"),
            "package b\nfun use() = R.string.cancel\n",
        )
        .unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let app = idx
            .file_id_for_path(&root.join("app/src/main/kotlin/a/A.kt"))
            .unwrap();
        let lib = idx
            .file_id_for_path(&root.join("lib/src/main/kotlin/b/B.kt"))
            .unwrap();
        let (al, ac) = occ_pos(&idx, app, "cancel", None, None, 0);
        let from_app = find_references(&idx, app, al, ac, false);
        assert!(
            from_app.iter().any(|r| r.file_id == Some(lib)),
            "references from app must include lib: {from_app:?}"
        );
        let (ll, lc) = occ_pos(&idx, lib, "cancel", None, None, 0);
        let from_lib = find_references(&idx, lib, ll, lc, false);
        assert!(
            from_lib.iter().any(|r| r.file_id == Some(app)),
            "references from lib must include app: {from_lib:?}"
        );
    }

    /// #147: `R.string.*` references must include XML usages and the values declaration.
    #[test]
    fn android_resource_references_include_xml_usages_and_declaration() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/ex/app")).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/layout")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"android { namespace = "com.ex.app" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/values/strings.xml"),
            r#"<resources><string name="app_name">App</string></resources>"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/layout/main.xml"),
            r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android" android:contentDescription="@string/app_name" />"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/AndroidManifest.xml"),
            r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android"><application android:label="@string/app_name" /></manifest>"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/kotlin/com/ex/app/Screen.kt"),
            "package com.ex.app\nval label = R.string.app_name\n",
        )
        .unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx
            .file_id_for_path(&root.join("app/src/main/kotlin/com/ex/app/Screen.kt"))
            .unwrap();
        let (line, col) = occ_pos(&idx, fid, "app_name", None, Some("R"), 0);

        let with_decl = find_references(&idx, fid, line, col, true);
        let paths: Vec<_> = with_decl.iter().map(|r| r.path.clone()).collect();
        assert!(
            paths.iter().any(|p| p.ends_with("layout/main.xml")),
            "missing layout XML usage: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.ends_with("AndroidManifest.xml")),
            "missing manifest XML usage: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.ends_with("values/strings.xml")),
            "missing values declaration: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.ends_with("Screen.kt")),
            "missing Kotlin usage: {paths:?}"
        );

        let without_decl = find_references(&idx, fid, line, col, false);
        assert!(
            !without_decl
                .iter()
                .any(|r| r.path.ends_with("values/strings.xml")),
            "declaration must be omitted: {without_decl:?}"
        );
        assert!(
            without_decl
                .iter()
                .any(|r| r.path.ends_with("layout/main.xml")),
            "XML usage must survive include_declaration=false: {without_decl:?}"
        );
    }

    /// #148: renaming a values-backed Android resource plans the declaration in every
    /// `values-*` file plus every XML and Kotlin/Java usage, scoped to the owning namespace.
    #[test]
    fn android_resource_rename_is_atomic_and_namespace_scoped() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":app", ":lib")"#,
        )
        .unwrap();
        let app_kt = root.join("app/src/main/kotlin/com/ex/app");
        let lib_kt = root.join("lib/src/main/kotlin/com/ex/lib");
        std::fs::create_dir_all(&app_kt).unwrap();
        std::fs::create_dir_all(&lib_kt).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/values-fr")).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/layout")).unwrap();
        std::fs::create_dir_all(root.join("lib/src/main/res/values")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"android { namespace = "com.ex.app" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("lib/build.gradle.kts"),
            r#"android { namespace = "com.ex.lib" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/values/strings.xml"),
            r#"<resources><string name="app_name">App</string><string name="other">Other</string></resources>"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/values-fr/strings.xml"),
            r#"<resources><string name="app_name">Appli</string></resources>"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/layout/main.xml"),
            r#"<TextView xmlns:android="http://schemas.android.com/apk/res/android" android:text="@string/app_name" android:contentDescription="@string/app_name" />"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/AndroidManifest.xml"),
            r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android"><application android:label="@string/app_name" /></manifest>"#,
        )
        .unwrap();
        std::fs::write(
            app_kt.join("Screen.kt"),
            "package com.ex.app\nimport com.ex.app.R\nval label = R.string.app_name\nval other = R.string.other\n",
        )
        .unwrap();
        std::fs::write(
            root.join("lib/src/main/res/values/strings.xml"),
            r#"<resources><string name="app_name">Lib</string></resources>"#,
        )
        .unwrap();
        std::fs::write(
            lib_kt.join("Other.kt"),
            "package com.ex.lib\nval label = R.string.app_name\n",
        )
        .unwrap();

        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&app_kt.join("Screen.kt")).unwrap();
        let (line, col) = occ_pos(&idx, fid, "app_name", None, Some("R"), 0);

        let edits = plan_rename(&idx, fid, line, col, "app_title").expect("rename app_name");
        assert!(!edits.is_empty(), "rename produced no edits");
        assert!(
            edits.iter().all(|e| !e.path.starts_with(root.join("lib"))),
            "rename leaked into another namespace: {edits:?}"
        );
        for suffix in [
            "app/src/main/res/values/strings.xml",
            "app/src/main/res/values-fr/strings.xml",
            "app/src/main/res/layout/main.xml",
            "app/src/main/AndroidManifest.xml",
            "app/src/main/kotlin/com/ex/app/Screen.kt",
        ] {
            assert!(
                edits.iter().any(|e| e.path.ends_with(suffix)),
                "missing edit for {suffix}: {edits:?}"
            );
        }
        assert!(edits.iter().all(|e| e.new_text == "app_title"));

        // Every edit must replace exactly the old resource name, and per-file edits must be
        // strictly sorted and non-overlapping so applying them can never corrupt the file.
        let mut by_file: std::collections::BTreeMap<std::path::PathBuf, Vec<&RenameEdit>> =
            Default::default();
        for e in &edits {
            let text = std::fs::read_to_string(&e.path).unwrap();
            assert_eq!(
                &text[e.span.start_byte as usize..e.span.end_byte as usize],
                "app_name",
                "edit does not replace the resource name in {}: {e:?}",
                e.path.display()
            );
            by_file.entry(e.path.clone()).or_default().push(e);
        }
        for (path, file_edits) in by_file {
            for pair in file_edits.windows(2) {
                assert!(
                    pair[0].span.end_byte <= pair[1].span.start_byte,
                    "overlapping edits in {}: {pair:?}",
                    path.display()
                );
            }
            let mut text = std::fs::read_to_string(&path).unwrap();
            for e in file_edits.iter().rev() {
                text.replace_range(
                    e.span.start_byte as usize..e.span.end_byte as usize,
                    &e.new_text,
                );
            }
            assert!(
                !text.contains("app_name"),
                "stale app_name left in {}:\n{text}",
                path.display()
            );
        }
    }

    /// #148: unsafe Android renames are refused atomically with a specific reason, never a
    /// partial edit: file-backed resources, name collisions, kind objects and getIdentifier.
    #[test]
    fn android_resource_rename_refuses_unsafe_targets() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let kt = root.join("app/src/main/kotlin/com/ex/app");
        std::fs::create_dir_all(&kt).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/drawable")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"android { namespace = "com.ex.app" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/values/strings.xml"),
            r#"<resources><string name="app_name">App</string><string name="app_title">Title</string><string name="dyn_name">Dyn</string></resources>"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/drawable/icon.xml"),
            "<vector/>",
        )
        .unwrap();
        std::fs::write(
            kt.join("Screen.kt"),
            "package com.ex.app\nimport com.ex.app.R\nval a = R.string.app_name\nval b = R.drawable.icon\nval c = R.string\nval d = R.string.dyn_name\nfun f(ctx: android.content.Context) = ctx.resources.getIdentifier(\"dyn_name\", \"string\", ctx.packageName)\n",
        )
        .unwrap();

        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&kt.join("Screen.kt")).unwrap();

        let (line, col) = occ_pos(&idx, fid, "app_name", None, Some("R"), 0);
        let err = plan_rename(&idx, fid, line, col, "app_title").unwrap_err();
        assert!(err.contains("already exists"), "unexpected collision error: {err}");

        let (line, col) = occ_pos(&idx, fid, "icon", None, Some("R"), 0);
        let err = plan_rename(&idx, fid, line, col, "new_icon").unwrap_err();
        assert!(
            err.contains("file-backed"),
            "unexpected file-backed error: {err}"
        );

        let (line, col) = occ_pos(&idx, fid, "string", None, Some("R"), 0);
        let err = plan_rename(&idx, fid, line, col, "text").unwrap_err();
        assert!(
            err.contains("kind"),
            "unexpected R.string kind error: {err}"
        );

        let (line, col) = occ_pos(&idx, fid, "dyn_name", None, Some("R"), 0);
        let err = plan_rename(&idx, fid, line, col, "dyn_other").unwrap_err();
        assert!(
            err.contains("getIdentifier"),
            "unexpected dynamic-name error: {err}"
        );
    }

    /// Renaming a style that is an implicit (`Theme.Nia`) or explicit (`parent="Theme"`)
    /// parent must never leave a dangling parent reference behind.
    #[test]
    fn android_style_rename_refuses_dangling_parent_references() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"android { namespace = "com.ex.app" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/values/styles.xml"),
            r#"<resources>
    <style name="Theme"/>
    <style name="Theme.Nia"/>
    <style name="Explicit" parent="Theme"/>
    <style name="AtStyle" parent="@style/Theme"/>
</resources>"#,
        )
        .unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let err = plan_android_resource_rename(
            &idx,
            knav_android::ResourceKind::Style,
            "Theme",
            Some("com.ex.app"),
            "brand",
        )
        .expect_err("renaming a parent style must be refused, not leave a dangling parent");
        assert!(
            err.contains("parent"),
            "unexpected style-parent rename error: {err}"
        );
    }

    /// Dotted XML references (`@style/Theme.Nia`) map to `R.style.Theme_Nia` and must resolve,
    /// list references and rename atomically like their underscore spelling.
    #[test]
    fn android_dotted_style_reference_resolves_and_renames() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/layout")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"android { namespace = "com.ex.app" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/values/styles.xml"),
            r#"<resources><style name="Theme.Nia"/></resources>"#,
        )
        .unwrap();
        let layout = root.join("app/src/main/res/layout/main.xml");
        let layout_text = r#"<TextView xmlns:android="http://schemas.android.com/apk/res/android" style="@style/Theme.Nia" />"#;
        std::fs::write(&layout, layout_text).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let byte = layout_text.find("Theme.Nia").unwrap();
        match resolve_android_xml_at(&idx, &layout, byte) {
            Some(ResolvedTarget::AndroidResource { name, entries, .. }) => {
                assert_eq!(name, "Theme_Nia");
                assert!(!entries.is_empty());
            }
            other => panic!("expected dotted style to resolve, got {other:?}"),
        }

        let edits = plan_android_resource_rename(
            &idx,
            knav_android::ResourceKind::Style,
            "Theme.Nia",
            Some("com.ex.app"),
            "brand_nia",
        )
        .expect("dotted style rename");
        assert!(
            edits.iter().any(|e| e.path.ends_with("styles.xml")),
            "missing declaration edit: {edits:?}"
        );
        assert!(
            edits.iter().any(|e| e.path.ends_with("main.xml")),
            "missing dotted reference edit: {edits:?}"
        );
    }

    /// #160: `import pkg.R.<kind>` and the `<kind>` qualifier resolve to the R kind object.
    #[test]
    fn android_r_kind_import_and_qualifier_resolve() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let kt = root.join("app/src/main/kotlin/com/ex/app");
        std::fs::create_dir_all(&kt).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"android { namespace = "com.ex.app" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/values/strings.xml"),
            r#"<resources><string name="app_name">App</string></resources>"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/values/drawables.xml"),
            r#"<resources><drawable name="icon">@drawable/icon</drawable></resources>"#,
        )
        .unwrap();
        std::fs::write(
            kt.join("Kind.kt"),
            "package com.ex.app.ui\nimport com.ex.app.R.string\nimport com.ex.app.R.drawable\nfun a() = string.app_name\nfun b() = drawable.icon\nfun c() = R.string.app_name\n",
        )
        .unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&kt.join("Kind.kt")).unwrap();

        for (name, kind) in [
            ("string", knav_android::ResourceKind::String),
            ("drawable", knav_android::ResourceKind::Drawable),
        ] {
            let (line, col) = occ_pos(
                &idx,
                fid,
                name,
                Some(knav_syntax::OccKind::ImportRef),
                Some("com"),
                0,
            );
            match resolve_at(&idx, fid, line, col) {
                Some(ResolvedTarget::AndroidResource {
                    kind: k, entries, ..
                }) => {
                    assert_eq!(k, kind, "import R.{name}");
                    assert!(
                        entries.iter().any(|e| e.file.ends_with("strings.xml")
                            || e.file.ends_with("drawables.xml")),
                        "import R.{name} has no XML entry: {entries:?}"
                    );
                }
                other => panic!("expected AndroidResource for import R.{name}, got {other:?}"),
            }

            let (line, col) = occ_pos(
                &idx,
                fid,
                name,
                Some(knav_syntax::OccKind::SimpleRef),
                None,
                0,
            );
            match resolve_at(&idx, fid, line, col) {
                Some(ResolvedTarget::AndroidResource { kind: k, .. }) => {
                    assert_eq!(k, kind, "qualifier {name}")
                }
                other => panic!("expected AndroidResource for qualifier {name}, got {other:?}"),
            }
        }

        // Bare `R.string.app_name` keeps resolving to the concrete resource.
        let (line, col) = occ_pos(&idx, fid, "app_name", None, Some("R"), 0);
        match resolve_at(&idx, fid, line, col) {
            Some(ResolvedTarget::AndroidResource { name, entries, .. }) => {
                assert_eq!(name, "app_name");
                assert!(entries.iter().any(|e| e.file.ends_with("strings.xml")));
            }
            other => panic!("expected concrete AndroidResource, got {other:?}"),
        }
    }

    /// #103: rename is refused when a Java call site uses a JVM name rename cannot update.
    #[test]
    fn rename_refuses_java_synthetic_call_sites_it_cannot_update() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/Model.kt",
                r#"package p

data class Data(val a: Int)
object Singleton { fun hello(): Int = 1 }
"#,
            ),
            (
                "app/src/main/java/p/User.java",
                r#"package p;
public class User {
    int use() {
        Data d = new Data(1);
        int c = d.component1();
        int h = Singleton.INSTANCE.hello();
        return c + h;
    }
}
"#,
            ),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Model.kt"))
            .unwrap();
        let (dl, dc) = occ_pos(&idx, fid, "Data", Some(knav_syntax::OccKind::DeclName), None, 0);
        let (al, ac) = occ_pos(&idx, fid, "a", Some(knav_syntax::OccKind::DeclName), None, 0);
        let (sl, sc) = occ_pos(
            &idx,
            fid,
            "Singleton",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        assert!(can_rename_at(&idx, fid, dl, dc).is_ok());
        assert!(
            can_rename_at(&idx, fid, al, ac).is_err(),
            "data class property with Java component1() must not be renamed"
        );
        assert!(plan_rename(&idx, fid, al, ac, "amount").is_err());
        assert!(
            can_rename_at(&idx, fid, sl, sc).is_err(),
            "object accessed as Java INSTANCE must not be renamed"
        );
    }


    #[test]
    fn hover_signature_generic_functions_and_constructors() {
        use knav_syntax::{
            DeclKind, DeclModifiers, DeclSummary, ParamSummary, TextSpan, Visibility,
        };

        let base = |kind: DeclKind, name: &str| DeclSummary {
            name: name.to_string(),
            fqn: format!("p.{name}"),
            kind,
            visibility: Visibility::Public,
            modifiers: DeclModifiers::default(),
            parent_idx: None,
            receiver_type: None,
            type_params: Vec::new(),
            type_param_spans: Vec::new(),
            params: Vec::new(),
            return_type: None,
            init_hint: None,
            supertypes: Vec::new(),
            doc: None,
            name_span: TextSpan::default(),
            full_span: TextSpan::default(),
            context_receivers: Vec::new(),
        };

        // #85: space after the type-parameter list, before receiver/name.
        let mut ext = base(DeclKind::Function, "secondOrNull");
        ext.type_params = vec!["T".to_string()];
        ext.receiver_type = Some("List<T>".to_string());
        ext.return_type = Some("T?".to_string());
        assert_eq!(
            format_decl_signature(&ext),
            "fun <T> List<T>.secondOrNull(): T?"
        );

        let mut generic = base(DeclKind::Function, "transform");
        generic.type_params = vec!["T".to_string(), "R".to_string()];
        generic.params = vec![
            ParamSummary {
                name: "x".to_string(),
                type_ref: Some("T".to_string()),
                has_default: false,
                is_vararg: false,
                span: TextSpan::default(),
            },
            ParamSummary {
                name: "f".to_string(),
                type_ref: Some("(T) -> R".to_string()),
                has_default: false,
                is_vararg: false,
                span: TextSpan::default(),
            },
        ];
        generic.return_type = Some("R".to_string());
        assert_eq!(
            format_decl_signature(&generic),
            "fun <T, R> transform(x: T, f: (T) -> R): R"
        );

        // #87: constructors never render a return type (the field stores the class name).
        let mut ctor = base(DeclKind::Constructor, "More");
        ctor.type_params = vec!["T".to_string()];
        ctor.params = vec![ParamSummary {
            name: "value".to_string(),
            type_ref: Some("T".to_string()),
            has_default: false,
            is_vararg: false,
            span: TextSpan::default(),
        }];
        ctor.return_type = Some("More".to_string());
        assert_eq!(
            format_decl_signature(&ctor),
            "constructor <T> More(value: T)"
        );
    }

    /// #290: calls through a value (`operator fun invoke` / function-typed property) must get
    /// parameter hints from the invoked declaration, not silently produce none.
    #[test]
    fn inlay_hints_for_invoke_and_function_typed_values() {
        let src = r#"package p

class Greeter { operator fun invoke(name: String) {} }

class Holder { val greeter = Greeter() }

fun use(g: Greeter) {
    val local = Greeter()
    local("bob")
    g("ann")
    Holder().greeter("x")
}

fun main() {
    val f: (Int) -> String = { it.toString() }
    f(1)
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/Invoke.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Invoke.kt"))
            .unwrap();
        let hints = inlay_hints_with_source(&idx, fid, src, 0, 20);
        let params: Vec<&str> = hints
            .iter()
            .filter(|h| h.is_param_hint)
            .map(|h| h.label.as_str())
            .collect();
        assert_eq!(
            params.iter().filter(|l| **l == "name =").count(),
            3,
            "expected a name hint for the local, parameter and property invoke calls: {params:?}"
        );
        assert!(
            !params.iter().any(|l| l.starts_with("p0")),
            "function types have no parameter names and must not invent any: {params:?}"
        );
    }

    /// #289: arguments after a non-final `vararg` must still get parameter hints.
    #[test]
    fn inlay_hints_map_parameters_after_vararg() {
        let src = r#"package p

fun greet(vararg names: String, punctuation: String = "!") {}

fun main() { greet("a", "b") }
"#;
        let (tmp, idx) =
            build_single_file(&[("app/src/main/kotlin/p/Vararg.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Vararg.kt"))
            .unwrap();
        let hints = inlay_hints_with_source(&idx, fid, src, 0, 10);
        let params: Vec<&str> = hints
            .iter()
            .filter(|h| h.is_param_hint)
            .map(|h| h.label.as_str())
            .collect();
        assert!(
            params.contains(&"names ="),
            "expected names hint on the first vararg argument: {params:?}"
        );
        assert!(
            params.contains(&"punctuation ="),
            "expected punctuation hint on the argument after the vararg: {params:?}"
        );
    }

    /// #288: hover must keep `vararg` and default-value markers on parameters so the shown
    /// signature does not imply the wrong arity/requiredness.
    #[test]
    fn hover_signature_shows_vararg_and_default_markers() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Vararg.kt",
            r#"package p

fun greet(vararg names: String, punctuation: String = "!") {}

fun main() { greet("a", "b") }
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Vararg.kt"))
            .unwrap();
        let (line, col) = occ_pos(
            &idx,
            fid,
            "greet",
            Some(knav_syntax::OccKind::Call),
            None,
            0,
        );
        let hover = hover_at(&idx, fid, line, col).expect("hover on greet call");
        assert!(
            hover
                .markdown
                .contains("fun greet(vararg names: String, punctuation: String = ...)"),
            "hover must keep vararg/default markers: {}",
            hover.markdown
        );
    }

    /// #287: a generic extension property must declare its type parameter in hover.
    #[test]
    fn hover_generic_property_keeps_type_parameter_list() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Gen.kt",
            r#"package p

val <T> List<T>.secondOrNull: T?
    get() = if (size > 1) this[1] else null

fun main() { listOf(1).secondOrNull }
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Gen.kt"))
            .unwrap();
        let (line, col) = occ_pos(
            &idx,
            fid,
            "secondOrNull",
            Some(knav_syntax::OccKind::MemberAccess),
            None,
            0,
        );
        let hover = hover_at(&idx, fid, line, col).expect("hover on secondOrNull");
        assert!(
            hover.markdown.contains("val <T> List<T>.secondOrNull: T?"),
            "generic property hover must declare its type parameter: {}",
            hover.markdown
        );
    }

    /// #247: hover renders KDoc as Markdown, including block tags and `///` line KDoc.
    #[test]
    fn hover_renders_kdoc_as_markdown() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Doc.kt",
            r#"package p

/**
 * Adds two numbers.
 *
 * See [Math].
 *
 * @param a the first number
 * @param b the second number
 * @return the sum
 */
fun add(a: Int, b: Int): Int = a + b

/// Line KDoc for the demo function.
///
/// @param unused nothing
fun demo() {
    val total = add(1, 2)
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Doc.kt"))
            .unwrap();
        let (line, col) = occ_pos(&idx, fid, "add", Some(knav_syntax::OccKind::Call), None, 0);
        let hover = hover_at(&idx, fid, line, col).expect("hover on add call");
        assert!(
            hover.markdown.contains("Adds two numbers."),
            "hover must include the KDoc description: {}",
            hover.markdown
        );
        assert!(
            hover.markdown.contains("See `Math`."),
            "KDoc [links] must become inline code: {}",
            hover.markdown
        );
        assert!(
            hover.markdown.contains("**Parameters**")
                && hover.markdown.contains("- `a`: the first number")
                && hover.markdown.contains("- `b`: the second number"),
            "KDoc @param tags must become a Markdown list: {}",
            hover.markdown
        );
        assert!(
            hover.markdown.contains("**Returns**") && hover.markdown.contains("the sum"),
            "KDoc @return must become a Markdown section: {}",
            hover.markdown
        );

        let (line, col) = occ_pos(&idx, fid, "demo", Some(knav_syntax::OccKind::DeclName), None, 0);
        let hover = hover_at(&idx, fid, line, col).expect("hover on demo declaration");
        assert!(
            hover.markdown.contains("Line KDoc for the demo function.")
                && hover.markdown.contains("- `unused`: nothing"),
            "`///` line KDoc must be rendered too: {}",
            hover.markdown
        );
    }

    /// #214: class signatures carry the primary constructor parameters (hover + completion detail).
    #[test]
    fn hover_class_shows_primary_constructor_params() {
        use knav_syntax::{
            DeclKind, DeclModifiers, DeclSummary, ParamSummary, TextSpan, Visibility,
        };

        let mut cls = DeclSummary {
            name: "Person".to_string(),
            fqn: "p.Person".to_string(),
            kind: DeclKind::Class,
            visibility: Visibility::Public,
            modifiers: DeclModifiers::default(),
            parent_idx: None,
            receiver_type: None,
            type_params: Vec::new(),
            type_param_spans: Vec::new(),
            params: vec![
                ParamSummary {
                    name: "name".to_string(),
                    type_ref: Some("String".to_string()),
                    has_default: false,
                    is_vararg: false,
                    span: TextSpan::default(),
                },
                ParamSummary {
                    name: "age".to_string(),
                    type_ref: Some("Int".to_string()),
                    has_default: false,
                    is_vararg: false,
                    span: TextSpan::default(),
                },
            ],
            return_type: None,
            init_hint: None,
            supertypes: Vec::new(),
            doc: None,
            name_span: TextSpan::default(),
            full_span: TextSpan::default(),
            context_receivers: Vec::new(),
        };
        assert_eq!(
            format_decl_signature(&cls),
            "class Person(name: String, age: Int)"
        );
        cls.params.clear();
        assert_eq!(format_decl_signature(&cls), "class Person");

        // End to end: hovering the imported `Article` data class shows its constructor params.
        let (tmp, idx) = build_multi_module_fixture();
        let home = tmp
            .path()
            .join("feature/home/src/main/kotlin/com/ex/home/HomeScreen.kt");
        let fid = idx.file_id_for_path(&home).unwrap();
        let (line, col) = occ_pos(
            &idx,
            fid,
            "Article",
            Some(knav_syntax::OccKind::ImportRef),
            None,
            0,
        );
        let hover = hover_at(&idx, fid, line, col).expect("hover on Article import");
        assert!(
            hover
                .markdown
                .contains("data class Article(id: String, title: String)"),
            "class hover must show constructor params: {}",
            hover.markdown
        );
    }

    /// #213: signature help must survive entering a lambda argument, parenthesized or trailing.
    #[test]
    fn signature_help_inside_lambda_arguments() {
        let trailing = r#"package com.app

fun render(title: String, count: Int = 0, content: () -> Unit) {}

fun demo() {
    render("hi") {<|>
        val q = 1
    }
}
"#;
        let sh = signature_at_marker(trailing).expect("trailing lambda signature");
        assert_eq!(sh.active_parameter, Some(2), "trailing lambda binds `content`");
        assert!(
            sh.signatures[sh.active_signature as usize]
                .label
                .contains("content: () -> Unit")
        );

        let parenthesized = r#"package com.app

fun render(title: String, count: Int = 0, content: () -> Unit) {}

fun demo() {
    render("hi", 1, {<|> })
}
"#;
        let sh = signature_at_marker(parenthesized).expect("parenthesized lambda signature");
        assert_eq!(sh.active_parameter, Some(2));

        // `foo {` (no argument list) is a trailing lambda too.
        let no_parens = r#"package com.app

fun render(title: String, count: Int = 0, content: () -> Unit) {}

fun demo() {
    render {<|> }
}
"#;
        let sh = signature_at_marker(no_parens).expect("paren-less lambda signature");
        assert_eq!(sh.active_parameter, Some(2));

        // Control-flow / declaration blocks are still not calls.
        let block = r#"package com.app

fun demo(x: Boolean) {
    if (x) {<|>
        val q = 1
    }
}
"#;
        assert!(
            signature_at_marker(block).is_none(),
            "control-flow blocks are not calls"
        );
    }

    /// #215: a string literal is an argument; signature help must stay visible inside it.
    #[test]
    fn signature_help_inside_string_arguments() {
        let inside = r#"package com.app

fun render(title: String, count: Int = 0, content: () -> Unit) {}

fun demo() {
    render("hi<|>")
}
"#;
        let sh = signature_at_marker(inside).expect("string argument signature");
        assert_eq!(sh.active_parameter, Some(0));

        let not_a_call = r#"package com.app

fun demo() {
    val s = "foo(<|>"
}
"#;
        assert!(
            signature_at_marker(not_a_call).is_none(),
            "a `(` inside a string is not a call"
        );

        // An interpolated expression is code again.
        let interpolated = r#"package com.app

fun render(title: String, count: Int = 0, content: () -> Unit) {}

fun demo() {
    render("hi ${1 + 2}<|>")
}
"#;
        let sh = signature_at_marker(interpolated).expect("interpolation signature");
        assert_eq!(sh.active_parameter, Some(0));
    }

    /// #41: `R` import segments and fully-qualified `pkg.R` chains resolve to the Android
    /// namespace instead of staying unresolved (generated `R` classes are not indexed).
    #[test]
    fn qualified_and_imported_r_resolve_to_android_namespace() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let kt = root.join("app/src/main/kotlin/com/ex/app");
        std::fs::create_dir_all(&kt).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"android { namespace = "com.ex.app" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/values/strings.xml"),
            r#"<resources><string name="app_name">App</string></resources>"#,
        )
        .unwrap();
        std::fs::write(
            kt.join("Imported.kt"),
            "package com.ex.app.ui\nimport com.ex.app.R\nfun a() = R.string.app_name\n",
        )
        .unwrap();
        std::fs::write(
            kt.join("Qualified.kt"),
            "package com.ex.app.ui\nfun b() = com.ex.app.R.string.app_name\n",
        )
        .unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let imported = idx
            .file_id_for_path(&kt.join("Imported.kt"))
            .unwrap();
        let (line, col) = occ_pos(
            &idx,
            imported,
            "R",
            Some(knav_syntax::OccKind::ImportRef),
            Some("com"),
            0,
        );
        assert!(
            matches!(resolve_at(&idx, imported, line, col), Some(ResolvedTarget::AndroidNamespace { ref namespace }) if namespace == "com.ex.app"),
            "import R: {:?}",
            resolve_at(&idx, imported, line, col)
        );

        let qualified = idx
            .file_id_for_path(&kt.join("Qualified.kt"))
            .unwrap();
        let (line, col) = occ_pos(&idx, qualified, "R", None, Some("com"), 0);
        assert!(
            matches!(resolve_at(&idx, qualified, line, col), Some(ResolvedTarget::AndroidNamespace { ref namespace }) if namespace == "com.ex.app"),
            "fully-qualified R: {:?}",
            resolve_at(&idx, qualified, line, col)
        );
    }

    /// #58: with `import pkg.R` and a module whose Gradle namespace is not statically known,
    /// `R.string.<name>` must still find the module's XML resources (never `android.R`).
    #[test]
    fn imported_r_leaves_resolve_when_module_namespace_is_unknown() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let kt = root.join("app/src/main/kotlin/org/schabi/newpipe");
        std::fs::create_dir_all(&kt).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"android { compileSdk = 35 }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/res/values/strings.xml"),
            r#"<resources><string name="ok">OK</string><string name="missions_header_pending">Pending</string></resources>"#,
        )
        .unwrap();
        std::fs::write(
            kt.join("MissionAdapter.kt"),
            "package org.schabi.newpipe.ui\nimport org.schabi.newpipe.R\nfun f() = R.string.ok\nfun g() = R.string.missions_header_pending\n",
        )
        .unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx
            .file_id_for_path(&kt.join("MissionAdapter.kt"))
            .unwrap();

        for name in ["ok", "missions_header_pending"] {
            let (line, col) = occ_pos(&idx, fid, name, None, Some("R"), 0);
            match resolve_at(&idx, fid, line, col) {
                Some(ResolvedTarget::AndroidResource { entries, .. }) => {
                    assert!(
                        entries.iter().any(|e| e.file.ends_with("strings.xml")),
                        "{name} did not resolve to strings.xml: {entries:?}"
                    );
                }
                other => panic!("expected AndroidResource for {name}, got {other:?}"),
            }
        }

        // #7: an aliased `R` root (`import ...R as AppR`) navigates to the namespace, and its
        // resource leaves resolve even when the module namespace is unknown.
        std::fs::write(
            kt.join("Aliased.kt"),
            "package org.schabi.newpipe.ui\nimport org.schabi.newpipe.R as AppR\nfun h() = AppR.string.ok\n",
        )
        .unwrap();
        let aidx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let afid = aidx
            .file_id_for_path(&kt.join("Aliased.kt"))
            .unwrap();
        let (line, col) = occ_pos(&aidx, afid, "AppR", None, None, 1);
        assert!(
            matches!(resolve_at(&aidx, afid, line, col), Some(ResolvedTarget::AndroidNamespace { ref namespace }) if namespace == "org.schabi.newpipe"),
            "aliased R root: {:?}",
            resolve_at(&aidx, afid, line, col)
        );
        let (line, col) = occ_pos(&aidx, afid, "ok", None, Some("AppR"), 0);
        assert!(
            matches!(resolve_at(&aidx, afid, line, col), Some(ResolvedTarget::AndroidResource { ref entries, .. }) if entries.iter().any(|e| e.file.ends_with("strings.xml"))),
            "aliased R.string.ok: {:?}",
            resolve_at(&aidx, afid, line, col)
        );
    }

    /// #122: AGP's built-in `BuildConfig` fields exist even with no custom `buildConfigField`s.
    #[test]
    fn build_config_builtin_fields_resolve() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let kt = root.join("app/src/main/kotlin/com/ex/app");
        std::fs::create_dir_all(&kt).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"android { namespace = "com.ex.app" }"#,
        )
        .unwrap();
        std::fs::write(
            kt.join("UsesBuildConfig.kt"),
            "package com.ex.app\nfun f() = BuildConfig.DEBUG\nfun g() = BuildConfig.VERSION_NAME\n",
        )
        .unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx
            .file_id_for_path(&kt.join("UsesBuildConfig.kt"))
            .unwrap();

        let (line, col) = occ_pos(&idx, fid, "BuildConfig", None, None, 0);
        assert!(
            matches!(resolve_at(&idx, fid, line, col), Some(ResolvedTarget::BinarySymbol { ref fqn, .. }) if fqn == "com.ex.app.BuildConfig"),
            "BuildConfig root: {:?}",
            resolve_at(&idx, fid, line, col)
        );
        for name in ["DEBUG", "VERSION_NAME"] {
            let (line, col) = occ_pos(&idx, fid, name, None, Some("BuildConfig"), 0);
            assert!(
                matches!(resolve_at(&idx, fid, line, col), Some(ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..}) if fqn == "com.ex.app.BuildConfig" && member_name.as_deref() == Some(name)),
                "BuildConfig.{name}: {:?}",
                resolve_at(&idx, fid, line, col)
            );
        }
    }

    /// #143: prefiltering binary-symbol reference candidates must never lose a reference.
    /// The optimized path is compared against a brute-force Strict resolution of every
    /// occurrence named like the binary type.
    #[test]
    fn binary_type_reference_prefilter_preserves_exact_reference_set() {
        let (tmp, mut idx) = build_single_file(&[
            (
                "app/src/main/kotlin/a/Use.kt",
                "package a\nimport com.lib.Name\nfun f(): Name = TODO()\n",
            ),
            (
                "app/src/main/kotlin/b/Unrelated.kt",
                "package b\nclass Name\nfun g(): Name = Name()\n",
            ),
            (
                "app/src/main/kotlin/c/SamePkg.kt",
                "package com.lib\nfun h(): Name = TODO()\n",
            ),
            (
                "app/src/main/kotlin/d/Star.kt",
                "package d\nimport com.lib.*\nfun i(): Name = TODO()\n",
            ),
            (
                "app/src/main/kotlin/e/Fqn.kt",
                "package e\nfun j(): com.lib.Name = TODO()\n",
            ),
            (
                "app/src/main/kotlin/f/Alias.kt",
                "package f\nimport com.lib.Name\ntypealias N = Name\n",
            ),
            (
                "app/src/main/kotlin/g/NoImport.kt",
                "package g\nclass Other { fun Name() = 1 }\n",
            ),
        ]);
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "com.lib.Name",
                BinaryClassKind::Class,
                Vec::new(),
            )],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/a/Use.kt"))
            .unwrap();
        let (line, col) = occ_pos(
            &idx,
            fid,
            "Name",
            Some(knav_syntax::OccKind::TypeRef),
            None,
            0,
        );
        let target = resolve_at(&idx, fid, line, col).expect("binary type target");
        assert!(
            matches!(target, ResolvedTarget::BinarySymbol { ref fqn, .. } if fqn == "com.lib.Name")
        );
        let identity = target.identity().expect("identity");

        // Brute force: no prefilter, resolve every same-named occurrence.
        let mut expected: Vec<(std::path::PathBuf, u32)> = Vec::new();
        for f in &idx.files {
            for occ in &f.summary.occurrences {
                if occ.name != "Name" {
                    continue;
                }
                if resolve_occurrence_with_mode(&idx, f.id, occ, ResolveMode::Strict)
                    .and_then(|t| t.identity())
                    == Some(identity.clone())
                {
                    expected.push((f.path.clone(), occ.span.start_byte));
                }
            }
        }
        expected.sort();

        let mut actual: Vec<(std::path::PathBuf, u32)> =
            find_references(&idx, fid, line, col, true)
                .into_iter()
                .map(|r| (r.path, r.span.start_byte))
                .collect();
        actual.sort();
        assert!(
            !expected.is_empty(),
            "fixture must contain binary references"
        );
        assert_eq!(actual, expected, "prefilter changed the reference set");
        assert!(
            actual.iter().any(|(p, _)| p.ends_with("e/Fqn.kt")),
            "fully-qualified reference lost: {actual:?}"
        );
        assert!(
            !actual.iter().any(|(p, _)| p.ends_with("b/Unrelated.kt")),
            "unrelated workspace Name leaked: {actual:?}"
        );
    }

    /// Regression: refining a single-argument generic call result must not re-enter resolution
    /// forever. Chained `append(...).append(...)` calls inside a `buildString` receiver lambda
    /// used to recurse until the stack overflowed (caught on NowInAndroid's `Graph.kt`).
    #[test]
    fn generic_call_refinement_terminates_on_reentrant_append_chain() {
        let Some(stdlib) = cached_stdlib_jar() else {
            return;
        };
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class PluginType { val ref = "" }
class Dependency(val project: String, val configuration: String, val dependency: String)

fun String.alias(indent: Int, pluginType: PluginType): String = buildString {
    append(" ".repeat(indent))
    append(this@alias)
    append("[").append(substringAfterLast(":")).append("]:::")
    append(pluginType.ref)
}

fun Dependency.link(indent: Int) = buildString {
    append(" ".repeat(indent))
    append(project).append(" ")
    append(
        when (configuration) {
            "api" -> "-->"
            "implementation" -> "-.->"
            else -> "-.->|$configuration|"
        },
    )
    append(" ").append(dependency)
}
"#,
        )]);
        idx.binary = knav_binary::BinaryIndex::build(&[(stdlib, None)], None, None);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        // Terminates (used to overflow the stack).
        for occ in &idx.file(fid).summary.occurrences {
            let _ = resolve_occurrence(&idx, fid, occ);
        }
    }

    /// #165 follow-up: rename started ON a `this@Label` occurrence must rewrite only the label
    /// suffix and still include the declaration edit (never replace the whole `this@Label`).
    #[test]
    fn labeled_this_rename_from_use_site_is_suffix_only_and_keeps_declaration() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Outer {
    inner class Inner {
        fun f(): Outer = this@Outer
    }
    fun member(): Int = 1
}
fun String.ext(): String = this@ext
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let occ = |name: &str| -> knav_syntax::TextSpan {
            idx.file(fid)
                .summary
                .occurrences
                .iter()
                .find(|o| o.name == name)
                .unwrap_or_else(|| panic!("missing {name} occurrence"))
                .span
        };
        let decl_span = |name: &str| -> knav_syntax::TextSpan {
            idx.file(fid)
                .summary
                .occurrences
                .iter()
                .find(|o| o.name == name && o.kind == knav_syntax::OccKind::DeclName)
                .unwrap_or_else(|| panic!("missing {name} declaration"))
                .span
        };

        for (label, decl, new_name) in [
            ("this@Outer", "Outer", "Renamed"),
            ("this@ext", "ext", "ext2"),
        ] {
            let use_span = occ(label);
            let (target, span, placeholder) =
                can_rename_at(&idx, fid, use_span.start_line, use_span.start_col)
                    .unwrap_or_else(|e| panic!("prepare rename at {label} failed: {e}"));
            assert!(matches!(target, ResolvedTarget::WorkspaceDecl(_)));
            assert_eq!(placeholder, decl);
            // The occurrence span is the label itself, so prepareRename reports it unchanged.
            assert_eq!(span.start_byte, use_span.start_byte);
            assert_eq!(span.end_byte, use_span.end_byte);

            let edits = plan_rename(&idx, fid, use_span.start_line, use_span.start_col, new_name)
                .unwrap_or_else(|e| panic!("rename from {label} failed: {e}"));
            assert!(
                edits
                    .iter()
                    .any(|e| e.span == decl_span(decl) && e.new_text == new_name),
                "rename from {label} dropped the declaration edit: {edits:?}"
            );
            assert!(
                edits
                    .iter()
                    .any(|e| e.span == use_span && e.new_text == new_name),
                "rename from {label} must rewrite only the label suffix: {edits:?}"
            );
            assert!(
                !edits.iter().any(|e| e.span.start_byte < use_span.start_byte
                    && e.span.end_byte >= use_span.end_byte),
                "rename from {label} replaced the whole occurrence: {edits:?}"
            );
        }
    }

    /// #166 follow-up: `is*` functions derive their own name as a synthetic-property name, which
    /// used to make rename refuse `fun isEmpty()` as a conflict with itself.
    #[test]
    fn rename_of_is_prefixed_function_is_not_rejected_as_java_accessor() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/java/p/JavaHelper.java",
                r#"package p;
public class JavaHelper {
    public boolean isEmpty() { return false; }
}
"#,
            ),
            (
                "app/src/main/kotlin/p/Use.kt",
                r#"package p

fun use(helper: JavaHelper) {
    val e = helper.isEmpty()
}
"#,
            ),
        ]);
        let jfid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/JavaHelper.java"))
            .unwrap();
        let (jl, jc) = occ_pos(
            &idx,
            jfid,
            "isEmpty",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let edits = plan_rename(&idx, jfid, jl, jc, "isBlank")
            .expect("renaming an is* function must not be refused as its own accessor");
        assert!(edits.iter().any(|e| e.new_text == "isBlank"));
    }

    /// #164: literal-receiver inference must still work when the literal is longer than the
    /// bounded source window the resolver reads around an occurrence (it falls back to the exact
    /// full read instead of misclassifying the truncated token).
    #[test]
    fn literal_receiver_extension_resolves_across_long_literal() {
        let long_lit = "a".repeat(600);
        let src = format!(
            r#"package p

fun Int.tag(): Int = this
fun String.tag(): String = this

fun use() {{
    val s = "{long_lit}".tag()
}}
"#
        );
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src.as_str())]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let target = resolve_occ(
            &idx,
            fid,
            "tag",
            Some(knav_syntax::OccKind::MemberCall),
            None,
            0,
            ResolveMode::Strict,
        );
        let Some(ResolvedTarget::WorkspaceDecl(did)) = target else {
            panic!("literal receiver extension not resolved: {target:?}");
        };
        assert!(
            idx.decl(did)
                .receiver_type
                .as_deref()
                .is_some_and(|t| t.contains("String")),
            "expected String.tag, got {:?}",
            idx.decl(did).receiver_type
        );
    }

    /// #219: accessor-conflict detection stays scoped to the owning type. A same-named accessor
    /// on another class (with a Kotlin synthetic-property use) must not block this rename.
    #[test]
    fn java_accessor_conflict_is_scoped_to_owning_type() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/java/p/Alpha.java",
                r#"package p;
public class Alpha {
    public String getFlag() { return "a"; }
}
"#,
            ),
            (
                "app/src/main/java/p/Beta.java",
                r#"package p;
public class Beta {
    public String getFlag() { return "b"; }
}
"#,
            ),
            (
                "app/src/main/kotlin/p/Use.kt",
                r#"package p

fun use(beta: Beta) {
    val flag = beta.flag
    println(flag)
}
"#,
            ),
        ]);
        let afid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/Alpha.java"))
            .unwrap();
        let (al, ac) = occ_pos(
            &idx,
            afid,
            "getFlag",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let edits = plan_rename(&idx, afid, al, ac, "getMarker")
            .expect("unrelated Beta.flag synthetic-property use must not block Alpha.getFlag");
        assert!(edits.iter().any(|e| e.new_text == "getMarker"));
    }

    /// #166 follow-up: renaming a Java setter must be refused when Kotlin uses the synthetic
    /// property (`helper.badge = x` resolves to the getter, so the setter's own refs miss it).
    #[test]
    fn java_setter_rename_refused_when_kotlin_property_assignment_exists() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/java/p/JavaHelper.java",
                r#"package p;
public class JavaHelper {
    private String badge;
    public String getBadge() { return badge; }
    public void setBadge(String b) { badge = b; }
}
"#,
            ),
            (
                "app/src/main/kotlin/p/Use.kt",
                r#"package p

fun use(helper: JavaHelper) {
    helper.badge = "x"
}
"#,
            ),
        ]);
        let jfid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/JavaHelper.java"))
            .unwrap();
        let (sl, sc) = occ_pos(
            &idx,
            jfid,
            "setBadge",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let err = can_rename_at(&idx, jfid, sl, sc)
            .expect_err("setter rename must be refused while Kotlin assigns the property");
        assert!(err.contains("synthetic property `badge`"), "{err}");
    }

    /// #165 follow-up: renaming a label must not capture an existing lambda label.
    #[test]
    fn label_rename_refuses_capture_by_existing_lambda_label() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Outer {
    fun f() {
        run Renamed@ { println(this@Outer) }
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = occ_pos(
            &idx,
            fid,
            "Outer",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let err = plan_rename(&idx, fid, line, col, "Renamed")
            .expect_err("renaming the label to an existing lambda label must be refused");
        assert!(err.contains("label `Renamed@` already exists"), "{err}");
        // A fresh name still renames the label suffix.
        let edits = plan_rename(&idx, fid, line, col, "Fresh").expect("rename to a fresh label");
        assert!(edits.iter().any(|e| e.new_text == "Fresh"));
    }

    /// #165 follow-up: a same-named lambda label shadows the declaration label; references and
    /// rename must not cross into it.
    #[test]
    fn labeled_this_references_do_not_cross_shadowing_labels() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Target {
    fun direct(): Target = this@Target
    fun shadowed() {
        run Target@ { println(this@Target) }
    }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let labeled: Vec<_> = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "this@Target")
            .map(|o| o.span)
            .collect();
        assert_eq!(labeled.len(), 2, "expected direct + shadowed this@Target");

        let (line, col) = occ_pos(
            &idx,
            fid,
            "Target",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let refs = find_references(&idx, fid, line, col, true);
        assert!(
            refs.iter().any(|r| r.span == labeled[0]),
            "direct this@Target must be a reference: {refs:?}"
        );
        assert!(
            !refs.iter().any(|r| r.span == labeled[1]),
            "shadowed this@Target leaked into the references: {refs:?}"
        );
        assert!(
            can_rename_at(&idx, fid, labeled[1].start_line, labeled[1].start_col).is_err(),
            "rename from a shadowed this@Target must be refused"
        );
    }

    /// #226: a same-named label in a sibling function is out of scope and must not hide a
    /// `this@Label` reference; only a label whose construct contains the occurrence shadows it.
    #[test]
    fn labeled_this_shadowing_is_scope_aware() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Target {
    fun a() { run Target@ { println("x") } }
    fun b(): Target = this@Target
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let labeled = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "this@Target")
            .cloned()
            .expect("this@Target occurrence");
        let (line, col) = occ_pos(
            &idx,
            fid,
            "Target",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let refs = find_references(&idx, fid, line, col, true);
        assert!(
            refs.iter().any(|r| r.span == labeled.span),
            "this@Target outside the sibling lambda's scope was dropped: {refs:?}"
        );
        assert!(
            can_rename_at(&idx, fid, labeled.span.start_line, labeled.span.start_col).is_ok(),
            "prepareRename from an in-scope this@Target must be admissible"
        );
    }

    /// #107: a rename that introduces a new explicit import must not silently shadow an
    /// existing symbol that a referencing file obtains through a wildcard import.
    #[test]
    fn rename_does_not_rebind_existing_wildcard_import() {
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/a/Foo.kt", "package a\nclass Foo\n"),
            ("app/src/main/kotlin/b/Bar.kt", "package b\nclass Bar\n"),
            (
                "app/src/main/kotlin/c/Uses.kt",
                "package c\n\nimport a.Foo\nimport b.*\n\nfun uses(bar: Bar) = bar\n",
            ),
        ]);
        let ffid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/a/Foo.kt"))
            .unwrap();
        let (line, col) = occ_pos(
            &idx,
            ffid,
            "Foo",
            Some(knav_syntax::OccKind::DeclName),
            None,
            0,
        );
        let res = plan_rename(&idx, ffid, line, col, "Bar");
        assert!(
            res.is_err(),
            "rename would shadow b.Bar through the wildcard import: {res:?}"
        );
    }

    /// #109: rename started from the named-argument cursor (not the declaration) must reach the
    /// secondary-constructor parameter and rename every site.
    #[test]
    fn secondary_ctor_param_rename_from_named_arg_cursor() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Sec.kt",
            r#"package p

class Sec {
    constructor(name: String) {
        println(name)
    }
}

fun makeSec() = Sec(name = "x")
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Sec.kt"))
            .unwrap();
        let (line, col) = occ_pos(
            &idx,
            fid,
            "name",
            Some(knav_syntax::OccKind::NamedArg),
            None,
            0,
        );
        assert!(
            matches!(
                resolve_at_with_mode(&idx, fid, line, col, ResolveMode::Strict),
                Some(ResolvedTarget::NamedParam { .. })
            ),
            "strict resolution at the named argument must reach the ctor parameter"
        );
        assert!(
            can_rename_at(&idx, fid, line, col).is_ok(),
            "prepareRename at the named argument must be admissible"
        );
        let edits = plan_rename(&idx, fid, line, col, "label").expect("rename from named arg");
        assert_eq!(
            edits.len(),
            3,
            "declaration, body use and named argument: {edits:?}"
        );
    }

    /// #108: a zero-argument call (`c.isDark()`, `arg_count == Some(0)`) must bind the
    /// same-named extension function, never a non-callable member property.
    #[test]
    fn extension_call_binds_function_not_member_property() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/a/Dark.kt",
                r#"package a

class Config {
    val isDark: Boolean = true
}

fun Config.isDark(): Boolean = false
"#,
            ),
            (
                "app/src/main/kotlin/b/Use.kt",
                r#"package b

import a.Config
import a.isDark

fun use(c: Config): Boolean {
    return c.isDark && c.isDark()
}
"#,
            ),
        ]);
        let ufid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/b/Use.kt"))
            .unwrap();
        let (line, col) = occ_pos(
            &idx,
            ufid,
            "isDark",
            Some(knav_syntax::OccKind::MemberCall),
            Some("c"),
            0,
        );
        match resolve_at_with_mode(&idx, ufid, line, col, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                idx.decl(did).kind,
                knav_syntax::DeclKind::Function,
                "call must bind the function, got {}",
                idx.decl(did).fqn
            ),
            other => panic!("expected function, got {other:?}"),
        }
    }

    /// #109: two secondary constructors share a parameter name; renaming one must only touch
    /// that constructor's declaration, body and named-argument call site.
    #[test]
    fn secondary_ctor_param_rename_does_not_cross_overloads() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Sec.kt",
            r#"package p

class Sec {
    constructor(name: String) {
        println(name)
    }
    constructor(name: Int, x: Int) {
        println(name + x)
    }
}

fun a() = Sec(name = "x")
fun b() = Sec(name = 1, x = 2)
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Sec.kt"))
            .unwrap();
        let (line, col) = occ_pos(
            &idx,
            fid,
            "name",
            Some(knav_syntax::OccKind::NamedArg),
            None,
            0,
        );
        assert!(
            matches!(
                resolve_at_with_mode(&idx, fid, line, col, ResolveMode::Strict),
                Some(ResolvedTarget::NamedParam { .. })
            ),
            "first named arg"
        );
        let (line2, col2) = occ_pos(
            &idx,
            fid,
            "name",
            Some(knav_syntax::OccKind::NamedArg),
            None,
            1,
        );
        assert!(
            matches!(
                resolve_at_with_mode(&idx, fid, line2, col2, ResolveMode::Strict),
                Some(ResolvedTarget::NamedParam { .. })
            ),
            "second named arg"
        );
        let edits = plan_rename(&idx, fid, line, col, "label").expect("rename first ctor param");
        let lines: Vec<u32> = edits.iter().map(|e| e.span.start_line).collect();
        assert_eq!(
            lines,
            vec![3, 4, 11],
            "only the String ctor and its call site: {edits:?}"
        );
    }

    /// #119: a call expression `foo()` must bind the function, never a same-named
    /// non-function property, and the two families must stay disjoint.
    #[test]
    fn top_level_call_binds_function_not_same_named_property() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Collide.kt",
            r#"package p

val foo = 1
fun foo() = 2

fun useFoo() {
    val a = foo
    val b = foo()
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Collide.kt"))
            .unwrap();
        let (pline, pcol) = occ_pos(&idx, fid, "foo", Some(knav_syntax::OccKind::SimpleRef), None, 0);
        match resolve_at_with_mode(&idx, fid, pline, pcol, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.foo");
                assert_eq!(idx.decl(did).kind, knav_syntax::DeclKind::Property);
            }
            other => panic!("property use must bind the property, got {other:?}"),
        }
        let (cline, ccol) = occ_pos(&idx, fid, "foo", Some(knav_syntax::OccKind::Call), None, 0);
        match resolve_at_with_mode(&idx, fid, cline, ccol, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).kind, knav_syntax::DeclKind::Function, "call must bind the function: {}", idx.decl(did).fqn);
            }
            other => panic!("call must bind the function, got {other:?}"),
        }

        // Reference families stay disjoint: the call site belongs to the function only.
        let prop_refs = find_references(&idx, fid, 2, 4, true);
        assert!(
            prop_refs.iter().all(|r| r.span.start_line != 7),
            "property references must not include the call: {prop_refs:?}"
        );
        let fn_refs = find_references(&idx, fid, 3, 4, true);
        assert!(
            fn_refs.iter().any(|r| r.span.start_line == 7),
            "function references must include the call: {fn_refs:?}"
        );
        let edits = plan_rename(&idx, fid, 2, 4, "bar").expect("rename property");
        assert!(
            edits.iter().all(|e| e.span.start_line != 7),
            "renaming the property must leave foo() untouched: {edits:?}"
        );
    }

    /// #134: the implicit `Any` supertype also applies to classes with an explicit workspace
    /// superclass, and through multi-level hierarchies.
    #[test]
    fn workspace_class_with_explicit_superclass_exposes_implicit_any() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

open class Base
class UserRepo : Base()
fun f(u: UserRepo) {
    u.hashCode()
    u.toString()
    u.equals(u)
}
"#,
        )]);
        add_binary_classes(&mut idx, vec![any_class()]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        expect_binary(&idx, fid, "hashCode", 0, "kotlin.Any", "hashCode");
        expect_binary(&idx, fid, "toString", 0, "kotlin.Any", "toString");
        expect_binary(&idx, fid, "equals", 0, "kotlin.Any", "equals");
    }

    /// #110: inherited instance members also resolve through binary supertypes of an `object`
    /// qualifier (`object S : BaseB(); S.helloB()`), not just workspace supertypes.
    #[test]
    fn object_inherited_binary_supertype_member_resolves_via_type_qualifier() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

object SO : BaseB()
fun useS() {
    SO.helloB()
}
"#,
        )]);
        let bb = mk_binary_class(
            "p.BaseB",
            BinaryClassKind::Class,
            vec![mk_binary_member("helloB", true, None, &[], &[], "kotlin.String")],
        );
        add_binary_classes(&mut idx, vec![bb, any_class()]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_occ(
            &idx,
            fid,
            "helloB",
            Some(knav_syntax::OccKind::MemberCall),
            Some("SO"),
            0,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::BinarySymbol { fqn, member_name, ..}) => {
                assert_eq!(fqn, "p.BaseB");
                assert_eq!(member_name.as_deref(), Some("helloB"));
            }
            other => panic!("inherited binary member on object qualifier unresolved: {other:?}"),
        }
    }

    /// #110: inherited members reached through several workspace supertypes still resolve on
    /// type-qualified object/companion access.
    #[test]
    fn object_inherited_member_through_deep_hierarchy_resolves() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

open class Root0 { open fun hello(): String = "root" }
open class Mid0 : Root0()
object Singleton : Mid0()

fun use() {
    Singleton.hello()
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        resolve_ws(&idx, fid, 7, 14, "p.Root0.hello");
    }

    /// #114: constructor delegation keywords resolve in Strict mode too (references/rename).
    #[test]
    fn constructor_delegation_keywords_resolve_in_strict_mode() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p
class Person(val name: String) {
    val age: Int
    constructor(name: String, age: Int) : this(name) {
        this.age = age
    }
}
open class B0 { constructor(x: Int) {} constructor() {} }
class S0 : B0 {
    constructor(y: Int) : super(y)
    constructor() : super()
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for mode in [ResolveMode::Lenient, ResolveMode::Strict] {
            match resolve_occ(&idx, fid, "this", Some(knav_syntax::OccKind::Call), None, 0, mode) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).name, "Person"),
                other => panic!("this(...) delegation unresolved in {mode:?}: {other:?}"),
            }
            for nth in [0, 1] {
                match resolve_occ(&idx, fid, "super", Some(knav_syntax::OccKind::Call), None, nth, mode) {
                    Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).name, "B0"),
                    other => panic!("super(...) delegation {nth} unresolved in {mode:?}: {other:?}"),
                }
            }
        }
    }

    /// #110: `Host.inherited()` reaches inherited members of `Host`'s companion object, also
    /// when the companion inherits them from a binary supertype.
    #[test]
    fn companion_inherited_binary_member_resolves_via_implicit_and_explicit_qualifier() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

class Host2 { companion object : BaseB() }
fun useH() {
    Host2.helloB()
    Host2.Companion.helloB()
}
"#,
        )]);
        add_binary_classes(&mut idx, vec![mk_binary_class("p.BaseB", BinaryClassKind::Class, vec![mk_binary_member("helloB", true, None, &[], &[], "kotlin.String")]), any_class()]);
        let fid = idx.file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt")).unwrap();
        for nth in [0, 1] {
            match resolve_occ(
                &idx,
                fid,
                "helloB",
                Some(knav_syntax::OccKind::MemberCall),
                Some("Host2"),
                nth,
                ResolveMode::Lenient,
            ) {
                Some(ResolvedTarget::BinarySymbol { fqn, member_name, ..}) => {
                    assert_eq!(fqn, "p.BaseB", "nth {nth}");
                    assert_eq!(member_name.as_deref(), Some("helloB"), "nth {nth}");
                }
                other => panic!("companion inherited binary member {nth} unresolved: {other:?}"),
            }
        }
    }

    /// #137: `libs.*` accessors resolve to the version-catalog TOML, hover shows coordinates,
    /// and member completion works from regular Kotlin sources.
    #[test]
    fn version_catalog_accessors_resolve_hover_and_complete() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")
").unwrap();
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        let toml = r#"[versions]
kotlin = "2.0.0"

[libraries]
androidx-core-ktx = { group = "androidx.core", name = "core-ktx", version.ref = "kotlin" }

[plugins]
android-application = { id = "com.android.application", version.ref = "kotlin" }
"#;
        std::fs::write(root.join("gradle/libs.versions.toml"), toml).unwrap();

        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/ex")).unwrap();
        let kt_src = "package com.ex
val plugin = libs.plugins.android.application
val ktx = libs.androidx.core.ktx
";
        let kt = root.join("app/src/main/kotlin/com/ex/Use.kt");
        std::fs::write(&kt, kt_src).unwrap();

        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&kt).expect("Kotlin source indexed");

        let target = resolve_occ(
            &idx,
            fid,
            "application",
            None,
            Some("libs"),
            0,
            ResolveMode::Strict,
        )
        .expect("libs.plugins.android.application must resolve");
        let ResolvedTarget::WorkspaceDecl(plugin_did) = target else {
            panic!("expected workspace decl, got {target:?}");
        };
        assert_eq!(idx.decl(plugin_did).fqn, "libs.plugins.android.application");
        assert_eq!(
            idx.file(plugin_did.file).path,
            std::fs::canonicalize(root.join("gradle/libs.versions.toml")).unwrap()
        );
        let key = &toml[idx.decl(plugin_did).name_span.start_byte as usize
            ..idx.decl(plugin_did).name_span.end_byte as usize];
        assert_eq!(key, "android-application");

        let (line, col) = occ_pos(&idx, fid, "ktx", None, Some("libs"), 0);
        let hover = hover_at(&idx, fid, line, col).expect("hover on catalog library");
        assert!(
            hover.markdown.contains("androidx.core:core-ktx:2.0.0"),
            "hover must show coordinates: {}",
            hover.markdown
        );

        let labels = complete_after_marker(
            &idx,
            "Use.kt",
            "val deps = libs.
",
            "libs.",
        );
        assert!(labels.iter().any(|l| l == "androidx"), "{labels:?}");
        let labels = complete_after_marker(&idx, "Use.kt", "val x = libs.plugins.
", "libs.plugins.");
        assert!(labels.iter().any(|l| l == "android"), "{labels:?}");

        let (line, col) = occ_pos(&idx, fid, "libs", None, None, 0);
        assert!(
            can_rename_at(&idx, fid, line, col).is_err(),
            "catalog accessors must never be renamed"
        );
    }

    /// Regression: the `libs` root is a synthesized declaration with no `DeclName`
    /// occurrence. Go-to-definition (Lenient) and Strict references must agree on it,
    /// and the declaration must be part of its own reference family.
    #[test]
    fn version_catalog_accessor_definition_matches_references() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")").unwrap();
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(
            root.join("gradle/libs.versions.toml"),
            "[libraries]\nandroidx-core-ktx = { group = \"androidx.core\", name = \"core-ktx\", version = \"1.0.0\" }\n",
        )
        .unwrap();
        let src = root.join("app/src/main/kotlin/com/ex");
        std::fs::create_dir_all(&src).unwrap();
        let kt = src.join("Use.kt");
        std::fs::write(&kt, "package com.ex\nval ktx = libs.androidx.core.ktx\n").unwrap();

        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&kt).expect("Kotlin source indexed");

        let strict = resolve_occ(
            &idx,
            fid,
            "libs",
            None,
            None,
            0,
            ResolveMode::Strict,
        )
        .expect("Strict must resolve the libs root");
        let ResolvedTarget::WorkspaceDecl(did) = strict else {
            panic!("expected workspace decl, got {strict:?}");
        };
        let lenient = resolve_occ(
            &idx,
            fid,
            "libs",
            None,
            None,
            0,
            ResolveMode::Lenient,
        )
        .expect("definition must resolve the libs root");
        let ResolvedTarget::WorkspaceDecl(def_did) = lenient else {
            panic!("expected workspace decl, got {lenient:?}");
        };
        assert_eq!(def_did, did, "definition and Strict must agree on `libs`");

        let refs = find_references_for_decl(&idx, did, true);
        assert!(
            refs.iter().any(|r| r.is_declaration
                && r.file_id == Some(did.file)
                && r.span == idx.decl(did).name_span),
            "reference family must contain the declaration: {refs:?}"
        );
    }

    /// #193: Kotlin default imports are Kotlin-only. In a Java file `Int`/`Unit`/`List` may
    /// only be offered together with an explicit auto-import, and Kotlin's synthetic `Any`
    /// scope functions (`let`, `run`, `apply`, ...) must not appear as implicit members.
    #[test]
    fn completion_java_does_not_treat_kotlin_defaults_as_implicit() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/java/p/Use.java",
            "package p;\npublic class Use {\n    void f(String s) {\n        Object a = Int;\n        Object b = Unit;\n        Object c = List;\n        s.\n    }\n}\n",
        )]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class("kotlin.Int", BinaryClassKind::Class, Vec::new()),
                mk_binary_class("kotlin.Unit", BinaryClassKind::Class, Vec::new()),
                mk_binary_class(
                    "kotlin.collections.List",
                    BinaryClassKind::Class,
                    Vec::new(),
                ),
                mk_binary_class("java.lang.String", BinaryClassKind::Class, Vec::new()),
            ],
        );
        let path = tmp.path().join("app/src/main/java/p/Use.java");
        let source = std::fs::read_to_string(&path).unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();

        for (line, prefix) in [(3u32, "Int"), (4, "Unit"), (5, "List")] {
            let col = source.lines().nth(line as usize).unwrap().find(prefix).unwrap() as u32
                + prefix.len() as u32;
            let items = complete_at(&idx, fid, &source, line, col).items;
            let hits: Vec<_> = items.iter().filter(|i| i.label == prefix).collect();
            assert!(!hits.is_empty(), "{prefix} must still be offered: {items:?}");
            assert!(
                hits.iter().all(|i| i.auto_import.is_some()),
                "{prefix} is not implicitly imported in Java: {hits:?}"
            );
        }

        let line = 6u32;
        let col = source.lines().nth(line as usize).unwrap().find("s.").unwrap() as u32 + 2;
        let labels: Vec<_> = complete_at(&idx, fid, &source, line, col)
            .items
            .into_iter()
            .map(|i| i.label)
            .collect();
        for kotlin_only in ["let", "run", "apply", "also", "takeIf", "takeUnless"] {
            assert!(
                !labels.iter().any(|l| l == kotlin_only),
                "Kotlin Any member `{kotlin_only}` leaked into Java completion: {labels:?}"
            );
        }
    }

    /// #193 counterpart: Kotlin files keep the implicit stdlib behavior.
    #[test]
    fn completion_kotlin_still_treats_defaults_as_implicit() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            "package p\nfun f(s: String) {\n    Int\n    s.\n}\n",
        )]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class("kotlin.Int", BinaryClassKind::Class, Vec::new()),
                mk_binary_class("kotlin.String", BinaryClassKind::Class, Vec::new()),
                mk_binary_class("java.lang.String", BinaryClassKind::Class, Vec::new()),
            ],
        );
        let path = tmp.path().join("app/src/main/kotlin/p/Use.kt");
        let source = std::fs::read_to_string(&path).unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();

        let items = complete_at(&idx, fid, &source, 2, 7).items;
        let int = items
            .iter()
            .find(|i| i.label == "Int")
            .unwrap_or_else(|| panic!("Int missing: {items:?}"));
        assert!(
            int.auto_import.is_none(),
            "kotlin.Int needs no import in Kotlin: {int:?}"
        );

        let labels: Vec<_> = complete_at(&idx, fid, &source, 3, 6)
            .items
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert!(
            labels.iter().any(|l| l == "let"),
            "Kotlin Any scope functions must stay available: {labels:?}"
        );
    }

    /// #202: `R.` completion must offer every `R` class the indexer can emit. The expected set
    /// is derived from `ResourceKind::ALL` so a hand-maintained list cannot drift again.
    #[test]
    fn completion_r_root_lists_every_resource_kind() {
        let source = "package com.ex.app.ui\nimport com.ex.app.R\nfun f() {\n    R.\n}\n";
        let (_tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/com/ex/app/ui/Use.kt",
            source,
        )]);
        let labels = complete_after_marker(&idx, "Use.kt", source, "R.");
        let mut got = labels.clone();
        got.sort_unstable();
        let mut expected: Vec<String> = knav_android::ResourceKind::ALL
            .iter()
            .map(|k| k.as_r_class_name().to_string())
            .collect();
        expected.sort_unstable();
        assert_eq!(
            got, expected,
            "R. completion must list exactly the ResourceKind::ALL set"
        );
    }

    /// #139: generic supertype arguments must be recovered from the live buffer text. An unsaved
    /// edit shifts every span, so reading disk without an overlay used to fall back to the bare
    /// supertype and silently drop `T -> String` substitution.
    #[test]
    fn supertype_args_come_from_buffer_after_unsaved_edit() {
        let src = r#"package p

class Base<T> {
    fun put(v: T) = Unit
}

class Impl : Base<String>() {
    override fun put(v: String) = Unit
}
"#;
        let (tmp, mut idx) =
            build_single_file(&[("app/src/main/kotlin/p/Gen.kt", src)]);
        let path = tmp.path().join("app/src/main/kotlin/p/Gen.kt");
        let impl_did = *idx
            .fqn_to_decls
            .get("p.Impl")
            .and_then(|v| v.first())
            .expect("Impl indexed");

        // didChange without saving: the index summary now has shifted spans, disk is unchanged.
        let edited = format!("// unsaved edit shifts every span\n{src}");
        idx.update_file(&path, &edited).unwrap();

        let mut cache = rustc_hash::FxHashMap::default();
        let sups = crate::code_actions::supertype_exprs_with_args(&idx, impl_did, &mut cache);
        assert!(
            sups.iter().any(|s| s.contains("Base<String>")),
            "generic supertype arguments must survive an unsaved edit: {sups:?}"
        );
    }

    fn apply_code_action_edits(text: &str, edits: &[crate::CodeActionEdit]) -> String {
        let mut spans: Vec<(usize, usize, String)> = edits
            .iter()
            .map(|e| {
                (
                    crate::completion::line_col_to_byte(text, e.start_line, e.start_col) as usize,
                    crate::completion::line_col_to_byte(text, e.end_line, e.end_col) as usize,
                    e.new_text.clone(),
                )
            })
            .collect();
        spans.sort_by_key(|(s, _, _)| *s);
        let mut out = String::new();
        let mut pos = 0usize;
        for (start, end, new_text) in spans {
            out.push_str(&text[pos..start]);
            out.push_str(&new_text);
            pos = end;
        }
        out.push_str(&text[pos..]);
        out
    }

    /// #207: abstract methods declared by a binary abstract superclass (not re-declared by any
    /// interface) must still be offered as `Implement missing members` stubs.
    #[test]
    fn code_actions_implement_missing_members_from_binary_abstract_class() {
        use knav_binary::MEMBER_IS_DEFAULT;

        let src = "package p\n\nimport java.io.InputStream\n\nclass MyStream : InputStream()\n";
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);

        let read = mk_binary_member("read", true, None, &[], &[], "Int");
        let mut close = mk_binary_member("close", true, None, &[], &[], "Unit");
        close.flags |= MEMBER_IS_DEFAULT;
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "java.io.InputStream",
                BinaryClassKind::Class,
                vec![read, close],
            )],
        );

        let path = tmp.path().join("app/src/main/kotlin/p/A.kt");
        let fid = idx.file_id_for_path(&path).unwrap();
        let actions = crate::code_actions_at(&idx, fid, src, 4, 10);
        let implement = actions
            .iter()
            .find(|a| a.title.starts_with("Implement missing members"))
            .unwrap_or_else(|| panic!("expected Implement missing members: {actions:?}"));
        assert_eq!(implement.title, "Implement missing members (1)");
        let text = &implement.edits[0].new_text;
        assert!(text.contains("override fun read(): Int"), "{text}");
        assert!(!text.contains("close"), "concrete close() must not be stubbed: {text}");
    }

    /// #208: enum classes implement interfaces too, and Kotlin requires a `;` between the entry
    /// list and members.
    #[test]
    fn code_actions_implement_missing_members_on_enum_class() {
        let src = "package p\n\ninterface Ranker {\n    fun rank(): Int\n}\n\nenum class Rank : Ranker {\n    LOW, HIGH\n}\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let path = tmp.path().join("app/src/main/kotlin/p/A.kt");
        let fid = idx.file_id_for_path(&path).unwrap();
        let actions = crate::code_actions_at(&idx, fid, src, 6, 12);
        let implement = actions
            .iter()
            .find(|a| a.title.starts_with("Implement missing members"))
            .unwrap_or_else(|| panic!("expected Implement missing members: {actions:?}"));
        assert_eq!(implement.title, "Implement missing members (1)");
        let applied = apply_code_action_edits(src, &implement.edits);
        let semi = applied.find(';').expect("enum entry list needs `;`");
        let stub = applied
            .find("override fun rank")
            .expect("rank stub missing");
        assert!(semi < stub, "`;` must precede members: {applied}");
    }

    /// #209: `source.organizeImports` drops unused imports and sorts the rest; each unused import
    /// also gets a targeted quickfix.
    #[test]
    fn code_actions_organize_imports_sorts_and_removes_unused() {
        let src = "package p\n\nimport p.b.B\nimport kotlinx.coroutines.flow.Flow\nimport p.a.A\n\nclass C(val a: A, val b: B)\n";
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/p/A.kt", src),
            ("app/src/main/kotlin/p/a/A.kt", "package p.a\nclass A\n"),
            ("app/src/main/kotlin/p/b/B.kt", "package p.b\nclass B\n"),
        ]);
        let path = tmp.path().join("app/src/main/kotlin/p/A.kt");
        let fid = idx.file_id_for_path(&path).unwrap();

        let actions = crate::code_actions_at(&idx, fid, src, 0, 0);
        let organize = actions
            .iter()
            .find(|a| a.title == "Organize imports")
            .unwrap_or_else(|| panic!("expected Organize imports: {actions:?}"));
        assert!(!organize.is_quickfix());
        let applied = apply_code_action_edits(src, &organize.edits);
        assert_eq!(
            applied,
            "package p\n\nimport p.a.A\nimport p.b.B\n\nclass C(val a: A, val b: B)\n"
        );

        // Cursor on the unused `Flow` import line -> targeted quickfix.
        let on_import = crate::code_actions_at(&idx, fid, src, 3, 10);
        let remove = on_import
            .iter()
            .find(|a| a.title.starts_with("Remove unused import"))
            .unwrap_or_else(|| panic!("expected Remove unused import: {on_import:?}"));
        assert!(remove.is_quickfix());
        let applied = apply_code_action_edits(src, &remove.edits);
        assert!(!applied.contains("Flow"), "{applied}");
        assert!(applied.contains("import p.a.A"), "{applied}");
        assert!(applied.contains("import p.b.B"), "{applied}");
    }

    /// #207: an abstract binary property is stubbed once as a property (never as both the
    /// property and its raw getter), and a concrete metadata property produces no stub.
    #[test]
    fn code_actions_binary_abstract_property_stubbed_once() {
        use knav_binary::MEMBER_IS_DEFAULT;

        let src = "package p\n\nimport p.Base\n\nclass Impl : Base()\n";
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let prop = mk_binary_member("name", false, None, &[], &[], "String");
        let getter = mk_binary_member("getName", true, None, &[], &[], "String");
        let other = mk_binary_member("other", false, None, &[], &[], "Int");
        let mut other_getter = mk_binary_member("getOther", true, None, &[], &[], "Int");
        other_getter.flags |= MEMBER_IS_DEFAULT;
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "p.Base",
                BinaryClassKind::Class,
                vec![prop, getter, other, other_getter],
            )],
        );

        let path = tmp.path().join("app/src/main/kotlin/p/A.kt");
        let fid = idx.file_id_for_path(&path).unwrap();
        let actions = crate::code_actions_at(&idx, fid, src, 4, 10);
        let implement = actions
            .iter()
            .find(|a| a.title.starts_with("Implement missing members"))
            .unwrap_or_else(|| panic!("expected Implement missing members: {actions:?}"));
        assert_eq!(implement.title, "Implement missing members (1)");
        let text = &implement.edits[0].new_text;
        assert!(text.contains("override val name: String"), "{text}");
        assert!(!text.contains("getName"), "getter must be folded into the property: {text}");
        assert!(!text.contains("other"), "concrete property must not be stubbed: {text}");
    }

    /// #208: a trailing comma after the last enum entry is replaced by `;`, not duplicated.
    #[test]
    fn code_actions_enum_members_after_trailing_comma() {
        let src = "package p\n\ninterface Ranker {\n    fun rank(): Int\n}\n\nenum class Rank : Ranker {\n    LOW,\n    HIGH,\n}\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let path = tmp.path().join("app/src/main/kotlin/p/A.kt");
        let fid = idx.file_id_for_path(&path).unwrap();
        let actions = crate::code_actions_at(&idx, fid, src, 6, 12);
        let implement = actions
            .iter()
            .find(|a| a.title.starts_with("Implement missing members"))
            .unwrap_or_else(|| panic!("expected Implement missing members: {actions:?}"));
        let applied = apply_code_action_edits(src, &implement.edits);
        assert!(applied.contains("HIGH;"), "trailing comma must become `;`: {applied}");
        assert!(!applied.contains("HIGH,;"), "{applied}");
        assert!(applied.contains("override fun rank"), "{applied}");
    }

    /// #209: wildcard, aliased and operator imports are never dropped; only the truly unused one.
    #[test]
    fn code_actions_organize_imports_keeps_wildcard_alias_and_operator_imports() {
        let src = "package p\n\nimport p.b.B as Bee\nimport p.a.*\nimport p.ops.plus\nimport p.unused.X\n\nclass C(val b: Bee)\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let path = tmp.path().join("app/src/main/kotlin/p/A.kt");
        let fid = idx.file_id_for_path(&path).unwrap();
        let actions = crate::code_actions_at(&idx, fid, src, 7, 12);
        let organize = actions
            .iter()
            .find(|a| a.title == "Organize imports")
            .unwrap_or_else(|| panic!("expected Organize imports: {actions:?}"));
        let applied = apply_code_action_edits(src, &organize.edits);
        assert_eq!(
            applied,
            "package p\n\nimport p.a.*\nimport p.b.B as Bee\nimport p.ops.plus\n\nclass C(val b: Bee)\n"
        );
    }

    /// #294: KDoc `[Widget]` and Javadoc `{@link Widget}` references are usages, so organize
    /// imports must keep the import that resolves them (and still drop a truly unused one).
    #[test]
    fn code_actions_organize_imports_keeps_doc_referenced_imports() {
        let kt = "package p\n\nimport p.model.Widget\nimport p.unused.X\n\n/** Renders a [Widget]. */\nfun render() = Unit\n";
        let java = "package p;\n\nimport p.model.Widget;\nimport p.unused.X;\n\n/** Renders a {@link Widget}. */\nclass Screen {}\n";
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/p/Screen.kt", kt),
            ("app/src/main/java/p/Screen.java", java),
            ("app/src/main/kotlin/p/model/Widget.kt", "package p.model\nclass Widget\n"),
        ]);

        for (rel, src) in [
            ("app/src/main/kotlin/p/Screen.kt", kt),
            ("app/src/main/java/p/Screen.java", java),
        ] {
            let fid = idx.file_id_for_path(&tmp.path().join(rel)).unwrap();
            let actions = crate::code_actions_at(&idx, fid, src, 0, 0);
            let organize = actions
                .iter()
                .find(|a| a.title == "Organize imports")
                .unwrap_or_else(|| panic!("expected Organize imports for {rel}: {actions:?}"));
            let applied = apply_code_action_edits(src, &organize.edits);
            assert!(
                applied.contains("p.model.Widget"),
                "doc-referenced import must be kept in {rel}: {applied}"
            );
            assert!(
                !applied.contains("p.unused.X"),
                "truly unused import must still be removed in {rel}: {applied}"
            );
        }
    }

    /// #295: Java classes get `Implement missing members` too, rendered as Java stubs.
    #[test]
    fn code_actions_implement_missing_members_java() {
        let iface = "package p;\n\ninterface Listener { void onEvent(String s); }\n";
        let src = "package p;\n\nclass Impl implements Listener {\n}\n";
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/java/p/Listener.java", iface),
            ("app/src/main/java/p/Impl.java", src),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/Impl.java"))
            .unwrap();
        let (line, col) = line_col_of(src, "Impl", 0);
        let actions = crate::code_actions_at(&idx, fid, src, line, col);
        let implement = actions
            .iter()
            .find(|a| a.title.starts_with("Implement missing members"))
            .unwrap_or_else(|| panic!("expected Implement missing members: {actions:?}"));
        assert_eq!(implement.title, "Implement missing members (1)");
        let applied = apply_code_action_edits(src, &implement.edits);
        assert!(applied.contains("@Override"), "{applied}");
        assert!(
            applied.contains("public void onEvent(String s)"),
            "{applied}"
        );
        assert!(
            applied.contains("throw new UnsupportedOperationException"),
            "{applied}"
        );
        assert!(!applied.contains("override fun"), "{applied}");
    }

    /// #295: binary Java supertypes (e.g. `Runnable`) render Java stubs in a Java file.
    #[test]
    fn code_actions_implement_missing_members_java_binary() {
        let src = "package p;\n\nclass Impl implements Runnable {\n}\n";
        let (tmp, mut idx) = build_single_file(&[("app/src/main/java/p/Impl.java", src)]);
        let run = mk_binary_member("run", true, None, &[], &[], "Unit");
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "java.lang.Runnable",
                BinaryClassKind::Interface,
                vec![run],
            )],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/Impl.java"))
            .unwrap();
        let (line, col) = line_col_of(src, "Impl", 0);
        let actions = crate::code_actions_at(&idx, fid, src, line, col);
        let implement = actions
            .iter()
            .find(|a| a.title.starts_with("Implement missing members"))
            .unwrap_or_else(|| panic!("expected Implement missing members: {actions:?}"));
        let applied = apply_code_action_edits(src, &implement.edits);
        assert!(applied.contains("public void run()"), "{applied}");
    }

    /// #249: safe delete removes a declaration (and its whole line block) when nothing references it.
    #[test]
    fn code_actions_safe_delete_unreferenced_declaration() {
        let src = "package p\n\nfun unused(): Int = 1\n\nfun used(): Int = 2\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(src, "unused", 0);
        let actions = crate::code_actions_at(&idx, fid, src, line, col);
        let del = actions
            .iter()
            .find(|a| a.title == "Safe Delete 'unused'")
            .unwrap_or_else(|| panic!("expected Safe Delete: {actions:?}"));
        assert_eq!(del.kind.as_str(), "refactor");
        let applied = apply_code_action_edits(src, &del.edits);
        assert_eq!(applied, "package p\n\nfun used(): Int = 2\n");
    }

    /// #249: safe delete is never offered when a reference would be left dangling.
    #[test]
    fn code_actions_safe_delete_refuses_referenced_declaration() {
        let src = "package p\n\nfun used(): Int = 2\n\nfun call(): Int = used()\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(src, "used", 0);
        let actions = crate::code_actions_at(&idx, fid, src, line, col);
        assert!(
            actions.iter().all(|a| !a.title.starts_with("Safe Delete")),
            "referenced declaration must not be deletable: {actions:?}"
        );
        // Not offered on usages either (only declarations are anchors).
        let (call_line, call_col) = line_col_of(src, "used", 1);
        let at_call = crate::code_actions_at(&idx, fid, src, call_line, call_col);
        assert!(
            at_call.iter().all(|a| !a.title.starts_with("Safe Delete")),
            "safe delete must not be offered on a usage: {at_call:?}"
        );
    }

    /// #249: a reference from another file also blocks safe delete.
    #[test]
    fn code_actions_safe_delete_refuses_cross_file_reference() {
        let a = "package p\n\nfun shared(): Int = 1\n";
        let b = "package p\n\nfun use(): Int = shared()\n";
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/p/A.kt", a),
            ("app/src/main/kotlin/p/B.kt", b),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(a, "shared", 0);
        let actions = crate::code_actions_at(&idx, fid, a, line, col);
        assert!(
            actions.iter().all(|a| !a.title.starts_with("Safe Delete")),
            "cross-file reference must block safe delete: {actions:?}"
        );
    }

    /// #249: deleting a type must also account for references to its members.
    #[test]
    fn code_actions_safe_delete_type_checks_member_references() {
        let src = "package p\n\nclass Box {\n    fun take(): Int = 1\n}\n\nfun use(): Int = Box().take()\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(src, "Box", 0);
        let actions = crate::code_actions_at(&idx, fid, src, line, col);
        assert!(
            actions.iter().all(|a| !a.title.starts_with("Safe Delete")),
            "referenced type/member must block safe delete: {actions:?}"
        );
    }

    /// #249: a member with no external references is deleted alone, leaving its class intact.
    #[test]
    fn code_actions_safe_delete_unreferenced_member_only() {
        let src = "package p\n\nclass Box {\n    fun unused(): Int = 1\n    fun used(): Int = 2\n}\n\nfun f(): Int = Box().used()\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(src, "unused", 0);
        let actions = crate::code_actions_at(&idx, fid, src, line, col);
        let del = actions
            .iter()
            .find(|a| a.title == "Safe Delete 'unused'")
            .unwrap_or_else(|| panic!("expected Safe Delete: {actions:?}"));
        let applied = apply_code_action_edits(src, &del.edits);
        assert!(!applied.contains("fun unused"), "{applied}");
        assert!(applied.contains("class Box {"), "{applied}");
        assert!(applied.contains("fun used(): Int = 2"), "{applied}");
    }

    /// #249: self-references inside the declaration are deleted with it, not treated as blockers.
    #[test]
    fn code_actions_safe_delete_allows_self_recursive_body() {
        let src = "package p\n\nfun fact(n: Int): Int = if (n <= 1) 1 else n * fact(n - 1)\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(src, "fact", 0);
        let actions = crate::code_actions_at(&idx, fid, src, line, col);
        let del = actions
            .iter()
            .find(|a| a.title == "Safe Delete 'fact'")
            .unwrap_or_else(|| panic!("expected Safe Delete: {actions:?}"));
        let applied = apply_code_action_edits(src, &del.edits);
        assert_eq!(applied, "package p\n\n");
    }

    /// #249: deleting one primary-constructor parameter would leave a malformed signature and
    /// stale positional call sites, so it is refused.
    #[test]
    fn code_actions_safe_delete_refuses_primary_constructor_property() {
        let src = "package p\n\ndata class Person(val name: String, val age: Int)\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(src, "name", 0);
        let actions = crate::code_actions_at(&idx, fid, src, line, col);
        assert!(
            actions.iter().all(|a| !a.title.starts_with("Safe Delete")),
            "constructor parameter must not be safe-deletable: {actions:?}"
        );
    }

    /// #249: deleting a non-final enum entry takes its comma separator, leaving valid syntax.
    #[test]
    fn code_actions_safe_delete_enum_entry_keeps_syntax_valid() {
        let src = "package p\n\nenum class E { A, B }\n\nfun use(): E = E.B\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = line_col_of(src, " A", 0);
        let actions = crate::code_actions_at(&idx, fid, src, line, col + 1);
        let del = actions
            .iter()
            .find(|a| a.title == "Safe Delete 'A'")
            .unwrap_or_else(|| panic!("expected Safe Delete for enum entry: {actions:?}"));
        let applied = apply_code_action_edits(src, &del.edits);
        assert_eq!(applied, "package p\n\nenum class E { B }\n\nfun use(): E = E.B\n");
    }

    /// #227: a local extension function declared inside a function body is in dispatch scope,
    /// so an explicit-receiver call resolves exactly like a top-level extension.
    #[test]
    fn local_extension_function_is_in_dispatch_scope() {
        let source = r#"package p

class Target
class Other

fun use(t: Target, o: Other) {
    fun Target.fmt() = "t"
    fun Other.fmt() = "o"
    t.fmt()
    o.fmt()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", source)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for (nth, recv) in [(0, "Target"), (1, "Other")] {
            let (line, col) = line_col_of(source, ".fmt()", nth + 2);
            match resolve_at_with_mode(&idx, fid, line, col + 1, ResolveMode::Strict) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).fqn, "p.use.fmt");
                    assert_eq!(idx.decl(did).receiver_type.as_deref(), Some(recv));
                }
                other => panic!("expected local extension {recv}.fmt, got {other:?}"),
            }
        }
    }

    /// #228: member extensions declared in a class are in dispatch scope when that class is an
    /// implicit receiver (`with`/`apply`/`run`, receiver lambda, enclosing extension receiver).
    #[test]
    fn member_extensions_of_implicit_receivers_resolve() {
        let source = r#"package p

class Host {
    fun Target.fmt() = 1
}
class Target

fun use(h: Host) {
    with(h) { Target().fmt() }
    h.apply { Target().fmt() }
    h.run { Target().fmt() }
}

fun Host.ext() {
    Target().fmt()
}

fun build(block: Host.() -> Unit) {}
fun useLambda() {
    build { Target().fmt() }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", source)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for nth in 0..5 {
            let (line, col) = line_col_of(source, "Target().fmt()", nth);
            resolve_ws_strict(&idx, fid, line, col + 9, "p.Host.fmt");
        }
    }


    /// #251: extensions on function-type receivers must match both the sugar form
    /// (`(A, B) -> R`) and the explicit JVM `FunctionN` form, and only the matching arity.
    #[test]
    fn function_type_receiver_extensions_match_sugar_and_function_n() {
        let src = r#"package p

fun <A, B, R> ((A, B) -> R).curried(): (A) -> (B) -> R = TODO()
fun <A, B, C, R> ((A, B, C) -> R).curried(): (A) -> (B) -> (C) -> R = TODO()
fun <A, B, R> ((A, B) -> R).sugar(): R = TODO()
fun <A, B, R> Function2<A, B, R>.explicit(): R = TODO()

fun use(f: (Int, Int) -> Int, g: (Int, Int, Int) -> Int) {
    f.curried()
    g.curried()
    f.sugar()
    f.explicit()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for (nth, expected_params) in [(2usize, 2usize), (3, 3)] {
            match resolve_nth(&idx, fid, "curried", nth) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    let recv = idx.decl(did).receiver_type.clone().unwrap_or_default();
                    let arity = TypeExpr::parse(&recv).function_arity().unwrap_or(0);
                    assert_eq!(
                        arity, expected_params,
                        "curried occurrence {nth} must bind the {expected_params}-parameter overload, got receiver {recv}"
                    );
                }
                other => panic!("expected curried extension for occurrence {nth}, got {other:?}"),
            }
        }
        for name in ["sugar", "explicit"] {
            match resolve_nth(&idx, fid, name, 1) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert!(idx.decl(did).receiver_type.is_some(), "{name} must resolve")
                }
                other => panic!("expected {name} extension, got {other:?}"),
            }
        }
    }

    /// #253: a class-level type parameter must be substituted from the receiver before
    /// scoring argument hints, so `Box<String>.put("s")` prefers `put(x: T)` over `put(x: Any)`.
    #[test]
    fn class_type_parameter_is_substituted_before_argument_scoring() {
        for any_first in [false, true] {
            let members = if any_first {
                "    fun put(x: Any) {}\n    fun put(x: T) {}\n"
            } else {
                "    fun put(x: T) {}\n    fun put(x: Any) {}\n"
            };
            let src = format!(
                "package p\n\nclass Box<T> {{\n{members}}}\n\nfun use(b: Box<String>) {{\n    b.put(\"s\")\n}}\n"
            );
            let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src.as_str())]);
            let fid = idx
                .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
                .unwrap();
            match resolve_nth(&idx, fid, "put", 2) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                    idx.decl(did).params.first().and_then(|p| p.type_ref.as_deref()),
                    Some("T"),
                    "any_first={any_first}: b.put(\"s\") must bind put(x: T)"
                ),
                other => panic!("any_first={any_first}: expected put overload, got {other:?}"),
            }
        }
    }

    fn binary_member_param_type(idx: &WorkspaceIndex, fqn: &str, member_index: u32) -> Vec<String> {
        idx.binary
            .lookup_fqn(fqn)
            .unwrap_or_else(|| panic!("binary class {fqn}"))
            .members
            .get(member_index as usize)
            .unwrap_or_else(|| panic!("member {member_index} of {fqn}"))
            .param_types()
            .iter()
            .map(|t| t.to_string())
            .collect()
    }

    /// Binary member lookup must substitute the receiver's class type arguments into the
    /// candidate parameter types before scoring argument hints (the binary analogue of #253).
    #[test]
    fn binary_class_type_parameter_is_substituted_before_argument_scoring() {
        for any_first in [false, true] {
            let members = if any_first {
                vec![
                    mk_binary_member("put", true, None, &[("x", "Any")], &[], "Unit"),
                    mk_binary_member("put", true, None, &[("x", "T")], &[], "Unit"),
                ]
            } else {
                vec![
                    mk_binary_member("put", true, None, &[("x", "T")], &[], "Unit"),
                    mk_binary_member("put", true, None, &[("x", "Any")], &[], "Unit"),
                ]
            };
            let mut box_cls = mk_binary_class("com.lib.Box", BinaryClassKind::Class, members);
            box_cls.type_params = vec!["T".to_string()];
            let (tmp, mut idx) = build_single_file(&[(
                "app/src/main/kotlin/p/Use.kt",
                "package p\nfun use(b: com.lib.Box<Int>) {\n    b.put(\"x\")\n    b.put(1)\n}\n",
            )]);
            add_binary_classes(&mut idx, vec![box_cls]);
            let fid = idx
                .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
                .unwrap();
            let any_index = if any_first { 0 } else { 1 };
            let t_index = if any_first { 1 } else { 0 };
            match resolve_nth(&idx, fid, "put", 0) {
                Some(ResolvedTarget::BinarySymbol {
                    fqn, member_index, ..
                }) => {
                    assert_eq!(fqn, "com.lib.Box");
                    assert_eq!(
                        member_index,
                        Some(any_index),
                        "any_first={any_first}: b.put(\"x\") must reject the T=Int overload"
                    );
                    assert_eq!(
                        binary_member_param_type(&idx, &fqn, any_index),
                        vec!["Any".to_string()]
                    );
                }
                other => panic!("any_first={any_first}: expected put overload, got {other:?}"),
            }
            match resolve_nth(&idx, fid, "put", 1) {
                Some(ResolvedTarget::BinarySymbol {
                    fqn, member_index, ..
                }) => {
                    assert_eq!(fqn, "com.lib.Box");
                    assert_eq!(
                        member_index,
                        Some(t_index),
                        "any_first={any_first}: b.put(1) must bind the T=Int overload"
                    );
                    assert_eq!(
                        binary_member_param_type(&idx, &fqn, t_index),
                        vec!["T".to_string()]
                    );
                }
                other => panic!("any_first={any_first}: expected put overload, got {other:?}"),
            }
        }
    }

    /// A binary receiver's type arguments must disambiguate same-arity overloads in both
    /// directions: `Map2<String, Int>` binds `put(K, V)` to `(String, Int)`.
    #[test]
    fn binary_map_type_arguments_disambiguate_overloads() {
        let mut map_cls = mk_binary_class(
            "com.lib.Map2",
            BinaryClassKind::Interface,
            vec![
                mk_binary_member(
                    "put",
                    true,
                    None,
                    &[("key", "K"), ("value", "V")],
                    &[],
                    "Unit",
                ),
                mk_binary_member(
                    "put",
                    true,
                    None,
                    &[("key", "String"), ("value", "Any")],
                    &[],
                    "Unit",
                ),
            ],
        );
        map_cls.type_params = vec!["K".to_string(), "V".to_string()];
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
fun use(m: com.lib.Map2<String, Int>, k: String) {
    m.put(k, 1)
    m.put(1, "x")
}
"#,
        )]);
        add_binary_classes(&mut idx, vec![map_cls]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        match resolve_nth(&idx, fid, "put", 0) {
            Some(ResolvedTarget::BinarySymbol { member_index, .. }) => assert_eq!(
                member_index,
                Some(0),
                "m.put(k, 1) must bind put(K, V) with K=String, V=Int"
            ),
            other => panic!("expected put(K, V), got {other:?}"),
        }
        match resolve_nth(&idx, fid, "put", 1) {
            Some(ResolvedTarget::BinarySymbol { member_index, .. }) => assert_eq!(
                member_index,
                Some(1),
                "m.put(1, \"x\") must bind the non-generic overload"
            ),
            other => panic!("expected put(String, Any), got {other:?}"),
        }
    }

    /// A `Chain` argument hint (`foo()`) only resolves when the binary lookup passes the
    /// caller file: `MutableList<String>.add(foo())` must prefer `add(E)` over `add(Int)`.
    #[test]
    fn binary_chain_argument_hint_resolves_with_caller_file() {
        let mut list_cls = mk_binary_class(
            "com.lib.StringList",
            BinaryClassKind::Interface,
            vec![
                mk_binary_member("add", true, None, &[("element", "Int")], &[], "Boolean"),
                mk_binary_member("add", true, None, &[("element", "E")], &[], "Boolean"),
            ],
        );
        list_cls.type_params = vec!["E".to_string()];
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
fun foo(): String = ""
fun use(list: com.lib.StringList<String>) {
    list.add(foo())
}
"#,
        )]);
        add_binary_classes(&mut idx, vec![list_cls]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        match resolve_nth(&idx, fid, "add", 0) {
            Some(ResolvedTarget::BinarySymbol {
                fqn, member_index, ..
            }) => assert_eq!(
                (fqn.as_str(), member_index),
                ("com.lib.StringList", Some(1)),
                "list.add(foo()) must bind add(E) with E=String, not add(Int)"
            ),
            other => panic!("expected add(E), got {other:?}"),
        }
    }

    /// A binary container's type argument must flow into a member return type:
    /// `List<String>.get(0).length` resolves `length` on `String`.
    #[test]
    fn binary_list_member_return_type_substitutes_type_argument() {
        let mut list_cls = mk_binary_class(
            "com.lib.ListBox",
            BinaryClassKind::Interface,
            vec![mk_binary_member(
                "get",
                true,
                None,
                &[("index", "Int")],
                &[],
                "E",
            )],
        );
        list_cls.type_params = vec!["E".to_string()];
        let string = mk_binary_class(
            "com.lib.Widget",
            BinaryClassKind::Class,
            vec![mk_binary_member("length", false, None, &[], &[], "Int")],
        );
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p
fun use(xs: com.lib.ListBox<Widget>) {
    xs.get(0).length
}
"#,
        )]);
        add_binary_classes(&mut idx, vec![list_cls, string]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        expect_binary(&idx, fid, "length", 0, "com.lib.Widget", "length");
    }

    /// #254: a lambda argument is only applicable to a function-typed parameter, so it must
    /// beat a value parameter of the same arity (and its arity disambiguates overloads).
    #[test]
    fn lambda_argument_prefers_function_type_overload() {
        for value_first in [false, true] {
            let members = if value_first {
                "fun show(text: String) {}\nfun show(content: () -> Unit) {}\n"
            } else {
                "fun show(content: () -> Unit) {}\nfun show(text: String) {}\n"
            };
            let src = format!("package p\n\n{members}\nfun probe() {{\n    show {{ }}\n}}\n");
            let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src.as_str())]);
            let fid = idx
                .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
                .unwrap();
            match resolve_nth(&idx, fid, "show", 2) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                    idx.decl(did).params.first().and_then(|p| p.type_ref.as_deref()),
                    Some("() -> Unit"),
                    "value_first={value_first}: show {{ }} must bind the function-typed overload"
                ),
                other => panic!("value_first={value_first}: expected show overload, got {other:?}"),
            }
        }
    }

    /// #254: an explicit lambda parameter count must disambiguate same-named function types.
    #[test]
    fn lambda_arity_disambiguates_function_type_overloads() {
        let src = r#"package p

fun pick(cb: () -> Unit) {}
fun pick(cb: (Int) -> Unit) {}

fun probe() {
    pick { x -> }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_nth(&idx, fid, "pick", 2) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                idx.decl(did).params.first().and_then(|p| p.type_ref.as_deref()),
                Some("(Int) -> Unit"),
                "pick {{ x -> }} must bind the one-parameter lambda overload"
            ),
            other => panic!("expected pick overload, got {other:?}"),
        }
    }

    /// #255: named arguments must mark the parameters they satisfy, so an overload missing a
    /// required parameter is inapplicable even when the argument count fits.
    #[test]
    fn named_arguments_make_inapplicable_overload_lose() {
        for inapplicable_first in [false, true] {
            let members = if inapplicable_first {
                "    fun f(a: Int = 0, b: String) = 1\n    fun f(a: Int, b: String = \"\") = 2\n"
            } else {
                "    fun f(a: Int, b: String = \"\") = 2\n    fun f(a: Int = 0, b: String) = 1\n"
            };
            let src = format!(
                "package p\n\nclass C {{\n{members}}}\n\nfun probe(c: C) {{\n    c.f(a = 1)\n}}\n"
            );
            let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src.as_str())]);
            let fid = idx
                .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
                .unwrap();
            match resolve_nth(&idx, fid, "f", 2) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    let d = idx.decl(did);
                    assert!(
                        !d.params[0].has_default && d.params[1].has_default,
                        "inapplicable_first={inapplicable_first}: c.f(a = 1) must bind f(a: Int, b: String = \"\"), got {} {:?}",
                        d.fqn,
                        d.params.iter().map(|p| (&p.name, p.has_default)).collect::<Vec<_>>()
                    );
                }
                other => panic!("inapplicable_first={inapplicable_first}: expected f overload, got {other:?}"),
            }
        }
    }

    /// #257: a multi-parameter supertype must regroup nested type arguments instead of slicing
    /// the flattened token run (`Root<List<T>, U>` -> R=List<T>, S=U).
    #[test]
    fn multi_argument_supertype_keeps_nested_first_argument() {
        let src = r#"package p
interface Root<R, S> { fun first(): R; fun second(): S }
class Marker { fun markerOnly(): Marker = this }
class Leaf<T> : Root<List<T>, T>
fun use(l: Leaf<Marker>) = l.first().first().markerOnly()
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "markerOnly")
            .nth(1)
            .cloned()
            .expect("markerOnly call");
        match resolve_occurrence_with_mode(&idx, fid, &occ, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Marker.markerOnly")
            }
            other => panic!("nested supertype arguments were mis-bound, got {other:?}"),
        }
    }

    /// #257: a function type as the first supertype argument must survive regrouping
    /// (`Node<() -> Marker>` must bind N to the whole function type, not to `Marker`).
    #[test]
    fn function_type_supertype_argument_is_preserved() {
        let src = r#"package p
interface Node<N> { fun node(): N }
class Marker { fun markerOnly(): Marker = this }
class F : Node<() -> Marker>
fun useF(f: F) {
    val cb = f.node()
    cb().markerOnly()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "markerOnly")
            .nth(1)
            .cloned()
            .expect("markerOnly call");
        match resolve_occurrence_with_mode(&idx, fid, &occ, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.Marker.markerOnly")
            }
            other => panic!("function-type supertype argument was truncated, got {other:?}"),
        }
    }

    /// #369: a named-argument call must keep the call's argument-type hints, so a
    /// same-named-parameter overload with an incompatible parameter type cannot win the
    /// default-argument tie-break.
    #[test]
    fn named_arg_call_keeps_argument_type_hints() {
        let src = r#"package p

fun ov(x: Int) {}
fun ov(x: String, y: Int = 0) {}

fun cases() {
    ov(x = "s")
    ov(x = 1)
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let named: Vec<_> = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.kind == knav_syntax::OccKind::NamedArg)
            .cloned()
            .collect();
        assert_eq!(named.len(), 2, "two named arguments expected");
        for (occ, expected) in named.iter().zip(["String", "Int"]) {
            match resolve_occurrence_with_mode(&idx, fid, occ, ResolveMode::Strict) {
                Some(ResolvedTarget::NamedParam { decl, .. }) => assert_eq!(
                    idx.decl(decl).params[0].type_ref.as_deref(),
                    Some(expected),
                    "ov(x = ...) must bind the {expected} overload, got {}",
                    idx.decl(decl).fqn
                ),
                other => panic!("expected the {expected} overload, got {other:?}"),
            }
        }
    }

    /// #371: synthetic Kotlin builtin members must declare parameter names so named
    /// arguments on stdlib members resolve instead of falling through to nothing.
    #[test]
    fn builtin_stdlib_member_named_arguments_resolve() {
        let src = r#"package p

fun cases(l: MutableList<String>, s: String, m: MutableMap<String, Int>) {
    l.removeAt(index = 0)
    l.subList(fromIndex = 0, toIndex = 1)
    m.getOrDefault(key = "k", defaultValue = 1)
    s.substring(startIndex = 1)
}
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let builtins = knav_binary::BinaryIndex::build(&[], None, None);
        add_binary_classes(&mut idx, builtins.classes);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let named: Vec<_> = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.kind == knav_syntax::OccKind::NamedArg)
            .cloned()
            .collect();
        let expected = [
            "removeAt",
            "subList",
            "subList",
            "getOrDefault",
            "getOrDefault",
            "substring",
        ];
        assert_eq!(named.len(), expected.len(), "named arguments: {named:?}");
        for (occ, member) in named.iter().zip(expected) {
            match resolve_occurrence_with_mode(&idx, fid, occ, ResolveMode::Strict) {
                Some(ResolvedTarget::BinarySymbol { member_name, .. }) => assert_eq!(
                    member_name.as_deref(),
                    Some(member),
                    "{} = ... must bind {member}",
                    occ.name
                ),
                other => panic!("{} = ... expected {member}, got {other:?}", occ.name),
            }
        }
    }

    /// #372: `: super(name = ...)` delegates to the superclass constructor even when an
    /// interface is listed first in the supertype list.
    #[test]
    fn secondary_ctor_super_named_arg_skips_interface_supertype() {
        let src = r#"package p

open class Base(val name: String)
interface Marker

class Sub : Marker, Base(name = "x") {
    constructor() : super(name = "y")
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let named: Vec<_> = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.kind == knav_syntax::OccKind::NamedArg && o.name == "name")
            .cloned()
            .collect();
        assert_eq!(named.len(), 2, "Base(name = ...) and super(name = ...)");
        for mode in [ResolveMode::Lenient, ResolveMode::Strict] {
            match resolve_occurrence_with_mode(&idx, fid, &named[1], mode) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                    idx.decl(did).fqn,
                    "p.Base.name",
                    "{mode:?}: : super(name = ...) must bind Base.name"
                ),
                other => panic!("{mode:?}: expected Base.name, got {other:?}"),
            }
        }
    }

    /// I1 regression (Thunderbird `QrCodePayloadValidatorTest.kt:256`): a synthesized
    /// `data class` `.copy(...)` occurrence Strict-resolves to the data class itself, so
    /// `find_references` for that class MUST round-trip and contain the `copy` occurrence.
    /// Before the fix the reference scan only matched the class name and silently dropped it.
    #[test]
    fn data_class_copy_call_roundtrips_through_strict_definition() {
        let src = r#"package p

data class Outer(val x: Int) {
    data class Inner(val authenticationType: Int, val host: String)
}

fun use(server: Outer.Inner) {
    server.copy(authenticationType = 3)
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let copy = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "copy")
            .cloned()
            .expect("copy occurrence");
        let target = resolve_occurrence_with_mode(&idx, fid, &copy, ResolveMode::Strict)
            .expect("Strict must resolve the synthesized copy");
        let ResolvedTarget::WorkspaceDecl(did) = target else {
            panic!("expected a workspace declaration, got {target:?}");
        };
        assert_eq!(idx.decl(did).fqn, "p.Outer.Inner");
        let refs = find_references_for_decl(&idx, did, false);
        assert!(
            refs.iter().any(|r| r.file_id == Some(fid) && r.span == copy.span),
            "find_references({}) must contain the `copy` occurrence at {:?}: {refs:?}",
            idx.decl(did).fqn,
            copy.span
        );

        // The `copy` call site is a reference for navigation, but renaming the class must never
        // rewrite the `copy` name (it is not the class name).
        let decl = idx.decl(did);
        let edits = plan_rename(
            &idx,
            did.file,
            decl.name_span.start_line,
            decl.name_span.start_col,
            "Inner2",
        )
        .expect("data class rename should be planned");
        let path = idx.file(fid).path.clone();
        assert!(
            !edits.iter().any(|e| e.path == path && e.span == copy.span),
            "rename must not rewrite the `copy` occurrence: {edits:?}"
        );
        assert!(
            edits
                .iter()
                .any(|e| e.span == decl.name_span && e.new_text == "Inner2"),
            "rename must rewrite the class declaration: {edits:?}"
        );
    }

    /// `copy` is synthesized for every data class, so its name is present in hundreds of files.
    /// A `.copy(...)` call can only belong to the target when every named argument names one of
    /// the target's parameters; the reference scan must use that necessary condition to keep
    /// unrelated copy files out of Strict verification (Thunderbird references p95).
    #[test]
    fn data_class_copy_candidates_are_filtered_by_named_args() {
        let mut files: Vec<(String, String)> = Vec::new();
        files.push((
            "app/src/main/kotlin/p/Target.kt".to_string(),
            r#"package p

data class Target(val a: Int, val b: String)
"#
            .to_string(),
        ));
        // Compatible copy site in a file that never names `Target`: the receiver type comes from
        // a lambda parameter, exactly like Thunderbird's `INPUT.updateOutgoingServer { server -> }`.
        files.push((
            "app/src/main/kotlin/p/UseTarget.kt".to_string(),
            r#"package p

fun useTarget(block: Target.() -> Unit) = Unit

fun callIt() {
    useTarget { copy(a = 1) }
}
"#
            .to_string(),
        ));
        // Unrelated data classes whose copy calls pass named arguments Target does not have.
        for i in 0..20 {
            files.push((
                format!("app/src/main/kotlin/p/Other{i}.kt"),
                format!(
                    r#"package p

data class Other{i}(val zzz{i}: Int)

fun use{i}(o: Other{i}) {{
    o.copy(zzz{i} = 1)
}}
"#
                ),
            ));
        }
        let files: Vec<(&str, &str)> = files.iter().map(|(p, c)| (p.as_str(), c.as_str())).collect();
        let (tmp, idx) = build_single_file(&files);
        let target_file = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Target.kt"))
            .unwrap();
        let target = knav_index::DeclId { file: target_file, idx: 0 };

        let (refs, copy_scans) =
            crate::references::find_references_for_decl_counting(&idx, target, false);

        assert_eq!(
            copy_scans, 1,
            "only the copy call passing Target's named argument may reach Strict resolution"
        );
        assert!(
            refs.iter().any(|r| r.path.ends_with("UseTarget.kt")),
            "the compatible copy site must still be a reference: {refs:?}"
        );
    }

    /// The reference scan must filter occurrences by name BEFORE paying for Strict
    /// resolution: a file full of unrelated identifiers may never reach the resolver.
    #[test]
    fn references_only_strict_resolve_name_matching_occurrences() {
        let many_others = (0..80)
            .map(|i| format!("    val other{i} = {i}\n"))
            .collect::<String>();
        let source = format!(
            r#"package p

fun target(): Int = 1

fun use() {{
{many_others}    target()
}}
"#
        );
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/Refs.kt", source.as_str())]);
        let file = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Refs.kt"))
            .unwrap();
        let target = knav_index::DeclId { file, idx: 0 };

        let (refs, strict_scans) =
            crate::references::find_references_for_decl_counting_strict(&idx, target, false);

        assert_eq!(
            strict_scans, 1,
            "only the single `target()` call occurrence may reach Strict resolution"
        );
        assert!(
            refs.iter().any(|r| r.path.ends_with("Refs.kt")),
            "the call must still be a reference: {refs:?}"
        );
    }

    /// #451: a nested type of a subtype must never join the override family of a same-named
    /// nested type on the supertype: renaming `Outer.Result` would corrupt `Base.Result`.
    #[test]
    fn override_family_does_not_merge_same_named_nested_types() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Nested.kt",
            r#"package p

open class Base { class Result }

class Outer : Base() { class Result }
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Nested.kt"))
            .unwrap();
        let decl_idx = |suffix: &str| {
            idx.file(fid)
                .summary
                .decls
                .iter()
                .position(|d| d.fqn.ends_with(suffix))
                .unwrap_or_else(|| panic!("missing {suffix}")) as u32
        };
        let base = knav_index::DeclId {
            file: fid,
            idx: decl_idx("Base.Result"),
        };
        let outer = knav_index::DeclId {
            file: fid,
            idx: decl_idx("Outer.Result"),
        };
        let base_span = idx.decl(base).name_span;
        let refs = find_references_for_decl(&idx, outer, true);
        assert!(
            !refs.iter().any(|r| r.file_id == Some(fid) && r.span == base_span),
            "Base.Result leaked into Outer.Result references: {refs:?}"
        );
    }

    /// #451: a Java accessor override (`getTitle`) is an implementation of the Kotlin property
    /// it implements (`val title`).
    #[test]
    fn implementations_unify_java_accessor_with_kotlin_property() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/Model.kt",
                "package p\ninterface Named { val title: String }\n",
            ),
            (
                "app/src/main/java/p/JavaImpl.java",
                r#"package p;
public class JavaImpl implements Named {
    @Override public String getTitle() { return "j"; }
}
"#,
            ),
        ]);
        let kfid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Model.kt"))
            .unwrap();
        let jfid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/JavaImpl.java"))
            .unwrap();
        let prop = decl_named(&idx, kfid, "title", 0);
        let getter = decl_named(&idx, jfid, "getTitle", 0);
        let impls = find_implementations_for_decl(&idx, prop);
        assert!(
            impls.contains(&getter),
            "Java getTitle must implement Kotlin val title: {impls:?}"
        );
    }

    /// #451: a Kotlin `isActive` property is reachable from Java/Kotlin as `active`, so a file
    /// containing only `f.active` must be a candidate file for its references.
    #[test]
    fn property_reference_search_includes_java_accessor_names() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/Flags.kt",
                "package p\nclass Flags { val isActive: Boolean = true }\n",
            ),
            (
                "app/src/main/kotlin/p/Use.kt",
                "package p\nfun read(f: Flags) = if (f.active) 1 else 0\n",
            ),
        ]);
        let ffid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Flags.kt"))
            .unwrap();
        let ufid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        let prop = decl_named(&idx, ffid, "isActive", 0);
        let (line, col) = occ_pos(
            &idx,
            ufid,
            "active",
            Some(knav_syntax::OccKind::MemberAccess),
            None,
            0,
        );
        let refs = find_references_for_decl(&idx, prop, false);
        assert!(
            refs.iter()
                .any(|r| r.file_id == Some(ufid) && (r.span.start_line, r.span.start_col) == (line, col)),
            "f.active must be a reference of isActive: {refs:?}"
        );
    }

    /// #449: `actual typealias Clock = RealClock` must unify in the reverse direction too, so
    /// renaming/refactoring `RealClock.tick` also covers `expect Clock.tick`.
    #[test]
    fn kmp_actual_typealias_reverse_unifies_from_actual_side() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/commonMain/kotlin/p/Clock.kt",
                "package p\nexpect class Clock {\n    fun tick(): Long\n}\n",
            ),
            (
                "app/src/jvmMain/kotlin/p/ClockJvm.kt",
                "package p\nclass RealClock {\n    fun tick(): Long = 7L\n}\nactual typealias Clock = RealClock\n",
            ),
        ]);
        let common = idx
            .file_id_for_path(&tmp.path().join("app/src/commonMain/kotlin/p/Clock.kt"))
            .unwrap();
        let jvm = idx
            .file_id_for_path(&tmp.path().join("app/src/jvmMain/kotlin/p/ClockJvm.kt"))
            .unwrap();
        let expect_tick = decl_named(&idx, common, "tick", 0);
        let real_tick = decl_named(&idx, jvm, "tick", 0);
        let expect_span = idx.decl(expect_tick).name_span;
        let refs = find_references_for_decl(&idx, real_tick, true);
        assert!(
            refs.iter()
                .any(|r| r.file_id == Some(common) && r.span == expect_span),
            "expect Clock.tick missing from RealClock.tick references: {refs:?}"
        );
    }

    /// #449: renaming a parameter onto an overlapping-arity sibling's parameter name must be
    /// refused when a named-argument call site would silently rebind.
    #[test]
    fn rename_param_onto_sibling_param_name_is_rejected() {
        let src = r#"package p

class C {
    fun f(a: String) {}
    fun f(b: Any) {}
}
"#;
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/p/C.kt", src),
            (
                "app/src/main/kotlin/p/UseB.kt",
                "package p\nfun useB(c: C) { c.f(b = \"y\") }\n",
            ),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/C.kt"))
            .unwrap();
        let (line, col) = idx
            .file(fid)
            .summary
            .locals
            .iter()
            .find(|l| l.is_param && l.name == "a")
            .map(|l| (l.decl_span.start_line, l.decl_span.start_col))
            .expect("parameter a");
        let result = plan_rename(&idx, fid, line, col, "b");
        assert!(
            result.is_err(),
            "renaming a -> b must be rejected while `c.f(b = ...)` exists: {result:?}"
        );
    }

    /// #449: a named argument belongs to its innermost enclosing call, not the nearest
    /// preceding one: `y` in `outer(p.copy(x = 1), y = 2)` must not be attributed to `copy`.
    #[test]
    fn copy_named_args_are_attributed_to_the_enclosing_call() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Use.kt",
            r#"package p

data class P(val x: Int)

fun outer(p: P, y: Int) {}

fun use(p: P) {
    outer(p.copy(x = 1), y = 2)
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        let target = decl_named(&idx, fid, "P", 0);
        let copy_span = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "copy")
            .map(|o| o.span)
            .expect("copy occurrence");
        let refs = find_references_for_decl(&idx, target, false);
        assert!(
            refs.iter().any(|r| r.file_id == Some(fid) && r.span == copy_span),
            "p.copy(...) was dropped because `y` was attributed to it: {refs:?}"
        );
    }

    /// #450: `return@foo` inside a differently-named inner lambda belongs to `foo`, not to the
    /// innermost lambda's callee `myInline`.
    #[test]
    fn implicit_label_owner_matches_the_label_name() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/Labels.kt",
            r#"package p

fun myInline(block: () -> Unit) {}

fun foo() {
    myInline { return@foo }
}
"#,
        )]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Labels.kt"))
            .unwrap();
        let foo = decl_named(&idx, fid, "foo", 0);
        let label_span = idx
            .file(fid)
            .summary
            .labels
            .iter()
            .find(|l| !l.is_declaration && l.name == "foo")
            .map(|l| l.span)
            .expect("return@foo label");
        let refs = find_references_for_decl(&idx, foo, true);
        assert!(
            refs.iter().any(|r| r.file_id == Some(fid) && r.span == label_span),
            "return@foo missing from foo references: {refs:?}"
        );
    }

    /// #501: the stdlib container shortcut must not shadow a workspace type that happens to
    /// share a simple name with a stdlib/reactive container (`State`, `Result`, `Flow`, ...).
    #[test]
    fn stdlib_container_shortcut_does_not_shadow_workspace_types() {
        let source = r#"package p

class State<T>(val value: String)

class Result<T>(val payload: String) {
    fun get(): String = payload
}

class Flow<T>(val payload: String) {
    fun first(): String = payload
}

fun f(s: State<Int>, r: Result<Int>, fl: Flow<Int>) {
    val a = s.value
    val b = r.get()
    val c = fl.first()
}
"#;
        let (_tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/Containers.kt", source)]);
        let fid = idx
            .path_to_file
            .iter()
            .find(|(p, _)| p.to_string_lossy().ends_with("Containers.kt"))
            .map(|(_, id)| *id)
            .expect("indexed Containers.kt");
        let f_did = decl_named(&idx, fid, "f", 0);
        let inferred = |marker: &str, chain: &[&str]| {
            let at_byte = source.find(marker).expect("marker") as u32 + marker.len() as u32;
            let chain: Vec<String> = chain.iter().map(|s| (*s).to_string()).collect();
            crate::resolve::infer_chain_type(
                &idx,
                fid,
                &chain,
                at_byte,
                Some(f_did.idx),
                0,
            )
            .map(|t| t.simple_base().to_string())
        };
        assert_eq!(
            inferred("s.value", &["s", "value"]).as_deref(),
            Some("String"),
            "workspace State<T>.value must infer its declared String, not T"
        );
        assert_eq!(
            inferred("r.get()", &["r", "get()"]).as_deref(),
            Some("String"),
            "workspace Result<T>.get() must infer its declared String, not T"
        );
        assert_eq!(
            inferred("fl.first()", &["fl", "first()"]).as_deref(),
            Some("String"),
            "workspace Flow<T>.first() must infer its declared String, not T"
        );
    }

    /// #501: gating on workspace shadowing must not disable the shortcut for real stdlib
    /// collections, even when an unrelated workspace class shares the simple name.
    #[test]
    fn stdlib_container_shortcut_still_applies_to_binary_collections() {
        let source = r#"package p

fun f(xs: java.util.List<Int>) {
    val a = xs.first()
}
"#;
        let (_tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/p/A.kt", source),
            ("app/src/main/kotlin/q/Other.kt", "package q\nclass List\n"),
        ]);
        let fid = idx
            .path_to_file
            .iter()
            .find(|(p, _)| p.to_string_lossy().ends_with("A.kt"))
            .map(|(_, id)| *id)
            .expect("indexed A.kt");
        let f_did = decl_named(&idx, fid, "f", 0);
        let at_byte = source.find("xs.first()").unwrap() as u32 + "xs.first()".len() as u32;
        let inferred = crate::resolve::infer_chain_type(
            &idx,
            fid,
            &["xs".to_string(), "first()".to_string()],
            at_byte,
            Some(f_did.idx),
            0,
        )
        .map(|t| t.simple_base().to_string());
        assert_eq!(inferred.as_deref(), Some("Int"));
    }
}
