# Project agent guide (`kcli`)

Respect the project's existing contribution rules, ownership and CI requirements.
Use the smallest relevant check while editing. Before handing off a change,
inspect the commands in `.agent-harness/checks.json` and run
`python .agent-harness/verify.py` (or `python3 .agent-harness/verify.py`) from the project root in a trusted environment.

Report the checks run for this change, their actual outcomes and remaining gaps.
An empty configuration or missing tool leaves the gate incomplete. A passing command
covers only its configured scope. Check the test counts and any skips in its own output.

When a defect repeats, prefer a type, boundary check or regression test that catches
the class of failure. Preserve the original acceptance criteria. Flag changes to
expected results, skipped checks or the verification mechanism for independent review.

## Local harness skills & guardrail references

- Portable AgentHarnessKit skills and schemas: [`.agent-harness/kit/INDEX.md`](.agent-harness/kit/INDEX.md)
- Guardrails operation guide, policies, and boundary rules: [`docs/guardrails/README.md`](docs/guardrails/README.md)
- Specification and architecture reference: [`docs/SPEC.md`](docs/SPEC.md)
- Keep `.agent-harness/` confined strictly to `verify.py` (unmodified template), `checks.json`, and `kit/`; store guardrail policies, scripts, and tests under `docs/guardrails/`, `scripts/guardrails/`, and `tests/guardrails/`. Never write temporary plans or receipts inside the repository.

## Confirmed `kcli` architecture & specification guardrails

1. **11-module layering (`docs/SPEC.md` §2, `docs/guardrails/boundary-rules.json`)**:
   - Keep `engine` transport-agnostic (must not depend on `cli`) so future `serve` mode works without CLI coupling.
   - Keep `format` free of `cli`, `store`, and ingest adapters (`code_intel`, `git_ingest`, `schema_ingest`, `doc_ingest`, `cooccur`).
   - Keep `okf` and ingest adapters free of `cli`, `engine`, and `format`.
   - Keep `store` decoupled from `cli`, `engine`, `format`, `okf`, and ingest adapters; keep `config` as a pure leaf module.
2. **Exit code centralization (`docs/SPEC.md` §5.1)**:
   - Centralize `std::process::exit` in `main` / `cli` only (`0`: normal including 0 hits, `1`: `kb check` staleness/validation warnings, `2`: argument/config/runtime errors). Non-CLI modules must return `Result` / typed errors instead of exiting directly.
3. **Total path exclusion (`[paths].exclude`)**:
   - Enforce `globset` exclusions consistently across all code, git, schema, doc, and search pathways so vendor/generated/secrets files are never read.
4. **Read-only target repo & DB**:
   - Never mutate the target Git repository or target RDB (`SELECT` / metadata inspection only); keep disposable cache in `.git/kcli/index.sqlite`.
5. **Mechanism vs. policy separation (`kcli kb`)**:
   - Keep `kcli kb` free of built-in write locks or quarantine folders; leave approval/hook policies to the user's agent harness.
   - Preserve unknown YAML frontmatter keys losslessly when updating OKF v0.3 concept files.
6. **SQLite concurrency & offline binary (`docs/SPEC.md` §1, §4.1)**:
   - Use SQLite WAL mode (`busy_timeout = 5000`) and non-blocking `flock` single-writer sync so parallel readers fall back to committed WAL snapshots without `SQLITE_BUSY`.
   - Maintain zero external network calls and zero runtime dependencies in the compiled binary; adding HTTP client crates to `Cargo.toml` requires explicit owner justification (`# guardrail-allow: <reason>`).

## Phase 1 gate promotion rule (Issue #1)

When Issue #1 introduces `Cargo.toml` and `src/`, `scripts/guardrails/check_spec_invariants.py` fails closed until `.agent-harness/checks.json` and `docs/guardrails/team-policy.json` are promoted using [`docs/guardrails/rust-phase-checks.template.json`](docs/guardrails/rust-phase-checks.template.json) and [`docs/guardrails/rust-phase-policy.template.json`](docs/guardrails/rust-phase-policy.template.json), enabling `rust-fmt`, `rust-clippy`, `rust-test` (`require_executed_tests: true`, `skip_policy: "forbid"`), and `rust-boundaries`, and updating `.github/workflows/harness-gate.yml` for Rust.

## Branch & review discipline

- Implement changes on isolated branches (e.g., `feat/issue-<N>-<slug>` per [`docs/guardrails/ticket-flow.json`](docs/guardrails/ticket-flow.json)); never push directly to `main`.
- Protected surfaces in [`docs/guardrails/ci-policy.json`](docs/guardrails/ci-policy.json) (`verify.py`, `checks.json`, guardrail policies/rules, test skip policies, expected outputs) require explicit owner/independent review before weakening or relaxing any check.
