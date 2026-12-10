## Summary

- What does this change do and why?

## Checks

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] Preserves `#![forbid(unsafe_code)]` across all workspace crates
