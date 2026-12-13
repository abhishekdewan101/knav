use knav_android::{AndroidResourceIndex, ResourceKind};
use knav_index::{BuildOptions, DeclId};
use knav_lsp::{LspEngine, dispatch_request, path_to_uri, register_watched_files};
use knav_project::WorkspaceModel;
use knav_resolve::{
    ResolveMode, ResolvedTarget, find_implementations, find_references, plan_rename, resolve_at,
    resolve_at_with_mode, resolve_android_xml_at,
};
use knav_syntax::{DeclKind, Visibility, kotlin::parse_kotlin};
use lsp_server::{ErrorCode, Message, Request, RequestId};
use lsp_types::*;
use tempfile::tempdir;

/// C1: Renaming `NewsItem.id` must NEVER corrupt `unknownThing.id` via heuristic fallback!
#[test]
fn c1_rename_never_corrupts_unrelated_or_opaque_receivers() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.ex" }"#,
    )
    .unwrap();
    std::fs::write(
        kt.join("Models.kt"),
        r#"package com.ex
data class NewsItem(val id: String)
data class Topic(val id: String)
fun test(n: NewsItem, t: Topic, mystery: UnresolvedExternal) {
    val a = n.id
    val b = t.id
    val c = mystery.id
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine
        .index
        .file_id_for_path(&kt.join("Models.kt"))
        .unwrap();

    // Rename `NewsItem.id` (line 1, col 24)
    let edits = plan_rename(&engine.index, fid, 1, 24, "newsId").unwrap();
    let lines: Vec<u32> = edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(
        lines,
        vec![1, 4],
        "must only rename decl(1) and n.id(4), NOT t.id(5) or mystery.id(6): {edits:?}"
    );
}

/// C2: Function parameter declaration can be hovered/renamed AND `onClick: () -> Unit` never hijacks 2-arg DSL call.
#[test]
fn c2_param_rename_includes_decl_and_respects_lambda_arity() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.ex" }"#,
    )
    .unwrap();
    std::fs::write(
        kt.join("Card.kt"),
        r#"package com.ex
fun Card(onClick: () -> Unit) {
    onClick()
    semantics { onClick(label = "open", action = null) }
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&kt.join("Card.kt")).unwrap();

    // Rename directly at parameter declaration (line 1, col 10)
    let edits = plan_rename(&engine.index, fid, 1, 10, "onCardClick").unwrap();
    let lines: Vec<u32> = edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(
        lines,
        vec![1, 2],
        "must rename param decl(1) + 0-arg call(2), and MUST NOT touch 2-arg DSL call on line 3: {edits:?}"
    );
}

/// C3: Identical interface names in two separate packages must NEVER collide in implementations or rename.
#[test]
fn c3_cross_package_same_interface_name_isolated() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("settings.gradle.kts"),
        r#"include(":modA", ":modB")"#,
    )
    .unwrap();

    let a_kt = root.join("modA/src/main/kotlin/com/a");
    let b_kt = root.join("modB/src/main/kotlin/com/b");
    std::fs::create_dir_all(&a_kt).unwrap();
    std::fs::create_dir_all(&b_kt).unwrap();
    std::fs::write(root.join("modA/build.gradle.kts"), "").unwrap();
    std::fs::write(root.join("modB/build.gradle.kts"), "").unwrap();

    std::fs::write(
        a_kt.join("RepoA.kt"),
        r#"package com.a
interface Repo { fun load(): String }
class RepoImplA : Repo { override fun load(): String = "a" }
fun useA(r: Repo) = r.load()
"#,
    )
    .unwrap();
    std::fs::write(
        b_kt.join("RepoB.kt"),
        r#"package com.b
interface Repo { fun load(): String }
class RepoImplB : Repo { override fun load(): String = "b" }
fun useB(r: Repo) = r.load()
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid_a = engine
        .index
        .file_id_for_path(&a_kt.join("RepoA.kt"))
        .unwrap();

    let impls = find_implementations(&engine.index, fid_a, 1, 12);
    let impl_names: Vec<&str> = impls
        .iter()
        .map(|d| engine.index.decl(*d).name.as_str())
        .collect();
    assert_eq!(impl_names, vec!["RepoImplA"]);

    let edits = plan_rename(&engine.index, fid_a, 1, 22, "fetch").unwrap();
    assert!(
        edits.iter().all(|e| e.path.ends_with("RepoA.kt")),
        "rename leaked into RepoB.kt: {edits:?}"
    );
}

/// C4: Non-ASCII emoji + CJK lines use exact LSP UTF-16 columns for hover & rename.
#[test]
fn c4_utf16_columns_for_emoji_and_cjk() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let line0 = "package com.ex";
    let line1 = r#"fun f() { val s = "🚀你好"; val target = 1; val y = target }"#;
    std::fs::write(kt.join("Utf.kt"), format!("{line0}\n{line1}\n")).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let canon = std::fs::canonicalize(kt.join("Utf.kt")).unwrap();
    let uri = path_to_uri(&canon).unwrap();

    // Compute true UTF-16 column of `target`
    let target_byte = line1.find("target").unwrap();
    let target_utf16 = line1[..target_byte].encode_utf16().count() as u32;

    let hover = engine.handle_hover(HoverParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: Position::new(1, target_utf16),
        },
        work_done_progress_params: Default::default(),
    });
    assert!(
        hover.is_some(),
        "hover at UTF-16 col {target_utf16} must succeed"
    );

    let edit = engine
        .handle_rename(RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(1, target_utf16),
            },
            new_name: "renamed".to_string(),
            work_done_progress_params: Default::default(),
        })
        .unwrap();
    let file_edits = &edit.changes.unwrap()[&uri];
    assert_eq!(file_edits.len(), 2);
    assert_eq!(file_edits[0].range.start.character, target_utf16);
    assert_eq!(file_edits[0].range.end.character, target_utf16 + 6);
}

/// C5: Long non-ASCII Android XML string (>100 bytes CJK) must never panic.
#[test]
fn c5_long_non_ascii_xml_string_no_panic() {
    let tmp = tempdir().unwrap();
    let res = tmp.path().join("res");
    std::fs::create_dir_all(res.join("values-zh")).unwrap();
    let long_zh = "你".repeat(120); // 360 UTF-8 bytes, 120 chars
    let mid_zh = "你".repeat(60); // 180 UTF-8 bytes, 60 chars (previously panicked on &t[..97])
    std::fs::write(
        res.join("values-zh/strings.xml"),
        format!("<resources><string name=\"long_zh\">{long_zh}</string><string name=\"mid_zh\">{mid_zh}</string></resources>"),
    )
    .unwrap();

    let idx = AndroidResourceIndex::build(&[(0, Some("com.ex".to_string()), vec![res])]);
    let hits = idx.lookup(Some("com.ex"), ResourceKind::String, "long_zh", &[0]);
    assert_eq!(hits.len(), 1);
    assert!(hits[0].value_preview.as_deref().unwrap().ends_with("..."));
    let mid_hits = idx.lookup(Some("com.ex"), ResourceKind::String, "mid_zh", &[0]);
    assert_eq!(mid_hits.len(), 1);
}

/// C6: Stale HierarchyData after deleting a function must return None without panicking.
#[test]
fn c6_stale_hierarchy_data_does_not_panic() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        kt.join("A.kt"),
        "package com.ex\nfun a() { b() }\nfun b() {}\n",
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let canon = std::fs::canonicalize(kt.join("A.kt")).unwrap();
    let uri = path_to_uri(&canon).unwrap();

    let items = engine
        .handle_prepare_call_hierarchy(CallHierarchyPrepareParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(2, 4),
            },
            work_done_progress_params: Default::default(),
        })
        .unwrap();

    // Delete `fun b()` via didChange
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "package com.ex\nfun a() {}\n".to_string(),
        }],
    });

    // Must not panic!
    let res = engine.handle_incoming_calls(CallHierarchyIncomingCallsParams {
        item: items[0].clone(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    });
    assert!(res.is_none());
}

/// C8: Opening an extracted external library file under `.knav/cache/sources/` must not pollute workspace or allow rename.
#[test]
fn c8_external_library_file_is_isolated_from_workspace_and_rename() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(kt.join("App.kt"), "package com.ex\nclass App\n").unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    let ext_file = engine.index.cache_dir.join("sources/fake/FakeModifier.kt");
    std::fs::create_dir_all(ext_file.parent().unwrap()).unwrap();
    let ext_code = "package ext.lib\ninterface FakeModifier\n";
    std::fs::write(&ext_file, ext_code).unwrap();
    let ext_uri = path_to_uri(&ext_file).unwrap();

    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: ext_uri.clone(),
            language_id: "kotlin".to_string(),
            version: 1,
            text: ext_code.to_string(),
        },
    });

    // Must NOT appear in workspace/symbol
    let syms = engine
        .handle_workspace_symbol(WorkspaceSymbolParams {
            query: "FakeModifier".to_string(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .unwrap();
    if let WorkspaceSymbolResponse::Flat(list) = syms {
        assert!(
            list.is_empty(),
            "external library file leaked into workspace/symbol: {list:?}"
        );
    }

    // Must refuse rename on external file
    let rename_res = engine.handle_rename(RenameParams {
        text_document_position: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: ext_uri },
            position: Position::new(1, 12),
        },
        new_name: "Hacked".to_string(),
        work_done_progress_params: Default::default(),
    });
    assert!(rename_res.is_err());
}

/// H1 + M4: Property delegation (`by`), callable refs (`::`), destructuring lambdas, `invoke()`,
/// imported `R.drawable`, and exact modifiers (annotation strings must not fake `private`/`data`/`interface`).
#[test]
fn h1_compose_delegates_callable_refs_invoke_imported_r_and_modifiers() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let res = root.join("app/src/main/res/drawable");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&res).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.ex" }"#,
    )
    .unwrap();
    std::fs::write(res.join("ic_star.xml"), "<vector/>").unwrap();
    std::fs::write(
        kt.join("Screen.kt"),
        r#"package com.ex

import com.ex.R.drawable

@Deprecated("private data interface")
class UseCase {
    operator fun invoke(): String = "ok"
}

data class UiState(val count: Int)
class VM {
    val uiState: StateFlow<UiState> = TODO()
    fun onTap() {}
}

fun Screen(vm: VM, uc: UseCase, pairs: Map<String, UiState>) {
    val state by vm.uiState.collectAsStateWithLifecycle()
    val c = state.count
    val fn = vm::onTap
    val res = uc()
    val icon = drawable.ic_star
    pairs.forEach { (k, v) -> val x = v.count }
}
"#,
    )
    .unwrap();

    // Check exact modifier extraction: @Deprecated("private data interface") class UseCase is Public non-data Class!
    let parsed = parse_kotlin(&std::fs::read_to_string(kt.join("Screen.kt")).unwrap());
    let uc_decl = parsed.decls.iter().find(|d| d.name == "UseCase").unwrap();
    assert_eq!(uc_decl.kind, DeclKind::Class);
    assert_eq!(uc_decl.visibility, Visibility::Public);
    assert!(!uc_decl.modifiers.is_data);

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine
        .index
        .file_id_for_path(&kt.join("Screen.kt"))
        .unwrap();

    // 1. `by`-delegated `state.count` -> UiState.count (line 17, col 19)
    match resolve_at(&engine.index, fid, 17, 19).expect("state.count") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.UiState.count")
        }
        other => panic!("expected UiState.count, got {other:?}"),
    }

    // 2. Callable reference `vm::onTap` -> VM.onTap (line 18, col 18)
    match resolve_at(&engine.index, fid, 18, 18).expect("vm::onTap") {
        ResolvedTarget::WorkspaceDecl(d) => assert_eq!(engine.index.decl(d).fqn, "com.ex.VM.onTap"),
        other => panic!("expected VM.onTap, got {other:?}"),
    }

    // 3. `uc()` -> UseCase.invoke (line 19, col 15)
    match resolve_at(&engine.index, fid, 19, 15).expect("uc()") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.UseCase.invoke")
        }
        other => panic!("expected UseCase.invoke, got {other:?}"),
    }

    // 4. Imported `drawable.ic_star` -> ic_star.xml (line 20, col 25)
    match resolve_at(&engine.index, fid, 20, 25).expect("drawable.ic_star") {
        ResolvedTarget::AndroidResource { name, .. } => assert_eq!(name, "ic_star"),
        other => panic!("expected AndroidResource ic_star, got {other:?}"),
    }

    // 5. Destructured lambda `(k, v) -> v.count` -> UiState.count (line 21, col 41)
    match resolve_at(&engine.index, fid, 21, 41).expect("v.count") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.UiState.count")
        }
        other => panic!("expected UiState.count, got {other:?}"),
    }
}

/// H2: Top-level `typeHierarchyProvider`, preserved `RequestId` on bad params, `MethodNotFound`,
/// `didClose` disk reload, and keyword rejection in `plan_rename`.
#[test]
fn h2_protocol_compliance_did_close_and_keyword_rejection() {
    let caps = LspEngine::server_capabilities_json();
    assert_eq!(caps["typeHierarchyProvider"], serde_json::Value::Bool(true));
    assert_eq!(
        caps["documentHighlightProvider"],
        serde_json::Value::Bool(true),
        "documentHighlight must be advertised (#506)"
    );

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(kt.join("K.kt"), "package com.ex\nfun realFn() {}\n").unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    // Preserves req.id = 777 on invalid params
    let bad_resp = dispatch_request(
        &mut engine,
        Request {
            id: RequestId::from(777),
            method: "textDocument/definition".to_string(),
            params: serde_json::json!({"garbage": true}),
        },
    );
    assert_eq!(bad_resp.id, RequestId::from(777));
    assert_eq!(
        bad_resp.response_result.unwrap_err().code,
        ErrorCode::InvalidParams as i32
    );

    // Unknown method returns MethodNotFound (-32601)
    let unk_resp = dispatch_request(
        &mut engine,
        Request {
            id: RequestId::from(888),
            method: "textDocument/codeLens".to_string(),
            params: serde_json::json!({}),
        },
    );
    assert_eq!(unk_resp.id, RequestId::from(888));
    assert_eq!(
        unk_resp.response_result.unwrap_err().code,
        ErrorCode::MethodNotFound as i32
    );

    // documentHighlight is dispatched, and a cursor off any symbol answers an empty array
    // (never an error) (#506).
    let canon_k = std::fs::canonicalize(kt.join("K.kt")).unwrap();
    let hl_resp = dispatch_request(
        &mut engine,
        Request {
            id: RequestId::from(889),
            method: "textDocument/documentHighlight".to_string(),
            params: serde_json::json!({
                "textDocument": { "uri": path_to_uri(&canon_k).unwrap() },
                "position": { "line": 1, "character": 0 }
            }),
        },
    );
    assert_eq!(hl_resp.id, RequestId::from(889));
    assert_eq!(
        hl_resp.response_result.unwrap(),
        serde_json::Value::Array(Vec::new())
    );

    // Unsaved ghost edit is discarded on didClose
    let canon = std::fs::canonicalize(kt.join("K.kt")).unwrap();
    let uri = path_to_uri(&canon).unwrap();
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "kotlin".to_string(),
            version: 1,
            text: "package com.ex\nfun realFn() {}\nfun unsavedGhost() {}\n".to_string(),
        },
    });
    assert!(!engine.index.search_symbols("unsavedGhost", 10).is_empty());
    engine.handle_did_close(DidCloseTextDocumentParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
    });
    assert!(engine.index.search_symbols("unsavedGhost", 10).is_empty());

    // Keyword rename rejected
    let fid = engine.index.file_id_for_path(&canon).unwrap();
    assert!(plan_rename(&engine.index, fid, 1, 5, "class").is_err());
    assert!(plan_rename(&engine.index, fid, 1, 5, "return").is_err());
}

/// H3: Groovy DSL settings/build + TOML `[libraries]` before `[versions]` + `[bundles]`.
#[test]
fn h3_groovy_gradle_and_toml_catalog_ordering() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("gradle")).unwrap();
    std::fs::write(
        root.join("gradle/libs.versions.toml"),
        r#"
[libraries]
my-lib = { group = "com.ex", name = "lib", version.ref = "mylib" }
[bundles]
core = ["my-lib"]
[versions]
mylib = "1.2.3"
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("settings.gradle"),
        r#"
include ':app', ':lib'
project(':lib').projectDir = new File(rootDir, 'custom_lib')
"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
    std::fs::create_dir_all(root.join("custom_lib/src/main/kotlin")).unwrap();
    std::fs::write(
        root.join("app/build.gradle"),
        "dependencies {\n    implementation project(':lib')\n    implementation libs.bundles.core\n}\n",
    )
    .unwrap();
    std::fs::write(root.join("custom_lib/build.gradle"), "").unwrap();

    let model = WorkspaceModel::discover_static_only(root).unwrap();
    assert!(model.path_to_id.contains_key(":lib"));
    assert!(!model.path_to_id.contains_key(":custom_lib"));
    let app_id = model.path_to_id[":app"];
    let lib_id = model.path_to_id[":lib"];
    assert!(model.is_visible(app_id, lib_id));
}

// =============================================================================
// Round 2 Adversarial Regressions (C2, C3, C4, H1, H3, H5, H6, M1-M4, L1-L2)
// =============================================================================

/// R2-C2: Property writes (`obj.count = 1`, `obj.count += 2`) must preserve qualifier_chain
/// for go-to-definition, findReferences, and rename.
#[test]
fn r2_c2_property_assignment_and_compound_assignment() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    let src = r#"package com.ex
class Counter { var count: Int = 0 }
class Other { var count: Int = 0 }
fun bump(c: Counter, o: Other) {
    c.count = 1
    c.count += 2
    o.count = 99
    val v = c.count
}
"#;
    std::fs::write(kt.join("Counter.kt"), src).unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine
        .index
        .file_id_for_path(&kt.join("Counter.kt"))
        .unwrap();

    // `c.count = 1` (line 4, col 7) -> Counter.count
    match resolve_at(&engine.index, fid, 4, 7).expect("c.count = 1") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.Counter.count")
        }
        other => panic!("expected Counter.count, got {other:?}"),
    }
    // `c.count += 2` (line 5, col 7) -> Counter.count
    match resolve_at(&engine.index, fid, 5, 7).expect("c.count += 2") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.Counter.count")
        }
        other => panic!("expected Counter.count, got {other:?}"),
    }
    // Rename Counter.count -> hits decl (line 1), write (line 4), += (line 5), read (line 7), NOT o.count (line 6)!
    let edits = plan_rename(&engine.index, fid, 1, 21, "total").unwrap();
    let lines: Vec<u32> = edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(lines, vec![1, 4, 5, 7], "edits: {edits:?}");
}

/// R2-C3: No duplicate or overlapping rename edits on Kotlin function/secondary-ctor params
/// or Java method/constructor params.
#[test]
fn r2_c3_no_duplicate_edits_on_kotlin_and_java_params() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let jv = root.join("app/src/main/java/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kt.join("Params.kt"),
        r#"package com.ex
class Sec(val x: String) {
    constructor(alt: String, n: Int) : this(alt) {
        val len = alt.length
    }
    fun work(arg: String): Int = arg.length
}
"#,
    )
    .unwrap();
    std::fs::write(
        jv.join("JParams.java"),
        r#"package com.ex;
public class JParams {
    public JParams(String ctorArg) {
        int a = ctorArg.length();
    }
    public int compute(String input) {
        return input.length();
    }
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let kfid = engine
        .index
        .file_id_for_path(&kt.join("Params.kt"))
        .unwrap();
    let jfid = engine
        .index
        .file_id_for_path(&jv.join("JParams.java"))
        .unwrap();

    // Kotlin secondary ctor param `alt`: decl + this(alt) + alt.length = 3 non-overlapping edits
    let alt_edits = plan_rename(&engine.index, kfid, 2, 17, "altName").unwrap();
    assert_eq!(alt_edits.len(), 3, "alt_edits: {alt_edits:?}");
    for w in alt_edits.windows(2) {
        assert!(
            w[0].span.end_byte <= w[1].span.start_byte,
            "overlapping edits: {w:?}"
        );
    }

    // Kotlin function param `arg`: decl + arg.length = 2 edits
    let arg_edits = plan_rename(&engine.index, kfid, 5, 14, "argName").unwrap();
    assert_eq!(arg_edits.len(), 2, "arg_edits: {arg_edits:?}");

    // Java ctor param `ctorArg`: decl + ctorArg.length() = 2 edits
    let jctor_edits = plan_rename(&engine.index, jfid, 2, 28, "renamedArg").unwrap();
    assert_eq!(jctor_edits.len(), 2, "jctor_edits: {jctor_edits:?}");

    // Java method param `input`: decl + input.length() = 2 edits
    let jmeth_edits = plan_rename(&engine.index, jfid, 5, 31, "renamedIn").unwrap();
    assert_eq!(jmeth_edits.len(), 2, "jmeth_edits: {jmeth_edits:?}");
}

/// R2-C4: Primary constructor `val`/`var` properties share ONE unified identity across
/// declaration, class-body uses, external member accesses, AND named arguments;
/// regular function parameters also rename across cross-file named arguments.
#[test]
fn r2_c4_primary_ctor_val_single_identity_and_named_args() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kt.join("User.kt"),
        r#"package com.ex
data class User(val name: String) {
    fun greeting(): String = "Hello $name"
}
fun greet(msg: String): String = msg.uppercase()
"#,
    )
    .unwrap();
    std::fs::write(
        kt.join("Caller.kt"),
        r#"package com.ex
fun useUser() {
    val u = User(name = "Ada")
    val n = u.name
    val g = greet(msg = "hi")
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let ufid = engine.index.file_id_for_path(&kt.join("User.kt")).unwrap();
    let cfid = engine
        .index
        .file_id_for_path(&kt.join("Caller.kt"))
        .unwrap();

    // Rename `User.name` from its declaration -> touches:
    // User.kt decl (line 1), User.kt `$name` (line 2), Caller.kt `User(name = ...)` (line 2), Caller.kt `u.name` (line 3)!
    let user_edits = plan_rename(&engine.index, ufid, 1, 21, "fullName").unwrap();
    assert_eq!(
        user_edits.len(),
        4,
        "expected 4 edits for User.name, got {user_edits:?}"
    );

    // Renaming from INSIDE the class body (`$name` on line 2, col 38) produces the EXACT same 4 edits!
    let body_edits = plan_rename(&engine.index, ufid, 2, 38, "fullName").unwrap();
    assert_eq!(body_edits.len(), 4, "body_edits: {body_edits:?}");

    // Rename function param `msg` in `fun greet(msg: String)` -> touches decl, body, AND `greet(msg = "hi")` in Caller.kt!
    let msg_edits = plan_rename(&engine.index, ufid, 4, 11, "message").unwrap();
    assert_eq!(
        msg_edits.len(),
        3,
        "expected 3 edits for greet(msg), got {msg_edits:?}"
    );
    assert!(
        msg_edits
            .iter()
            .any(|e| e.path.ends_with("Caller.kt") && e.span.start_line == 4)
    );

    // Renaming starting at the NamedArg `msg =` in Caller.kt (line 4, col 19) also works!
    let named_edits = plan_rename(&engine.index, cfid, 4, 19, "message").unwrap();
    assert_eq!(named_edits.len(), 3, "named_edits: {named_edits:?}");
}

/// R2-H1: `prepareRename` and `plan_rename` share strict admissibility:
/// reject lenient-only guesses, import alias usages, and implicit lambda `it`.
#[test]
fn r2_h1_prepare_rename_strict_alias_and_implicit_it() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let other = root.join("app/src/main/kotlin/com/other");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(other.join("Orig.kt"), "package com.other\nclass Orig\n").unwrap();
    std::fs::write(
        kt.join("Use.kt"),
        r#"package com.ex
import com.other.Orig as AliasedOrig
fun run(items: List<String>) {
    val a: AliasedOrig? = null
    items.map { it.length }
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let use_path = std::fs::canonicalize(kt.join("Use.kt")).unwrap();
    let uri = path_to_uri(&use_path).unwrap();
    let fid = engine.index.file_id_for_path(&use_path).unwrap();

    // Alias usage `AliasedOrig` (line 3, col 14) must be rejected by BOTH prepareRename and plan_rename!
    let prep_alias = engine.handle_prepare_rename(TextDocumentPositionParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        position: Position::new(3, 14),
    });
    assert!(
        prep_alias.is_none(),
        "prepareRename must reject import alias usage"
    );
    assert!(plan_rename(&engine.index, fid, 3, 14, "Renamed").is_err());

    // Implicit lambda `it` (line 4, col 17) must be rejected by BOTH prepareRename and plan_rename!
    let prep_it = engine.handle_prepare_rename(TextDocumentPositionParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        position: Position::new(4, 17),
    });
    assert!(prep_it.is_none(), "prepareRename must reject implicit `it`");
    assert!(plan_rename(&engine.index, fid, 4, 17, "elem").is_err());
}

/// R2-H3: Multi-param generics (`PairBox<Alpha, Beta>`), nested container substitution (`List<T>`),
/// nested stdlib reactive chains (`StateFlow<List<User>>.collectAsState()`), and generic `typealias`.
#[test]
fn r2_h3_multi_param_generics_nested_stdlib_and_typealias() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kt.join("Generics.kt"),
        r#"package com.ex
class Alpha { val aVal: Int = 1 }
class Beta { val bVal: String = "b" }
class PairBox<A, B>(val first: A, val second: B)
class ListBox<T>(val items: List<T>)
typealias BetaBox = ListBox<Beta>
fun test(pair: PairBox<Alpha, Beta>, box: BetaBox, flow: StateFlow<List<Beta>>) {
    val x = pair.second.bVal
    val y = box.items.first().bVal
    val state = flow.collectAsState()
    val z = state.value.first().bVal
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine
        .index
        .file_id_for_path(&kt.join("Generics.kt"))
        .unwrap();

    // `pair.second.bVal` -> Beta.bVal (NOT Alpha!)
    match resolve_at(&engine.index, fid, 7, 25).expect("pair.second.bVal") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.Beta.bVal")
        }
        other => panic!("expected Beta.bVal, got {other:?}"),
    }
    // `box.items.first().bVal` (through `typealias BetaBox = ListBox<Beta>` + `List<T>` substitution!) -> Beta.bVal
    match resolve_at(&engine.index, fid, 8, 31).expect("box.items.first().bVal") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.Beta.bVal")
        }
        other => panic!("expected Beta.bVal, got {other:?}"),
    }
    // `state.value.first().bVal` (through `StateFlow<List<Beta>>.collectAsState()` preserving `List<Beta>`!) -> Beta.bVal
    match resolve_at(&engine.index, fid, 10, 33).expect("state.value.first().bVal") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.Beta.bVal")
        }
        other => panic!("expected Beta.bVal, got {other:?}"),
    }
}

/// R2-H5: Smart casts in `when (x) { is Sub -> x.prop }` and `if (x is Sub) { x.prop }`
/// resolve members on `Sub` while preserving `x`'s true identity for references & rename.
#[test]
fn r2_h5_smart_casts_in_when_and_if() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kt.join("Feed.kt"),
        r#"package com.ex
sealed interface FeedState {
    data object Loading : FeedState
    data class Success(val feed: List<String>) : FeedState
}
fun render(feedState: FeedState) {
    when (feedState) {
        is FeedState.Success -> {
            val items = feedState.feed
        }
        else -> {}
    }
    if (feedState is FeedState.Success) {
        val more = feedState.feed
    }
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&kt.join("Feed.kt")).unwrap();

    // `feedState.feed` inside `when` (line 8, col 35) -> FeedState.Success.feed
    match resolve_at(&engine.index, fid, 8, 35).expect("when feedState.feed") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.FeedState.Success.feed");
        }
        other => panic!("expected FeedState.Success.feed, got {other:?}"),
    }
    // `feedState.feed` inside `if` (line 13, col 30) -> FeedState.Success.feed
    match resolve_at(&engine.index, fid, 13, 30).expect("if feedState.feed") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.FeedState.Success.feed");
        }
        other => panic!("expected FeedState.Success.feed, got {other:?}"),
    }
    // Renaming `feedState` parameter renames ALL 5 occurrences (decl + when + when body + if + if body)!
    let edits = plan_rename(&engine.index, fid, 5, 13, "uiState").unwrap();
    assert_eq!(edits.len(), 5, "smart-cast rename edits: {edits:?}");
}

/// R2-H6 + L2: Symlink-prefixed unsaved new files are NOT marked external,
/// deleted watched files are cleanly removed and NOT resurrected by `rebuild_tables`,
/// `src/test/` gets `SourceSetKind::Test`, and `didSave` on non-open files doesn't leak `open_docs`.
#[test]
fn r2_h6_l2_symlink_unsaved_deleted_and_lifecycle() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(kt.join("Keep.kt"), "package com.ex\nclass Keep\n").unwrap();
    std::fs::write(kt.join("Doomed.kt"), "package com.ex\nclass DoomedClass\n").unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    // 1. Open an UNSAVED new file using the non-canonical tempdir path (`/var/...` on macOS)
    let unsaved_path = kt.join("UnsavedNew.kt");
    let unsaved_uri = path_to_uri(&unsaved_path).unwrap();
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: unsaved_uri,
            language_id: "kotlin".to_string(),
            version: 1,
            text: "package com.ex\nclass BrandNewUnsaved\n".to_string(),
        },
    });
    let unsaved_fid = engine.index.file_id_for_path(&unsaved_path).unwrap();
    assert!(
        !engine.index.file(unsaved_fid).is_external,
        "unsaved new workspace file must NOT be marked external"
    );
    assert!(
        !engine
            .index
            .search_symbols("BrandNewUnsaved", 10)
            .is_empty()
    );

    // 2. Delete Doomed.kt from disk BEFORE sending watched-files DELETED using non-canonical path
    let doomed_path = kt.join("Doomed.kt");
    std::fs::remove_file(&doomed_path).unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: path_to_uri(&doomed_path).unwrap(),
            typ: FileChangeType::DELETED,
        }],
    });
    assert!(engine.index.search_symbols("DoomedClass", 10).is_empty());
    // Must NOT resurrect on rebuild_tables!
    engine.index.rebuild_tables();
    assert!(engine.index.file_id_for_path(&doomed_path).is_none());
    assert!(engine.index.search_symbols("DoomedClass", 10).is_empty());

    // 3. New test file gets SourceSetKind::Test
    let test_file = root.join("app/src/test/kotlin/com/ex/MyTest.kt");
    let test_fid = engine
        .index
        .update_file(&test_file, "package com.ex\nclass MyTest\n")
        .unwrap();
    assert_eq!(
        engine.index.file(test_fid).source_set,
        knav_project::SourceSetKind::Test
    );

    // 4. didSave on a non-open file does NOT leak into open_docs
    let keep_uri = path_to_uri(&kt.join("Keep.kt")).unwrap();
    let open_before = engine.index.text_overlays.len();
    engine.handle_did_save(DidSaveTextDocumentParams {
        text_document: TextDocumentIdentifier { uri: keep_uri },
        text: Some("package com.ex\nclass Keep\n".to_string()),
    });
    assert_eq!(engine.index.text_overlays.len(), open_before);
}

/// R2-M1, M2, M3, M4, L1: Visibility enforcement (Java private field vs public getter + Kotlin
/// private member isolation), `this@Outer` / `super<Iface>` / multi-supertype `super`,
/// and unannotated member property type inference.
#[test]
fn r2_m2_m3_l1_visibility_java_getter_super_and_inferred_member_prop() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let jv = root.join("app/src/main/java/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        jv.join("JavaPeer.java"),
        r#"package com.ex;
public class JavaPeer {
    private String title = "secret";
    public String getTitle() { return title; }
}
"#,
    )
    .unwrap();
    std::fs::write(
        kt.join("Advanced.kt"),
        r#"package com.ex
interface First { fun ping(): Int = 1 }
interface Second { fun pong(): String = "ok"; fun ping(): Int = 2 }
class Secret {
    private val hidden: Int = 7
    inner class Inner {
        fun readOuter(): Int = this@Secret.hidden
    }
}
class Repo { fun loadPeer(): JavaPeer = JavaPeer() }
class Child(private val repo: Repo) : First, Second {
    val derivedPeer = repo.loadPeer()
    override fun ping(): Int = super<Second>.ping()
    fun callPong(): String = super.pong()
    fun readJavaTitle(): String = derivedPeer.title
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine
        .index
        .file_id_for_path(&kt.join("Advanced.kt"))
        .unwrap();

    // M2 + L1: `derivedPeer.title` infers `derivedPeer: JavaPeer` (unannotated member prop!)
    // AND skips `private String title` to resolve to `public String getTitle()`!
    match resolve_at(&engine.index, fid, 14, 47).expect("derivedPeer.title") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.JavaPeer.getTitle");
        }
        other => panic!("expected JavaPeer.getTitle, got {other:?}"),
    }

    // L1: Hovering `derivedPeer` shows inferred `: JavaPeer`!
    let hover = knav_resolve::hover_at(&engine.index, fid, 11, 10).expect("hover derivedPeer");
    assert!(
        hover.markdown.contains("JavaPeer"),
        "expected inferred JavaPeer in hover, got: {}",
        hover.markdown
    );

    // M3: `this@Secret.hidden` resolves to Secret.hidden (visible inside inner class!)
    match resolve_at(&engine.index, fid, 6, 44).expect("this@Secret.hidden") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.Secret.hidden")
        }
        other => panic!("expected Secret.hidden, got {other:?}"),
    }

    // M3: `super<Second>.ping()` resolves to Second.ping (NOT First.ping!)
    match resolve_at(&engine.index, fid, 12, 46).expect("super<Second>.ping") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.Second.ping")
        }
        other => panic!("expected Second.ping, got {other:?}"),
    }

    // M3: `super.pong()` resolves to Second.pong (2nd supertype!)
    match resolve_at(&engine.index, fid, 13, 36).expect("super.pong") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.Second.pong")
        }
        other => panic!("expected Second.pong, got {other:?}"),
    }
}

// =============================================================================
// Round 3 Adversarial Regressions (C1-C5, H1-H8, M1-M6)
// =============================================================================

/// R3-C1: `#` inside quotes or malformed `"` in `libs.versions.toml` must NEVER panic.
#[test]
fn r3_c1_toml_hash_in_quotes_no_panic() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(root.join("gradle")).unwrap();
    std::fs::write(
        root.join("gradle/libs.versions.toml"),
        r##"
[versions]
ok = "1.0.0" # trailing comment
[libraries]
hash-val = "#bar"
broken = "
good = "com.ex:good:1.0.0" # inline comment
"##,
    )
    .unwrap();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    let model = WorkspaceModel::discover_static_only(root).unwrap();
    assert!(model.path_to_id.contains_key(":app"));
}

/// R3-C2: `collect_override_family` must NOT merge sibling overloads OR unrelated `private` superclass members.
#[test]
fn r3_c2_override_family_respects_overloads_and_private_members() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kt.join("Service.kt"),
        r#"package com.ex
class Service {
    fun fetch(): String = "all"
    fun fetch(id: Int): String = "one"
}
fun useService(s: Service) {
    s.fetch()
    s.fetch(42)
}
"#,
    )
    .unwrap();
    std::fs::write(
        kt.join("Base.kt"),
        r#"package com.ex
open class Base {
    private val tag: String = "base"
    fun readBase(): String = tag
}
"#,
    )
    .unwrap();
    std::fs::write(
        kt.join("Child.kt"),
        r#"package com.ex
class Child : Base() {
    val tag: String = "child"
    fun readChild(): String = tag
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let sfid = engine
        .index
        .file_id_for_path(&kt.join("Service.kt"))
        .unwrap();
    let cfid = engine.index.file_id_for_path(&kt.join("Child.kt")).unwrap();

    // Renaming `fetch(id: Int)` (line 3, col 9) must touch ONLY line 3 and line 7 (`s.fetch(42)`), NOT line 2 or line 6!
    let fetch_edits = plan_rename(&engine.index, sfid, 3, 9, "fetchById").unwrap();
    let fetch_lines: Vec<u32> = fetch_edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(fetch_lines, vec![3, 7], "fetch_edits: {fetch_edits:?}");

    // Renaming `Child.tag` (line 2, col 9) must NEVER touch `Base.kt` (`private val tag`)!
    let tag_edits = plan_rename(&engine.index, cfid, 2, 9, "childTag").unwrap();
    assert!(
        tag_edits.iter().all(|e| e.path.ends_with("Child.kt")),
        "Base.kt was corrupted by Child.tag rename: {tag_edits:?}"
    );
    assert_eq!(tag_edits.len(), 2, "tag_edits: {tag_edits:?}");
}

/// R3-C3: `Strict` mode must NOT leak `Lenient` global lookups across unimported packages.
#[test]
fn r3_c3_strict_mode_no_cross_package_lenient_leak() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let ka = root.join("app/src/main/kotlin/com/a");
    let kb = root.join("app/src/main/kotlin/com/b");
    std::fs::create_dir_all(&ka).unwrap();
    std::fs::create_dir_all(&kb).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        ka.join("AlphaConfig.kt"),
        r#"package com.a
class AlphaConfig { companion object { val SECRET = 1 } }
class AlphaUser { val username = "ada" }
fun getAlphaUser(): AlphaUser = AlphaUser()
"#,
    )
    .unwrap();
    std::fs::write(
        kb.join("BetaNoImport.kt"),
        r#"package com.b
fun unrelated() {
    val x = AlphaConfig.SECRET
    val y = getAlphaUser().username
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let afid = engine
        .index
        .file_id_for_path(&ka.join("AlphaConfig.kt"))
        .unwrap();

    // Renaming AlphaConfig.SECRET must NOT touch unimported BetaNoImport.kt!
    let secret_edits = plan_rename(&engine.index, afid, 1, 44, "NEW_SECRET").unwrap();
    assert!(
        secret_edits
            .iter()
            .all(|e| e.path.ends_with("AlphaConfig.kt")),
        "BetaNoImport.kt leaked into SECRET rename: {secret_edits:?}"
    );

    // Renaming AlphaUser.username must NOT touch unimported BetaNoImport.kt!
    let user_edits = plan_rename(&engine.index, afid, 2, 23, "loginName").unwrap();
    assert!(
        user_edits
            .iter()
            .all(|e| e.path.ends_with("AlphaConfig.kt")),
        "BetaNoImport.kt leaked into username rename: {user_edits:?}"
    );
}

/// R3-C4 + C5: Annotation & super-constructor named arguments must NOT be corrupted by unrelated
/// globals; `private val` primary constructor properties MUST find & rename cross-file `NamedArg` sites.
#[test]
fn r3_c4_c5_annotation_superctor_named_args_and_private_val_ctor_param() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let ka = root.join("app/src/main/kotlin/com/a");
    let kb = root.join("app/src/main/kotlin/com/b");
    std::fs::create_dir_all(&ka).unwrap();
    std::fs::create_dir_all(&kb).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        ka.join("Model.kt"),
        r#"package com.a
val tag = "globalTag"
val heading = "globalHeading"
annotation class MyAnn(val tag: String)
open class Base(heading: String)
@MyAnn(tag = "annVal")
class Sub : Base(heading = "sub")
class MyVm(private val repo: String) {
    fun read(): String = repo
}
"#,
    )
    .unwrap();
    std::fs::write(
        kb.join("VmTest.kt"),
        r#"package com.b
import com.a.MyVm
fun testVm() {
    val vm = MyVm(repo = "fake")
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let mfid = engine.index.file_id_for_path(&ka.join("Model.kt")).unwrap();
    let tfid = engine
        .index
        .file_id_for_path(&kb.join("VmTest.kt"))
        .unwrap();

    // C4: Renaming top-level `val tag` (line 1, col 5) must NOT touch `@MyAnn(tag = "annVal")` (line 5)!
    let tag_edits = plan_rename(&engine.index, mfid, 1, 5, "globalTag2").unwrap();
    assert_eq!(
        tag_edits.len(),
        1,
        "tag_edits corrupted annotation: {tag_edits:?}"
    );

    // C4: Renaming top-level `val heading` (line 2, col 5) must NOT touch `: Base(heading = "sub")` (line 6)!
    let heading_edits = plan_rename(&engine.index, mfid, 2, 5, "globalHeading2").unwrap();
    assert_eq!(
        heading_edits.len(),
        1,
        "heading_edits corrupted super-ctor: {heading_edits:?}"
    );

    // C5: Renaming `private val repo` in `MyVm` (line 7, col 24) MUST edit Model.kt decl + body AND VmTest.kt `MyVm(repo = "fake")`!
    let repo_edits = plan_rename(&engine.index, mfid, 7, 24, "repository").unwrap();
    assert_eq!(
        repo_edits.len(),
        3,
        "expected 3 edits for private val repo, got {repo_edits:?}"
    );
    assert!(
        repo_edits
            .iter()
            .any(|e| e.path.ends_with("VmTest.kt") && e.span.start_line == 3)
    );

    // C5: Renaming starting from `VmTest.kt` `repo =` (line 3, col 19) edits the exact same 3 sites!
    let from_test = plan_rename(&engine.index, tfid, 3, 19, "repository").unwrap();
    assert_eq!(from_test.len(), 3, "from_test edits: {from_test:?}");
}

/// R3-H5, H6, H7, H8, M1, M2, M3, M4, M5: Companion access & chains, inner/anonymous outer access,
/// generic bounds & typed for/lambda refs, data class `.copy(prop = ...)`, comments before exprs,
/// `&&` / early-return `!is` smart casts, custom `.filter()` not shadowed, Java `type_params`,
/// and incremental Android XML resource updates.
#[test]
fn r3_h5_to_m5_comprehensive_semantics_and_xml_watch() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let jv = root.join("app/src/main/java/com/ex");
    let res = root.join("app/src/main/res/values");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::create_dir_all(&res).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.ex" }"#,
    )
    .unwrap();
    std::fs::write(
        res.join("strings.xml"),
        r#"<resources><string name="init_str">Init</string></resources>"#,
    )
    .unwrap();

    std::fs::write(
        jv.join("JBox.java"),
        r#"package com.ex;
public class JBox<A, B> {
    public A first;
    public B second;
}
"#,
    )
    .unwrap();

    std::fs::write(
        kt.join("Features.kt"),
        r#"package com.ex

class Token(val raw: String) {
    fun selfTag(): String = TAG
    companion object {
        const val TAG = "Token"
        val DEFAULT: Token = Token("0")
        fun create(): Token = Token("1")
    }
}

interface ClickListener { fun onClick() }
class Screen {
    val state = "ready"
    inner class Inner { fun readInner() = state }
    fun makeListener() = object : ClickListener {
        override fun onClick() { val s = state }
    }
}

interface Marker
class MBox<T : Marker>
fun <T : Marker> wrap(items: List<Marker>) {
    for (item: Marker in items) {
        items.forEach { elem: Marker -> elem }
    }
}

data class Person(val fullName: String, val age: Int)

sealed interface LoadState
data class Loaded(val payload: String) : LoadState

class FilteredResult { val customField: Int = 1 }
class QueryBuilder { fun filter(): FilteredResult = FilteredResult() }
class Alpha
class Beta { val betaProp: String = "b" }

fun exercise(p: Person, s: LoadState, q: QueryBuilder, jb: JBox<Alpha, Beta>) {
    val t1 = Token.DEFAULT.raw
    val t2 = Token.create().raw
    val p2 = p.copy(fullName = "Bob")
    val x = /* comment */ Loaded("ok")
    val xp = x.payload
    if (/* comment */ s is Loaded && s.payload.isNotEmpty()) {
        val sp = s.payload
    }
    val f = q.filter().customField
    val bp = jb.second.betaProp
    val r = R.string.added_later
    if (s !is Loaded) return
    val guardPayload = s.payload
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine
        .index
        .file_id_for_path(&kt.join("Features.kt"))
        .unwrap();

    // H5: unqualified `TAG` inside `selfTag()` (line 3, col 29) + `Token.DEFAULT.raw` + `Token.create().raw`
    match resolve_at(&engine.index, fid, 3, 29).expect("selfTag TAG") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.Token.Companion.TAG")
        }
        other => panic!("expected Token.Companion.TAG, got {other:?}"),
    }
    let raw_refs = knav_resolve::find_references(&engine.index, fid, 2, 17, true);
    assert_eq!(
        raw_refs.len(),
        3,
        "expected 3 refs for Token.raw (decl + DEFAULT.raw + create().raw), got {raw_refs:?}"
    );

    // H6: `Screen.state` accessed from `Inner` and anonymous `object : ClickListener`
    let state_refs = knav_resolve::find_references(&engine.index, fid, 13, 9, true);
    assert_eq!(
        state_refs.len(),
        3,
        "expected 3 refs for Screen.state, got {state_refs:?}"
    );

    // H7: `Marker` refs include decl + `<T : Marker>` (class + fun) + `List<Marker>` + `for (item: Marker)` + `{ elem: Marker -> }` = 6
    let marker_refs = knav_resolve::find_references(&engine.index, fid, 20, 11, true);
    assert_eq!(
        marker_refs.len(),
        6,
        "expected 6 refs for Marker, got {marker_refs:?}"
    );

    // H8: `p.copy(fullName = "Bob")` resolves & renames `Person.fullName`!
    let fn_edits = plan_rename(&engine.index, fid, 28, 23, "displayName").unwrap();
    assert_eq!(
        fn_edits.len(),
        2,
        "expected 2 edits for Person.fullName (decl + copy named arg), got {fn_edits:?}"
    );

    // M1: comment before initializer (`val x = /* comment */ Loaded("ok")`) -> `x.payload` resolves!
    match resolve_at(&engine.index, fid, 43, 16).expect("x.payload") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.Loaded.payload")
        }
        other => panic!("expected Loaded.payload, got {other:?}"),
    }

    // M1 + M2: comment before `s is Loaded`, RHS of `&&` (`s.payload.isNotEmpty()`), body, AND early-return `!is` guard!
    for (line, col, label) in [
        (44, 40, "&& RHS s.payload"),
        (45, 20, "if body s.payload"),
        (51, 26, "post-guard s.payload"),
    ] {
        match resolve_at(&engine.index, fid, line, col).expect(label) {
            ResolvedTarget::WorkspaceDecl(d) => {
                assert_eq!(engine.index.decl(d).fqn, "com.ex.Loaded.payload")
            }
            other => panic!("expected Loaded.payload for {label}, got {other:?}"),
        }
    }

    // M3: `q.filter().customField` resolves to `FilteredResult.customField` (NOT shadowed by stdlib `.filter()`!)
    match resolve_at(&engine.index, fid, 47, 25).expect("q.filter().customField") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(
                engine.index.decl(d).fqn,
                "com.ex.FilteredResult.customField"
            );
        }
        other => panic!("expected FilteredResult.customField, got {other:?}"),
    }

    // M4: Java generic `JBox<Alpha, Beta>.second.betaProp` resolves to `Beta.betaProp`!
    match resolve_at(&engine.index, fid, 48, 25).expect("jb.second.betaProp") {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.ex.Beta.betaProp")
        }
        other => panic!("expected Beta.betaProp, got {other:?}"),
    }

    // M5: Incremental Android XML resource update via didChangeWatchedFiles
    assert!(resolve_at(&engine.index, fid, 49, 24).is_none());
    let xml_path = res.join("strings.xml");
    std::fs::write(
        &xml_path,
        r#"<resources>
    <string name="init_str">Init</string>
    <string name="added_later">Added Dynamically</string>
</resources>"#,
    )
    .unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: path_to_uri(&xml_path).unwrap(),
            typ: FileChangeType::CHANGED,
        }],
    });
    match resolve_at(&engine.index, fid, 49, 24).expect("R.string.added_later after watch update") {
        ResolvedTarget::AndroidResource { name, entries, .. } => {
            assert_eq!(name, "added_later");
            assert_eq!(
                entries[0].value_preview.as_deref(),
                Some("Added Dynamically")
            );
        }
        other => panic!("expected AndroidResource added_later, got {other:?}"),
    }
}

/// Semantic Tokens: verifies `@Composable`, `suspend`, extension functions, named args,
/// `R.string.*`, `var` mutability, `SmartCast`, UTF-16 delta encoding, and sorted non-overlap.
#[test]
fn semantic_tokens_composable_suspend_extension_smartcast_and_utf16() {
    use knav_resolve::semantic_tokens::*;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let res = root.join("app/src/main/res/values");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&res).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.ex" }"#,
    )
    .unwrap();
    std::fs::write(
        res.join("strings.xml"),
        r#"<resources><string name="hi">Hi</string></resources>"#,
    )
    .unwrap();

    std::fs::write(
        kt.join("Screen.kt"),
        r#"package com.ex
annotation class Composable
sealed interface UiState
data class Ready(val text: String) : UiState
fun String.fancy(): String = this
suspend fun loadData(): Ready = Ready("🚀")
@Composable
fun Card(title: String) {}
@Composable
fun Screen(state: UiState) {
    var count = 0
    val r = R.string.hi
    if (state is Ready) {
        val label = state.text.fancy()
        Card(title = label)
    }
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let p = std::fs::canonicalize(kt.join("Screen.kt")).unwrap();
    let fid = engine.index.file_id_for_path(&p).unwrap();

    let raw = collect_semantic_tokens(&engine.index, fid);
    // `@Composable` call `Card(title = label)` has COMPOSABLE modifier
    assert!(
        raw.iter()
            .any(|t| t.span.start_line == 14 && (t.modifiers & MOD_COMPOSABLE) != 0)
    );
    // Named argument `title =` has PARAMETER + MOD_NAMED_ARG
    assert!(raw.iter().any(|t| t.span.start_line == 14
        && t.token_type == TOK_PARAMETER
        && (t.modifiers & MOD_NAMED_ARG) != 0));
    // Extension `.fancy()` has MOD_EXTENSION
    assert!(
        raw.iter()
            .any(|t| t.span.start_line == 13 && (t.modifiers & MOD_EXTENSION) != 0)
    );
    // `suspend fun loadData` has MOD_ASYNC
    assert!(
        raw.iter()
            .any(|t| t.span.start_line == 5 && (t.modifiers & MOD_ASYNC) != 0)
    );
    // `var count` has MOD_MUTABLE
    assert!(
        raw.iter()
            .any(|t| t.span.start_line == 10 && (t.modifiers & MOD_MUTABLE) != 0)
    );
    // `R.string.hi` has MOD_ANDROID_RESOURCE
    assert!(
        raw.iter()
            .any(|t| t.span.start_line == 11 && (t.modifiers & MOD_ANDROID_RESOURCE) != 0)
    );
    // `state` inside `if (state is Ready)` has MOD_SMART_CAST
    assert!(
        raw.iter()
            .any(|t| t.span.start_line == 13 && (t.modifiers & MOD_SMART_CAST) != 0)
    );

    // Full LSP handler produces valid UTF-16 delta-encoded tokens
    let resp = engine
        .handle_semantic_tokens_full(SemanticTokensParams {
            text_document: TextDocumentIdentifier {
                uri: path_to_uri(&p).unwrap(),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("semanticTokens/full");
    let SemanticTokensResult::Tokens(tokens) = resp else {
        panic!("expected Tokens");
    };
    assert!(!tokens.data.is_empty());
}

/// R4-C1 + C2: Renaming an overridden method from one subclass MUST rename sibling subclasses
/// (`RepoA` -> `Repo` -> `RepoB`); same-arity overloads on the same owner MUST refuse rename;
/// `find_implementations` MUST separate same-arity overloads by parameter type.
#[test]
fn r4_c1_c2_sibling_override_rename_and_same_arity_overload_guard() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kt.join("Repos.kt"),
        r#"package com.ex
interface Repo {
    fun fetch(): String
    fun parse(x: Int): String
    fun parse(x: String): String
}
class RepoA : Repo {
    override fun fetch(): String = "a"
    override fun parse(x: Int): String = "int"
    override fun parse(x: String): String = "str"
}
class RepoB : Repo {
    override fun fetch(): String = "b"
    override fun parse(x: Int): String = "intB"
    override fun parse(x: String): String = "strB"
}
fun useRepos(r: Repo, a: RepoA, b: RepoB) {
    r.fetch()
    a.fetch()
    b.fetch()
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&kt.join("Repos.kt")).unwrap();

    // C1: Renaming `fetch` starting at `RepoA.fetch` (line 7, col 18) MUST rename
    // Repo.fetch (line 2), RepoA.fetch (line 7), RepoB.fetch (line 12), and all 3 call sites (lines 17-19) = 6 edits!
    let edits = plan_rename(&engine.index, fid, 7, 18, "loadAll").unwrap();
    let lines: Vec<u32> = edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(
        lines,
        vec![2, 7, 12, 17, 18, 19],
        "expected all 6 sibling/interface/call edits, got {edits:?}"
    );

    // C2 (#486): same-arity overloads `parse(x: Int)` (line 3) and `parse(x: String)` (line 4)
    // have provably disjoint parameter types and no ambiguous call site, so both are renameable.
    assert!(
        knav_resolve::can_rename_at(&engine.index, fid, 3, 9).is_ok(),
        "disjoint same-arity overload must be renameable"
    );
    assert!(
        plan_rename(&engine.index, fid, 3, 9, "decode").is_ok(),
        "disjoint same-arity overload rename must succeed"
    );

    // C2: `find_implementations` on `Repo.parse(x: Int)` (line 3, col 9) MUST return ONLY
    // `RepoA.parse(Int)` (line 8) and `RepoB.parse(Int)` (line 13) — NOT the `String` overloads!
    let impls = knav_resolve::find_implementations(&engine.index, fid, 3, 9);
    let impl_lines: Vec<u32> = impls
        .iter()
        .map(|d| engine.index.decl(*d).name_span.start_line)
        .collect();
    assert_eq!(
        impl_lines,
        vec![8, 13],
        "expected only Int-overload implementations, got {impl_lines:?}"
    );
}

/// R4-H3 + H9 + H10: Strict supertypes (no cross-package leaks), Kotlin/Java static nested vs
/// `inner class` scoping, and instance receiver extension beating Companion method.
#[test]
fn r4_h3_h9_h10_strict_supertypes_nested_vs_inner_and_companion_vs_extension() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let ka = root.join("app/src/main/kotlin/com/a");
    let kb = root.join("app/src/main/kotlin/com/b");
    let jv = root.join("app/src/main/java/com/a");
    std::fs::create_dir_all(&ka).unwrap();
    std::fs::create_dir_all(&kb).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        ka.join("Alpha.kt"),
        r#"package com.a
interface Base { fun ping() }
class Outer {
    val secret = 42
    companion object { val TAG = "O" }
    class Nested {
        fun bad() = secret
        fun ok() = TAG
    }
    inner class Inner {
        fun ok() = secret
    }
}
class Widget {
    companion object {
        fun render(): String = "companion"
    }
}
fun Widget.render(): String = "extension"
fun testWidget(w: Widget) {
    val a = w.render()
    val b = Widget.render()
}
"#,
    )
    .unwrap();
    std::fs::write(
        kb.join("Beta.kt"),
        r#"package com.b
class SubWithoutImport : Base {
    override fun ping() {}
}
"#,
    )
    .unwrap();
    std::fs::write(
        jv.join("JOuter.java"),
        r#"package com.a;
public class JOuter {
    int instField = 1;
    static int STATIC_VAL = 2;
    static class StaticNested {
        int bad() { return instField; }
        int ok() { return STATIC_VAL; }
    }
    class Inner {
        int ok() { return instField; }
    }
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let afid = engine.index.file_id_for_path(&ka.join("Alpha.kt")).unwrap();
    let bfid = engine.index.file_id_for_path(&kb.join("Beta.kt")).unwrap();
    let jfid = engine
        .index
        .file_id_for_path(&jv.join("JOuter.java"))
        .unwrap();

    // H3: `com.b.SubWithoutImport : Base` MUST NOT link to unimported `com.a.Base`!
    let impls = knav_resolve::find_implementations(&engine.index, afid, 1, 11);
    assert!(
        impls.is_empty(),
        "cross-package leak in find_implementations: {impls:?}"
    );
    let sub_decl = DeclId { file: bfid, idx: 0 };
    assert!(
        knav_resolve::type_hierarchy_supertypes(&engine.index, sub_decl).is_empty(),
        "cross-package leak in type_hierarchy_supertypes"
    );

    // H9 (Kotlin): `Nested.bad()` (`secret` at line 6, col 21) MUST NOT resolve to `Outer.secret` in Strict mode;
    // `Nested.ok()` (`TAG` at line 7, col 20) MUST resolve to `Outer.Companion.TAG`;
    // `Inner.ok()` (`secret` at line 10, col 20) MUST resolve to `Outer.secret`!
    assert!(
        resolve_at_with_mode(&engine.index, afid, 6, 21, ResolveMode::Strict).is_none(),
        "static Nested leaked Outer.secret!"
    );
    match resolve_at_with_mode(&engine.index, afid, 7, 20, ResolveMode::Strict).expect("Nested TAG")
    {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.a.Outer.Companion.TAG")
        }
        other => panic!("expected Outer.Companion.TAG, got {other:?}"),
    }
    match resolve_at_with_mode(&engine.index, afid, 10, 20, ResolveMode::Strict)
        .expect("Inner secret")
    {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.a.Outer.secret")
        }
        other => panic!("expected Outer.secret, got {other:?}"),
    }

    // H9 (Java): `StaticNested.bad()` MUST NOT see `instField`; `StaticNested.ok()` sees `STATIC_VAL`;
    // `Inner.ok()` sees `instField`!
    assert!(
        resolve_at_with_mode(&engine.index, jfid, 5, 29, ResolveMode::Strict).is_none(),
        "Java StaticNested leaked instField!"
    );
    match resolve_at_with_mode(&engine.index, jfid, 6, 28, ResolveMode::Strict)
        .expect("Java STATIC_VAL")
    {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.a.JOuter.STATIC_VAL")
        }
        other => panic!("expected JOuter.STATIC_VAL, got {other:?}"),
    }
    match resolve_at_with_mode(&engine.index, jfid, 9, 28, ResolveMode::Strict)
        .expect("Java Inner instField")
    {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.a.JOuter.instField")
        }
        other => panic!("expected JOuter.instField, got {other:?}"),
    }

    // H10: `w.render()` (line 20, col 15) MUST resolve to extension `com.a.render`,
    // whereas `Widget.render()` (line 21, col 20) MUST resolve to `com.a.Widget.Companion.render`!
    match resolve_at_with_mode(&engine.index, afid, 20, 15, ResolveMode::Strict).expect("w.render")
    {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.a.render");
            assert!(engine.index.decl(d).modifiers.is_extension);
        }
        other => panic!("expected extension com.a.render, got {other:?}"),
    }
    match resolve_at_with_mode(&engine.index, afid, 21, 20, ResolveMode::Strict)
        .expect("Widget.render")
    {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.a.Widget.Companion.render");
        }
        other => panic!("expected Widget.Companion.render, got {other:?}"),
    }
}

/// R4-H6, H7, H8, H11, H14, H15, H17, H18: Scoped smart casts & word-boundary `return`,
/// strict semantic tokens (no unresolved leaks), `@Suppress("internal_api")` ctor visibility,
/// `data class .copy` token & rename rejection, `var`/Java mutability, qualified annotation,
/// type parameter decl/where, `const val` static, and `@Deprecated`.
#[test]
fn r4_h6_to_h18_semantic_tokens_hover_and_syntax_precision() {
    use knav_resolve::semantic_tokens::*;
    use knav_syntax::Visibility;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let ka = root.join("app/src/main/kotlin/com/a");
    let kb = root.join("app/src/main/kotlin/com/b");
    let jv = root.join("app/src/main/java/com/a");
    std::fs::create_dir_all(&ka).unwrap();
    std::fs::create_dir_all(&kb).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kb.join("Hidden.kt"),
        "package com.b\nval secretGlobal = 999\n",
    )
    .unwrap();
    std::fs::write(
        jv.join("JMut.java"),
        r#"package com.a;
public class JMut {
    public int mutField = 1;
    public final int roField = 2;
    public void run() {
        int mutLocal = 3;
        final int roLocal = 4;
        int x = mutLocal + roLocal;
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        ka.join("Check.kt"),
        r#"package com.a
annotation class MyAnn
interface BaseTag { val tag: String }
class Svc(@Suppress("internal_api") val api: String, override val tag: String) : BaseTag
data class Item(val id: Int)
sealed interface Ui
data class Ready(val msg: String) : Ui
class Holder(val state: Ui)
const val LIMIT = 10
@Deprecated("old")
fun legacy() {}
fun returnEarly() {}
@com.a.MyAnn
fun <T> genericFn(x: T) where T : Any {}
fun testAll(state: Ui, holder: Holder, item: Item) {
    var counter = 0
    counter = 1
    if (state is Ready) {
        val a = holder.state
        val state = 42
        val b = state
    }
    if (state !is Ready) returnEarly()
    val afterNonTerm = state
    val c = item.copy(id = 2)
    legacy()
    val u = secretGlobal
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&ka.join("Check.kt")).unwrap();
    let jfid = engine
        .index
        .file_id_for_path(&jv.join("JMut.java"))
        .unwrap();
    let f = engine.index.file(fid);

    // H11: `@Suppress("internal_api") val api` is Public (not Internal!), `override val tag` has is_override = true
    let api_decl = f
        .summary
        .decls
        .iter()
        .find(|d| d.name == "api")
        .expect("api decl");
    assert_eq!(
        api_decl.visibility,
        Visibility::Public,
        "api visibility corrupted by @Suppress"
    );
    let tag_decl = f
        .summary
        .decls
        .iter()
        .find(|d| d.name == "tag" && d.parent_idx.is_some() && d.modifiers.is_override);
    assert!(
        tag_decl.is_some(),
        "override val tag missing is_override modifier"
    );

    let toks = collect_semantic_tokens(&engine.index, fid);

    // H6: `holder.state` (line 18) and shadowed `state` (line 20) MUST NOT have MOD_SMART_CAST!
    assert!(
        !toks
            .iter()
            .any(|t| t.span.start_line == 18 && (t.modifiers & MOD_SMART_CAST) != 0),
        "holder.state got bogus MOD_SMART_CAST!"
    );
    assert!(
        !toks
            .iter()
            .any(|t| t.span.start_line == 20 && (t.modifiers & MOD_SMART_CAST) != 0),
        "shadowed local `state` got bogus MOD_SMART_CAST!"
    );
    let hover_holder_state =
        knav_resolve::hover_at(&engine.index, fid, 18, 24).expect("hover holder.state");
    assert!(
        !hover_holder_state.markdown.contains("smart cast"),
        "holder.state hover had bogus smart cast"
    );

    // H7: `if (state !is Ready) returnEarly()` MUST NOT smart-cast `state` on line 23!
    assert!(
        !toks
            .iter()
            .any(|t| t.span.start_line == 23 && (t.modifiers & MOD_SMART_CAST) != 0),
        "returnEarly() triggered bogus smart cast!"
    );

    // H8: Unimported `secretGlobal` on line 26 MUST NOT emit any semantic token!
    assert!(
        !toks
            .iter()
            .any(|t| t.span.start_line == 26 && t.span.start_col >= 12),
        "unimported secretGlobal leaked semantic token!"
    );

    // H14: `item.copy(...)` on line 24 emits TOK_METHOD (not TOK_CLASS) and refuses rename!
    let copy_tok = toks
        .iter()
        .find(|t| t.span.start_line == 24 && t.span.start_col == 17)
        .expect("copy token");
    assert_eq!(
        copy_tok.token_type, TOK_METHOD,
        "data class copy should be TOK_METHOD"
    );
    let rename_err = knav_resolve::can_rename_at(&engine.index, fid, 24, 18).unwrap_err();
    assert!(
        rename_err.contains("copy"),
        "unexpected rename err: {rename_err}"
    );

    // H15: Kotlin `var counter` hover displays `var` (not `val`), and Java mutability works!
    let hover_var = knav_resolve::hover_at(&engine.index, fid, 16, 6).expect("hover counter");
    assert!(
        hover_var.markdown.contains("var counter"),
        "expected `var counter` in hover: {}",
        hover_var.markdown
    );
    let jtoks = collect_semantic_tokens(&engine.index, jfid);
    assert!(
        jtoks
            .iter()
            .any(|t| t.span.start_line == 2 && (t.modifiers & MOD_MUTABLE) != 0),
        "Java mutField should be MOD_MUTABLE"
    );
    assert!(
        jtoks
            .iter()
            .any(|t| t.span.start_line == 3 && (t.modifiers & MOD_READONLY) != 0),
        "Java roField should be MOD_READONLY"
    );
    assert!(
        jtoks
            .iter()
            .any(|t| t.span.start_line == 5 && (t.modifiers & MOD_MUTABLE) != 0),
        "Java mutLocal should be MOD_MUTABLE"
    );
    assert!(
        jtoks
            .iter()
            .any(|t| t.span.start_line == 6 && (t.modifiers & MOD_READONLY) != 0),
        "Java roLocal should be MOD_READONLY"
    );

    // H17: `@com.a.MyAnn` (line 12): ONLY `MyAnn` is TOK_DECORATOR (not `com` or `a`);
    // `<T>` decl + `x: T` + `where T` on line 13 all emit TOK_TYPE_PARAM!
    let line12_decs: Vec<_> = toks
        .iter()
        .filter(|t| t.span.start_line == 12 && t.token_type == TOK_DECORATOR)
        .collect();
    assert_eq!(
        line12_decs.len(),
        1,
        "only final segment of @com.a.MyAnn should be decorator: {line12_decs:?}"
    );
    let line13_tps: Vec<_> = toks
        .iter()
        .filter(|t| t.span.start_line == 13 && t.token_type == TOK_TYPE_PARAM)
        .collect();
    assert_eq!(
        line13_tps.len(),
        3,
        "expected 3 TOK_TYPE_PARAM spans (<T>, : T, where T), got {line13_tps:?}"
    );

    // H18: `const val LIMIT` (line 8) has MOD_STATIC | MOD_READONLY; `legacy()` (line 25) has MOD_DEPRECATED!
    let limit_tok = toks
        .iter()
        .find(|t| t.span.start_line == 8 && t.token_type == TOK_PROPERTY)
        .expect("LIMIT tok");
    assert_ne!(
        limit_tok.modifiers & MOD_STATIC,
        0,
        "const val LIMIT should have MOD_STATIC"
    );
    let legacy_tok = toks
        .iter()
        .find(|t| t.span.start_line == 25)
        .expect("legacy() tok");
    assert_ne!(
        legacy_tok.modifiers & MOD_DEPRECATED,
        0,
        "@Deprecated legacy() should have MOD_DEPRECATED"
    );
}

/// R4-H12 + H16: TOML version ranges like `"[1.0,2.0)"` do not swallow the rest of `libs.versions.toml`;
/// symlinked Android `res/` directories and `didSave` `params.text` update `AndroidResourceIndex`.
#[test]
fn r4_h12_h16_toml_version_range_and_symlink_didsave_xml() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    std::fs::create_dir_all(root.join("gradle")).unwrap();
    std::fs::write(
        root.join("gradle/libs.versions.toml"),
        r#"[versions]
ranged = "[1.0,2.0)"
compose = "1.7.0"

[libraries]
compose-ui = { module = "androidx.compose.ui:ui", version.ref = "compose" }
"#,
    )
    .unwrap();

    let kt = root.join("app/src/main/kotlin/com/ex");
    let real_res = root.join("shared_res/values");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&real_res).unwrap();
    let xml_real = real_res.join("strings.xml");
    std::fs::write(
        &xml_real,
        r#"<resources><string name="from_symlink">Hello</string></resources>"#,
    )
    .unwrap();
    let linked_res = root.join("app/src/main/res");
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("shared_res"), &linked_res).unwrap();
    #[cfg(not(unix))]
    std::fs::create_dir_all(&linked_res).unwrap();

    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.ex" }"#,
    )
    .unwrap();
    std::fs::write(
        kt.join("ResUse.kt"),
        "package com.ex\nval a = R.string.from_symlink\nval b = R.string.from_didsave\n",
    )
    .unwrap();

    // H12: Static Gradle parser still discovers modules & catalog cleanly after `"[1.0,2.0)"`
    let project = WorkspaceModel::discover_static_only(root).unwrap();
    assert!(
        project.modules.iter().any(|m| m.gradle_path == ":app"),
        "expected :app module"
    );

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine
        .index
        .file_id_for_path(&kt.join("ResUse.kt"))
        .unwrap();

    // H16a: Symlinked res/ directory is indexed cleanly at startup
    #[cfg(unix)]
    {
        match resolve_at(&engine.index, fid, 1, 20).expect("R.string.from_symlink") {
            ResolvedTarget::AndroidResource { name, .. } => assert_eq!(name, "from_symlink"),
            other => panic!("expected from_symlink, got {other:?}"),
        }
    }

    // H16b: `didSave` with `params.text` updates AndroidResourceIndex from `params.text` immediately!
    let xml_via_link = linked_res.join("values/strings.xml");
    engine.handle_did_save(DidSaveTextDocumentParams {
        text_document: TextDocumentIdentifier {
            uri: path_to_uri(&xml_via_link).unwrap(),
        },
        text: Some(
            r#"<resources>
    <string name="from_symlink">Hello</string>
    <string name="from_didsave">Saved Text</string>
</resources>"#
                .to_string(),
        ),
    });
    match resolve_at(&engine.index, fid, 2, 20).expect("R.string.from_didsave after didSave") {
        ResolvedTarget::AndroidResource { name, entries, .. } => {
            assert_eq!(name, "from_didsave");
            assert_eq!(entries[0].value_preview.as_deref(), Some("Saved Text"));
        }
        other => panic!("expected from_didsave, got {other:?}"),
    }
}

/// #148: `textDocument/rename` on `R.string.app_name` returns one atomic WorkspaceEdit that
/// includes the values declaration, XML usages and Kotlin usages (never a partial edit).
#[test]
fn android_resource_rename_emits_atomic_workspace_edit() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex/app");
    std::fs::create_dir_all(&kt).unwrap();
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
        r#"<TextView xmlns:android="http://schemas.android.com/apk/res/android" android:text="@string/app_name" />"#,
    )
    .unwrap();
    std::fs::write(
        root.join("app/src/main/AndroidManifest.xml"),
        r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android"><application android:label="@string/app_name" /></manifest>"#,
    )
    .unwrap();
    std::fs::write(
        kt.join("Screen.kt"),
        "package com.ex.app\nimport com.ex.app.R\nval label = R.string.app_name\n",
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine
        .index
        .file_id_for_path(&kt.join("Screen.kt"))
        .unwrap();
    let occ = engine
        .index
        .file(fid)
        .summary
        .occurrences
        .iter()
        .find(|o| o.name == "app_name")
        .expect("app_name occurrence");
    let uri = path_to_uri(&std::fs::canonicalize(kt.join("Screen.kt")).unwrap()).unwrap();

    let edit = engine
        .handle_rename(RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(occ.span.start_line, occ.span.start_col),
            },
            new_name: "app_title".to_string(),
            work_done_progress_params: Default::default(),
        })
        .expect("Android resource rename");
    let changes = edit.changes.expect("WorkspaceEdit.changes");
    for suffix in [
        "app/src/main/res/values/strings.xml",
        "app/src/main/res/layout/main.xml",
        "app/src/main/AndroidManifest.xml",
        "app/src/main/kotlin/com/ex/app/Screen.kt",
    ] {
        let (_, edits) = changes
            .iter()
            .find(|(uri, _)| uri.as_str().ends_with(suffix))
            .unwrap_or_else(|| panic!("missing WorkspaceEdit for {suffix}: {changes:?}"));
        assert!(!edits.is_empty(), "empty edits for {suffix}");
        assert!(
            edits.iter().all(|e| e.new_text == "app_title"),
            "unexpected edit text for {suffix}: {edits:?}"
        );
    }
}

/// #148: a resource referenced only from XML (no Kotlin/Java site) can be renamed from its
/// values declaration, producing edits for the declaration and every XML usage.
#[test]
fn android_resource_rename_from_xml_declaration_handles_xml_only_resource() {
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
    let values = root.join("app/src/main/res/values/strings.xml");
    let values_text = r#"<resources><string name="app_name">App</string></resources>"#;
    std::fs::write(&values, values_text).unwrap();
    std::fs::write(
        root.join("app/src/main/res/layout/main.xml"),
        r#"<TextView xmlns:android="http://schemas.android.com/apk/res/android" android:text="@string/app_name" />"#,
    )
    .unwrap();
    std::fs::write(
        root.join("app/src/main/AndroidManifest.xml"),
        r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android"><application android:label="@string/app_name" /></manifest>"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&std::fs::canonicalize(&values).unwrap()).unwrap();
    let byte = values_text.find("app_name").unwrap();
    let position = Position::new(0, byte as u32);

    let prep = engine
        .handle_prepare_rename(TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position,
        })
        .expect("prepareRename on values declaration");
    match prep {
        PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } => {
            assert_eq!(placeholder, "app_name");
            assert_eq!(range.start.character, byte as u32);
            assert_eq!(range.end.character, (byte + "app_name".len()) as u32);
        }
        other => panic!("expected RangeWithPlaceholder, got {other:?}"),
    }

    let edit = engine
        .handle_rename(RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position,
            },
            new_name: "app_title".to_string(),
            work_done_progress_params: Default::default(),
        })
        .expect("rename from XML declaration");
    let changes = edit.changes.expect("WorkspaceEdit.changes");
    for suffix in [
        "app/src/main/res/values/strings.xml",
        "app/src/main/res/layout/main.xml",
        "app/src/main/AndroidManifest.xml",
    ] {
        let (_, edits) = changes
            .iter()
            .find(|(uri, _)| uri.as_str().ends_with(suffix))
            .unwrap_or_else(|| panic!("missing WorkspaceEdit for {suffix}: {changes:?}"));
        assert!(
            edits.iter().all(|e| e.new_text == "app_title"),
            "unexpected edits for {suffix}: {edits:?}"
        );
    }
}

/// Rename in an unsaved XML buffer must map the cursor and edit ranges against the live
/// buffer overlay, never the stale on-disk text.
#[test]
fn android_xml_rename_uses_open_buffer_overlay_for_cursor_and_edits() {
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
    let strings = root.join("app/src/main/res/values/strings.xml");
    let strings_disk = r#"<resources><string name="app_name">App</string></resources>"#;
    std::fs::write(&strings, strings_disk).unwrap();
    let layout = root.join("app/src/main/res/layout/main.xml");
    let disk_text = r#"<TextView xmlns:android="http://schemas.android.com/apk/res/android" android:text="@string/app_name" />"#;
    std::fs::write(&layout, disk_text).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    // Unsaved edit inserts a line before the reference: every on-disk offset is now wrong.
    let overlay = format!("<!-- unsaved -->\n{disk_text}");
    let uri = path_to_uri(&layout).unwrap();
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "xml".to_string(),
            version: 1,
            text: overlay.clone(),
        },
    });

    // The DECLARING strings.xml is unsaved too: its name attribute moved by a line, so the
    // rename edit range must come from the overlay, never stale disk text.
    let strings_uri = path_to_uri(&strings).unwrap();
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: strings_uri.clone(),
            language_id: "xml".to_string(),
            version: 1,
            text: strings_disk.to_string(),
        },
    });
    let strings_overlay = format!("<!-- unsaved -->\n{strings_disk}");
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: strings_uri,
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: strings_overlay.clone(),
        }],
    });
    let strings_col = strings_overlay
        .lines()
        .nth(1)
        .unwrap()
        .find("app_name")
        .unwrap() as u32;
    let line_text = overlay.lines().nth(1).unwrap();
    let col = line_text.find("app_name").unwrap() as u32;
    let position = Position::new(1, col);

    let prep = engine
        .handle_prepare_rename(TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position,
        })
        .expect("prepareRename against the unsaved XML buffer");
    match prep {
        PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } => {
            assert_eq!(placeholder, "app_name");
            assert_eq!(range.start, Position::new(1, col));
            assert_eq!(range.end, Position::new(1, col + "app_name".len() as u32));
        }
        other => panic!("expected RangeWithPlaceholder, got {other:?}"),
    }

    let edit = engine
        .handle_rename(RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            new_name: "app_title".to_string(),
            work_done_progress_params: Default::default(),
        })
        .expect("rename from the unsaved XML buffer");
    let changes = edit.changes.expect("WorkspaceEdit.changes");
    let (_, layout_edits) = changes
        .iter()
        .find(|(u, _)| u.as_str().ends_with("layout/main.xml"))
        .expect("layout edit");
    assert_eq!(layout_edits.len(), 1, "expected one layout edit: {layout_edits:?}");
    assert_eq!(layout_edits[0].new_text, "app_title");
    assert_eq!(layout_edits[0].range.start, Position::new(1, col));
    assert_eq!(
        layout_edits[0].range.end,
        Position::new(1, col + "app_name".len() as u32)
    );
    let (_, strings_edits) = changes
        .iter()
        .find(|(u, _)| u.as_str().ends_with("values/strings.xml"))
        .expect("strings edit");
    assert_eq!(
        strings_edits.len(),
        1,
        "expected one strings edit: {strings_edits:?}"
    );
    assert_eq!(strings_edits[0].range.start, Position::new(1, strings_col));
    assert_eq!(
        strings_edits[0].range.end,
        Position::new(1, strings_col + "app_name".len() as u32)
    );
}

/// `prepareRename` must not offer a rename that `rename` categorically rejects (file-backed
/// drawable/layout/id references).
#[test]
fn android_xml_prepare_rename_matches_rename_supported_kinds() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/res/drawable")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/res/layout")).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.ex.app" }"#,
    )
    .unwrap();
    std::fs::write(root.join("app/src/main/res/drawable/icon.xml"), "<vector/>").unwrap();
    let layout = root.join("app/src/main/res/layout/main.xml");
    let layout_text = r#"<TextView xmlns:android="http://schemas.android.com/apk/res/android" android:background="@drawable/icon" />"#;
    std::fs::write(&layout, layout_text).unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&layout).unwrap();
    let col = layout_text.find("icon").unwrap() as u32;
    let prep = engine.handle_prepare_rename(TextDocumentPositionParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        position: Position::new(0, col),
    });
    assert!(
        prep.is_none(),
        "prepareRename must not offer a file-backed drawable rename: {prep:?}"
    );
    let err = engine
        .handle_rename(RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(0, col),
            },
            new_name: "other_icon".to_string(),
            work_done_progress_params: Default::default(),
        })
        .expect_err("file-backed drawable rename must be rejected");
    assert!(err.contains("file-backed"), "unexpected rename error: {err}");
}

/// Watched-file events for `AndroidManifest.xml` must reach the Android resource index even
/// though the manifest is not under `res/`.
#[test]
fn watched_android_manifest_changes_reach_resource_index() {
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
        root.join("app/src/main/res/values/strings.xml"),
        r#"<resources><string name="old_name">Old</string><string name="new_name">New</string></resources>"#,
    )
    .unwrap();
    let manifest = root.join("app/src/main/AndroidManifest.xml");
    std::fs::write(
        &manifest,
        r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android"><application android:label="@string/old_name" /></manifest>"#,
    )
    .unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    let updated = r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android"><application android:label="@string/new_name" /></manifest>"#;
    std::fs::write(&manifest, updated).unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: path_to_uri(&manifest).unwrap(),
            typ: FileChangeType::CHANGED,
        }],
    });

    let byte = updated.find("new_name").unwrap();
    match resolve_android_xml_at(&engine.index, &manifest, byte) {
        Some(ResolvedTarget::AndroidResource { name, .. }) => assert_eq!(name, "new_name"),
        other => panic!("expected watched manifest reference to resolve, got {other:?}"),
    }
}

/// #431: a manifest-only source set has no `res/` directory, yet its watched manifest events
/// must still be routed to the Android resource index (and survive incremental updates).
/// The `@string` declaration lives in another module, so resolution is cross-module.
#[test]
fn watched_manifest_without_res_reaches_resource_index() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("settings.gradle.kts"),
        r#"include(":app", ":lib")"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("app/src/main")).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.ex.app" }"#,
    )
    .unwrap();
    std::fs::create_dir_all(root.join("lib/src/main/res/values")).unwrap();
    std::fs::write(
        root.join("lib/build.gradle.kts"),
        r#"android { namespace = "com.ex.lib" }"#,
    )
    .unwrap();
    std::fs::write(
        root.join("lib/src/main/res/values/strings.xml"),
        r#"<resources><string name="old_name">Old</string><string name="new_name">New</string></resources>"#,
    )
    .unwrap();
    let manifest = root.join("app/src/main/AndroidManifest.xml");
    std::fs::write(
        &manifest,
        r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android"><application android:label="@string/old_name" /></manifest>"#,
    )
    .unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    let updated = r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android"><application android:label="@string/new_name" /></manifest>"#;
    std::fs::write(&manifest, updated).unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: path_to_uri(&manifest).unwrap(),
            typ: FileChangeType::CHANGED,
        }],
    });

    let byte = updated.find("new_name").unwrap();
    match resolve_android_xml_at(&engine.index, &manifest, byte) {
        Some(ResolvedTarget::AndroidResource { name, .. }) => assert_eq!(name, "new_name"),
        other => panic!("expected manifest-only watched reference to resolve, got {other:?}"),
    }
}

/// R5-C2 + C3 + M12: Inherited same-arity overload & default-param overlap rename guards;
/// `internal class Impl(override val title: String) : PublicNamed` multi-module rename;
/// `find_references(..., include_declaration = false)` excludes overriding/overridden declarations.
#[test]
fn r5_c2_c3_m12_overload_family_guard_internal_override_and_include_decl() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("settings.gradle.kts"),
        r#"include(":api", ":impl", ":app")"#,
    )
    .unwrap();
    let api_kt = root.join("api/src/main/kotlin/com/api");
    let impl_kt = root.join("impl/src/main/kotlin/com/impl");
    let app_kt = root.join("app/src/main/kotlin/com/app");
    std::fs::create_dir_all(&api_kt).unwrap();
    std::fs::create_dir_all(&impl_kt).unwrap();
    std::fs::create_dir_all(&app_kt).unwrap();
    std::fs::write(root.join("api/build.gradle.kts"), "").unwrap();
    std::fs::write(
        root.join("impl/build.gradle.kts"),
        r#"dependencies { implementation(project(":api")) }"#,
    )
    .unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"dependencies { implementation(project(":api")); implementation(project(":impl")) }"#,
    )
    .unwrap();

    std::fs::write(
        api_kt.join("Api.kt"),
        r#"package com.api
interface Named {
    val title: String
}
interface Repo {
    fun fetch(id: Int): String
    fun fetch(id: String): String
}
class Calc {
    fun add(a: Int, b: Int = 0): Int = a + b
    fun add(a: Int): Int = a
}
"#,
    )
    .unwrap();
    std::fs::write(
        impl_kt.join("Impl.kt"),
        r#"package com.impl
import com.api.Named
import com.api.Repo
internal class NamedImpl(override val title: String) : Named
class RepoImpl : Repo {
    override fun fetch(id: Int): String = "int"
    override fun fetch(id: String): String = "str"
}
"#,
    )
    .unwrap();
    std::fs::write(
        app_kt.join("App.kt"),
        r#"package com.app
import com.api.Named
fun show(n: Named) = n.title
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let api_fid = engine
        .index
        .file_id_for_path(&api_kt.join("Api.kt"))
        .unwrap();
    let impl_fid = engine
        .index
        .file_id_for_path(&impl_kt.join("Impl.kt"))
        .unwrap();

    // C2a (#486): inherited `fetch(id: Int)` vs `fetch(id: String)` are provably disjoint and
    // every call site resolves unambiguously, so the rename is now allowed.
    assert!(
        plan_rename(&engine.index, impl_fid, 5, 18, "loadInt").is_ok(),
        "disjoint inherited same-arity overload must be renameable"
    );

    // C2b: Renaming `Calc.add(a: Int, b: Int = 0)` (line 9, col 9) MUST refuse because
    // default-arg arity range [1, 2] overlaps `Calc.add(a: Int)` [1, 1]!
    assert!(
        plan_rename(&engine.index, api_fid, 9, 9, "sum").is_err(),
        "expected refusal for overlapping default-arg overload"
    );

    // C3: Renaming `internal class NamedImpl(override val title)` (line 3, col 39) MUST rename
    // across ALL 3 modules (`Api.kt`, `Impl.kt`, `App.kt`)!
    let title_edits = plan_rename(&engine.index, impl_fid, 3, 39, "heading").unwrap();
    assert_eq!(
        title_edits.len(),
        3,
        "expected 3 cross-module edits, got {title_edits:?}"
    );
    assert!(title_edits.iter().any(|e| e.path.ends_with("Api.kt")));
    assert!(title_edits.iter().any(|e| e.path.ends_with("Impl.kt")));
    assert!(title_edits.iter().any(|e| e.path.ends_with("App.kt")));

    // M12: `find_references` on `Named.title` (Api.kt line 2, col 9) with `include_declaration = false`
    // MUST return ONLY `n.title` in `App.kt` (NOT `NamedImpl.title` declaration in `Impl.kt`)!
    let refs_no_decl = knav_resolve::find_references(&engine.index, api_fid, 2, 9, false);
    assert_eq!(
        refs_no_decl.len(),
        1,
        "expected only 1 non-declaration ref (App.kt), got {refs_no_decl:?}"
    );
    assert!(refs_no_decl[0].path.ends_with("App.kt"));
}

/// R5-C4, C5, C6, H7, H10, M13: Member extension `this.member`, Kotlin `::` callable ref LHS,
/// Java `Outer.Inner` scoped type, Companion extensions (`fun Foo.Companion.create()`),
/// intermediate & wildcard import renames (`import a.Outer.Inner`, `import a.Outer.*`),
/// and qualified `Box.T` not misclassified as `typeParameter`.
#[test]
fn r5_c4_c5_c6_h7_h10_m13_this_ext_callref_java_scoped_companion_ext_and_imports() {
    use knav_resolve::semantic_tokens::*;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let ka = root.join("app/src/main/kotlin/com/a");
    let kb = root.join("app/src/main/kotlin/com/b");
    let jv = root.join("app/src/main/java/com/j");
    std::fs::create_dir_all(&ka).unwrap();
    std::fs::create_dir_all(&kb).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        ka.join("Defs.kt"),
        r#"package com.a
class Target { val label = "t" }
class Host {
    val label = "h"
    fun Target.show(): String = this.label
    fun Target.showUnqual(): String = label
}
class ViewModel { fun onClick() {} }
fun useRef(vm: ViewModel) {
    val a = ViewModel::onClick
    val b = vm::onClick
}
class Outer {
    class Inner
}
class Token { companion object }
fun Token.Companion.create(): Token = Token()
fun makeToken() = Token.create()
object Box { class T }
class Holder<T> {
    val x: Box.T? = null
    val y: T? = null
}
"#,
    )
    .unwrap();
    std::fs::write(
        kb.join("Imports.kt"),
        r#"package com.b
import com.a.Outer.Inner
fun f(i: Inner) {}
"#,
    )
    .unwrap();
    std::fs::write(
        kb.join("WildImport.kt"),
        r#"package com.b
import com.a.Outer.*
fun g(i: Inner) {}
"#,
    )
    .unwrap();
    std::fs::write(
        jv.join("Outer.java"),
        "package com.j;\npublic class Outer { public static class Inner {} }\n",
    )
    .unwrap();
    std::fs::write(
        jv.join("Inner.java"),
        "package com.j;\npublic class Inner {}\n",
    )
    .unwrap();
    std::fs::write(
        jv.join("Use.java"),
        "package com.j;\npublic class Use {\n    Outer.Inner a;\n    Inner b;\n}\n",
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let dfid = engine.index.file_id_for_path(&ka.join("Defs.kt")).unwrap();
    let j_outer_fid = engine
        .index
        .file_id_for_path(&jv.join("Outer.java"))
        .unwrap();
    let j_inner_fid = engine
        .index
        .file_id_for_path(&jv.join("Inner.java"))
        .unwrap();
    let j_use_fid = engine.index.file_id_for_path(&jv.join("Use.java")).unwrap();

    // C4: `this.label` (line 4, col 38) and unqualified `label` (line 5, col 39) in `fun Target.show()`
    // MUST resolve to `Target.label`, NOT `Host.label`!
    match resolve_at_with_mode(&engine.index, dfid, 4, 38, ResolveMode::Strict).expect("this.label")
    {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.a.Target.label")
        }
        other => panic!("expected Target.label, got {other:?}"),
    }
    match resolve_at_with_mode(&engine.index, dfid, 5, 39, ResolveMode::Strict)
        .expect("unqual label")
    {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.a.Target.label")
        }
        other => panic!("expected Target.label, got {other:?}"),
    }
    // Renaming `Host.label` (line 3, col 9) MUST NOT touch `this.label`!
    let host_edits = plan_rename(&engine.index, dfid, 3, 9, "hostLabel").unwrap();
    assert_eq!(
        host_edits.len(),
        1,
        "Host.label rename corrupted Target.show: {host_edits:?}"
    );

    // C5: `ViewModel::onClick` (line 9, col 14) and `vm::onClick` (line 10, col 13) resolve & rename!
    match resolve_at_with_mode(&engine.index, dfid, 9, 14, ResolveMode::Strict)
        .expect("ViewModel::onClick LHS")
    {
        ResolvedTarget::WorkspaceDecl(d) => assert_eq!(engine.index.decl(d).fqn, "com.a.ViewModel"),
        other => panic!("expected ViewModel, got {other:?}"),
    }
    match resolve_at_with_mode(&engine.index, dfid, 10, 13, ResolveMode::Strict)
        .expect("vm::onClick LHS")
    {
        ResolvedTarget::LocalVar { name, .. } => assert_eq!(name, "vm"),
        other => panic!("expected LocalVar vm, got {other:?}"),
    }
    let vm_edits = plan_rename(&engine.index, dfid, 7, 7, "ScreenVm").unwrap();
    assert!(
        vm_edits.iter().any(|e| e.span.start_line == 9),
        "rename missed ViewModel::onClick: {vm_edits:?}"
    );

    // C6: Java `Outer.Inner a;` (line 2, col 11) resolves to `com.j.Outer.Inner`, NOT `com.j.Inner`!
    match resolve_at_with_mode(&engine.index, j_use_fid, 2, 11, ResolveMode::Strict)
        .expect("Java Outer.Inner")
    {
        ResolvedTarget::WorkspaceDecl(d) => {
            assert_eq!(engine.index.decl(d).fqn, "com.j.Outer.Inner")
        }
        other => panic!("expected com.j.Outer.Inner, got {other:?}"),
    }
    let top_inner_edits = plan_rename(&engine.index, j_inner_fid, 1, 14, "TopInner").unwrap();
    assert!(
        !top_inner_edits
            .iter()
            .any(|e| e.path.ends_with("Use.java") && e.span.start_line == 2),
        "top-level Inner rename corrupted Outer.Inner: {top_inner_edits:?}"
    );
    let nested_inner_edits = plan_rename(&engine.index, j_outer_fid, 1, 42, "NestedInner").unwrap();
    assert!(
        nested_inner_edits
            .iter()
            .any(|e| e.path.ends_with("Use.java") && e.span.start_line == 2),
        "Outer.Inner rename missed Use.java line 2: {nested_inner_edits:?}"
    );

    // H7: `Token.create()` (line 17, col 25) resolves to companion extension `com.a.create`!
    match resolve_at_with_mode(&engine.index, dfid, 17, 25, ResolveMode::Strict)
        .expect("Token.create")
    {
        ResolvedTarget::WorkspaceDecl(d) => assert_eq!(engine.index.decl(d).fqn, "com.a.create"),
        other => panic!("expected com.a.create, got {other:?}"),
    }

    // H10: Renaming `com.a.Outer` (line 12, col 7) updates BOTH `import com.a.Outer.Inner` AND `import com.a.Outer.*`!
    let outer_edits = plan_rename(&engine.index, dfid, 12, 7, "RenamedOuter").unwrap();
    assert!(
        outer_edits
            .iter()
            .any(|e| e.path.ends_with("Imports.kt") && e.span.start_line == 1),
        "missed intermediate import Outer.Inner: {outer_edits:?}"
    );
    assert!(
        outer_edits
            .iter()
            .any(|e| e.path.ends_with("WildImport.kt") && e.span.start_line == 1),
        "missed wildcard import Outer.*: {outer_edits:?}"
    );

    // M13: `Box.T` on line 20 MUST emit TOK_CLASS (not TOK_TYPE_PARAM), while `y: T?` on line 21 emits TOK_TYPE_PARAM!
    let toks = collect_semantic_tokens(&engine.index, dfid);
    let box_t_tok = toks
        .iter()
        .find(|t| t.span.start_line == 20 && t.span.start_col == 15)
        .expect("Box.T token");
    assert_eq!(
        box_t_tok.token_type, TOK_CLASS,
        "Box.T should be TOK_CLASS, not typeParameter"
    );
    let tp_y_tok = toks
        .iter()
        .find(|t| t.span.start_line == 21 && t.span.start_col == 11)
        .expect("y: T token");
    assert_eq!(
        tp_y_tok.token_type, TOK_TYPE_PARAM,
        "y: T should be TOK_TYPE_PARAM"
    );
}

/// R6-C1, C2, C3: Subclass/superclass non-overriding same-arity overload guard,
/// generic/erased/nullable extension overload guard, and Kotlin/Java `vararg` overlap guard.
#[test]
fn r6_c1_c2_c3_inherited_erased_and_vararg_overload_guards() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let jv = root.join("app/src/main/java/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kt.join("Overloads.kt"),
        r#"package com.ex
open class Base { open fun process(x: Int) {} }
class Sub : Base() { fun process(x: String) {} }
fun callSub(s: Sub) { s.process(1); s.process("hi") }

fun List<Int>.sumUp(): Int = 1
fun List<String>.sumUp(): String = "s"
fun useExt(ints: List<Int>, strs: List<String>) { ints.sumUp(); strs.sumUp() }

class Logger {
    fun log(vararg items: String) {}
    fun log(a: Int, b: Int) {}
}
fun useLog(l: Logger) { l.log("x", "y"); l.log(1, 2) }
"#,
    )
    .unwrap();
    std::fs::write(
        jv.join("JLog.java"),
        r#"package com.ex;
public class JLog {
    public void emit(String... items) {}
    public void emit(int a, int b) {}
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine
        .index
        .file_id_for_path(&kt.join("Overloads.kt"))
        .unwrap();
    let jfid = engine
        .index
        .file_id_for_path(&jv.join("JLog.java"))
        .unwrap();

    // C1 (#486): non-overriding subclass/superclass same-arity overloads with disjoint
    // parameter types and unambiguous call sites are renameable.
    assert!(
        plan_rename(&engine.index, fid, 2, 26, "processStr").is_ok(),
        "Sub.process(String) should be renameable"
    );
    assert!(
        plan_rename(&engine.index, fid, 1, 28, "processInt").is_ok(),
        "Base.process(Int) should be renameable"
    );

    // C2: Generic-erased extension overloads `List<Int>.sumUp` vs `List<String>.sumUp` MUST refuse rename!
    assert!(
        plan_rename(&engine.index, fid, 5, 15, "sumInts").is_err(),
        "List<Int>.sumUp should refuse"
    );

    // C3: Kotlin `vararg` and Java `String...` overloads overlap 2-arg sibling and MUST refuse rename!
    assert!(
        plan_rename(&engine.index, fid, 11, 9, "logInts").is_err(),
        "Logger.log(Int, Int) should refuse"
    );
    assert!(
        plan_rename(&engine.index, fid, 10, 9, "logMany").is_err(),
        "Logger.log(vararg) should refuse"
    );
    assert!(
        plan_rename(&engine.index, jfid, 3, 17, "emitInts").is_err(),
        "Java emit(int, int) should refuse"
    );
}

/// R6-C4, C5, C6, C7, C8, H13: Type-qualified companion/companion-ext not shadowed by instance members,
/// member extensions scoped to dispatch receiver, extension receiver chain roots + `this@fn`,
/// workspace supertype extension matching, anonymous object `this` boundary, and named companion ext.
#[test]
fn r6_c4_to_c8_h13_companion_member_ext_receiver_scoping_and_supertypes() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kt.join("Scoping.kt"),
        r#"package com.ex
class Tok {
    fun reset() {}
    companion object { fun reset() {} }
}
class Tok2 {
    fun create(): Int = 1
    companion object
}
fun Tok2.Companion.create(): Tok2 = Tok2()
fun useComp(t: Tok, t2: Tok2) {
    Tok.reset()
    t.reset()
    Tok2.create()
    t2.create()
}

class Target2
class HostA {
    fun Target2.fmt(): String = "A"
    fun runA(t: Target2) = t.fmt()
}
class HostB {
    fun Target2.fmt(): String = "B"
    fun runB(t: Target2) = t.fmt()
}

class TargetProp { fun fire() {} }
class HostProp { fun fire() {} }
class Target { val prop: TargetProp = TargetProp() }
class Host {
    val prop: HostProp = HostProp()
    fun Target.runExt() {
        prop.fire()
        this@Host.prop.fire()
        this@runExt.prop.fire()
    }
}
fun Target.topExt() { prop.fire() }

interface BaseRepo
class ImplRepo : BaseRepo
fun BaseRepo.loadAll(): Int = 1
fun useRepo(b: BaseRepo, i: ImplRepo) {
    b.loadAll()
    i.loadAll()
}

interface Listener { fun go(): String }
class Recv { val title = "recv" }
fun Recv.setup(): Listener = object : Listener {
    val title = "anon"
    override fun go(): String = this.title
}

class NamedComp {
    companion object Factory { fun make(): NamedComp = NamedComp() }
}
fun NamedComp.Factory.extBuild(): NamedComp = NamedComp()
fun useNamed() = NamedComp.extBuild()
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine
        .index
        .file_id_for_path(&kt.join("Scoping.kt"))
        .unwrap();

    // C4: `Tok.reset()` -> Companion, `t.reset()` -> instance; `Tok2.create()` -> Companion ext, `t2.create()` -> instance!
    let inst_reset_edits = plan_rename(&engine.index, fid, 2, 9, "resetInst").unwrap();
    let inst_reset_lines: Vec<u32> = inst_reset_edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(
        inst_reset_lines,
        vec![2, 12],
        "Tok.reset() leaked into instance reset: {inst_reset_edits:?}"
    );

    let comp_create_edits = plan_rename(&engine.index, fid, 9, 20, "build").unwrap();
    let comp_create_lines: Vec<u32> = comp_create_edits
        .iter()
        .map(|e| e.span.start_line)
        .collect();
    assert_eq!(
        comp_create_lines,
        vec![9, 13],
        "Tok2.Companion.create missed Tok2.create(): {comp_create_edits:?}"
    );

    let inst_create_edits = plan_rename(&engine.index, fid, 6, 9, "createInt").unwrap();
    let inst_create_lines: Vec<u32> = inst_create_edits
        .iter()
        .map(|e| e.span.start_line)
        .collect();
    assert_eq!(
        inst_create_lines,
        vec![6, 14],
        "Tok2.create() leaked into instance create: {inst_create_edits:?}"
    );

    // C5: Member extensions `HostA.fmt` and `HostB.fmt` stay strictly isolated!
    let fmt_a_edits = plan_rename(&engine.index, fid, 19, 17, "fmtA").unwrap();
    let fmt_a_lines: Vec<u32> = fmt_a_edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(
        fmt_a_lines,
        vec![19, 20],
        "HostA.fmt leaked into HostB: {fmt_a_edits:?}"
    );

    // C6: `TargetProp.fire` edits decl (27) + runExt `prop.fire` (33) + `this@runExt.prop.fire` (35) + topExt `prop.fire` (38) = 4!
    let target_fire_edits = plan_rename(&engine.index, fid, 27, 24, "targetFire").unwrap();
    let tf_lines: Vec<u32> = target_fire_edits
        .iter()
        .map(|e| e.span.start_line)
        .collect();
    assert_eq!(
        tf_lines,
        vec![27, 33, 35, 38],
        "TargetProp.fire missed extension sites: {target_fire_edits:?}"
    );

    // C6: `HostProp.fire` edits ONLY decl (28) + `this@Host.prop.fire` (34) = 2!
    let host_fire_edits = plan_rename(&engine.index, fid, 28, 22, "hostFire").unwrap();
    let hf_lines: Vec<u32> = host_fire_edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(
        hf_lines,
        vec![28, 34],
        "HostProp.fire corrupted Target.runExt: {host_fire_edits:?}"
    );

    // C7: `BaseRepo.loadAll` finds & renames BOTH `b.loadAll()` AND subtype `i.loadAll()` = 3 edits!
    let repo_edits = plan_rename(&engine.index, fid, 42, 14, "fetchAll").unwrap();
    let repo_lines: Vec<u32> = repo_edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(
        repo_lines,
        vec![42, 44, 45],
        "BaseRepo.loadAll missed ImplRepo call: {repo_edits:?}"
    );

    // C8: `this.title` inside anonymous `object : Listener` inside `fun Recv.setup()` binds to `anon.title`, NOT `Recv.title`!
    let recv_edits = plan_rename(&engine.index, fid, 49, 18, "recvTitle").unwrap();
    assert_eq!(
        recv_edits.len(),
        1,
        "Recv.title corrupted anonymous object this.title: {recv_edits:?}"
    );

    // H13: Named companion object extension `NamedComp.extBuild()` resolves to `com.ex.extBuild`!
    match resolve_at_with_mode(&engine.index, fid, 59, 29, ResolveMode::Strict)
        .expect("NamedComp.extBuild")
    {
        ResolvedTarget::WorkspaceDecl(d) => assert_eq!(engine.index.decl(d).fqn, "com.ex.extBuild"),
        other => panic!("expected com.ex.extBuild, got {other:?}"),
    }
}

/// R6-C9, C10, H11, H12: Enum entry overrides in `collect_override_family`, typealias expansion in
/// `params_signature_compatible`, import-aliased subtypes in `subtypes_by_super`, and Java `JOuter.this.field`.
#[test]
fn r6_c9_c10_h11_h12_enum_override_typealias_param_import_alias_subtype_and_java_outer_this() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let ka = root.join("app/src/main/kotlin/com/a");
    let kb = root.join("app/src/main/kotlin/com/b");
    let jv = root.join("app/src/main/java/com/j");
    std::fs::create_dir_all(&ka).unwrap();
    std::fs::create_dir_all(&kb).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        ka.join("Types.kt"),
        r#"package com.a
enum class Mode {
    FAST {
        override val speed: Int = 10
        override fun runMode() {}
    };
    abstract val speed: Int
    abstract fun runMode()
}
fun useMode(m: Mode) { val s = m.speed; m.runMode() }

typealias UserId = Int
interface Store { fun get(id: UserId): String }
class MemStore : Store { override fun get(id: Int): String = "" }
fun readStore(s: Store, m: MemStore) { s.get(1); m.get(2) }

interface BaseService { fun serve() }
"#,
    )
    .unwrap();
    std::fs::write(
        kb.join("AliasSub.kt"),
        r#"package com.b
import com.a.BaseService as BS
class AliasService : BS {
    override fun serve() {}
}
"#,
    )
    .unwrap();
    std::fs::write(
        jv.join("JOuter.java"),
        r#"package com.j;
public class JOuter {
    int count = 1;
    public class JInner {
        int count = 2;
        int getOuter() { return JOuter.this.count; }
    }
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let tfid = engine.index.file_id_for_path(&ka.join("Types.kt")).unwrap();
    let jfid = engine
        .index
        .file_id_for_path(&jv.join("JOuter.java"))
        .unwrap();

    // C9: Renaming `Mode.speed` (line 6) and `Mode.runMode` (line 7) includes `FAST`'s overrides (lines 3 & 4)!
    let speed_edits = plan_rename(&engine.index, tfid, 6, 18, "velocity").unwrap();
    let speed_lines: Vec<u32> = speed_edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(
        speed_lines,
        vec![3, 6, 9],
        "Mode.speed missed FAST override: {speed_edits:?}"
    );

    let run_edits = plan_rename(&engine.index, tfid, 7, 18, "execMode").unwrap();
    let run_lines: Vec<u32> = run_edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(
        run_lines,
        vec![4, 7, 9],
        "Mode.runMode missed FAST override: {run_edits:?}"
    );

    // C10: `Store.get(id: UserId)` + `MemStore.get(id: Int)` unify via typealias expansion = 4 edits!
    let store_edits = plan_rename(&engine.index, tfid, 12, 23, "fetch").unwrap();
    assert_eq!(
        store_edits.len(),
        4,
        "Store.get missed MemStore.get via typealias: {store_edits:?}"
    );

    // H11: `AliasService : BS` (import alias for `BaseService`) appears in `find_implementations` AND renames `serve`!
    let impls = find_implementations(&engine.index, tfid, 16, 11);
    assert_eq!(
        impls.len(),
        1,
        "expected AliasService implementation, got {impls:?}"
    );
    assert_eq!(engine.index.decl(impls[0]).fqn, "com.b.AliasService");
    let serve_edits = plan_rename(&engine.index, tfid, 16, 29, "handle").unwrap();
    assert_eq!(
        serve_edits.len(),
        2,
        "serve rename missed AliasService.serve: {serve_edits:?}"
    );

    // H12: Java `JOuter.this.count` resolves to `JOuter.count` (line 2) and renames both decl + usage = 2 edits!
    let j_edits = plan_rename(&engine.index, jfid, 2, 9, "outerCount").unwrap();
    let j_lines: Vec<u32> = j_edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(
        j_lines,
        vec![2, 5],
        "JOuter.count rename missed JOuter.this.count: {j_edits:?}"
    );
}

/// R7-C1, C11, H14: No panic when editing/deleting import-aliased subtype file;
/// Kotlin typealias supertypes + Java qualified supertypes (`com.a.JBase`, `com.a.JBase.Nested`);
/// Diamond / multi-interface override family unification (`IA` <- `Both` -> `IB` <- `OnlyB`).
#[test]
fn r7_c1_c11_h14_alias_delete_no_panic_typealias_and_java_supertypes_and_diamond() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let ka = root.join("app/src/main/kotlin/com/a");
    let kb = root.join("app/src/main/kotlin/com/b");
    let ja = root.join("app/src/main/java/com/a");
    let jb = root.join("app/src/main/java/com/b");
    std::fs::create_dir_all(&ka).unwrap();
    std::fs::create_dir_all(&kb).unwrap();
    std::fs::create_dir_all(&ja).unwrap();
    std::fs::create_dir_all(&jb).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        ka.join("Base.kt"),
        r#"package com.a
interface BaseService { fun serve() }
interface RealBase { fun work() }
typealias BaseAlias = RealBase
class AliasImpl : BaseAlias { override fun work() {} }

interface IA { fun ping() }
interface IB { fun ping() }
class Both : IA, IB { override fun ping() {} }
class OnlyB : IB { override fun ping() {} }
"#,
    )
    .unwrap();
    let alias_sub_path = kb.join("AliasSub.kt");
    std::fs::write(
        &alias_sub_path,
        r#"package com.b
import com.a.BaseService as BS
class Dummy
class AliasService : BS { override fun serve() {} }
"#,
    )
    .unwrap();
    std::fs::write(
        ja.join("JBase.java"),
        r#"package com.a;
public class JBase {
    public void go() {}
    public static class Nested {
        public void innerGo() {}
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        jb.join("JSub.java"),
        r#"package com.b;
public class JSub extends com.a.JBase {
    @Override public void go() {}
}
class JSubNested extends com.a.JBase.Nested {
    @Override public void innerGo() {}
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let base_fid = engine.index.file_id_for_path(&ka.join("Base.kt")).unwrap();
    let jbase_fid = engine
        .index
        .file_id_for_path(&ja.join("JBase.java"))
        .unwrap();

    // C1: Shrink AliasSub.kt via didChange (removing decl index 1), then delete it — MUST NOT panic!
    let alias_canon = std::fs::canonicalize(&alias_sub_path).unwrap();
    let alias_uri = path_to_uri(&alias_canon).unwrap();
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: alias_uri.clone(),
            language_id: "kotlin".into(),
            version: 1,
            text: std::fs::read_to_string(&alias_canon).unwrap(),
        },
    });
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: alias_uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: String::new(),
        }],
    });
    assert!(find_implementations(&engine.index, base_fid, 1, 11).is_empty());
    let _ = std::fs::remove_file(&alias_canon);
    engine.handle_did_close(DidCloseTextDocumentParams {
        text_document: TextDocumentIdentifier { uri: alias_uri },
    });
    assert!(find_implementations(&engine.index, base_fid, 1, 11).is_empty());

    // C11a: Kotlin typealias supertype `class AliasImpl : BaseAlias` -> renaming `RealBase.work` edits BOTH!
    let work_edits = plan_rename(&engine.index, base_fid, 2, 26, "execute").unwrap();
    let work_lines: Vec<u32> = work_edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(
        work_lines,
        vec![2, 4],
        "RealBase.work missed typealias AliasImpl.work: {work_edits:?}"
    );

    // C11b: Java qualified supertypes `extends com.a.JBase` and `extends com.a.JBase.Nested`!
    let go_edits = plan_rename(&engine.index, jbase_fid, 2, 17, "runGo").unwrap();
    assert_eq!(go_edits.len(), 2, "JBase.go missed JSub.go: {go_edits:?}");
    let inner_edits = plan_rename(&engine.index, jbase_fid, 4, 21, "runInnerGo").unwrap();
    assert_eq!(
        inner_edits.len(),
        2,
        "JBase.Nested.innerGo missed JSubNested.innerGo: {inner_edits:?}"
    );

    // H14: Diamond override family `IA` <- `Both` -> `IB` <- `OnlyB` unifies ALL 4 declarations!
    let ping_edits = plan_rename(&engine.index, base_fid, 6, 20, "pong").unwrap();
    let ping_lines: Vec<u32> = ping_edits.iter().map(|e| e.span.start_line).collect();
    assert_eq!(
        ping_lines,
        vec![6, 7, 8, 9],
        "diamond IA.ping missed IB/OnlyB: {ping_edits:?}"
    );
}

/// R7-C2, C3, C4, C5, C6: Inherited different-arity overloads, member extensions isolated from
/// regular members & overrides, object/companion member extensions in Strict mode, primary-ctor
/// non-val/var param scope, and `operator fun invoke` preserving property/local identity on rename.
#[test]
fn r7_c2_to_c6_inherited_arity_member_ext_object_ext_ctor_scope_and_invoke() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let ka = root.join("app/src/main/kotlin/com/a");
    let kb = root.join("app/src/main/kotlin/com/b");
    std::fs::create_dir_all(&ka).unwrap();
    std::fs::create_dir_all(&kb).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        ka.join("Cases.kt"),
        r#"package com.a
open class ArityBase { open fun compute(a: Int) = a }
class AritySub : ArityBase() { fun compute(a: Int, b: Int) = a + b }
fun useArity(s: AritySub) {
    s.compute(1)
    s.compute(1, 2)
}

class Target
open class RenderBase { open fun render() = "base" }
class RenderHost : RenderBase() {
    fun Target.render() = "ext"
    fun selfCall() = render()
}
fun extCall(h: RenderHost) { h.render() }

object Helpers {
    fun Target.fmt() = ""
    fun use(t: Target) = t.fmt()
}
class Box {
    companion object {
        fun Target.tag() = ""
        fun useInComp(t: Target) = t.tag()
    }
    fun useInClass(t: Target) = t.tag()
}

open class BaseId(val id: Int)
class SubId(id: Int) : BaseId(id) {
    val copyId = id
    fun show(): Int = id
}

class Greeter { operator fun invoke() {} }
class Holder {
    val greeter: Greeter = Greeter()
    fun run() { greeter() }
}
fun localRun() {
    val localGreeter: Greeter = Greeter()
    localGreeter()
}
"#,
    )
    .unwrap();
    std::fs::write(
        kb.join("ExtUser.kt"),
        r#"package com.b
import com.a.Target
import com.a.Helpers.*
fun externalUse(t: Target) = t.fmt()
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&ka.join("Cases.kt")).unwrap();

    // C2: `AritySub.compute(a, b)` renames ONLY lines 2 & 5; `ArityBase.compute(a)` renames lines 1 & 4!
    let sub_edits = plan_rename(&engine.index, fid, 2, 36, "compute2").unwrap();
    assert_eq!(
        sub_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![2, 5]
    );
    let base_edits = plan_rename(&engine.index, fid, 1, 33, "compute1").unwrap();
    assert_eq!(
        base_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![1, 4]
    );

    // C3: `RenderHost.(Target.render)` (line 11) is isolated from `RenderBase.render` (line 9, 12, 14)!
    let ext_edits = plan_rename(&engine.index, fid, 11, 16, "renderExt").unwrap();
    assert_eq!(
        ext_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![11]
    );
    let rb_edits = plan_rename(&engine.index, fid, 9, 34, "renderBase").unwrap();
    assert_eq!(
        rb_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![9, 12, 14]
    );

    // C4: `Helpers.(Target.fmt)` edits Cases.kt:17,18 AND ExtUser.kt:3 = 3 edits!
    // `Box.Companion.(Target.tag)` edits Cases.kt:22,23,25 = 3 edits!
    let fmt_edits = plan_rename(&engine.index, fid, 17, 16, "format").unwrap();
    assert_eq!(
        fmt_edits.len(),
        3,
        "Helpers.fmt missed calls: {fmt_edits:?}"
    );
    let tag_edits = plan_rename(&engine.index, fid, 22, 20, "labelTag").unwrap();
    assert_eq!(
        tag_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![22, 23, 25]
    );

    // C5: `BaseId.id` (line 28) renames decl (28) AND `fun show() = id` (31);
    // `SubId(id: Int)` (line 29, col 12) renames ctor param + `: BaseId(id)` + `val copyId = id`, NOT line 31!
    let base_id_edits = plan_rename(&engine.index, fid, 28, 23, "baseId").unwrap();
    assert_eq!(
        base_id_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![28, 31]
    );
    let ctor_id_edits = plan_rename(&engine.index, fid, 29, 12, "rawId").unwrap();
    assert!(
        !ctor_id_edits.iter().any(|e| e.span.start_line == 31),
        "ctor param rename leaked into member method show(): {ctor_id_edits:?}"
    );
    assert!(ctor_id_edits.iter().any(|e| e.span.start_line == 30));

    // C6: Renaming `Holder.greeter` (line 36) renames `greeter()` (line 37);
    // renaming `localGreeter` (line 40) renames `localGreeter()` (line 41)!
    let prop_inv_edits = plan_rename(&engine.index, fid, 36, 9, "welcomer").unwrap();
    assert_eq!(
        prop_inv_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![36, 37]
    );
    let local_inv_edits = plan_rename(&engine.index, fid, 40, 9, "localWelcomer").unwrap();
    assert_eq!(
        local_inv_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![40, 41]
    );
}

/// R7-C7, C8, C9, C10, C12: Member-vs-extension overloads (same & diff arity), callable refs on
/// overloaded functions, subtype/cross-package/companion/vararg overload guards, unannotated local
/// lambdas & function typealiases, and cross-package imported top-level overload refusal.
#[test]
fn r7_c7_to_c10_c12_overload_guards_callable_refs_lambdas_and_shared_imports() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kp1 = root.join("app/src/main/kotlin/com/p1");
    let kp2 = root.join("app/src/main/kotlin/com/p2");
    let kp3 = root.join("app/src/main/kotlin/com/p3");
    std::fs::create_dir_all(&kp1).unwrap();
    std::fs::create_dir_all(&kp2).unwrap();
    std::fs::create_dir_all(&kp3).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kp1.join("P1.kt"),
        r#"package com.p1
class Item
fun Item.xFmt(x: Int) {}
fun sharedHelper(x: Int) {}
fun sharedHelper(x: Int, y: Int) {}

class Foo {
    fun sameArity(x: Int) {}
    fun diffArity(x: Int, y: Int) {}
    fun bar(x: Int) {}
    fun bar(x: Int, y: Int) {}
    fun make(x: String) {}
    fun build(x: Int, y: Int) {}
    companion object {
        fun make(x: Int) {}
        fun build(x: Int) {}
    }
    fun internalCall() {
        build(1)
        build(1, 2)
    }
}
fun Foo.sameArity(x: String) {}
fun Foo.diffArity(x: Int) {}
fun useFoo(f: Foo) {
    f.diffArity(1, 2)
    f.diffArity(1)
    val r: (Foo, Int, Int) -> Unit = Foo::bar
}

open class RecvBase
class RecvSub : RecvBase()
fun RecvBase.sFmt(x: Int) {}
fun RecvSub.sFmt(x: String) {}

open class LogBase { open fun log(msg: String) {} }
class LogSub : LogBase() { fun log(vararg msgs: String) {} }

typealias Action = (Int) -> Unit
fun cb(x: Int) = x
fun act(x: Int) {}
fun testCallables(act: Action) {
    val cb = { x: Int -> x + 1 }
    cb(5)
    act(1)
}
"#,
    )
    .unwrap();
    std::fs::write(
        kp2.join("P2.kt"),
        "package com.p2\nimport com.p1.Item\nfun Item.xFmt(x: String) {}\n",
    )
    .unwrap();
    std::fs::write(
        kp3.join("P3.kt"),
        r#"package com.p3
import com.p1.sharedHelper
fun useShared() { sharedHelper(1) }
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let p1 = engine.index.file_id_for_path(&kp1.join("P1.kt")).unwrap();

    // C7a (#486): member vs extension `Foo.sameArity(Int)` vs `fun Foo.sameArity(String)` are
    // disjoint with no ambiguous call site, so the rename is allowed.
    assert!(plan_rename(&engine.index, p1, 7, 9, "same2").is_ok());
    // C7b: Different-arity member vs extension cleanly separates `f.diffArity(1, 2)` vs `f.diffArity(1)`!
    let mem_diff = plan_rename(&engine.index, p1, 8, 9, "diff2").unwrap();
    assert_eq!(
        mem_diff
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![8, 25]
    );
    let ext_diff = plan_rename(&engine.index, p1, 23, 9, "diff1").unwrap();
    assert_eq!(
        ext_diff
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![23, 26]
    );

    // C8: Overloaded `Foo.bar` with ambiguous `Foo::bar` callable reference refuses rename!
    assert!(plan_rename(&engine.index, p1, 9, 9, "bar1").is_err());

    // C9a (#486): subtype/supertype extension receivers `RecvSub.sFmt(String)` vs
    // `RecvBase.sFmt(Int)` take disjoint types and have no ambiguous call site -> renameable.
    assert!(plan_rename(&engine.index, p1, 33, 13, "sFmt2").is_ok());
    // C9b (#486): cross-package extension overloads `Item.xFmt(Int)` vs `Item.xFmt(String)` are
    // disjoint with no ambiguous call site -> renameable.
    assert!(plan_rename(&engine.index, p1, 2, 10, "xFmt2").is_ok());
    // C9c (#486): Class vs Companion `make(String)` vs `Companion.make(Int)` are disjoint ->
    // renameable; different-arity `build(Int, Int)` vs `Companion.build(Int)` still separates
    // `build(1)` and `build(1, 2)`!
    assert!(plan_rename(&engine.index, p1, 11, 9, "make2").is_ok());
    let build2 = plan_rename(&engine.index, p1, 12, 9, "build2").unwrap();
    assert_eq!(
        build2.iter().map(|e| e.span.start_line).collect::<Vec<_>>(),
        vec![12, 19]
    );
    // C9d: `LogBase.log(msg: String)` vs `LogSub.log(vararg msgs: String)` refuses (not merged into family)!
    assert!(plan_rename(&engine.index, p1, 35, 31, "logOne").is_err());

    // C10: Unannotated local lambda `cb` and function typealias param `act` stay isolated from top-level fns!
    let cb_edits = plan_rename(&engine.index, p1, 39, 5, "topCb").unwrap();
    assert_eq!(
        cb_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![39]
    );
    let act_top_edits = plan_rename(&engine.index, p1, 40, 5, "topAct").unwrap();
    assert_eq!(
        act_top_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![40]
    );
    let act_param_edits = plan_rename(&engine.index, p1, 41, 19, "myAction").unwrap();
    assert_eq!(
        act_param_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![41, 44]
    );

    // C12: Cross-package explicitly imported overloaded top-level `sharedHelper(Int)` refuses instead of breaking P3.kt!
    assert!(plan_rename(&engine.index, p1, 3, 5, "assist").is_err());
}

/// R7-H13, H15, H16, H17, H18: Enum entry `super.run()` & entry-local `helper()`,
/// `Sub.make()` resolving `Sub.Companion.make()` over `Base.Companion.make()`,
/// multi-supertype `super.helper.ping()`, overridden method parameter rename,
/// and expression-bodied function `fun Target.getH() = this.helper` chained resolution.
#[test]
fn r7_h13_h15_h16_h17_h18_enum_super_companion_inheritance_multi_super_param_override_and_expr_body()
 {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kt.join("High.kt"),
        r#"package com.ex
enum class Mode {
    FAST {
        fun helper() = 1
        override fun run() {
            super.run()
            helper()
        }
    };
    open fun run() {}
}

open class BaseComp { companion object { fun make() = "base" } }
class SubComp : BaseComp() { companion object }
fun SubComp.Companion.make() = "sub_ext"
fun useSubComp() { SubComp.make() }

class Helper { fun ping() {} }
interface IA { val a: Int }
interface IB { val helper: Helper }
class Multi(override val a: Int, override val helper: Helper) : IA, IB {
    fun go() { super.helper.ping() }
}

interface Repo { fun fetch(query: String) }
class RepoImpl : Repo {
    override fun fetch(query: String) { println(query) }
}
fun callRepo(r: Repo, impl: RepoImpl) {
    r.fetch(query = "a")
    impl.fetch(query = "b")
}

class FireHelper { fun fire() {} }
class TargetH(val helper: FireHelper)
fun TargetH.getH() = this.helper
fun useExtH(t: TargetH) { t.getH().fire() }
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&kt.join("High.kt")).unwrap();

    // H13: `Mode.run` renames decl (9), override (4), AND `super.run()` (5); `FAST.helper` renames (3) & (6)!
    let run_edits = plan_rename(&engine.index, fid, 9, 14, "exec").unwrap();
    assert_eq!(
        run_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![4, 5, 9]
    );
    let helper_edits = plan_rename(&engine.index, fid, 3, 13, "assist").unwrap();
    assert_eq!(
        helper_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![3, 6]
    );

    // H15: `SubComp.make()` resolves to `SubComp.Companion.make` (line 14), NOT `BaseComp.Companion.make` (line 12)!
    let sub_comp_edits = plan_rename(&engine.index, fid, 14, 23, "buildSub").unwrap();
    assert_eq!(
        sub_comp_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![14, 15]
    );
    let base_comp_edits = plan_rename(&engine.index, fid, 12, 46, "buildBase").unwrap();
    assert_eq!(
        base_comp_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![12]
    );

    // H16: Multi-supertype `super.helper.ping()` resolves to `Helper.ping`!
    let ping_edits = plan_rename(&engine.index, fid, 17, 20, "ring").unwrap();
    assert_eq!(
        ping_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![17, 21]
    );

    // H17: Renaming `Repo.fetch`'s `query` parameter renames Repo (24), RepoImpl param (26), body (26), AND both named-arg calls (29, 30)!
    let q_edits = plan_rename(&engine.index, fid, 24, 28, "term").unwrap();
    assert_eq!(
        q_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![24, 26, 26, 29, 30],
        "overridden param rename missed override/body/named-args: {q_edits:?}"
    );

    // H18: Expression-bodied `fun TargetH.getH() = this.helper` enables `t.getH().fire()`!
    let fire_edits = plan_rename(&engine.index, fid, 33, 24, "launch").unwrap();
    assert_eq!(
        fire_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![33, 36]
    );
}

/// R8-H1..H5: `resolve_fqn_target` arity threading (explicit imports, FQN calls, `Obj.*`),
/// 2nd-overload `CallableRef` rename guard, cross-package co-imported non-extension overloads,
/// `object`/`companion` shared-import rename guard, and class-vs-factory-function FQN collision.
#[test]
fn r8_h1_to_h5_fqn_arity_callable_ref_coimport_obj_import_and_factory_guards() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kp1 = root.join("app/src/main/kotlin/p1");
    let kp2 = root.join("app/src/main/kotlin/p2");
    let kp3 = root.join("app/src/main/kotlin/p3");
    std::fs::create_dir_all(&kp1).unwrap();
    std::fs::create_dir_all(&kp2).unwrap();
    std::fs::create_dir_all(&kp3).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kp1.join("Math.kt"),
        r#"package p1
fun calc(a: Int): Int = a
fun calc(a: Int, b: Int): Int = a + b
object Ops {
    fun run(a: Int): Int = a
    fun run(a: Int, b: Int): Int = a + b
}
fun bar(x: Int): Int = x
fun bar(x: Int, y: Int): Int = x + y
fun useBar() {
    val f: (Int, Int) -> Int = ::bar
    bar(1)
    bar(1, 2)
}
fun process(x: Int): Int = x
class Person(val full: String)
fun Person(first: String, last: String): Person = Person("$first $last")
"#,
    )
    .unwrap();
    std::fs::write(
        kp2.join("B.kt"),
        "package p2\nfun process(x: String): String = x\n",
    )
    .unwrap();
    std::fs::write(
        kp3.join("Use.kt"),
        r#"package p3
import p1.calc
import p1.Ops.*
import p1.Ops.run
import p1.process
import p2.process
import p1.Person

fun go(): Person {
    val c2 = calc(1, 2)
    val c2q = p1.calc(1, 2)
    val r1 = run(1)
    val r2 = run(1, 2)
    val a = process(1)
    val b = process("hi")
    val p1Obj = Person("Ada")
    val p2Obj = Person("Ada", "Lovelace")
    return p2Obj
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let f1 = engine.index.file_id_for_path(&kp1.join("Math.kt")).unwrap();
    let f3 = engine.index.file_id_for_path(&kp3.join("Use.kt")).unwrap();

    // H1: Imported, FQN-qualified, and `Ops.*`-imported 2-arg calls resolve to the 2-arg overloads!
    let c2_target = knav_resolve::resolve_at(&engine.index, f3, 9, 14).unwrap();
    let knav_resolve::ResolvedTarget::WorkspaceDecl(c2_did) = c2_target else {
        panic!()
    };
    assert_eq!(engine.index.decl(c2_did).name_span.start_line, 2);

    let c2q_target = knav_resolve::resolve_at(&engine.index, f3, 10, 18).unwrap();
    let knav_resolve::ResolvedTarget::WorkspaceDecl(c2q_did) = c2q_target else {
        panic!()
    };
    assert_eq!(engine.index.decl(c2q_did).name_span.start_line, 2);

    let r2_target = knav_resolve::resolve_at(&engine.index, f3, 12, 14).unwrap();
    let knav_resolve::ResolvedTarget::WorkspaceDecl(r2_did) = r2_target else {
        panic!()
    };
    assert_eq!(engine.index.decl(r2_did).name_span.start_line, 5);

    // H1: References on 2-arg `calc` include BOTH `Use.kt` call sites, and rename refuses shared import!
    let calc2_refs = find_references(&engine.index, f1, 2, 5, true);
    assert_eq!(
        calc2_refs.len(),
        3,
        "expected decl + 2 calls, got {calc2_refs:?}"
    );
    assert!(plan_rename(&engine.index, f1, 2, 5, "calcTwo").is_err());

    // H2: Renaming the 2nd overload `bar(x: Int, y: Int)` refuses due to `::bar`!
    assert!(plan_rename(&engine.index, f1, 8, 5, "barTwo").is_err());

    // H3: Cross-package co-imported `p1.process(Int)` + `p2.process(String)` refuses rename!
    assert!(plan_rename(&engine.index, f1, 14, 5, "processInt").is_err());

    // H4: `object Ops` overloaded `run(a: Int)` imported via `import p1.Ops.run` refuses rename!
    assert!(plan_rename(&engine.index, f1, 4, 9, "runOne").is_err());

    // H5: `Person("Ada", "Lovelace")` resolves to `fun Person(first, last)` (line 16), and renaming
    // `class Person` refuses because `Use.kt` shares `import p1.Person`!
    let p2_target = knav_resolve::resolve_at(&engine.index, f3, 16, 17).unwrap();
    let knav_resolve::ResolvedTarget::WorkspaceDecl(p2_did) = p2_target else {
        panic!()
    };
    assert_eq!(engine.index.decl(p2_did).name_span.start_line, 16);
    assert!(plan_rename(&engine.index, f1, 15, 7, "User").is_err());
}

/// R8-H6..H10: Strict `find_references` on `operator fun invoke` & unknown receivers,
/// Step 2 / Step 2b arity-aware extension fallback (`Utils.fmt(1)`, `this.work(1)`, `work(1)`, `Widget.make(1)`),
/// arity-first sorting in `resolve_extension_by_name` and multi-module `pick_best_decl`,
/// positional-only override param rename + overloaded `NamedArg` param rename guard,
/// and `Outer` vs `inner class Inner` member-extension collision guard.
#[test]
fn r8_h6_to_h10_strict_refs_ext_arity_sort_override_param_swap_and_inner_ext() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("settings.gradle.kts"),
        r#"include(":core", ":app")"#,
    )
    .unwrap();
    let core_kt = root.join("core/src/main/kotlin/shared");
    let app_kt = root.join("app/src/main/kotlin/shared");
    std::fs::create_dir_all(&core_kt).unwrap();
    std::fs::create_dir_all(&app_kt).unwrap();
    std::fs::write(root.join("core/build.gradle.kts"), "").unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        "dependencies { implementation(project(\":core\")) }\n",
    )
    .unwrap();

    std::fs::write(
        core_kt.join("Core.kt"),
        "package shared\nfun compute(a: Int): Int = a\n",
    )
    .unwrap();
    std::fs::write(
        app_kt.join("App.kt"),
        r#"package shared
fun compute(a: Int, b: Int): Int = a + b
fun callCompute() = compute(1)

class Greeter { operator fun invoke(name: String) {} }
class Unrelated { fun ghost() {} }
class Demo(val propGreeter: Greeter) {
    fun test(localGreeter: Greeter) {
        localGreeter("a"); val x = localGreeter
        propGreeter("b"); val y = propGreeter
        unknownThing.ghost()
    }
}

object Utils { fun fmt(a: Int, b: Int) {} }
fun Utils.fmt(a: Int) {}
class Widget {
    fun work(a: Int, b: Int) {}
    fun inside() {
        this.work(1)
        work(1)
    }
    companion object { fun make(a: Int, b: Int) {} }
}
fun Widget.work(a: Int) {}
fun Widget.Companion.make(a: Int) {}
fun useExtBypass() {
    Utils.fmt(1)
    Widget.make(1)
}

open class BaseR
class SubR : BaseR()
fun BaseR.runExt(a: Int) {}
fun SubR.runExt(a: Int, b: Int) {}
class HostExt {
    fun BaseR.tag(a: Int, b: Int) {}
    fun inside(b: BaseR, s: SubR) {
        s.runExt(1)
        b.tag(1)
    }
}
fun BaseR.tag(a: Int) {}

interface Swapper { fun f(x: Int, y: Int) }
class SwapperImpl : Swapper {
    override fun f(y: Int, x: Int) { val a = y; val b = x }
}
fun send(msg: String) {}
fun send(msg: String, urgent: Boolean = false) {}
fun sendCaller() { send(msg = "hi") }

class TargetIn
class OuterIn {
    fun TargetIn.fmt(x: Int) {}
    inner class InnerIn {
        fun TargetIn.fmt(x: String) {}
        fun test(t: TargetIn) { t.fmt(1); t.fmt("a") }
    }
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fcore = engine
        .index
        .file_id_for_path(&core_kt.join("Core.kt"))
        .unwrap();
    let fapp = engine
        .index
        .file_id_for_path(&app_kt.join("App.kt"))
        .unwrap();

    // H8 (multi-module): `compute(1)` in `:app` resolves to `:core`'s 1-arg `compute(a: Int)`!
    let comp_t = knav_resolve::resolve_at(&engine.index, fapp, 2, 21).unwrap();
    let knav_resolve::ResolvedTarget::WorkspaceDecl(comp_did) = comp_t else {
        panic!()
    };
    assert_eq!(comp_did.file, fcore);

    // H6: `references` on `localGreeter("a")`, `propGreeter("b")`, and `unknownThing.ghost()`!
    let lg_refs = find_references(&engine.index, fapp, 8, 10, true);
    assert_eq!(
        lg_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![7, 8, 8]
    );
    let pg_refs = find_references(&engine.index, fapp, 9, 10, true);
    assert_eq!(
        pg_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![6, 9, 9]
    );
    let ghost_refs = find_references(&engine.index, fapp, 10, 22, true);
    assert!(
        ghost_refs.is_empty(),
        "unknownThing.ghost() must not leak Unrelated.ghost: {ghost_refs:?}"
    );

    // H7: `this.work(1)`, `work(1)`, `Utils.fmt(1)`, `Widget.make(1)` resolve to 1-arg extensions!
    for (line, col, expected_line) in [(19, 14, 24), (20, 9, 24), (27, 11, 15), (28, 12, 25)] {
        let t = knav_resolve::resolve_at(&engine.index, fapp, line, col).unwrap();
        let knav_resolve::ResolvedTarget::WorkspaceDecl(did) = t else {
            panic!("line {line}")
        };
        assert_eq!(
            engine.index.decl(did).name_span.start_line,
            expected_line,
            "at {line}:{col}"
        );
    }

    // H8 (extensions): `s.runExt(1)` -> `BaseR.runExt(a)` (line 33); `b.tag(1)` -> top-level `BaseR.tag(a)` (line 42)!
    let re_t = knav_resolve::resolve_at(&engine.index, fapp, 38, 11).unwrap();
    let knav_resolve::ResolvedTarget::WorkspaceDecl(re_did) = re_t else {
        panic!()
    };
    assert_eq!(engine.index.decl(re_did).name_span.start_line, 33);
    let tag_t = knav_resolve::resolve_at(&engine.index, fapp, 39, 11).unwrap();
    let knav_resolve::ResolvedTarget::WorkspaceDecl(tag_did) = tag_t else {
        panic!()
    };
    assert_eq!(engine.index.decl(tag_did).name_span.start_line, 42);

    // H9: Swapped override param `Swapper.f`'s 1st param `x` must NOT edit `SwapperImpl.f`'s 2nd param `x`!
    let swap_edits = plan_rename(&engine.index, fapp, 44, 26, "first").unwrap();
    assert_eq!(
        swap_edits
            .iter()
            .map(|e| e.span.start_line)
            .collect::<Vec<_>>(),
        vec![44]
    );
    // H9: Overloaded `send(msg = "hi")` refuses parameter rename on `msg`!
    assert!(plan_rename(&engine.index, fapp, 48, 10, "text").is_err());

    // H10 (#486): `OuterIn` vs `inner class InnerIn` member extensions take disjoint
    // `Int`/`String` parameters and their call sites resolve unambiguously, so rename is allowed.
    assert!(plan_rename(&engine.index, fapp, 54, 18, "fmtInt").is_ok());
}

/// R8-M1..M10: Primary-ctor `allowed_spans`, `Map<(Int) -> Unit, Item>` arrow parsing,
/// `is_subtype_of` TypeAlias expansion, `NamedArg` through TypeAlias & `operator fun invoke`,
/// `val (a, b) = pair` destructuring inference, distinct named companion extensions,
/// `@get:Composable` / `@Composable get()` / `@get:Deprecated` semantic tokens,
/// nested generic supertype `Outer<Int>.Inner` + named function-type override params,
/// Java enum constant bodies & comment-free arg counting, and `CallableRef` outgoing calls +
/// `typeDefinition` on `NamedParam` & smart casts.
#[test]
fn r8_m1_to_m10_ctor_scope_arrow_types_typealias_destructuring_named_comp_annotations_java_and_hierarchies()
 {
    use knav_resolve::semantic_tokens::*;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kp1 = root.join("app/src/main/kotlin/p1");
    let kp2 = root.join("app/src/main/kotlin/p2");
    let jdir = root.join("app/src/main/java/j");
    std::fs::create_dir_all(&kp1).unwrap();
    std::fs::create_dir_all(&kp2).unwrap();
    std::fs::create_dir_all(&jdir).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kp1.join("Host.kt"),
        r#"package p1
class Target
open class Host {
    protected fun secret() {}
    fun Target.ext() {}
}
"#,
    )
    .unwrap();
    std::fs::write(
        kp2.join("All.kt"),
        r#"package p2
import p1.Host
import p1.Target

val seed = 99
interface Listener { fun onEvent() }
class Box(seed: Int) {
    val computed: Int get() = seed
    val listener = object : Listener {
        override fun onEvent() { val captured = seed }
    }
    constructor() : this(seed) { val insideSec = seed }
}

class Item { fun ping() {} }
fun mapTest(m: Map<(Int) -> Unit, Item>) {
    for ((k, v) in m) { v.ping() }
    val vals = m.values
    vals.first().ping()
}

typealias HostAlias = Host
class SubHost : HostAlias() {
    fun test(t: Target) { secret(); t.ext() }
}

data class RealUser(val title: String)
typealias UserAlias = RealUser
class Invoker { operator fun invoke(greeting: String) {} }
fun namedTest(g: Invoker) {
    val u = UserAlias(title = "Ada")
    g(greeting = "hello")
}

class Alpha { fun pingA() {}; companion object Factory }
class Beta { fun pingB() {}; companion object Factory }
data class Pair2<A, B>(val first: A, val second: B)
fun destructTest(p: Pair2<Alpha, Beta>, u: RealUser) {
    val (a, b) = p
    a.pingA()
    b.pingB()
    val (t) = u
    val len = t.length
}
fun Alpha.Factory.build(): Alpha = Alpha()
fun Beta.Factory.build(): Beta = Beta()

class Theme {
    @get:Composable val colors: Int get() = 1
    val shapes: Int @Composable get() = 2
    @get:Deprecated("old") val legacy: Int get() = 3
}

open class OuterG<T> { open class InnerG { open fun gping() {} } }
class SubInnerG : OuterG<Int>.InnerG() { override fun gping() {} }

interface CbHost { fun register(cb: (value: Int) -> Unit) }
class CbImpl : CbHost { override fun register(cb: (Int) -> Unit) {} }

sealed interface UiS
class LoadedS : UiS
fun helperFn(x: Int) = x + 1
fun applyFn(f: (Int) -> Int) = f(1)
fun callerFn(s: UiS, user: RealUser) {
    applyFn(::helperFn)
    greetUser(user = user)
    if (s is LoadedS) { val x = s }
}
fun greetUser(user: RealUser) {}
"#,
    )
    .unwrap();
    std::fs::write(
        jdir.join("JTest.java"),
        r#"package j;
public class JTest {
    public void foo(int a) {}
    public void foo(int a, int b) {}
    public void run() {
        foo(/* comment */ 1);
    }
    public enum Mode {
        FAST {
            @Override
            public void exec() { helper(); }
        };
        public abstract void exec();
        public void helper() {}
    }
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fhost = engine.index.file_id_for_path(&kp1.join("Host.kt")).unwrap();
    let fall = engine.index.file_id_for_path(&kp2.join("All.kt")).unwrap();
    let fjava = engine
        .index
        .file_id_for_path(&jdir.join("JTest.java"))
        .unwrap();

    // M1: getter `seed` (line 7) & secondary ctor `seed` (line 11) -> top-level `val seed` (line 4);
    // anon object inside prop initializer `seed` (line 9) -> ctor param `seed` (line 6)!
    let getter_t = knav_resolve::resolve_at(&engine.index, fall, 7, 31).unwrap();
    assert!(
        matches!(getter_t, knav_resolve::ResolvedTarget::WorkspaceDecl(d) if engine.index.decl(d).name_span.start_line == 4)
    );
    let anon_t = knav_resolve::resolve_at(&engine.index, fall, 9, 49).unwrap();
    assert!(
        matches!(anon_t, knav_resolve::ResolvedTarget::LocalVar { span, .. } if span.start_line == 6)
    );
    let sec1_t = knav_resolve::resolve_at(&engine.index, fall, 11, 26).unwrap();
    assert!(
        matches!(sec1_t, knav_resolve::ResolvedTarget::WorkspaceDecl(d) if engine.index.decl(d).name_span.start_line == 4)
    );
    let sec2_t = knav_resolve::resolve_at(&engine.index, fall, 11, 50).unwrap();
    assert!(
        matches!(sec2_t, knav_resolve::ResolvedTarget::WorkspaceDecl(d) if engine.index.decl(d).name_span.start_line == 4)
    );

    // M2: `Map<(Int) -> Unit, Item>` resolves BOTH `v.ping()` and `vals.first().ping()` in Strict mode!
    let ping_refs = find_references(&engine.index, fall, 14, 18, true);
    assert_eq!(
        ping_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![14, 16, 18]
    );

    // M3: `SubHost : HostAlias()` accesses cross-package `protected fun secret()` and `Host`'s `Target.ext()`!
    let sec_refs = find_references(&engine.index, fhost, 3, 19, true);
    assert_eq!(sec_refs.len(), 2, "secret refs: {sec_refs:?}");
    let ext_refs = find_references(&engine.index, fhost, 4, 16, true);
    assert_eq!(ext_refs.len(), 2, "ext refs: {ext_refs:?}");

    // M4: `NamedArg` through `UserAlias(title = "Ada")` and `g(greeting = "hello")` in Strict mode!
    let title_refs = find_references(&engine.index, fall, 26, 25, true);
    assert_eq!(
        title_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![26, 30]
    );
    let greet_refs = find_references(&engine.index, fall, 28, 37, true);
    assert_eq!(
        greet_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![28, 31]
    );

    // M5: `val (a, b) = p` (Pair2<Alpha, Beta>) resolves `a.pingA()` and `b.pingB()`!
    let pa_refs = find_references(&engine.index, fall, 34, 19, true);
    assert_eq!(
        pa_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![34, 39]
    );
    let pb_refs = find_references(&engine.index, fall, 35, 18, true);
    assert_eq!(
        pb_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![35, 40]
    );

    // M6: Distinct named companion extensions `Alpha.Factory.build` vs `Beta.Factory.build` do NOT collide!
    assert!(plan_rename(&engine.index, fall, 44, 19, "createAlpha").is_ok());

    // M7: `@get:Composable`, `@Composable get()`, and `@get:Deprecated` emit semantic modifiers!
    let toks = collect_semantic_tokens(&engine.index, fall);
    let tok_mods = |line: u32, col: u32| -> u32 {
        toks.iter()
            .find(|t| t.span.start_line == line && t.span.start_col == col)
            .map(|t| t.modifiers)
            .unwrap_or(0)
    };
    assert_ne!(
        tok_mods(48, 24) & MOD_COMPOSABLE,
        0,
        "@get:Composable missing"
    );
    assert_ne!(
        tok_mods(49, 8) & MOD_COMPOSABLE,
        0,
        "@Composable get() missing"
    );
    assert_ne!(
        tok_mods(50, 31) & MOD_DEPRECATED,
        0,
        "@get:Deprecated missing"
    );

    // M8: `OuterG<Int>.InnerG()` and named function-type parameter `(value: Int) -> Unit` vs `(Int) -> Unit`!
    let inner_impls = find_implementations(&engine.index, fall, 53, 35);
    assert_eq!(inner_impls.len(), 1);
    let gping_impls = find_implementations(&engine.index, fall, 53, 53);
    assert_eq!(gping_impls.len(), 1);
    let cb_impls = find_implementations(&engine.index, fall, 56, 24);
    assert_eq!(cb_impls.len(), 1);

    // M9: Java `foo(/* comment */ 1)` resolves to 1-arg `foo(int a)` (line 2), and enum constant body
    // `FAST.exec()` overrides `Mode.exec()` & calls `helper()`!
    let jfoo_t = knav_resolve::resolve_at(&engine.index, fjava, 5, 9).unwrap();
    let knav_resolve::ResolvedTarget::WorkspaceDecl(jfoo_did) = jfoo_t else {
        panic!()
    };
    assert_eq!(engine.index.decl(jfoo_did).name_span.start_line, 2);
    let jhelper_refs = find_references(&engine.index, fjava, 13, 21, true);
    assert_eq!(
        jhelper_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![10, 13]
    );
    let jexec_impls = find_implementations(&engine.index, fjava, 12, 29);
    assert_eq!(jexec_impls.len(), 1);

    // M10: `outgoingCalls(callerFn)` includes `::helperFn`; `typeDefinition` handles `NamedParam` & smart cast!
    let caller_did = DeclId {
        file: fall,
        idx: engine
            .index
            .file(fall)
            .summary
            .decl_at_name(63, 5)
            .unwrap()
            .0,
    };
    let out = knav_resolve::call_hierarchy_outgoing(&engine.index, caller_did);
    let out_names: Vec<&str> = out
        .iter()
        .map(|e| engine.index.decl(e.caller_or_callee).name.as_str())
        .collect();
    assert!(
        out_names.contains(&"helperFn"),
        "expected helperFn in outgoing calls: {out_names:?}"
    );

    let named_td = knav_resolve::resolve_type_definition(&engine.index, fall, 65, 15).unwrap();
    let knav_resolve::ResolvedTarget::WorkspaceDecl(named_td_did) = named_td else {
        panic!()
    };
    assert_eq!(engine.index.decl(named_td_did).name, "RealUser");

    let sc_td = knav_resolve::resolve_type_definition(&engine.index, fall, 66, 32).unwrap();
    let knav_resolve::ResolvedTarget::WorkspaceDecl(sc_td_did) = sc_td else {
        panic!()
    };
    assert_eq!(engine.index.decl(sc_td_did).name, "LoadedS");
}

/// R8-H11: Non-static binary member extensions (`RowScope.weight`, `BoxScope.align`) resolve
/// inside `fun RowScope.Demo()` AND inside Jetpack Compose `Row { Box { ... } }` trailing lambdas,
/// and emit `function + extension + defaultLibrary` semantic tokens!
#[test]
fn r8_h11_binary_member_extensions_row_scope_weight_and_box_scope_align() {
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember};
    use knav_resolve::semantic_tokens::*;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ui");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        kt.join("Screen.kt"),
        r#"package com.ui
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.ui.Modifier

fun RowScope.Demo() {
    val m = Modifier.weight(1f)
}

fun LayoutDemo() {
    Row {
        Box {
            val w = Modifier.weight(1f)
            val a = Modifier.align()
        }
    }
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    // Populate synthetic Compose binary classes matching real Kotlin @Metadata bytecode decoding
    engine.index.binary.classes.extend([
        BinaryClass {
            fqn: "androidx.compose.ui.Modifier".to_string(),
            simple_name: "Modifier".to_string(),
            package: "androidx.compose.ui".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "androidx.compose.foundation.layout.RowScope".to_string(),
            simple_name: "RowScope".to_string(),
            package: "androidx.compose.foundation.layout".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "weight".to_string(),
                true,
                false,
                false,
                false,
                false,
                false,
                Some("androidx.compose.ui.Modifier".to_string()),
                vec!["Float".to_string(), "Boolean".to_string()],
                Vec::new(),
                &[],
                "androidx.compose.ui.Modifier".to_string(),
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "androidx.compose.foundation.layout.BoxScope".to_string(),
            simple_name: "BoxScope".to_string(),
            package: "androidx.compose.foundation.layout".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "align".to_string(),
                true,
                false,
                false,
                false,
                false,
                false,
                Some("androidx.compose.ui.Modifier".to_string()),
                Vec::new(),
                Vec::new(),
                &[],
                "androidx.compose.ui.Modifier".to_string(),
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
    ]);
    for (ci, cls) in engine.index.binary.classes.iter().enumerate() {
        engine
            .index
            .binary
            .by_fqn
            .entry(cls.fqn.clone())
            .or_insert(ci as u32);
        engine
            .index
            .binary
            .by_simple_name
            .entry(cls.simple_name.clone())
            .or_default()
            .push(ci as u32);
    }

    let fid = engine
        .index
        .file_id_for_path(&kt.join("Screen.kt"))
        .unwrap();

    // Inside `fun RowScope.Demo()`
    assert!(matches!(
        knav_resolve::resolve_at(&engine.index, fid, 7, 22),
        Some(knav_resolve::ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
            if fqn == "androidx.compose.foundation.layout.RowScope" && member_name.as_deref() == Some("weight")
    ));
    // Inside `Row { Box { Modifier.weight(1f); Modifier.align() } }`
    assert!(matches!(
        knav_resolve::resolve_at(&engine.index, fid, 13, 30),
        Some(knav_resolve::ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
            if fqn == "androidx.compose.foundation.layout.RowScope" && member_name.as_deref() == Some("weight")
    ));
    assert!(matches!(
        knav_resolve::resolve_at(&engine.index, fid, 14, 30),
        Some(knav_resolve::ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
            if fqn == "androidx.compose.foundation.layout.BoxScope" && member_name.as_deref() == Some("align")
    ));

    // Semantic tokens emit `TOK_FUNCTION` + `MOD_EXTENSION` + `MOD_DEFAULT_LIBRARY` for both!
    let toks = collect_semantic_tokens(&engine.index, fid);
    for (line, col) in [(7, 21), (13, 29), (14, 29)] {
        let tok = toks
            .iter()
            .find(|t| t.span.start_line == line && t.span.start_col == col)
            .unwrap_or_else(|| panic!("missing semantic token at {line}:{col}"));
        assert_eq!(tok.token_type, TOK_FUNCTION);
        assert_ne!(tok.modifiers & MOD_EXTENSION, 0);
        assert_ne!(tok.modifiers & MOD_DEFAULT_LIBRARY, 0);
    }
}

/// #386: a binary `@Deprecated` member must surface as `MOD_DEPRECATED` (`List.min`).
#[test]
fn deprecated_binary_member_emits_deprecated_semantic_modifier() {
    use knav_resolve::semantic_tokens::*;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        kt.join("Deprecated.kt"),
        r#"package com.ex

fun f(xs: List<Int>) {
    xs.min()
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let list_idx = *engine
        .index
        .binary
        .by_fqn
        .get("kotlin.collections.List")
        .expect("builtin kotlin.collections.List");
    engine.index.binary.classes[list_idx as usize].members.push(
        knav_binary::BinaryMember::new(
            "min",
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
        .with_deprecated(true),
    );

    let p = std::fs::canonicalize(kt.join("Deprecated.kt")).unwrap();
    let fid = engine.index.file_id_for_path(&p).unwrap();
    assert!(matches!(
        knav_resolve::resolve_at(&engine.index, fid, 3, 7),
        Some(knav_resolve::ResolvedTarget::BinarySymbol { ref member_name, .. })
            if member_name.as_deref() == Some("min")
    ));

    let toks = collect_semantic_tokens(&engine.index, fid);
    let tok = toks
        .iter()
        .find(|t| t.span.start_line == 3 && t.span.start_col == 7)
        .unwrap_or_else(|| panic!("missing `min` token: {toks:?}"));
    assert_ne!(
        tok.modifiers & MOD_DEPRECATED,
        0,
        "List.min must carry MOD_DEPRECATED: {tok:?}"
    );
    assert_ne!(tok.modifiers & MOD_DEFAULT_LIBRARY, 0);
}

/// Corpus regressions:
/// 1. Nested `x.apply { a.b() }` / `foo.bar { a.b() }` must NEVER stack-overflow in `enclosing_binary_dispatch_scopes`.
/// 2. Static binary member imports (`import android.os.Build.VERSION.SDK_INT`) resolve via `resolve_fqn_target`.
/// 3. Kotlin compiler builtins (`ByteArray`, `Int.MAX_VALUE`, `arrayOf`, `let`, `apply`, `also`, `orEmpty`) resolve without external JARs.
#[test]
fn corpus_reentrancy_guard_static_binary_import_and_kotlin_builtins() {
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember};
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kt.join("Corpus.kt"),
        r#"package com.ex
import android.os.Build.VERSION.SDK_INT

class Holder {
    fun build(block: () -> Unit) {}
}
fun test(h: Holder, raw: ByteArray, s: String?) {
    val sdk = SDK_INT
    val mx = Int.MAX_VALUE
    val arr = arrayOf(1, 2)
    val clean = s.orEmpty()
    h.apply {
        h.build {
            unknownObj.unknownExt()
        }
    }
    raw.let { it }
    raw.also { it }
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    engine.index.binary.classes.push(BinaryClass {
        fqn: "android.os.Build.VERSION".to_string(),
        simple_name: "VERSION".to_string(),
        package: "android.os".to_string(),
        kind: BinaryClassKind::Class,
        super_fqn: None,
        interfaces: Vec::new(),
        members: vec![BinaryMember::new(
            "SDK_INT".to_string(),
            false,
            true,
            false,
            false,
            false,
            false,
            None,
            Vec::new(),
            Vec::new(),
            &[],
            "Int".to_string(),
        )],
        ctor_params: Vec::new(),
        type_params: Vec::new(),
        type_param_decls: Vec::new(),
        typealiases: Vec::new(),
        value_class_underlying: None,
        jar_id: knav_binary::BUILTIN_JAR_ID,
        is_deprecated: false,
    });
    let idx_last = engine.index.binary.classes.len() - 1;
    engine
        .index
        .binary
        .by_fqn
        .insert("android.os.Build.VERSION".to_string(), idx_last as u32);

    let fid = engine
        .index
        .file_id_for_path(&kt.join("Corpus.kt"))
        .unwrap();

    // 1. Nested `h.apply { h.build { unknownObj.unknownExt() } }` must NOT stack-overflow!
    let _ = knav_resolve::resolve_at(&engine.index, fid, 13, 25);

    // 2. Static binary member import `SDK_INT` resolves!
    assert!(matches!(
        knav_resolve::resolve_at(&engine.index, fid, 7, 15),
        Some(ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
            if fqn == "android.os.Build.VERSION" && member_name.as_deref() == Some("SDK_INT")
    ));

    // 3. Kotlin builtins (`ByteArray`, `MAX_VALUE`, `arrayOf`, `orEmpty`, `let`, `also`) resolve!
    assert!(matches!(
        knav_resolve::resolve_at(&engine.index, fid, 6, 26),
        Some(ResolvedTarget::BinarySymbol { ref fqn, .. }) if fqn == "kotlin.ByteArray"
    ));
    assert!(matches!(
        knav_resolve::resolve_at(&engine.index, fid, 8, 19),
        Some(ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
            if fqn == "kotlin.Int" && member_name.as_deref() == Some("MAX_VALUE")
    ));
    assert!(matches!(
        knav_resolve::resolve_at(&engine.index, fid, 9, 16),
        Some(ResolvedTarget::BinarySymbol { ref member_name, .. })
            if member_name.as_deref() == Some("arrayOf")
    ));
    assert!(matches!(
        knav_resolve::resolve_at(&engine.index, fid, 10, 20),
        Some(ResolvedTarget::BinarySymbol { ref member_name, .. })
            if member_name.as_deref() == Some("orEmpty")
    ));
    assert!(matches!(
        knav_resolve::resolve_at(&engine.index, fid, 16, 9),
        Some(ResolvedTarget::BinarySymbol { ref member_name, .. })
            if member_name.as_deref() == Some("let")
    ));
    assert!(matches!(
        knav_resolve::resolve_at(&engine.index, fid, 17, 9),
        Some(ResolvedTarget::BinarySymbol { ref member_name, .. })
            if member_name.as_deref() == Some("also")
    ));
}

/// R9-C1, H1, H5, H6, M1, M3, M4, M5:
/// - Cyclic destructuring `val (a) = Loop(); operator fun component1() = a` must NOT stack-overflow.
/// - `.apply`/`.also`/`.takeIf`/`Map.orEmpty()`/`Set.orEmpty()` preserve exact receiver types & generic args.
/// - Strict `findReferences`/`rename` resolve inside workspace trailing lambdas (`withItem { it.title }`).
/// - Nullable function-typed params (`(() -> Unit)?`, `((Int, String) -> Unit)?`) work in `function_arity`.
/// - `NamedArg` works on `object`/`companion object` `operator fun invoke` and chained `getGreeter()(greeting = ...)`.
/// - `Outer<Alpha>.Inner<Beta>` resolves `Inner`'s generic param `B` -> `Beta`; `suspend`/receiver/nullable fn types work.
/// - Java `new Request.Builder().url(url).build()` chains & `try (Response r = ...)` locals resolve cleanly.
/// - Binary `static_only` blocks invalid `import kotlin.String.length`, `String.length`, `Int.toLong()` while keeping `Int.MAX_VALUE`.
#[test]
fn r9_c1_h1_h5_h6_m1_m3_m4_m5_cyclic_destructure_builtins_lambdas_fn_types_java_and_static_only() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/demo");
    let jdir = root.join("app/src/main/java/demo");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&jdir).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kt.join("Main.kt"),
        r#"package demo
import kotlin.String.length

fun cyclicDestructure() {
    val (a) = Loop()
    class Loop {
        operator fun component1() = a
    }
    a.hashCode()
}

class User(val name: String)
class Box<V>(val value: V) { fun boxMethod(): Int = 42 }
fun testBuiltins(u: User, b: Box<User>, m: Map<String, User>?, s: Set<User>?) {
    val a1 = u.apply { }
    val n1 = a1.name
    val n2 = u.apply { }.name
    val a2 = u.also { }
    val n3 = a2.name
    val b1 = b.apply { }
    val bm = b1.boxMethod()
    val m1 = m.orEmpty()
    val mv = m1.values.first().name
    val s1 = s.orEmpty()
    val sv = s1.first().name
}

class Item(val title: String)
fun withItem(block: (Item) -> Unit) {}
fun withSuspendItem(block: suspend (Item) -> Unit) {}
fun testLambdas() {
    withItem { it.title }
    withItem { item -> item.title }
    withSuspendItem { it.title }
}

fun testNullableFn(onClick: (() -> Unit)?, onPair: ((Int, String) -> Unit)?) {
    if (onClick != null) { onClick() }
    if (onPair != null) { onPair(1, "a") }
}

object GreeterObj { operator fun invoke(greeting: String) = greeting }
class BuilderCls { companion object { operator fun invoke(label: String) = BuilderCls() } }
fun getGreeter(): GreeterObj = GreeterObj
fun testInvokeNamed() {
    GreeterObj(greeting = "hello")
    BuilderCls(label = "ok")
    getGreeter()(greeting = "hi")
}

class Alpha { fun onlyAlpha() = 1 }
class Beta { fun onlyBeta() = 2 }
class Outer<A> { inner class Inner<B>(val value: B) }
fun testNestedGeneric(x: Outer<Alpha>.Inner<Beta>) {
    val v = x.value
    v.onlyBeta()
}

fun testStaticOnly() {
    val bad1 = String.length
    val bad2 = Int.toLong()
    val good = Int.MAX_VALUE
}
"#,
    )
    .unwrap();
    std::fs::write(
        jdir.join("GetExample.java"),
        r#"package demo;
public class GetExample {
    public static class Request {
        public static class Builder {
            public Builder url(String u) { return this; }
            public Request build() { return new Request(); }
        }
    }
    public static class Response implements AutoCloseable {
        public String body() { return ""; }
        public void close() {}
    }
    public Response execute(Request r) { return new Response(); }
    public String run(String u) {
        Request req = new Request.Builder()
            .url(u)
            .build();
        try (Response resp = execute(req)) {
            return resp.body();
        }
    }
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fkt = engine.index.file_id_for_path(&kt.join("Main.kt")).unwrap();
    let fjava = engine
        .index
        .file_id_for_path(&jdir.join("GetExample.java"))
        .unwrap();

    // C1: Cyclic destructuring must NOT stack-overflow on hover or inlay hints!
    let _ = knav_resolve::hover_at(&engine.index, fkt, 8, 4);
    let _ = knav_resolve::inlay_hints(&engine.index, fkt, 0, 10);

    // H1: `.apply`, `.also`, `Box<User>.apply`, `Map.orEmpty()`, `Set.orEmpty()` preserve exact types!
    let name_refs = find_references(&engine.index, fkt, 11, 16, true);
    assert_eq!(
        name_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![11, 15, 16, 18, 22, 24],
        "expected User.name refs across apply/also/orEmpty: {name_refs:?}"
    );
    let bm_refs = find_references(&engine.index, fkt, 12, 34, true);
    assert_eq!(
        bm_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![12, 20]
    );

    // H5 + M3: Strict references/rename find `it.title` and `item.title` in regular & `suspend` workspace lambdas!
    let title_refs = find_references(&engine.index, fkt, 27, 16, true);
    assert_eq!(
        title_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![27, 31, 32, 33]
    );

    // H6: Nullable function-typed params `onClick()` and `onPair(1, "a")` unify in Strict references/rename!
    let click_refs = find_references(&engine.index, fkt, 36, 20, true);
    assert_eq!(
        click_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![36, 37, 37]
    );
    let pair_refs = find_references(&engine.index, fkt, 36, 44, true);
    assert_eq!(
        pair_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![36, 38, 38]
    );

    // M1: `NamedArg` through `object` invoke, `companion object` invoke, and `getGreeter()(greeting = ...)`!
    let greet_refs = find_references(&engine.index, fkt, 41, 41, true);
    assert_eq!(
        greet_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![41, 41, 45, 47]
    );
    let label_refs = find_references(&engine.index, fkt, 42, 59, true);
    assert_eq!(
        label_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![42, 46]
    );

    // M3: `Outer<Alpha>.Inner<Beta>` resolves `v.onlyBeta()` in Strict mode!
    let beta_refs = find_references(&engine.index, fkt, 51, 18, true);
    assert_eq!(
        beta_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![51, 55]
    );

    // M4: Java `new Request.Builder().url(u).build()` and `try (Response resp = ...)` resolve in Strict mode!
    let url_refs = find_references(&engine.index, fjava, 4, 28, true);
    assert_eq!(
        url_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![4, 15]
    );
    let build_refs = find_references(&engine.index, fjava, 5, 28, true);
    assert_eq!(
        build_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![5, 16]
    );
    let body_refs = find_references(&engine.index, fjava, 9, 23, true);
    assert_eq!(
        body_refs
            .iter()
            .map(|r| r.span.start_line)
            .collect::<Vec<_>>(),
        vec![9, 18]
    );

    // M5: `import kotlin.String.length`, `String.length`, `Int.toLong()` return None; `Int.MAX_VALUE` resolves!
    assert!(resolve_at(&engine.index, fkt, 1, 22).is_none());
    assert!(resolve_at(&engine.index, fkt, 59, 23).is_none());
    assert!(resolve_at(&engine.index, fkt, 60, 20).is_none());
    assert!(matches!(
        resolve_at(&engine.index, fkt, 61, 20),
        Some(ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
            if fqn == "kotlin.Int" && member_name.as_deref() == Some("MAX_VALUE")
    ));
}

/// R9-H2, H3, H4, H7: KMP `expect`/`actual` unification across source sets (classes, members, functions),
/// aliased-import overload rename guard, class-ctor vs factory-function `NamedArg` param collision guard,
/// and object member co-scoped with cross-package imported overload inside the object's file.
#[test]
fn r9_h2_h3_h4_h7_kmp_expect_actual_aliased_overload_factory_param_and_object_coimport() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let common_kt = root.join("app/src/commonMain/kotlin/demo");
    let jvm_kt = root.join("app/src/jvmMain/kotlin/demo");
    let p1_kt = root.join("app/src/main/kotlin/p1");
    let p2_kt = root.join("app/src/main/kotlin/p2");
    std::fs::create_dir_all(&common_kt).unwrap();
    std::fs::create_dir_all(&jvm_kt).unwrap();
    std::fs::create_dir_all(&p1_kt).unwrap();
    std::fs::create_dir_all(&p2_kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        common_kt.join("Platform.kt"),
        r#"package demo
expect class Platform() {
    val label: String
    fun greet(who: String): String
}
expect fun platformId(): String
"#,
    )
    .unwrap();
    std::fs::write(
        jvm_kt.join("PlatformJvm.kt"),
        r#"package demo
actual class Platform actual constructor() {
    actual val label: String = "jvm"
    actual fun greet(who: String): String = "hi $who"
}
actual fun platformId(): String = "jvm-id"
"#,
    )
    .unwrap();
    std::fs::write(
        common_kt.join("UsePlatform.kt"),
        r#"package demo
fun usePlatform(): String {
    val p = Platform()
    return p.label + p.greet("Ada") + platformId()
}
"#,
    )
    .unwrap();

    std::fs::write(
        p1_kt.join("Guards.kt"),
        r#"package p1
import p2.process

fun foo(a: Int): Int = a
fun foo(a: Int, b: Int): Int = a + b

class Person(val name: Int)
fun Person(name: String): Person = Person(name.length)
fun usePerson() {
    val p = Person(name = "Ada")
}

object Worker {
    fun process(x: Int): Int = x
    fun run() {
        process(1)
        process("hi")
    }
}
"#,
    )
    .unwrap();
    std::fs::write(
        p2_kt.join("Other.kt"),
        r#"package p2
import p1.foo as myFoo

fun useAlias(): Int = myFoo(1) + myFoo(1, 2)
fun process(s: String): Int = s.length
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fcommon = engine
        .index
        .file_id_for_path(&common_kt.join("Platform.kt"))
        .unwrap();
    let fjvm = engine
        .index
        .file_id_for_path(&jvm_kt.join("PlatformJvm.kt"))
        .unwrap();
    let fp1 = engine
        .index
        .file_id_for_path(&p1_kt.join("Guards.kt"))
        .unwrap();

    // H2: KMP `expect`/`actual` class, property, method, and top-level function ALL unify across source sets!
    let plat_edits = plan_rename(&engine.index, fcommon, 1, 14, "HostPlatform").unwrap();
    assert_eq!(
        plat_edits.len(),
        3,
        "expect + actual + call site: {plat_edits:?}"
    );
    let label_edits = plan_rename(&engine.index, fcommon, 2, 9, "title").unwrap();
    assert_eq!(
        label_edits.len(),
        3,
        "expect + actual + access: {label_edits:?}"
    );
    let greet_edits = plan_rename(&engine.index, fcommon, 3, 9, "hello").unwrap();
    assert_eq!(
        greet_edits.len(),
        3,
        "expect + actual + call: {greet_edits:?}"
    );
    let pid_refs = find_references(&engine.index, fjvm, 5, 13, true);
    assert_eq!(pid_refs.len(), 3, "expect + actual + call: {pid_refs:?}");
    let pid_edits = plan_rename(&engine.index, fcommon, 5, 13, "hostId").unwrap();
    assert_eq!(pid_edits.len(), 3, "expect + actual + call: {pid_edits:?}");

    // H3: Aliased import `import p1.foo as myFoo` blocks partial rename of `fun foo(a: Int)`!
    assert!(plan_rename(&engine.index, fp1, 3, 5, "bar").is_err());

    // H4: Class primary-ctor `val name` AND factory `fun Person(name: String)` BOTH reject ambiguous `NamedArg` rename!
    assert!(plan_rename(&engine.index, fp1, 6, 18, "id").is_err());
    assert!(plan_rename(&engine.index, fp1, 7, 13, "fullName").is_err());

    // H7: `Worker.process(Int)` inside file with `import p2.process` rejects rename!
    assert!(plan_rename(&engine.index, fp1, 13, 9, "handle").is_err());
}

/// R9-M2: `enclosing_binary_dispatch_scopes` checks workspace functions BEFORE hardcoded Compose names,
/// uses cursor `byte` span for local receivers (`boxHost.scoped { ... }`) in Strict mode,
/// and supports nullable `(RowScope.() -> Unit)?` wrappers!
#[test]
fn r9_m2_enclosing_binary_dispatch_scopes_workspace_precedence_and_nullable_wrapper() {
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember};
    use knav_resolve::semantic_tokens::*;
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ui");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        kt.join("Scopes.kt"),
        r#"package com.ui
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.RowScope
import androidx.compose.ui.Modifier

private fun Row(content: BoxScope.() -> Unit) {}
private fun NullableRowWrapper(content: (RowScope.() -> Unit)?) {}
private class BoxHost { fun scoped(content: BoxScope.() -> Unit) {} }
private class RowHost { fun scoped(content: RowScope.() -> Unit) {} }

fun probe() {
    Row { val a1 = Modifier.align() }
    NullableRowWrapper { val a3 = Modifier.weight(1f) }
    val boxHost = BoxHost()
    boxHost.scoped { val a4 = Modifier.align() }
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    engine.index.binary.classes.extend([
        BinaryClass {
            fqn: "androidx.compose.ui.Modifier".to_string(),
            simple_name: "Modifier".to_string(),
            package: "androidx.compose.ui".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "androidx.compose.foundation.layout.RowScope".to_string(),
            simple_name: "RowScope".to_string(),
            package: "androidx.compose.foundation.layout".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![
                BinaryMember::new(
                    "weight".to_string(),
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    Some("androidx.compose.ui.Modifier".to_string()),
                    vec!["Float".to_string()],
                    Vec::new(),
                    &[],
                    "androidx.compose.ui.Modifier".to_string(),
                ),
                BinaryMember::new(
                    "align".to_string(),
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    Some("androidx.compose.ui.Modifier".to_string()),
                    Vec::new(),
                    Vec::new(),
                    &[],
                    "androidx.compose.ui.Modifier".to_string(),
                ),
            ],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "androidx.compose.foundation.layout.BoxScope".to_string(),
            simple_name: "BoxScope".to_string(),
            package: "androidx.compose.foundation.layout".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "align".to_string(),
                true,
                false,
                false,
                false,
                false,
                false,
                Some("androidx.compose.ui.Modifier".to_string()),
                Vec::new(),
                Vec::new(),
                &[],
                "androidx.compose.ui.Modifier".to_string(),
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
    ]);
    for (ci, cls) in engine.index.binary.classes.iter().enumerate() {
        engine
            .index
            .binary
            .by_fqn
            .entry(cls.fqn.clone())
            .or_insert(ci as u32);
        engine
            .index
            .binary
            .by_simple_name
            .entry(cls.simple_name.clone())
            .or_default()
            .push(ci as u32);
    }

    let fid = engine
        .index
        .file_id_for_path(&kt.join("Scopes.kt"))
        .unwrap();

    // Workspace `private fun Row(content: BoxScope.() -> Unit)` beats hardcoded Compose `Row` -> `BoxScope.align`!
    assert!(matches!(
        resolve_at(&engine.index, fid, 11, 29),
        Some(ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
            if fqn == "androidx.compose.foundation.layout.BoxScope" && member_name.as_deref() == Some("align")
    ));
    // Nullable `(RowScope.() -> Unit)?` resolves `RowScope.weight`!
    assert!(matches!(
        resolve_at(&engine.index, fid, 12, 44),
        Some(ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
            if fqn == "androidx.compose.foundation.layout.RowScope" && member_name.as_deref() == Some("weight")
    ));
    // Local receiver `boxHost.scoped { ... }` resolves `BoxScope.align` in Strict mode & emits semantic tokens!
    assert!(matches!(
        resolve_at_with_mode(&engine.index, fid, 14, 40, ResolveMode::Strict),
        Some(ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
            if fqn == "androidx.compose.foundation.layout.BoxScope" && member_name.as_deref() == Some("align")
    ));
    let toks = collect_semantic_tokens(&engine.index, fid);
    for (line, col) in [(11, 28), (12, 43), (14, 39)] {
        assert!(
            toks.iter()
                .any(|t| t.span.start_line == line && t.span.start_col == col),
            "missing semantic token at {line}:{col}"
        );
    }
}

/// Comprehensive end-to-end LSP `textDocument/completion` test covering:
/// dot/member + supertype + smart-cast + Compose scope extensions (`Row { Modifier. }`),
/// workspace extensions with auto-import `additionalTextEdits`, Android `R.*` & `R.string.*`,
/// Kotlin named-argument completion (skipping already-used args), `@Annotation` completion,
/// `import` completion, unqualified auto-import completion, and comment/string suppression.
#[test]
fn lsp_autocomplete_dot_extensions_compose_resources_named_args_annotations_imports_and_auto_import()
 {
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember};
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt_main = root.join("app/src/main/kotlin/com/app");
    let kt_other = root.join("app/src/main/kotlin/com/other");
    let res_vals = root.join("app/src/main/res/values");
    std::fs::create_dir_all(&kt_main).unwrap();
    std::fs::create_dir_all(&kt_other).unwrap();
    std::fs::create_dir_all(&res_vals).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.app" }"#,
    )
    .unwrap();
    std::fs::write(
        res_vals.join("strings.xml"),
        r#"<resources><string name="app_title">Knav App</string></resources>"#,
    )
    .unwrap();
    std::fs::write(
        kt_other.join("Extra.kt"),
        r#"package com.other
class SpecialRepository { fun loadAll(): Int = 1 }
fun com.app.User.prettyLabel(): String = ""
"#,
    )
    .unwrap();
    let screen_path = kt_main.join("Screen.kt");
    let screen_src = r#"package com.app
import androidx.compose.foundation.layout.Row
import androidx.compose.ui.Modifier

open class BaseEntity { fun entityId(): Long = 0 }
data class User(val displayName: String, val age: Int = 18) : BaseEntity()
sealed interface UiState
class Loaded(val itemsCount: Int) : UiState

fun renderCard(title: String, isSyncing: Boolean = false) {}

fun demo(user: User, state: UiState) {
    val a = user.
    val b = user.pretty
    if (state is Loaded) {
        val c = state.
    }
    Row {
        val m = Modifier.
    }
    val r1 = R.
    val r2 = R.string.
    renderCard(title = "hi", isS)
    val repo = SpecialRep
    // user.
    val s = "user."
    val tpl = "$us"
}
@Comp
import com.other.Spec
"#;
    std::fs::write(&screen_path, screen_src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    // Verify capability advertisement
    let caps = LspEngine::server_capabilities_json();
    assert!(caps.get("completionProvider").is_some());

    // Inject synthetic Compose Modifier + RowScope so `Row { Modifier.<cursor> }` suggests `weight`!
    engine.index.binary.classes.extend([
        BinaryClass {
            fqn: "androidx.compose.ui.Modifier".to_string(),
            simple_name: "Modifier".to_string(),
            package: "androidx.compose.ui".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "androidx.compose.foundation.layout.RowScope".to_string(),
            simple_name: "RowScope".to_string(),
            package: "androidx.compose.foundation.layout".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "weight".to_string(),
                true,
                false,
                false,
                false,
                false,
                false,
                Some("androidx.compose.ui.Modifier".to_string()),
                vec!["Float".to_string()],
                Vec::new(),
                &[],
                "androidx.compose.ui.Modifier".to_string(),
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
    ]);
    engine.index.binary.rebuild_maps();

    let uri = path_to_uri(&screen_path).unwrap();
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "kotlin".to_string(),
            version: 1,
            text: screen_src.to_string(),
        },
    });

    let complete_at_pos = |eng: &mut LspEngine, line: u32, col: u32| -> Vec<CompletionItem> {
        let req = Request {
            id: RequestId::from(1),
            method: "textDocument/completion".to_string(),
            params: serde_json::to_value(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, col),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .unwrap(),
        };
        let resp = dispatch_request(eng, req);
        let val = resp.response_result.expect("completion ok");
        let list: CompletionList = serde_json::from_value(val).unwrap();
        list.items
    };

    // 1. `user.` -> own properties, inherited `entityId`, data class `copy`!
    let user_items = complete_at_pos(&mut engine, 12, 17);
    let user_labels: Vec<&str> = user_items.iter().map(|i| i.label.as_str()).collect();
    assert!(
        user_labels.contains(&"displayName"),
        "missing displayName: {user_labels:?}"
    );
    assert!(
        user_labels.contains(&"entityId"),
        "missing inherited entityId: {user_labels:?}"
    );
    assert!(
        user_labels.contains(&"copy"),
        "missing data class copy: {user_labels:?}"
    );

    // 2. `user.pretty` -> unimported cross-package extension `prettyLabel` WITH auto-import edit!
    let ext_items = complete_at_pos(&mut engine, 13, 23);
    let pretty = ext_items
        .iter()
        .find(|i| i.label == "prettyLabel")
        .expect("missing prettyLabel extension");
    let edits = pretty
        .additional_text_edits
        .as_ref()
        .expect("missing auto-import");
    assert!(edits[0].new_text.contains("import com.other.prettyLabel"));

    // 3. Smart-casted `state.` inside `if (state is Loaded)` -> `itemsCount`!
    let sc_items = complete_at_pos(&mut engine, 15, 22);
    assert!(sc_items.iter().any(|i| i.label == "itemsCount"));

    // 4. Compose scope `Row { Modifier. }` -> `weight`!
    let mod_items = complete_at_pos(&mut engine, 18, 25);
    assert!(
        mod_items.iter().any(|i| i.label == "weight"),
        "expected RowScope.weight in {:?}",
        mod_items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 5. Android `R.` -> `string`, `drawable`, ... AND `R.string.` -> `app_title` with preview!
    let r_kinds = complete_at_pos(&mut engine, 20, 15);
    assert!(r_kinds.iter().any(|i| i.label == "string"));
    let r_strs = complete_at_pos(&mut engine, 21, 22);
    let app_title = r_strs
        .iter()
        .find(|i| i.label == "app_title")
        .expect("missing app_title");
    assert_eq!(app_title.detail.as_deref(), Some("Knav App"));

    // 6. Named arg `renderCard(title = "hi", isS)` -> suggests `isSyncing =` (NOT already-used `title`)!
    let na_items = complete_at_pos(&mut engine, 22, 32);
    assert!(na_items.iter().any(|i| i.label == "isSyncing ="));
    assert!(!na_items.iter().any(|i| i.label == "title ="));

    // 7. Unqualified auto-import `SpecialRep` -> `SpecialRepository` with `import com.other.SpecialRepository`!
    let auto_items = complete_at_pos(&mut engine, 23, 25);
    let spec_repo = auto_items
        .iter()
        .find(|i| i.label == "SpecialRepository")
        .expect("missing SpecialRepository");
    let repo_edits = spec_repo
        .additional_text_edits
        .as_ref()
        .expect("missing auto-import");
    assert!(
        repo_edits[0]
            .new_text
            .contains("import com.other.SpecialRepository")
    );

    // 8. Comment & plain string suppressed; Kotlin `$us` template allowed!
    assert!(complete_at_pos(&mut engine, 24, 12).is_empty());
    assert!(complete_at_pos(&mut engine, 25, 18).is_empty());
    let tpl_items = complete_at_pos(&mut engine, 26, 18);
    assert!(tpl_items.iter().any(|i| i.label == "user"));

    // 9. `@Comp` -> `Composable` with auto-import!
    let ann_items = complete_at_pos(&mut engine, 28, 5);
    let comp_ann = ann_items
        .iter()
        .find(|i| i.label == "Composable")
        .expect("missing Composable");
    assert!(
        comp_ann.additional_text_edits.as_ref().unwrap()[0]
            .new_text
            .contains("import androidx.compose.runtime.Composable")
    );

    // 10. `import com.other.Spec` -> `SpecialRepository` (with NO duplicate auto-import)!
    let imp_items = complete_at_pos(&mut engine, 29, 21);
    let imp_spec = imp_items
        .iter()
        .find(|i| i.label == "SpecialRepository")
        .expect("missing import completion");
    assert!(imp_spec.additional_text_edits.is_none());
}

#[test]
fn r10_fuzzy_camelcase_import_ranking_cast_and_chained_generic_completion() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("settings.gradle.kts"),
        "rootProject.name = \"r10\"\ninclude(\":app\")\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/com/pkg")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        root.join("app/src/main/kotlin/com/pkg/Models.kt"),
        r#"package com.pkg

class NiaIconToggleButton {
    val contentPadding: Int = 8
}

sealed interface FeedState {
    data object Loading : FeedState
    data class Success(val totalItems: Int) : FeedState
}

class Holder(val users: List<NiaIconToggleButton>)
"#,
    )
    .unwrap();
    // A root-level class whose name starts with `com` to verify package `com` ranks above it in `import com`!
    std::fs::write(
        root.join("app/src/main/kotlin/CompilerPluginRoot.kt"),
        "class CompilerPluginRoot\n",
    )
    .unwrap();
    let screen_path = root.join("app/src/main/kotlin/com/app/Screen.kt");
    std::fs::write(
        &screen_path,
        r#"package com.app
import com.pkg.FeedState
import com.pkg.Holder
import com.pkg.NiaIconToggleButton

fun demo(holder: Holder, state: FeedState, btn: NiaIconToggleButton) {
    val a = NiaBtn
    val b = btn.pad
    val c = (state as FeedState.Success).tot
    val d = state.
    val e = FeedState.
    val f = holder.users.first().con
    holder.users.forEach { it.con }
}
import com
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let screen_uri = path_to_uri(&screen_path).unwrap();
    let complete_at_pos = |eng: &mut LspEngine, line: u32, ch: u32| -> Vec<CompletionItem> {
        let resp = eng
            .handle_completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: screen_uri.clone(),
                    },
                    position: Position::new(line, ch),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .expect("expected completion list");
        match resp {
            CompletionResponse::List(l) => l.items,
            CompletionResponse::Array(a) => a,
        }
    };

    // 1. CamelCase query `NiaBtn` matches `NiaIconToggleButton`
    let camel = complete_at_pos(&mut engine, 6, 18);
    assert!(
        camel.iter().any(|i| i.label == "NiaIconToggleButton"),
        "expected camelCase NiaBtn -> NiaIconToggleButton, got {:?}",
        camel.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 2. Word-boundary query `btn.pad` matches `contentPadding`
    let boundary = complete_at_pos(&mut engine, 7, 19);
    assert!(
        boundary.iter().any(|i| i.label == "contentPadding"),
        "expected btn.pad -> contentPadding, got {:?}",
        boundary.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 3. Parenthesized cast `(state as FeedState.Success).tot` -> `totalItems`
    let cast = complete_at_pos(&mut engine, 8, 44);
    assert!(
        cast.iter().any(|i| i.label == "totalItems"),
        "expected cast completion totalItems, got {:?}",
        cast.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 4. Instance `state.` excludes nested non-inner `Loading`/`Success`, while type `FeedState.` includes them!
    let inst = complete_at_pos(&mut engine, 9, 18);
    assert!(
        !inst
            .iter()
            .any(|i| i.label == "Loading" || i.label == "Success")
    );
    let typ = complete_at_pos(&mut engine, 10, 22);
    assert!(typ.iter().any(|i| i.label == "Loading"));
    assert!(typ.iter().any(|i| i.label == "Success"));

    // 5. Chained generic `holder.users.first().con` -> `contentPadding`
    let chain = complete_at_pos(&mut engine, 11, 36);
    assert!(
        chain.iter().any(|i| i.label == "contentPadding"),
        "expected holder.users.first().con -> contentPadding, got {:?}",
        chain.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 6. Trailing lambda `it.con` -> `contentPadding`
    let it_items = complete_at_pos(&mut engine, 12, 33);
    assert!(
        it_items.iter().any(|i| i.label == "contentPadding"),
        "expected it.con -> contentPadding, got {:?}",
        it_items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 7. `import com` ranks package `com` ABOVE root class `CompilerPluginRoot`
    let imp = complete_at_pos(&mut engine, 14, 10);
    assert_eq!(
        imp.first().map(|i| i.label.as_str()),
        Some("com"),
        "expected package `com` first in {:?}",
        imp.iter().map(|i| &i.label).collect::<Vec<_>>()
    );
}

#[test]
fn r11_binary_metadata_named_args_annotations_ctors_and_hover() {
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember, BinaryParam};

    let dir = tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("settings.gradle.kts"),
        "rootProject.name = \"r11\"\ninclude(\":app\")\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let screen_path = root.join("app/src/main/kotlin/com/app/Screen.kt");
    std::fs::write(
        &screen_path,
        r#"package com.app
import androidx.compose.foundation.layout.padding
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.DpOffset
import org.robolectric.annotation.Config

@Config(app)
fun demo() {
    val m = Modifier.padding(hor)
    val o = DpOffset(xOff)
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    engine.index.binary.classes.extend([
        BinaryClass {
            fqn: "androidx.compose.ui.Modifier".to_string(),
            simple_name: "Modifier".to_string(),
            package: "androidx.compose.ui".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "androidx.compose.foundation.layout.PaddingKt".to_string(),
            simple_name: "PaddingKt".to_string(),
            package: "androidx.compose.foundation.layout".to_string(),
            kind: BinaryClassKind::FileFacade,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "padding",
                true,
                true,
                false,
                false,
                false,
                false,
                Some("androidx.compose.ui.Modifier".to_string()),
                vec![
                    "androidx.compose.ui.unit.Dp".to_string(),
                    "androidx.compose.ui.unit.Dp".to_string(),
                ],
                vec!["horizontal".to_string(), "vertical".to_string()],
                &[true, true],
                "androidx.compose.ui.Modifier",
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "androidx.compose.ui.unit.DpOffset".to_string(),
            simple_name: "DpOffset".to_string(),
            package: "androidx.compose.ui.unit".to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: vec![vec![
                BinaryParam {
                    name: "xOffset".to_string(),
                    ty: "androidx.compose.ui.unit.Dp".to_string(),
                    has_default: false,
                    is_vararg: false,
                },
                BinaryParam {
                    name: "yOffset".to_string(),
                    ty: "androidx.compose.ui.unit.Dp".to_string(),
                    has_default: false,
                    is_vararg: false,
                },
            ]],
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "org.robolectric.annotation.Config".to_string(),
            simple_name: "Config".to_string(),
            package: "org.robolectric.annotation".to_string(),
            kind: BinaryClassKind::Annotation,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "application".to_string(),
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
                "java.lang.Class".to_string(),
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
    ]);
    engine.index.binary.rebuild_maps();

    let uri = path_to_uri(&screen_path).unwrap();
    let complete_at_pos = |eng: &mut LspEngine, line: u32, ch: u32| -> Vec<CompletionItem> {
        let resp = eng
            .handle_completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, ch),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .expect("expected completion");
        match resp {
            CompletionResponse::List(l) => l.items,
            CompletionResponse::Array(a) => a,
        }
    };

    // 1. Java `@interface` annotation attribute: `@Config(app)` -> `application =`
    let ann_args = complete_at_pos(&mut engine, 6, 11);
    assert!(
        ann_args.iter().any(|i| i.label == "application ="),
        "expected @Config(application =), got {:?}",
        ann_args.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 2. Binary Compose extension named arg: `Modifier.padding(hor)` -> `horizontal =` with `Dp = ...`
    let pad_args = complete_at_pos(&mut engine, 8, 32);
    let hor = pad_args
        .iter()
        .find(|i| i.label == "horizontal =")
        .expect("expected horizontal = on Modifier.padding");
    assert_eq!(hor.detail.as_deref(), Some("horizontal: Dp = ..."));

    // 3. Binary Kotlin constructor named arg: `DpOffset(xOff)` -> `xOffset =`
    let ctor_args = complete_at_pos(&mut engine, 9, 25);
    assert!(
        ctor_args.iter().any(|i| i.label == "xOffset ="),
        "expected xOffset = on DpOffset, got {:?}",
        ctor_args.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 4. Hover on `Modifier.padding` displays Kotlin `@Metadata` param names + short `Dp` types!
    let hov = engine
        .handle_hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(8, 22),
            },
            work_done_progress_params: Default::default(),
        })
        .expect("expected hover");
    let HoverContents::Markup(m) = hov.contents else {
        panic!("expected markdown hover");
    };
    assert!(
        m.value.contains("horizontal: Dp = ..., vertical: Dp = ..."),
        "expected Kotlin @Metadata signature in hover, got: {}",
        m.value
    );
}

#[test]
fn r12_signature_help_trailing_lambda_and_override_snippets() {
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember};

    let dir = tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("settings.gradle.kts"),
        "rootProject.name = \"r12\"\ninclude(\":app\")\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    let src_path = root.join("app/src/main/kotlin/com/app/Demo.kt");
    std::fs::write(
        &src_path,
        r#"package com.app
import androidx.compose.foundation.layout.padding
import androidx.compose.ui.Modifier

fun render(title: String, count: Int = 0, content: () -> Unit) {}
fun render(title: String) {}
fun BoxWrap(modifier: Modifier = Modifier, content: () -> Unit) {}

interface Repo {
    val tag: String
    suspend fun fetch(id: Int): String
    fun clear()
}

class RepoImpl : Repo {
    override fun clear() {}
    override 
}

class RepoImpl2 : Repo {
    override fun fe
}

fun demo(items: List<String>) {
    render("hi", 5)
    render(content = {})
    Modifier.padding(vertical = )
    val b = BoxW
    items.ma
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    engine.set_client_capabilities(snippet_completion_capabilities());

    // 1. Verify signatureHelpProvider capability
    let caps = LspEngine::server_capabilities_json();
    assert!(caps.get("signatureHelpProvider").is_some());

    // Inject binary Compose Modifier + PaddingKt
    engine.index.binary.classes.extend([
        BinaryClass {
            fqn: "androidx.compose.ui.Modifier".to_string(),
            simple_name: "Modifier".to_string(),
            package: "androidx.compose.ui".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "androidx.compose.foundation.layout.PaddingKt".to_string(),
            simple_name: "PaddingKt".to_string(),
            package: "androidx.compose.foundation.layout".to_string(),
            kind: BinaryClassKind::FileFacade,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "padding",
                true,
                true,
                false,
                false,
                false,
                false,
                Some("androidx.compose.ui.Modifier".to_string()),
                vec![
                    "androidx.compose.ui.unit.Dp".to_string(),
                    "androidx.compose.ui.unit.Dp".to_string(),
                ],
                vec!["horizontal".to_string(), "vertical".to_string()],
                &[true, true],
                "androidx.compose.ui.Modifier",
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "androidx.compose.ui.draw.ClipKt".to_string(),
            simple_name: "ClipKt".to_string(),
            package: "androidx.compose.ui.draw".to_string(),
            kind: BinaryClassKind::FileFacade,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "clipToBounds".to_string(),
                true,
                true,
                false,
                false,
                false,
                false,
                Some("androidx.compose.ui.Modifier".to_string()),
                Vec::new(),
                Vec::new(),
                &[],
                "androidx.compose.ui.Modifier".to_string(),
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
    ]);
    engine.index.binary.rebuild_maps();

    let uri = path_to_uri(&src_path).unwrap();

    // 2. Signature help on positional arg #1 (`render("hi", 5)` cursor at `5`) -> selects 3-param overload, active_parameter = 1!
    let sh_pos = engine
        .handle_signature_help(SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(24, 17),
            },
            work_done_progress_params: Default::default(),
            context: None,
        })
        .expect("expected positional signature help");
    assert_eq!(sh_pos.signatures.len(), 2);
    assert_eq!(sh_pos.active_signature, Some(1));
    assert_eq!(sh_pos.active_parameter, Some(1));

    // 3. Signature help on out-of-order named arg (`render(content = {})` cursor right after `= `) -> active_parameter = 2!
    let sh_named = engine
        .handle_signature_help(SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(25, 21),
            },
            work_done_progress_params: Default::default(),
            context: None,
        })
        .expect("expected named signature help");
    assert_eq!(sh_named.active_signature, Some(1));
    assert_eq!(sh_named.active_parameter, Some(2));

    // 4. Signature help on binary Compose `Modifier.padding(vertical = )` -> active_parameter = 1 (`vertical: Dp = ...`)!
    let sh_bin = engine
        .handle_signature_help(SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(26, 32),
            },
            work_done_progress_params: Default::default(),
            context: None,
        })
        .expect("expected binary signature help");
    assert_eq!(sh_bin.active_parameter, Some(1));
    assert!(sh_bin.signatures[0].label.contains("vertical: Dp = ..."));

    // 5. Smart trailing-lambda snippets: `BoxW` -> `BoxWrap { $0 }` and `items.ma` -> `map { $0 }`
    let comp = |eng: &mut LspEngine, line: u32, ch: u32| -> Vec<CompletionItem> {
        match eng
            .handle_completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, ch),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .unwrap()
        {
            CompletionResponse::List(l) => l.items,
            CompletionResponse::Array(a) => a,
        }
    };
    let box_items = comp(&mut engine, 27, 16);
    let box_cand = box_items
        .iter()
        .find(|i| i.label == "BoxWrap")
        .expect("missing BoxWrap");
    assert_eq!(box_cand.insert_text.as_deref(), Some("BoxWrap { $0 }"));
    assert_eq!(box_cand.insert_text_format, Some(InsertTextFormat::SNIPPET));

    let map_items = comp(&mut engine, 28, 12);
    let map_cand = map_items
        .iter()
        .find(|i| i.label == "map")
        .expect("missing map");
    assert_eq!(map_cand.insert_text.as_deref(), Some("map { $0 }"));

    // 6. `override ` inside `RepoImpl` offers unimplemented `fetch` & `tag`, skipping already-overridden `clear`!
    let ovr_any = comp(&mut engine, 16, 13);
    assert!(!ovr_any.iter().any(|i| i.label == "clear"));
    let fetch_any = ovr_any
        .iter()
        .find(|i| i.label == "fetch")
        .expect("missing fetch override");
    assert!(
        fetch_any
            .insert_text
            .as_deref()
            .unwrap_or("")
            .starts_with("suspend fun fetch(id: Int): String {"),
        "unexpected override stub: {:?}",
        fetch_any.insert_text
    );
    let tag_any = ovr_any
        .iter()
        .find(|i| i.label == "tag")
        .expect("missing tag override");
    assert_eq!(tag_any.insert_text.as_deref(), Some("val tag: String = $0"));

    // 7. `override fun fe` inside `RepoImpl2` inserts `fetch(id: Int): String { ... }` without duplicating `fun`!
    let ovr_fun = comp(&mut engine, 20, 19);
    let fetch_fun = ovr_fun
        .iter()
        .find(|i| i.label == "fetch")
        .expect("missing fetch in override fun");
    assert!(
        fetch_fun
            .insert_text
            .as_deref()
            .unwrap_or("")
            .contains("fetch(id: Int): String {"),
        "unexpected override fun stub: {:?}",
        fetch_fun.insert_text
    );
    assert!(
        !fetch_fun
            .insert_text
            .as_deref()
            .unwrap_or("")
            .contains("fun fetch")
    );
}

#[test]
fn r13_type_position_filtering_and_expected_type_completion() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("settings.gradle.kts"),
        "rootProject.name = \"r13\"\ninclude(\":app\")\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    let src_path = root.join("app/src/main/kotlin/com/app/Expected.kt");
    std::fs::write(
        &src_path,
        r#"package com.app

enum class ThemeMode { DARK, LIGHT }

sealed interface FeedState {
    data object Loading : FeedState
    data class Success(val count: Int) : FeedState
}

fun initFoo() {}
fun applyTheme(mode: ThemeMode, animated: Boolean = true) {}

fun load(state: FeedState, alphaOther: String, zetaMode: ThemeMode): FeedState {
    val input = 42
    val status = "ok"
    val n: In
    val xs: List<St>
    if (state is Load) {}
    val m: ThemeMode = DA
    applyTheme(mode = LI)
    val chosen: ThemeMode = 
    return Load
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&src_path).unwrap();

    let comp = |eng: &mut LspEngine, line: u32, ch: u32| -> Vec<CompletionItem> {
        match eng
            .handle_completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, ch),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .unwrap()
        {
            CompletionResponse::List(l) => l.items,
            CompletionResponse::Array(a) => a,
        }
    };

    // 1. Type annotation `val n: In` -> `Int`, excludes local `input` & function `initFoo`!
    let ty_int = comp(&mut engine, 15, 13);
    assert!(ty_int.iter().any(|i| i.label == "Int"));
    assert!(
        !ty_int
            .iter()
            .any(|i| i.label == "input" || i.label == "initFoo")
    );

    // 2. Generic type arg `val xs: List<St>` -> `String`, excludes local `status`!
    let ty_str = comp(&mut engine, 16, 19);
    assert!(ty_str.iter().any(|i| i.label == "String"));
    assert!(!ty_str.iter().any(|i| i.label == "status"));

    // 3. `if (state is Load)` -> surfaces `FeedState.Loading` at priority 0!
    let is_items = comp(&mut engine, 17, 21);
    assert!(
        is_items.iter().any(|i| i.label == "FeedState.Loading"),
        "expected FeedState.Loading in {:?}",
        is_items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 4. Typed initializer `val m: ThemeMode = DA` -> surfaces `ThemeMode.DARK`!
    let init_enum = comp(&mut engine, 18, 25);
    assert!(
        init_enum.iter().any(|i| i.label == "ThemeMode.DARK"),
        "expected ThemeMode.DARK in {:?}",
        init_enum.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 5. Named arg value `applyTheme(mode = LI)` -> surfaces `ThemeMode.LIGHT`!
    let arg_enum = comp(&mut engine, 19, 24);
    assert!(
        arg_enum.iter().any(|i| i.label == "ThemeMode.LIGHT"),
        "expected ThemeMode.LIGHT in {:?}",
        arg_enum.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 6. Expected-type local boosting: `val chosen: ThemeMode = ` ranks `zetaMode` (ThemeMode) BEFORE `alphaOther` (String)!
    let boosted = comp(&mut engine, 20, 28);
    let zeta_pos = boosted
        .iter()
        .position(|i| i.label == "zetaMode")
        .expect("missing zetaMode");
    let alpha_pos = boosted
        .iter()
        .position(|i| i.label == "alphaOther")
        .expect("missing alphaOther");
    assert!(
        zeta_pos < alpha_pos,
        "expected ThemeMode local `zetaMode` (pos {zeta_pos}) to rank ahead of String local `alphaOther` (pos {alpha_pos})"
    );

    // 7. `return Load` inside `fun load(...): FeedState` -> surfaces `FeedState.Loading`!
    let ret_items = comp(&mut engine, 21, 15);
    assert!(
        ret_items.iter().any(|i| i.label == "FeedState.Loading"),
        "expected FeedState.Loading on return, got {:?}",
        ret_items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );
}

#[test]
fn r14_code_actions_auto_import_implement_members_and_param_inlay_hints() {
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember};

    let dir = tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("settings.gradle.kts"),
        "rootProject.name = \"r14\"\ninclude(\":app\")\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/com/other")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    std::fs::write(
        root.join("app/src/main/kotlin/com/other/SpecialRepo.kt"),
        "package com.other\nclass SpecialRepo\n",
    )
    .unwrap();

    let src_path = root.join("app/src/main/kotlin/com/app/Main.kt");
    std::fs::write(
        &src_path,
        r#"package com.app
import androidx.compose.foundation.layout.padding
import androidx.compose.ui.Modifier

interface DataStore {
    val tag: String
    suspend fun fetch(id: Int): String
    fun clear()
}

class StoreImpl : DataStore {
    override fun clear() {}
}

fun render(title: String, count: Int) {}

fun demo(title: String) {
    val r: SpecialRepo? = null
    val m = Modifier.padding(16, 8)
    val m2 = Modifier.clipToBounds()
    render("hello", 42)
    render(title, count = 99)
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    engine.set_client_capabilities(literal_code_action_capabilities());

    // 1. Verify codeActionProvider capability advertises quickfix AND organize-imports (#209).
    let caps = LspEngine::server_capabilities_json();
    let code_action_caps = caps
        .get("codeActionProvider")
        .unwrap_or_else(|| panic!("codeActionProvider missing: {caps:?}"));
    let kinds = code_action_caps["codeActionKinds"]
        .as_array()
        .unwrap_or_else(|| panic!("codeActionKinds missing: {code_action_caps:?}"));
    for expected in ["quickfix", "source.organizeImports"] {
        assert!(
            kinds.iter().any(|k| k == expected),
            "missing code action kind {expected}: {kinds:?}"
        );
    }

    // Inject binary Modifier + PaddingKt with Kotlin @Metadata param names
    engine.index.binary.classes.extend([
        BinaryClass {
            fqn: "androidx.compose.ui.Modifier".to_string(),
            simple_name: "Modifier".to_string(),
            package: "androidx.compose.ui".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "androidx.compose.foundation.layout.PaddingKt".to_string(),
            simple_name: "PaddingKt".to_string(),
            package: "androidx.compose.foundation.layout".to_string(),
            kind: BinaryClassKind::FileFacade,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "padding",
                true,
                true,
                false,
                false,
                false,
                false,
                Some("androidx.compose.ui.Modifier".to_string()),
                vec![
                    "androidx.compose.ui.unit.Dp".to_string(),
                    "androidx.compose.ui.unit.Dp".to_string(),
                ],
                vec!["horizontal".to_string(), "vertical".to_string()],
                &[true, true],
                "androidx.compose.ui.Modifier",
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "androidx.compose.ui.draw.ClipKt".to_string(),
            simple_name: "ClipKt".to_string(),
            package: "androidx.compose.ui.draw".to_string(),
            kind: BinaryClassKind::FileFacade,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "clipToBounds".to_string(),
                true,
                true,
                false,
                false,
                false,
                false,
                Some("androidx.compose.ui.Modifier".to_string()),
                Vec::new(),
                Vec::new(),
                &[],
                "androidx.compose.ui.Modifier".to_string(),
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
    ]);
    engine.index.binary.rebuild_maps();

    let uri = path_to_uri(&src_path).unwrap();
    let get_actions = |eng: &mut LspEngine, line: u32, col: u32| -> Vec<CodeAction> {
        let pos = Position::new(line, col);
        eng.handle_code_action(CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(pos, pos),
            context: CodeActionContext::default(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| match c {
            CodeActionOrCommand::CodeAction(a) => Some(a),
            _ => None,
        })
        .collect()
    };

    // 2. Auto-import on unresolved workspace class `SpecialRepo`
    let imp_cls = get_actions(&mut engine, 17, 13);
    let imp_action = imp_cls
        .iter()
        .find(|a| a.title == "Import com.other.SpecialRepo")
        .expect("expected Import com.other.SpecialRepo quick-fix");
    let cls_edits = &imp_action.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri];
    assert_eq!(cls_edits[0].new_text, "import com.other.SpecialRepo\n");

    // 3. Auto-import on unresolved binary extension `Modifier.clipToBounds`
    let imp_ext = get_actions(&mut engine, 19, 25);
    assert!(
        imp_ext
            .iter()
            .any(|a| a.title == "Import androidx.compose.ui.draw.clipToBounds"),
        "expected Import clipToBounds quick-fix, got {:?}",
        imp_ext.iter().map(|a| &a.title).collect::<Vec<_>>()
    );

    // 4. Implement missing members on `class StoreImpl : DataStore` (only `tag` & `fetch`, skips `clear`!)
    let impl_acts = get_actions(&mut engine, 10, 8);
    let impl_action = impl_acts
        .iter()
        .find(|a| a.title == "Implement missing members (2)")
        .expect("expected Implement missing members (2)");
    let stub_text = &impl_action.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0].new_text;
    assert!(stub_text.contains("override suspend fun fetch(id: Int): String"));
    assert!(stub_text.contains("override val tag: String"));
    assert!(!stub_text.contains("fun clear"));

    // 5. Parameter-name inlay hints on positional calls (workspace + imported binary @Metadata!), skipping named & same-name args
    let hints = engine
        .handle_inlay_hints(InlayHintParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(16, 0), Position::new(22, 0)),
            work_done_progress_params: Default::default(),
        })
        .expect("expected inlay hints");
    let param_hints: Vec<(u32, String)> = hints
        .iter()
        .filter(|h| h.kind == Some(InlayHintKind::PARAMETER))
        .map(|h| {
            let lbl = match &h.label {
                InlayHintLabel::String(s) => s.clone(),
                _ => String::new(),
            };
            (h.position.line, lbl)
        })
        .collect();
    assert!(
        param_hints.contains(&(18, "horizontal =".to_string()))
            && param_hints.contains(&(18, "vertical =".to_string())),
        "expected Compose @Metadata param hints on line 18, got {param_hints:?}"
    );
    assert!(
        param_hints.contains(&(20, "title =".to_string()))
            && param_hints.contains(&(20, "count =".to_string())),
        "expected workspace param hints on line 20, got {param_hints:?}"
    );
    // Line 21 `render(title, count = 99)`: `title` matches param name & `count = 99` is already named -> ZERO param hints!
    assert!(
        !param_hints.iter().any(|(l, _)| *l == 21),
        "expected no redundant param hints on line 21, got {param_hints:?}"
    );
}

#[test]
fn batch1_p0_named_arg_override_family_code_action_and_inlay_hints() {
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember};

    let dir = tempdir().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("settings.gradle.kts"),
        "rootProject.name = \"batch1\"\ninclude(\":app\")\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/com/p")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/java/com/p")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    // #19: Disjoint-receiver extensions sharing FQN & param name `width`
    let ext_path = root.join("app/src/main/kotlin/com/p/Fmt.kt");
    std::fs::write(
        &ext_path,
        r#"package com.p
fun Int.fmt(width: Int) = width
fun String.fmt(width: Int) = width
fun testFmt(s: String, n: Int) {
    s.fmt(width = 4)
    n.fmt(width = 8)
}
"#,
    )
    .unwrap();

    // #20: Generic supertype override family + sibling non-override overload + binary supertype override
    let ovr_path = root.join("app/src/main/kotlin/com/p/Handlers.kt");
    std::fs::write(
        &ovr_path,
        r#"package com.p
import java.lang.Runnable

interface Handler<T> {
    fun handle(v: T)
}
class StringHandler : Handler<String> {
    override fun handle(v: String) {}
    fun handle(v: Int) {}
}
class Worker : Runnable {
    override fun run() {}
}
"#,
    )
    .unwrap();

    // #30: Bodyless class with default-lambda ctor param + default interface method + inherited concrete impl + @Composable generic interface
    let act_path = root.join("app/src/main/kotlin/com/p/Actions.kt");
    std::fs::write(
        &act_path,
        r#"package com.p
import androidx.compose.runtime.Composable

interface Greeter<T> {
    @Composable
    fun greet(value: T): T
    fun defaultHello() = "hi"
}
open class BaseGreeter : Greeter<String> {
    @Composable
    override fun greet(value: String): String = value
}
class BodylessGreeter(val onDone: () -> Unit = {}) : Greeter<String>
class SubGreeter : BaseGreeter()
"#,
    )
    .unwrap();

    // #29: Inlay hints Strict mode, comments/char literals/raw strings, vararg, and Java `param:`
    let hint_kt = root.join("app/src/main/kotlin/com/p/Hints.kt");
    std::fs::write(
        &hint_kt,
        r#####"package com.p
fun draw(width: Int, height: Int) {}
fun split(sep: Char, limit: Int) {}
fun join(prefix: String, vararg items: String) {}
fun demoHints(opaque: UnknownThing) {
    draw(
        // w, h
        100,
        200,
    )
    split(',', 2)
    join("""a, "b", c""", "x", "y")
    opaque.draw(1, 2)
}
"#####,
    )
    .unwrap();

    let hint_java = root.join("app/src/main/java/com/p/JavaHints.java");
    std::fs::write(
        &hint_java,
        r#"package com.p;
public class JavaHints {
    void paint(int width, int height) {}
    void call() {
        paint(10, 20);
    }
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    engine.set_client_capabilities(literal_code_action_capabilities());

    // Inject binary `java.lang.Runnable` for #20 binary-supertype override rename guard
    engine.index.binary.classes.push(BinaryClass {
        fqn: "java.lang.Runnable".to_string(),
        simple_name: "Runnable".to_string(),
        package: "java.lang".to_string(),
        kind: BinaryClassKind::Interface,
        super_fqn: None,
        interfaces: Vec::new(),
        members: vec![BinaryMember::new(
            "run".to_string(),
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
            "Unit".to_string(),
        )],
        ctor_params: Vec::new(),
        type_params: Vec::new(),
        type_param_decls: Vec::new(),
        typealiases: Vec::new(),
        value_class_underlying: None,
        jar_id: knav_binary::BUILTIN_JAR_ID,
        is_deprecated: false,
    });
    engine.index.binary.rebuild_maps();

    // --- Verify #19 ---
    let ext_fid = engine.index.file_id_for_path(&ext_path).unwrap();
    // Line 4: `    s.fmt(width = 4)` -> must resolve `width` to `String.fmt` (line 2), NOT `Int.fmt` (line 1)!
    let s_target = resolve_at(&engine.index, ext_fid, 4, 11).expect("expected s.fmt width target");
    match s_target {
        ResolvedTarget::NamedParam { decl, .. } => {
            assert_eq!(engine.index.decl(decl).name_span.start_line, 2);
        }
        other => panic!("expected NamedParam on String.fmt, got {other:?}"),
    }
    // Renaming `Int.fmt`'s `width` (line 1, col 12) must NEVER edit line 4 (`s.fmt(width = 4)`)!
    let edits = plan_rename(&engine.index, ext_fid, 1, 12, "pad").expect("rename Int.fmt width");
    assert!(
        edits.iter().all(|e| e.span.start_line != 4),
        "disjoint-receiver String.fmt call on line 4 was corrupted: {edits:?}"
    );
    assert!(edits.iter().any(|e| e.span.start_line == 5));

    // --- Verify #20 ---
    let ovr_fid = engine.index.file_id_for_path(&ovr_path).unwrap();
    // `StringHandler.handle(Int)` (line 8, col 9) must NOT pull `Handler.handle(T)` (line 4) into its references!
    let int_refs = find_references(&engine.index, ovr_fid, 8, 9, true);
    assert!(
        int_refs
            .iter()
            .all(|r| r.span.start_line != 4 && r.span.start_line != 7),
        "non-override StringHandler.handle(Int) leaked into override family: {int_refs:?}"
    );
    // Renaming `Handler.handle` (line 4, col 9) must be REJECTED because `StringHandler` has same-arity sibling `handle(Int)`!
    assert!(
        knav_resolve::can_rename_at(&engine.index, ovr_fid, 4, 9).is_err(),
        "expected rename rejection due to same-arity sibling handle(Int)"
    );
    // Renaming `Worker.run` (line 11, col 18) overriding binary `java.lang.Runnable.run` must be REJECTED!
    assert!(
        knav_resolve::can_rename_at(&engine.index, ovr_fid, 11, 18).is_err(),
        "expected rename rejection for member overriding binary java.lang.Runnable.run"
    );

    // --- Verify #30 ---
    let act_uri = path_to_uri(&act_path).unwrap();
    // Line 12: `class BodylessGreeter(val onDone: () -> Unit = {}) : Greeter<String>`
    let bodyless_acts = engine
        .handle_code_action(CodeActionParams {
            text_document: TextDocumentIdentifier {
                uri: act_uri.clone(),
            },
            range: Range::new(Position::new(12, 8), Position::new(12, 8)),
            context: CodeActionContext::default(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .unwrap_or_default();
    let act = bodyless_acts
        .into_iter()
        .find_map(|c| match c {
            CodeActionOrCommand::CodeAction(a) if a.title == "Implement missing members (1)" => {
                Some(a)
            }
            _ => None,
        })
        .expect("expected exactly 1 missing member (defaultHello must be skipped!)");
    let edit = &act.edit.as_ref().unwrap().changes.as_ref().unwrap()[&act_uri][0];
    // Edit MUST append AFTER `: Greeter<String>` (col 68), NOT inside `= {}`!
    assert!(
        edit.range.start.character >= 65,
        "bodyless class edit corrupted ctor default lambda at col {}",
        edit.range.start.character
    );
    assert!(edit.new_text.contains("@Composable"));
    assert!(
        edit.new_text
            .contains("override fun greet(value: String): String"),
        "expected generic substitution T -> String, got:\n{}",
        edit.new_text
    );
    assert!(!edit.new_text.contains("defaultHello"));

    // Line 13: `class SubGreeter : BaseGreeter()` already inherits `greet` -> ZERO implement-member actions!
    let sub_acts = engine
        .handle_code_action(CodeActionParams {
            text_document: TextDocumentIdentifier {
                uri: act_uri.clone(),
            },
            range: Range::new(Position::new(13, 8), Position::new(13, 8)),
            context: CodeActionContext::default(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .unwrap_or_default();
    assert!(
        !sub_acts.iter().any(|c| matches!(c, CodeActionOrCommand::CodeAction(a) if a.title.starts_with("Implement missing"))),
        "SubGreeter already inherits greet from BaseGreeter"
    );

    // --- Verify #29 ---
    let hint_uri = path_to_uri(&hint_kt).unwrap();
    let kt_hints = engine
        .handle_inlay_hints(InlayHintParams {
            text_document: TextDocumentIdentifier { uri: hint_uri },
            range: Range::new(Position::new(4, 0), Position::new(14, 0)),
            work_done_progress_params: Default::default(),
        })
        .unwrap();
    let p_hints: Vec<(u32, u32, String)> = kt_hints
        .into_iter()
        .filter(|h| h.kind == Some(InlayHintKind::PARAMETER))
        .map(|h| {
            let lbl = match h.label {
                InlayHintLabel::String(s) => s,
                _ => String::new(),
            };
            (h.position.line, h.position.character, lbl)
        })
        .collect();
    // `draw(/* comment */ 100, 200)` -> hints land on lines 7 (`100`) and 8 (`200`), NEVER line 6 (`// w, h`)!
    assert!(
        p_hints.iter().any(|(l, _, s)| *l == 7 && s == "width ="),
        "got {p_hints:?}"
    );
    assert!(
        p_hints.iter().any(|(l, _, s)| *l == 8 && s == "height ="),
        "got {p_hints:?}"
    );
    assert!(
        !p_hints.iter().any(|(l, _, _)| *l == 6),
        "comment line got hint: {p_hints:?}"
    );
    // `split(',', 2)` -> char literal `','` doesn't corrupt arg split!
    assert!(
        p_hints.iter().any(|(l, _, s)| *l == 10 && s == "sep ="),
        "got {p_hints:?}"
    );
    assert!(
        p_hints.iter().any(|(l, _, s)| *l == 10 && s == "limit ="),
        "got {p_hints:?}"
    );
    // `join("""a, "b", c""", "x", "y")` -> raw string intact & vararg stops after first vararg item!
    assert!(
        p_hints.iter().any(|(l, _, s)| *l == 11 && s == "prefix ="),
        "got {p_hints:?}"
    );
    assert!(
        p_hints.iter().any(|(l, _, s)| *l == 11 && s == "items ="),
        "got {p_hints:?}"
    );
    assert_eq!(p_hints.iter().filter(|(l, _, _)| *l == 11).count(), 2);
    // `opaque.draw(1, 2)` (line 12) -> Strict mode emits ZERO bogus hints!
    assert!(
        !p_hints.iter().any(|(l, _, _)| *l == 12),
        "unresolved receiver got bogus hints: {p_hints:?}"
    );

    // Java calls render `width:` / `height:` (not Kotlin `=`)!
    let java_uri = path_to_uri(&hint_java).unwrap();
    let j_hints = engine
        .handle_inlay_hints(InlayHintParams {
            text_document: TextDocumentIdentifier { uri: java_uri },
            range: Range::new(Position::new(0, 0), Position::new(6, 0)),
            work_done_progress_params: Default::default(),
        })
        .unwrap();
    let j_labels: Vec<String> = j_hints
        .into_iter()
        .filter(|h| h.kind == Some(InlayHintKind::PARAMETER))
        .map(|h| match h.label {
            InlayHintLabel::String(s) => s,
            _ => String::new(),
        })
        .collect();
    assert!(
        j_labels.contains(&"width:".to_string()) && j_labels.contains(&"height:".to_string()),
        "got {j_labels:?}"
    );
}

#[test]
fn batch2_perf_o1_binary_completion_and_extension_shadow_guard() {
    use knav_binary::{BUILTIN_JAR_ID, BinaryClass, BinaryClassKind, BinaryMember};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let kt_other = root.join("src/main/kotlin/com/other");
    let kt_app = root.join("src/main/kotlin/com/app");
    std::fs::create_dir_all(&kt_other).unwrap();
    std::fs::create_dir_all(&kt_app).unwrap();

    // Unimported generic extension `fun <T> T.check(...)` in another package MUST NOT shadow `kotlin.check(...)` (#24)
    let other_path = kt_other.join("ShadowExt.kt");
    std::fs::write(
        &other_path,
        r#"package com.other
fun <T> T.check(flag: Boolean) {}
"#,
    )
    .unwrap();

    let app_path = kt_app.join("Batch2Demo.kt");
    let app_src = r#"package com.app
import android.app.*
import android.app.

class Validator {
    fun run(ok: Boolean, dlg: AlertDialog) {
        check(ok)
        val b = AlertDialog.B
        val s = dlg.s
        val x: Alert
    }
}
"#;
    std::fs::write(&app_path, app_src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        knav_index::BuildOptions {
            use_disk_cache: true,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    // Inject synthetic binary classes including duplicate FQN (#12) & nested `AlertDialog.Builder` (#25)
    engine.index.binary.classes.extend([
        BinaryClass {
            fqn: "android.app.AlertDialog".to_string(),
            simple_name: "AlertDialog".to_string(),
            package: "android.app".to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "show",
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
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "android.app.AlertDialog".to_string(),
            simple_name: "AlertDialog".to_string(),
            package: "android.app".to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "android.app.AlertDialog.Builder".to_string(),
            simple_name: "Builder".to_string(),
            package: "android.app".to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "android.app.admin.DevicePolicyManager".to_string(),
            simple_name: "DevicePolicyManager".to_string(),
            package: "android.app.admin".to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        },
    ]);
    let before = engine.index.binary.classes.len();
    engine.index.binary.rebuild_maps();
    // #12: duplicate `android.app.AlertDialog` was evicted in-place!
    assert_eq!(engine.index.binary.classes.len(), before - 1);

    let app_fid = engine.index.file_id_for_path(&app_path).unwrap();

    // #24: `check(ok)` on line 6 MUST resolve to `kotlin.BuiltinsKt.check`, NEVER `com.other.check`!
    let check_target = resolve_at(&engine.index, app_fid, 6, 10).expect("check target");
    assert!(
        matches!(
            check_target,
            ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..}
                if fqn.starts_with("kotlin.") && member_name.as_deref() == Some("check")
        ),
        "unimported com.other.check shadowed kotlin.check! got {check_target:?}"
    );

    // #25a: `import android.app.` (line 2, col 19) suggests both `AlertDialog` and subpackage `admin` via O(1) maps!
    let imp_cands = knav_resolve::complete_at(&engine.index, app_fid, app_src, 2, 19);
    let imp_labels: Vec<&str> = imp_cands.items.iter().map(|c| c.label.as_str()).collect();
    assert!(imp_labels.contains(&"AlertDialog"), "got {imp_labels:?}");
    assert!(imp_labels.contains(&"admin"), "got {imp_labels:?}");

    // #25b: `AlertDialog.B` (line 7, col 29) suggests nested class `Builder`!
    let nested_cands = knav_resolve::complete_at(&engine.index, app_fid, app_src, 7, 29);
    assert!(
        nested_cands.items.iter().any(|c| c.label == "Builder"),
        "expected AlertDialog.Builder, got {:?}",
        nested_cands
            .items
            .iter()
            .map(|c| &c.label)
            .collect::<Vec<_>>()
    );

    // #25c: instance receiver `dlg.s` (line 8, col 21) suggests `show`, NOT nested `Builder`!
    let inst_cands = knav_resolve::complete_at(&engine.index, app_fid, app_src, 8, 21);
    assert!(inst_cands.items.iter().any(|c| c.label == "show"));
    assert!(!inst_cands.items.iter().any(|c| c.label == "Builder"));

    // #25d: wildcard `import android.app.*` in type position `val x: Alert` (line 9, col 20) suggests `AlertDialog`!
    let type_cands = knav_resolve::complete_at(&engine.index, app_fid, app_src, 9, 20);
    assert!(
        type_cands.items.iter().any(|c| c.label == "AlertDialog"),
        "expected AlertDialog via wildcard import, got {:?}",
        type_cands
            .items
            .iter()
            .map(|c| &c.label)
            .collect::<Vec<_>>()
    );

    // #24 warm cache roundtrip: reopening with disk cache hits 100% cache with zero clones
    let warm = knav_index::WorkspaceIndex::build(
        root,
        knav_index::BuildOptions {
            use_disk_cache: true,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    assert_eq!(warm.last_stats.parsed_fresh, 0);
    assert!(warm.last_stats.cache_hits >= 2);
}

#[test]
fn batch3_binary_extension_dsl_and_signature_help_fixes() {
    use knav_binary::{BUILTIN_JAR_ID, BinaryClass, BinaryClassKind, BinaryMember, BinaryParam};

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let kt_dir = root.join("src/main/kotlin/com/app");
    std::fs::create_dir_all(&kt_dir).unwrap();

    let demo_path = kt_dir.join("SigDemo.kt");
    let demo_src = r#"package com.app
import com.custom.CustomRow
import androidx.compose.ui.Modifier
import android.content.Intent

fun foo(path: String, count: Int) {}
fun check(flag: Boolean, a: Int) {}
fun sub(a: Int, b: Int) {}
class OnlySecondary {
    constructor(x: Int)
}

fun demo(a: Int) {
    foo("bar\\", )
    check(a == )
    foo(/* a, b ( */ "ok", )
    val i = Intent()
    val s = OnlySecondary()
    sub(1, )
    CustomRow {
        Modifier.customWeight(1f)
    }
}
"#;
    std::fs::write(&demo_path, demo_src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        knav_index::BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    // Inject synthetic custom binary DSL builder with `@ExtensionFunctionType` param (#10)
    // and synthetic Java `android.content.Intent` with JVM `<init>` ctors (#32)
    engine.index.binary.classes.extend([
        BinaryClass {
            fqn: "androidx.compose.ui.Modifier".to_string(),
            simple_name: "Modifier".to_string(),
            package: "androidx.compose.ui".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "com.custom.CustomScope".to_string(),
            simple_name: "CustomScope".to_string(),
            package: "com.custom".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "customWeight",
                true,
                false,
                false,
                false,
                false,
                false,
                Some("androidx.compose.ui.Modifier".to_string()),
                vec!["Float".to_string()],
                vec!["weight".to_string()],
                &[false],
                "androidx.compose.ui.Modifier",
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "com.custom.CustomDslKt".to_string(),
            simple_name: "CustomDslKt".to_string(),
            package: "com.custom".to_string(),
            kind: BinaryClassKind::FileFacade,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "CustomRow",
                true,
                true,
                false,
                true,
                false,
                false,
                None,
                vec!["com.custom.CustomScope.() -> kotlin.Unit".to_string()],
                vec!["content".to_string()],
                &[false],
                "Unit",
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "android.content.Intent".to_string(),
            simple_name: "Intent".to_string(),
            package: "android.content".to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: vec![
                vec![],
                vec![BinaryParam {
                    name: String::new(),
                    ty: "String".to_string(),
                    has_default: false,
                    is_vararg: false,
                }],
            ],
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        },
    ]);
    engine.index.binary.rebuild_maps();

    let fid = engine.index.file_id_for_path(&demo_path).unwrap();
    let uri = path_to_uri(&demo_path).unwrap();

    // #10: `Modifier.customWeight(1f)` inside non-hardcoded `CustomRow { ... }` resolves dynamically!
    let dsl_target = resolve_at(&engine.index, fid, 20, 20).expect("CustomScope.customWeight");
    assert!(
        matches!(
            dsl_target,
            ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..}
                if fqn == "com.custom.CustomScope" && member_name.as_deref() == Some("customWeight")
        ),
        "expected dynamic @ExtensionFunctionType CustomScope.customWeight, got {dsl_target:?}"
    );

    // #32a: `foo("bar\\", <cursor>)` (line 13, col 17) handles escaped backslash before `"` -> active_parameter = 1!
    let sh_esc = engine
        .handle_signature_help(SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(13, 17),
            },
            work_done_progress_params: Default::default(),
            context: None,
        })
        .expect("signature help after bar\\\\");
    assert_eq!(sh_esc.active_parameter, Some(1));

    // #32b: `check(a == <cursor>)` (line 14, col 15) MUST NOT jump to param `a` -> stays on param 0 (`flag`)!
    let sh_eq = engine
        .handle_signature_help(SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(14, 15),
            },
            work_done_progress_params: Default::default(),
            context: None,
        })
        .expect("signature help on a ==");
    assert_eq!(sh_eq.active_parameter, Some(0));

    // #32c: `foo(/* a, b ( */ "ok", <cursor>)` (line 15, col 27) skips comment commas/parens -> active_parameter = 1!
    let sh_cmt = engine
        .handle_signature_help(SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(15, 27),
            },
            work_done_progress_params: Default::default(),
            context: None,
        })
        .expect("signature help after block comment");
    assert_eq!(sh_cmt.active_parameter, Some(1));

    // #32d: Java/Android `Intent(<cursor>)` (line 16, col 19) returns binary constructor overloads!
    let sh_intent = engine
        .handle_signature_help(SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(16, 19),
            },
            work_done_progress_params: Default::default(),
            context: None,
        })
        .expect("signature help on Intent(");
    assert_eq!(sh_intent.signatures.len(), 2);

    // #32e: `sub(1, <cursor>)` (line 18, col 11) emits `ParameterLabel::LabelOffsets` with distinct spans!
    let sh_sub = engine
        .handle_signature_help(SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(18, 11),
            },
            work_done_progress_params: Default::default(),
            context: None,
        })
        .expect("signature help on sub(");
    let params = sh_sub.signatures[0].parameters.as_ref().unwrap();
    assert!(matches!(params[0].label, ParameterLabel::LabelOffsets([s, e]) if e > s));
    assert!(matches!(params[1].label, ParameterLabel::LabelOffsets([s, e]) if e > s));
    if let (ParameterLabel::LabelOffsets([_, e0]), ParameterLabel::LabelOffsets([s1, _])) =
        (&params[0].label, &params[1].label)
    {
        assert!(s1 > e0, "second param offset must follow first param");
    }
}

/// Batch 4 #22 + #23: imported binary `object`/`Companion` member extensions resolve, and
/// workspace subclasses of binary classes resolve inherited binary members (Strict mode).
#[test]
fn batch4_binary_companion_member_extensions_and_workspace_subclasses_of_binary() {
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        kt.join("Ext.kt"),
        r#"package com.ex
import okio.ByteString.Companion.encodeUtf8
fun test(s: String) {
    val a = "hello".encodeUtf8()
    val b = s.encodeUtf8()
}
"#,
    )
    .unwrap();
    std::fs::write(
        kt.join("ExtWild.kt"),
        r#"package com.ex
import okio.ByteString.Companion.*
fun testWild(s: String) {
    val c = s.encodeUtf8()
}
"#,
    )
    .unwrap();
    std::fs::write(
        kt.join("Sub.kt"),
        r#"package com.ex
import com.ex.Base
class MyEx(msg: String) : RuntimeException(msg) {
    fun info() = message
}
fun use(e: MyEx) { e.printStackTrace() }
class Sub : Base()
fun useBase() { Base.make() }
fun useSub() { Sub.make() }
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    let bm = |name: &str, is_method: bool, recv: Option<&str>, ret: &str, params: Vec<&str>| {
        BinaryMember::new(
            name.to_string(),
            is_method,
            false,
            false,
            false,
            false,
            false,
            recv.map(|r| r.to_string()),
            params.into_iter().map(|p| p.to_string()).collect(),
            Vec::new(),
            &[],
            ret.to_string(),
        )
    };
    let mk = |fqn: &str,
              kind: BinaryClassKind,
              super_fqn: Option<&str>,
              members: Vec<BinaryMember>| BinaryClass {
        fqn: fqn.to_string(),
        simple_name: fqn.rsplit('.').next().unwrap().to_string(),
        package: fqn
            .rsplit_once('.')
            .map(|(p, _)| p.to_string())
            .unwrap_or_default(),
        kind,
        super_fqn: super_fqn.map(|s| s.to_string()),
        interfaces: Vec::new(),
        members,
        ctor_params: Vec::new(),
        type_params: Vec::new(),
        type_param_decls: Vec::new(),
        typealiases: Vec::new(),
        value_class_underlying: None,
        jar_id: knav_binary::BUILTIN_JAR_ID,
        is_deprecated: false,
    };

    engine.index.binary.classes.extend([
        mk("okio.ByteString", BinaryClassKind::Class, None, Vec::new()),
        mk(
            "okio.ByteString.Companion",
            BinaryClassKind::Object,
            None,
            vec![bm(
                "encodeUtf8",
                true,
                Some("String"),
                "okio.ByteString",
                vec![],
            )],
        ),
        mk(
            "java.lang.Throwable",
            BinaryClassKind::Class,
            None,
            vec![
                bm("message", false, None, "String", vec![]),
                bm("printStackTrace", true, None, "Unit", vec![]),
            ],
        ),
        mk(
            "java.lang.RuntimeException",
            BinaryClassKind::Class,
            Some("java.lang.Throwable"),
            Vec::new(),
        ),
        mk("com.ex.Base", BinaryClassKind::Class, None, Vec::new()),
        mk(
            "com.ex.Base.Companion",
            BinaryClassKind::Object,
            None,
            vec![bm("make", true, None, "com.ex.Base", vec![])],
        ),
    ]);
    for (ci, cls) in engine.index.binary.classes.iter().enumerate() {
        engine
            .index
            .binary
            .by_fqn
            .entry(cls.fqn.clone())
            .or_insert(ci as u32);
        engine
            .index
            .binary
            .by_simple_name
            .entry(cls.simple_name.clone())
            .or_default()
            .push(ci as u32);
    }

    let ext_fid = engine.index.file_id_for_path(&kt.join("Ext.kt")).unwrap();
    // #22: literal receiver and typed-variable receiver of an imported Companion member extension.
    for (line, col) in [(3u32, 20u32), (4, 14)] {
        let got = resolve_at_with_mode(&engine.index, ext_fid, line, col, ResolveMode::Strict);
        assert!(
            matches!(
                got,
                Some(ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
                    if fqn == "okio.ByteString.Companion" && member_name.as_deref() == Some("encodeUtf8")
            ),
            "expected encodeUtf8 at {line}:{col}, got {got:?}"
        );
    }

    // #22: wildcard-imported Companion member extension.
    let wild_fid = engine
        .index
        .file_id_for_path(&kt.join("ExtWild.kt"))
        .unwrap();
    let got = resolve_at_with_mode(&engine.index, wild_fid, 3, 14, ResolveMode::Strict);
    assert!(
        matches!(
            got,
            Some(ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
                if fqn == "okio.ByteString.Companion" && member_name.as_deref() == Some("encodeUtf8")
        ),
        "expected wildcard encodeUtf8, got {got:?}"
    );

    let sub_fid = engine.index.file_id_for_path(&kt.join("Sub.kt")).unwrap();
    // #23: unqualified inherited binary member (`message` from Throwable).
    let got = resolve_at_with_mode(&engine.index, sub_fid, 3, 17, ResolveMode::Strict);
    assert!(
        matches!(
            got,
            Some(ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
                if fqn == "java.lang.Throwable" && member_name.as_deref() == Some("message")
        ),
        "expected Throwable.message, got {got:?}"
    );
    // #23: qualified inherited binary member (`e.printStackTrace()`).
    let got = resolve_at_with_mode(&engine.index, sub_fid, 5, 21, ResolveMode::Strict);
    assert!(
        matches!(
            got,
            Some(ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..})
                if fqn == "java.lang.Throwable" && member_name.as_deref() == Some("printStackTrace")
        ),
        "expected Throwable.printStackTrace, got {got:?}"
    );

    // #23 / AGENTS §3.4: `Base.Companion` is NOT inherited on the type-qualified `Sub.make()`.
    assert!(
        matches!(
            resolve_at_with_mode(&engine.index, sub_fid, 7, 21, ResolveMode::Strict),
            Some(ResolvedTarget::BinarySymbol { ref member_name, .. })
                if member_name.as_deref() == Some("make")
        ),
        "Base.make() should resolve through its own Companion"
    );
    assert!(
        resolve_at_with_mode(&engine.index, sub_fid, 8, 19, ResolveMode::Strict).is_none(),
        "Sub.make() must NOT inherit Base.Companion"
    );
}

/// Batch 5 #7: zero-Gradle Android projects resolve root/aliased R, resValue(), BuildConfig
/// fields and ViewBinding classes without any prior Gradle build artifacts.
#[test]
fn batch5_zero_gradle_android_root_r_resvalue_buildconfig_and_viewbinding() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex/app");
    let res = root.join("app/src/main/res");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(res.join("values")).unwrap();
    std::fs::create_dir_all(res.join("layout")).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android {
    namespace = "com.ex.app"
    buildFeatures { buildConfig = true; viewBinding = true }
    resValue("string", "gen_str", "hi")
    buildConfigField("String", "API_URL", "\"https://x\"")
}
"#,
    )
    .unwrap();
    std::fs::write(
        res.join("values/strings.xml"),
        r#"<resources><string name="app_name">App</string></resources>"#,
    )
    .unwrap();
    std::fs::write(
        res.join("layout/main_view.xml"),
        r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android" android:id="@+id/main_root"/>"#,
    )
    .unwrap();
    std::fs::write(
        kt.join("Main.kt"),
        r#"package com.ex.app
import com.ex.app.databinding.MainViewBinding

fun test() {
    val s = R.string.app_name
    val g = R.string.gen_str
    val r = R
    val u = BuildConfig.API_URL
    val b = MainViewBinding
}
"#,
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&kt.join("Main.kt")).unwrap();

    assert!(
        matches!(resolve_at(&engine.index, fid, 4, 12), Some(ResolvedTarget::AndroidNamespace { ref namespace }) if namespace == "com.ex.app"),
        "root R: {:?}",
        resolve_at(&engine.index, fid, 4, 12)
    );
    for (line, name) in [(4u32, "app_name"), (5, "gen_str")] {
        match resolve_at(&engine.index, fid, line, 21).expect("R.string.*") {
            ResolvedTarget::AndroidResource {
                entries, name: n, ..
            } => {
                assert_eq!(n, name);
                assert!(!entries.is_empty());
            }
            other => panic!("expected AndroidResource for {name}, got {other:?}"),
        }
    }
    assert!(matches!(
        resolve_at(&engine.index, fid, 6, 12),
        Some(ResolvedTarget::AndroidNamespace { .. })
    ));
    assert!(matches!(
        resolve_at(&engine.index, fid, 7, 12),
        Some(ResolvedTarget::BinarySymbol { ref fqn, .. }) if fqn == "com.ex.app.BuildConfig"
    ));
    assert!(matches!(
        resolve_at(&engine.index, fid, 7, 24),
        Some(ResolvedTarget::BinarySymbol { ref fqn, ref member_name, ..}) if fqn == "com.ex.app.BuildConfig" && member_name.as_deref() == Some("API_URL")
    ));
    assert!(matches!(
        resolve_at(&engine.index, fid, 8, 12),
        Some(ResolvedTarget::BinarySymbol { ref fqn, .. }) if fqn == "com.ex.app.databinding.MainViewBinding"
    ));
}
/// Batch 5 #31: no auto-import inside comments/strings, `@file:` header placement, and
/// LSP 3.17 `context.only` filtering.
#[test]
fn batch5_code_action_comment_string_guard_file_annotation_anchor_and_context_only() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin");
    std::fs::create_dir_all(kt.join("com/ex")).unwrap();
    std::fs::create_dir_all(kt.join("com/lib")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        kt.join("com/lib/Types.kt"),
        "package com.lib\nclass Foo\nclass Bar\n",
    )
    .unwrap();
    std::fs::write(
        kt.join("com/ex/Main.kt"),
        "package com.ex\n// See Foo\nfun f(x: Foo) {}\n",
    )
    .unwrap();
    std::fs::write(
        kt.join("Default.kt"),
        "@file:Suppress(\"UNUSED\")\nfun g(x: Bar) {}\n",
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    engine.set_client_capabilities(literal_code_action_capabilities());

    let actions_at = |engine: &mut LspEngine,
                      path: &std::path::Path,
                      line: u32,
                      col: u32,
                      only: Option<Vec<CodeActionKind>>| {
        let uri = path_to_uri(path).unwrap();
        engine
            .handle_code_action(CodeActionParams {
                text_document: TextDocumentIdentifier { uri },
                range: Range::new(Position::new(line, col), Position::new(line, col)),
                context: CodeActionContext {
                    only,
                    ..Default::default()
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .unwrap_or_default()
    };

    // 1. Cursor on `Foo` inside a comment -> ZERO import actions.
    let main_kt = kt.join("com/ex/Main.kt");
    let comment_actions = actions_at(&mut engine, &main_kt, 1, 9, None);
    assert!(
        !comment_actions.iter().any(
            |a| matches!(a, CodeActionOrCommand::CodeAction(ca) if ca.title.starts_with("Import"))
        ),
        "offered import inside comment: {comment_actions:?}"
    );

    // 2. Default-package file with `@file:` annotation -> import inserted AFTER line 0.
    let default_kt = kt.join("Default.kt");
    let acts = actions_at(&mut engine, &default_kt, 1, 9, None);
    let import_action = acts
        .iter()
        .find_map(|a| match a {
            CodeActionOrCommand::CodeAction(ca) if ca.title == "Import com.lib.Bar" => Some(ca),
            _ => None,
        })
        .expect("expected Import com.lib.Bar action");
    let edits = import_action
        .edit
        .as_ref()
        .unwrap()
        .changes
        .as_ref()
        .unwrap()
        .values()
        .next()
        .unwrap();
    assert_eq!(
        edits[0].range.start.line, 1,
        "@file: annotation must stay above imports, got edit at {:?}",
        edits[0].range
    );

    // 3. `context.only` filtering: no quickfixes when only source.organizeImports is requested.
    let source_only = actions_at(
        &mut engine,
        &default_kt,
        1,
        9,
        Some(vec![CodeActionKind::SOURCE_ORGANIZE_IMPORTS]),
    );
    assert!(
        source_only.is_empty(),
        "quickfix leaked under source.organizeImports: {source_only:?}"
    );
    let quickfix_only = actions_at(
        &mut engine,
        &default_kt,
        1,
        9,
        Some(vec![CodeActionKind::QUICKFIX]),
    );
    assert!(
        quickfix_only.iter().any(
            |a| matches!(a, CodeActionOrCommand::CodeAction(ca) if ca.title == "Import com.lib.Bar")
        ),
        "quickfix missing under context.only = quickfix: {quickfix_only:?}"
    );
}

/// Batch 5 #27: uncached explicit imports and Kotlin/JVM default-import packages are not dropped
/// by the capped global prefix search, and default packages need no auto-import.
#[test]
fn batch5_completion_default_imports_and_uncached_explicit_imports() {
    use knav_binary::{BinaryClass, BinaryClassKind};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        kt.join("Main.kt"),
        r#"package com.ex
import com.uncached.Config

@Con
fun f() {
    val x: Int
    val y: Ann
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    let mk = |fqn: &str, kind: BinaryClassKind| BinaryClass {
        fqn: fqn.to_string(),
        simple_name: fqn.rsplit('.').next().unwrap().to_string(),
        package: fqn
            .rsplit_once('.')
            .map(|(p, _)| p.to_string())
            .unwrap_or_default(),
        kind,
        super_fqn: None,
        interfaces: Vec::new(),
        members: Vec::new(),
        ctor_params: Vec::new(),
        type_params: Vec::new(),
        type_param_decls: Vec::new(),
        typealiases: Vec::new(),
        value_class_underlying: None,
        jar_id: knav_binary::BUILTIN_JAR_ID,
        is_deprecated: false,
    };
    let mut classes = vec![
        mk("java.lang.InterruptedException", BinaryClassKind::Class),
        mk(
            "kotlin.annotation.AnnotationTarget",
            BinaryClassKind::Annotation,
        ),
    ];
    // Enough `Int*` classes to push `InterruptedException` past the 60-item global cap.
    for i in 0..80 {
        classes.push(mk(&format!("com.big.Int{i:02}"), BinaryClassKind::Class));
    }
    engine.index.binary.classes.extend(classes);
    for (ci, cls) in engine.index.binary.classes.iter().enumerate() {
        engine
            .index
            .binary
            .by_fqn
            .entry(cls.fqn.clone())
            .or_insert(ci as u32);
        engine
            .index
            .binary
            .by_simple_name
            .entry(cls.simple_name.clone())
            .or_default()
            .push(ci as u32);
        engine
            .index
            .binary
            .by_package
            .entry(cls.package.clone())
            .or_default()
            .push(ci as u32);
    }
    engine.index.binary.rebuild_maps();

    let uri = path_to_uri(&kt.join("Main.kt")).unwrap();
    let complete = |eng: &mut LspEngine, line: u32, col: u32| -> Vec<CompletionItem> {
        let req = Request {
            id: RequestId::from(1),
            method: "textDocument/completion".to_string(),
            params: serde_json::to_value(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, col),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .unwrap(),
        };
        let resp = dispatch_request(eng, req);
        let val = resp.response_result.expect("completion ok");
        let list: CompletionList = serde_json::from_value(val).unwrap();
        list.items
    };

    // 1. `@Con` with `import com.uncached.Config` (not indexed anywhere).
    let ann = complete(&mut engine, 3, 4);
    assert!(
        ann.iter().any(|i| i.label == "Config"),
        "uncached explicit annotation import dropped: {:?}",
        ann.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // 2. `val x: Int` -> InterruptedException from java.lang despite 80 Int* classes.
    let ints = complete(&mut engine, 5, 15);
    assert!(
        ints.iter().any(|i| i.label == "InterruptedException"),
        "java.lang.InterruptedException truncated out by global cap"
    );

    // 3. `val y: Ann` -> AnnotationTarget from kotlin.annotation, with NO redundant auto-import.
    let anns = complete(&mut engine, 6, 15);
    let target = anns
        .iter()
        .find(|i| i.label == "AnnotationTarget")
        .expect("kotlin.annotation.AnnotationTarget missing");
    assert!(
        target
            .additional_text_edits
            .as_ref()
            .map_or(true, |e| e.is_empty()),
        "default-import package must not add an auto-import edit: {:?}",
        target.additional_text_edits
    );
}

/// Batch 5 #26: package-qualified member completion, `::class` receivers and binary `Companion`.
#[test]
fn batch5_complete_member_package_qualified_kclass_and_binary_companion() {
    use knav_binary::{BinaryClass, BinaryClassKind};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        kt.join("Main.kt"),
        r#"package com.ex
fun f() {
    val x: dagger.La
    val c = String::class.ja
    val p = Modifier.Com
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    let mk = |fqn: &str, kind: BinaryClassKind| BinaryClass {
        fqn: fqn.to_string(),
        simple_name: fqn.rsplit('.').next().unwrap().to_string(),
        package: fqn
            .rsplit_once('.')
            .map(|(p, _)| p.to_string())
            .unwrap_or_default(),
        kind,
        super_fqn: None,
        interfaces: Vec::new(),
        members: Vec::new(),
        ctor_params: Vec::new(),
        type_params: Vec::new(),
        type_param_decls: Vec::new(),
        typealiases: Vec::new(),
        value_class_underlying: None,
        jar_id: knav_binary::BUILTIN_JAR_ID,
        is_deprecated: false,
    };
    let mut companion = mk(
        "androidx.compose.ui.Modifier.Companion",
        BinaryClassKind::Object,
    );
    companion.package = "androidx.compose.ui".to_string();
    engine.index.binary.classes.extend([
        mk("dagger.Lazy", BinaryClassKind::Interface),
        mk("androidx.compose.ui.Modifier", BinaryClassKind::Interface),
        companion,
    ]);
    engine.index.binary.rebuild_maps();

    let uri = path_to_uri(&kt.join("Main.kt")).unwrap();
    let complete = |eng: &mut LspEngine, line: u32, col: u32| -> Vec<CompletionItem> {
        let req = Request {
            id: RequestId::from(1),
            method: "textDocument/completion".to_string(),
            params: serde_json::to_value(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, col),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .unwrap(),
        };
        let resp = dispatch_request(eng, req);
        let val = resp.response_result.expect("completion ok");
        let list: CompletionList = serde_json::from_value(val).unwrap();
        list.items
    };

    let pkg = complete(&mut engine, 2, 20);
    assert!(
        pkg.iter().any(|i| i.label == "Lazy"),
        "package-qualified dagger.La missed: {:?}",
        pkg.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    let kclass = complete(&mut engine, 3, 28);
    let klabels: Vec<&str> = kclass.iter().map(|i| i.label.as_str()).collect();
    assert!(
        klabels.contains(&"java"),
        "String::class.ja missed java: {klabels:?}"
    );
    assert!(
        klabels.contains(&"javaObjectType"),
        "String::class.ja missed javaObjectType: {klabels:?}"
    );

    let comp = complete(&mut engine, 4, 24);
    assert!(
        comp.iter().any(|i| i.label == "Companion"),
        "Modifier.Com missed Companion: {:?}",
        comp.iter().map(|i| &i.label).collect::<Vec<_>>()
    );
}

/// Batch 5 #28: named-arg completion spans function overloads, constructors and `operator fun invoke`.
#[test]
fn batch5_complete_named_args_overloads_ctors_and_invoke() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        kt.join("Main.kt"),
        r#"package com.ex
class Foo(val a: Int, val second: String = "")
object Factory { operator fun invoke(fx: Int, fy: String = "") }
fun render(id: Int) {}
fun render(id: Int, animated: Boolean = false) {}
fun test() {
    render(1, ani)
    Foo(1, sec)
    Factory(
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&kt.join("Main.kt")).unwrap();
    let complete = |eng: &mut LspEngine, line: u32, col: u32| -> Vec<CompletionItem> {
        let req = Request {
            id: RequestId::from(1),
            method: "textDocument/completion".to_string(),
            params: serde_json::to_value(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, col),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .unwrap(),
        };
        let resp = dispatch_request(eng, req);
        let val = resp.response_result.expect("completion ok");
        let list: CompletionList = serde_json::from_value(val).unwrap();
        list.items
    };

    let overload = complete(&mut engine, 6, 17);
    assert!(
        overload.iter().any(|i| i.label == "animated ="),
        "overload named arg missed: {:?}",
        overload.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    let ctor = complete(&mut engine, 7, 14);
    assert!(
        ctor.iter().any(|i| i.label == "second ="),
        "constructor named arg missed: {:?}",
        ctor.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    let invoke = complete(&mut engine, 8, 12);
    let ilabels: Vec<&str> = invoke.iter().map(|i| i.label.as_str()).collect();
    assert!(
        ilabels.contains(&"fx ="),
        "invoke named arg missed: {ilabels:?}"
    );
    assert!(
        ilabels.contains(&"fy ="),
        "invoke named arg missed: {ilabels:?}"
    );
}

// ---------------------------------------------------------------------------
// Rename-safety / reference-correctness package (#19 #20 #107 #108 #109 #112
// #115 #116 #119)
// ---------------------------------------------------------------------------

fn pos_in(src: &str, line_substr: &str, needle: &str) -> (u32, u32) {
    for (i, line) in src.lines().enumerate() {
        if line.contains(line_substr) {
            let col = line.find(needle).unwrap_or_else(|| {
                panic!("needle {needle:?} not on line {line:?}")
            });
            return (i as u32, col as u32);
        }
    }
    panic!("line containing {line_substr:?} not found")
}

fn open_single(root: &std::path::Path, rel: &str) -> LspEngine {
    std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/p")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::create_dir_all(root.join("app/src/main/java/p")).unwrap();
    let _ = rel;
    LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap()
}

/// #20: a generic supertype's override family must not absorb a non-override sibling overload,
/// so rename is rejected instead of renaming both methods together.
#[test]
fn pkg_generic_supertype_override_family_does_not_merge_sibling_overload() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let _engine = open_single(root, "app/src/main/kotlin/p/Handler.kt");
    let src = r#"package p

interface Handler<T> { fun handle(v: T) }
class StringHandler : Handler<String> {
    override fun handle(v: String) {}
    fun handle(v: Int) {}
}
"#;
    let path = root.join("app/src/main/kotlin/p/Handler.kt");
    std::fs::write(&path, src).unwrap();
    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&path).unwrap();
    let (l, c) = pos_in(src, "override fun handle", "handle");
    assert!(
        plan_rename(&engine.index, fid, l, c, "handleString").is_err(),
        "same-arity sibling overload must block rename"
    );
}

/// #119/#108: call syntax must bind a function (not a same-named non-callable property), and
/// renaming the property must never rewrite the call site.
#[test]
fn pkg_call_prefers_function_over_property() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    open_single(root, "app/src/main/kotlin/p/Collide.kt");
    let src = r#"package p

val foo = 1
fun foo() = 2

fun useFoo() {
    val a = foo
    val b = foo()
}
"#;
    let path = root.join("app/src/main/kotlin/p/Collide.kt");
    std::fs::write(&path, src).unwrap();
    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&path).unwrap();
    let (cl, cc) = pos_in(src, "val b = foo()", "foo");
    match resolve_at_with_mode(&engine.index, fid, cl, cc, ResolveMode::Strict) {
        Some(ResolvedTarget::WorkspaceDecl(did)) => {
            assert_eq!(engine.index.decl(did).kind, DeclKind::Function)
        }
        other => panic!("expected function call target, got {other:?}"),
    }
    let (pl, pc) = pos_in(src, "val foo = 1", "foo");
    let edits = plan_rename(&engine.index, fid, pl, pc, "bar").unwrap();
    assert!(
        edits.iter().all(|e| e.span.start_line != cl),
        "property rename rewrote the call: {edits:?}"
    );
}

/// #115: Strict extension lookup must not bind an arbitrary same-name extension when the
/// receiver type is unknown; rename of `Int.only` must not touch `"x".only()`.
#[test]
fn pkg_strict_extension_lookup_does_not_cross_unknown_receivers() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    open_single(root, "app/src/main/kotlin/p/Only.kt");
    let src = r#"package p

fun Int.only(): Int = this
fun String.only(): Int = length

fun useOnly() {
    val a = "x".only()
    val b = 1.only()
    val c = 2.only()
}
"#;
    let path = root.join("app/src/main/kotlin/p/Only.kt");
    std::fs::write(&path, src).unwrap();
    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&path).unwrap();
    let (sl, sc) = pos_in(src, "val a = \"x\".only()", "only");
    match resolve_at_with_mode(&engine.index, fid, sl, sc, ResolveMode::Strict) {
        Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
            engine.index.decl(did).receiver_type.as_deref(),
            Some("String"),
            "String literal call must bind String.only"
        ),
        other => panic!("unexpected String-literal target: {other:?}"),
    }
    let (il, ic) = pos_in(src, "fun Int.only", "only");
    let edits = plan_rename(&engine.index, fid, il, ic, "intOnly").unwrap();
    assert!(
        edits.iter().all(|e| e.span.start_line != sl),
        "Int.only rename crossed the String receiver: {edits:?}"
    );
}

/// #115 follow-up: when the receiver type cannot be inferred, the Strict guard must still fire
/// even though a receiver-typed candidate was examined first (`recv_names` becomes `Some(None)`).
/// Otherwise the first same-name extension wins and rename crosses unrelated receivers.
#[test]
fn pkg_strict_extension_lookup_guards_when_receiver_inference_fails() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    open_single(root, "app/src/main/kotlin/p/Only.kt");
    let src = r#"package p

fun Int.only(): Int = this
fun String.only(): Int = length

fun useOnly(cond: Boolean) {
    val x = if (cond) "a" else "b"
    x.only()
}
"#;
    let path = root.join("app/src/main/kotlin/p/Only.kt");
    std::fs::write(&path, src).unwrap();
    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&path).unwrap();
    let (xl, xc) = pos_in(src, "x.only()", "only");
    assert!(
        resolve_at_with_mode(&engine.index, fid, xl, xc, ResolveMode::Strict).is_none(),
        "unknown receiver must not bind an arbitrary same-name extension"
    );
    let (il, ic) = pos_in(src, "fun Int.only", "only");
    let edits = plan_rename(&engine.index, fid, il, ic, "intOnly").unwrap();
    assert!(
        edits.iter().all(|e| e.span.start_line != xl),
        "Int.only rename crossed an unknown-receiver call: {edits:?}"
    );
}

/// Boolean `isFoo` Kotlin properties use `isFoo()` / `setFoo()` from Java. References must
/// include the setter, and rename must map both call sites to the renamed JVM accessors.
#[test]
fn java_boolean_is_property_accessors_rename_correctly() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let jv = root.join("app/src/main/java/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        jv.join("User.java"),
        r#"package com.ex;
public class User {
    void use(Holder h) {
        if (h.isActive()) { h.setActive(false); }
    }
}
"#,
    )
    .unwrap();
    let kt_src = r#"package com.ex
class Holder {
    var isActive: Boolean = true
}
"#;
    std::fs::write(kt.join("Holder.kt"), kt_src).unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&kt.join("Holder.kt")).unwrap();
    let java_fid = engine
        .index
        .file_id_for_path(&jv.join("User.java"))
        .unwrap();
    let (l, c) = pos_in(kt_src, "var isActive", "isActive");

    let refs = find_references(&engine.index, fid, l, c, true);
    let java_refs: Vec<_> = refs.iter().filter(|r| r.file_id == Some(java_fid)).collect();
    assert_eq!(
        java_refs.len(),
        2,
        "Java getter and setter must both be references: {refs:?}"
    );

    let edits = plan_rename(&engine.index, fid, l, c, "isEnabled").unwrap();
    let java_edits: Vec<&str> = edits
        .iter()
        .filter(|e| e.path.ends_with("User.java"))
        .map(|e| e.new_text.as_str())
        .collect();
    assert!(java_edits.contains(&"isEnabled"), "{java_edits:?}");
    assert!(java_edits.contains(&"setEnabled"), "{java_edits:?}");
    assert!(!java_edits.contains(&"setIsEnabled"), "{java_edits:?}");
}

/// `@get:JvmName` on a primary-constructor property is owned by the class occurrence-wise;
/// rename safety must still see it and refuse to rename the pinned accessor.
#[test]
fn java_jvmname_on_primary_ctor_property_blocks_rename() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let jv = root.join("app/src/main/java/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        jv.join("User.java"),
        r#"package com.ex;
public class User {
    void use(Pinned p) { int v = p.getPinned(); }
}
"#,
    )
    .unwrap();
    let kt_src = r#"package com.ex
class Pinned(
    @get:JvmName("getPinned") val pinned: Int,
    @get:JvmName(name = "getCount") val count: Int,
)
"#;
    std::fs::write(kt.join("Pinned.kt"), kt_src).unwrap();
    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&kt.join("Pinned.kt")).unwrap();
    let (l, c) = pos_in(kt_src, "val pinned", "pinned");
    assert!(
        plan_rename(&engine.index, fid, l, c, "locked").is_err(),
        "@get:JvmName accessor on a ctor property must block rename"
    );
    // Named-argument form `@get:JvmName(name = "...")` must be recognized too.
    let (l, c) = pos_in(kt_src, "val count", "count");
    assert!(
        plan_rename(&engine.index, fid, l, c, "total").is_err(),
        "@get:JvmName(name = ...) must block rename"
    );
}

/// `@JvmField` (including on primary-constructor properties) and `const val` expose a JVM field
/// under the property name: Java call sites must be renamed to the field name, not an accessor.
#[test]
fn java_field_backed_properties_use_field_name_on_rename() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let jv = root.join("app/src/main/java/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        jv.join("User.java"),
        r#"package com.ex;
public class User {
    void use(Holder h) {
        boolean b = h.isActive;
        boolean c = Consts.isEnabled;
        boolean d = h.isVisible;
    }
}
"#,
    )
    .unwrap();
    let kt_src = r#"package com.ex
class Holder(@JvmField val isActive: Boolean, @[JvmField] val isVisible: Boolean)
object Consts { const val isEnabled = true }
"#;
    std::fs::write(kt.join("Holder.kt"), kt_src).unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&kt.join("Holder.kt")).unwrap();
    let java_edits = |old: &str, new: &str| -> Vec<String> {
        let (l, c) = pos_in(kt_src, old, old.split_whitespace().last().unwrap());
        plan_rename(&engine.index, fid, l, c, new)
            .unwrap()
            .into_iter()
            .filter(|e| e.path.ends_with("User.java"))
            .map(|e| e.new_text)
            .collect()
    };
    let jvm_field = java_edits("val isActive", "active");
    assert_eq!(jvm_field, vec!["active".to_string()], "@JvmField ctor property");
    let const_val = java_edits("const val isEnabled", "enabled");
    assert_eq!(const_val, vec!["enabled".to_string()], "const val");
    let grouped = java_edits("val isVisible", "visible");
    assert_eq!(grouped, vec!["visible".to_string()], "grouped @[JvmField]");
}

/// A `@JvmName` accessor is pinned by its annotation, which rename does not rewrite: even when
/// the annotation equals the default accessor name, a Java call site must block the rename.
#[test]
fn java_jvmname_accessor_blocks_rename_even_when_equal_to_default() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let jv = root.join("app/src/main/java/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        jv.join("User.java"),
        r#"package com.ex;
public class User {
    void use(Holder h) { int v = h.getValue(); }
}
"#,
    )
    .unwrap();
    let kt_src = r#"package com.ex
class Holder {
    @get:JvmName("getValue")
    val value: Int = 1
    @get:[Suppress("unused") JvmName("getCount")]
    val count: Int = 2
}
"#;
    std::fs::write(kt.join("Holder.kt"), kt_src).unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&kt.join("Holder.kt")).unwrap();
    let (l, c) = pos_in(kt_src, "val value", "value");
    assert!(
        plan_rename(&engine.index, fid, l, c, "amount").is_err(),
        "@JvmName accessor used from Java must block rename"
    );
    // Grouped annotation with JvmName not first: still recorded.
    let (l, c) = pos_in(kt_src, "val count", "count");
    assert!(
        plan_rename(&engine.index, fid, l, c, "total").is_err(),
        "grouped @get:[... JvmName] must block rename"
    );
}

/// Operator-rename guard must not slice stale on-disk text with in-memory spans: an unsaved
/// edit that shifts offsets used to panic (non-char boundary) or silently allow the rename.
#[test]
fn operator_rename_guard_is_robust_to_unsaved_edits() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/p");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let disk = "package p\n\nclass C {\n    operator fun plus(x: C): C = this\n    // é\n}\n";
    let path = kt.join("A.kt");
    std::fs::write(&path, disk).unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&path).unwrap();
    // Sanity: with disk and buffer in sync the operator rename is refused.
    assert!(knav_resolve::can_rename_at(&engine.index, fid, 3, 17).is_err());

    // didChange: prepend 9 ASCII bytes so every in-memory span shifts past the on-disk `é`.
    let edited = format!("{}x{}", "x".repeat(9), disk);
    engine.index.update_file(&path, &edited).unwrap();
    // Must neither panic nor admit the rename.
    assert!(knav_resolve::can_rename_at(&engine.index, fid, 3, 17).is_err());
}

/// Annotation text must not influence the operator-rename guard: a `"fun"` inside an
/// annotation string used to truncate the modifier prefix (unsafe rename admitted), and an
/// `"operator"` inside one used to reject a safe rename.
#[test]
fn operator_guard_ignores_annotation_text() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/p");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src = r#"package p
class A {
    @Deprecated("use fun add instead")
    operator fun plus(o: A): A = this
    @Suppress("operator")
    fun get(i: Int): Int = i
}
"#;
    let path = kt.join("A.kt");
    std::fs::write(&path, src).unwrap();
    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&path).unwrap();
    let (pl, pc) = pos_in(src, "operator fun plus", "plus");
    assert!(
        knav_resolve::can_rename_at(&engine.index, fid, pl, pc).is_err(),
        "annotation containing `fun` must not hide the operator modifier"
    );
    let (gl, gc) = pos_in(src, "fun get", "get");
    assert!(
        knav_resolve::can_rename_at(&engine.index, fid, gl, gc).is_ok(),
        "annotation containing `operator` must not reject a safe rename"
    );
}

/// Kotlin overrides need not repeat `operator`, but convention call sites still exist: the
/// operator guard must inspect the whole override family.
#[test]
fn operator_rename_guard_checks_override_family() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/p");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src = r#"package p
interface Base {
    operator fun get(i: Int): Int
}
class Impl : Base {
    override fun get(i: Int): Int = i
}
"#;
    let path = kt.join("A.kt");
    std::fs::write(&path, src).unwrap();
    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&path).unwrap();
    let (l, c) = pos_in(src, "override fun get", "get");
    assert!(
        knav_resolve::can_rename_at(&engine.index, fid, l, c).is_err(),
        "override inheriting `operator` must still block rename"
    );
}

/// #19: named-argument lookup must use the resolved receiver, never a disjoint-receiver sibling.
#[test]
fn pkg_named_arg_uses_resolved_receiver() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    open_single(root, "app/src/main/kotlin/p/Fmt.kt");
    let src = r#"package p

fun Int.fmt(width: Int) = width
fun String.fmt(width: Int) = width
fun useString(s: String) { s.fmt(width = 4) }
fun useInt(i: Int) { i.fmt(width = 5) }
"#;
    let path = root.join("app/src/main/kotlin/p/Fmt.kt");
    std::fs::write(&path, src).unwrap();
    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&path).unwrap();
    let (al, ac) = pos_in(src, "fun Int.fmt", "width");
    let edits = plan_rename(&engine.index, fid, al, ac, "pad").unwrap();
    let string_line = src
        .lines()
        .position(|l| l.contains("s.fmt(width"))
        .unwrap() as u32;
    assert!(
        edits.iter().all(|e| e.span.start_line != string_line),
        "Int.fmt parameter rename corrupted String.fmt call: {edits:?}"
    );
}

/// #109: secondary-constructor named arguments resolve in Strict mode and participate in rename.
#[test]
fn pkg_secondary_constructor_named_arg_rename() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    open_single(root, "app/src/main/kotlin/p/Sec.kt");
    let src = r#"package p

class Sec {
    constructor(name: String) {
        println(name)
    }
}

fun makeSec() = Sec(name = "x")
"#;
    let path = root.join("app/src/main/kotlin/p/Sec.kt");
    std::fs::write(&path, src).unwrap();
    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&path).unwrap();
    let (nl, nc) = pos_in(src, "Sec(name =", "name");
    assert!(
        knav_resolve::can_rename_at(&engine.index, fid, nl, nc).is_ok(),
        "prepareRename at a secondary-ctor named argument must be non-null"
    );
    let (pl, pc) = pos_in(src, "constructor(name", "name");
    let edits = plan_rename(&engine.index, fid, pl, pc, "label").unwrap();
    assert!(
        edits.iter().any(|e| e.span.start_line == nl),
        "named argument site was not renamed: {edits:?}"
    );
}

/// #112: operator/convention functions cannot be renamed safely (convention call sites are
/// invisible to the occurrence graph), so rename must be rejected for `plus`, `get`,
/// `component1`, and `iterator`.
#[test]
fn pkg_operator_function_rename_is_rejected() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    open_single(root, "app/src/main/kotlin/p/Vec.kt");
    let src = r#"package p

class Vec(val x: Int, val y: Int) {
    operator fun plus(o: Vec): Vec = Vec(x + o.x, y + o.y)
    operator fun get(i: Int): Int = if (i == 0) x else y
    operator fun component1(): Int = x
    operator fun iterator(): Iterator<Int> = listOf(x, y).iterator()
}

fun use(a: Vec, b: Vec) {
    val c = a + b
    val d = a[0]
    val (p, q) = a
    for (item in a) { println(item) }
}
"#;
    let path = root.join("app/src/main/kotlin/p/Vec.kt");
    std::fs::write(&path, src).unwrap();
    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&path).unwrap();
    for (line_substr, needle) in [
        ("operator fun plus", "plus"),
        ("operator fun get", "get"),
        ("operator fun component1", "component1"),
        ("operator fun iterator", "iterator"),
    ] {
        let (l, c) = pos_in(src, line_substr, needle);
        assert!(
            plan_rename(&engine.index, fid, l, c, "renamed").is_err(),
            "operator `{needle}` rename must be rejected"
        );
    }
}

/// #116: Java anonymous class body members belong to an anonymous subtype, so references,
/// implementations, and rename all see the anonymous override.
#[test]
fn pkg_java_anonymous_class_body_is_a_type() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    open_single(root, "app/src/main/java/p/JavaAnon.java");
    std::fs::write(
        root.join("app/src/main/java/p/JavaShape.java"),
        r#"package p;

public interface JavaShape {
    double area();
}
"#,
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
    let anon_path = root.join("app/src/main/java/p/JavaAnon.java");
    std::fs::write(&anon_path, anon).unwrap();
    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let shape_path = root.join("app/src/main/java/p/JavaShape.java");
    let sfid = engine.index.file_id_for_path(&shape_path).unwrap();
    let afid = engine.index.file_id_for_path(&anon_path).unwrap();
    let shape_src = "package p;\n\npublic interface JavaShape {\n    double area();\n}\n";
    let (sl, sc) = pos_in(shape_src, "double area", "area");
    let refs = find_references(&engine.index, sfid, sl, sc, true);
    assert!(
        refs.iter().any(|r| r.file_id == Some(afid)),
        "anonymous override missing from references: {refs:?}"
    );
    let impls = find_implementations(&engine.index, sfid, sl, sc);
    assert!(
        impls.iter().any(|&d| {
            engine.index.decl(d).name == "area" && d.file == afid
        }),
        "anonymous override missing from implementations: {impls:?}"
    );
    let edits = plan_rename(&engine.index, sfid, sl, sc, "size").unwrap();
    assert!(
        edits
            .iter()
            .any(|e| e.path.file_name() == anon_path.file_name()),
        "anonymous override not renamed: {edits:?}"
    );
}

/// #107: the requested new name is checked for capture at the declaration and every reference
/// site: same-scope local, shadowing local, same-arity member overload, and conflicting import.
#[test]
fn pkg_rename_new_name_capture_is_rejected() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    open_single(root, "app/src/main/kotlin/p/Local.kt");
    let local = r#"package p

fun compute() {
    val a = 1
    val b = 2
    println(a + b)
}
"#;
    let lp = root.join("app/src/main/kotlin/p/Local.kt");
    std::fs::write(&lp, local).unwrap();

    let shadow = r#"package p

class Holder {
    val name = "prop"
    fun render(): String {
        val title = "local"
        return name + title
    }
}
"#;
    let sp = root.join("app/src/main/kotlin/p/Shadow.kt");
    std::fs::write(&sp, shadow).unwrap();

    let ops = r#"package p

class Ops {
    fun foo(x: Int): Int = x
    fun bar(x: Int): Int = x + 1
    fun use(): Int = foo(1) + bar(2)
}
"#;
    let op = root.join("app/src/main/kotlin/p/Ops.kt");
    std::fs::write(&op, ops).unwrap();

    std::fs::create_dir_all(root.join("app/src/main/kotlin/a")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/b")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/c")).unwrap();
    let fo = r#"package a
class Foo
"#;
    let fp = root.join("app/src/main/kotlin/a/Foo.kt");
    std::fs::write(&fp, fo).unwrap();
    std::fs::write(root.join("app/src/main/kotlin/b/Bar.kt"), "package b\nclass Bar\n").unwrap();
    std::fs::write(
        root.join("app/src/main/kotlin/c/Uses.kt"),
        "package c\n\nimport a.Foo\nimport b.Bar\n\nfun uses(f: Foo, b: Bar) = f\n",
    )
    .unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let lfid = engine.index.file_id_for_path(&lp).unwrap();
    let sfid = engine.index.file_id_for_path(&sp).unwrap();
    let ofid = engine.index.file_id_for_path(&op).unwrap();
    let ffid = engine.index.file_id_for_path(&fp).unwrap();

    let (l, c) = pos_in(local, "val a =", "a");
    assert!(
        plan_rename(&engine.index, lfid, l, c, "b").is_err(),
        "local rename into an existing same-scope declaration must be rejected"
    );
    let (l, c) = pos_in(shadow, "val name", "name");
    assert!(
        plan_rename(&engine.index, sfid, l, c, "title").is_err(),
        "property rename captured by a local at a reference site must be rejected"
    );
    let (l, c) = pos_in(ops, "fun foo", "foo");
    assert!(
        plan_rename(&engine.index, ofid, l, c, "bar").is_err(),
        "member rename colliding with a same-arity overload must be rejected"
    );
    let (l, c) = pos_in(fo, "class Foo", "Foo");
    assert!(
        plan_rename(&engine.index, ffid, l, c, "Bar").is_err(),
        "type rename that conflicts with a referencing file's import must be rejected"
    );
}

/// #108: extension property vs same-named function: the call binds the function, and renaming
/// the property is rejected when the shared import would be left dangling.
#[test]
fn pkg_extension_property_vs_function_shared_import() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    open_single(root, "app/src/main/kotlin/a/Dark.kt");
    std::fs::create_dir_all(root.join("app/src/main/kotlin/a")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/b")).unwrap();
    let dark = r#"package a

class Config

val Config.isDark: Boolean get() = true

fun Config.isDark(): Boolean = false
"#;
    let dp = root.join("app/src/main/kotlin/a/Dark.kt");
    std::fs::write(&dp, dark).unwrap();
    let use_src = r#"package b

import a.Config
import a.isDark

fun use(c: Config): Boolean {
    return c.isDark && c.isDark()
}
"#;
    let up = root.join("app/src/main/kotlin/b/Use.kt");
    std::fs::write(&up, use_src).unwrap();
    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let ufid = engine.index.file_id_for_path(&up).unwrap();
    let call_line = use_src.lines().position(|l| l.contains("c.isDark()")).unwrap();
    let (cl, cc) = (
        call_line as u32,
        use_src.lines().nth(call_line).unwrap().rfind("isDark").unwrap() as u32,
    );
    match resolve_at_with_mode(&engine.index, ufid, cl, cc, ResolveMode::Strict) {
        Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
            engine.index.decl(did).kind,
            DeclKind::Function,
            "call must bind the extension function, not the property"
        ),
        other => panic!("expected extension function, got {other:?}"),
    }
    let dfid = engine.index.file_id_for_path(&dp).unwrap();
    let (pl, pc) = pos_in(dark, "val Config.isDark", "isDark");
    assert!(
        plan_rename(&engine.index, dfid, pl, pc, "isNight").is_err(),
        "shared-import property rename must be rejected instead of half-renaming"
    );
}
/// #80/#81/#82/#83/#84: `Implement missing members` must preserve varargs and method type
/// parameters, keep same-arity overloads distinct, substitute function-type generic arguments,
/// respect interface delegation, and ignore binary default/inherited implementations.
#[test]
fn batch6_implement_members_vararg_overloads_arrow_generics_delegation_and_binary_defaults() {
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember, MEMBER_IS_DEFAULT};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    let src = r#"package com.ex

interface VarargI {
    fun log(vararg msgs: String)
    fun <T> map(t: T): T
}

interface Over {
    fun f(a: Int)
    fun f(a: String)
}

interface Callback<A, B> {
    fun onA(a: A)
    fun onB(b: B)
}

interface G5 {
    fun g()
    fun h()
}

class V : VarargI
class O : Over
class Cb : Callback<(Int) -> Unit, String>
class Foo5(delegate: G5) : G5 by delegate
class Cmp : Comparator<Int> {
    override fun compare(a: Int, b: Int): Int = a - b
}
class MyThread : Thread(), Runnable
"#;
    let src_path = kt.join("Members.kt");
    std::fs::write(&src_path, src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    engine.set_client_capabilities(literal_code_action_capabilities());

    let default_fn = |name: &str, params: Vec<&str>, ret: &str| {
        let mut m = BinaryMember::new(
            name.to_string(),
            true,
            false,
            false,
            false,
            false,
            false,
            None,
            params.iter().map(|p| p.to_string()).collect(),
            Vec::new(),
            &[],
            ret.to_string(),
        );
        m.flags |= MEMBER_IS_DEFAULT;
        m
    };
    let abstract_fn = |name: &str, params: Vec<&str>, ret: &str| {
        BinaryMember::new(
            name.to_string(),
            true,
            false,
            false,
            false,
            false,
            false,
            None,
            params.iter().map(|p| p.to_string()).collect(),
            Vec::new(),
            &[],
            ret.to_string(),
        )
    };
    engine.index.binary.classes.extend([
        BinaryClass {
            fqn: "java.util.Comparator".to_string(),
            simple_name: "Comparator".to_string(),
            package: "java.util".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![
                abstract_fn("compare", vec!["T", "T"], "Int"),
                default_fn("reversed", vec![], "Comparator"),
                default_fn("thenComparing", vec!["Comparator"], "Comparator"),
            ],
            ctor_params: Vec::new(),
            type_params: vec!["T".to_string()],
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "java.lang.Thread".to_string(),
            simple_name: "Thread".to_string(),
            package: "java.lang".to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![default_fn("run", vec![], "Unit")],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
        BinaryClass {
            fqn: "java.lang.Runnable".to_string(),
            simple_name: "Runnable".to_string(),
            package: "java.lang".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![abstract_fn("run", vec![], "Unit")],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        },
    ]);
    engine.index.binary.rebuild_maps();

    let uri = path_to_uri(&src_path).unwrap();
    let impl_actions = |engine: &mut LspEngine, line: u32| -> Vec<CodeAction> {
        let pos = Position::new(line, 8);
        engine
            .handle_code_action(CodeActionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range: Range::new(pos, pos),
                context: CodeActionContext::default(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .unwrap_or_default()
            .into_iter()
            .filter_map(|c| match c {
                CodeActionOrCommand::CodeAction(a)
                    if a.title.starts_with("Implement missing members") =>
                {
                    Some(a)
                }
                _ => None,
            })
            .collect()
    };
    let stub_text = |a: &CodeAction| {
        a.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri][0]
            .new_text
            .clone()
    };

    // #81: vararg + method type parameter preserved.
    let v = impl_actions(&mut engine, 22);
    assert_eq!(v.len(), 1, "expected one vararg/map action: {v:?}");
    assert_eq!(v[0].title, "Implement missing members (2)");
    let vt = stub_text(&v[0]);
    assert!(vt.contains("override fun log(vararg msgs: String)"), "{vt}");
    assert!(vt.contains("override fun <T> map(t: T): T"), "{vt}");

    // #82: same-arity overloads are both emitted.
    let o = impl_actions(&mut engine, 23);
    assert_eq!(o.len(), 1, "expected one overload action: {o:?}");
    assert_eq!(o[0].title, "Implement missing members (2)");
    let ot = stub_text(&o[0]);
    assert!(ot.contains("override fun f(a: Int)"), "{ot}");
    assert!(ot.contains("override fun f(a: String)"), "{ot}");

    // #83: function type before a comma still substitutes A and B.
    let cb = impl_actions(&mut engine, 24);
    assert_eq!(cb.len(), 1, "expected one generic callback action: {cb:?}");
    assert_eq!(cb[0].title, "Implement missing members (2)");
    let cbt = stub_text(&cb[0]);
    assert!(cbt.contains("override fun onA(a: (Int) -> Unit)"), "{cbt}");
    assert!(cbt.contains("override fun onB(b: String)"), "{cbt}");

    // #84: delegation already provides every G5 member.
    assert!(
        impl_actions(&mut engine, 25).is_empty(),
        "delegated interface must not produce stubs"
    );

    // #80: Comparator defaults + compare override, and Thread.run inherited via Runnable, are complete.
    assert!(
        impl_actions(&mut engine, 26).is_empty(),
        "Comparator<Int> is fully implemented"
    );
    assert!(
        impl_actions(&mut engine, 29).is_empty(),
        "Thread already implements Runnable.run"
    );


}

/// Package for `textDocument/signatureHelp`:
/// #75 UTF-8-safe scanner, #76 generic commas, #77 string templates, #78 binary typealias,
/// #79 direct invocation of function-typed values.
#[test]
fn signature_help_scanner_templates_typealias_and_function_values() {
    use knav_binary::{BUILTIN_JAR_ID, BinaryClass, BinaryClassKind, BinaryParam};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/app");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    let src = r#"package com.app
class Widget(val x: Int)
typealias W = Widget
typealias SB = StringBuilder
class Handler { operator fun invoke(a: Int): String = "" }
val callback: (Int, String) -> Unit = { _, _ -> }
fun <A, B> pairOf(a: A, b: B): Pair<A, B> = a to b
fun target(a: Int, b: String, c: Boolean) {}
fun valueAndClass(v: Any): String = ""
fun demo() {
    target(pairOf<Int, String>(1, "s"), "x", true)
    target(pairOf<Int, String>(1, "s"), b = "x", c = true)
    throw AssertionError("expected: ${valueAndClass(1)}")
    W()
    SB()
    callback(1, "s")
    val h = Handler()
    h(1)
    ééé<Int>(1)
    target(1<2, "s", true)
    target(pairOf<Int, () -> Unit>(1, {}), "x", true)
    target(1<2, 3 > 4)
}
"#;
    let demo_path = kt.join("Demo.kt");
    std::fs::write(&demo_path, src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    engine.index.binary.classes.push(BinaryClass {
        fqn: "java.lang.StringBuilder".to_string(),
        simple_name: "StringBuilder".to_string(),
        package: "java.lang".to_string(),
        kind: BinaryClassKind::Class,
        super_fqn: None,
        interfaces: Vec::new(),
        members: Vec::new(),
        ctor_params: vec![
            vec![],
            vec![BinaryParam {
                name: String::new(),
                ty: "String".to_string(),
                has_default: false,
                is_vararg: false,
            }],
        ],
        type_params: Vec::new(),
        type_param_decls: Vec::new(),
        typealiases: Vec::new(),
        value_class_underlying: None,
        jar_id: BUILTIN_JAR_ID,
        is_deprecated: false,
    });
    engine.index.binary.rebuild_maps();

    let uri = path_to_uri(&demo_path).unwrap();
    let at = |li: usize, needle: &str| -> Position {
        let line = src.lines().nth(li).unwrap();
        let bi = line
            .find(needle)
            .unwrap_or_else(|| panic!("needle {needle:?} not on line {li}: {line:?}"))
            + needle.len();
        Position::new(li as u32, line[..bi].encode_utf16().count() as u32)
    };
    let mut sig = |line: u32, character: u32| -> Option<SignatureHelp> {
        engine.handle_signature_help(SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(line, character),
            },
            work_done_progress_params: Default::default(),
            context: None,
        })
    };

    // #76 positional + named: the comma inside `pairOf<Int, String>` must not shift the index.
    let p = at(10, r#"target(pairOf<Int, String>(1, "s"),"#);
    let sh = sig(p.line, p.character).expect("positional signature help");
    assert_eq!(sh.active_parameter, Some(1), "positional active parameter");
    assert_eq!(
        sh.signatures[sh.active_signature.unwrap() as usize].label,
        "fun target(a: Int, b: String, c: Boolean)"
    );

    let p = at(11, r#"target(pairOf<Int, String>(1, "s"), b ="#);
    let sh = sig(p.line, p.character).expect("named signature help");
    assert_eq!(sh.active_parameter, Some(1), "named active parameter");

    // #77 a call inside `${...}` must be the innermost call, not the enclosing AssertionError.
    let p = at(12, "valueAndClass(");
    let sh = sig(p.line, p.character).expect("template signature help");
    assert!(
        sh.signatures[0].label.contains("valueAndClass"),
        "expected valueAndClass, got {:?}",
        sh.signatures[0].label
    );

    // #78 typealias to workspace and to a binary/JDK type.
    let p = at(13, "W(");
    let sh = sig(p.line, p.character).expect("workspace typealias signature help");
    assert!(sh.signatures[0].label.contains("Widget"));
    let p = at(14, "SB(");
    let sh = sig(p.line, p.character).expect("binary typealias signature help");
    assert!(
        sh.signatures
            .iter()
            .any(|s| s.label.contains("StringBuilder")),
        "expected StringBuilder constructors, got {:?}",
        sh.signatures.iter().map(|s| &s.label).collect::<Vec<_>>()
    );

    // #79 direct invocation of function-typed values.
    let p = at(15, "callback(");
    let sh = sig(p.line, p.character).expect("function value signature help");
    assert!(sh.signatures[0].label.contains("invoke"));
    assert_eq!(sh.signatures[0].parameters.as_ref().unwrap().len(), 2);
    let p = at(17, "h(");
    let sh = sig(p.line, p.character).expect("operator invoke signature help");
    assert!(
        sh.signatures[0].label.contains("invoke"),
        "got {:?}",
        sh.signatures[0].label
    );

    // #75 must not panic on a non-ASCII identifier immediately before `<Type>(`.
    let p = at(18, "ééé<Int>(");
    let _ = sig(p.line, p.character);

    // An unspaced comparison (`1<2`) must not be mistaken for an unterminated generic list,
    // which used to swallow the following comma and hide signature help entirely.
    let cmp_line = src.lines().position(|l| l.contains("1<2")).unwrap();
    let p = at(cmp_line, "target(1<2,");
    let sh = sig(p.line, p.character).expect("signature help after unspaced comparison");
    assert_eq!(sh.active_parameter, Some(1), "comparison comma must count");

    // A `)` inside a function type in a generic argument list must not end the lookahead.
    let fn_type_line = src.lines().position(|l| l.contains("() -> Unit>(1,")).unwrap();
    let p = at(fn_type_line, r#"target(pairOf<Int, () -> Unit>(1, {}),"#);
    let sh = sig(p.line, p.character).expect("signature help after generic with function type");
    assert_eq!(sh.active_parameter, Some(1), "inner generic comma must not count");

    // A later spaced comparison must not be mistaken for the generic close.
    let cmp2_line = src.lines().position(|l| l.contains("target(1<2, 3 > 4)")).unwrap();
    let p = at(cmp2_line, "target(1<2,");
    let sh = sig(p.line, p.character).expect("signature help with later comparison");
    assert_eq!(sh.active_parameter, Some(1), "comparison `>` is not a generic close");
}

/// #387: after a named argument, the next positional argument binds to the first free parameter
/// (Kotlin's rule), and commas inside generic type arguments never count as separators.
#[test]
fn signature_help_skips_named_arguments_and_generic_commas() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/app");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    let src = r#"package com.app
fun <A, B> pairOf(a: A, b: B): Pair<A, B> = a to b
fun target(a: Int, b: String, c: Boolean) {}
fun demo() {
    target(b = "x", |)
    target(a = pairOf<Int, String>(1, "s"), |)
    target(1, |)
}
"#;
    let demo_path = kt.join("Demo.kt");
    std::fs::write(&demo_path, src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    let uri = path_to_uri(&demo_path).unwrap();
    let at = |li: usize, needle: &str| -> Position {
        let line = src.lines().nth(li).unwrap();
        let bi = line
            .find(needle)
            .unwrap_or_else(|| panic!("needle {needle:?} not on line {li}: {line:?}"))
            + needle.len();
        Position::new(li as u32, line[..bi].encode_utf16().count() as u32)
    };
    let sig = |engine: &mut LspEngine, line: u32, character: u32| -> Option<SignatureHelp> {
        engine.handle_signature_help(SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(line, character),
            },
            work_done_progress_params: Default::default(),
            context: None,
        })
    };

    // `b` was consumed by the named argument, so the positional argument being typed is `a`.
    let p = at(4, r#"target(b = "x", "#);
    let sh = sig(&mut engine, p.line, p.character).expect("signature after named argument");
    assert_eq!(
        sh.active_parameter,
        Some(0),
        "after `b = ...` the next positional argument binds `a`"
    );

    // The comma in `pairOf<Int, String>` is a generic separator, not an argument separator.
    let p = at(5, r#"target(a = pairOf<Int, String>(1, "s"), "#);
    let sh = sig(&mut engine, p.line, p.character).expect("signature after generic named arg");
    assert_eq!(
        sh.active_parameter,
        Some(1),
        "generic comma must not consume a parameter slot"
    );

    // A plain positional argument still advances to the next slot.
    let p = at(6, "target(1, ");
    let sh = sig(&mut engine, p.line, p.character).expect("signature after positional arg");
    assert_eq!(sh.active_parameter, Some(1), "positional argument advances");
}

/// #72: the alias token of `import p.Widget as W` is itself a navigable reference.
#[test]
fn import_alias_token_is_navigable() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    std::fs::create_dir_all(root.join("app")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let util = root.join("app/src/main/kotlin/probe/util");
    let app = root.join("app/src/main/kotlin/probe/app");
    std::fs::create_dir_all(&util).unwrap();
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        util.join("Widget.kt"),
        "package probe.util\n\nclass Widget {\n    val id: String = \"w\"\n}\n",
    )
    .unwrap();
    let main_path = app.join("Main.kt");
    let main_src = "package probe.app\n\nimport probe.util.Widget as W\n\nfun use(w: W) = w.id\n";
    std::fs::write(&main_path, main_src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let canon = std::fs::canonicalize(&main_path).unwrap();
    let uri = path_to_uri(&canon).unwrap();
    let import_line = main_src
        .lines()
        .position(|l| l.contains("import probe.util.Widget as W"))
        .unwrap() as u32;
    let alias_col = main_src
        .lines()
        .nth(import_line as usize)
        .unwrap()
        .rfind('W')
        .unwrap() as u32;

    let def = engine.handle_definition(GotoDefinitionParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: Position::new(import_line, alias_col),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    });
    assert!(
        def.is_some(),
        "definition on the import alias token must resolve"
    );

    let hover = engine.handle_hover(HoverParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri },
            position: Position::new(import_line, alias_col),
        },
        work_done_progress_params: Default::default(),
    });
    assert!(
        hover.is_some(),
        "hover on the import alias token must resolve"
    );
}

fn cursor_after(src: &str, line_substr: &str, marker: &str) -> (u32, u32) {
    for (i, line) in src.lines().enumerate() {
        if line.contains(line_substr) {
            let p = line
                .find(marker)
                .unwrap_or_else(|| panic!("marker {marker:?} not on {line:?}"));
            return (i as u32, (p + marker.len()) as u32);
        }
    }
    panic!("line containing {line_substr:?} not found")
}

fn complete_at_uri(
    eng: &mut LspEngine,
    uri: &lsp_types::Uri,
    line: u32,
    col: u32,
) -> Vec<CompletionItem> {
    let req = Request {
        id: RequestId::from(1),
        method: "textDocument/completion".to_string(),
        params: serde_json::to_value(CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(line, col),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .unwrap(),
    };
    let resp = dispatch_request(eng, req);
    let val = resp.response_result.expect("completion ok");
    let list: CompletionList = serde_json::from_value(val).unwrap();
    list.items
}

fn labels(items: &[CompletionItem]) -> Vec<&str> {
    items.iter().map(|i| i.label.as_str()).collect()
}

/// #94: string/char literal receivers must behave like `String`/`Char` receivers.
#[test]
fn completion_string_and_char_literal_receivers() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src = r#"package com.ex
fun f() { "x". }
fun g() { 'c'. }
fun h() { "x".len }
"#;
    std::fs::write(kt.join("Main.kt"), src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&kt.join("Main.kt")).unwrap();

    let (l, c) = cursor_after(src, "\"x\". }", "\"x\".");
    let items = complete_at_uri(&mut engine, &uri, l, c);
    let ls = labels(&items);
    assert!(ls.contains(&"length"), "String literal receiver missed length: {ls:?}");
    assert!(ls.contains(&"substring"), "String literal receiver missed substring: {ls:?}");

    let (l, c) = cursor_after(src, "'c'. }", "'c'.");
    let items = complete_at_uri(&mut engine, &uri, l, c);
    let ls = labels(&items);
    assert!(!ls.is_empty(), "Char literal receiver returned nothing");

    let (l, c) = cursor_after(src, "\"x\".len", "\"x\".len");
    let items = complete_at_uri(&mut engine, &uri, l, c);
    let ls = labels(&items);
    assert!(ls.contains(&"length"), "prefixed literal receiver missed length: {ls:?}");
}

/// #95: smart-cast members at the end of brace-less when/if branch expressions.
#[test]
fn completion_smart_cast_at_end_of_braceless_branch() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src = r#"package com.ex
open class ZqBase
class ZqSub : ZqBase() { fun zzzMember() {} }
fun f(b: ZqBase) { when (b) { is ZqSub -> b. } }
fun g(b: ZqBase) { if (b is ZqSub) b. }
fun h(b: ZqBase) { when (b) { is ZqSub -> { b. } } }
"#;
    std::fs::write(kt.join("Main.kt"), src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&kt.join("Main.kt")).unwrap();

    for (line_sub, marker) in [
        ("is ZqSub -> b. }", "-> b."),
        ("if (b is ZqSub) b.", "b is ZqSub) b."),
        ("is ZqSub -> { b.", "{ b."),
    ] {
        let (l, c) = cursor_after(src, line_sub, marker);
        let items = complete_at_uri(&mut engine, &uri, l, c);
        let ls = labels(&items);
        assert!(
            ls.contains(&"zzzMember"),
            "smart cast member missing for {line_sub:?}: {ls:?}"
        );
    }
}

/// #96: Java `this.` / `super.` at end of expression while typing.
#[test]
fn completion_java_this_and_super_at_eol() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let jv = root.join("app/src/main/java/com/ex");
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src = r#"package com.ex;
class ZqA { int zqField; void zqMethod() { this. } }
class ZqB extends ZqA { void other() { super. } }
"#;
    std::fs::write(jv.join("Main.java"), src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&jv.join("Main.java")).unwrap();

    let (l, c) = cursor_after(src, "this.", "this.");
    let items = complete_at_uri(&mut engine, &uri, l, c);
    let ls = labels(&items);
    assert!(ls.contains(&"zqField"), "Java this. missed field: {ls:?}");
    assert!(ls.contains(&"zqMethod"), "Java this. missed method: {ls:?}");

    let (l, c) = cursor_after(src, "super.", "super.");
    let items = complete_at_uri(&mut engine, &uri, l, c);
    let ls = labels(&items);
    assert!(ls.contains(&"zqField"), "Java super. missed inherited field: {ls:?}");
    assert!(ls.contains(&"zqMethod"), "Java super. missed inherited method: {ls:?}");
}

/// #97: expected-type completion for expression-bodied functions and getters.
#[test]
fn completion_expected_type_for_expression_bodied_function_and_getter() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src = concat!(
        "package com.ex\n",
        "enum class ZqE { AAA, BBB }\n",
        "fun zqFun(): ZqE =",
        "\nval zqP: ZqE get() =",
        "\n",
    );
    std::fs::write(kt.join("Main.kt"), src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&kt.join("Main.kt")).unwrap();

    for line_sub in ["fun zqFun(): ZqE =", "val zqP: ZqE get() ="] {
        let (l, c) = cursor_after(src, line_sub, line_sub);
        let items = complete_at_uri(&mut engine, &uri, l, c);
        let ls = labels(&items);
        assert!(
            ls.iter().any(|l| *l == "ZqE.AAA" || *l == "AAA"),
            "expected-type enum entry missing for {line_sub:?}: {ls:?}"
        );
        assert!(
            ls.iter().any(|l| *l == "ZqE.BBB" || *l == "BBB"),
            "expected-type enum entry missing for {line_sub:?}: {ls:?}"
        );
    }
}

/// #98: override stubs substitute generic supertype arguments.
#[test]
fn completion_override_substitutes_generic_supertype_arguments() {
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember};

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let jv = root.join("app/src/main/java/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let ksrc = concat!(
        "package com.ex\n",
        "interface ZqI<T> { fun zqM(t: T): T }\n",
        "class ZqImpl : ZqI<String> {\n",
        "    override fun ",
        "\n}\n",
    );
    std::fs::write(kt.join("Main.kt"), ksrc).unwrap();
    let jsrc = concat!(
        "package com.ex;\n",
        "import java.util.Comparator;\n",
        "class ZqJ implements Comparator<String> {\n",
        "    @Override public ",
        "\n}\n",
    );
    std::fs::write(jv.join("Main.java"), jsrc).unwrap();
    // Two-level generic supertype chain: `Mid<T> : Base<T>` must not lose `T` at the hop.
    let k2src = concat!(
        "package com.ex\n",
        "interface ZqMid<T> : ZqI<T>\n",
        "class ZqImpl2 : ZqMid<String> {\n",
        "    override fun zqM",
        "\n}\n",
    );
    std::fs::write(kt.join("Two.kt"), k2src).unwrap();
    // Binary generic supertype: `ArrayList<String>` -> `AbstractList<E>` must carry `String`.
    let k3src = concat!(
        "package com.ex\n",
        "import java.util.ArrayList\n",
        "class ZqList : ArrayList<String> {\n",
        "    override fun zqGet",
        "\n}\n",
    );
    std::fs::write(kt.join("Three.kt"), k3src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    engine.index.binary.classes.push(BinaryClass {
        fqn: "java.util.Comparator".to_string(),
        simple_name: "Comparator".to_string(),
        package: "java.util".to_string(),
        kind: BinaryClassKind::Interface,
        super_fqn: None,
        interfaces: Vec::new(),
        members: vec![BinaryMember::new(
            "compare",
            true,
            false,
            false,
            false,
            false,
            false,
            None,
            vec!["T".to_string(), "T".to_string()],
            vec!["a".to_string(), "b".to_string()],
            &[],
            "Int",
        )],
        ctor_params: Vec::new(),
        type_params: vec!["T".to_string()],
        type_param_decls: Vec::new(),
        typealiases: Vec::new(),
        value_class_underlying: None,
        jar_id: knav_binary::BUILTIN_JAR_ID,
        is_deprecated: false,
    });
    engine.index.binary.classes.push(BinaryClass {
        fqn: "java.util.ArrayList".to_string(),
        simple_name: "ArrayList".to_string(),
        package: "java.util".to_string(),
        kind: BinaryClassKind::Class,
        super_fqn: Some("java.util.AbstractList".to_string()),
        interfaces: Vec::new(),
        members: Vec::new(),
        ctor_params: Vec::new(),
        type_params: vec!["E".to_string()],
        type_param_decls: Vec::new(),
        typealiases: Vec::new(),
        value_class_underlying: None,
        jar_id: knav_binary::BUILTIN_JAR_ID,
        is_deprecated: false,
    });
    engine.index.binary.classes.push(BinaryClass {
        fqn: "java.util.AbstractList".to_string(),
        simple_name: "AbstractList".to_string(),
        package: "java.util".to_string(),
        kind: BinaryClassKind::Class,
        super_fqn: None,
        interfaces: Vec::new(),
        members: vec![BinaryMember::new(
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
        ctor_params: Vec::new(),
        type_params: vec!["E".to_string()],
        type_param_decls: Vec::new(),
        typealiases: Vec::new(),
        value_class_underlying: None,
        jar_id: knav_binary::BUILTIN_JAR_ID,
        is_deprecated: false,
    });
    engine.index.binary.rebuild_maps();

    let kuri = path_to_uri(&kt.join("Main.kt")).unwrap();
    let (l, c) = cursor_after(ksrc, "override fun ", "override fun ");
    let items = complete_at_uri(&mut engine, &kuri, l, c);
    let item = items
        .iter()
        .find(|i| i.label == "zqM")
        .unwrap_or_else(|| panic!("zqM missing: {:?}", labels(&items)));
    let ins = item.insert_text.as_deref().unwrap_or("");
    assert!(
        ins.contains("t: String): String"),
        "override stub did not substitute I<String>: {ins:?}"
    );
    assert!(!ins.contains("T"), "raw type parameter leaked: {ins:?}");

    let juri = path_to_uri(&jv.join("Main.java")).unwrap();
    let (l, c) = cursor_after(jsrc, "@Override public ", "@Override public ");
    let items = complete_at_uri(&mut engine, &juri, l, c);
    let item = items
        .iter()
        .find(|i| i.label == "compare")
        .unwrap_or_else(|| panic!("compare missing: {:?}", labels(&items)));
    let ins = item.insert_text.as_deref().unwrap_or("");
    assert!(
        ins.contains("String a") && ins.contains("String b"),
        "binary override stub did not substitute Comparator<String>: {ins:?}"
    );

    let k2uri = path_to_uri(&kt.join("Two.kt")).unwrap();
    let (l, c) = cursor_after(k2src, "override fun zqM", "override fun zqM");
    let items = complete_at_uri(&mut engine, &k2uri, l, c);
    let item = items
        .iter()
        .find(|i| i.label == "zqM")
        .unwrap_or_else(|| panic!("zqM missing: {:?}", labels(&items)));
    let ins = item.insert_text.as_deref().unwrap_or("");
    assert!(
        ins.contains(": String") && !ins.contains(": T"),
        "two-level generic supertype not substituted: {ins:?}"
    );

    let k3uri = path_to_uri(&kt.join("Three.kt")).unwrap();
    let (l, c) = cursor_after(k3src, "override fun zqGet", "override fun zqGet");
    let items = complete_at_uri(&mut engine, &k3uri, l, c);
    let item = items
        .iter()
        .find(|i| i.label == "zqGet")
        .unwrap_or_else(|| panic!("zqGet missing: {:?}", labels(&items)));
    let ins = item.insert_text.as_deref().unwrap_or("");
    assert!(
        ins.contains(": String"),
        "binary supertype argument not carried through AbstractList<E>: {ins:?}"
    );
}

fn package_line_col_of(src: &str, needle: &str) -> (u32, u32) {
    let off = src.find(needle).expect("needle in source");
    let before = &src[..off];
    let line = before.matches('\n').count() as u32;
    let col = off - before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    (line, col as u32)
}

#[test]
fn package_inlay_hints_lexing_generics_java_ctors_types_and_range() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let jv = root.join("app/src/main/java/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    let kt_src = r#"package com.ex

fun draw(width: Int, height: Int) {}
fun pair(ch: Char, limit: Int) {}
fun take(text: String, count: Int) {}
fun consume(map: Map<String, Int>, other: Int) {}
fun <K, V> emptyMap(): Map<K, V> = TODO()
fun <T> wrap(t: T): List<T> = listOf(t)
fun make(): Int = 1

fun demo() {
    draw(
        // w, h
        100,
        200,
    )
    pair(',', 2)
    take("""raw, string""", 3)
    consume(emptyMap<String, Int>(), 1)
    unknownObj.draw(1, 2)
    val genericValue = emptyMap<String, Int>()
    val lambdaValue = { 1 }
    val wrapped = wrap(1)
    val concrete = make()
}
"#;
    let kt_path = kt.join("Main.kt");
    std::fs::write(&kt_path, kt_src).unwrap();

    let java_src = r#"package com.ex;
public class JavaCtor {
    public JavaCtor(int first, String second) {}
    void demo() {
        new JavaCtor(1, "x");
    }
}
"#;
    let java_path = jv.join("JavaCtor.java");
    std::fs::write(&java_path, java_src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    let uri = path_to_uri(&kt_path).unwrap();
    let all = engine
        .handle_inlay_hints(InlayHintParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(0, 0), Position::new(1000, 0)),
            work_done_progress_params: Default::default(),
        })
        .unwrap();

    let label = |h: &InlayHint| match &h.label {
        InlayHintLabel::String(s) => s.clone(),
        _ => String::new(),
    };
    let on_line = |l: u32| -> Vec<String> {
        all.iter()
            .filter(|h| h.position.line == l)
            .map(label)
            .collect()
    };

    // #29: comments with commas/parens never split args or receive hints.
    let draw_line = package_line_col_of(kt_src, "draw(").0 + 1;
    let draw_first_arg = package_line_col_of(kt_src, "        100,").0;
    let draw_second_arg = package_line_col_of(kt_src, "        200,").0;
    assert_eq!(on_line(draw_first_arg), vec!["width ="], "comment must not shift hints");
    assert_eq!(on_line(draw_second_arg), vec!["height ="]);
    assert!(!on_line(draw_line).iter().any(|l| l.contains("h =") || l.contains("w =")));

    // #29: char literal comma and triple-quoted raw string are not argument separators.
    let pair_line = package_line_col_of(kt_src, "    pair(',', 2)").0;
    assert_eq!(on_line(pair_line), vec!["ch =", "limit ="]);
    let take_line = package_line_col_of(kt_src, "    take(").0;
    assert_eq!(on_line(take_line), vec!["text =", "count ="]);

    // #90: comma inside explicit generic type arguments does not split arguments.
    let consume_line = package_line_col_of(kt_src, "    consume(").0;
    let consume_src = kt_src.lines().nth(consume_line as usize).unwrap();
    let consume_hints: Vec<(u32, String)> = all
        .iter()
        .filter(|h| h.position.line == consume_line)
        .map(|h| (h.position.character, label(h)))
        .collect();
    assert!(
        consume_hints.contains(&(consume_src.find("emptyMap").unwrap() as u32, "map =".to_string()))
            && consume_hints.contains(&(consume_src.rfind(", 1)").unwrap() as u32 + 2, "other =".to_string())),
        "generic type-argument comma must not shift argument indexes: {consume_hints:?}"
    );
    assert!(
        !consume_hints.iter().any(|(c, l)| *c == consume_src.find("Int").unwrap() as u32 && l == "other ="),
        "hint painted on a type argument: {consume_hints:?}"
    );

    // #29: unresolved receiver gets zero hints under Strict resolution.
    let unknown_line = package_line_col_of(kt_src, "    unknownObj.draw").0;
    assert!(on_line(unknown_line).is_empty(), "unresolved receiver must not get bogus hints");

    // #91: never render bare type variables or the erased `Function` marker.
    for marker in [
        "    val genericValue",
        "    val lambdaValue",
        "    val wrapped",
    ] {
        let l = package_line_col_of(kt_src, marker).0;
        for lbl in on_line(l) {
            assert!(
                !lbl.contains(": T")
                    && !lbl.contains(": K")
                    && !lbl.contains(": V")
                    && !lbl.contains("Function")
                    && !lbl.contains("<T")
                    && !lbl.contains("<K"),
                "bogus TYPE hint {lbl:?} on {marker}"
            );
        }
    }
    let concrete_line = package_line_col_of(kt_src, "    val concrete").0;
    assert!(
        on_line(concrete_line).iter().any(|l| l == ": Int"),
        "concrete inferred hint must survive: {:?}",
        on_line(concrete_line)
    );

    // #92: Java `new Foo(...)` gets constructor parameter hints (`param:` form).
    let juri = path_to_uri(&java_path).unwrap();
    let jh = engine
        .handle_inlay_hints(InlayHintParams {
            text_document: TextDocumentIdentifier { uri: juri },
            range: Range::new(Position::new(0, 0), Position::new(100, 0)),
            work_done_progress_params: Default::default(),
        })
        .unwrap();
    let jline = package_line_col_of(java_src, "        new JavaCtor").0;
    let jlabels: Vec<String> = jh
        .iter()
        .filter(|h| h.position.line == jline)
        .map(label)
        .collect();
    assert_eq!(jlabels, vec!["first:", "second:"], "Java ctor hints missing");

    // #93: full (line, character) half-open range filtering; empty range yields nothing.
    let hint = all
        .iter()
        .find(|h| h.position.line == concrete_line)
        .expect("concrete hint");
    let empty = engine
        .handle_inlay_hints(InlayHintParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(hint.position, hint.position),
            work_done_progress_params: Default::default(),
        })
        .unwrap();
    assert!(empty.is_empty(), "empty range must return no hints, got {empty:?}");
    let ends_at_line_start = engine
        .handle_inlay_hints(InlayHintParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(0, 0), Position::new(concrete_line, 0)),
            work_done_progress_params: Default::default(),
        })
        .unwrap();
    assert!(
        !ends_at_line_start.iter().any(|h| h.position.line == concrete_line),
        "end line is exclusive"
    );
    let contains_hint = engine
        .handle_inlay_hints(InlayHintParams {
            text_document: TextDocumentIdentifier { uri },
            range: Range::new(Position::new(concrete_line, 0), hint.position),
            work_done_progress_params: Default::default(),
        })
        .unwrap();
    assert!(
        !contains_hint.iter().any(|h| h.position == hint.position),
        "hint at exclusive end must be excluded"
    );
}

#[test]
fn package_semantic_tokens_type_param_declaration_and_local_function() {
    use knav_resolve::semantic_tokens::*;

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let jv = root.join("app/src/main/java/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&jv).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

    let kt_src = "package com.ex\n\nfun outer() {\n    fun inner(x: Int): Int = x + 1\n    println(inner(1))\n}\n\nclass GenericBox<T : Any> {\n    fun <R> identity(r: R): R = r\n}\n";
    std::fs::write(kt.join("LocalFun.kt"), kt_src).unwrap();
    let java_src =
        "package com.ex;\npublic class JBox<T> {\n    public <R> R id(R r) { return r; }\n}\n";
    std::fs::write(jv.join("JBox.java"), java_src).unwrap();

    let engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let p = std::fs::canonicalize(kt.join("LocalFun.kt")).unwrap();
    let fid = engine.index.file_id_for_path(&p).unwrap();
    let toks = collect_semantic_tokens(&engine.index, fid);

    // #89: local function is `function`, not `method`.
    let (il, ic) = package_line_col_of(kt_src, "inner(x: Int)");
    let inner = toks
        .iter()
        .find(|t| t.span.start_line == il && t.span.start_col == ic)
        .expect("inner token");
    assert_eq!(inner.token_type, TOK_FUNCTION, "local function must be TOK_FUNCTION");

    // #86: type-parameter declarations carry `declaration`, references do not.
    let (tl, tc) = package_line_col_of(kt_src, "T : Any");
    let t = toks
        .iter()
        .find(|t| t.span.start_line == tl && t.span.start_col == tc)
        .expect("T decl token");
    assert_ne!(t.modifiers & MOD_DECLARATION, 0, "class type parameter declaration");
    let (rl, rc) = package_line_col_of(kt_src, "R> identity");
    let r = toks
        .iter()
        .find(|t| t.span.start_line == rl && t.span.start_col == rc)
        .expect("R decl token");
    assert_ne!(r.modifiers & MOD_DECLARATION, 0, "function type parameter declaration");
    let (ref_l, ref_c) = package_line_col_of(kt_src, "r: R)");
    let r_ref = toks
        .iter()
        .find(|t| t.span.start_line == ref_l && t.span.start_col == ref_c + 3)
        .expect("R reference token");
    assert_eq!(r_ref.modifiers & MOD_DECLARATION, 0, "reference is not a declaration");

    // #86: Java type parameters share the same branch.
    let jp = std::fs::canonicalize(jv.join("JBox.java")).unwrap();
    let jfid = engine.index.file_id_for_path(&jp).unwrap();
    let jtoks = collect_semantic_tokens(&engine.index, jfid);
    for needle in ["T>", "R> R id"] {
        let (l, c) = package_line_col_of(java_src, needle);
        let tok = jtoks
            .iter()
            .find(|t| t.span.start_line == l && t.span.start_col == c)
            .unwrap_or_else(|| panic!("Java type parameter token {needle}"));
        assert_ne!(tok.modifiers & MOD_DECLARATION, 0, "Java type param {needle}");
    }
}

/// #216: `workspace/didChangeWatchedFiles` is dynamic-registration only (LSP has no static
/// server capability for it), so the server must ask the client to register watchers.
#[test]
fn watched_files_dynamic_registration_request() {
    assert!(
        LspEngine::watched_files_registration_request(&ClientCapabilities::default()).is_none(),
        "no registration request without dynamicRegistration support"
    );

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
    let req = LspEngine::watched_files_registration_request(&caps).expect("registration request");
    assert_eq!(req.method, "client/registerCapability");

    // The server actually sends the registration request over the connection.
    let (server_conn, client_conn) = lsp_server::Connection::memory();
    register_watched_files(&server_conn, &caps).unwrap();
    match client_conn.receiver.recv().unwrap() {
        Message::Request(sent) => assert_eq!(sent.method, "client/registerCapability"),
        other => panic!("expected registerCapability request, got {other:?}"),
    }
    // ... and stays silent when the client cannot handle dynamic registration.
    let (server_conn, client_conn) = lsp_server::Connection::memory();
    register_watched_files(&server_conn, &ClientCapabilities::default()).unwrap();
    assert!(client_conn.receiver.try_recv().is_err());

    let params: RegistrationParams = serde_json::from_value(req.params).unwrap();
    assert_eq!(params.registrations.len(), 1);
    let reg = &params.registrations[0];
    assert_eq!(reg.method, "workspace/didChangeWatchedFiles");
    let opts: DidChangeWatchedFilesRegistrationOptions =
        serde_json::from_value(reg.register_options.clone().unwrap()).unwrap();
    let patterns: Vec<String> = opts
        .watchers
        .into_iter()
        .map(|w| match w.glob_pattern {
            GlobPattern::String(s) => s,
            GlobPattern::Relative(_) => panic!("expected a string glob pattern"),
        })
        .collect();
    for ext in ["kt", "kts", "java", "xml"] {
        assert!(
            patterns.iter().any(|p| p == &format!("**/*.{ext}")),
            "watchers must cover Kotlin, Kotlin scripts, Java and XML as separate patterns: {patterns:?}"
        );
    }
    assert!(
        !patterns.iter().any(|p| p.contains('{') || p.contains('}')),
        "brace expansion is not guaranteed by LSP client globs: {patterns:?}"
    );
}

/// Watched-file events must be scoped exactly like startup discovery: `.kts` Gradle
/// scripts are workspace sources, while files under `build/` that are not declared
/// generated source roots never enter the index.
#[test]
fn watched_files_only_index_workspace_sources() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(kt.join("Seed.kt"), "package com.ex\nclass Seed\n").unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    // `.kts` below a real source dir: admitted as a Gradle build script (#135).
    let gradle_script = kt.join("scripts.kts");
    std::fs::write(&gradle_script, "val scriptOnly = 1\n").unwrap();
    // Build output outside the declared source/generated roots: rejected by location.
    let build_dir = root.join("app/build/tmp/kotlin-classes/debug/com/ex");
    std::fs::create_dir_all(&build_dir).unwrap();
    let build_output = build_dir.join("Built.kt");
    std::fs::write(&build_output, "package com.ex\nclass BuiltOnly\n").unwrap();

    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![
            FileEvent {
                uri: path_to_uri(&gradle_script).unwrap(),
                typ: FileChangeType::CREATED,
            },
            FileEvent {
                uri: path_to_uri(&build_output).unwrap(),
                typ: FileChangeType::CREATED,
            },
        ],
    });

    let gradle_fid = engine
        .index
        .file_id_for_path(&gradle_script)
        .expect(".kts must be indexed by the watcher");
    assert!(
        engine.index.is_build_script(gradle_fid),
        "a .kts source is always a build script for scoring"
    );
    assert!(
        engine.index.file_id_for_path(&build_output).is_none(),
        "build output outside declared source roots must not be indexed"
    );
    assert!(engine.index.search_symbols("BuiltOnly", 10).is_empty());

    // Positive control: a genuine new workspace source is still picked up.
    let fresh = kt.join("Fresh.kt");
    std::fs::write(&fresh, "package com.ex\nclass FreshlyAdded\n").unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: path_to_uri(&fresh).unwrap(),
            typ: FileChangeType::CREATED,
        }],
    });
    assert!(engine.index.file_id_for_path(&fresh).is_some());
    assert!(!engine.index.search_symbols("FreshlyAdded", 10).is_empty());
}

/// #218: a watched-file DELETED event for a document the client still has open must keep
/// the buffer overlay (and index entry) alive until didClose, mirroring the CHANGED branch.
#[test]
fn watched_files_deleted_preserves_open_document_overlay() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let a_kt = kt.join("A.kt");
    std::fs::write(&a_kt, "package com.ex\nclass OnDiskOnly\n").unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    let uri = path_to_uri(&a_kt).unwrap();
    let text = "package com.ex\nclass OpenBuffer {\n    fun unsavedOnly(): Int = 1\n    fun caller() {\n        unsaved\n    }\n}\n";
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "kotlin".to_string(),
            version: 1,
            text: text.to_string(),
        },
    });
    let fid = engine.index.file_id_for_path(&a_kt).unwrap();
    assert!(engine.index.text_overlays.contains_key(&fid));

    // The file disappears from disk while the buffer is still open.
    std::fs::remove_file(&a_kt).unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: uri.clone(),
            typ: FileChangeType::DELETED,
        }],
    });

    assert!(
        engine.index.text_overlays.contains_key(&fid),
        "open overlay must survive a watched-file DELETED event"
    );
    assert_eq!(
        engine.index.file_id_for_path(&a_kt),
        Some(fid),
        "index path mapping must survive while the document is open"
    );

    // Completion is served from the unsaved buffer, not from disk.
    let completion = engine
        .handle_completion(CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(4, 15),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .expect("completion from open overlay after disk deletion");
    let items = match completion {
        CompletionResponse::List(list) => list.items,
        CompletionResponse::Array(items) => items,
    };
    assert!(
        items.iter().any(|i| i.label == "unsavedOnly"),
        "expected unsavedOnly from the open buffer, got {:?}",
        items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    // Hover resolves the open buffer's class name too.
    assert!(
        engine
            .handle_hover(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(1, 8),
                },
                work_done_progress_params: Default::default(),
            })
            .is_some(),
        "hover must still resolve against the open buffer"
    );

    // didClose is what finally drops the overlay and tombstones the deleted file.
    engine.handle_did_close(DidCloseTextDocumentParams {
        text_document: TextDocumentIdentifier { uri },
    });
    assert!(engine.index.text_overlays.is_empty());
    assert!(engine.index.file_id_for_path(&a_kt).is_none());
}

/// #137: `libs.*` accessors are navigable through the LSP from a regular Kotlin source:
/// go-to-definition lands on the alias key in `gradle/libs.versions.toml` and hover shows
/// the resolved coordinates.
#[test]
fn version_catalog_accessors_are_navigable() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    std::fs::create_dir_all(root.join("gradle")).unwrap();
    std::fs::write(
        root.join("gradle/libs.versions.toml"),
        "[versions]\nkotlin = \"2.0.0\"\n\n[libraries]\nandroidx-core-ktx = { group = \"androidx.core\", name = \"core-ktx\", version.ref = \"kotlin\" }\n\n[plugins]\nandroid-application = { id = \"com.android.application\", version.ref = \"kotlin\" }\n",
    )
    .unwrap();
    let src_dir = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&src_dir).unwrap();
    let script = src_dir.join("Use.kt");
    let src = "package com.ex\n\nval plugin = libs.plugins.android.application\nval library = libs.androidx.core.ktx\n";
    std::fs::write(&script, src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&std::fs::canonicalize(&script).unwrap()).unwrap();
    let line_no = src.lines().position(|l| l.contains("android.application")).unwrap() as u32;
    let line = src.lines().nth(line_no as usize).unwrap();
    let col = line.find("application").unwrap() as u32;

    let def = engine
        .handle_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(line_no, col),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("definition on libs.plugins.android.application");
    let GotoDefinitionResponse::Scalar(loc) = def else {
        panic!("expected a single location, got {def:?}");
    };
    assert!(
        loc.uri.as_str().ends_with("gradle/libs.versions.toml"),
        "definition must open the version catalog, got {}",
        loc.uri.as_str()
    );

    let hover = engine
        .handle_hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(line_no, col),
            },
            work_done_progress_params: Default::default(),
        })
        .expect("hover on catalog plugin accessor");
    let HoverContents::Markup(markup) = hover.contents else {
        panic!("expected markdown hover");
    };
    assert!(
        markup.value.contains("com.android.application"),
        "hover must show the plugin id: {}",
        markup.value
    );
}

// ---------------------------------------------------------------------------
// #138/#139: unsaved-edit overlays must drive inference and reference walks
// ---------------------------------------------------------------------------

fn open_buffer_engine(
    root: &std::path::Path,
    rel: &str,
    src: &str,
) -> (LspEngine, knav_index::FileId, Uri) {
    std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/p")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let path = root.join(rel);
    std::fs::write(&path, src).unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&path).unwrap();
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "kotlin".to_string(),
            version: 1,
            text: src.to_string(),
        },
    });
    let fid = engine.index.file_id_for_path(&path).unwrap();
    (engine, fid, uri)
}

fn unsaved_change(engine: &mut LspEngine, uri: &Uri, edited: &str) {
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: edited.to_string(),
        }],
    });
}

fn unsaved_prepend(engine: &mut LspEngine, uri: &Uri, src: &str, prefix: &str) -> String {
    let edited = format!("{prefix}{src}");
    unsaved_change(engine, uri, &edited);
    edited
}

fn range_edit(
    start: (u32, u32),
    end: (u32, u32),
    text: &str,
) -> TextDocumentContentChangeEvent {
    TextDocumentContentChangeEvent {
        range: Some(Range::new(
            Position::new(start.0, start.1),
            Position::new(end.0, end.1),
        )),
        range_length: None,
        text: text.to_string(),
    }
}

fn incremental_change(
    engine: &mut LspEngine,
    uri: &Uri,
    changes: Vec<TextDocumentContentChangeEvent>,
) {
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: 2,
        },
        content_changes: changes,
    });
}

fn workspace_symbol_names(engine: &LspEngine, query: &str) -> Vec<String> {
    match engine.handle_workspace_symbol(WorkspaceSymbolParams {
        query: query.to_string(),
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    }) {
        Some(WorkspaceSymbolResponse::Flat(list)) => list.into_iter().map(|s| s.name).collect(),
        Some(WorkspaceSymbolResponse::Nested(list)) => list.into_iter().map(|s| s.name).collect(),
        None => Vec::new(),
    }
}

/// #244: the server must advertise incremental sync so clients send range edits.
#[test]
fn text_document_sync_advertises_incremental() {
    let caps = LspEngine::server_capabilities_json();
    assert_eq!(
        caps.pointer("/textDocumentSync/change")
            .and_then(|v| v.as_u64()),
        Some(2),
        "expected TextDocumentSyncKind::INCREMENTAL (2), got {caps}"
    );
}

/// #244: one didChange may carry several range edits; each applies to the text produced by the
/// previous one (in order), not just the last change.
#[test]
fn did_change_applies_multi_edit_batch_in_order() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let src = "package p\nfun alpha() {}\nfun beta() {}\n";
    let (mut engine, fid, uri) = open_buffer_engine(root, "app/src/main/kotlin/p/A.kt", src);
    incremental_change(
        &mut engine,
        &uri,
        vec![
            range_edit((1, 4), (1, 9), "gamma"),
            range_edit((2, 4), (2, 8), "delta"),
        ],
    );
    assert_eq!(
        engine.index.file_text(fid).as_deref(),
        Some("package p\nfun gamma() {}\nfun delta() {}\n")
    );
    assert!(workspace_symbol_names(&engine, "gamma").contains(&"gamma".to_string()));
    assert!(workspace_symbol_names(&engine, "delta").contains(&"delta".to_string()));
}

/// #244: a range edit may span several lines, replacing them with new text.
#[test]
fn did_change_applies_edit_spanning_lines() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let src = "package p\nfun one() {\n    val x = 1\n}\nfun two() {}\n";
    let (mut engine, fid, uri) = open_buffer_engine(root, "app/src/main/kotlin/p/A.kt", src);
    incremental_change(
        &mut engine,
        &uri,
        vec![range_edit((1, 0), (4, 0), "fun merged() {}\n")],
    );
    assert_eq!(
        engine.index.file_text(fid).as_deref(),
        Some("package p\nfun merged() {}\nfun two() {}\n")
    );
    assert!(workspace_symbol_names(&engine, "merged").contains(&"merged".to_string()));
    assert!(workspace_symbol_names(&engine, "one").is_empty());
}

/// #244: columns on non-ASCII lines are UTF-16 code units, not UTF-8 bytes.
#[test]
fn did_change_uses_utf16_columns_on_non_ascii_lines() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let src = "package p\nval s = \"🚀你好\"\nfun target() {}\n";
    let (mut engine, fid, uri) = open_buffer_engine(root, "app/src/main/kotlin/p/A.kt", src);
    incremental_change(
        &mut engine,
        &uri,
        vec![
            // `🚀` is 2 UTF-16 units, each CJK char is 1: the payload is columns 9..13.
            range_edit((1, 9), (1, 13), "ab"),
            range_edit((2, 4), (2, 10), "renamed"),
        ],
    );
    assert_eq!(
        engine.index.file_text(fid).as_deref(),
        Some("package p\nval s = \"ab\"\nfun renamed() {}\n")
    );
    assert!(workspace_symbol_names(&engine, "renamed").contains(&"renamed".to_string()));
}

/// #138: a literal receiver (`1.pick()`) must keep resolving to the `Int` extension after an
/// unsaved edit shifts every in-memory span past the on-disk text.
#[test]
fn unsaved_edit_keeps_literal_receiver_inference() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let no_pad = r#"package p
fun String.pick(): String = this
fun Int.pick(): Int = this

fun use() {
    val a = "s".pick()
    val b = 1.pick()
}
"#;
    // Size the comment so deleting it shifts the `pick` span exactly onto the `"s".` of the
    // previous line: disk-based inference would then wrongly say `String`.
    let after_str_dot = no_pad.find("\"s\".pick").unwrap() + 4;
    let int_pick = no_pad.find("1.pick").unwrap() + 2;
    let pad_len = int_pick - after_str_dot;
    let pad = format!("//{}\n", "x".repeat(pad_len - 3));
    assert_eq!(pad.len(), pad_len);
    let src = format!("package p\n{pad}{}", &no_pad["package p\n".len()..]);
    let (mut engine, fid, uri) = open_buffer_engine(root, "app/src/main/kotlin/p/Lit.kt", &src);
    let (line, col) = pos_in(&src, "val b", "pick");
    let before = resolve_at(&engine.index, fid, line, col).expect("literal receiver resolves");
    let ResolvedTarget::WorkspaceDecl(before_did) = before else {
        panic!("expected workspace extension");
    };
    assert_eq!(engine.index.decl(before_did).receiver_type.as_deref(), Some("Int"));

    // Delete the comment without saving: in-memory offsets shift left while disk is unchanged.
    let edited = src.replacen(&pad, "", 1);
    unsaved_change(&mut engine, &uri, &edited);
    let after = resolve_at(&engine.index, fid, line - 1, col).expect("literal receiver resolves");
    let ResolvedTarget::WorkspaceDecl(after_did) = after else {
        panic!("expected workspace extension");
    };
    assert_eq!(
        after_did, before_did,
        "unsaved edit must not change literal-receiver inference"
    );
}

/// #138: `w.active()` must prefer the same-named function extension over the property even
/// when an unsaved edit has shifted the occurrence past the on-disk call parenthesis.
#[test]
fn unsaved_edit_keeps_zero_arg_call_preferring_function() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let src = r#"package p

class Widget {
    val active: Boolean = false
}

fun Widget.active(): Boolean = true

fun use(w: Widget) {
    val x = w.active()
}
"#;
    let (mut engine, fid, uri) = open_buffer_engine(root, "app/src/main/kotlin/p/W.kt", src);
    let (line, col) = pos_in(src, "val x", "active");
    let before = resolve_at(&engine.index, fid, line, col).expect("zero-arg call resolves");
    let ResolvedTarget::WorkspaceDecl(before_did) = before else {
        panic!("expected workspace decl");
    };
    assert_eq!(engine.index.decl(before_did).kind, DeclKind::Function);

    unsaved_prepend(&mut engine, &uri, src, "// unsaved edit shifts every span\n");
    let after = resolve_at(&engine.index, fid, line + 1, col).expect("zero-arg call resolves");
    let ResolvedTarget::WorkspaceDecl(after_did) = after else {
        panic!("expected workspace decl");
    };
    assert_eq!(
        after_did, before_did,
        "unsaved edit must not rebind the zero-arg call to the property"
    );
    assert_eq!(engine.index.decl(after_did).kind, DeclKind::Function);
}

/// #138: `with(make(h)) { target() }` must infer the receiver from the first argument chain,
/// not from the last occurrence inside it, after an unsaved edit.
#[test]
fn unsaved_edit_keeps_with_argument_chain_inference() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let src = r#"package p

class Holder { fun target(): Int = 1 }
class Other { fun target(): String = "x" }

object factory {
    fun make(h: Holder): Other = Other()
}

fun use(h: Holder) {
    val x = with(factory.make(h)) {
        target()
    }
}
"#;
    let (mut engine, fid, uri) = open_buffer_engine(root, "app/src/main/kotlin/p/With.kt", src);
    let (line, col) = pos_in(src, "    target()", "target");
    let before = resolve_at(&engine.index, fid, line, col).expect("with receiver resolves");
    let ResolvedTarget::WorkspaceDecl(before_did) = before else {
        panic!("expected workspace decl");
    };
    assert_eq!(engine.index.decl(before_did).parent_idx.map(|p| engine.index.decl(DeclId { file: fid, idx: p }).name.clone()).as_deref(), Some("Other"));

    // 13 bytes: lands exactly on the inner call parenthesis in the shifted disk text, so the
    // old span-based parser would read `h` instead of `factory.make`.
    unsaved_prepend(&mut engine, &uri, src, "// 123456789\n");
    let after = resolve_at(&engine.index, fid, line + 1, col).expect("with receiver resolves");
    let ResolvedTarget::WorkspaceDecl(after_did) = after else {
        panic!("expected workspace decl");
    };
    assert_eq!(
        after_did, before_did,
        "unsaved edit must keep the with(...) first-argument receiver"
    );
}

/// #139: generic supertype arguments must come from the live buffer so an unsaved edit does not
/// silently drop the `T -> String` substitution and lose the override reference.
#[test]
fn unsaved_edit_keeps_generic_supertype_substitution_for_references() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let src = r#"package p

open class Base<T> {
    open fun put(v: List<T>) = Unit
}

class Impl : Base<String>() {
    override fun put(v: List<String>) = Unit
}
"#;
    let (mut engine, fid, uri) = open_buffer_engine(root, "app/src/main/kotlin/p/Gen.kt", src);
    let (line, col) = pos_in(src, "open fun put", "put");
    let before = find_references(&engine.index, fid, line, col, true);
    let before_count = before.len();
    assert!(
        before_count >= 2,
        "baseline must reference Base.put and Impl.put: {before:?}"
    );

    unsaved_prepend(&mut engine, &uri, src, "// unsaved edit shifts every span\n");
    let after = find_references(&engine.index, fid, line + 1, col, true);
    assert_eq!(
        after.len(),
        before_count,
        "unsaved edit must not drop the Impl.put override reference: {after:?}"
    );
    let rename_before = plan_rename(&engine.index, fid, line + 1, col, "fetch")
        .expect("rename stays admissible after unsaved edit");
    assert!(
        rename_before.len() >= 2,
        "rename must cover the override too: {rename_before:?}"
    );
}

/// #147: `textDocument/references` on `R.string.*` returns XML usages (converted from UTF-8 byte
/// columns to UTF-16 through the path-only converter) and the values declaration on request.
#[test]
fn android_r_references_include_xml_locations_with_utf16_ranges() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let layout = root.join("app/src/main/res/layout");
    let values = root.join("app/src/main/res/values");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&layout).unwrap();
    std::fs::create_dir_all(&values).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.ex" }"#,
    )
    .unwrap();
    std::fs::write(
        values.join("strings.xml"),
        r#"<resources><string name="app_name">App</string></resources>"#,
    )
    .unwrap();
    let layout_line = r#"<TextView android:text="😀" android:contentDescription="@string/app_name" />"#;
    std::fs::write(layout.join("main.xml"), format!("{layout_line}\n")).unwrap();
    std::fs::write(
        kt.join("Screen.kt"),
        "package com.ex\nval label = R.string.app_name\n",
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let fid = engine.index.file_id_for_path(&kt.join("Screen.kt")).unwrap();
    let (line, col) = engine
        .index
        .file(fid)
        .summary
        .occurrences
        .iter()
        .find(|o| o.name == "app_name" && o.qualifier_chain.first().map(String::as_str) == Some("R"))
        .map(|o| (o.span.start_line, o.span.start_col))
        .expect("R.string.app_name occurrence");

    let refs = engine
        .handle_references(ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: path_to_uri(&kt.join("Screen.kt")).unwrap(),
                },
                position: Position::new(line, col),
            },
            context: ReferenceContext {
                include_declaration: true,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("references");

    let xml = refs
        .iter()
        .find(|l| l.uri.to_string().ends_with("/layout/main.xml"))
        .expect("layout XML usage");
    let byte_col = layout_line.find("@string/app_name").unwrap();
    let expected_col = layout_line[..byte_col].encode_utf16().count() as u32;
    assert_eq!(xml.range.start.line, 0);
    assert_eq!(xml.range.start.character, expected_col);
    assert_eq!(
        xml.range.end.character,
        expected_col + "@string/app_name".encode_utf16().count() as u32
    );
    assert!(
        refs.iter()
            .any(|l| l.uri.to_string().ends_with("/values/strings.xml")),
        "declaration missing: {refs:?}"
    );
}

/// #43: XML `@string/...` references are navigable and findable: definition from
/// AndroidManifest.xml reaches the values declaration, references from the XML token find the
/// Kotlin `R.string.app_name` use, and the reverse direction still includes the manifest.
#[test]
fn android_xml_resource_definition_and_references() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    let values = root.join("app/src/main/res/values");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::create_dir_all(&values).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.ex" }"#,
    )
    .unwrap();
    std::fs::write(
        values.join("strings.xml"),
        "<resources>\n    <string name=\"app_name\">App</string>\n</resources>\n",
    )
    .unwrap();
    let manifest = root.join("app/src/main/AndroidManifest.xml");
    let manifest_text = "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n    <application android:label=\"@string/app_name\" />\n</manifest>\n";
    std::fs::write(&manifest, manifest_text).unwrap();
    let screen = kt.join("Screen.kt");
    std::fs::write(&screen, "package com.ex\nval label = R.string.app_name\n").unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let manifest_uri = path_to_uri(&std::fs::canonicalize(&manifest).unwrap()).unwrap();
    let manifest_line = manifest_text
        .lines()
        .position(|l| l.contains("@string/app_name"))
        .unwrap() as u32;
    let manifest_line_text = manifest_text.lines().nth(manifest_line as usize).unwrap();
    let manifest_col =
        (manifest_line_text.find("@string/app_name").unwrap() + "@string/".len()) as u32;

    let def = engine
        .handle_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: manifest_uri.clone(),
                },
                position: Position::new(manifest_line, manifest_col),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("definition from @string/app_name in AndroidManifest.xml");
    let GotoDefinitionResponse::Scalar(loc) = def else {
        panic!("expected one location, got {def:?}");
    };
    assert!(
        loc.uri.as_str().ends_with("/res/values/strings.xml"),
        "definition must reach strings.xml, got {}",
        loc.uri.as_str()
    );

    let from_xml = engine
        .handle_references(ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: manifest_uri },
                position: Position::new(manifest_line, manifest_col),
            },
            context: ReferenceContext {
                include_declaration: true,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("references from @string/app_name in AndroidManifest.xml");
    for suffix in [
        "/AndroidManifest.xml",
        "/res/values/strings.xml",
        "/kotlin/com/ex/Screen.kt",
    ] {
        assert!(
            from_xml.iter().any(|l| l.uri.as_str().ends_with(suffix)),
            "missing {suffix}: {from_xml:?}"
        );
    }

    // The reverse direction (Kotlin `R.string.app_name` -> manifest) must stay wired.
    let fid = engine.index.file_id_for_path(&screen).unwrap();
    let (line, col) = engine
        .index
        .file(fid)
        .summary
        .occurrences
        .iter()
        .find(|o| {
            o.name == "app_name" && o.qualifier_chain.first().map(String::as_str) == Some("R")
        })
        .map(|o| (o.span.start_line, o.span.start_col))
        .expect("R.string.app_name occurrence");
    let from_kotlin = engine
        .handle_references(ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: path_to_uri(&screen).unwrap(),
                },
                position: Position::new(line, col),
            },
            context: ReferenceContext {
                include_declaration: false,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("references from R.string.app_name");
    assert!(
        from_kotlin
            .iter()
            .any(|l| l.uri.as_str().ends_with("/AndroidManifest.xml")),
        "manifest usage missing: {from_kotlin:?}"
    );
}

/// #310: Android XML resource files are not workspace source files, but completion and
/// hover must still be served from the same `AndroidResourceIndex` that powers definition,
/// references and rename.
#[test]
fn android_xml_resource_completion_and_hover() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let res = root.join("app/src/main/res");
    std::fs::create_dir_all(&res).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.ex" }"#,
    )
    .unwrap();
    for dir in ["values", "layout", "drawable"] {
        std::fs::create_dir_all(res.join(dir)).unwrap();
    }
    std::fs::write(
        res.join("values/strings.xml"),
        "<resources>\n    <string name=\"app_name\">App</string>\n    <string name=\"app_title\">Title</string>\n</resources>\n",
    )
    .unwrap();
    std::fs::write(
        res.join("values/colors.xml"),
        "<resources>\n    <color name=\"brand\">#ff0000</color>\n</resources>\n",
    )
    .unwrap();
    std::fs::write(
        res.join("values/attrs.xml"),
        "<resources>\n    <attr name=\"brandTint\" format=\"color\"/>\n    <attr name=\"android_layout_width\" format=\"dimension\"/>\n</resources>\n",
    )
    .unwrap();
    std::fs::write(res.join("drawable/icon.xml"), "<shape/>\n").unwrap();
    let layout_text = concat!(
        "<TextView xmlns:android=\"http://schemas.android.com/apk/res/android\"\n",
        "    android:text=\"@string/app\"\n",
        "    android:textColor=\"?attr/bra\"\n",
        "    android:background=\"@color/bra\"\n",
        "    android:drawableLeft=\"@drawable/ic\"\n",
        "    android:lay\n",
        "    android:hint=\"@string/app_name\" />\n",
    );
    let layout = res.join("layout/main.xml");
    std::fs::write(&layout, layout_text).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&std::fs::canonicalize(&layout).unwrap()).unwrap();

    let labels_at = |engine: &mut LspEngine, line: u32, token: &str| -> Vec<String> {
        let line_text = layout_text.lines().nth(line as usize).unwrap();
        let col = (line_text.find(token).unwrap() + token.len()) as u32;
        let response = engine
            .handle_completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, col),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .unwrap_or_else(|| panic!("completion after {token:?} on line {line}"));
        match response {
            CompletionResponse::List(list) => list.items.into_iter().map(|i| i.label).collect(),
            CompletionResponse::Array(items) => items.into_iter().map(|i| i.label).collect(),
        }
    };

    let strings = labels_at(&mut engine, 1, "@string/app");
    assert!(strings.iter().any(|l| l == "app_name"), "{strings:?}");
    assert!(strings.iter().any(|l| l == "app_title"), "{strings:?}");
    assert!(!strings.iter().any(|l| l == "brand"), "kind leak: {strings:?}");

    let attrs = labels_at(&mut engine, 2, "?attr/bra");
    assert!(attrs.iter().any(|l| l == "brandTint"), "{attrs:?}");

    let colors = labels_at(&mut engine, 3, "@color/bra");
    assert!(colors.iter().any(|l| l == "brand"), "{colors:?}");

    let drawables = labels_at(&mut engine, 4, "@drawable/ic");
    assert!(drawables.iter().any(|l| l == "icon"), "{drawables:?}");

    let framework_attrs = labels_at(&mut engine, 5, "android:lay");
    assert!(
        framework_attrs.iter().any(|l| l == "layout_width"),
        "{framework_attrs:?}"
    );

    let line_text = layout_text.lines().nth(6).unwrap();
    let hover_col = (line_text.find("app_name").unwrap() + 2) as u32;
    let hover = engine
        .handle_hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(6, hover_col),
            },
            work_done_progress_params: Default::default(),
        })
        .expect("hover on @string/app_name in Android XML");
    let HoverContents::Markup(markup) = hover.contents else {
        panic!("expected markdown hover, got {:?}", hover.contents);
    };
    for needle in ["app_name", "string", "com.ex", "App"] {
        assert!(
            markup.value.contains(needle),
            "hover missing {needle:?}: {}",
            markup.value
        );
    }
}

/// #249: safe delete is advertised as a `refactor` code action, offered with a complete
/// declaration edit when unreferenced, and withheld when a reference would dangle.
#[test]
fn issue_249_safe_delete_code_action() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/p")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src_path = root.join("app/src/main/kotlin/p/A.kt");
    let src = "package p\n\nfun unused(): Int = 1\n\nfun used(): Int = 2\n\nfun call(): Int = used()\n";
    std::fs::write(&src_path, src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    let caps = LspEngine::server_capabilities_json();
    engine.set_client_capabilities(literal_code_action_capabilities());
    let kinds = caps["codeActionProvider"]["codeActionKinds"]
        .as_array()
        .unwrap_or_else(|| panic!("codeActionKinds missing: {caps:?}"));
    assert!(
        kinds.iter().any(|k| k == "refactor"),
        "refactor kind must be advertised: {kinds:?}"
    );

    let uri = path_to_uri(&src_path).unwrap();
    let actions = |engine: &mut LspEngine, line: u32, col: u32| -> Vec<CodeAction> {
        let pos = Position::new(line, col);
        engine
            .handle_code_action(CodeActionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                range: Range::new(pos, pos),
                context: CodeActionContext::default(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .unwrap_or_default()
            .into_iter()
            .filter_map(|c| match c {
                CodeActionOrCommand::CodeAction(a) => Some(a),
                _ => None,
            })
            .collect()
    };

    // Explicit `refactor`: without resolve support this is the eager path that carries the edit.
    let del = code_actions_with_only(
        &mut engine,
        &uri,
        2,
        4,
        Some(vec![CodeActionKind::REFACTOR]),
    )
    .into_iter()
    .find(|a| a.title == "Safe Delete 'unused'")
    .expect("expected Safe Delete for unreferenced function");
    assert_eq!(del.kind.as_ref().map(|k| k.as_str()), Some("refactor"));
    let edits = &del.edit.as_ref().unwrap().changes.as_ref().unwrap()[&uri];
    assert_eq!(edits.len(), 1, "safe delete must be one atomic edit: {edits:?}");
    assert_eq!(edits[0].new_text, "");
    assert_eq!(
        edits[0].range,
        Range::new(Position::new(2, 0), Position::new(4, 0)),
        "whole declaration line plus one blank separator"
    );

    // Passive requests only get the cheap anchor: never an edit for a referenced declaration.
    let referenced = actions(&mut engine, 4, 4);
    assert!(
        referenced
            .iter()
            .all(|a| !a.title.starts_with("Safe Delete") || a.edit.is_none()),
        "referenced declaration must never get a safe delete edit: {referenced:?}"
    );
    let referenced_refactor = code_actions_with_only(
        &mut engine,
        &uri,
        4,
        4,
        Some(vec![CodeActionKind::REFACTOR]),
    );
    assert!(
        referenced_refactor
            .iter()
            .all(|a| !a.title.starts_with("Safe Delete")),
        "referenced declaration must not offer safe delete even for refactor: {referenced_refactor:?}"
    );
}

fn code_actions_with_only(
    engine: &mut LspEngine,
    uri: &Uri,
    line: u32,
    col: u32,
    only: Option<Vec<CodeActionKind>>,
) -> Vec<CodeAction> {
    let pos = Position::new(line, col);
    engine
        .handle_code_action(CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(pos, pos),
            context: CodeActionContext {
                only,
                ..Default::default()
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| match c {
            CodeActionOrCommand::CodeAction(a) => Some(a),
            _ => None,
        })
        .collect()
}

fn literal_code_action_resolve_capabilities() -> ClientCapabilities {
    let mut caps = literal_code_action_capabilities();
    let code_action = caps
        .text_document
        .as_mut()
        .and_then(|td| td.code_action.as_mut())
        .expect("literal code action capabilities");
    code_action.data_support = Some(true);
    code_action.resolve_support = Some(CodeActionCapabilityResolveSupport {
        properties: vec!["edit".to_string()],
    });
    caps
}

/// #489: `context.only` skips irrelevant collectors and, when the client supports
/// `codeAction.resolveSupport.edit`, Safe Delete is returned unresolved and resolved lazily
/// to exactly the eager edit.
#[test]
fn issue_489_code_action_only_and_resolve_round_trip() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/p")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src_path = root.join("app/src/main/kotlin/p/A.kt");
    let src = "package p\n\nfun unused(): Int = 1\n\nfun used(): Int = 2\n\nfun call(): Int = used()\n";
    std::fs::write(&src_path, src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&src_path).unwrap();
    let resolve_caps = literal_code_action_resolve_capabilities();
    engine.set_client_capabilities(resolve_caps.clone());

    assert_eq!(
        LspEngine::server_capabilities_json_for(Some(&resolve_caps))
            .pointer("/codeActionProvider/resolveProvider"),
        Some(&serde_json::Value::Bool(true)),
        "resolveSupport.edit must advertise codeAction resolve"
    );
    assert_eq!(
        LspEngine::server_capabilities_json().pointer("/codeActionProvider/resolveProvider"),
        Some(&serde_json::Value::Bool(false)),
        "conservative default keeps resolve off"
    );

    // quickfix-only never runs the refactor collector.
    let quickfix = code_actions_with_only(
        &mut engine,
        &uri,
        2,
        4,
        Some(vec![CodeActionKind::QUICKFIX]),
    );
    assert!(
        quickfix
            .iter()
            .all(|a| a.kind.as_ref() != Some(&CodeActionKind::REFACTOR)),
        "quickfix-only returned a refactor action: {quickfix:?}"
    );

    // refactor-only returns a lightweight, unresolved Safe Delete.
    let lazy = code_actions_with_only(
        &mut engine,
        &uri,
        2,
        4,
        Some(vec![CodeActionKind::REFACTOR]),
    )
    .into_iter()
    .find(|a| a.title == "Safe Delete 'unused'")
    .expect("deferred Safe Delete for unreferenced function");
    assert!(lazy.edit.is_none(), "deferred action must not carry an edit");
    let data = lazy.data.as_ref().expect("deferred action data");
    assert_eq!(data["kind"], "safeDelete");
    assert_eq!(data["line"], 2);

    let resolved = engine
        .handle_code_action_resolve(lazy)
        .expect("resolved action");
    let lazy_edits = resolved
        .edit
        .as_ref()
        .and_then(|e| e.changes.as_ref())
        .and_then(|c| c.get(&uri))
        .cloned()
        .expect("resolved Safe Delete edit");

    // Eager path without resolve support (small workspace, explicit refactor).
    engine.set_client_capabilities(literal_code_action_capabilities());
    let eager = code_actions_with_only(
        &mut engine,
        &uri,
        2,
        4,
        Some(vec![CodeActionKind::REFACTOR]),
    )
    .into_iter()
    .find(|a| a.title == "Safe Delete 'unused'")
    .expect("eager Safe Delete without resolve support");
    let eager_edits = eager
        .edit
        .as_ref()
        .and_then(|e| e.changes.as_ref())
        .and_then(|c| c.get(&uri))
        .cloned()
        .expect("eager Safe Delete edit");
    assert_eq!(
        lazy_edits, eager_edits,
        "resolve round-trip must match the eager edit exactly"
    );

    // A referenced declaration is anchored cheaply but resolves to no edit.
    engine.set_client_capabilities(resolve_caps);
    let referenced = code_actions_with_only(
        &mut engine,
        &uri,
        4,
        4,
        Some(vec![CodeActionKind::REFACTOR]),
    )
    .into_iter()
    .find(|a| a.title == "Safe Delete 'used'")
    .expect("deferred Safe Delete anchor for referenced function");
    assert!(referenced.edit.is_none());
    let resolved = engine
        .handle_code_action_resolve(referenced)
        .expect("resolved action");
    assert!(
        resolved.edit.is_none(),
        "a referenced declaration must not resolve to a delete edit"
    );
}

/// #500: a passive code action (no `context.only`) from a client without
/// `codeAction.resolveSupport` must not run a workspace reference search for Safe Delete,
/// no matter how many files the workspace has. It returns the cheap unresolved title that
/// `codeAction/resolve` would fill in.
#[test]
fn issue_500_passive_code_action_does_not_search_references_for_safe_delete() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/p")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    // Three files (well under any file-count heuristic) but ~500 declarations: the cost of
    // Safe Delete is driven by declarations and postings, not by the number of files.
    let mut many = String::from("package p\n\n");
    for i in 0..500 {
        many.push_str(&format!("fun f{i}(): Int = {i}\n"));
    }
    std::fs::write(root.join("app/src/main/kotlin/p/Many.kt"), many).unwrap();
    std::fs::write(
        root.join("app/src/main/kotlin/p/Other.kt"),
        "package p\n\nclass Other {\n    fun helper(): Int = 1\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("app/src/main/kotlin/p/Third.kt"),
        "package p\n\nobject Third {\n    const val VALUE = 3\n}\n",
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    // Literal code actions, but no `codeAction.resolveSupport`.
    engine.set_client_capabilities(literal_code_action_capabilities());
    let uri = path_to_uri(&root.join("app/src/main/kotlin/p/Many.kt")).unwrap();

    let actions = code_actions_with_only(&mut engine, &uri, 2, 4, None);
    let del = actions
        .into_iter()
        .find(|a| a.title == "Safe Delete 'f0'")
        .expect("passive code action still offers Safe Delete");
    assert!(
        del.edit.is_none(),
        "passive code action must not run a workspace reference search: {del:?}"
    );
    let data = del.data.as_ref().expect("cheap deferred action marker");
    assert_eq!(data["kind"], "safeDelete");
}

/// #489/#500: without `resolveSupport` a passive request also gets the cheap deferred title;
/// only an explicit `refactor` request computes the edit eagerly.
#[test]
fn issue_489_eager_safe_delete_fallback_without_resolve_support() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/p")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src_path = root.join("app/src/main/kotlin/p/A.kt");
    std::fs::write(&src_path, "package p\n\nfun unused(): Int = 1\n").unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    engine.set_client_capabilities(literal_code_action_capabilities());
    let uri = path_to_uri(&src_path).unwrap();

    // Passive request: deferred cheap title, never an eager reference search.
    let del = code_actions_with_only(&mut engine, &uri, 2, 4, None)
        .into_iter()
        .find(|a| a.title == "Safe Delete 'unused'")
        .expect("passive request still offers Safe Delete");
    assert!(
        del.edit.is_none(),
        "passive request must not compute the edit: {del:?}"
    );
    assert_eq!(
        del.data.as_ref().map(|d| &d["kind"]),
        Some(&serde_json::json!("safeDelete"))
    );

    // Explicit refactor: the edit is computed eagerly, as requested.
    let eager = code_actions_with_only(
        &mut engine,
        &uri,
        2,
        4,
        Some(vec![CodeActionKind::REFACTOR]),
    )
    .into_iter()
    .find(|a| a.title == "Safe Delete 'unused'")
    .expect("explicit refactor keeps eager Safe Delete");
    assert!(
        eager.edit.is_some(),
        "explicit refactor must carry the edit: {eager:?}"
    );
}

/// #245: `textDocument/foldingRange` is advertised and folds imports, multi-line comments,
/// region markers, type bodies and functions derived from the existing CST summaries.
#[test]
fn folding_ranges_imports_comments_regions_types_and_functions() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        kt.join("Folds.kt"),
        r#"package com.ex
import a.b.C
import a.b.D
import a.b.E
/* multi-line
   comment */
// region Widgets
class Widget {
    fun draw() {
        val x = 1
    }
}
// endregion
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    let caps = LspEngine::server_capabilities_json();
    assert_eq!(
        caps.get("foldingRangeProvider"),
        Some(&serde_json::Value::Bool(true)),
        "foldingRangeProvider must be advertised: {caps}"
    );

    let p = std::fs::canonicalize(kt.join("Folds.kt")).unwrap();
    let uri = path_to_uri(&p).unwrap();
    let resp = dispatch_request(
        &mut engine,
        Request {
            id: RequestId::from(1),
            method: "textDocument/foldingRange".to_string(),
            params: serde_json::to_value(FoldingRangeParams {
                text_document: TextDocumentIdentifier { uri },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .unwrap(),
        },
    );
    let val = resp
        .response_result
        .expect("textDocument/foldingRange must be supported");
    let folds: Vec<FoldingRange> = serde_json::from_value(val).unwrap();

    let has = |start: u32, end: u32, kind: Option<FoldingRangeKind>| {
        folds
            .iter()
            .any(|f| f.start_line == start && f.end_line == end && f.kind == kind)
    };
    assert!(
        has(1, 3, Some(FoldingRangeKind::Imports)),
        "imports fold missing: {folds:?}"
    );
    assert!(
        has(4, 5, Some(FoldingRangeKind::Comment)),
        "multi-line comment fold missing: {folds:?}"
    );
    assert!(
        has(6, 12, Some(FoldingRangeKind::Region)),
        "region fold missing: {folds:?}"
    );
    assert!(has(7, 11, None), "class body fold missing: {folds:?}");
    assert!(has(8, 10, None), "function fold missing: {folds:?}");
    assert!(
        folds.iter().all(|f| f.end_line > f.start_line),
        "empty folds must never be emitted: {folds:?}"
    );
}

/// #246: `textDocument/semanticTokens/range` is advertised and slices full tokens through the
/// UTF-16 line index, keeping `semanticTokens/full` intact.
#[test]
fn semantic_tokens_range_slices_full_tokens_with_utf16() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        kt.join("Range.kt"),
        r#"package com.ex
class Holder {
    fun process() {}
}
fun run(h: Holder) {
    val l = "🚀"; h.process()
}
"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();

    let caps = LspEngine::server_capabilities_json();
    assert_eq!(
        caps.pointer("/semanticTokensProvider/range"),
        Some(&serde_json::Value::Bool(true)),
        "semanticTokensProvider.range must be advertised: {caps}"
    );

    let p = std::fs::canonicalize(kt.join("Range.kt")).unwrap();
    let uri = path_to_uri(&p).unwrap();
    let full = |engine: &mut LspEngine| -> SemanticTokens {
        let resp = dispatch_request(
            engine,
            Request {
                id: RequestId::from(2),
                method: "textDocument/semanticTokens/full".to_string(),
                params: serde_json::to_value(SemanticTokensParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                })
                .unwrap(),
            },
        );
        let val = resp.response_result.expect("semanticTokens/full");
        match serde_json::from_value::<SemanticTokensResult>(val).unwrap() {
            SemanticTokensResult::Tokens(t) => t,
            other => panic!("expected full tokens, got {other:?}"),
        }
    };
    let range = |engine: &mut LspEngine, range: Range| -> SemanticTokens {
        let resp = dispatch_request(
            engine,
            Request {
                id: RequestId::from(3),
                method: "textDocument/semanticTokens/range".to_string(),
                params: serde_json::to_value(SemanticTokensRangeParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    range,
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                })
                .unwrap(),
            },
        );
        let val = resp.response_result.expect("semanticTokens/range");
        match serde_json::from_value::<SemanticTokensRangeResult>(val).unwrap() {
            SemanticTokensRangeResult::Tokens(t) => t,
            other => panic!("expected range tokens, got {other:?}"),
        }
    };

    let full_tokens = full(&mut engine);
    assert!(!full_tokens.data.is_empty());

    // A range covering the whole file must produce exactly the full token stream.
    let whole = range(
        &mut engine,
        Range::new(Position::new(0, 0), Position::new(6, 0)),
    );
    assert_eq!(
        whole.data, full_tokens.data,
        "whole-file range must equal the full token stream"
    );

    // `process` on line 5 starts at UTF-16 column 20 (`🚀` is one char but two UTF-16
    // units) while its UTF-8 byte column is 22. A one-character range at [20, 21) must
    // still return it, proving the range is sliced in UTF-16, not raw bytes.
    let slice = range(
        &mut engine,
        Range::new(Position::new(5, 20), Position::new(5, 21)),
    );
    assert_eq!(
        slice.data.len(),
        1,
        "expected exactly the overlapping `process` token: {:?}",
        slice.data
    );
    assert_eq!(slice.data[0].delta_line, 5);
    assert_eq!(slice.data[0].delta_start, 20);
}

/// #274: renaming a public top-level Java type must send `RenameFile` before text edits.
#[test]
fn java_public_type_rename_emits_rename_file_document_change() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let java = root.join("app/src/main/java/p");
    std::fs::create_dir_all(&java).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(java.join("Foo.java"), "package p;\npublic class Foo { }\n").unwrap();
    std::fs::write(
        java.join("Use.java"),
        "package p;\nclass Use { Foo f = new Foo(); }\n",
    )
    .unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    engine.set_client_capabilities(ClientCapabilities {
        workspace: Some(WorkspaceClientCapabilities {
            workspace_edit: Some(WorkspaceEditClientCapabilities {
                document_changes: Some(true),
                resource_operations: Some(vec![ResourceOperationKind::Rename]),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    let uri = path_to_uri(&std::fs::canonicalize(java.join("Foo.java")).unwrap()).unwrap();
    let edit = engine
        .handle_rename(RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(1, 13),
            },
            new_name: "Bar".to_string(),
            work_done_progress_params: Default::default(),
        })
        .unwrap();
    let Some(DocumentChanges::Operations(operations)) = edit.document_changes else {
        panic!("expected documentChanges operations: {edit:?}");
    };
    let Some(DocumentChangeOperation::Op(ResourceOp::Rename(rename))) = operations.first() else {
        panic!("RenameFile must be the first operation: {operations:?}");
    };
    assert!(rename.old_uri.as_str().ends_with("Foo.java"), "{rename:?}");
    assert!(rename.new_uri.as_str().ends_with("Bar.java"), "{rename:?}");
    assert!(
        operations.iter().skip(1).all(|op| matches!(op, DocumentChangeOperation::Edit(_))),
        "text edits must follow the file operation: {operations:?}"
    );
    // LSP 3.17 applies `documentChanges` in order, so after `RenameFile(Foo.java -> Bar.java)`
    // no text edit may still address the removed `Foo.java` document (#319).
    let edit_uris: Vec<&str> = operations
        .iter()
        .filter_map(|op| match op {
            DocumentChangeOperation::Edit(e) => Some(e.text_document.uri.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !edit_uris.iter().any(|u| u.ends_with("Foo.java")),
        "edits must not target the renamed-away URI: {edit_uris:?}"
    );
    assert!(
        edit_uris.iter().any(|u| u.ends_with("Bar.java")),
        "the renamed file's edits must target the new URI: {edit_uris:?}"
    );
}

/// #367: without `documentChanges` / `resourceOperations: ["rename"]` the rename must fall
/// back to a plain `changes` edit on the ORIGINAL URI instead of an unapplyable `RenameFile`.
#[test]
fn java_public_type_rename_without_capabilities_falls_back_to_changes() {
    for capabilities in [
        ClientCapabilities::default(),
        ClientCapabilities {
            workspace: Some(WorkspaceClientCapabilities {
                workspace_edit: Some(WorkspaceEditClientCapabilities {
                    document_changes: Some(true),
                    resource_operations: Some(vec![ResourceOperationKind::Create]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        },
    ] {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let java = root.join("app/src/main/java/p");
        std::fs::create_dir_all(&java).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        std::fs::write(java.join("Foo.java"), "package p;\npublic class Foo { }\n").unwrap();
        std::fs::write(
            java.join("Use.java"),
            "package p;\nclass Use { Foo f = new Foo(); }\n",
        )
        .unwrap();
        let mut engine = LspEngine::open_workspace(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        engine.set_client_capabilities(capabilities);
        let uri = path_to_uri(&std::fs::canonicalize(java.join("Foo.java")).unwrap()).unwrap();
        let edit = engine
            .handle_rename(RenameParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri },
                    position: Position::new(1, 13),
                },
                new_name: "Bar".to_string(),
                work_done_progress_params: Default::default(),
            })
            .unwrap();
        assert!(
            edit.document_changes.is_none(),
            "client cannot apply documentChanges/RenameFile: {edit:?}"
        );
        let changes = edit.changes.expect("plain changes fallback");
        assert!(
            changes.keys().all(|u| !u.as_str().ends_with("Bar.java")),
            "the file is not renamed, so no edit may target the new URI: {:?}",
            changes.keys().collect::<Vec<_>>()
        );
        assert!(
            changes.keys().any(|u| u.as_str().ends_with("Foo.java")),
            "the renamed type's own edits must stay on the original URI: {:?}",
            changes.keys().collect::<Vec<_>>()
        );
        assert!(
            changes
                .values()
                .flatten()
                .any(|e| e.new_text == "Bar"),
            "the type rename itself must still be applied: {changes:?}"
        );
    }
}

/// #285: a layout edit must refresh the synthesized ViewBinding class in the same session.
/// Before the fix only `android_res` moved on; `binary` stayed frozen until a restart.
#[test]
fn layout_edit_refreshes_synthesized_view_binding() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let layouts = root.join("app/src/main/res/layout");
    std::fs::create_dir_all(&layouts).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android {
    namespace = "com.ex.app"
    buildFeatures { viewBinding = true }
}"#,
    )
    .unwrap();
    let layout = layouts.join("activity_main.xml");
    std::fs::write(
        &layout,
        r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android"><TextView android:id="@+id/title" /></LinearLayout>"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let names = |engine: &LspEngine| -> Vec<String> {
        engine
            .index
            .binary
            .lookup_fqn("com.ex.app.databinding.ActivityMainBinding")
            .map(|c| c.members.iter().map(|m| m.name.to_string()).collect())
            .unwrap_or_default()
    };
    assert!(names(&engine).contains(&"title".to_string()));
    assert!(!names(&engine).contains(&"submit".to_string()));

    let edited = r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android"><Button android:id="@+id/submit" /></LinearLayout>"#;
    std::fs::write(&layout, edited).unwrap();
    engine.handle_did_save(DidSaveTextDocumentParams {
        text_document: TextDocumentIdentifier {
            uri: path_to_uri(&layout).unwrap(),
        },
        text: Some(edited.to_string()),
    });
    let after_save = names(&engine);
    assert!(after_save.contains(&"submit".to_string()), "{after_save:?}");
    assert!(!after_save.contains(&"title".to_string()), "{after_save:?}");

    // A watched CHANGED event (build regenerated the layout) takes the same path.
    let watched = r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android"><TextView android:id="@+id/footer" /></LinearLayout>"#;
    std::fs::write(&layout, watched).unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: path_to_uri(&layout).unwrap(),
            typ: FileChangeType::CHANGED,
        }],
    });
    let after_watch = names(&engine);
    assert!(
        after_watch.contains(&"footer".to_string()),
        "{after_watch:?}"
    );
    assert!(
        !after_watch.contains(&"submit".to_string()),
        "{after_watch:?}"
    );
}

/// #285: `composeResources/**` XML is not an Android `res/` file, but it feeds the synthesized
/// Compose `Res` surface, so watched edits there must refresh it instead of being dropped.
#[test]
fn compose_resource_edit_refreshes_synthesized_res() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":shared")"#).unwrap();
    let module = root.join("shared");
    let values = module.join("src/commonMain/composeResources/values");
    std::fs::create_dir_all(&values).unwrap();
    std::fs::write(
        module.join("build.gradle.kts"),
        r#"compose.resources { packageOfResClass = "com.example.shared.resources" }"#,
    )
    .unwrap();
    let strings = values.join("strings.xml");
    std::fs::write(
        &strings,
        r#"<resources><string name="app_name">App</string></resources>"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let has = |engine: &LspEngine, name: &str| -> bool {
        engine
            .index
            .binary
            .lookup_fqn("com.example.shared.resources.Res.string")
            .is_some_and(|c| c.members.iter().any(|m| &*m.name == name))
    };
    assert!(has(&engine, "app_name"));

    std::fs::write(
        &strings,
        r#"<resources><string name="app_name">App</string><string name="other_name">Other</string></resources>"#,
    )
    .unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: path_to_uri(&strings).unwrap(),
            typ: FileChangeType::CHANGED,
        }],
    });
    assert!(has(&engine, "other_name"));
}

/// #344: an UNSAVED layout edit (`didOpen` + `didChange`, no save/restart) must refresh the
/// synthesized ViewBinding from the same buffer that feeds the `R` index.
#[test]
fn unsaved_layout_edit_refreshes_synthesized_view_binding_and_r() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let layouts = root.join("app/src/main/res/layout");
    std::fs::create_dir_all(&layouts).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android {
    namespace = "com.ex.app"
    buildFeatures { viewBinding = true }
}"#,
    )
    .unwrap();
    let layout = layouts.join("activity_main.xml");
    std::fs::write(
        &layout,
        r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android"><TextView android:id="@+id/title" /></LinearLayout>"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&layout).unwrap();
    let binding_names = |engine: &LspEngine| -> Vec<String> {
        engine
            .index
            .binary
            .lookup_fqn("com.ex.app.databinding.ActivityMainBinding")
            .map(|c| c.members.iter().map(|m| m.name.to_string()).collect())
            .unwrap_or_default()
    };
    let has_r_id = |engine: &LspEngine, name: &str| -> bool {
        !engine
            .index
            .android_res
            .lookup(Some("com.ex.app"), ResourceKind::Id, name, &[])
            .is_empty()
    };
    assert!(binding_names(&engine).contains(&"title".to_string()));

    let buffer = r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android"><Button android:id="@+id/submit" /></LinearLayout>"#;
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "xml".to_string(),
            version: 1,
            text: buffer.to_string(),
        },
    });
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: buffer.to_string(),
        }],
    });

    let names = binding_names(&engine);
    assert!(names.contains(&"submit".to_string()), "{names:?}");
    assert!(!names.contains(&"title".to_string()), "{names:?}");
    assert!(has_r_id(&engine, "submit"));
    assert!(!has_r_id(&engine, "title"));
    // Still unsaved: disk is unchanged, so this proves the overlay drove both indexes.
    assert!(std::fs::read_to_string(&layout)
        .unwrap()
        .contains("@+id/title"));
}

/// #344: an UNSAVED `composeResources` values edit must refresh the synthesized Compose `Res`.
#[test]
fn unsaved_compose_resource_edit_refreshes_synthesized_res() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":shared")"#).unwrap();
    let module = root.join("shared");
    let values = module.join("src/commonMain/composeResources/values");
    std::fs::create_dir_all(&values).unwrap();
    std::fs::write(
        module.join("build.gradle.kts"),
        r#"compose.resources { packageOfResClass = "com.example.shared.resources" }"#,
    )
    .unwrap();
    let strings = values.join("strings.xml");
    std::fs::write(
        &strings,
        r#"<resources><string name="app_name">App</string></resources>"#,
    )
    .unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let has = |engine: &LspEngine, name: &str| -> bool {
        engine
            .index
            .binary
            .lookup_fqn("com.example.shared.resources.Res.string")
            .is_some_and(|c| c.members.iter().any(|m| &*m.name == name))
    };
    assert!(has(&engine, "app_name"));

    let uri = path_to_uri(&strings).unwrap();
    let buffer = r#"<resources><string name="other_name">Other</string></resources>"#;
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "xml".to_string(),
            version: 1,
            text: buffer.to_string(),
        },
    });
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier { uri, version: 2 },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: buffer.to_string(),
        }],
    });
    assert!(has(&engine, "other_name"));
    assert!(!has(&engine, "app_name"));
}

/// #135/#136: build scripts are navigable. Go-to-definition from `build.gradle.kts` reaches
/// the version catalog for `libs.*` and the synthetic Gradle DSL declaration for
/// dependency configurations, even though the script is excluded from bench scoring.
#[test]
fn gradle_build_script_navigation_reaches_catalog_and_dsl() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    std::fs::create_dir_all(root.join("gradle")).unwrap();
    std::fs::write(
        root.join("gradle/libs.versions.toml"),
        "[versions]\nkotlin = \"2.0.0\"\n\n[libraries]\nandroidx-core-ktx = { group = \"androidx.core\", name = \"core-ktx\", version.ref = \"kotlin\" }\n\n[plugins]\nandroid-application = { id = \"com.android.application\", version.ref = \"kotlin\" }\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/com/ex")).unwrap();
    std::fs::write(
        root.join("app/src/main/kotlin/com/ex/A.kt"),
        "package com.ex\nclass A\n",
    )
    .unwrap();
    let script = root.join("app/build.gradle.kts");
    let src = "plugins {\n    alias(libs.plugins.android.application)\n}\n\ndependencies {\n    implementation(libs.androidx.core.ktx)\n}\n";
    std::fs::write(&script, src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&std::fs::canonicalize(&script).unwrap()).unwrap();
    let define = |engine: &mut LspEngine, needle: &str, name: &str| {
        let line_no = src.lines().position(|l| l.contains(needle)).unwrap() as u32;
        let line = src.lines().nth(line_no as usize).unwrap();
        let col = line.find(name).unwrap() as u32;
        engine.handle_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(line_no, col),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
    };

    let catalog = define(&mut engine, "alias", "application").expect("libs.* definition");
    let GotoDefinitionResponse::Scalar(loc) = catalog else {
        panic!("expected one catalog location, got {catalog:?}");
    };
    assert!(
        loc.uri.as_str().ends_with("gradle/libs.versions.toml"),
        "libs.* must navigate to the catalog, got {}",
        loc.uri.as_str()
    );

    let dsl = define(&mut engine, "implementation", "implementation")
        .expect("implementation definition");
    let GotoDefinitionResponse::Scalar(loc) = dsl else {
        panic!("expected one DSL location, got {dsl:?}");
    };
    assert!(
        loc.uri.as_str().ends_with("gradle/knav-gradle-dsl.kt"),
        "implementation must navigate to the Gradle DSL surface, got {}",
        loc.uri.as_str()
    );
}

/// #390: XML buffers outside a resource root are not parseable source files, but they are
/// still open documents: didOpen/didChange text must be kept as a path overlay so XML
/// handlers compute cursor offsets from the buffer instead of stale disk text.
#[test]
fn non_resource_xml_buffer_overlay_drives_definition_and_hover() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/assets")).unwrap();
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
    let xml = root.join("app/src/main/assets/config.xml");
    // The on-disk file is a single line with no non-ASCII prefix, so any cursor on buffer
    // line 1 is out of bounds if the stale disk text is used.
    let disk = r#"<root xmlns:android="http://schemas.android.com/apk/res/android" android:text="@string/app_name" />"#;
    std::fs::write(&xml, disk).unwrap();
    let opened = format!(
        "<!-- 日本語 -->\n{}",
        disk.replace("app_name", "old_name")
    );
    let edited = format!("<!-- 日本語 -->\n{disk}");

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let canon = std::fs::canonicalize(&xml).unwrap();
    let uri = path_to_uri(&canon).unwrap();
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "xml".to_string(),
            version: 1,
            text: opened,
        },
    });
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: edited.clone(),
        }],
    });
    // Simulate the Android resource index of an XML document (references are parsed from
    // the buffer, exactly as `try_sync_android_resource` does for `res/**` files). The
    // regression is that the cursor offset must come from the same buffer text.
    let module_id = engine.index.project.modules[0].id.0;
    engine.index.android_res.update_file_with_text(
        module_id,
        Some("com.ex.app"),
        &canon,
        Some(&edited),
    );

    let line_text = edited.lines().nth(1).unwrap();
    let position = Position::new(1, line_text.find("app_name").unwrap() as u32);

    let definition = engine
        .handle_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("definition from the edited XML buffer");
    let GotoDefinitionResponse::Scalar(loc) = definition else {
        panic!("expected one resource definition, got {definition:?}")
    };
    assert!(
        loc.uri.as_str().ends_with("values/strings.xml"),
        "definition must resolve the buffered @string/app_name, got {}",
        loc.uri.as_str()
    );

    let hover = engine
        .handle_hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            work_done_progress_params: Default::default(),
        })
        .expect("hover from the edited XML buffer");
    let HoverContents::Markup(markup) = hover.contents else {
        panic!("expected markup hover")
    };
    assert!(
        markup.value.contains("string/app_name"),
        "hover must reflect the buffer, not disk: {}",
        markup.value
    );
    assert_eq!(markup.kind, MarkupKind::PlainText);
    assert!(
        !markup.value.contains('`') && !markup.value.contains("**"),
        "plain-text hover must not contain Markdown markers: {}",
        markup.value
    );

    engine.handle_did_close(DidCloseTextDocumentParams {
        text_document: TextDocumentIdentifier { uri },
    });
    let after_close = engine.index.path_text(&xml).expect("disk text after close");
    assert_eq!(
        after_close.as_ref(), disk,
        "didClose must drop the overlay and expose disk text again"
    );
}

/// #391: a well-formed rename that cannot be performed is `RequestFailed` (-32803), not
/// `InvalidRequest` (-32600).
#[test]
fn rename_failure_uses_request_failed_error_code() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src = "package com.ex\nfun realFn() {}\n";
    std::fs::write(kt.join("K.kt"), src).unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&std::fs::canonicalize(kt.join("K.kt")).unwrap()).unwrap();
    let (line, col) = pos_in(src, "fun realFn", "realFn");
    let resp = dispatch_request(
        &mut engine,
        Request {
            id: RequestId::from(42),
            method: "textDocument/rename".to_string(),
            params: serde_json::json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": col },
                "newName": "class"
            }),
        },
    );
    assert_eq!(resp.id, RequestId::from(42));
    assert_eq!(
        resp.response_result.unwrap_err().code,
        ErrorCode::RequestFailed as i32,
        "rename failures must not be reported as InvalidRequest"
    );
}


fn snippet_completion_capabilities() -> ClientCapabilities {
    ClientCapabilities {
        text_document: Some(TextDocumentClientCapabilities {
            completion: Some(CompletionClientCapabilities {
                completion_item: Some(CompletionItemCapability {
                    snippet_support: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn literal_code_action_capabilities() -> ClientCapabilities {
    ClientCapabilities {
        text_document: Some(TextDocumentClientCapabilities {
            code_action: Some(CodeActionClientCapabilities {
                code_action_literal_support: Some(CodeActionLiteralSupport {
                    code_action_kind: CodeActionKindLiteralSupport {
                        value_set: vec![
                            "quickfix".to_string(),
                            "refactor".to_string(),
                            "source.organizeImports".to_string(),
                        ],
                    },
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn markup_capabilities(formats: Vec<MarkupKind>) -> ClientCapabilities {
    let formats = Some(formats);
    ClientCapabilities {
        text_document: Some(TextDocumentClientCapabilities {
            hover: Some(HoverClientCapabilities {
                content_format: formats.clone(),
                ..Default::default()
            }),
            completion: Some(CompletionClientCapabilities {
                completion_item: Some(CompletionItemCapability {
                    documentation_format: formats.clone(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            signature_help: Some(SignatureHelpClientCapabilities {
                signature_information: Some(SignatureInformationSettings {
                    documentation_format: formats,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// #391: hover/completion/signature-help documentation must follow the advertised markup
/// formats, falling back to plain text when the client advertises nothing.
#[test]
fn markup_kinds_follow_client_capabilities_with_plain_text_fallback() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src = "package com.ex\n/** Adds one. */\nfun add(a: Int): Int = a + 1\n\nfun caller() {\n    add(1)\n}\n";
    std::fs::write(kt.join("K.kt"), src).unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&std::fs::canonicalize(kt.join("K.kt")).unwrap()).unwrap();
    let hover_at_pos = |engine: &mut LspEngine| {
        let (line, col) = pos_in(src, "fun add", "add");
        engine.handle_hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(line, col),
            },
            work_done_progress_params: Default::default(),
        })
    };
    let hover_markup = |hover: Hover| match hover.contents {
        HoverContents::Markup(m) => m,
        other => panic!("expected markup hover, got {other:?}"),
    };
    let signature_doc = |engine: &mut LspEngine| {
        let (line, _) = pos_in(src, "add(1)", "add");
        let line_text = src.lines().nth(line as usize).unwrap();
        let col = line_text.find("add(").unwrap() as u32 + 4;
        let help = engine
            .handle_signature_help(SignatureHelpParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, col),
                },
                work_done_progress_params: Default::default(),
                context: None,
            })
            .expect("signature help for add");
        help.signatures
            .into_iter()
            .find_map(|s| match s.documentation {
                Some(Documentation::MarkupContent(m)) => Some(m),
                _ => None,
            })
            .expect("add has KDoc documentation")
    };

    let completion_doc = |engine: &mut LspEngine| {
        let (line, _) = pos_in(src, "add(1)", "add");
        let line_text = src.lines().nth(line as usize).unwrap();
        let col = line_text.find("ad").unwrap() as u32 + 2;
        let completion = engine
            .handle_completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, col),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .expect("completion for add");
        let CompletionResponse::List(list) = completion else {
            panic!("expected a completion list")
        };
        list.items
            .into_iter()
            .find_map(|i| match i.documentation {
                Some(Documentation::MarkupContent(m)) => Some(m),
                _ => None,
            })
            .expect("add completion has KDoc documentation")
    };
    let assert_plain = |m: MarkupContent| {
        assert_eq!(m.kind, MarkupKind::PlainText);
        assert!(
            !m.value.contains("```") && !m.value.contains('`') && !m.value.contains("**"),
            "plain-text payload still contains Markdown markers: {}",
            m.value
        );
    };

    // No advertised format: fall back to plain text, with the Markdown markers stripped.
    assert_plain(hover_markup(hover_at_pos(&mut engine).unwrap()));
    assert_plain(completion_doc(&mut engine));
    assert_plain(signature_doc(&mut engine));

    // Markdown advertised: markdown is used.
    engine.set_client_capabilities(markup_capabilities(vec![MarkupKind::Markdown]));
    assert_eq!(hover_markup(hover_at_pos(&mut engine).unwrap()).kind, MarkupKind::Markdown);
    assert_eq!(completion_doc(&mut engine).kind, MarkupKind::Markdown);
    assert_eq!(signature_doc(&mut engine).kind, MarkupKind::Markdown);

    // Only plain text advertised: plain text wins over the markdown default.
    engine.set_client_capabilities(markup_capabilities(vec![MarkupKind::PlainText]));
    assert_plain(hover_markup(hover_at_pos(&mut engine).unwrap()));
    assert_plain(completion_doc(&mut engine));
    assert_plain(signature_doc(&mut engine));
}

/// #402: untitled buffers already serve hover/completion/signature help; folding ranges and
/// inlay hints must materialize the same transient document instead of returning nothing.
#[test]
fn untitled_document_serves_folding_ranges_and_inlay_hints() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/p")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri: Uri = "untitled:Untitled-402".parse().unwrap();
    let text = "package p\n\nclass Box {\n    fun f(x: Int) {\n        val n = x\n        println(n)\n    }\n}\n";
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "kotlin".to_string(),
            version: 1,
            text: text.to_string(),
        },
    });

    let folds = engine
        .handle_folding_range(FoldingRangeParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("folding ranges for an untitled buffer");
    assert!(
        folds.iter().any(|f| f.start_line == 2),
        "expected the class body to fold: {folds:?}"
    );

    let hints = engine
        .handle_inlay_hints(InlayHintParams {
            text_document: TextDocumentIdentifier { uri },
            range: Range::new(Position::new(0, 0), Position::new(8, 0)),
            work_done_progress_params: Default::default(),
        })
        .expect("inlay hints for an untitled buffer");
    assert!(
        hints.iter().any(|h| matches!(&h.label, InlayHintLabel::String(s) if s.contains("Int"))),
        "expected an inferred Int hint for `val n = x`: {hints:?}"
    );
}

/// #419(a): `@Deprecated` declarations must carry `SymbolTag::DEPRECATED` (and the legacy
/// `deprecated` flag) on every symbol surface, not just semantic tokens.
#[test]
#[allow(deprecated)]
fn deprecated_declarations_emit_symbol_tags_in_every_symbol_surface() {
    fn nested_tags(syms: &[DocumentSymbol], name: &str) -> Option<(Option<Vec<SymbolTag>>, Option<bool>)> {
        for s in syms {
            if s.name == name {
                return Some((s.tags.clone(), s.deprecated));
            }
            if let Some(children) = &s.children {
                if let Some(found) = nested_tags(children, name) {
                    return Some(found);
                }
            }
        }
        None
    }

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/p");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src = "package p\n\n@Deprecated(\"old\")\nfun oldFun() {}\n\n@Deprecated(\"old\")\nclass OldType\n\nfun use() { oldFun() }\n";
    let path = kt.join("Dep.kt");
    std::fs::write(&path, src).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&std::fs::canonicalize(&path).unwrap()).unwrap();

    // documentSymbol (hierarchical)
    engine.set_client_capabilities(ClientCapabilities {
        text_document: Some(TextDocumentClientCapabilities {
            document_symbol: Some(DocumentSymbolClientCapabilities {
                hierarchical_document_symbol_support: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    let doc_syms = match engine
        .handle_document_symbol(DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("document symbols")
    {
        DocumentSymbolResponse::Nested(syms) => syms,
        other => panic!("expected nested document symbols, got {other:?}"),
    };
    let (tags, deprecated) = nested_tags(&doc_syms, "oldFun").expect("oldFun document symbol");
    assert_eq!(tags, Some(vec![SymbolTag::DEPRECATED]), "documentSymbol tags");
    assert_eq!(deprecated, Some(true), "documentSymbol legacy deprecated flag");

    // workspace/symbol
    let ws = match engine
        .handle_workspace_symbol(WorkspaceSymbolParams {
            query: "oldFun".to_string(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("workspace symbols")
    {
        WorkspaceSymbolResponse::Flat(list) => list,
        other => panic!("expected flat workspace symbols, got {other:?}"),
    };
    let ws_old = ws.iter().find(|s| s.name == "oldFun").expect("oldFun workspace symbol");
    assert_eq!(ws_old.tags, Some(vec![SymbolTag::DEPRECATED]), "workspace/symbol tags");
    assert_eq!(ws_old.deprecated, Some(true), "workspace/symbol legacy flag");

    // call hierarchy
    let (line, col) = pos_in(src, "fun oldFun", "oldFun");
    let call_item = engine
        .handle_prepare_call_hierarchy(CallHierarchyPrepareParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(line, col),
            },
            work_done_progress_params: Default::default(),
        })
        .expect("call hierarchy")
        .remove(0);
    assert_eq!(call_item.tags, Some(vec![SymbolTag::DEPRECATED]), "call hierarchy tags");

    // type hierarchy
    let (line, col) = pos_in(src, "class OldType", "OldType");
    let type_item = engine
        .handle_prepare_type_hierarchy(TypeHierarchyPrepareParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: Position::new(line, col),
            },
            work_done_progress_params: Default::default(),
        })
        .expect("type hierarchy")
        .remove(0);
    assert_eq!(type_item.tags, Some(SymbolTag::DEPRECATED), "type hierarchy tags");
}

/// #419(b): untitled buffers must serve document symbols and semantic tokens too.
#[test]
fn untitled_document_serves_document_symbols_and_semantic_tokens() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/p")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri: Uri = "untitled:Untitled-419".parse().unwrap();
    let text = "package p\n\nclass Box {\n    fun f(x: Int): Int = x\n}\n";
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "kotlin".to_string(),
            version: 1,
            text: text.to_string(),
        },
    });

    let syms = engine
        .handle_document_symbol(DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("document symbols for an untitled buffer");
    let names: Vec<String> = match syms {
        DocumentSymbolResponse::Nested(s) => s.into_iter().map(|s| s.name).collect(),
        DocumentSymbolResponse::Flat(s) => s.into_iter().map(|s| s.name).collect(),
    };
    assert!(names.contains(&"Box".to_string()), "missing Box: {names:?}");

    let tokens = engine
        .handle_semantic_tokens_full(SemanticTokensParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("semantic tokens for an untitled buffer");
    let SemanticTokensResult::Tokens(tokens) = tokens else {
        panic!("expected full semantic tokens")
    };
    assert!(!tokens.data.is_empty(), "untitled buffer produced no semantic tokens");
}

/// #419(c): snippet placeholders must be stripped when the client does not advertise
/// `snippetSupport`, and code actions must fall back to `Command` without literal support.
#[test]
fn completion_and_code_actions_respect_unadvertised_client_capabilities() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/p");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src = "package p\nfun greet(name: String) {}\nfun call() { gre }\n";
    let path = kt.join("Main.kt");
    std::fs::write(&path, src).unwrap();
    let other = kt.join("Other.kt");
    std::fs::write(&other, "package other\nclass SpecialRepo\n").unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&std::fs::canonicalize(&path).unwrap()).unwrap();
    let (line, col) = pos_in(src, "fun call() { gre }", "gre");
    let completion_at = |engine: &mut LspEngine| {
        let CompletionResponse::List(list) = engine
            .handle_completion(CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, col + 3),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            })
            .expect("completion")
        else {
            panic!("expected a completion list")
        };
        list.items
            .into_iter()
            .find(|i| i.label == "greet")
            .expect("greet completion")
    };

    // No snippetSupport advertised: plain text with the `$0` placeholder removed.
    let item = completion_at(&mut engine);
    assert_eq!(item.insert_text_format, Some(InsertTextFormat::PLAIN_TEXT));
    assert_eq!(item.insert_text.as_deref(), Some("greet()"));

    // snippetSupport advertised: keep the snippet.
    engine.set_client_capabilities(ClientCapabilities {
        text_document: Some(TextDocumentClientCapabilities {
            completion: Some(CompletionClientCapabilities {
                completion_item: Some(CompletionItemCapability {
                    snippet_support: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    let item = completion_at(&mut engine);
    assert_eq!(item.insert_text_format, Some(InsertTextFormat::SNIPPET));
    assert_eq!(item.insert_text.as_deref(), Some("greet($0)"));

    // Code action: without literal support the response must be `Command`, not `CodeAction`.
    let ca_src = "package p\nfun demo() { val r: SpecialRepo? = null }\n";
    std::fs::write(&path, ca_src).unwrap();
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier { uri: uri.clone(), version: 2 },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: ca_src.to_string(),
        }],
    });
    let (line, col) = pos_in(ca_src, "SpecialRepo", "SpecialRepo");
    let actions = engine
        .handle_code_action(CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(line, col), Position::new(line, col)),
            context: CodeActionContext::default(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("code actions");
    // #466: a Command fallback would be unexecutable (no workspace/executeCommand
    // handler), so without literal support the suggestion is simply not offered.
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, CodeActionOrCommand::Command(_))),
        "unexecutable Command fallback without codeActionLiteralSupport: {actions:?}"
    );

    // With literal support the same suggestion is a structured CodeAction.
    engine.set_client_capabilities(ClientCapabilities {
        text_document: Some(TextDocumentClientCapabilities {
            code_action: Some(CodeActionClientCapabilities {
                code_action_literal_support: Some(CodeActionLiteralSupport {
                    code_action_kind: CodeActionKindLiteralSupport {
                        value_set: vec!["quickfix".to_string()],
                    },
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    let actions = engine
        .handle_code_action(CodeActionParams {
            text_document: TextDocumentIdentifier { uri },
            range: Range::new(Position::new(line, col), Position::new(line, col)),
            context: CodeActionContext::default(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("code actions");
    assert!(
        actions.iter().any(|a| matches!(a, CodeActionOrCommand::CodeAction(c) if c.title.contains("SpecialRepo"))),
        "expected a literal CodeAction with literal support: {actions:?}"
    );
}

/// #420: every workspace folder is indexed, and `workspace/didChangeWorkspaceFolders`
/// adds/removes roots instead of silently ignoring the notification.
#[test]
fn multi_root_workspace_indexes_every_folder_and_handles_folder_changes() {
    let tmp = tempdir().unwrap();
    let setup = |name: &str, package: &str, class: &str| {
        let root = tmp.path().join(name);
        std::fs::create_dir_all(root.join("app/src/main/kotlin").join(package.replace('.', "/")))
            .unwrap();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        std::fs::write(
            root.join("app/src/main/kotlin")
                .join(package.replace('.', "/"))
                .join(format!("{class}.kt")),
            format!("package {package}\nclass {class}\n"),
        )
        .unwrap();
        root
    };
    let folder_a = setup("folder_a", "p.a", "Alpha");
    let folder_b = setup("folder_b", "p.b", "Beta");
    let opts = BuildOptions {
        use_disk_cache: false,
        index_binaries: false,
        static_project_only: true,
    };

    let engine = LspEngine::open_workspaces(&[folder_a.clone(), folder_b.clone()], opts).unwrap();
    assert!(
        workspace_symbol_names(&engine, "Alpha").contains(&"Alpha".to_string()),
        "first workspace folder was not indexed"
    );
    assert!(
        workspace_symbol_names(&engine, "Beta").contains(&"Beta".to_string()),
        "second workspace folder was silently dropped"
    );

    // A folder added after initialize must be indexed too.
    let mut engine = LspEngine::open_workspaces(&[folder_a], opts).unwrap();
    assert!(workspace_symbol_names(&engine, "Beta").is_empty());
    engine.handle_did_change_workspace_folders(DidChangeWorkspaceFoldersParams {
        event: WorkspaceFoldersChangeEvent {
            added: vec![WorkspaceFolder {
                uri: path_to_uri(&folder_b).unwrap(),
                name: "folder_b".to_string(),
            }],
            removed: Vec::new(),
        },
    });
    assert!(
        workspace_symbol_names(&engine, "Beta").contains(&"Beta".to_string()),
        "workspace/didChangeWorkspaceFolders must index the added folder"
    );
}

/// #466(3): `initialize` is a known method, so a repeated initialize is `InvalidRequest`
/// (-32600), never `MethodNotFound` (-32601).
#[test]
fn issue_466_repeated_initialize_is_invalid_request() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/p")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let resp = dispatch_request(
        &mut engine,
        Request {
            id: RequestId::from(466),
            method: "initialize".to_string(),
            params: serde_json::json!({}),
        },
    );
    assert_eq!(resp.id, RequestId::from(466));
    assert_eq!(
        resp.response_result.unwrap_err().code,
        ErrorCode::InvalidRequest as i32,
        "a second initialize is out of order, not an unknown method"
    );
}

/// #466(2): a client without `codeActionLiteralSupport` must never receive a `Command`
/// that the server cannot execute (there is no `workspace/executeCommand` handler).
#[test]
fn issue_466_code_action_command_fallback_is_not_unexecutable() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/com/other")).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/com/app")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    std::fs::write(
        root.join("app/src/main/kotlin/com/other/SpecialRepo.kt"),
        "package com.other\nclass SpecialRepo\n",
    )
    .unwrap();
    let src_path = root.join("app/src/main/kotlin/com/app/Main.kt");
    let src = "package com.app\nfun demo() {\n    val r: SpecialRepo? = null\n}\n";
    std::fs::write(&src_path, src).unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    // Default capabilities: no codeActionLiteralSupport.
    let uri = path_to_uri(&std::fs::canonicalize(&src_path).unwrap()).unwrap();
    let (line, col) = pos_in(src, "SpecialRepo", "SpecialRepo");
    let actions = engine
        .handle_code_action(CodeActionParams {
            text_document: TextDocumentIdentifier { uri },
            range: Range::new(Position::new(line, col), Position::new(line, col)),
            context: CodeActionContext::default(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .unwrap_or_default();
    for action in &actions {
        if let CodeActionOrCommand::Command(cmd) = action {
            assert_ne!(
                cmd.command, "knav.applyWorkspaceEdit",
                "the server emitted a command it has no workspace/executeCommand arm for"
            );
        }
    }
    assert!(
        !LspEngine::server_capabilities_json()
            .as_object()
            .unwrap()
            .contains_key("executeCommandProvider"),
        "executeCommandProvider must not be advertised without a handler"
    );
}

/// #467(2): locations and edits for an `untitled:` buffer must use the client's URI, not
/// the transient file the engine indexes under `.knav/cache/untitled`.
#[test]
fn issue_467_untitled_buffer_responses_use_client_uri() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    std::fs::create_dir_all(root.join("app/src/main/kotlin/p")).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let text = [
        "package p",
        "fun g() {",
        "    val local = 1",
        "    println(local)",
        "}",
    ]
    .join("\n");
    let pos_of = |line: &str, needle: &str| {
        let line_idx = text.lines().position(|l| l == line).unwrap() as u32;
        Position::new(line_idx, line.find(needle).unwrap() as u32)
    };
    let local_decl = pos_of("    val local = 1", "local");
    let local_use = pos_of("    println(local)", "local");
    let uri: Uri = "untitled:Untitled-467".parse().unwrap();
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "kotlin".to_string(),
            version: 1,
            text: text.clone(),
        },
    });
    let tdpp = |pos: Position| TextDocumentPositionParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        position: pos,
    };
    let definition = engine
        .handle_definition(GotoDefinitionParams {
            text_document_position_params: tdpp(local_use),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("definition inside an untitled buffer");
    let locs = match definition {
        GotoDefinitionResponse::Scalar(loc) => vec![loc],
        GotoDefinitionResponse::Array(locs) => locs,
        other => panic!("unexpected definition response: {other:?}"),
    };
    for loc in &locs {
        assert_eq!(
            loc.uri, uri,
            "definition must point at the client's untitled URI, got {}",
            loc.uri.as_str()
        );
    }
    let references = engine
        .handle_references(ReferenceParams {
            text_document_position: tdpp(local_decl),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: ReferenceContext {
                include_declaration: true,
            },
        })
        .expect("references inside an untitled buffer");
    for loc in &references {
        assert_eq!(
            loc.uri, uri,
            "references must point at the client's untitled URI, got {}",
            loc.uri.as_str()
        );
    }
}

/// #473: `documentSymbol` details must use the file's language; a Java field is not a Kotlin
/// `field` and a Java method has no `fun`/`: ReturnType`.
#[test]
fn java_document_symbol_details_use_java_syntax() {
    fn nested_detail(syms: &[DocumentSymbol], name: &str) -> Option<String> {
        for s in syms {
            if s.name == name {
                return s.detail.clone();
            }
            if let Some(children) = &s.children {
                if let Some(found) = nested_detail(children, name) {
                    return Some(found);
                }
            }
        }
        None
    }

    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let dir = root.join("app/src/main/java/p");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src = "package p;\n\nclass Foo {\n    int count;\n    String getName(int id) { return \"\"; }\n}\n";
    let path = dir.join("Foo.java");
    std::fs::write(&path, src).unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&std::fs::canonicalize(&path).unwrap()).unwrap();
    engine.set_client_capabilities(ClientCapabilities {
        text_document: Some(TextDocumentClientCapabilities {
            document_symbol: Some(DocumentSymbolClientCapabilities {
                hierarchical_document_symbol_support: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    let syms = match engine
        .handle_document_symbol(DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("document symbols")
    {
        DocumentSymbolResponse::Nested(syms) => syms,
        other => panic!("expected nested document symbols, got {other:?}"),
    };
    let field = nested_detail(&syms, "count").expect("count symbol");
    assert!(field.contains("int count"), "{field}");
    assert!(!field.contains("field count"), "{field}");
    let method = nested_detail(&syms, "getName").expect("getName symbol");
    assert!(method.contains("String getName(int id)"), "{method}");
    assert!(!method.contains("fun getName"), "{method}");
}

/// #480: Android-resource definition positions are decoded from the OPEN buffer
/// (overlay-aware, request-scoped cache), never from stale disk text.
#[test]
fn android_resource_definition_decodes_open_buffer_positions() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let values = root.join("app/src/main/res/values");
    std::fs::create_dir_all(&values).unwrap();
    std::fs::write(
        root.join("app/build.gradle.kts"),
        r#"android { namespace = "com.ex" }"#,
    )
    .unwrap();
    let strings = values.join("strings.xml");
    // Disk text is pure ASCII and has no non-ASCII prefix.
    std::fs::write(
        &strings,
        "<resources>\n    <string name=\"foo\">Foo</string>\n</resources>\n",
    )
    .unwrap();
    let manifest = root.join("app/src/main/AndroidManifest.xml");
    let manifest_text = "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n    <application android:label=\"@string/foo\" />\n</manifest>\n";
    std::fs::write(&manifest, manifest_text).unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let strings_uri = path_to_uri(&std::fs::canonicalize(&strings).unwrap()).unwrap();
    let buffer = "<resources>\n    <!-- 日本語 --><string name=\"foo\">Foo</string>\n</resources>\n";
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: strings_uri,
            language_id: "xml".to_string(),
            version: 1,
            text: buffer.to_string(),
        },
    });

    let manifest_uri = path_to_uri(&std::fs::canonicalize(&manifest).unwrap()).unwrap();
    let line = manifest_text
        .lines()
        .position(|l| l.contains("@string/foo"))
        .unwrap() as u32;
    let line_text = manifest_text.lines().nth(line as usize).unwrap();
    let col = (line_text.find("@string/foo").unwrap() + "@string/".len()) as u32;
    let definition = engine
        .handle_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: manifest_uri },
                position: Position::new(line, col),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("definition for @string/foo");
    let locs = match definition {
        GotoDefinitionResponse::Scalar(loc) => vec![loc],
        GotoDefinitionResponse::Array(locs) => locs,
        other => panic!("unexpected definition response: {other:?}"),
    };
    let loc = locs
        .iter()
        .find(|l| l.uri.as_str().ends_with("/values/strings.xml"))
        .expect("strings.xml declaration location");
    let buffer_line = buffer.lines().nth(1).unwrap();
    let expected = buffer_line[..buffer_line.find("<string").unwrap()]
        .encode_utf16()
        .count() as u32;
    assert_eq!(expected, 16, "CJK comment is 12 UTF-16 units after 4 spaces");
    assert_eq!(
        loc.range.start,
        Position::new(1, expected),
        "definition must decode the open buffer, not the ASCII disk line: {loc:?}"
    );
}

/// #480: `didSave` without `text` must not replace an open source buffer's overlay with
/// the stale disk text.
#[test]
fn did_save_without_text_keeps_open_source_overlay() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/p");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let path = kt.join("A.kt");
    std::fs::write(&path, "package p\nclass OnDisk\n").unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&std::fs::canonicalize(&path).unwrap()).unwrap();
    let opened = "package p\nclass Opened {\n    fun before() {}\n}\n";
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "kotlin".to_string(),
            version: 1,
            text: opened.to_string(),
        },
    });
    let changed = "package p\nclass Changed {\n    fun after() {}\n}\n";
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: changed.to_string(),
        }],
    });
    engine.handle_did_save(DidSaveTextDocumentParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        text: None,
    });

    let syms = engine
        .handle_document_symbol(DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("document symbols");
    let names: Vec<String> = match syms {
        DocumentSymbolResponse::Nested(s) => s.into_iter().map(|s| s.name).collect(),
        DocumentSymbolResponse::Flat(s) => s.into_iter().map(|s| s.name).collect(),
    };
    assert!(
        names.contains(&"Changed".to_string()),
        "the open buffer must stay authoritative after didSave without text: {names:?}"
    );
    assert!(
        !names.contains(&"OnDisk".to_string()),
        "stale disk text replaced the open overlay: {names:?}"
    );
}

/// #481: the advertised markup format list is a preference ORDER; the first entry wins.
#[test]
fn markup_preference_order_is_honoured() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let kt = root.join("app/src/main/kotlin/com/ex");
    std::fs::create_dir_all(&kt).unwrap();
    std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
    let src = "package com.ex\n/** Adds one. */\nfun add(a: Int): Int = a + 1\n";
    std::fs::write(kt.join("K.kt"), src).unwrap();
    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&std::fs::canonicalize(kt.join("K.kt")).unwrap()).unwrap();
    let (line, col) = pos_in(src, "fun add", "add");
    let hover_kind = |engine: &mut LspEngine| {
        let hover = engine
            .handle_hover(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, col),
                },
                work_done_progress_params: Default::default(),
            })
            .expect("hover on add");
        match hover.contents {
            HoverContents::Markup(m) => m.kind,
            other => panic!("expected markup hover, got {other:?}"),
        }
    };

    // Plain text is listed first even though markdown is also supported.
    engine.set_client_capabilities(markup_capabilities(vec![
        MarkupKind::PlainText,
        MarkupKind::Markdown,
    ]));
    assert_eq!(
        hover_kind(&mut engine),
        MarkupKind::PlainText,
        "the first advertised format is the client's preference"
    );
    // Reversing the order reverses the negotiation.
    engine.set_client_capabilities(markup_capabilities(vec![
        MarkupKind::Markdown,
        MarkupKind::PlainText,
    ]));
    assert_eq!(hover_kind(&mut engine), MarkupKind::Markdown);
}
