use knav_index::{BuildOptions, WorkspaceIndex};
use knav_lsp::{main_loop, path_to_uri, LspEngine};
use knav_resolve::resolve_at;
use lsp_server::{Connection, Message, Notification, Request, RequestId};
use lsp_types::*;
use tempfile::tempdir;

fn setup_e2e_workspace() -> (tempfile::TempDir, LspEngine) {
    let tmp = tempdir().unwrap();
    let root = tmp.path();

    std::fs::write(
        root.join("settings.gradle.kts"),
        r#"
enableFeaturePreview("TYPESAFE_PROJECT_ACCESSORS")
include(":core:model", ":feature:feed")
"#,
    )
    .unwrap();

    let core = root.join("core/model");
    std::fs::create_dir_all(core.join("src/main/kotlin/com/app/model")).unwrap();
    std::fs::write(
        core.join("build.gradle.kts"),
        r#"android { namespace = "com.app.model" }"#,
    )
    .unwrap();
    std::fs::write(
        core.join("src/main/kotlin/com/app/model/FeedRepo.kt"),
        r#"package com.app.model

/** Represents a feed entry. */
data class FeedItem(val id: String, val headline: String)

interface FeedRepo {
    suspend fun fetchFeed(): List<FeedItem>
}

class LocalFeedRepo : FeedRepo {
    override suspend fun fetchFeed(): List<FeedItem> = emptyList()
}
"#,
    )
    .unwrap();

    let feat = root.join("feature/feed");
    std::fs::create_dir_all(feat.join("src/main/kotlin/com/app/feed")).unwrap();
    std::fs::create_dir_all(feat.join("src/main/res/values")).unwrap();
    std::fs::write(
        feat.join("build.gradle.kts"),
        r#"
android { namespace = "com.app.feed" }
dependencies { implementation(projects.core.model) }
"#,
    )
    .unwrap();
    std::fs::write(
        feat.join("src/main/res/values/strings.xml"),
        r#"<resources>
    <string name="feed_title">Latest Feed</string>
</resources>"#,
    )
    .unwrap();
    std::fs::write(
        feat.join("src/main/kotlin/com/app/feed/FeedScreen.kt"),
        r#"package com.app.feed

import com.app.model.FeedItem
import com.app.model.FeedRepo

@Composable
fun FeedScreen(repo: FeedRepo) {
    val title = stringResource(R.string.feed_title)
    val items = repo.fetchFeed()
    val first = items.first()
    val h = first.headline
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
    (tmp, engine)
}

fn assert_index_tables_eq(a: &WorkspaceIndex, b: &WorkspaceIndex) {
    assert_eq!(a.fqn_to_decls, b.fqn_to_decls, "fqn postings");
    assert_eq!(a.name_to_decls, b.name_to_decls, "name postings");
    assert_eq!(a.pkg_to_decls, b.pkg_to_decls, "package postings");
    assert_eq!(a.extension_by_name, b.extension_by_name, "extension postings");
    assert_eq!(a.members_by_parent, b.members_by_parent, "member postings");
    assert_eq!(a.subtypes_by_super, b.subtypes_by_super, "subtype postings");
    assert_eq!(a.ident_to_files, b.ident_to_files, "identifier postings");
    assert_eq!(a.alias_to_files, b.alias_to_files, "alias postings");
    assert_eq!(a.facade_to_files, b.facade_to_files, "facade postings");
    assert_eq!(a.completion_index.names, b.completion_index.names);
    assert_eq!(a.completion_index.name_bigrams, b.completion_index.name_bigrams);
    assert_eq!(a.completion_index.name_chars, b.completion_index.name_chars);
    assert_eq!(a.completion_index.pkg_names, b.completion_index.pkg_names);
    assert_eq!(a.completion_index.extensions, b.completion_index.extensions);
    assert_eq!(a.completion_index.fqns, b.completion_index.fqns);
    assert_eq!(a.completion_index.annotations, b.completion_index.annotations);
    assert_eq!(a.completion_index.types, b.completion_index.types);
}

/// #347: a small `didChange` must leave the index exactly equal to a fresh build of the edited
/// text (the incremental-update invariant), including every per-file posting.
#[test]
fn did_change_index_equals_fresh_build() {
    let (tmp, mut engine) = setup_e2e_workspace();
    let root_canon = std::fs::canonicalize(tmp.path()).unwrap();
    let screen_path =
        root_canon.join("feature/feed/src/main/kotlin/com/app/feed/FeedScreen.kt");
    let repo_path = root_canon.join("core/model/src/main/kotlin/com/app/model/FeedRepo.kt");
    let uri = path_to_uri(&screen_path).unwrap();
    let before = std::fs::read_to_string(&screen_path).unwrap();
    let after = before.replacen("val h = first.headline", "val headline = first.headline", 1);
    assert_ne!(before, after);

    // Range edit replacing the single `h` identifier on line 10.
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: Some(Range::new(Position::new(10, 8), Position::new(10, 9))),
            range_length: None,
            text: "headline".to_string(),
        }],
    });

    // #385: also edit a file that declares types. A type added to a later file first makes
    // the completion `types` posting span files; the type-declaring edit in the earlier file
    // must then leave the list sorted exactly like a fresh build.
    let typed_screen = format!("{after}\nclass ScreenMarker\n");
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier { uri, version: 3 },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: typed_screen.clone(),
        }],
    });
    let repo_before = std::fs::read_to_string(&repo_path).unwrap();
    let repo_after = repo_before.replacen(
        "class LocalFeedRepo : FeedRepo",
        "class LocalRepo : FeedRepo",
        1,
    );
    assert_ne!(repo_before, repo_after);
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: path_to_uri(&repo_path).unwrap(),
            version: 4,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: repo_after.clone(),
        }],
    });

    std::fs::write(&screen_path, &typed_screen).unwrap();
    std::fs::write(&repo_path, &repo_after).unwrap();
    let fresh = LspEngine::open_workspace(
        &root_canon,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    assert_index_tables_eq(&engine.index, &fresh.index);
    let fid = engine.index.file_id_for_path(&screen_path).unwrap();
    assert_eq!(engine.index.file_text(fid).unwrap().as_ref(), typed_screen);
}

#[test]
fn e2e_navigation_hierarchy_hover_rename_and_live_edit() {
    let (tmp, mut engine) = setup_e2e_workspace();
    let root_canon = std::fs::canonicalize(tmp.path()).unwrap();
    let screen_path = root_canon.join("feature/feed/src/main/kotlin/com/app/feed/FeedScreen.kt");
    let repo_path = root_canon.join("core/model/src/main/kotlin/com/app/model/FeedRepo.kt");
    let screen_uri = path_to_uri(&screen_path).unwrap();
    let repo_uri = path_to_uri(&repo_path).unwrap();

    // 1. Go-to-definition on R.string.feed_title -> strings.xml
    let def_r = engine
        .handle_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: screen_uri.clone(),
                },
                position: Position::new(7, 42),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("R.string definition");
    match def_r {
        GotoDefinitionResponse::Scalar(loc) => {
            assert!(loc.uri.as_str().ends_with("strings.xml"));
            assert_eq!(loc.range.start.line, 1);
        }
        other => panic!("unexpected response: {other:?}"),
    }

    // 2. Hover on R.string.feed_title shows XML value preview
    let hover_r = engine
        .handle_hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: screen_uri.clone(),
                },
                position: Position::new(7, 42),
            },
            work_done_progress_params: Default::default(),
        })
        .expect("R.string hover");
    if let HoverContents::Markup(m) = hover_r.contents {
        assert!(m.value.contains("Latest Feed"), "hover: {}", m.value);
    }

    // 3. Go-to-type-definition on local variable `first` -> FeedItem
    let type_def = engine
        .handle_type_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: screen_uri.clone(),
                },
                position: Position::new(10, 14),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("typeDefinition on first");
    match type_def {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, repo_uri);
            assert_eq!(loc.range.start.line, 3);
        }
        other => panic!("unexpected typeDefinition: {other:?}"),
    }

    // 4. Go-to-implementation on FeedRepo -> LocalFeedRepo
    let impls = engine
        .handle_implementation(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: repo_uri.clone(),
                },
                position: Position::new(5, 12),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("implementation on FeedRepo");
    match impls {
        GotoDefinitionResponse::Array(locs) => {
            assert_eq!(locs.len(), 1);
            assert_eq!(locs[0].range.start.line, 9);
        }
        other => panic!("unexpected impls: {other:?}"),
    }

    // 5. Call hierarchy prepare + incoming calls on FeedRepo.fetchFeed
    let ch_items = engine
        .handle_prepare_call_hierarchy(CallHierarchyPrepareParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: repo_uri.clone(),
                },
                position: Position::new(6, 18),
            },
            work_done_progress_params: Default::default(),
        })
        .expect("prepareCallHierarchy");
    let incoming = engine
        .handle_incoming_calls(CallHierarchyIncomingCallsParams {
            item: ch_items[0].clone(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("incomingCalls");
    assert_eq!(incoming.len(), 1);
    assert_eq!(incoming[0].from.name, "FeedScreen");

    // 6. Type hierarchy subtypes on FeedRepo
    let th_items = engine
        .handle_prepare_type_hierarchy(TypeHierarchyPrepareParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: repo_uri.clone(),
                },
                position: Position::new(5, 12),
            },
            work_done_progress_params: Default::default(),
        })
        .expect("prepareTypeHierarchy");
    let subtypes = engine
        .handle_subtypes(TypeHierarchySubtypesParams {
            item: th_items[0].clone(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("subtypes");
    assert_eq!(subtypes.len(), 1);
    assert_eq!(subtypes[0].name, "LocalFeedRepo");

    // 7. Workspace symbol fuzzy search
    let wsyms = engine
        .handle_workspace_symbol(WorkspaceSymbolParams {
            query: "FeedScr".to_string(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("workspace/symbol");
    match wsyms {
        WorkspaceSymbolResponse::Flat(list) => {
            assert!(list.iter().any(|s| s.name == "FeedScreen"));
        }
        _ => panic!("expected flat workspace symbols"),
    }

    // 8. Inlay hints on FeedScreen infer `first: FeedItem`
    let hints = engine
        .handle_inlay_hints(InlayHintParams {
            work_done_progress_params: Default::default(),
            text_document: TextDocumentIdentifier {
                uri: screen_uri.clone(),
            },
            range: Range::new(Position::new(0, 0), Position::new(20, 0)),
        })
        .expect("inlay hints");
    assert!(
        hints.iter().any(|h| matches!(&h.label, InlayHintLabel::String(s) if s.contains("FeedItem"))),
        "expected FeedItem inlay hint, got {hints:?}"
    );

    // 9. Semantic rename on FeedItem.headline across modules
    let edit = engine
        .handle_rename(RenameParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: repo_uri.clone(),
                },
                position: Position::new(3, 42),
            },
            new_name: "summary".to_string(),
            work_done_progress_params: Default::default(),
        })
        .expect("rename");
    let changes = edit.changes.unwrap();
    assert_eq!(changes.len(), 2, "expected edits across 2 modules: {changes:?}");

    // 10. Live incremental `didChange` immediately updates go-to-def!
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: repo_uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: r#"package com.app.model
data class FeedItem(val id: String, val headline: String, val extraBadge: String)
interface FeedRepo { suspend fun fetchFeed(): List<FeedItem> }
class LocalFeedRepo : FeedRepo { override suspend fun fetchFeed(): List<FeedItem> = emptyList() }
"#
            .to_string(),
        }],
    });
    let wsyms_after = engine
        .handle_workspace_symbol(WorkspaceSymbolParams {
            query: "extraBadge".to_string(),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .unwrap();
    match wsyms_after {
        WorkspaceSymbolResponse::Flat(list) => {
            assert!(list.iter().any(|s| s.name == "extraBadge"));
        }
        _ => panic!("expected extraBadge after didChange"),
    }
}

/// #320: a scratch buffer without a `file:` URI must still receive didChange and serve
/// completion/hover from its text instead of being silently dropped.
#[test]
fn e2e_non_file_uri_buffer_gets_did_change_completion_and_hover() {
    let (_tmp, mut engine) = setup_e2e_workspace();
    let uri: Uri = "untitled:Untitled-1".parse().unwrap();
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "kotlin".to_string(),
            version: 1,
            text: "package p\nfun f() { val x = 1; x. }\n".to_string(),
        },
    });
    // Full-document didChange: if the notification were dropped, the buffer below would still
    // be the old `x = 1` text and neither completion nor hover would resolve at line 2.
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "package p\nimport com.app.model.FeedRepo\nfun f(repo: FeedRepo) { repo. }\n"
                .to_string(),
        }],
    });

    let completion = engine
        .handle_completion(CompletionParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: Position::new(2, 29),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        })
        .expect("completion on a non-file URI");
    let CompletionResponse::List(list) = completion else {
        panic!("expected a completion list");
    };
    assert!(
        list.items.iter().any(|i| i.label == "fetchFeed"),
        "expected FeedRepo.fetchFeed from the edited scratch buffer: {:?}",
        list.items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );

    let hover = engine.handle_hover(HoverParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri },
            position: Position::new(2, 13),
        },
        work_done_progress_params: Default::default(),
    });
    assert!(hover.is_some(), "hover on FeedRepo in a scratch buffer");
}

/// #321: documentSymbol must answer with flat `SymbolInformation[]` unless the client
/// advertised `hierarchicalDocumentSymbolSupport`.
#[test]
fn e2e_document_symbol_shape_follows_client_hierarchy_capability() {
    let (tmp, mut engine) = setup_e2e_workspace();
    let repo_path =
        std::fs::canonicalize(tmp.path().join("core/model/src/main/kotlin/com/app/model/FeedRepo.kt"))
            .unwrap();
    let uri = path_to_uri(&repo_path).unwrap();
    let params = || DocumentSymbolParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };

    // No initialize capabilities recorded: the client did not advertise hierarchy support.
    let flat = engine.handle_document_symbol(params()).unwrap();
    let DocumentSymbolResponse::Flat(flat) = flat else {
        panic!("expected flat SymbolInformation without hierarchical support: {flat:?}");
    };
    assert!(
        flat.iter().any(|s| s.name == "fetchFeed"
            && s.container_name.as_deref() == Some("FeedRepo")),
        "flat symbols must keep the container name: {flat:?}"
    );
    assert!(flat.iter().all(|s| s.location.uri == uri), "{flat:?}");

    // Advertise hierarchical support: the same document now returns the nested tree.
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
    let nested = engine.handle_document_symbol(params()).unwrap();
    let DocumentSymbolResponse::Nested(nested) = nested else {
        panic!("expected nested DocumentSymbol with hierarchical support: {nested:?}");
    };
    let repo = nested.iter().find(|s| s.name == "FeedRepo").expect("FeedRepo");
    assert!(
        repo.children
            .as_ref()
            .is_some_and(|c| c.iter().any(|s| s.name == "fetchFeed")),
        "hierarchical response must nest fetchFeed under FeedRepo: {repo:?}"
    );
}

/// #383: resolving a request against a file the client never opened must not leave a text
/// overlay behind, or the watched-file handler would ignore every later change.
#[test]
fn e2e_unopened_file_request_does_not_block_watched_changes() {
    let (tmp, mut engine) = setup_e2e_workspace();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let path = root.join("feature/feed/src/main/kotlin/com/app/feed/Watched.kt");
    let old = "package com.app.feed\nclass Watched { val first = 1 }\n";
    std::fs::write(&path, old).unwrap();
    let uri = path_to_uri(&path).unwrap();

    // A request for a file that was not indexed at startup materializes it on demand.
    engine.handle_definition(GotoDefinitionParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: Position::new(1, 6),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    });
    let fid = engine.index.file_id_for_path(&path).expect("indexed on demand");
    assert_eq!(engine.index.file_text(fid).unwrap().as_ref(), old);
    assert!(
        !engine.index.text_overlays.contains_key(&fid),
        "a document the client never opened must not keep a text overlay"
    );

    let new = "package com.app.feed\nclass Watched { val second = 2 }\n";
    std::fs::write(&path, new).unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri,
            typ: FileChangeType::CHANGED,
        }],
    });

    let fid = engine.index.file_id_for_path(&path).unwrap();
    assert_eq!(
        engine.index.file_text(fid).unwrap().as_ref(),
        new,
        "a watched CHANGED event must re-index the file"
    );
}

/// #487: a `$/cancelRequest` queued behind a burst of read requests must be honoured before
/// any of them runs, and pending `didChange` notifications must be applied (coalesced to the
/// last content) before the queries behind them.
#[test]
fn queued_requests_are_cancelled_before_dispatch_and_edits_apply_first() {
    let (_tmp, mut engine) = setup_e2e_workspace();
    let (server, client) = Connection::memory();
    let scratch: Uri = "untitled:Queued.kt".parse().unwrap();

    // Queue everything before the loop starts so the batch is deterministic.
    client
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didOpen".to_string(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: scratch.clone(),
                    language_id: "kotlin".to_string(),
                    version: 1,
                    text: "package p\nfun f() { val alpha = 1; alpha }\n".to_string(),
                },
            },
        )))
        .unwrap();

    // Ten read requests. The first nine carry invalid params, so dispatching one would
    // answer InvalidParams (-32602); getting RequestCanceled (-32800) instead proves the
    // handler never ran.
    for id in 1..=10 {
        let params = if id <= 9 {
            serde_json::json!({ "query": id })
        } else {
            serde_json::json!({ "query": "FeedScreen" })
        };
        client
            .sender
            .send(Message::Request(Request::new(
                RequestId::from(id),
                "workspace/symbol".to_string(),
                params,
            )))
            .unwrap();
    }
    for id in 1..=9 {
        client
            .sender
            .send(Message::Notification(Notification::new(
                "$/cancelRequest".to_string(),
                CancelParams {
                    id: NumberOrString::Number(id),
                },
            )))
            .unwrap();
    }

    let v2 = "package p\nfun f() { val alpha = 1; alpha }\n";
    let v3 = "package p\nfun f() { val beta = 2; be }\n";
    for (version, text) in [(2, v2), (3, v3)] {
        client
            .sender
            .send(Message::Notification(Notification::new(
                "textDocument/didChange".to_string(),
                DidChangeTextDocumentParams {
                    text_document: VersionedTextDocumentIdentifier {
                        uri: scratch.clone(),
                        version,
                    },
                    content_changes: vec![TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: text.to_string(),
                    }],
                },
            )))
            .unwrap();
    }
    let cursor_col = v3.lines().nth(1).unwrap().find("be }").unwrap() as u32 + 2;
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(100),
            "textDocument/completion".to_string(),
            CompletionParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: scratch },
                    position: Position::new(1, cursor_col),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            },
        )))
        .unwrap();

    let handle = std::thread::spawn(move || main_loop(&server, &mut engine));

    let mut responses = std::collections::HashMap::new();
    while responses.len() < 11 {
        match client.receiver.recv().unwrap() {
            Message::Response(resp) => {
                responses.insert(resp.id.clone(), resp);
            }
            other => panic!("unexpected message from the server: {other:?}"),
        }
    }

    for id in 1..=9 {
        let resp = responses
            .get(&RequestId::from(id))
            .unwrap_or_else(|| panic!("missing response for cancelled request {id}"));
        let err = resp
            .response_result
            .as_ref()
            .expect_err("a cancelled request must not return a result");
        assert_eq!(
            err.code, -32800,
            "request {id} must be RequestCanceled, got {err:?}"
        );
    }
    let survivor = responses.get(&RequestId::from(10)).expect("tenth response");
    let survivor_value = survivor.response_result.as_ref().expect("tenth must run");
    assert!(
        survivor_value.to_string().contains("FeedScreen"),
        "the surviving request must return its real result: {survivor_value}"
    );

    let completion = responses.get(&RequestId::from(100)).expect("completion response");
    let completion: CompletionResponse =
        serde_json::from_value(completion.response_result.as_ref().unwrap().clone()).unwrap();
    let CompletionResponse::List(list) = completion else {
        panic!("expected a completion list");
    };
    assert!(
        list.items.iter().any(|i| i.label == "beta"),
        "completion must see the last didChange content: {:?}",
        list.items.iter().map(|i| &i.label).collect::<Vec<_>>()
    );
    assert!(
        !list.items.iter().any(|i| i.label == "alpha"),
        "the superseded didChange content must not win"
    );

    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(200),
            "shutdown".to_string(),
            (),
        )))
        .unwrap();
    loop {
        if let Message::Response(resp) = client.receiver.recv().unwrap() {
            if resp.id == RequestId::from(200) {
                break;
            }
        }
    }
    client
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_string(),
            (),
        )))
        .unwrap();
    drop(client);
    handle.join().unwrap().expect("clean shutdown");
}

/// #524: a request must resolve against the document state it was sent with. A `didChange`
/// queued behind it in the same drained batch may never be hoisted ahead of it.
#[test]
fn request_before_later_did_change_sees_the_older_text() {
    let (_tmp, mut engine) = setup_e2e_workspace();
    let (server, client) = Connection::memory();
    let uri: Uri = "untitled:Ordering.kt".parse().unwrap();
    let v1 = "package p\nfun f() {\n    val alpha = 1\n    alpha\n}\n";
    let v2 = "package p\n// shifted\nfun f() {\n    val alpha = 1\n    alpha\n}\n";

    client
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didOpen".to_string(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "kotlin".to_string(),
                    version: 1,
                    text: v1.to_string(),
                },
            },
        )))
        .unwrap();
    // The request is queued BEFORE the edit that shifts every line by one.
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(1),
            "textDocument/definition".to_string(),
            GotoDefinitionParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(3, 5),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        )))
        .unwrap();
    client
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didChange".to_string(),
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: 2,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: v2.to_string(),
                }],
            },
        )))
        .unwrap();

    let handle = std::thread::spawn(move || main_loop(&server, &mut engine));

    let response = loop {
        if let Message::Response(resp) = client.receiver.recv().unwrap() {
            if resp.id == RequestId::from(1) {
                break resp;
            }
        }
    };
    let def: GotoDefinitionResponse =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    let GotoDefinitionResponse::Scalar(loc) = def else {
        panic!("expected a single definition, got {def:?}");
    };
    assert_eq!(loc.uri, uri);
    assert_eq!(
        loc.range.start.line, 2,
        "the request must resolve against v1, where alpha is declared on line 2"
    );

    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(200),
            "shutdown".to_string(),
            (),
        )))
        .unwrap();
    loop {
        if let Message::Response(resp) = client.receiver.recv().unwrap() {
            if resp.id == RequestId::from(200) {
                break;
            }
        }
    }
    client
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_string(),
            (),
        )))
        .unwrap();
    drop(client);
    handle.join().unwrap().expect("clean shutdown");
}

/// #490: watched build-script / version-catalog changes reload the workspace model in place.
/// A new `libs.*` accessor and a newly included module's symbol resolve without a restart.
#[test]
fn watched_build_and_catalog_changes_reload_the_workspace_model() {
    let (tmp, mut engine) = setup_e2e_workspace();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let uri = |p: &std::path::Path| path_to_uri(p).unwrap();

    let toml_path = root.join("gradle/libs.versions.toml");
    std::fs::create_dir_all(toml_path.parent().unwrap()).unwrap();
    std::fs::write(
        &toml_path,
        "[libraries]\nnewlib = \"com.example:newlib:1.0\"\n",
    )
    .unwrap();

    let settings_path = root.join("settings.gradle.kts");
    std::fs::write(
        &settings_path,
        "include(\":core:model\", \":feature:feed\", \":feature:new\")\n",
    )
    .unwrap();

    let new_dir = root.join("feature/new/src/main/kotlin/com/app/new");
    std::fs::create_dir_all(&new_dir).unwrap();
    std::fs::write(
        root.join("feature/new/build.gradle.kts"),
        "android { namespace = \"com.app.new\" }\n",
    )
    .unwrap();
    let new_src = new_dir.join("NewThing.kt");
    let new_src_text = "package com.app.new\n\nclass NewThing\n\nval use: NewThing? = null\n";
    std::fs::write(&new_src, new_src_text).unwrap();

    // An existing build script starts using the new catalog accessor.
    let feed_build = root.join("feature/feed/build.gradle.kts");
    let feed_build_text = "android { namespace = \"com.app.feed\" }\ndependencies {\n    implementation(projects.core.model)\n    implementation(libs.newlib)\n}\n";
    std::fs::write(&feed_build, feed_build_text).unwrap();

    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![
            FileEvent {
                uri: uri(&toml_path),
                typ: FileChangeType::CHANGED,
            },
            FileEvent {
                uri: uri(&settings_path),
                typ: FileChangeType::CHANGED,
            },
            FileEvent {
                uri: uri(&feed_build),
                typ: FileChangeType::CHANGED,
            },
        ],
    });

    assert_eq!(
        engine.index.fqn_to_decls.get("libs.newlib").map(Vec::len),
        Some(1),
        "the new catalog accessor must be indexed"
    );
    assert_eq!(
        engine
            .index
            .fqn_to_decls
            .get("com.app.new.NewThing")
            .map(Vec::len),
        Some(1),
        "the new module's source must be indexed"
    );

    // `libs.newlib` in the build script resolves to the catalog entry.
    let build_line = feed_build_text
        .lines()
        .position(|l| l.contains("libs.newlib"))
        .unwrap() as u32;
    let build_col = feed_build_text
        .lines()
        .nth(build_line as usize)
        .unwrap()
        .find("newlib")
        .unwrap() as u32;
    let catalog_def = engine
        .handle_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: uri(&feed_build),
                },
                position: Position::new(build_line, build_col),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("catalog definition");
    match catalog_def {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, uri(&toml_path), "catalog accessor points at the TOML");
        }
        other => panic!("unexpected catalog definition: {other:?}"),
    }

    // The new module's symbol resolves inside its own file.
    let new_line = new_src_text
        .lines()
        .position(|l| l.contains("val use"))
        .unwrap() as u32;
    let new_col = new_src_text
        .lines()
        .nth(new_line as usize)
        .unwrap()
        .find("NewThing")
        .unwrap() as u32;
    let symbol_def = engine
        .handle_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: uri(&new_src),
                },
                position: Position::new(new_line, new_col),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .expect("new module definition");
    match symbol_def {
        GotoDefinitionResponse::Scalar(loc) => {
            assert_eq!(loc.uri, uri(&new_src));
        }
        other => panic!("unexpected new module definition: {other:?}"),
    }
}

/// #499: a `$/cancelRequest` for a request in the same batch must abort the handler at a
/// loop boundary and answer -32800, while an identical uncancelled request still processes
/// every declaration. The `processed` counter proves the abort was early, not that the
/// request happened to be fast.
#[test]
fn in_flight_request_aborts_on_cancel_at_loop_boundary() {
    let (_tmp, mut engine) = setup_e2e_workspace();
    let (server, client) = Connection::memory();
    let uri: Uri = "untitled:Cancel.kt".parse().unwrap();
    let decl_count = 4000usize;
    let mut text = String::from("package p\n");
    for i in 0..decl_count {
        text.push_str(&format!("class C{i}\n"));
    }

    client
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didOpen".to_string(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "kotlin".to_string(),
                    version: 1,
                    text,
                },
            },
        )))
        .unwrap();

    let params = || DocumentSymbolParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    };
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(7),
            "textDocument/documentSymbol".to_string(),
            params(),
        )))
        .unwrap();
    client
        .sender
        .send(Message::Notification(Notification::new(
            "$/cancelRequest".to_string(),
            CancelParams {
                id: NumberOrString::Number(7),
            },
        )))
        .unwrap();
    // The identical request without a cancel is the control: it must process everything.
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(8),
            "textDocument/documentSymbol".to_string(),
            params(),
        )))
        .unwrap();

    let handle = std::thread::spawn(move || main_loop(&server, &mut engine));

    let mut responses = std::collections::HashMap::new();
    while responses.len() < 2 {
        match client.receiver.recv().unwrap() {
            Message::Response(resp) => {
                responses.insert(resp.id.clone(), resp);
            }
            other => panic!("unexpected message from the server: {other:?}"),
        }
    }

    let cancelled = responses.get(&RequestId::from(7)).expect("cancelled response");
    let err = cancelled
        .response_result
        .as_ref()
        .expect_err("a cancelled request must not return a result");
    assert_eq!(err.code, -32800, "cancelled request must be RequestCanceled: {err:?}");
    let processed = err
        .data
        .as_ref()
        .and_then(|d| d.get("processed"))
        .and_then(|v| v.as_u64())
        .expect("cancelled response carries the processed counter");
    assert!(
        processed < decl_count as u64 / 10,
        "handler must abort early, processed {processed} of {decl_count} decls"
    );

    let control = responses.get(&RequestId::from(8)).expect("control response");
    let control: DocumentSymbolResponse =
        serde_json::from_value(control.response_result.as_ref().unwrap().clone()).unwrap();
    let DocumentSymbolResponse::Flat(symbols) = control else {
        panic!("expected flat symbol information");
    };
    assert_eq!(
        symbols.len(),
        decl_count,
        "the uncancelled control request must process every declaration"
    );

    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(200),
            "shutdown".to_string(),
            (),
        )))
        .unwrap();
    loop {
        if let Message::Response(resp) = client.receiver.recv().unwrap() {
            if resp.id == RequestId::from(200) {
                break;
            }
        }
    }
    client
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_string(),
            (),
        )))
        .unwrap();
    drop(client);
    handle.join().unwrap().expect("clean shutdown");
}

/// #525: a `$/cancelRequest` that arrives while a handler is already running must abort it.
///
/// A barrier request drained in the same batch is answered before the long request is
/// dispatched, so the cancel is sent strictly after the batch was drained and the
/// pre-dispatch collector can never see it: only real in-flight polling can turn it into
/// -32800. `processed < decl_count` proves the handler stopped early instead of finishing.
#[test]
fn in_flight_cancel_during_handler_aborts_it() {
    let (_tmp, mut engine) = setup_e2e_workspace();
    let (server, client) = Connection::memory();
    let uri: Uri = "untitled:InFlight.kt".parse().unwrap();
    let decl_count = 60_000usize;
    let mut text = String::from("package p\n");
    for i in 0..decl_count {
        text.push_str(&format!("class C{i}\n"));
    }

    client
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didOpen".to_string(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "kotlin".to_string(),
                    version: 1,
                    text,
                },
            },
        )))
        .unwrap();
    // Barrier answered before the long request is dispatched (they are drained together).
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(1),
            "workspace/symbol".to_string(),
            WorkspaceSymbolParams {
                query: "FeedScreen".to_string(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        )))
        .unwrap();
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(2),
            "textDocument/documentSymbol".to_string(),
            DocumentSymbolParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        )))
        .unwrap();

    let handle = std::thread::spawn(move || main_loop(&server, &mut engine));

    let recv_response = |wanted: RequestId| loop {
        match client
            .receiver
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("server must answer")
        {
            Message::Response(resp) if resp.id == wanted => break resp,
            Message::Response(_) => continue,
            other => panic!("unexpected message from the server: {other:?}"),
        }
    };

    // The barrier answer proves the long request is queued next; cancel it while it runs.
    recv_response(RequestId::from(1));
    client
        .sender
        .send(Message::Notification(Notification::new(
            "$/cancelRequest".to_string(),
            CancelParams {
                id: NumberOrString::Number(2),
            },
        )))
        .unwrap();

    let cancelled = recv_response(RequestId::from(2));
    let err = cancelled
        .response_result
        .as_ref()
        .expect_err("a cancelled in-flight request must not return a result");
    assert_eq!(err.code, -32800, "in-flight cancel must be RequestCanceled: {err:?}");
    let processed = err
        .data
        .as_ref()
        .and_then(|d| d.get("processed"))
        .and_then(|v| v.as_u64())
        .expect("cancelled response carries the processed counter");
    assert!(
        processed < decl_count as u64,
        "handler must abort before processing every declaration (processed {processed} of {decl_count})"
    );

    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(200),
            "shutdown".to_string(),
            (),
        )))
        .unwrap();
    recv_response(RequestId::from(200));
    client
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_string(),
            (),
        )))
        .unwrap();
    drop(client);
    handle.join().unwrap().expect("clean shutdown");
}

/// #525: messages an in-flight token peeks at are replayed in arrival order and never
/// dropped. While the long documentSymbol runs, a `didChange` is sent between two requests;
/// the first must still see the old text and the second the new one, and both must answer.
#[test]
fn in_flight_polling_replays_messages_in_order_without_loss() {
    let (_tmp, mut engine) = setup_e2e_workspace();
    let (server, client) = Connection::memory();
    let big: Uri = "untitled:PollingBig.kt".parse().unwrap();
    let small: Uri = "untitled:PollingSmall.kt".parse().unwrap();
    let decl_count = 60_000usize;
    let mut text = String::from("package p\n");
    for i in 0..decl_count {
        text.push_str(&format!("class C{i}\n"));
    }
    let open = |uri: &Uri, text: &str| {
        Message::Notification(Notification::new(
            "textDocument/didOpen".to_string(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "kotlin".to_string(),
                    version: 1,
                    text: text.to_string(),
                },
            },
        ))
    };
    let symbols = |id: i32, uri: &Uri| {
        Message::Request(Request::new(
            RequestId::from(id),
            "textDocument/documentSymbol".to_string(),
            DocumentSymbolParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        ))
    };

    client.sender.send(open(&big, &text)).unwrap();
    client
        .sender
        .send(open(&small, "package p\nclass Before\n"))
        .unwrap();
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(1),
            "workspace/symbol".to_string(),
            WorkspaceSymbolParams {
                query: "FeedScreen".to_string(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        )))
        .unwrap();
    client.sender.send(symbols(2, &big)).unwrap();

    let handle = std::thread::spawn(move || main_loop(&server, &mut engine));

    let recv_response = |wanted: RequestId| loop {
        match client
            .receiver
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("server must answer")
        {
            Message::Response(resp) if resp.id == wanted => break resp,
            Message::Response(_) => continue,
            other => panic!("unexpected message from the server: {other:?}"),
        }
    };

    recv_response(RequestId::from(1));
    // Sent while id 2 runs, in this exact order.
    client
        .sender
        .send(symbols(3, &small))
        .unwrap();
    client
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didChange".to_string(),
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: small.clone(),
                    version: 2,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "package p\nclass After\n".to_string(),
                }],
            },
        )))
        .unwrap();
    client.sender.send(symbols(4, &small)).unwrap();
    client
        .sender
        .send(Message::Notification(Notification::new(
            "$/cancelRequest".to_string(),
            CancelParams {
                id: NumberOrString::Number(2),
            },
        )))
        .unwrap();

    let aborted = recv_response(RequestId::from(2));
    let err = aborted
        .response_result
        .as_ref()
        .expect_err("the long request must be aborted");
    assert_eq!(err.code, -32800, "long request must be RequestCanceled: {err:?}");

    let first: DocumentSymbolResponse = serde_json::from_value(
        recv_response(RequestId::from(3))
            .response_result
            .expect("request sent before didChange must answer"),
    )
    .unwrap();
    let DocumentSymbolResponse::Flat(first) = first else {
        panic!("expected flat symbol information");
    };
    assert_eq!(
        first.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        vec!["Before"],
        "a request sent before the didChange must see the older text"
    );

    let second: DocumentSymbolResponse = serde_json::from_value(
        recv_response(RequestId::from(4))
            .response_result
            .expect("request sent after didChange must answer"),
    )
    .unwrap();
    let DocumentSymbolResponse::Flat(second) = second else {
        panic!("expected flat symbol information");
    };
    assert_eq!(
        second.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        vec!["After"],
        "a request sent after the didChange must see the newer text"
    );

    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(200),
            "shutdown".to_string(),
            (),
        )))
        .unwrap();
    recv_response(RequestId::from(200));
    client
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_string(),
            (),
        )))
        .unwrap();
    drop(client);
    handle.join().unwrap().expect("clean shutdown");
}

/// UTF-16 `Position` of the `nth` occurrence of `needle` in `text`.
fn position_of(text: &str, needle: &str, nth: usize) -> Position {
    let mut from = 0;
    let mut seen = 0;
    loop {
        let at = text[from..].find(needle).expect("needle not found") + from;
        if seen == nth {
            let before = &text[..at];
            let line = before.matches('\n').count() as u32;
            let line_start = before.rfind('\n').map(|p| p + 1).unwrap_or(0);
            let character = before[line_start..].encode_utf16().count() as u32;
            return Position::new(line, character);
        }
        seen += 1;
        from = at + needle.len();
    }
}

fn document_highlights_at(
    engine: &mut LspEngine,
    uri: &Uri,
    position: Position,
) -> Vec<DocumentHighlight> {
    engine.handle_document_highlight(DocumentHighlightParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position,
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    })
}

/// #506: documentHighlight returns the declaration and every same-file use of a local, a
/// property and a function with LSP kinds, never a same-named symbol from another scope.
#[test]
fn document_highlight_kinds_and_scope() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
    let app = root.join("app");
    std::fs::create_dir_all(app.join("src/main/kotlin/com/app")).unwrap();
    std::fs::write(app.join("build.gradle.kts"), r#"android { namespace = "com.app" }"#).unwrap();

    let src = r#"package com.app

class Counter {
    var count: Int = 0

    fun increment() {
        count = count + 1
    }
}

class Other {
    var count: Int = 0
}

fun main() {
    val total = 0
    println("café $total")
    val nested = run {
        val total = 5
        total
    }
    val c = Counter()
    c.increment()
}
"#;
    let path = app.join("src/main/kotlin/com/app/Highlight.kt");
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

    // Property: declaration is a Write, assignment LHS a Write, RHS a Read, and the
    // same-named `Other.count` is not part of the result.
    let count = document_highlights_at(
        &mut engine,
        &uri,
        position_of(src, "count: Int", 0),
    );
    assert_eq!(count.len(), 3, "count highlights: {count:?}");
    assert_eq!(
        count
            .iter()
            .map(|h| (h.range.start.line, h.kind.unwrap()))
            .collect::<Vec<_>>(),
        vec![
            (3, DocumentHighlightKind::WRITE),
            (6, DocumentHighlightKind::WRITE),
            (6, DocumentHighlightKind::READ),
        ],
        "count kinds: {count:?}"
    );
    assert!(
        count.iter().all(|h| h.range.start.line != 11),
        "Other.count must not be highlighted: {count:?}"
    );

    // Local: declaration + read, but not the shadowing `total` in the nested scope.
    let total = document_highlights_at(
        &mut engine,
        &uri,
        position_of(src, "total = 0", 0),
    );
    assert_eq!(total.len(), 2, "total highlights: {total:?}");
    assert_eq!(total[0].kind, Some(DocumentHighlightKind::WRITE));
    assert_eq!(total[0].range.start.line, 15);
    assert_eq!(total[1].kind, Some(DocumentHighlightKind::READ));
    let dollar = position_of(src, "$total", 0);
    assert_eq!(
        total[1].range.start,
        Position::new(dollar.line, dollar.character + 1),
        "non-ASCII prefix must still map to the right UTF-16 column"
    );

    // Function: declaration Write + call Read.
    let increment = document_highlights_at(&mut engine, &uri, position_of(src, "increment", 1));
    assert_eq!(increment.len(), 2, "increment highlights: {increment:?}");
    assert_eq!(increment[0].kind, Some(DocumentHighlightKind::WRITE));
    assert_eq!(increment[0].range.start.line, 5);
    assert_eq!(increment[1].kind, Some(DocumentHighlightKind::READ));
    assert_eq!(increment[1].range.start.line, 22);

    // Cursor not on a resolvable symbol: an empty array, never an error.
    assert!(document_highlights_at(&mut engine, &uri, Position::new(0, 0)).is_empty());
}

/// #507: opt-in Tree-sitter syntax diagnostics are debounced, sourced from the open buffer,
/// and cleared when the buffer becomes valid or closes.
#[test]
fn opt_in_syntax_diagnostics_are_debounced_and_cleared() {
    fn recv_diagnostics(client: &Connection) -> PublishDiagnosticsParams {
        match client
            .receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("expected a publishDiagnostics notification")
        {
            Message::Notification(not) => {
                assert_eq!(not.method, "textDocument/publishDiagnostics");
                serde_json::from_value(not.params).unwrap()
            }
            other => panic!("expected publishDiagnostics, got {other:?}"),
        }
    }

    fn open(uri: &Uri, text: &str, version: i32) -> Notification {
        Notification::new(
            "textDocument/didOpen".to_string(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "kotlin".to_string(),
                    version,
                    text: text.to_string(),
                },
            },
        )
    }

    fn change(uri: &Uri, text: &str, version: i32) -> Notification {
        Notification::new(
            "textDocument/didChange".to_string(),
            DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_string(),
                }],
            },
        )
    }

    const BROKEN: &str = "package p\nfun f() {\n    val x = 1\n";
    const VALID: &str = "package p\nfun f() {\n    val x = 1\n}\n";

    let (_tmp, mut engine) = setup_e2e_workspace();
    assert!(!engine.syntax_diagnostics_enabled(), "off by default");
    engine.set_syntax_diagnostics(true);
    let (server, client) = Connection::memory();
    let uri: Uri = "untitled:Diagnostics.kt".parse().unwrap();

    client
        .sender
        .send(Message::Notification(open(&uri, BROKEN, 1)))
        .unwrap();
    let handle = std::thread::spawn(move || main_loop(&server, &mut engine));

    // Exactly one debounced notification for the burst that opened the broken buffer.
    let broken = recv_diagnostics(&client);
    assert_eq!(broken.uri, uri);
    assert!(!broken.diagnostics.is_empty(), "unbalanced brace must squiggle");
    for diagnostic in &broken.diagnostics {
        assert_eq!(diagnostic.source.as_deref(), Some("knav"));
        assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::ERROR));
    }
    assert!(
        broken
            .diagnostics
            .iter()
            .any(|d| d.range.start.line >= 1 && d.range.end.line >= d.range.start.line),
        "diagnostic range must cover the broken function body: {:?}",
        broken.diagnostics
    );

    // Fixing the buffer clears the squiggles.
    client
        .sender
        .send(Message::Notification(change(&uri, VALID, 2)))
        .unwrap();
    assert!(
        recv_diagnostics(&client).diagnostics.is_empty(),
        "a valid buffer must clear previous diagnostics"
    );

    // Breaking it again publishes, then closing the buffer clears.
    client
        .sender
        .send(Message::Notification(change(&uri, BROKEN, 3)))
        .unwrap();
    assert!(!recv_diagnostics(&client).diagnostics.is_empty());
    client
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didClose".to_string(),
            DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            },
        )))
        .unwrap();
    assert!(
        recv_diagnostics(&client).diagnostics.is_empty(),
        "didClose must clear diagnostics"
    );

    // A valid buffer that was never broken publishes nothing at all.
    client
        .sender
        .send(Message::Notification(open(&uri, VALID, 4)))
        .unwrap();
    assert!(
        client
            .receiver
            .recv_timeout(std::time::Duration::from_millis(500))
            .is_err(),
        "a valid buffer must not publish a diagnostics notification"
    );

    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(200),
            "shutdown".to_string(),
            (),
        )))
        .unwrap();
    loop {
        if let Message::Response(resp) = client.receiver.recv().unwrap() {
            if resp.id == RequestId::from(200) {
                break;
            }
        }
    }
    client
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_string(),
            (),
        )))
        .unwrap();
    drop(client);
    handle.join().unwrap().expect("clean shutdown");
}

/// #528: continuous unrelated traffic must not keep restarting the diagnostics debounce,
/// otherwise a pending publish is starved for as long as the client keeps talking.
#[test]
fn unrelated_traffic_does_not_starve_syntax_diagnostics() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn recv_diagnostics(
        client: &Connection,
        timeout: std::time::Duration,
    ) -> Option<PublishDiagnosticsParams> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.checked_duration_since(std::time::Instant::now())?;
            match client.receiver.recv_timeout(remaining) {
                Ok(Message::Notification(not))
                    if not.method == "textDocument/publishDiagnostics" =>
                {
                    return Some(serde_json::from_value(not.params).unwrap());
                }
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    }

    const BROKEN: &str = "package p\nfun f() {\n    val x = 1\n";

    let (_tmp, mut engine) = setup_e2e_workspace();
    engine.set_syntax_diagnostics(true);
    let (server, client) = Connection::memory();
    let uri: Uri = "untitled:Starved.kt".parse().unwrap();
    client
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didOpen".to_string(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "kotlin".to_string(),
                    version: 1,
                    text: BROKEN.to_string(),
                },
            },
        )))
        .unwrap();
    let handle = std::thread::spawn(move || main_loop(&server, &mut engine));

    // Keep the client talking for far longer than the debounce window. None of this traffic
    // touches the document, so it must not postpone the pending publish.
    let stop = Arc::new(AtomicBool::new(false));
    let traffic_sender = client.sender.clone();
    let traffic_stop = Arc::clone(&stop);
    let traffic = std::thread::spawn(move || {
        let mut id = 0;
        while !traffic_stop.load(Ordering::Relaxed) {
            traffic_sender
                .send(Message::Notification(Notification::new(
                    "$/cancelRequest".to_string(),
                    CancelParams {
                        id: NumberOrString::Number(id),
                    },
                )))
                .unwrap();
            id += 1;
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });

    let diagnostics = recv_diagnostics(&client, std::time::Duration::from_secs(2));
    stop.store(true, Ordering::Relaxed);
    traffic.join().unwrap();

    let diagnostics = diagnostics.expect("#528: unrelated traffic starved the debounced publish");
    assert_eq!(diagnostics.uri, uri);
    assert!(
        !diagnostics.diagnostics.is_empty(),
        "unbalanced brace must squiggle"
    );

    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(200),
            "shutdown".to_string(),
            (),
        )))
        .unwrap();
    loop {
        if let Message::Response(resp) = client.receiver.recv().unwrap() {
            if resp.id == RequestId::from(200) {
                break;
            }
        }
    }
    client
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_string(),
            (),
        )))
        .unwrap();
    drop(client);
    handle.join().unwrap().expect("clean shutdown");
}

/// #526: a DELETED watched event may name a parent directory (`rm -rf app`, a branch switch)
/// rather than a resource file. Removing the resources below it must also refresh Android
/// synthesis, otherwise the synthesized surface (here a ViewBinding class) keeps resolving
/// until an unrelated resource edit happens to refresh it.
#[test]
fn deleted_parent_tree_refreshes_android_synthesis() {
    let (tmp, mut engine) = setup_e2e_workspace();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let feed = root.join("feature/feed");
    let screen_path = feed.join("src/main/kotlin/com/app/feed/FeedScreen.kt");

    // Enable ViewBinding and let the model reload pick it up.
    let build = feed.join("build.gradle.kts");
    std::fs::write(
        &build,
        "android { namespace = \"com.app.feed\"; viewBinding = true }\n",
    )
    .unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: path_to_uri(&build).unwrap(),
            typ: FileChangeType::CHANGED,
        }],
    });

    // A layout below the tree becomes a synthesized `WidgetBinding` when its CREATED event is
    // synced (the same synthesis a restart would build).
    let layout = feed.join("src/main/res/layout/widget.xml");
    std::fs::create_dir_all(layout.parent().unwrap()).unwrap();
    std::fs::write(
        &layout,
        r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android">
    <TextView android:id="@+id/title" />
</LinearLayout>"#,
    )
    .unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: path_to_uri(&layout).unwrap(),
            typ: FileChangeType::CREATED,
        }],
    });

    // Keep the referencing file open: the DELETED event names its parent tree, but an open
    // buffer survives the on-disk deletion and must still be resolved against.
    let text = format!(
        "{}\nval widget = com.app.feed.databinding.WidgetBinding\n",
        std::fs::read_to_string(&screen_path).unwrap()
    );
    let screen_uri = path_to_uri(&screen_path).unwrap();
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: screen_uri,
            language_id: "kotlin".to_string(),
            version: 1,
            text: text.clone(),
        },
    });
    let (line, col) = text
        .lines()
        .enumerate()
        .find_map(|(i, l)| l.find("WidgetBinding").map(|c| (i as u32, c as u32)))
        .expect("the binding reference line");
    let fid = engine.index.file_id_for_path(&screen_path).unwrap();
    assert!(
        resolve_at(&engine.index, fid, line, col).is_some(),
        "the synthesized WidgetBinding must resolve before the tree is deleted"
    );

    std::fs::remove_dir_all(&feed).unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: path_to_uri(&feed).unwrap(),
            typ: FileChangeType::DELETED,
        }],
    });

    assert!(
        resolve_at(&engine.index, fid, line, col).is_none(),
        "the synthesized WidgetBinding must stop resolving once the deleted tree removed its layout"
    );
}

/// #549: a deleted `res/navigation` tree must drop the SafeArgs classes synthesized from it.
/// The graph declares no `@+id`/`@` attributes, so its destinations live only in
/// `android_res.navigation`.
#[test]
fn deleted_navigation_tree_drops_synthesized_safeargs() {
    let (tmp, mut engine) = setup_e2e_workspace();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let feed = root.join("feature/feed");
    let nav = feed.join("src/main/res/navigation");
    std::fs::create_dir_all(&nav).unwrap();
    let graph = nav.join("nav_graph.xml");
    std::fs::write(
        &graph,
        r#"<navigation xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:app="http://schemas.android.com/apk/res-auto">
  <fragment android:name="com.app.feed.HomeFragment">
    <argument android:name="itemId" app:argType="string" />
  </fragment>
</navigation>"#,
    )
    .unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: path_to_uri(&graph).unwrap(),
            typ: FileChangeType::CREATED,
        }],
    });

    let screen_path = feed.join("src/main/kotlin/com/app/feed/FeedScreen.kt");
    let text = format!(
        "{}\nval args: com.app.feed.HomeFragmentArgs? = null\n",
        std::fs::read_to_string(&screen_path).unwrap()
    );
    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: path_to_uri(&screen_path).unwrap(),
            language_id: "kotlin".to_string(),
            version: 1,
            text: text.clone(),
        },
    });
    let (line, col) = text
        .lines()
        .enumerate()
        .find_map(|(i, l)| l.find("HomeFragmentArgs").map(|c| (i as u32, c as u32)))
        .expect("the SafeArgs reference line");
    let fid = engine.index.file_id_for_path(&screen_path).unwrap();
    assert!(
        resolve_at(&engine.index, fid, line, col).is_some(),
        "the synthesized HomeFragmentArgs must resolve before the tree is deleted"
    );

    std::fs::remove_dir_all(&nav).unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: path_to_uri(&nav).unwrap(),
            typ: FileChangeType::DELETED,
        }],
    });

    assert!(
        resolve_at(&engine.index, fid, line, col).is_none(),
        "the synthesized HomeFragmentArgs must stop resolving once its navigation tree is deleted"
    );
}

/// #527: `textDocument/rename` must observe a `$/cancelRequest` that arrives while the
/// handler runs and answer -32800 instead of converting every planned edit. The processed
/// counter proves the edit-conversion loop aborted early.
#[test]
fn in_flight_cancel_aborts_rename() {
    let (_tmp, mut engine) = setup_e2e_workspace();
    let (server, client) = Connection::memory();
    let uri: Uri = "untitled:RenameCancel.kt".parse().unwrap();
    let ref_count = 30_000usize;
    let mut text = String::from("package p\nclass Target\n");
    for i in 0..ref_count {
        text.push_str(&format!("fun f{i}() = Target()\n"));
    }
    client
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didOpen".to_string(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "kotlin".to_string(),
                    version: 1,
                    text,
                },
            },
        )))
        .unwrap();
    // Barrier answered before the rename is dispatched (both are drained together).
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(1),
            "workspace/symbol".to_string(),
            WorkspaceSymbolParams {
                query: "FeedScreen".to_string(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        )))
        .unwrap();
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(2),
            "textDocument/rename".to_string(),
            RenameParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(1, 6),
                },
                new_name: "Renamed".to_string(),
                work_done_progress_params: Default::default(),
            },
        )))
        .unwrap();

    let handle = std::thread::spawn(move || main_loop(&server, &mut engine));
    let recv_response = |wanted: RequestId| loop {
        match client
            .receiver
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("server must answer")
        {
            Message::Response(resp) if resp.id == wanted => break resp,
            Message::Response(_) => continue,
            other => panic!("unexpected message from the server: {other:?}"),
        }
    };

    recv_response(RequestId::from(1));
    // Let the rename start before cancelling: this exercises the in-flight poll, not
    // the pre-dispatch collector.
    std::thread::sleep(std::time::Duration::from_millis(20));
    client
        .sender
        .send(Message::Notification(Notification::new(
            "$/cancelRequest".to_string(),
            CancelParams {
                id: NumberOrString::Number(2),
            },
        )))
        .unwrap();

    let cancelled = recv_response(RequestId::from(2));
    let err = cancelled
        .response_result
        .as_ref()
        .expect_err("a cancelled rename must not return a WorkspaceEdit");
    assert_eq!(err.code, -32800, "rename cancel must be RequestCanceled: {err:?}");
    let processed = err
        .data
        .as_ref()
        .and_then(|d| d.get("processed"))
        .and_then(|v| v.as_u64())
        .expect("cancelled response carries the processed counter");
    assert!(
        processed >= 2,
        "rename must have started before observing the cancel (processed {processed})"
    );
    assert!(
        processed < ref_count as u64,
        "rename must stop before converting every edit (processed {processed} of {ref_count} refs)"
    );

    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(200),
            "shutdown".to_string(),
            (),
        )))
        .unwrap();
    recv_response(RequestId::from(200));
    client
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_string(),
            (),
        )))
        .unwrap();
    drop(client);
    handle.join().unwrap().expect("clean shutdown");
}

/// #527: the deferred `codeAction/resolve` Safe Delete search must observe an in-flight
/// cancellation too, and answer -32800.
#[test]
fn in_flight_cancel_aborts_code_action_resolve() {
    let (_tmp, mut engine) = setup_e2e_workspace();
    let (server, client) = Connection::memory();
    let uri: Uri = "untitled:ResolveCancel.kt".parse().unwrap();
    let ref_count = 40_000usize;
    let mut text = String::from("package p\nfun target(): Int = 1\n");
    for i in 0..ref_count {
        text.push_str(&format!("fun c{i}() = target()\n"));
    }
    client
        .sender
        .send(Message::Notification(Notification::new(
            "textDocument/didOpen".to_string(),
            DidOpenTextDocumentParams {
                text_document: TextDocumentItem {
                    uri: uri.clone(),
                    language_id: "kotlin".to_string(),
                    version: 1,
                    text,
                },
            },
        )))
        .unwrap();
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(1),
            "workspace/symbol".to_string(),
            WorkspaceSymbolParams {
                query: "FeedScreen".to_string(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        )))
        .unwrap();
    let action = CodeAction {
        title: "Safe Delete 'target'".to_string(),
        kind: Some(CodeActionKind::REFACTOR),
        data: Some(serde_json::json!({
            "uri": uri,
            "line": 1,
            "character": 4,
            "kind": "safeDelete",
        })),
        ..Default::default()
    };
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(2),
            "codeAction/resolve".to_string(),
            action,
        )))
        .unwrap();

    let handle = std::thread::spawn(move || main_loop(&server, &mut engine));
    let recv_response = |wanted: RequestId| loop {
        match client
            .receiver
            .recv_timeout(std::time::Duration::from_secs(120))
            .expect("server must answer")
        {
            Message::Response(resp) if resp.id == wanted => break resp,
            Message::Response(_) => continue,
            other => panic!("unexpected message from the server: {other:?}"),
        }
    };

    recv_response(RequestId::from(1));
    // Let the resolve start before cancelling (in-flight poll, not pre-dispatch).
    std::thread::sleep(std::time::Duration::from_millis(20));
    client
        .sender
        .send(Message::Notification(Notification::new(
            "$/cancelRequest".to_string(),
            CancelParams {
                id: NumberOrString::Number(2),
            },
        )))
        .unwrap();

    let cancelled = recv_response(RequestId::from(2));
    let err = cancelled
        .response_result
        .as_ref()
        .expect_err("a cancelled resolve must not return a CodeAction edit");
    assert_eq!(err.code, -32800, "resolve cancel must be RequestCanceled: {err:?}");
    let processed = err
        .data
        .as_ref()
        .and_then(|d| d.get("processed"))
        .and_then(|v| v.as_u64())
        .expect("cancelled response carries the processed counter");
    assert!(
        processed >= 2,
        "resolve must have started before observing the cancel (processed {processed})"
    );
    assert!(
        processed < ref_count as u64,
        "resolve must stop early (processed {processed} of {ref_count} refs)"
    );

    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(200),
            "shutdown".to_string(),
            (),
        )))
        .unwrap();
    recv_response(RequestId::from(200));
    client
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_string(),
            (),
        )))
        .unwrap();
    drop(client);
    handle.join().unwrap().expect("clean shutdown");
}
