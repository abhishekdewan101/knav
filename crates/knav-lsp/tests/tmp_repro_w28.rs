use knav_index::BuildOptions;
use knav_lsp::{LspEngine, path_to_uri};
use lsp_types::*;
use tempfile::tempdir;

#[test]
fn late_did_change_after_did_close_resurrects_overlay() {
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
    let file = kt.join("A.kt");
    std::fs::write(&file, "package com.ex\nclass OnDisk\n").unwrap();

    let mut engine = LspEngine::open_workspace(
        root,
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        },
    )
    .unwrap();
    let uri = path_to_uri(&file).unwrap();

    engine.handle_did_open(DidOpenTextDocumentParams {
        text_document: TextDocumentItem {
            uri: uri.clone(),
            language_id: "kotlin".to_string(),
            version: 1,
            text: "package com.ex\nclass OpenBuffer\n".to_string(),
        },
    });
    let fid = engine.index.file_id_for_path(&file).unwrap();
    assert!(engine.index.text_overlays.contains_key(&fid));

    engine.handle_did_close(DidCloseTextDocumentParams {
        text_document: TextDocumentIdentifier { uri: uri.clone() },
    });
    assert!(
        !engine.index.text_overlays.contains_key(&fid),
        "didClose clears the overlay"
    );

    // A late didChange for the closed document.
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: 2,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: "package com.ex\nclass LateChange\n".to_string(),
        }],
    });

    let overlay_after = engine.index.text_overlays.contains_key(&fid)
        || engine.index.has_path_text_overlay(&file);

    // On-disk edit arrives; it must win unless the late didChange left an overlay.
    std::fs::write(&file, "package com.ex\nclass ChangedOnDisk\n").unwrap();
    engine.handle_watched_files(DidChangeWatchedFilesParams {
        changes: vec![FileEvent {
            uri: uri.clone(),
            typ: FileChangeType::CHANGED,
        }],
    });
    let served = engine
        .index
        .file_text(fid)
        .map(|t| t.into_owned())
        .unwrap_or_default();

    eprintln!(
        "overlay_after_late_change={} served_after_watched={served:?}",
        overlay_after
    );
    assert!(
        !overlay_after,
        "a didChange for a closed document must not reinstall an overlay"
    );
    assert!(
        served.contains("ChangedOnDisk"),
        "watched-file change must be visible, got {served:?}"
    );
}
