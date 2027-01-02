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


def _is_non_empty_str(value):
    return isinstance(value, str) and bool(value.strip())


def classify_report(stdout, status):
    try:
        parsed = json.loads(stdout)
    except (ValueError, TypeError):
        parsed = None

    if not isinstance(parsed, dict):
        return {}, "tool_error", False, False, False, [], {}

    database = parsed.get("database")
    lockfile = parsed.get("lockfile")
    settings = parsed.get("settings")
    vulnerabilities = parsed.get("vulnerabilities")
    warnings = parsed.get("warnings")

    schema_valid = (
        status in (0, 1)
        and isinstance(database, dict)
        and isinstance(lockfile, dict)
        and (
            "dependency-count" not in lockfile
            or (
                isinstance(lockfile["dependency-count"], int)
                and not isinstance(lockfile["dependency-count"], bool)
                and lockfile["dependency-count"] >= 0
            )
        )
        and (
            settings is None
            or (
                isinstance(settings, dict)
                and (
                    "ignore" not in settings
                    or (
                        isinstance(settings["ignore"], list)
                        and all(_is_non_empty_str(item) for item in settings["ignore"])
                    )
                )
            )
        )
        and isinstance(vulnerabilities, dict)
        and isinstance(vulnerabilities.get("found"), bool)
        and isinstance(vulnerabilities.get("list"), list)
        and isinstance(warnings, dict)
    )

    advisory_ids = []
    if isinstance(vulnerabilities, dict) and isinstance(vulnerabilities.get("list"), list):
        for entry in vulnerabilities["list"]:
            advisory = entry.get("advisory") if isinstance(entry, dict) else None
            advisory_id = advisory.get("id") if isinstance(advisory, dict) else None
            if _is_non_empty_str(advisory_id):
                advisory_ids.append(advisory_id)
            else:
                schema_valid = False

    if schema_valid and vulnerabilities["found"] != bool(advisory_ids):
        schema_valid = False

    normalized_warnings = {}
    has_unsound = False
    if isinstance(warnings, dict):
        for kind, entries in warnings.items():
            if not _is_non_empty_str(kind) or not isinstance(entries, list):
                schema_valid = False
                continue
            normalized_entries = []
            for entry in entries:
                if not isinstance(entry, dict):
                    schema_valid = False
                    continue
                advisory = entry.get("advisory")
                if advisory is not None:
                    advisory_id = advisory.get("id") if isinstance(advisory, dict) else None
                    if _is_non_empty_str(advisory_id):
                        normalized_entries.append(advisory_id)
                    else:
                        schema_valid = False
                else:
                    package = entry.get("package")
                    entry_kind = entry.get("kind", kind)
                    if (
                        isinstance(package, dict)
                        and _is_non_empty_str(package.get("name"))
                        and _is_non_empty_str(entry_kind)
                    ):
                        normalized_entries.append({"package": package, "kind": entry_kind})
                    else:
                        schema_valid = False
            normalized_warnings[kind] = normalized_entries
            if kind == "unsound" and normalized_entries:
                has_unsound = True

    if not schema_valid:
        return parsed, "tool_error", False, False, False, advisory_ids, normalized_warnings

    has_vulnerabilities = bool(vulnerabilities["found"] or advisory_ids)
    has_warnings = any(bool(entries) for entries in normalized_warnings.values())
    has_findings = bool(has_vulnerabilities or has_warnings)
    if status != 0 and not has_findings:
        return parsed, "tool_error", False, False, False, advisory_ids, normalized_warnings

    outcome = "findings" if has_findings else "clean"
    return (
        parsed,
        outcome,
        has_vulnerabilities,
        has_unsound,
        has_findings,
        advisory_ids,
        normalized_warnings,
    )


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
        _, outcome, has_vulnerabilities, has_unsound, has_findings, _, _ = classify_report(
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
    report, outcome, _, _, _, advisory_ids, normalized_warnings = classify_report(stdout, status)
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
    database = report.get("database") if isinstance(report.get("database"), dict) else None
    settings = report.get("settings") if isinstance(report.get("settings"), dict) else {}
    raw_ignore = settings.get("ignore")
    ignored_advisories = raw_ignore if isinstance(raw_ignore, list) else []
    lockfile_meta = report.get("lockfile") if isinstance(report.get("lockfile"), dict) else {}
    raw_dep_count = lockfile_meta.get("dependency-count")
    dependency_count = (
        raw_dep_count
        if isinstance(raw_dep_count, int) and not isinstance(raw_dep_count, bool)
        else None
    )
    metadata = {
        "recorded_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "outcome": outcome,
        "raw_exit_code": status,
        "policy": policy,
        "command": command,
        "lockfile": str(lockfile),
        "lockfile_sha256": lock_hash,
        "database": database,
        "ignored_advisories": ignored_advisories,
        "dependency_count": dependency_count,
        "advisories": advisory_ids,
        # cargo-audit yanked warnings have no advisory. Retain the package
        # diagnostic rather than treating a valid report as a tool failure.
        "warnings": normalized_warnings,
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
