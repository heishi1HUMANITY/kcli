#!/usr/bin/env bash
# Post-Edit hook for OKF knowledge files (`knowledge/**/*.md`):
# Refreshes `x-kcli-hash` anchors and synchronizes `knowledge/index.md` automatically.
# Never blocks agent edits (always exits 0).
set -u

TARGET="${1:-}"
if [ -z "$TARGET" ] && [ ! -t 0 ]; then
  INPUT="$(cat)"
  if command -v jq >/dev/null 2>&1; then
    TARGET="$(printf '%s' "$INPUT" | jq -r '[.tool_input.file_path, .tool_input.path, .file_path] | map(select(type == "string" and length > 0)) | .[0] // empty' 2>/dev/null || true)"
  fi
fi

[ -z "$TARGET" ] && exit 0

case "$TARGET" in
  *.md) ;;
  *) exit 0 ;;
esac

BASE="$(basename -- "$TARGET")"
if [ "$BASE" = "index.md" ] || [ "$BASE" = "log.md" ]; then
  exit 0
fi

case "/$TARGET" in
  *"/knowledge/"*) ;;
  *) exit 0 ;;
esac

if ! command -v kcli >/dev/null 2>&1; then
  exit 0
fi

if [ -f "$TARGET" ]; then
  REPO_DIR="$(dirname -- "$TARGET")"
  kcli --repo="$REPO_DIR" kb anchor --refresh-hashes -- "$TARGET" >/dev/null 2>&1 || true
fi

exit 0
