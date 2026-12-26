"""Check date/time schemas from an isolated consumer of the Salvo facade."""
import json
from pathlib import Path
import subprocess

root = Path(__file__).resolve().parents[2]
metadata = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=root, text=True
))
fixture = Path(metadata["target_directory"]) / "datetime-schema-contracts"
(fixture / "src").mkdir(parents=True, exist_ok=True)
(fixture / "Cargo.toml").write_text(f"""
[package]
name = "datetime-schema-contracts"
version = "0.0.0"
edition = "2024"
publish = false

[workspace]

[features]
preset = ["salvo/oapi-preset", "dep:jiff"]
jiff = ["salvo-oapi/jiff", "dep:jiff"]
legacy = ["salvo-oapi/chrono", "salvo-oapi/time", "dep:chrono", "dep:time"]

[dependencies]
salvo = {{ path = {json.dumps(str(root / "crates/salvo"))}, features = ["oapi", "rate-limiter"] }}
salvo-oapi = {{ path = {json.dumps(str(root / "crates/oapi"))}, default-features = false }}
chrono = {{ version = "0.4", optional = true }}
time = {{ version = "0.3", optional = true }}
jiff = {{ version = "1", optional = true }}
""", encoding="utf-8")
(fixture / "src/main.rs").write_text("""
use salvo::rate_limiter::BasicQuota;

fn schema<T: salvo::oapi::ToSchema>() {}

fn main() {
    schema::<String>();
    let _ = BasicQuota::set_seconds(100, 30);
    #[cfg(any(feature = "preset", feature = "jiff"))]
    {
        schema::<jiff::Timestamp>();
        schema::<jiff::civil::DateTime>();
        let _ = BasicQuota::new(100, jiff::SignedDuration::from_secs(30));
    }
    #[cfg(feature = "legacy")]
    {
        schema::<chrono::NaiveDate>();
        schema::<time::OffsetDateTime>();
    }
}
""", encoding="utf-8")

for features in ("", "preset", "jiff", "preset,legacy"):
    args = ["--features", features] if features else []
    subprocess.run(["cargo", "check", *args], cwd=fixture, check=True)
