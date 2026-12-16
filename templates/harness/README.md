# Agent Harness Integration Templates (`kcli`)

`kcli` separates mechanism from policy: the CLI binary has no built-in write locks, confirmation prompts, or quarantine directories. Instead, wire these lightweight templates into your AI coding agent harness (Claude Code, Antigravity, Cursor, Codex, etc.).

## Contents

- [`SKILL.md`](./SKILL.md) — Minimal system prompt / skill instructing agents to run `kcli brief` first, `kcli inspect` for multi-target deep-dives, `kcli find` only when exhaustive search is needed, and `kcli kb write`/`anchor` to capture durable OKF v0.3 knowledge.
- [`hooks/read-okf-check.sh`](./hooks/read-okf-check.sh) — Pre-read hook running `kcli kb check <path> --quiet-ok` when an agent reads OKF concepts under `[project].okf_bundle` (default `knowledge/**/*.md`, excluding `index.md` / `log.md`; supports `jq` or `python3` JSON fallback and resolves the repo root dynamically via `git rev-parse`). Always exits `0` so reads are never blocked even if `kcli` is absent or detects staleness; any `[STALE]` warnings emitted to stdout are injected into context.
- [`hooks/post-edit-okf-anchor.sh`](./hooks/post-edit-okf-anchor.sh) — Post-edit hook running `kcli kb anchor --discover <path>` after an agent edits an OKF concept, automatically anchoring newly cited references and filling unhashed anchors while preserving existing `[STALE]` warnings until explicitly verified/refreshed, and regenerating `index.md` (always exits `0`).
- [`claude-code-settings.example.json`](./claude-code-settings.example.json) — Example Claude Code `.claude/settings.json` hook configuration and optional permission notes.

## Quick Setup

1. Copy `SKILL.md` into your agent's skill/rules directory (or paste into `CLAUDE.md` / `AGENTS.md`).
2. Copy `hooks/*.sh` into `.claude/hooks/` (and ensure `chmod +x`), then adapt paths in `claude-code-settings.example.json`.
3. Configure write permissions in your harness (e.g., auto-allow `Bash(kcli *)` or require human confirmation on `Write(knowledge/**)` according to team policy).
