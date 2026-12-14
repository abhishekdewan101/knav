# Changelog

## 0.1.0

- Initial public release of the `knav` VS Code extension.
- Full LSP 3.17 support for Kotlin, Java, Jetpack Compose, and Android projects (go-to-definition, references, safe rename, completion, hover, inlay hints, signature help, code actions, call/type hierarchy, and semantic tokens).
- Multi-root workspace support (one isolated `knav` server per workspace folder).
- Guided first-run setup when the `knav` binary is missing: one-click prebuilt binary download from GitHub Releases (with SHA-256 verification), `cargo install knav` walkthrough, or custom binary picker.
- Expanded binary discovery across `PATH`, extension-managed storage, `~/.cargo/bin`, `~/.local/bin`, and `/opt/homebrew/bin`.
