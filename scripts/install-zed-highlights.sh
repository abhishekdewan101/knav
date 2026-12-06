#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC_DIR="$ROOT_DIR/editors/zed-extension/languages/kotlin"

if [[ "$(uname)" == "Darwin" ]]; then
  ZED_EXT_DIR="$HOME/Library/Application Support/Zed/extensions/installed"
else
  ZED_EXT_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/zed/extensions/installed"
fi

KT_DIR="$ZED_EXT_DIR/kotlin/languages/kotlin"
if [[ ! -d "$KT_DIR" ]]; then
  echo "Zed Kotlin extension not found at $KT_DIR. Install the Kotlin extension in Zed first." >&2
  exit 1
fi

if [[ ! -f "$KT_DIR/highlights.scm.orig" ]]; then
  cp "$KT_DIR/highlights.scm" "$KT_DIR/highlights.scm.orig"
fi
cp "$SRC_DIR/highlights.scm" "$KT_DIR/highlights.scm"
cp "$SRC_DIR/semantic_token_rules.json" "$KT_DIR/semantic_token_rules.json"
echo "Installed upgraded Kotlin highlights.scm + semantic_token_rules.json into $KT_DIR"

GRADLE_KTS_DIR="$ZED_EXT_DIR/java/languages/gradle-kts"
if [[ -d "$GRADLE_KTS_DIR" ]]; then
  if [[ ! -f "$GRADLE_KTS_DIR/highlights.scm.orig" ]]; then
    cp "$GRADLE_KTS_DIR/highlights.scm" "$GRADLE_KTS_DIR/highlights.scm.orig"
  fi
  cp "$SRC_DIR/highlights.scm" "$GRADLE_KTS_DIR/highlights.scm"
  cp "$SRC_DIR/semantic_token_rules.json" "$GRADLE_KTS_DIR/semantic_token_rules.json"
  echo "Installed upgraded Gradle KTS highlights.scm + semantic_token_rules.json into $GRADLE_KTS_DIR"
fi

echo "Done! Restart Zed (or run 'editor: restart language server') to see upgraded Kotlin/Compose highlighting."
