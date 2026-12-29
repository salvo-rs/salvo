# Clippy policy

CI runs Clippy (rather than only installing the component) on the full workspace,
all targets and all features on Rust 1.100.0. The separate MSRV job remains responsible
for Rust 1.100 compatibility. Update the lint toolchain deliberately so new compiler
diagnostics can be reviewed together with the existing warning baseline.

The hard gate enforces all zero-baseline correctness, concurrency, safety, and
idiom lints declared in `[workspace.lints]` across `--workspace --all-targets
--all-features` (including `await_holding_lock`, `if_let_mutex`, `future_not_send`,
`dbg_macro`, `todo`, `exit`, `mem_forget`, `redundant_clone`, `implicit_clone`,
`manual_let_else`, `single_match_else`, `uninlined_format_args`, and
`rustdoc::broken_intra_doc_links`, among 32 total enforced lints). Remaining
style/test lints (such as `unwrap_used` in tests) stay visible and retained as
JSONL/stderr artifacts rather than blanket-allowed.

The artifact includes the exact commit, compiler/Clippy version, resolved lockfile,
structured diagnostics and stderr. Local reproduction:

```sh
cargo clippy --workspace --all-targets --all-features -- \
  -D clippy::await_holding_lock -D clippy::if_let_mutex -D clippy::future_not_send \
  -D clippy::dbg_macro -D clippy::todo -D clippy::exit -D clippy::mem_forget \
  -D clippy::redundant_clone -D clippy::implicit_clone -D clippy::manual_let_else \
  -D clippy::single_match_else -D clippy::uninlined_format_args \
  -D rustdoc::broken_intra_doc_links
```
