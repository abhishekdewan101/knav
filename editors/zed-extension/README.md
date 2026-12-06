# Upgraded Kotlin / Jetpack Compose / Android Extension for Zed

This directory contains an enhanced Tree-sitter query & semantic-token bundle for Zed's Kotlin language support, fixing 10+ highlighting gaps in upstream `zed-extensions/kotlin` (broken `@parameter`/`@float`/`@character`/`@none` captures, missing `by`/`where` keywords, unstyled PascalCase receivers like `Modifier`/`MaterialTheme`/`R`, unstyled Compose named arguments `modifier =`, and overly broad `primary_constructor`/`jump_expression` captures).

## Quick Apply (Zero Build Needed)

Because `knav` already runs via `~/.config/zed/settings.json`'s `lsp.kotlin-lsp` override, you can either:

1. **Apply the upgraded queries directly to Zed's installed `kotlin` extension** (instant, keeps upstream `extension.wasm` LSP adapter intact):
   ```bash
   ./scripts/install-zed-highlights.sh
   ```
   Then restart Zed (or run `Cmd+Shift+P` → `editor: restart language server`).

2. **Or install as a Zed Dev Extension** (if you also add `extension.wasm` / Rust adapter):
   `Cmd+Shift+P` → `zed: install dev extension` → select `editors/zed-extension`.
