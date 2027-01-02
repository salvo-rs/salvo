#!/usr/bin/env python3
"""Exercise the CI audit command against an offline, synthetic advisory DB."""

import contextlib
import io
import json
import pathlib
import subprocess
import sys
import tempfile
import unittest
import importlib.util
from unittest import mock


class AuditPolicyTests(unittest.TestCase):
    def test_evidence_distinguishes_findings_from_an_unfinished_audit(self):
        script = pathlib.Path(__file__).with_name("audit_lockfile.py")
        spec = importlib.util.spec_from_file_location("audit_lockfile", script)
        module = importlib.util.module_from_spec(spec)
        bytecode = sys.dont_write_bytecode
        try:
            sys.dont_write_bytecode = True
            spec.loader.exec_module(module)
        finally:
            sys.dont_write_bytecode = bytecode
        report = {"database": {"last-commit": "fixture"}, "lockfile": {"dependency-count": 1},
                  "vulnerabilities": {"found": False, "list": []},
                  "warnings": {"unsound": [{"advisory": {"id": "RUSTSEC-2020-0001"}}]}}
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            lockfile = root / "input.lock"
            lockfile.write_text("version = 4\n", encoding="utf-8")
            cases = [(json.dumps(report), 1, "findings"), ("", 2, "tool_error"), ("invalid", 0, "tool_error")]
            report["warnings"] = {}
            cases.append((json.dumps(report), 0, "clean"))
            cases.append((json.dumps(report), 2, "tool_error"))
            for stdout, status, expected in cases:
                with self.subTest(expected=expected), mock.patch.object(module.subprocess, "run",
                    return_value=subprocess.CompletedProcess([], status, stdout, "diagnostic")):
                    output = root / expected
                    self.assertEqual(module.audit(["--file", str(lockfile)], output), 0)
                    metadata = json.loads((output / "metadata.json").read_text())
                    self.assertEqual(metadata["outcome"], expected)
                    self.assertEqual(metadata["raw_exit_code"], status)
                    self.assertEqual(metadata["policy"], "warning-only")
                    self.assertIsNotNone(metadata["lockfile_sha256"])
                    self.assertEqual((output / "Cargo.lock").read_bytes(), lockfile.read_bytes())

    def test_yanked_warning_without_advisory_preserves_package_and_warning_only_policy(self):
        script = pathlib.Path(__file__).with_name("audit_lockfile.py")
        spec = importlib.util.spec_from_file_location("audit_lockfile", script)
        module = importlib.util.module_from_spec(spec)
        with mock.patch.object(sys, "dont_write_bytecode", True):
            spec.loader.exec_module(module)
        package = {"name": "fixture-yanked", "version": "1.2.3", "source": "registry+https://github.com/rust-lang/crates.io-index"}
        report = {"database": {"last-commit": "fixture"}, "lockfile": {"dependency-count": 1},
                  "vulnerabilities": {"found": False, "list": []},
                  "warnings": {"yanked": [{"kind": "yanked", "package": package, "advisory": None, "versions": None}]}}
        for status in (0, 1):
            with self.subTest(status=status), tempfile.TemporaryDirectory() as directory:
                output = pathlib.Path(directory)
                with mock.patch.object(module.subprocess, "run", return_value=subprocess.CompletedProcess([], status, json.dumps(report), "")):
                    self.assertEqual(module.audit([], output), 0)
                metadata = json.loads((output / "metadata.json").read_text())
                self.assertEqual(metadata["outcome"], "findings")
                self.assertEqual(metadata["policy"], "warning-only")
                self.assertEqual(metadata["warnings"]["yanked"], [{"package": package, "kind": "yanked"}])
                self.assertEqual(json.loads((output / "audit.json").read_text()), report)

    def test_unsound_advisory_warns_only_for_affected_versions(self):
        script = pathlib.Path(__file__).with_name("audit_lockfile.py")
        with tempfile.TemporaryDirectory(prefix="salvo-audit-policy-") as directory:
            root = pathlib.Path(directory)
            database = root / "advisories"
            advisory = database / "crates" / "lru" / "RUSTSEC-2020-0001.md"
            advisory.parent.mkdir(parents=True)
            advisory.write_text(
                '```toml\n[advisory]\nid = "RUSTSEC-2020-0001"\n'
                'package = "lru"\ndate = "2020-01-01"\n'
                'informational = "unsound"\n[versions]\npatched = [">= 0.18.2"]\n'
                '```\n\n# Synthetic unsound advisory for the CI policy regression\n\n'
                'This fixture does not describe an additional real vulnerability.\n',
                encoding="utf-8",
            )
            for command in (
                ["git", "init", "--quiet"],
                ["git", "add", "."],
                [
                    "git", "-c", "user.name=Audit policy fixture",
                    "-c", "user.email=audit-fixture@example.invalid",
                    "commit", "--quiet", "-m", "Add synthetic advisory",
                ],
            ):
                subprocess.run(command, cwd=database, check=True)

            for version, affected in (("0.14.0", True), ("0.18.2", False)):
                with self.subTest(version=version):
                    lockfile = root / "Cargo.lock"
                    lockfile.write_text(
                        'version = 4\n\n[[package]]\nname = "lru"\n'
                        f'version = "{version}"\n'
                        'source = "registry+https://github.com/rust-lang/crates.io-index"\n',
                        encoding="utf-8",
                    )
                    result = subprocess.run(
                        [
                            sys.executable, str(script), "--file", str(lockfile),
                            "--db", str(database), "--no-fetch", "--stale", "--json",
                        ],
                        text=True, capture_output=True, check=False,
                    )
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual("::warning" in result.stderr, affected)
                    report = json.loads(result.stdout)
                    unsound = report["warnings"].get("unsound", [])
                    self.assertEqual(len(unsound), 1 if affected else 0)
                    self.assertFalse(report["vulnerabilities"]["found"])

                    # Opt-in blocking policies fail closed on matching findings while
                    # passing on clean lockfiles.
                    vuln_gate = subprocess.run(
                        [
                            sys.executable, str(script), "--policy", "deny-vulnerabilities",
                            "--file", str(lockfile), "--db", str(database),
                            "--no-fetch", "--stale", "--json",
                        ],
                        text=True, capture_output=True, check=False,
                    )
                    self.assertEqual(vuln_gate.returncode, 0, vuln_gate.stderr)

                    for strict_policy in ("deny-unsound", "deny-findings"):
                        strict_gate = subprocess.run(
                            [
                                sys.executable, str(script), "--policy", strict_policy,
                                "--file", str(lockfile), "--db", str(database),
                                "--no-fetch", "--stale", "--json",
                            ],
                            text=True, capture_output=True, check=False,
                        )
                        self.assertEqual(
                            strict_gate.returncode,
                            1 if affected else 0,
                            strict_gate.stderr,
                        )

    def test_opt_in_blocking_policies_fail_closed_on_vulnerabilities_and_tool_errors(self):
        script = pathlib.Path(__file__).with_name("audit_lockfile.py")
        spec = importlib.util.spec_from_file_location("audit_lockfile", script)
        module = importlib.util.module_from_spec(spec)
        with mock.patch.object(sys, "dont_write_bytecode", True):
            spec.loader.exec_module(module)

        clean_report = {
            "database": {"last-commit": "fixture"},
            "lockfile": {"dependency-count": 1},
            "vulnerabilities": {"found": False, "list": []},
            "warnings": {},
        }
        yanked_only_report = {
            "database": {"last-commit": "fixture"},
            "lockfile": {"dependency-count": 1},
            "vulnerabilities": {"found": False, "list": []},
            "warnings": {
                "yanked": [{"kind": "yanked", "package": {"name": "p", "version": "1.0.0"}, "advisory": None}]
            },
        }
        unsound_report = {
            "database": {"last-commit": "fixture"},
            "lockfile": {"dependency-count": 1},
            "vulnerabilities": {"found": False, "list": []},
            "warnings": {"unsound": [{"advisory": {"id": "RUSTSEC-2020-0001"}}]},
        }
        vuln_report = {
            "database": {"last-commit": "fixture"},
            "lockfile": {"dependency-count": 1},
            "vulnerabilities": {
                "found": True,
                "list": [{"advisory": {"id": "RUSTSEC-2026-9999"}}],
            },
            "warnings": {},
        }

        matrix = [
            ("deny-vulnerabilities", json.dumps(clean_report), 0, 0, "clean"),
            ("deny-vulnerabilities", json.dumps(yanked_only_report), 0, 0, "findings"),
            ("deny-vulnerabilities", json.dumps(unsound_report), 1, 0, "findings"),
            ("deny-vulnerabilities", json.dumps(vuln_report), 1, 1, "findings"),
            ("deny-vulnerabilities", "", 2, 2, "tool_error"),
            ("deny-unsound", json.dumps(yanked_only_report), 0, 0, "findings"),
            ("deny-unsound", json.dumps(unsound_report), 1, 1, "findings"),
            ("deny-unsound", json.dumps(vuln_report), 1, 1, "findings"),
            ("deny-unsound", "not-json", 0, 2, "tool_error"),
            ("deny-findings", json.dumps(clean_report), 0, 0, "clean"),
            ("deny-findings", json.dumps(yanked_only_report), 0, 1, "findings"),
            ("deny-findings", json.dumps(unsound_report), 1, 1, "findings"),
            ("deny-findings", json.dumps(vuln_report), 1, 1, "findings"),
            ("deny-findings", "", 2, 2, "tool_error"),
        ]

        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            for idx, (policy, stdout, raw_status, expected_rc, expected_outcome) in enumerate(matrix):
                with self.subTest(idx=idx, policy=policy, expected_outcome=expected_outcome):
                    evidence = root / f"case-{idx}"
                    captured_out = io.StringIO()
                    captured_err = io.StringIO()
                    with (
                        mock.patch.object(
                            module.subprocess,
                            "run",
                            return_value=subprocess.CompletedProcess([], raw_status, stdout, ""),
                        ),
                        contextlib.redirect_stdout(captured_out),
                        contextlib.redirect_stderr(captured_err),
                    ):
                        rc = module.audit([], evidence, policy=policy)
                    self.assertEqual(rc, expected_rc)
                    if expected_rc != 0:
                        self.assertIn("::error", captured_err.getvalue())
                    metadata = json.loads((evidence / "metadata.json").read_text())
                    self.assertEqual(metadata["policy"], policy)
                    self.assertEqual(metadata["outcome"], expected_outcome)

    def test_default_warning_only_human_text_output_emits_no_false_warning_when_clean(self):
        script = pathlib.Path(__file__).with_name("audit_lockfile.py")
        spec = importlib.util.spec_from_file_location("audit_lockfile", script)
        module = importlib.util.module_from_spec(spec)
        with mock.patch.object(sys, "dont_write_bytecode", True):
            spec.loader.exec_module(module)

        for raw_status, expect_warning in ((0, False), (1, True)):
            with self.subTest(raw_status=raw_status):
                captured_out = io.StringIO()
                captured_err = io.StringIO()
                with (
                    mock.patch.object(
                        module.subprocess,
                        "run",
                        return_value=subprocess.CompletedProcess(
                            [], raw_status, "Success: No vulnerable packages found\n", ""
                        ),
                    ),
                    contextlib.redirect_stdout(captured_out),
                    contextlib.redirect_stderr(captured_err),
                ):
                    rc = module.audit([])
                self.assertEqual(rc, 0)
                self.assertEqual("::warning" in captured_err.getvalue(), expect_warning)

    def test_malformed_report_structures_always_fail_closed_without_raising(self):
        script = pathlib.Path(__file__).with_name("audit_lockfile.py")
        spec = importlib.util.spec_from_file_location("audit_lockfile", script)
        module = importlib.util.module_from_spec(spec)
        with mock.patch.object(sys, "dont_write_bytecode", True):
            spec.loader.exec_module(module)

        malformed_reports = [
            {
                "database": {"last-commit": "fixture"},
                "lockfile": {"dependency-count": 1},
                "vulnerabilities": None,
                "warnings": {},
            },
            {
                "database": {"last-commit": "fixture"},
                "lockfile": {"dependency-count": 1},
                "vulnerabilities": {},
                "warnings": {},
            },
            {
                "database": {"last-commit": "fixture"},
                "lockfile": {"dependency-count": 1},
                "vulnerabilities": {"found": "false", "list": []},
                "warnings": {},
            },
            {
                "database": {"last-commit": "fixture"},
                "lockfile": {"dependency-count": 1},
                "vulnerabilities": {"found": True, "list": []},
                "warnings": {},
            },
            {
                "database": {"last-commit": "fixture"},
                "lockfile": {"dependency-count": 1},
                "vulnerabilities": {"found": False, "list": [{"advisory": {"id": "RUSTSEC-2026-0001"}}]},
                "warnings": {},
            },
            {
                "database": {"last-commit": "fixture"},
                "lockfile": {"dependency-count": 1},
                "vulnerabilities": {"found": True, "list": [{"advisory": None}]},
                "warnings": {},
            },
            {
                "database": {"last-commit": "fixture"},
                "lockfile": {"dependency-count": 1},
                "vulnerabilities": {"found": False, "list": []},
                "warnings": None,
            },
            {
                "database": {"last-commit": "fixture"},
                "lockfile": {"dependency-count": 1},
                "vulnerabilities": {"found": False, "list": []},
                "warnings": {"unsound": None},
            },
            {
                "database": {"last-commit": "fixture"},
                "lockfile": {"dependency-count": 1},
                "vulnerabilities": {"found": False, "list": []},
                "warnings": {"yanked": [{"advisory": None, "package": None}]},
            },
            {
                "database": None,
                "lockfile": None,
                "settings": None,
                "vulnerabilities": {"found": False, "list": []},
                "warnings": {},
            },
        ]

        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            for idx, payload in enumerate(malformed_reports):
                raw_json = json.dumps(payload)
                for policy, expected_rc in (
                    ("warning-only", 0),
                    ("deny-vulnerabilities", 2),
                    ("deny-unsound", 2),
                    ("deny-findings", 2),
                ):
                    with self.subTest(idx=idx, policy=policy):
                        evidence = root / f"malformed-{idx}-{policy}"
                        captured_out = io.StringIO()
                        captured_err = io.StringIO()
                        with (
                            mock.patch.object(
                                module.subprocess,
                                "run",
                                return_value=subprocess.CompletedProcess([], 0, raw_json, ""),
                            ),
                            contextlib.redirect_stdout(captured_out),
                            contextlib.redirect_stderr(captured_err),
                        ):
                            rc = module.audit([], evidence, policy=policy)
                            rc_no_evidence = module.audit(["--json"], None, policy=policy)
                        self.assertEqual(rc, expected_rc)
                        self.assertEqual(rc_no_evidence, expected_rc)
                        metadata = json.loads((evidence / "metadata.json").read_text())
                        self.assertEqual(metadata["outcome"], "tool_error")
                        self.assertEqual(metadata["policy"], policy)


if __name__ == "__main__":
    unittest.main()
