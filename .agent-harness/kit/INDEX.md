# AgentHarnessKit Project Entry Point

Portable local skills bundled for fresh sessions (no global config or absolute paths required).

## Bundled skills

- [project-assessment](skills/project-assessment/SKILL.md)
- [verification-gate](skills/verification-gate/SKILL.md)
- [architecture-guardrails](skills/architecture-guardrails/SKILL.md)
- [independent-review](skills/independent-review/SKILL.md)
- [test-effectiveness](skills/test-effectiveness/SKILL.md)
- [harness-audit](skills/harness-audit/SKILL.md)
- [harness-improvement](skills/harness-improvement/SKILL.md)
- [issue-driven-development](skills/issue-driven-development/SKILL.md)
- [issue-triage](skills/issue-triage/SKILL.md)

## Running CLI tools vs. Python-free sessions

- **External-kit CLI sessions**: This bundle intentionally ships portable Markdown guidance, patterns, and JSON schemas only (no copied Python tools). Run CLI helpers (`assess`, `plan`, `apply`, `status`, `diagnose`, `upgrade-plan`, `upgrade`) from a separate AgentHarnessKit checkout via `python "<KIT>/tools/kit.py" ...`.
- **Python-free target sessions**: Follow the bundled skills, `patterns/gate.md`, and `schemas/` directly with the target project's native build and test runner without requiring Python or an external kit checkout.

## Quick-start prompts

- **Read-only assessment**: `Read .agent-harness/kit/INDEX.md and use project-assessment without modifying files or running scripts.`
- **New or existing adoption**: `Read .agent-harness/kit/INDEX.md and use verification-gate to preview and verify checks.`
- **Audit or improve**: `Read .agent-harness/kit/INDEX.md and use harness-audit or harness-improvement.`
