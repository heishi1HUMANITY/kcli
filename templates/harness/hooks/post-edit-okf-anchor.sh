#!/usr/bin/env bash
# Post-Edit hook for OKF knowledge files (`<okf_bundle>/**/*.md`):
# Auto-discovers newly cited refs and populates missing anchor hashes without
# overwriting existing [STALE] warnings (`kb anchor --discover`), then syncs `index.md`.
# Never blocks agent edits (always exits 0).
set -u

TARGET="${1:-}"
if [ -z "$TARGET" ] && [ ! -t 0 ]; then
  INPUT="$(cat)"
  if [ -n "$INPUT" ]; then
    if command -v jq >/dev/null 2>&1; then
      TARGET="$(printf '%s' "$INPUT" | jq -r '[.tool_input.file_path, .tool_input.path, .file_path] | map(select(type == "string" and length > 0)) | .[0] // empty' 2>/dev/null || true)"
    elif command -v python3 >/dev/null 2>&1; then
      TARGET="$(printf '%s' "$INPUT" | python3 -c 'import json, sys
try:
    data = json.load(sys.stdin)
except Exception:
    sys.exit(0)
ti = data.get("tool_input") if isinstance(data, dict) else None
cands = [
    ti.get("file_path") if isinstance(ti, dict) else None,
    ti.get("path") if isinstance(ti, dict) else None,
    data.get("file_path") if isinstance(data, dict) else None,
]
for cand in cands:
    if isinstance(cand, str) and cand:
        print(cand, end="")
        break
' 2>/dev/null || true)"
    fi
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

case "$TARGET" in
  /*) ABS_TARGET="$TARGET" ;;
  *) ABS_TARGET="$PWD/$TARGET" ;;
esac
TARGET_DIR="$(dirname -- "$ABS_TARGET")"
if [ -d "$TARGET_DIR" ]; then
  CANON_DIR="$(cd -- "$TARGET_DIR" 2>/dev/null && pwd -P || true)"
  if [ -n "$CANON_DIR" ]; then
    TARGET_DIR="$CANON_DIR"
    ABS_TARGET="$TARGET_DIR/$BASE"
  fi
fi

EXISTING_DIR="$TARGET_DIR"
while [ -n "$EXISTING_DIR" ] && [ "$EXISTING_DIR" != "/" ] && [ ! -d "$EXISTING_DIR" ]; do
  EXISTING_DIR="$(dirname -- "$EXISTING_DIR")"
done

REPO_ROOT=""
if [ -d "$EXISTING_DIR" ]; then
  REPO_ROOT="$(git -C "$EXISTING_DIR" rev-parse --show-toplevel 2>/dev/null || true)"
fi
if [ -z "$REPO_ROOT" ]; then
  REPO_ROOT="$(git rev-parse --show-toplevel 2>/dev/null || true)"
fi
if [ -z "$REPO_ROOT" ] && [ -n "${CLAUDE_PROJECT_DIR:-}" ]; then
  REPO_ROOT="$CLAUDE_PROJECT_DIR"
fi
if [ -z "$REPO_ROOT" ]; then
  REPO_ROOT="$EXISTING_DIR"
fi
[ -z "$REPO_ROOT" ] && exit 0
if [ -d "$REPO_ROOT" ]; then
  CANON_ROOT="$(cd -- "$REPO_ROOT" 2>/dev/null && pwd -P || true)"
  [ -n "$CANON_ROOT" ] && REPO_ROOT="$CANON_ROOT"
fi

OKF_BUNDLE=""
CFG_FILE=""
if [ -f "$REPO_ROOT/kcli.toml" ]; then
  CFG_FILE="$REPO_ROOT/kcli.toml"
elif [ -f "$REPO_ROOT/.kcli/config.toml" ]; then
  CFG_FILE="$REPO_ROOT/.kcli/config.toml"
fi

if [ -n "$CFG_FILE" ]; then
  if command -v python3 >/dev/null 2>&1; then
    OKF_BUNDLE="$(python3 -c 'import sys
try:
    import tomllib
except ImportError:
    sys.exit(0)
try:
    with open(sys.argv[1], "rb") as f:
        data = tomllib.load(f)
except Exception:
    sys.exit(0)
proj = data.get("project")
if isinstance(proj, dict):
    val = proj.get("okf_bundle")
    if isinstance(val, str):
        print(val, end="")
' "$CFG_FILE" 2>/dev/null || true)"
  fi
  if [ -z "$OKF_BUNDLE" ]; then
    OKF_BUNDLE="$(awk '
      /^[[:space:]]*#/ { next }
      /^[[:space:]]*\[/ {
        sec = $0
        sub(/^[[:space:]]*\[/, "", sec)
        sub(/\].*$/, "", sec)
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", sec)
        in_proj = (sec == "project")
        next
      }
      in_proj && /^[[:space:]]*okf_bundle[[:space:]]*=/ {
        val = $0
        sub(/^[^=]*=[[:space:]]*/, "", val)
        sub(/[[:space:]]*#.*/, "", val)
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", val)
        gsub(/^["'\'']|["'\'']$/, "", val)
        print val
        exit
      }
    ' "$CFG_FILE" 2>/dev/null || true)"
  fi
fi

while :; do
  case "$OKF_BUNDLE" in
    ./*) OKF_BUNDLE="${OKF_BUNDLE#./}" ;;
    */) OKF_BUNDLE="${OKF_BUNDLE%/}" ;;
    *) break ;;
  esac
done
case "$OKF_BUNDLE" in
  ""|/*|*../*|*/..|..) OKF_BUNDLE="knowledge" ;;
esac

BUNDLE_ROOT="$REPO_ROOT/$OKF_BUNDLE"
if [ -d "$BUNDLE_ROOT" ]; then
  CANON_BUNDLE="$(cd -- "$BUNDLE_ROOT" 2>/dev/null && pwd -P || true)"
  [ -n "$CANON_BUNDLE" ] && BUNDLE_ROOT="$CANON_BUNDLE"
fi

case "$ABS_TARGET" in
  "$BUNDLE_ROOT"/*) ;;
  *) exit 0 ;;
esac

if ! command -v kcli >/dev/null 2>&1; then
  exit 0
fi

if [ -f "$ABS_TARGET" ]; then
  kcli --repo="$REPO_ROOT" kb anchor --discover -- "$ABS_TARGET" >/dev/null 2>&1 || true
fi

exit 0
