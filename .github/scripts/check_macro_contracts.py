"""Compile a renamed downstream consumer and validate its generated OpenAPI document."""
import argparse
import copy
import json
from pathlib import Path
import subprocess

from jsonschema import Draft202012Validator


def check_semantics(document):
    def walk(value):
        if isinstance(value, dict):
            ref = value.get("$ref")
            if isinstance(ref, str) and ref.startswith("#/"):
                target = document
                for token in ref[2:].split("/"):
                    target = target[token.replace("~1", "/").replace("~0", "~")]
            for child in value.values():
                walk(child)
        elif isinstance(value, list):
            for child in value:
                walk(child)
    walk(document)
    for parameter in document["paths"]["/contract"]["get"]["parameters"]:
        assert not ("example" in parameter and "examples" in parameter)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--offline", action="store_true")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=root, text=True))
    target = Path(metadata["target_directory"]).resolve()
    fixture = (target / "downstream-macro-contract").resolve()
    assert fixture.is_relative_to(target)
    (fixture / "src").mkdir(parents=True, exist_ok=True)
    manifest = '''[package]
name = "downstream-macro-contract"
version = "0.0.0"
edition = "2024"
publish = false
[workspace]
[dependencies]
renamed_framework = { package = "salvo_core", path = CORE_PATH, default-features = false, features = ["test"] }
renamed_api = { package = "salvo-oapi", path = OAPI_PATH }
renamed_craft = { package = "salvo-craft", path = CRAFT_PATH }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
'''.replace("CORE_PATH", json.dumps(str(root / "crates/core"))).replace("OAPI_PATH", json.dumps(str(root / "crates/oapi"))).replace("CRAFT_PATH", json.dumps(str(root / "crates/craft")))
    (fixture / "Cargo.toml").write_text(manifest, encoding="utf-8")
    source = (root / ".github/fixtures/macro_contract.rs").read_text(encoding="utf-8")
    (fixture / "src/main.rs").write_text(source, encoding="utf-8")
    common = ["--manifest-path", str(fixture / "Cargo.toml")]
    if args.offline:
        common.append("--offline")
    result = subprocess.run(["cargo", "run", "--quiet", *common], cwd=root, text=True, capture_output=True)
    (fixture / "compile-pass.log").write_text(result.stderr, encoding="utf-8")
    if result.returncode:
        raise RuntimeError(result.stderr)
    document = json.loads(result.stdout)
    (fixture / "openapi.json").write_text(json.dumps(document, indent=2), encoding="utf-8")
    schema = json.loads((root / ".github/schemas/openapi-3.1.json").read_text(encoding="utf-8"))
    validator = Draft202012Validator(schema)
    validator.validate(document)
    # Independent standard constraints must reject known-invalid representations.
    for invalid in ("schema_and_content", "two_header_media_types"):
        bad = copy.deepcopy(document)
        operation = bad["paths"]["/contract"]["get"]
        if invalid == "schema_and_content":
            operation["parameters"][0]["schema"] = {"type":"string"}
        else:
            operation["responses"]["200"]["headers"]["x-contract"]["content"]["text/plain"] = {}
        if validator.is_valid(bad):
            raise AssertionError(f"standard schema unexpectedly accepted {invalid}")
    # These textual cross-object requirements are not encoded in the schema.
    check_semantics(document)
    for invalid in ("dangling_reference", "example_and_examples"):
        bad = copy.deepcopy(document)
        parameter = bad["paths"]["/contract"]["get"]["parameters"][0]
        if invalid == "dangling_reference":
            parameter["content"]["application/json"]["schema"] = {"$ref":"#/components/schemas/missing"}
        else:
            parameter.update(example="x", examples={"named":{"value":"x"}})
        try:
            check_semantics(bad)
        except (AssertionError, KeyError):
            pass
        else:
            raise AssertionError(f"semantic contract unexpectedly accepted {invalid}")
    cases = [
        (
            'use renamed_framework::prelude::*;\n#[derive(serde::Deserialize, Extractible)]\nstruct Bad {\n    #[serde(flatten)]\n    value: std::collections::HashMap<String, String>,\n}\nfn main() {}\n',
            '`#[serde(flatten)]` is not supported',
            5,
        ),
        (
            'struct Generic<T>(T);\n#[renamed_api::endpoint]\nimpl<T> Generic<T> {\n    async fn run() {}\n}\nfn main() {}\n',
            'does not support generic `impl` blocks',
            3,
        ),
        (
            '#[derive(Clone)]\nstruct Svc;\n#[renamed_craft::craft]\nimpl Svc {\n    #[craft(endpoint(status_codes(999)))]\n    pub async fn bad(&self) -> &\'static str { "no" }\n}\nfn main() {}\n',
            'invalid HTTP status code `999`',
            5,
        ),
        (
            '#[derive(Clone)]\nstruct Svc;\n#[renamed_craft::craft]\nimpl Svc {\n    #[craft(handler)]\n    #[craft(endpoint)]\n    pub async fn dup(&self) -> &\'static str { "no" }\n}\nfn main() {}\n',
            'duplicate `#[craft(...)]` attribute on method',
            6,
        ),
        (
            '#[derive(Clone)]\nstruct Svc;\n#[renamed_craft::craft]\nimpl Svc {\n    #[craft(handler(unexpected))]\n    pub async fn bad_args(&self) -> &\'static str { "no" }\n}\nfn main() {}\n',
            '`#[craft(handler)]` does not accept arguments',
            5,
        ),
    ]
    try:
        for index, (code, expected, expected_line) in enumerate(cases):
            (fixture / "src/main.rs").write_text(code, encoding="utf-8")
            result = subprocess.run(
                ["cargo", "check", "--message-format=json", *common],
                cwd=root,
                text=True,
                capture_output=True,
            )
            (fixture / f"compile-fail-{index}.log").write_text(
                result.stdout + "\n" + result.stderr,
                encoding="utf-8",
            )
            assert result.returncode, f"case {index} unexpectedly compiled"
            matched_span = False
            rendered = []
            for raw_line in result.stdout.splitlines():
                if not raw_line.startswith("{"):
                    continue
                payload = json.loads(raw_line)
                if payload.get("reason") != "compiler-message":
                    continue
                msg = payload["message"]
                if msg.get("level") != "error":
                    continue
                rendered.append(msg.get("rendered", ""))
                if expected in msg.get("message", "") or expected in msg.get("rendered", ""):
                    for span in msg.get("spans", []):
                        if span.get("file_name", "").endswith("main.rs") and span.get("line_start") == expected_line:
                            matched_span = True
            assert matched_span, (
                f"case {index} missing diagnostic {expected!r} at line {expected_line}:\n"
                + "\n".join(rendered)
            )
    finally:
        (fixture / "src/main.rs").write_text(source, encoding="utf-8")
    print(f"Renamed consumer, standard document constraints and {len(cases)} span-verified compile-fail diagnostics passed; evidence: {fixture}")


if __name__ == "__main__":
    main()
