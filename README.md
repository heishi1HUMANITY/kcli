# kcli

**English** | [日本語](README.ja.md)

A fast, offline, single-binary CLI that helps AI coding agents orient in any codebase in one turn and maintain verified project knowledge in **Open Knowledge Format (OKF) v0.3**.

---

## Why kcli?

- **1-turn vertical briefing (`kcli brief`):** One command returns relevant OKF knowledge, entrypoints and core symbols, database tables, key/recent tickets, and auto-learned natural-language-to-identifier co-occurrence bridges.
- **Stack-agnostic analysis:** Uses Tree-sitter symbol extraction (with lexical fallback for unsupported languages), Caller-IDF reference graph ranking, and an optional declarative profile ([`kcli.toml.example`](kcli.toml.example)).
- **OKF v0.3 knowledge with pinpoint staleness checks (`kcli kb`):** Stores portable Markdown knowledge with `x-kcli-*` anchor hashes so `kb check` flags the exact paragraph when a referenced function or DB column changes.
- **Local & zero-dependency:** Written in Rust with bundled SQLite (WAL + FTS5). Zero network calls, read-only toward your repo and DB, and rebase-safe incremental sync in tens of milliseconds.
- **Harness-agnostic:** No built-in write locks or quarantine folders—leave permissions and hooks to your agent harness (see [`templates/harness/`](templates/harness/)).

---

## Quick Start

### Build from source

```bash
cargo build --release
# Binary is at ./target/release/kcli
```

Or install into your Cargo `bin` directory:

```bash
cargo install --path .
```

### Basic usage

Run inside any Git repository (works zero-config, or copy [`kcli.toml.example`](kcli.toml.example) to `kcli.toml`):

```bash
# 1. Get a 1-turn overview of a feature or term
kcli brief "checkout retry"

# 2. Deep-dive into concepts, symbols, files, DB tables, or tickets in one call
kcli inspect features/checkout src/order.rs::retry_payment orders PROJ-123

# 3. Search a specific facet or aggregate hotspots
kcli find --in tickets --agg "checkout"
kcli find --in refs "retry_payment"

# 4. Record and verify OKF v0.3 knowledge
kcli kb write features/checkout --type Feature --title "Checkout Retry" --body "..."
kcli kb check
```

---

## Commands

| Command | Purpose |
| --- | --- |
| `kcli brief <terms...>` | **Orient:** Summarize OKF knowledge, entrypoints/core code, DB schema, and key/recent history in one screen |
| `kcli inspect <targets...>` | **Deep dive:** Auto-classify and inspect OKF concepts, symbols, files, DB tables, commits, or tickets (with 1-hop call graph & blame) |
| `kcli find <terms...>` | **Search & aggregate:** Faceted search (`--in tickets\|refs\|symbols\|db\|docs\|okf`) and hotspot aggregation (`--agg`) |
| `kcli kb <subcommand>` | **Knowledge upkeep:** Create/update (`write`), anchor (`anchor`), manage aliases (`alias`), verify staleness (`check`), and share bundles (`pack` / `import`) |
| `kcli sync [--full\|--status]` | **Index management:** Inspect index health or force a full rebuild (incremental sync runs automatically on every query) |

---

## Documentation

- **Full Specification:** [`docs/SPEC.md`](docs/SPEC.md)
- **Configuration Example:** [`kcli.toml.example`](kcli.toml.example)
- **Agent Harness Templates:** [`templates/harness/README.md`](templates/harness/README.md)
- **Agent Guide & Guardrails:** [`AGENTS.md`](AGENTS.md) / [`docs/guardrails/README.md`](docs/guardrails/README.md)

---

## License

Released into the public domain under [The Unlicense](LICENSE).
