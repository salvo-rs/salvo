#!/usr/bin/env python3
"""Audit a lockfile, preserving warning-only policy by default with opt-in blocking gates."""

import argparse
import datetime
import hashlib
import json
import pathlib
import shutil
import subprocess
import sys

POLICIES = (
    "warning-only",
    "deny-vulnerabilities",
    "deny-unsound",
    "deny-findings",
)


def classify_report(stdout, status):
    try:
        report = json.loads(stdout)
    except (ValueError, TypeError):
        report = {}
    if not isinstance(report, dict):
        report = {}
    complete = status in (0, 1) and all(
        key in report for key in ("database", "lockfile", "vulnerabilities", "warnings")
    )
    vulnerabilities = report.get("vulnerabilities", {})
    if not isinstance(vulnerabilities, dict):
        vulnerabilities = {}
    warnings = report.get("warnings", {})
    if not isinstance(warnings, dict):
        warnings = {}
    vuln_list = vulnerabilities.get("list", [])
    has_vulnerabilities = bool(vulnerabilities.get("found") or vuln_list)
    has_unsound = bool(warnings.get("unsound"))
    has_warnings = any(warnings.values())
    has_findings = bool(has_vulnerabilities or has_warnings)
    outcome = ("findings" if has_findings else "clean") if complete else "tool_error"
    if status != 0 and not has_findings:
        outcome = "tool_error"
    return report, outcome, has_vulnerabilities, has_unsound, has_findings


def audit(arguments, evidence_dir=None, policy="warning-only"):
    if policy not in POLICIES:
        raise ValueError(f"unsupported audit policy: {policy}")
    command = ["cargo", "audit", "--deny", "unsound", *arguments]
    if (evidence_dir is not None or policy != "warning-only") and "--json" not in command:
        command.append("--json")
    json_requested = "--json" in command
    try:
        result = subprocess.run(command, check=False, text=True, capture_output=True)
        stdout, stderr, status = result.stdout, result.stderr, result.returncode
    except OSError as error:
        stdout, stderr, status = "", str(error) + "\n", None
    sys.stdout.write(stdout)
    sys.stderr.write(stderr)

    outcome = None
    has_vulnerabilities = False
    has_unsound = False
    has_findings = False
    if json_requested:
        _, outcome, has_vulnerabilities, has_unsound, has_findings = classify_report(
            stdout, status
        )
    elif status is None:
        outcome = "tool_error"
    if evidence_dir is not None:
        try:
            outcome = save_evidence(
                pathlib.Path(evidence_dir),
                command,
                arguments,
                stdout,
                stderr,
                status,
                policy=policy,
            )
        except OSError as error:
            outcome = "tool_error"
            print(
                f"::warning title=Audit evidence::Could not save audit evidence: {error}",
                file=sys.stderr,
            )

    if policy == "warning-only":
        if status != 0 or outcome == "tool_error":
            print(
                "::warning title=Dependency audit::cargo audit reported dependency "
                "advisories or could not complete. Review the audit output; "
                "this warning does not block Salvo releases.",
                file=sys.stderr,
            )
        return 0

    if outcome == "tool_error":
        print(
            f"::error title=Dependency audit::cargo audit could not produce a complete "
            f"report under {policy} policy.",
            file=sys.stderr,
        )
        return 2

    blocked = (
        (policy == "deny-vulnerabilities" and has_vulnerabilities)
        or (policy == "deny-unsound" and (has_vulnerabilities or has_unsound))
        or (policy == "deny-findings" and has_findings)
    )
    if blocked:
        print(
            f"::error title=Dependency audit::cargo audit reported blocking dependency "
            f"findings under {policy} policy.",
            file=sys.stderr,
        )
        return 1

    if has_findings:
        print(
            f"::warning title=Dependency audit::cargo audit reported non-blocking "
            f"warnings under {policy} policy.",
            file=sys.stderr,
        )
    return 0


def save_evidence(
    directory,
    command,
    arguments,
    stdout,
    stderr,
    status,
    policy="warning-only",
):
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "audit.json").write_text(stdout, encoding="utf-8")
    (directory / "audit.stderr.log").write_text(stderr, encoding="utf-8")
    report, outcome, _, _, _ = classify_report(stdout, status)
    vulnerabilities = report.get("vulnerabilities", {})
    warnings = report.get("warnings", {})
    if "--file" in arguments and arguments.index("--file") + 1 < len(arguments):
        lockfile = pathlib.Path(arguments[arguments.index("--file") + 1])
    else:
        lockfile = pathlib.Path(
            next(
                (arg.split("=", 1)[1] for arg in arguments if arg.startswith("--file=")),
                "Cargo.lock",
            )
        )
    lock_hash = None
    if lockfile.is_file():
        lock_hash = hashlib.sha256(lockfile.read_bytes()).hexdigest()
        shutil.copyfile(lockfile, directory / "Cargo.lock")
    metadata = {
        "recorded_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "outcome": outcome,
        "raw_exit_code": status,
        "policy": policy,
        "command": command,
        "lockfile": str(lockfile),
        "lockfile_sha256": lock_hash,
        "database": report.get("database"),
        "ignored_advisories": report.get("settings", {}).get("ignore", []),
        "dependency_count": report.get("lockfile", {}).get("dependency-count"),
        "advisories": [entry["advisory"]["id"] for entry in vulnerabilities.get("list", [])],
        # cargo-audit yanked warnings have no advisory. Retain the package
        # diagnostic rather than treating a valid report as a tool failure.
        "warnings": {
            kind: [
                entry["advisory"]["id"]
                if entry.get("advisory")
                else {"package": entry.get("package"), "kind": entry.get("kind", kind)}
                for entry in entries
            ]
            for kind, entries in warnings.items()
        },
    }
    (directory / "metadata.json").write_text(
        json.dumps(metadata, indent=2) + "\n", encoding="utf-8"
    )
    return outcome


if __name__ == "__main__":
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--evidence-dir")
    parser.add_argument("--policy", choices=POLICIES, default="warning-only")
    options, forwarded = parser.parse_known_args()
    raise SystemExit(audit(forwarded, options.evidence_dir, options.policy))
