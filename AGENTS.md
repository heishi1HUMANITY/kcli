# Project agent guide (`kcli`)

Use the smallest relevant check while editing. Before handing off a change, inspect `.agent-harness/checks.json`, run `python3 .agent-harness/verify.py` from the project root, and report the checks run, outcomes, and any remaining gaps. Prefer regression tests or boundary checks for repeating defects.

## References & harness hygiene

- Guardrails & policies: [`docs/guardrails/README.md`](docs/guardrails/README.md) | Architecture & spec: [`docs/SPEC.md`](docs/SPEC.md) | Harness skills: [`.agent-harness/kit/INDEX.md`](.agent-harness/kit/INDEX.md)
- Keep `.agent-harness/` strictly to `verify.py` (unmodified), `checks.json`, and `kit/`; put guardrail rules/scripts/tests under `docs/guardrails/`, `scripts/guardrails/`, and `tests/guardrails/`. Never commit temporary plans or receipts.

## Core invariants

1. **Module boundaries & exit codes** ([`docs/guardrails/boundary-rules.json`](docs/guardrails/boundary-rules.json), [`docs/SPEC.md`](docs/SPEC.md) §2, §5.1): Respect the 11-module layering (keep `engine` free of `cli`, `config` as a leaf) and centralize `std::process::exit` in `main`/`cli` only (`0` normal/0-hits, `1` `kb check` warnings, `2` errors).
2. **Total path exclusion**: Enforce `[paths].exclude` (`globset`) across all code, git, schema, doc, and search paths so excluded/secret files are never read.
3. **Read-only target repo & DB**: Never mutate the target Git repo or target RDB (`SELECT`/metadata only); keep disposable cache in `.git/kcli/index.sqlite`.
4. **Mechanism vs. policy (`kcli kb`)**: No built-in write locks or quarantine folders (leave approval/hook policy to the harness); preserve unknown YAML frontmatter keys losslessly when updating OKF v0.3 files.
5. **WAL concurrency & offline binary**: Use SQLite WAL (`busy_timeout = 5000`) + non-blocking `flock` single-writer sync; keep zero network calls (HTTP client crates require `# guardrail-allow: <reason>`).

## Branch & review discipline

- Work on isolated branches (never push directly to `main`).
- Do not weaken checks or modify protected surfaces in [`docs/guardrails/ci-policy.json`](docs/guardrails/ci-policy.json) (`verify.py`, `checks.json`, guardrail policies/rules, skip policies, expected outputs) without explicit owner review.
