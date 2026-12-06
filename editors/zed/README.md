# Using `knav` with Zed

1. Install the `knav` release binary onto your `$PATH`:
   ```bash
   cargo install --path crates/knav-cli
   ```
2. Install the standard **Kotlin** extension in Zed (for Tree-sitter syntax highlighting).
3. Merge [`settings.json`](./settings.json) into your `~/.config/zed/settings.json`.
4. Open any multi-module Android/Kotlin repo in Zed. `knav` starts with zero JVM and zero Gradle sync wait.

### Optional Tier-1 Exact Gradle Export
`knav` works immediately without Gradle sync (Tier 0). If you want exact resolved transitive library JARs and `sources.jar` paths from Gradle, run once:
```bash
./gradlew --no-configuration-cache --init-script /path/to/knav/scripts/knav-export.init.gradle knavExportModel
```
That writes `.knav/project.json`, which `knav` loads automatically on startup.
