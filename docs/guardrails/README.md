# kcli Guardrails Operation Guide

This repository's AI development guardrails are built on [AgentHarnessKit](https://github.com/heishi1HUMANITY/AgentHarnessKit).

---

## 1. Directory Layout and `.agent-harness/` Isolation Rules

AgentHarnessKit's installer and diagnostic tools (`kit.py diagnose` / `kit.py status` / `kit.py upgrade-plan`) expect only the following three entries under `.agent-harness/`:

| Path | Role | Edit Policy |
| --- | --- | --- |
| `.agent-harness/verify.py` | Standard verification runner (writes JSON receipt to stdout and logs to stderr) | **Do not hand-edit** (keep identical to AgentHarnessKit `templates/verify.py`) |
| `.agent-harness/checks.json` | Verification gate (v2 schema) command definitions | Register approved commands only |
| `.agent-harness/kit/` | Portable skill bundle and schemas (Markdown / JSON only) | Manage via `kit.py bundle --apply` |

**Important:** Do not place project-specific policies, boundary rules, verification scripts, or tests inside `.agent-harness/` (extra files in `.agent-harness/` are flagged as `unknown_entries` / `incomplete_install`). They are stored separately at:

- `docs/guardrails/boundary-rules.json`: Rust module dependency boundary rules based on the 11-module architecture in [`docs/SPEC.md`](../SPEC.md) §2
- `docs/guardrails/team-policy.json`: Active required checks and skip-forbid policy (conforms to [`team-policy.schema.json`](../../.agent-harness/kit/schemas/team-policy.schema.json))
- `docs/guardrails/ci-policy.json`: Protected CI surface definitions (conforms to [`ci-policy.schema.json`](../../.agent-harness/kit/schemas/ci-policy.schema.json))
- `docs/guardrails/ticket-flow.json`: Declarative workflow configuration for issue-driven development (conforms to [`ticket-flow-config.schema.json`](../../.agent-harness/kit/schemas/ticket-flow-config.schema.json))
- `docs/guardrails/rust-phase-checks.template.json` / `rust-phase-policy.template.json`: Templates for promoting the gate in Issue #1 (when `Cargo.toml` is introduced)
- `scripts/guardrails/check_spec_invariants.py`: Design/structure invariant and Phase 1 gate promotion checker
- `scripts/guardrails/check_rust_boundaries.py`: Rust module dependency boundary and `std::process::exit` checker
- `tests/guardrails/test_guardrails.py`: Positive and negative fixture unit tests for the checkers above
- `.github/workflows/harness-gate.yml`: Minimal CI gate running `verify.py` on PRs and pushes to `main`

---

## 2. Routine Verification Commands

Run from the project root (never write temporary files or receipts inside the working tree under inspection):

```bash
# Run the baseline gate (save receipt outside the repository)
python3 .agent-harness/verify.py > /tmp/kcli-receipt.json

# Run with the team policy explicitly enforced
python3 .agent-harness/verify.py --policy docs/guardrails/team-policy.json > /tmp/kcli-receipt-policy.json

# Run only the guardrail unit tests
python3 -m unittest discover -s tests/guardrails -v
```

Diagnostics, status checks, and upgrade planning using an external `AgentHarnessKit` checkout (`<KIT>`):

```bash
python3 "<KIT>/tools/kit.py" diagnose .
python3 "<KIT>/tools/kit.py" status . --receipt /tmp/kcli-receipt.json
python3 "<KIT>/tools/kit.py" upgrade-plan . --plan-out /tmp/kcli-upgrade-plan.json
```

---

## 3. Phase 1 Gate Promotion Procedure (Introducing `Cargo.toml` in Issue #1)

`scripts/guardrails/check_spec_invariants.py` enforces a **fail-closed Phase 1 promotion guard**. If `Cargo.toml` exists in the repository while `.agent-harness/checks.json` is still in its pre-Rust state, `spec-invariants` fails immediately (`FAIL`, exit code `1`).

When introducing the Rust project skeleton in Issue #1, apply all of the following in the same PR / commit:

1. Apply `docs/guardrails/rust-phase-checks.template.json` to `.agent-harness/checks.json` (enabling `rust-fmt`, `rust-clippy`, `rust-test`, and `rust-boundaries`).
2. Apply `docs/guardrails/rust-phase-policy.template.json` to `docs/guardrails/team-policy.json`.
3. Add a Rust toolchain setup step to `.github/workflows/harness-gate.yml` (e.g., a SHA-pinned `dtolnay/rust-toolchain` action or equivalent).
4. If temporary allowances or `require_modules_present` adjustments are needed before all modules exist under `src/`, explicitly flag any changes to `docs/guardrails/boundary-rules.json` for independent review.

---

## 4. Protected Surfaces and Human Ownership

The following protected surfaces (`docs/guardrails/ci-policy.json`) must not be weakened or modified unilaterally by development agents:

- **Verification runner, config, and policies:** `.agent-harness/verify.py`, `.agent-harness/checks.json`, `docs/guardrails/*.json`
- **Test skips and expected outputs:** Relaxing `skip_policy` to `"allow_partial"`, or rewriting failing tests / expected outputs
- **Network dependency exceptions:** Adding HTTP client crates such as `reqwest`, `ureq`, or `hyper` to `Cargo.toml` requires explicit design approval and an inline `# guardrail-allow: <reason>` comment on the dependency line
- **GitHub repository settings and CI policy boundary:**
  - `main` branch protection and requiring the `harness-gate` check are configured on GitHub by the repository owner.
  - To enforce a strict trust boundary in CI, pass a team policy fetched from the protected `main` branch or an external store into `$RUNNER_TEMP` to `verify.py --policy`, rather than a file from the PR workspace (and never pass `ci-policy.json` itself to `verify.py --policy`).

---

## 5. Issue-Driven Development and Independent Review

When using AgentHarnessKit's `ticket_flow.py`, pass `docs/guardrails/ticket-flow.json` as the configuration file:

```bash
# Check the next ready issue
python3 "<KIT>/tools/ticket_flow.py" next --config docs/guardrails/ticket-flow.json --github

# Generate and validate an independent review packet outside the repository
python3 "<KIT>/tools/ticket_flow.py" packet --repo-root . --base main --issue 1 --criteria "<acceptance criteria>" --out /tmp/kcli-packet.json
python3 "<KIT>/tools/ticket_flow.py" packet-check --packet /tmp/kcli-packet.json --repo-root . --base main
python3 "<KIT>/tools/ticket_flow.py" review verify --repo-root . --config docs/guardrails/ticket-flow.json --out /tmp/kcli-checks.json
```

---

## 6. Rollback Procedure

To roll back the guardrails installation, either revert the added files via `git` or run the following from an external `<KIT>` checkout (omitting `--apply` runs a preview only):

```bash
python3 "<KIT>/tools/kit.py" recover . --plan /tmp/install-plan.json
```
