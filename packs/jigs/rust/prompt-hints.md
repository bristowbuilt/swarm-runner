### Rust
- To run the checks by hand: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
- Library and production code returns typed `Result` errors (`thiserror`). No `unwrap()`, `expect()`, `panic!()`, `todo!()` or `dbg!()`, and no `#[allow(...)]` without `reason = "..."`.
- PDD layer 1: seeded `proptest` invariants in `tests/pdd_invariants.rs`.
- PDD layer 3, only with `[project] mutation_testing = true`: mutation tests limited to the diff with `cargo mutants --in-diff <diff>`.
