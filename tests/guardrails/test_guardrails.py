"""Positive and negative fixture tests for kcli guardrail scripts."""
from __future__ import annotations

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
BOUNDARY_SCRIPT = REPO_ROOT / "scripts" / "guardrails" / "check_rust_boundaries.py"
INVARIANT_SCRIPT = REPO_ROOT / "scripts" / "guardrails" / "check_spec_invariants.py"
REAL_RULES = REPO_ROOT / "docs" / "guardrails" / "boundary-rules.json"

ALL_KCLI_MODULES = (
    "main",
    "cli",
    "engine",
    "format",
    "okf",
    "store",
    "config",
    "code_intel",
    "git_ingest",
    "schema_ingest",
    "doc_ingest",
    "cooccur",
)


def _run_boundary_cli(root: Path, rules: Path, *extra_args: str) -> tuple[int, dict, str]:
    proc = subprocess.run(
        [
            sys.executable,
            str(BOUNDARY_SCRIPT),
            "--root",
            str(root),
            "--rules",
            str(rules),
            "--crate-name",
            "kcli",
            "--forbid-process-exit-outside",
            "main,cli",
            *extra_args,
        ],
        capture_output=True,
        text=True,
        encoding="utf-8",
    )
    return proc.returncode, json.loads(proc.stdout), proc.stderr


def _run_invariants_cli(root: Path, *extra_args: str) -> tuple[int, dict, str]:
    proc = subprocess.run(
        [
            sys.executable,
            str(INVARIANT_SCRIPT),
            "--root",
            str(root),
            *extra_args,
        ],
        capture_output=True,
        text=True,
        encoding="utf-8",
    )
    return proc.returncode, json.loads(proc.stdout), proc.stderr


def _write_valid_kcli_src(root: Path, overrides: dict[str, str] | None = None) -> None:
    src = root / "src"
    src.mkdir(parents=True, exist_ok=True)
    defaults = {
        "main.rs": (
            "mod cli;\n"
            "mod config;\n"
            "mod engine;\n"
            "fn main() {\n"
            "    if let Err(code) = cli::run() {\n"
            "        std::process::exit(code);\n"
            "    }\n"
            "}\n"
        ),
        "cli.rs": (
            "use crate::config::Profile;\n"
            "use crate::engine;\n"
            "pub fn run() -> Result<(), i32> {\n"
            "    let _p = Profile::default();\n"
            "    if engine::exec() { Ok(()) } else { std::process::exit(2); }\n"
            "}\n"
        ),
        "engine.rs": (
            "use crate::config::Profile;\n"
            "use crate::format;\n"
            "use crate::okf;\n"
            "use crate::store;\n"
            "use crate::{code_intel, cooccur, doc_ingest, git_ingest, schema_ingest};\n"
            "pub fn exec() -> bool {\n"
            "    let _ = (Profile::default(), store::open(), okf::check());\n"
            "    let _ = (code_intel::scan(), git_ingest::sync(), schema_ingest::load(), doc_ingest::parse(), cooccur::pmi());\n"
            "    format::render()\n"
            "}\n"
        ),
        "format.rs": (
            "use crate::config::Profile;\n"
            "pub fn render() -> bool {\n"
            "    let _ = Profile::default();\n"
            "    true\n"
            "}\n"
        ),
        "okf.rs": (
            "use crate::config::Profile;\n"
            "use crate::store;\n"
            "pub fn check() -> bool {\n"
            "    let _ = (Profile::default(), store::open());\n"
            "    true\n"
            "}\n"
        ),
        "store.rs": (
            "use crate::config::Profile;\n"
            "pub fn open() -> bool {\n"
            "    let _ = Profile::default();\n"
            "    true\n"
            "}\n"
        ),
        "config.rs": "#[derive(Default)]\npub struct Profile;\n",
        "code_intel.rs": "use crate::store;\npub fn scan() { let _ = store::open(); }\n",
        "git_ingest.rs": "use crate::store;\npub fn sync() { let _ = store::open(); }\n",
        "schema_ingest.rs": "use crate::store;\npub fn load() { let _ = store::open(); }\n",
        "doc_ingest.rs": "use crate::store;\npub fn parse() { let _ = store::open(); }\n",
        "cooccur.rs": "use crate::store;\npub fn pmi() { let _ = store::open(); }\n",
    }
    if overrides:
        defaults.update(overrides)
    for fname, content in defaults.items():
        (src / fname).write_text(content, encoding="utf-8")


class TestRustBoundaryChecker(unittest.TestCase):
    def test_valid_kcli_layering_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_kcli_src(root)
            code, report, _ = _run_boundary_cli(root, REAL_RULES)
            self.assertEqual(code, 0)
            self.assertEqual(report["status"], "PASS")
            self.assertEqual(report["modules_scanned"], len(ALL_KCLI_MODULES))
            self.assertEqual(report["violations"], [])
            self.assertEqual(report["incomplete_reasons"], [])

    def test_direct_layer_violations_fail_with_rule_ids_and_lines(self) -> None:
        cases = [
            ("engine.rs", "use crate::cli;\npub fn exec() -> bool { let _ = cli::run(); true }\n", "engine-no-cli", 1),
            ("store.rs", "use crate::engine;\npub fn open() -> bool { engine::exec() }\n", "store-no-engine", 1),
            ("config.rs", "use crate::store;\npub struct Profile;\n", "config-no-store", 1),
            ("format.rs", "use crate::store;\npub fn render() -> bool { store::open() }\n", "format-no-store", 1),
            ("okf.rs", "use crate::engine;\npub fn check() -> bool { engine::exec() }\n", "okf-no-engine", 1),
        ]
        for fname, body, expected_rule, expected_line in cases:
            with self.subTest(rule=expected_rule):
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    _write_valid_kcli_src(root, {fname: body})
                    code, report, _ = _run_boundary_cli(root, REAL_RULES)
                    self.assertEqual(code, 1)
                    self.assertEqual(report["status"], "FAIL")
                    matched = [v for v in report["violations"] if v["rule_id"] == expected_rule]
                    self.assertTrue(matched, msg=f"Missing rule {expected_rule} in {report['violations']}")
                    self.assertEqual(matched[0]["edges"][0]["file"], f"src/{fname}")
                    self.assertEqual(matched[0]["edges"][0]["line"], expected_line)

    def test_grouped_use_tree_violation_detected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_kcli_src(
                root,
                {
                    "engine.rs": (
                        "use crate::{\n"
                        "    store::open,\n"
                        "    cli::{run, Profile as CliProfile},\n"
                        "};\n"
                        "pub fn exec() -> bool { let _ = open(); let _ = run(); true }\n"
                    )
                },
            )
            code, report, _ = _run_boundary_cli(root, REAL_RULES)
            self.assertEqual(code, 1)
            self.assertTrue(any(v["rule_id"] == "engine-no-cli" for v in report["violations"]))

    def test_relative_super_use_violation_detected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_kcli_src(
                root,
                {
                    "engine.rs": (
                        "use super::cli::run;\n"
                        "pub fn exec() -> bool { let _ = run(); true }\n"
                    )
                },
            )
            code, report, _ = _run_boundary_cli(root, REAL_RULES)
            self.assertEqual(code, 1)
            self.assertTrue(any(v["rule_id"] == "engine-no-cli" for v in report["violations"]))

    def test_inline_qualified_path_without_use_detected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_kcli_src(
                root,
                {
                    "engine.rs": (
                        "pub fn exec() -> bool {\n"
                        "    crate::cli::run().is_ok()\n"
                        "}\n"
                    )
                },
            )
            code, report, _ = _run_boundary_cli(root, REAL_RULES)
            self.assertEqual(code, 1)
            matched = [v for v in report["violations"] if v["rule_id"] == "engine-no-cli"]
            self.assertTrue(matched)
            self.assertEqual(matched[0]["edges"][0]["line"], 2)

    def test_transitive_violation_reports_shortest_path(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_kcli_src(
                root,
                {
                    "engine.rs": "use crate::shared;\npub fn exec() -> bool { shared::bridge() }\n",
                    "shared.rs": "use crate::cli;\npub fn bridge() -> bool { cli::run().is_ok() }\n",
                },
            )
            code, report, _ = _run_boundary_cli(root, REAL_RULES)
            self.assertEqual(code, 1)
            matched = [v for v in report["violations"] if v["rule_id"] == "engine-no-cli"]
            self.assertTrue(matched)
            self.assertEqual(matched[0]["path"], ["engine", "shared", "cli"])

    def test_process_exit_forbid_outside_main_and_cli(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_kcli_src(
                root,
                {
                    "engine.rs": (
                        "pub fn exec() -> bool {\n"
                        "    std::process::exit(2);\n"
                        "}\n"
                    )
                },
            )
            code, report, _ = _run_boundary_cli(root, REAL_RULES)
            self.assertEqual(code, 1)
            matched = [v for v in report["violations"] if v["rule_id"] == "forbid-process-exit"]
            self.assertEqual(len(matched), 1)
            self.assertEqual(matched[0]["edges"][0]["file"], "src/engine.rs")
            self.assertEqual(matched[0]["edges"][0]["line"], 2)

    def test_cfg_test_stripped_while_subsequent_production_code_checked(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_kcli_src(
                root,
                {
                    "engine.rs": (
                        "#[cfg(test)]\n"
                        "#[allow(dead_code)]\n"
                        "mod tests {\n"
                        "    use crate::cli::run;\n"
                        "    #[test]\n"
                        "    fn ok() { let _ = run(); std::process::exit(0); }\n"
                        "}\n"
                        "\n"
                        "pub fn exec() -> bool { true }\n"
                    )
                },
            )
            code, report, _ = _run_boundary_cli(root, REAL_RULES)
            self.assertEqual(code, 0)
            self.assertEqual(report["violations"], [])

            # Production violation placed AFTER #[cfg(test)] mod tests must still fail
            (root / "src" / "engine.rs").write_text(
                (root / "src" / "engine.rs").read_text(encoding="utf-8")
                + "pub fn sneaky() { let _ = crate::cli::run(); }\n",
                encoding="utf-8",
            )
            code2, report2, _ = _run_boundary_cli(root, REAL_RULES)
            self.assertEqual(code2, 1)
            matched = [v for v in report2["violations"] if v["rule_id"] == "engine-no-cli"]
            self.assertTrue(matched)
            self.assertEqual(matched[0]["edges"][0]["line"], 10)

    def test_comments_strings_raw_strings_and_lifetimes_no_false_positives(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_kcli_src(
                root,
                {
                    "engine.rs": (
                        "// use crate::cli::run;\n"
                        "/* outer /* use crate::cli::run; */ still comment: std::process::exit(1); */\n"
                        "pub fn exec<'a>(input: &'a str) -> &'a str {\n"
                        "    let _s = \"use crate::cli::run; std::process::exit(1);\";\n"
                        "    let _r = r#\"use crate::cli::run; crate::cli::x()\"#;\n"
                        "    let _ch = '\\'';\n"
                        "    let _raw_ident = r#true;\n"
                        "    if input.starts_with('k') { input } else { \"ok\" }\n"
                        "}\n"
                    )
                },
            )
            # Replace r#true with valid syntax and also verify 'a lifetime followed by normal code doesn't swallow code
            (root / "src" / "engine.rs").write_text(
                (root / "src" / "engine.rs").read_text(encoding="utf-8").replace("r#true", "42"),
                encoding="utf-8",
            )
            code, report, _ = _run_boundary_cli(root, REAL_RULES)
            self.assertEqual(code, 0)
            self.assertEqual(report["violations"], [])

    def test_missing_required_module_returns_incomplete(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_kcli_src(root)
            (root / "src" / "cooccur.rs").unlink()
            code, report, _ = _run_boundary_cli(root, REAL_RULES)
            self.assertEqual(code, 2)
            self.assertEqual(report["status"], "INCOMPLETE")
            self.assertTrue(any("missing_module:" in r and "cooccur" in r for r in report["incomplete_reasons"]))

    def test_baseline_debt_active_and_expired(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_kcli_src(
                root,
                {
                    "engine.rs": "use crate::cli;\npub fn exec() -> bool { cli::run().is_ok() }\n",
                },
            )
            rules_path = root / "rules.json"
            rules_path.write_text(
                json.dumps({
                    "version": 1,
                    "source_roots": ["src"],
                    "rules": [
                        {
                            "id": "engine-no-cli",
                            "from": "engine",
                            "forbid": "cli",
                            "mode": "transitive",
                            "require_modules_present": True,
                        }
                    ],
                    "baseline_debt": [
                        {
                            "from": "engine",
                            "to": "cli",
                            "owner": "heishi1HUMANITY",
                            "reason": "Temporary migration bridge",
                            "expires_on": "2027-01-15",
                        }
                    ],
                }),
                encoding="utf-8",
            )
            code_ok, rep_ok, _ = _run_boundary_cli(root, rules_path, "--as-of", "2026-12-16")
            self.assertEqual(code_ok, 0)
            self.assertEqual(rep_ok["status"], "PASS")
            self.assertEqual(len(rep_ok["baselined_debt_used"]), 1)

            code_exp, rep_exp, _ = _run_boundary_cli(root, rules_path, "--as-of", "2027-02-01")
            self.assertEqual(code_exp, 1)
            self.assertEqual(rep_exp["status"], "FAIL")
            self.assertEqual(len(rep_exp["expired_debt"]), 1)

    def test_duplicate_json_key_rules_returns_incomplete(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _write_valid_kcli_src(root)
            bad_rules = root / "bad.json"
            bad_rules.write_text('{"version": 1, "version": 1, "rules": []}', encoding="utf-8")
            code, report, _ = _run_boundary_cli(root, bad_rules)
            self.assertEqual(code, 2)
            self.assertEqual(report["status"], "INCOMPLETE")


def _copy_repo_for_invariant_test(dest: Path) -> None:
    for item in ("AGENTS.md", "kcli.toml.example"):
        shutil.copy2(REPO_ROOT / item, dest / item)
    shutil.copytree(REPO_ROOT / ".agent-harness", dest / ".agent-harness")
    shutil.copytree(REPO_ROOT / "docs", dest / "docs")


class TestSpecInvariantsChecker(unittest.TestCase):
    def test_real_repo_passes_in_active_phase(self) -> None:
        code, report, _ = _run_invariants_cli(REPO_ROOT)
        self.assertEqual(code, 0, msg=report)
        self.assertEqual(report["status"], "PASS")
        expected_phase = "rust_active" if (REPO_ROOT / "Cargo.toml").exists() else "pre_code"
        self.assertEqual(report["rust_phase"], expected_phase)
        self.assertEqual(report["failures"], [])

    def test_pre_code_synthetic_fixture_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _copy_repo_for_invariant_test(root)
            (root / ".agent-harness" / "checks.json").write_text(
                json.dumps({
                    "version": 2,
                    "scope": "kcli-pre-code-guardrails",
                    "checks": [
                        {
                            "id": "spec-invariants",
                            "argv": ["{python}", "scripts/guardrails/check_spec_invariants.py", "--root", "."],
                            "kind": "command",
                        },
                        {
                            "id": "guardrail-tests",
                            "argv": ["{python}", "-m", "unittest", "discover", "-s", "tests/guardrails", "-v"],
                            "kind": "command",
                            "require_executed_tests": True,
                            "skip_policy": "forbid",
                        },
                    ],
                }),
                encoding="utf-8",
            )
            code, report, _ = _run_invariants_cli(root)
            self.assertEqual(code, 0, msg=report)
            self.assertEqual(report["rust_phase"], "pre_code")

    def test_stray_file_in_agent_harness_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _copy_repo_for_invariant_test(root)
            (root / ".agent-harness" / "unexpected.json").write_text("{}", encoding="utf-8")
            code, report, _ = _run_invariants_cli(root)
            self.assertEqual(code, 1)
            self.assertTrue(any("unexpected_harness_entries" in f for f in report["failures"]))

    def test_invalid_kcli_toml_example_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _copy_repo_for_invariant_test(root)
            (root / "kcli.toml.example").write_text("[project]\nindex_path = \"x\"\n", encoding="utf-8")
            code, report, _ = _run_invariants_cli(root)
            self.assertEqual(code, 1)
            self.assertTrue(any("kcli_toml_example" in f for f in report["failures"]))

    def test_cargo_toml_without_promoted_checks_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _copy_repo_for_invariant_test(root)
            (root / ".agent-harness" / "checks.json").write_text(
                json.dumps({
                    "version": 2,
                    "scope": "kcli-pre-code-guardrails",
                    "checks": [
                        {
                            "id": "spec-invariants",
                            "argv": ["{python}", "scripts/guardrails/check_spec_invariants.py", "--root", "."],
                            "kind": "command",
                        }
                    ],
                }),
                encoding="utf-8",
            )
            (root / "Cargo.toml").write_text(
                '[package]\nname = "kcli"\nversion = "0.1.0"\nedition = "2021"\n',
                encoding="utf-8",
            )
            code, report, _ = _run_invariants_cli(root)
            self.assertEqual(code, 1)
            self.assertEqual(report["rust_phase"], "rust_active")
            self.assertTrue(any("rust_active_missing_check:rust-test" in f for f in report["failures"]))

    def test_cargo_toml_with_promoted_checks_passes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _copy_repo_for_invariant_test(root)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "kcli"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\nclap = "4"\n',
                encoding="utf-8",
            )
            shutil.copy2(
                root / "docs" / "guardrails" / "rust-phase-checks.template.json",
                root / ".agent-harness" / "checks.json",
            )
            code, report, _ = _run_invariants_cli(root)
            self.assertEqual(code, 0, msg=report)
            self.assertEqual(report["rust_phase"], "rust_active")
            self.assertEqual(report["failures"], [])

    def test_forbidden_network_crate_requires_guardrail_allow_comment(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _copy_repo_for_invariant_test(root)
            shutil.copy2(
                root / "docs" / "guardrails" / "rust-phase-checks.template.json",
                root / ".agent-harness" / "checks.json",
            )
            (root / "Cargo.toml").write_text(
                '[package]\nname = "kcli"\nversion = "0.1.0"\nedition = "2021"\n\n'
                '[dependencies]\nreqwest = "0.12"\n',
                encoding="utf-8",
            )
            code_bad, rep_bad, _ = _run_invariants_cli(root)
            self.assertEqual(code_bad, 1)
            self.assertTrue(any("forbidden_network_crate_without_allow:reqwest" in f for f in rep_bad["failures"]))

            (root / "Cargo.toml").write_text(
                '[package]\nname = "kcli"\nversion = "0.1.0"\nedition = "2021"\n\n'
                '[dependencies]\nreqwest = "0.12" # guardrail-allow: authorized serve sync mode\n',
                encoding="utf-8",
            )
            code_ok, rep_ok, _ = _run_invariants_cli(root)
            self.assertEqual(code_ok, 0, msg=rep_ok)

    def test_expired_policy_exception_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            _copy_repo_for_invariant_test(root)
            pol_path = root / "docs" / "guardrails" / "team-policy.json"
            pol = json.loads(pol_path.read_text(encoding="utf-8"))
            pol["exceptions"] = [
                {
                    "id": "EXC-1",
                    "check_id": "guardrail-tests",
                    "reason": "Legacy test",
                    "approved_by": "heishi1HUMANITY",
                    "expires_on": "2026-01-01",
                }
            ]
            pol_path.write_text(json.dumps(pol), encoding="utf-8")
            code, report, _ = _run_invariants_cli(root, "--as-of", "2026-12-16")
            self.assertEqual(code, 1)
            self.assertTrue(any("expired exception EXC-1" in f for f in report["failures"]))


if __name__ == "__main__":
    unittest.main()
