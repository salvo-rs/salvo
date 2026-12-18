#!/usr/bin/env python3
"""Verify that advisory benchmarks only trigger automatically on benchmark harness edits."""

import fnmatch
import pathlib
import unittest

import yaml


def _matches(path: str, pattern: str) -> bool:
    if pattern.endswith("/**"):
        prefix = pattern[:-3]
        if "*" in prefix:
            parts = path.split("/")
            pat_parts = prefix.split("/")
            return len(parts) > len(pat_parts) and all(
                fnmatch.fnmatchcase(p, pat) for p, pat in zip(parts, pat_parts)
            )
        return path.startswith(prefix + "/")
    return fnmatch.fnmatchcase(path, pattern)


class PerformancePathsTests(unittest.TestCase):
    def test_benchmark_changes_trigger_and_normal_crate_edits_do_not(self):
        workflow = pathlib.Path(__file__).parents[1] / "workflows" / "benchmarks.yml"
        config = yaml.load(workflow.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
        self.assertIn("workflow_dispatch", config["on"])
        self.assertIn("schedule", config["on"])
        for event in ("pull_request", "push"):
            patterns = config["on"][event]["paths"]
            for path in (
                "crates/core/benches/router_detect.rs",
                "crates/cache/benches/cache_headers.rs",
                "benchmarks/measure_runtime_costs.py",
                ".github/workflows/benchmarks.yml",
                ".github/scripts/test_performance_paths.py",
            ):
                with self.subTest(event=event, should_match=True, path=path):
                    self.assertTrue(
                        any(_matches(path, pat) for pat in patterns),
                        f"{event} should run benchmarks for {path}",
                    )
            for path in (
                "Cargo.toml",
                "crates/core/src/routing/router.rs",
                "crates/oapi/Cargo.toml",
                "README.md",
            ):
                with self.subTest(event=event, should_match=False, path=path):
                    self.assertFalse(
                        any(_matches(path, pat) for pat in patterns),
                        f"{event} must not run advisory benchmarks on unrelated path {path}",
                    )


if __name__ == "__main__":
    unittest.main()
