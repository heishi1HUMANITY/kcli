---
name: kcli-codebase-intel
description: Use kcli for 1-turn codebase orientation, deep symbol/ticket inspection, exhaustive search, and OKF v0.3 knowledge upkeep.
---

## Codebase Investigation and Knowledge Upkeep Rules

- Before running ad-hoc `grep` searches in an unfamiliar area, always run `kcli brief "<feature or term>"` once to get a vertical map (OKF knowledge, entrypoint/core code, DB schema, and key history).
- Use `kcli inspect <target1> <target2>...` to batch deep dives, and use `kcli find` only when exhaustive search or aggregation is needed.
- Actively record and update newly discovered specs, edge cases, and term mappings in OKF files under `knowledge/` (using `kcli kb write`, or editing the file and running `kcli kb anchor`).
