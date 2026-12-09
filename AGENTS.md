# AGENTS.md

## Project
`skillc` — pure-Rust Trace-JIT compiler from MCP agent tool trajectories to WebAssembly.
Full architecture lives in `docs/skillc_full_architecture_master_plan.md`. Read only the section relevant to the current task.

## Commands
- Check: `cargo check --workspace`
- Test: `cargo test --workspace`
- Lint: `cargo clippy --workspace --all-targets -- -D warnings`

## Rules
- Work on ONE crate or milestone at a time. Do not implement v1.0/cloud features unless explicitly asked.
- Pure Rust only. No shell scripts, no Python/Node build steps, no shelling out to `rustc` at runtime.
- Never leave `todo!()`, `unimplemented!()`, or mocked-out core logic.
- After every edit, run `cargo test --workspace` and `cargo clippy` and fix all errors before finishing.
- Never touch the sibling `spare/` directory; it is an unrelated project.
