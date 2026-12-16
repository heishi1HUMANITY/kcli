"""Stdlib-only structural, configuration, and Phase 1 transition invariant checker for kcli."""
from __future__ import annotations

import argparse
import datetime
import json
import os
from pathlib import Path
import re
import stat
import sys
import tomllib

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from check_rust_boundaries import load_rules as load_boundary_rules  # noqa: E402

_ISO_DATE_RE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
_SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
_ALLOWED_HARNESS_ENTRIES = frozenset({"checks.json", "verify.py", "kit"})
_FORBIDDEN_NETWORK_CRATES = frozenset({"reqwest", "ureq", "hyper", "surf", "isahc", "attohttpc"})
_TEAM_POLICY_TOP = frozenset({
    "version", "scope", "owner", "review_required", "mandatory_checks", "remove_checks", "exceptions",
})
_TEAM_POLICY_CHECK = frozenset({"id", "min_evidence", "skip_policy"})
_TEAM_POLICY_EXC = frozenset({
    "id", "check_id", "reason", "approved_by", "expires_on", "allow_min_evidence", "allow_skip_policy",
})
_CI_POLICY_TOP = frozenset({
    "version", "baseline_revision", "policy_digest", "required_jobs",
    "protected_surfaces", "external_or_device_checks", "owner_authority_source",
})
_TICKET_FLOW_TOP = frozenset({
    "version", "github", "milestones", "phase_order", "priorities", "branches", "verification",
})


def _unique_pairs(pairs):
    out = dict(pairs)
    if len(out) != len(pairs):
        raise ValueError("Duplicate JSON key detected.")
    return out


def _parse_iso_date(value, label="date"):
    if not isinstance(value, str) or not _ISO_DATE_RE.fullmatch(value):
        raise ValueError(f"Invalid {label} date: {value!r}")
    try:
        return datetime.date.fromisoformat(value)
    except ValueError as exc:
        raise ValueError(f"Invalid {label} date: {value!r}") from exc


def _is_reparse_or_symlink(path):
    try:
        info = path.lstat()
        return stat.S_ISLNK(info.st_mode) or bool(
            getattr(info, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
        )
    except OSError:
        return False


def _is_regular_file(path):
    try:
        info = path.lstat()
        return stat.S_ISREG(info.st_mode) and not (
            getattr(info, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
        )
    except OSError:
        return False


def _is_regular_dir(path):
    try:
        info = path.lstat()
        return stat.S_ISDIR(info.st_mode) and not (
            getattr(info, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
        )
    except OSError:
        return False


def _read_json_strict(path):
    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=_unique_pairs)


def _validate_checks_doc(data, rel_label, *, require_v2=False):
    errors = []
    if not isinstance(data, dict):
        return [f"{rel_label}: expected JSON object"]
    version = data.get("version")
    if type(version) is not int or (version != 2 if require_v2 else version not in (1, 2)):
        errors.append(f"{rel_label}: invalid checks version {version!r}")
    allowed_top = {"version", "checks"} if version == 1 else {"version", "scope", "policy_digest", "checks"}
    unknown = sorted(set(data.keys()) - allowed_top)
    if unknown:
        errors.append(f"{rel_label}: unexpected top-level fields {unknown}")
    if "scope" in data and data["scope"] is not None and not isinstance(data["scope"], str):
        errors.append(f"{rel_label}: scope must be string or null")
    if "policy_digest" in data and data["policy_digest"] is not None:
        if not isinstance(data["policy_digest"], str) or not _SHA256_RE.fullmatch(data["policy_digest"]):
            errors.append(f"{rel_label}: invalid policy_digest")
    checks = data.get("checks")
    if not isinstance(checks, list) or not checks:
        errors.append(f"{rel_label}: checks must be a non-empty list")
        return errors

    seen = set()
    allowed_chk = {"id", "argv"} if version == 1 else {
        "id", "argv", "kind", "report_path", "skip_policy", "require_executed_tests"
    }
    for chk in checks:
        if not isinstance(chk, dict):
            errors.append(f"{rel_label}: each check must be an object")
            continue
        if not {"id", "argv"}.issubset(chk.keys()) or (set(chk.keys()) - allowed_chk):
            errors.append(f"{rel_label}: invalid check fields in {chk!r}")
            continue
        cid = chk["id"]
        if not isinstance(cid, str) or not cid.strip() or cid in seen:
            errors.append(f"{rel_label}: duplicate or empty check id {cid!r}")
            continue
        seen.add(cid)
        argv = chk["argv"]
        if not isinstance(argv, list) or not argv or not all(isinstance(a, str) and a and "\0" not in a for a in argv):
            errors.append(f"{rel_label}: check '{cid}' has invalid argv")
        kind = chk.get("kind", "command")
        if kind not in ("command", "junit"):
            errors.append(f"{rel_label}: check '{cid}' has invalid kind {kind!r}")
        if kind == "junit" and (not isinstance(chk.get("report_path"), str) or not chk["report_path"].strip()):
            errors.append(f"{rel_label}: junit check '{cid}' missing report_path")
        if "skip_policy" in chk and chk["skip_policy"] not in ("forbid", "allow_partial"):
            errors.append(f"{rel_label}: check '{cid}' has invalid skip_policy {chk['skip_policy']!r}")
        if "require_executed_tests" in chk and type(chk["require_executed_tests"]) is not bool:
            errors.append(f"{rel_label}: check '{cid}' require_executed_tests must be bool")
    return errors


def _validate_team_policy(data, rel_label, today):
    errors = []
    if not isinstance(data, dict):
        return [f"{rel_label}: expected JSON object"]
    unknown = sorted(set(data.keys()) - _TEAM_POLICY_TOP)
    if unknown:
        errors.append(f"{rel_label}: unknown policy fields {unknown}")
    if type(data.get("version")) is not int or data["version"] != 1:
        errors.append(f"{rel_label}: policy version must be integer 1")
    for req in ("scope", "owner"):
        if not isinstance(data.get(req), str) or not data[req].strip():
            errors.append(f"{rel_label}: '{req}' must be a non-empty string")
    if "review_required" in data and type(data["review_required"]) is not bool:
        errors.append(f"{rel_label}: review_required must be bool")
    mchecks = data.get("mandatory_checks")
    if not isinstance(mchecks, list):
        errors.append(f"{rel_label}: mandatory_checks must be a list")
    else:
        seen = set()
        for item in mchecks:
            if not isinstance(item, dict):
                errors.append(f"{rel_label}: mandatory_checks items must be objects")
                continue
            if not {"id", "min_evidence"}.issubset(item.keys()) or (set(item.keys()) - _TEAM_POLICY_CHECK):
                errors.append(f"{rel_label}: invalid mandatory check {item!r}")
                continue
            cid = item["id"]
            if not isinstance(cid, str) or not cid.strip() or cid in seen:
                errors.append(f"{rel_label}: duplicate or empty mandatory check id {cid!r}")
                continue
            seen.add(cid)
            if item["min_evidence"] not in ("command", "junit"):
                errors.append(f"{rel_label}: invalid min_evidence for {cid}")
            if "skip_policy" in item and item["skip_policy"] not in ("forbid", "allow_partial"):
                errors.append(f"{rel_label}: invalid skip_policy for {cid}")

    exceptions = data.get("exceptions", [])
    if not isinstance(exceptions, list):
        errors.append(f"{rel_label}: exceptions must be a list")
    else:
        seen_exc = set()
        for exc in exceptions:
            if not isinstance(exc, dict):
                errors.append(f"{rel_label}: exception entry must be object")
                continue
            if not {"id", "check_id", "reason", "approved_by", "expires_on"}.issubset(exc.keys()) or (
                set(exc.keys()) - _TEAM_POLICY_EXC
            ):
                errors.append(f"{rel_label}: invalid exception fields {exc!r}")
                continue
            eid = exc["id"]
            if not isinstance(eid, str) or not eid.strip() or eid in seen_exc:
                errors.append(f"{rel_label}: duplicate or empty exception id {eid!r}")
                continue
            seen_exc.add(eid)
            for sfield in ("check_id", "reason", "approved_by"):
                if not isinstance(exc[sfield], str) or not exc[sfield].strip():
                    errors.append(f"{rel_label}: exception {eid} empty '{sfield}'")
            try:
                exp = _parse_iso_date(exc["expires_on"], "expires_on")
                if exp < today:
                    errors.append(f"{rel_label}: expired exception {eid} ({exc['expires_on']})")
            except ValueError as err:
                errors.append(f"{rel_label}: {err}")
    return errors


def _validate_ci_policy(data, rel_label):
    errors = []
    if not isinstance(data, dict):
        return [f"{rel_label}: expected JSON object"]
    unknown = sorted(set(data.keys()) - _CI_POLICY_TOP)
    if unknown:
        errors.append(f"{rel_label}: unknown fields {unknown}")
    if type(data.get("version")) is not int or data["version"] != 1:
        errors.append(f"{rel_label}: version must be integer 1")
    for req in ("required_jobs", "protected_surfaces", "owner_authority_source"):
        if req not in data:
            errors.append(f"{rel_label}: missing required field '{req}'")
    if "required_jobs" in data:
        rj = data["required_jobs"]
        if not isinstance(rj, list) or not all(isinstance(x, str) and bool(x) for x in rj):
            errors.append(f"{rel_label}: required_jobs must be list of non-empty strings")
    if "protected_surfaces" in data:
        ps = data["protected_surfaces"]
        if not isinstance(ps, list) or not ps or not all(isinstance(x, str) and bool(x) for x in ps):
            errors.append(f"{rel_label}: protected_surfaces must be non-empty list of strings")
    if "owner_authority_source" in data:
        oas = data["owner_authority_source"]
        if not isinstance(oas, str) or not oas:
            errors.append(f"{rel_label}: owner_authority_source must be non-empty string")
    return errors


def _validate_ticket_flow(data, rel_label):
    errors = []
    if not isinstance(data, dict):
        return [f"{rel_label}: expected JSON object"]
    unknown = sorted(set(data.keys()) - _TICKET_FLOW_TOP)
    if unknown:
        errors.append(f"{rel_label}: unknown fields {unknown}")
    if type(data.get("version")) is not int or data["version"] != 1:
        errors.append(f"{rel_label}: version must be integer 1")
    po = data.get("phase_order")
    if not isinstance(po, list) or not po or not all(isinstance(p, str) and p.strip() for p in po):
        errors.append(f"{rel_label}: phase_order must be a non-empty list of strings")
    branches = data.get("branches")
    if branches is not None:
        if not isinstance(branches, dict):
            errors.append(f"{rel_label}: branches must be an object")
        else:
            patterns = branches.get("protected_patterns")
            if not isinstance(patterns, list) or "main" not in patterns:
                errors.append(f"{rel_label}: branches.protected_patterns must include 'main'")
    verif = data.get("verification")
    if verif is not None:
        if not isinstance(verif, dict):
            errors.append(f"{rel_label}: verification must be an object")
        else:
            cmd = verif.get("command")
            if not isinstance(cmd, list) or not cmd or not all(isinstance(c, str) and bool(c) for c in cmd):
                errors.append(f"{rel_label}: verification.command must be a non-empty list of strings")
    return errors


def _collect_cargo_deps(cargo_data):
    deps = set()
    for section in ("dependencies", "dev-dependencies", "build-dependencies"):
        tbl = cargo_data.get(section)
        if isinstance(tbl, dict):
            deps.update(tbl.keys())
    ws = cargo_data.get("workspace")
    if isinstance(ws, dict):
        wdeps = ws.get("dependencies")
        if isinstance(wdeps, dict):
            deps.update(wdeps.keys())
    target = cargo_data.get("target")
    if isinstance(target, dict):
        for cfg_tbl in target.values():
            if isinstance(cfg_tbl, dict):
                for section in ("dependencies", "dev-dependencies", "build-dependencies"):
                    tbl = cfg_tbl.get(section)
                    if isinstance(tbl, dict):
                        deps.update(tbl.keys())
    return deps


def _has_guardrail_allow_comment(cargo_text, crate_name):
    assign_re = re.compile(
        r"^\s*" + re.escape(crate_name) + r"\s*=.*#\s*guardrail-allow:\s*\S+",
    )
    table_re = re.compile(
        r"^\s*\[(?:workspace\.)?(?:target\.[^\]]+\.)?(?:dev-|build-)?dependencies\."
        + re.escape(crate_name)
        + r"\]\s*#\s*guardrail-allow:\s*\S+",
    )
    for line in cargo_text.splitlines():
        if assign_re.match(line) or table_re.match(line):
            return True
    return False


def check_spec_invariants(root, *, as_of=None):
    target_root = Path(root).resolve(strict=True)
    if not target_root.is_dir():
        raise ValueError("Project root must be an existing directory.")
    today = _parse_iso_date(as_of, "as_of") if as_of is not None else datetime.date.today()

    failures = []
    incomplete = []
    checks_data = None

    # 1. .agent-harness/ confinement
    harness_dir = target_root / ".agent-harness"
    if not os.path.lexists(harness_dir):
        failures.append("missing_harness_dir: .agent-harness does not exist")
    elif not _is_regular_dir(harness_dir):
        failures.append("invalid_harness_dir: .agent-harness must be a regular directory")
    else:
        entries = {p.name for p in harness_dir.iterdir()}
        extra = sorted(entries - _ALLOWED_HARNESS_ENTRIES)
        if extra:
            failures.append(f"unexpected_harness_entries: {extra}")
        for req_file in ("checks.json", "verify.py"):
            fp = harness_dir / req_file
            if not _is_regular_file(fp):
                failures.append(f"missing_harness_file: .agent-harness/{req_file}")
        kit_dir = harness_dir / "kit"
        if not _is_regular_dir(kit_dir):
            failures.append("missing_skill_bundle: .agent-harness/kit")
        else:
            for req_bundle_file in ("INDEX.md", "manifest.json"):
                bfp = kit_dir / req_bundle_file
                if not _is_regular_file(bfp):
                    failures.append(f"missing_bundle_file: .agent-harness/kit/{req_bundle_file}")
            manifest_path = kit_dir / "manifest.json"
            if _is_regular_file(manifest_path):
                try:
                    mdata = _read_json_strict(manifest_path)
                    if not isinstance(mdata, dict) or mdata.get("version") != 1:
                        failures.append("invalid_bundle_manifest: .agent-harness/kit/manifest.json")
                except (OSError, ValueError) as exc:
                    failures.append(f"invalid_bundle_manifest: {exc}")

        checks_path = harness_dir / "checks.json"
        if _is_regular_file(checks_path):
            try:
                checks_data = _read_json_strict(checks_path)
                failures.extend(_validate_checks_doc(checks_data, ".agent-harness/checks.json"))
            except (OSError, ValueError) as exc:
                failures.append(f"invalid_checks_json: {exc}")

    # 2. AGENTS.md references
    agents_path = target_root / "AGENTS.md"
    if not _is_regular_file(agents_path):
        failures.append("missing_agents_md: AGENTS.md missing or non-regular")
    else:
        atext = agents_path.read_text(encoding="utf-8", errors="replace")
        for ref in (".agent-harness/verify.py", ".agent-harness/kit/INDEX.md"):
            if ref not in atext:
                failures.append(f"agents_md_missing_reference: {ref}")

    # 3. kcli.toml.example integrity
    toml_example = target_root / "kcli.toml.example"
    if not _is_regular_file(toml_example):
        failures.append("missing_kcli_toml_example: kcli.toml.example missing or non-regular")
    else:
        try:
            tcfg = tomllib.loads(toml_example.read_text(encoding="utf-8"))
        except (OSError, tomllib.TOMLDecodeError) as exc:
            failures.append(f"invalid_kcli_toml_example: {exc}")
        else:
            for section in ("project", "paths", "roles", "history", "schemas", "docs", "limits"):
                if section not in tcfg:
                    failures.append(f"kcli_toml_example_missing_section: {section}")
            proj = tcfg.get("project")
            if isinstance(proj, dict):
                for key in ("index_path", "okf_bundle"):
                    if not isinstance(proj.get(key), str) or not proj[key].strip():
                        failures.append(f"kcli_toml_example_invalid_project_{key}")
            paths_tbl = tcfg.get("paths")
            if isinstance(paths_tbl, dict):
                excl = paths_tbl.get("exclude")
                if not isinstance(excl, list) or not excl or not all(isinstance(x, str) and x.strip() for x in excl):
                    failures.append("kcli_toml_example_invalid_paths_exclude")
            roles_tbl = tcfg.get("roles")
            if not isinstance(roles_tbl, dict) or not isinstance(roles_tbl.get("code"), dict) or not isinstance(roles_tbl.get("data"), dict):
                failures.append("kcli_toml_example_invalid_roles")
            limits_tbl = tcfg.get("limits")
            if isinstance(limits_tbl, dict):
                for lkey in (
                    "default_list_limit",
                    "tail_ids_limit",
                    "max_okf_concept_chars",
                    "max_indexed_ticket_body_chars",
                    "max_commit_functions_tracked",
                ):
                    val = limits_tbl.get(lkey)
                    if type(val) is not int or val <= 0:
                        failures.append(f"kcli_toml_example_invalid_limit:{lkey}")

    # 4. Guardrail JSON configs under docs/guardrails/
    guard_dir = target_root / "docs" / "guardrails"
    if not _is_regular_dir(guard_dir):
        failures.append("missing_guardrails_dir: docs/guardrails")
    else:
        br_path = guard_dir / "boundary-rules.json"
        if not _is_regular_file(br_path):
            failures.append("missing_guardrail_config: docs/guardrails/boundary-rules.json")
        else:
            try:
                br_cfg = load_boundary_rules(br_path.read_bytes())
                for debt in br_cfg["baseline_debt"]:
                    if "expires_on" in debt and _parse_iso_date(debt["expires_on"], "expires_on") < today:
                        failures.append(f"expired_boundary_debt: {debt['from']} -> {debt['to']} ({debt['expires_on']})")
            except (OSError, ValueError) as exc:
                failures.append(f"invalid_boundary_rules: {exc}")

        tp_path = guard_dir / "team-policy.json"
        if not _is_regular_file(tp_path):
            failures.append("missing_guardrail_config: docs/guardrails/team-policy.json")
        else:
            try:
                tp_data = _read_json_strict(tp_path)
                failures.extend(_validate_team_policy(tp_data, "docs/guardrails/team-policy.json", today))
            except (OSError, ValueError) as exc:
                failures.append(f"invalid_team_policy: {exc}")

        cp_path = guard_dir / "ci-policy.json"
        if not _is_regular_file(cp_path):
            failures.append("missing_guardrail_config: docs/guardrails/ci-policy.json")
        else:
            try:
                cp_data = _read_json_strict(cp_path)
                failures.extend(_validate_ci_policy(cp_data, "docs/guardrails/ci-policy.json"))
            except (OSError, ValueError) as exc:
                failures.append(f"invalid_ci_policy: {exc}")

        tf_path = guard_dir / "ticket-flow.json"
        if not _is_regular_file(tf_path):
            failures.append("missing_guardrail_config: docs/guardrails/ticket-flow.json")
        else:
            try:
                tf_data = _read_json_strict(tf_path)
                failures.extend(_validate_ticket_flow(tf_data, "docs/guardrails/ticket-flow.json"))
            except (OSError, ValueError) as exc:
                failures.append(f"invalid_ticket_flow: {exc}")

        rc_path = guard_dir / "rust-phase-checks.template.json"
        rp_path = guard_dir / "rust-phase-policy.template.json"
        rc_data = None
        rp_data = None
        if not _is_regular_file(rc_path):
            failures.append("missing_guardrail_config: docs/guardrails/rust-phase-checks.template.json")
        else:
            try:
                rc_data = _read_json_strict(rc_path)
                failures.extend(
                    _validate_checks_doc(rc_data, "docs/guardrails/rust-phase-checks.template.json", require_v2=True)
                )
                if isinstance(rc_data, dict) and isinstance(rc_data.get("checks"), list):
                    rc_by_id = {c["id"]: c for c in rc_data["checks"] if isinstance(c, dict) and "id" in c}
                    for req_id in ("spec-invariants", "guardrail-tests", "rust-fmt", "rust-clippy", "rust-test", "rust-boundaries"):
                        if req_id not in rc_by_id:
                            failures.append(f"rust_template_missing_check:{req_id}")
                    if "rust-test" in rc_by_id and rc_by_id["rust-test"].get("require_executed_tests") is not True:
                        failures.append("rust_template_rust_test_must_require_executed_tests")
            except (OSError, ValueError) as exc:
                failures.append(f"invalid_rust_phase_checks_template: {exc}")

        if not _is_regular_file(rp_path):
            failures.append("missing_guardrail_config: docs/guardrails/rust-phase-policy.template.json")
        else:
            try:
                rp_data = _read_json_strict(rp_path)
                failures.extend(
                    _validate_team_policy(rp_data, "docs/guardrails/rust-phase-policy.template.json", today)
                )
            except (OSError, ValueError) as exc:
                failures.append(f"invalid_rust_phase_policy_template: {exc}")

        if isinstance(rc_data, dict) and isinstance(rp_data, dict):
            rc_ids = {c["id"] for c in rc_data.get("checks", []) if isinstance(c, dict) and "id" in c}
            rp_ids = {c["id"] for c in rp_data.get("mandatory_checks", []) if isinstance(c, dict) and "id" in c}
            if rc_ids != rp_ids:
                failures.append(f"rust_template_policy_mismatch: checks={sorted(rc_ids)} policy={sorted(rp_ids)}")
            if rc_data.get("scope") != rp_data.get("scope"):
                failures.append("rust_template_scope_mismatch")

    # 5. Phase 1+ Transition Guard (fail-closed once Cargo.toml exists)
    cargo_path = target_root / "Cargo.toml"
    if not os.path.lexists(cargo_path):
        rust_phase = "pre_code"
    else:
        rust_phase = "rust_active"
        if not isinstance(checks_data, dict) or not isinstance(checks_data.get("checks"), list):
            failures.append("rust_active_invalid_checks_json")
        else:
            by_id = {c["id"]: c for c in checks_data["checks"] if isinstance(c, dict) and "id" in c}
            for req_id in ("rust-fmt", "rust-clippy", "rust-test", "rust-boundaries"):
                if req_id not in by_id:
                    failures.append(f"rust_active_missing_check:{req_id}")
            rtest = by_id.get("rust-test")
            if rtest is not None:
                if rtest.get("require_executed_tests") is not True:
                    failures.append("rust_active_rust_test_must_require_executed_tests")
                if rtest.get("skip_policy", "forbid") == "allow_partial":
                    failures.append("rust_active_rust_test_must_forbid_skips")
            rbound = by_id.get("rust-boundaries")
            if rbound is not None:
                argv_str = " ".join(rbound.get("argv", []))
                if "scripts/guardrails/check_rust_boundaries.py" not in argv_str:
                    failures.append("rust_active_rust_boundaries_must_invoke_checker")

        if not _is_regular_file(cargo_path):
            failures.append("invalid_cargo_toml: Cargo.toml is not a regular file")
        else:
            try:
                cargo_text = cargo_path.read_text(encoding="utf-8")
                cargo_data = tomllib.loads(cargo_text)
            except (OSError, tomllib.TOMLDecodeError) as exc:
                failures.append(f"invalid_cargo_toml: {exc}")
            else:
                deps = _collect_cargo_deps(cargo_data)
                for bad_crate in sorted(deps & _FORBIDDEN_NETWORK_CRATES):
                    if not _has_guardrail_allow_comment(cargo_text, bad_crate):
                        failures.append(f"forbidden_network_crate_without_allow:{bad_crate}")

    if incomplete:
        status = "INCOMPLETE"
    elif failures:
        status = "FAIL"
    else:
        status = "PASS"

    return {
        "version": 1,
        "status": status,
        "rust_phase": rust_phase,
        "failures": failures,
        "incomplete_reasons": incomplete,
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path.cwd(), help="Project root directory")
    parser.add_argument("--as-of", help="Reference ISO date (YYYY-MM-DD) for exception/debt expiry")
    args = parser.parse_args(argv)

    try:
        report = check_spec_invariants(args.root, as_of=args.as_of)
    except (OSError, ValueError) as exc:
        report = {
            "version": 1,
            "status": "INCOMPLETE",
            "rust_phase": "unknown",
            "failures": [],
            "incomplete_reasons": [str(exc)],
        }
        print(f"spec-invariants: {exc}", file=sys.stderr)
        print(json.dumps(report, indent=2))
        return 2

    if report["rust_phase"] == "pre_code":
        print(
            "[spec-invariants] info: Cargo.toml absent (pre-code phase; Rust checks pending Issue #1)",
            file=sys.stderr,
        )
    for item in report["failures"]:
        print(f"[spec-invariants] FAIL: {item}", file=sys.stderr)
    for item in report["incomplete_reasons"]:
        print(f"[spec-invariants] INCOMPLETE: {item}", file=sys.stderr)

    print(json.dumps(report, indent=2))
    return {"PASS": 0, "FAIL": 1, "INCOMPLETE": 2}[report["status"]]


if __name__ == "__main__":
    sys.exit(main())
