### Rust
- Return typed `Result` errors. Never use `unwrap()`, `expect()`, `panic!`, `todo!` or `dbg!` in library or production code. Give each lint allowance a `reason`.
- Check wire changes against Serde names, defaults and `deny_unknown_fields` on both sides.

#### Checks only
- Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`. Enable relevant features and test targets.
- Use seeded `proptest` for relevant invariants when configured. Run `cargo mutants` only on the diff and only when `mutation_testing = true`.
