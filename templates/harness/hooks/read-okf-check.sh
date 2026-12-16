#!/usr/bin/env bash
# Read hook for OKF knowledge files (`knowledge/**/*.md`):
# Emits pinpoint staleness warnings via `kcli kb check <path> --quiet-ok` when stale,
# produces no stdout when fresh or non-OKF, and never blocks reads (always exits 0).
set -u

TARGET="${1:-}"
if [ -z "$TARGET" ] && [ ! -t 0 ]; then
  INPUT="$(cat)"
  if command -v jq >/dev/null 2>&1; then
    TARGET="$(printf '%s' "$INPUT" | jq -r '.tool_input.file_path // .tool_input.path // .file_path // empty' 2>/dev/null || true)"
  fi
fi

[ -z "$TARGET" ] && exit 0

case "$TARGET" in
  *.md) ;;
  *) exit 0 ;;
esac

BASE="$(basename "$TARGET")"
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
  kcli --repo "$(dirname "$TARGET")" kb check "$TARGET" --quiet-ok 2>/dev/null || true
else
  kcli kb check "$TARGET" --quiet-ok 2>/dev/null || true
fi

exit 0
