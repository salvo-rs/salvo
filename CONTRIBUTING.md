# Contributing to Salvo

Thank you for contributing to Salvo.

## Before You Start

- Search existing issues and pull requests before starting new work.
- Open an issue first for behavior changes, large refactors, or new public APIs.
- Keep pull requests focused. Separate bug fixes, refactors, and documentation changes when possible.

## Development Setup

1. Install the Rust toolchain declared by the workspace `rust-version`.
2. Fork the repository and create a topic branch from `main`.
3. Clone your fork and enter the workspace root.

Salvo and the examples workspace require Rust 1.100 or newer. The MSRV CI job
reads the root workspace declaration and checks the library crates and the
Toasty example with that toolchain. It checks the root workspace with both
default features and all targets and features, including benchmark targets.

```bash
git clone https://github.com/<your-user>/salvo.git
cd salvo
```

## Project Layout

- `crates/` contains the Salvo workspace crates.
- `examples/` contains integration-style examples and sample apps.
- `.github/workflows/` reflects the checks that run in CI.

## Local Checks

Run these commands before opening a pull request:

```bash
cargo +nightly fmt --all -- --check
cargo check --all --bins --examples --tests
cargo +1.100.0 check --workspace --all-targets --all-features
cargo test --all --all-features --no-fail-fast
cargo test --workspace --doc
```

Formatting uses nightly because `rustfmt.toml` contains nightly-only options.

Nightly-only checks used in CI:

```bash
cargo +nightly udeps
cargo +nightly hack check --feature-powerset --depth 1 -Z avoid-dev-deps --exclude-features server --at-least-one-of aws-lc-rs,ring --exclude-no-default-features
```

When your change affects examples, also verify the examples workspace:

```bash
cd examples
cargo check --all --bins --examples --tests
```

## Performance Benchmarks

The `Performance benchmarks` workflow runs the core `router_detect` and
`service_dispatch` Criterion benchmarks on Ubuntu 24.04 with stable Rust. Run it
manually for implementation changes; it also runs when the benchmark sources,
their manifests, or the workflow change. Each run uploads Criterion results,
the resolved lockfile, command output, and Git, compiler, runner image, and CPU
metadata, including available diagnostics when the job fails.

Run the same measurements locally with:

```bash
cargo +1.100.0 bench -p salvo_core --bench router_detect --bench service_dispatch -- --noplot --sample-size 20 --warm-up-time 1 --measurement-time 2
```

For a quick correctness smoke check without a release build, use:

```bash
cargo +1.100.0 bench --profile dev -p salvo_core --bench router_detect --bench service_dispatch -- --test
```

Smoke checks execute each scenario without collecting performance measurements.
The workflow records measurements without enforcing a regression threshold.
The runtime-cost workflow also compares identical fixtures on the same runner
against the PR base or previous push commit and publishes a matched-workload
summary. For manual runs, select the `baseline` input explicitly when `HEAD^`
is not the intended comparison. See `benchmarks/runtime-costs/README.md`.
Compare results from equivalent hardware and toolchains; hosted runner timing
varies between runs, and a single run does not establish a performance change.

## Coding Guidelines

- Follow the existing crate naming, feature flag, and API style.
- Prefer additive changes over breaking public API changes.
- Add or update tests when behavior changes.
- Update README files, crate docs, or examples when user-facing behavior changes.
- Keep feature-gated code compile-tested for both enabled and disabled states.

### Crate And Package Names

Treat already published crate names as stable public API. Do not rename existing
crates.io packages just to make spelling visually consistent.

Use these terms consistently:

| Term | Example | Rule |
|------|---------|------|
| crates.io package name | `salvo-core`, `salvo_core`, `salvo-csrf` | Keep the published spelling for existing packages. Prefer hyphenated names for new packages unless the crates.io normalized name would collide with an existing package. |
| Rust crate identifier | `salvo_core`, `salvo_csrf` | Use the identifier exposed to Rust code, which must use underscores. |
| Cargo dependency key | `salvo_core`, `salvo-csrf` | Preserve existing keys when they affect public feature names or downstream configuration. Normalize only when the key is private to the workspace. |

For new workspace crates, prefer a hyphenated package name and an underscored
Rust crate identifier. Historical packages such as `salvo_core`,
`salvo_extra`, and `salvo_macros` remain compatibility exceptions.

### Builder Method Naming

Salvo follows the conventional Rust API split between *constructors* and
*chained setters*. Use the `with_*` prefix **only** for associated functions
that construct a value with a specific input — never for chained setters that
take and return `self`.

| Style | Example | When |
|-------|---------|------|
| `Type::with_foo(foo) -> Self` | `Router::with_path("/")`, `Depot::with_capacity(8)`, `Vec::with_capacity` | An *associated function* that builds a fresh value pre-configured with a required input. |
| `self.foo(value) -> Self` | `Router::new().path("/").host("example.com")` | A *method* on an existing value that sets one field and returns `self` for chaining. |
| `self.foo(&mut self, value) -> &mut Self` | rarely used; only when chained setters must keep the binding alive | Reserve for niche cases — the consuming-`self` variant above is preferred. |

This avoids the ambiguity in `Tus::new().with_store(...)`: readers cannot tell
from the name whether `with_store` constructs or mutates. Do not add new
chained setters that use the `with_` prefix.

## Documentation And Message Style

- Prefer compile-checked examples over `ignore` blocks. Use `no_run` when the snippet needs a real network listener or other runtime setup but should still compile.
- Keep examples aligned with the current API surface. If an example needs too much placeholder context, simplify it instead of leaving stale code in docs.
- Write custom error, log, `panic!`, and `expect!` messages in the same style used across the Rust ecosystem: sentence starts lowercase and normally has no trailing period.
- Prefer direct, grammatical wording that explains what is missing or why the operation failed.
- Do not mechanically rewrite standardized protocol text such as HTTP reason phrases, RFC terms, or other externally defined wire-format strings.

### Timeout And Filesystem Boundaries

When changing timeout code or documentation, identify the phase being bounded: handler
processing, connection establishment, request headers, request-body gaps, response-body
production, transport inactivity, or total stream lifetime. Test stalled headers and stalled
body frames separately. Include a legitimate long-stream case such as SSE, and distinguish
body-production observations from socket delivery. A timeout around a handler future does
not continue after it returns a streaming response.

For static-file containment changes, distinguish fixed symlink/junction escapes from
concurrent filesystem replacement. Canonical-path checks reject a fixed outside-root
target but do not make a later path-based open atomic. A race requires an actor able to
rename relevant directories or create/switch links; ordinary file upload access alone
does not establish that capability. Keep served roots and their ancestors outside untrusted
rename/link control, and document that assumption. Tests for a pre-existing escape link
must not be presented as proof against concurrent replacement.

## Pull Requests

- Explain the motivation, scope, and user-visible impact.
- Link the relevant issue when one exists.
- Call out breaking changes, MSRV changes, or feature-flag changes explicitly.
- Include follow-up work separately instead of bundling unrelated cleanup.

## Release Notes

If your change should appear in release notes, add a short summary to the repository root `CHANGELOG.md` under `Unreleased`.

## Reporting Security Issues

Do not open a public issue for security vulnerabilities. Follow the process in `SECURITY.md`.
