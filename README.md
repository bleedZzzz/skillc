<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/banner-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/banner-light.svg" />
    <img src="docs/banner-dark.svg" alt="skillc — trace-JIT compiler for MCP agent tool trajectories" width="100%" />
  </picture>
</p>

<p align="center">
  <a href="https://github.com/bleedZzzz/skillc/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/bleedZzzz/skillc/ci.yml?branch=main&style=flat-square&label=ci&labelColor=1a1b26" alt="CI status" /></a>
  <a href="https://github.com/bleedZzzz/skillc/releases/tag/v0.1.0"><img src="https://img.shields.io/github/v/release/bleedZzzz/skillc?style=flat-square&label=release&labelColor=1a1b26&color=7aa2f7" alt="Release v0.1.0" /></a>
  <img src="https://img.shields.io/badge/unsafe-forbidden-10b981?style=flat-square&labelColor=1a1b26" alt="unsafe forbidden" />
  <img src="https://img.shields.io/badge/sandbox-wasmtime-6366f1?style=flat-square&labelColor=1a1b26" alt="wasmtime sandbox" />
  <a href="LICENSE"><img 
src="https://m8ven.ai/badge/mcp/bleedzzzz-skillc-u6y2xk?v=d9c34c5324fa52ff8231c2e6d62bef60)](https://m8ven.ai/mcp/bleedzzzz-skillc-u6y2xk?s=readme" /></a>
src="https://img.shields.io/badge/license-MIT-3b82f6?style=flat-square&labelColor=1a1b26" alt="MIT license" /></a>
</p>

<p align="center">
  <strong>Pure-Rust trace-JIT compiler for MCP agent tool trajectories.</strong><br />
  <code>skillc</code> wiretaps repeated multi-step tool chains, verifies exact replay equivalence, and compiles them in memory into sandboxed WebAssembly fast paths with fail-closed schema guards.
</p>

<p align="center">
  <a href="#overview">Overview</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#quickstart">Quickstart</a> ·
  <a href="#security">Security</a> ·
  <a href="#crates">Crates</a>
</p>

---

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/flow-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="docs/flow-light.svg" />
    <img src="docs/flow-dark.svg" alt="skillc pipeline from Wiretap Proxy to Wasmtime Sandbox, latency benchmark, and schema drift guard" width="880" />
  </picture>
</p>

<details>
<summary>View raw <code>skillc demo</code> terminal output</summary>

```text
skillc demo — watch MCP tool trajectories compile into WebAssembly
store: <temporary directory>\skills.redb (temp redb)

Run 1 — wiretapped: github-mcp__create_issue -> postgres-mcp__insert_row -> slack-mcp__post_message
  trace committed: cluster run 1/3 recorded (no promotion yet)
Run 2 — wiretapped: github-mcp__create_issue -> postgres-mcp__insert_row -> slack-mcp__post_message
  trace committed: cluster run 2/3 recorded (no promotion yet)
Run 3 — wiretapped: github-mcp__create_issue -> postgres-mcp__insert_row -> slack-mcp__post_message
  LIVE JIT PROMOTION on run 3:
  structural hash : 94c8fb4bdb01c98763b628fab71dbd658eec387c5e5f64b79ac45a03359445f7
  wasm hash       : 06633f9a583308b4814b681bbf296df629bf31f8767156d9491bcb5896b643fe (blake3)
  wasm size       : 724 bytes
  capability allowlist (minimal, derived from the IR):
    github-mcp/create_issue
    postgres-mcp/insert_row
    slack-mcp/post_message
  verified runs   : 3
  advertised tool : skillc__94c8fb4bdb01

Run 4 — cold vs warm wasmtime timing benchmark of skillc__94c8fb4bdb01 (isolated mock counters):
  virtual tool call via the proxy fast path: {"ok":true,"ts":"ts-4"}
  cold  (engine + Cranelift compile + execute):  38.50 ms   fuel 4162
  warm  (cached CompiledSkill, execute only)  :    423 µs   fuel 4162
  the warm path is 91.1x faster than the cold path
  real tool calls executed (warm timing run, isolated counters):
    1. github-mcp/create_issue {"labels":["bug"],"title":"Fix login 4"}
    2. postgres-mcp/insert_row {"author":"user4@acme.com","issue_id":404}
    3. slack-mcp/post_message {"channel":"#deploys","text":"deploy note 4"}
  result: {"ok":true,"ts":"ts-bench"}

Run 5 — schema drift (upstream now returns a string issue_id):
  guard deopt (clean, structured — no crash, no RPC error):
    skill deoptimized: step 0 output at $.issue_id is no longer Number
  upstream calls during run 5: github-mcp 1, postgres-mcp 0, slack-mcp 0
  -> steps 1-2 never ran: the guard fired right after step 0

done — promoted skills: 1 | fast-path hits: 1 | clean deopts: 1 | proxy cache: 1 compiled skill(s), 724 bytes
```

</details>

## Overview

`skillc` sits between an MCP client and upstream MCP servers over stdio JSON-RPC. When a recurring trajectory matches across runs, the miner lifts literals into symbolic dataflow, emits a compact `.wasm` module purely in memory (`wasm-encoder`), verifies exact trace equivalence by replay, and seals the artifact in `redb` with BLAKE3 integrity checks.

> **Experimental (`v0.1.0`):** Verification proves exact replay equivalence over recorded traces rather than full semantic equivalence on unseen inputs. `IrOp::FormatString` is supported in IR/codegen but not yet synthesized by the miner, and proxy session state is single-process.

## Architecture

```mermaid
%%{init: {"theme": "base", "themeVariables": {"primaryColor": "#1a1b26", "primaryTextColor": "#c0caf5", "primaryBorderColor": "#7aa2f7", "lineColor": "#7dcfff", "secondaryColor": "#24283b", "tertiaryColor": "#16161e", "edgeLabelBackground": "#16161e", "fontFamily": "ui-monospace, SFMono-Regular, Menlo, monospace"}}}%%
flowchart LR
    C[MCP Client] --> P[skillc-proxy]
    P --> M[skillc-miner]
    M --> G[skillc-codegen]
    G --> V[skillc-verify]
    V --> S[skillc-store · redb]
    S --> R[skillc-runtime · wasmtime]
    R --> P
    P -. wiretapped calls .-> U[Upstream MCP Servers]
    R -. sandboxed calls .-> U
```

## Quickstart

Run the self-contained Trace-JIT demo (no API keys or external servers required):

```sh
cargo run -p skillc-cli -- demo
```

<details>
<summary>Development &amp; verification commands</summary>

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

</details>

## Security

- **`#![forbid(unsafe_code)]` workspace-wide** — every crate, including IR codegen and the Wasmtime host bridge, compiles with zero `unsafe`.
- **Zero WASI / ambient authority** — modules receive no filesystem, sockets, or clock; host access goes strictly through `skillc_codegen::abi` JSON handle calls.
- **IR-derived minimal allowlists** — execution capability is restricted to the exact `server/tool` pairs recorded in the persisted skill and cannot be widened by callers.
- **Defense-in-depth resource caps** — fuel metering, a 4 MiB linear-memory ceiling (`StoreLimitsBuilder`), and host-side handle count/byte budgets.
- **Fail-closed BLAKE3 & framing** — every read re-verifies the stored Wasm digest, stdio framing enforces bounded lines (`1 MiB` client / `16 MiB` upstream), and schema-drift guards deoptimize cleanly before downstream steps run.

## Crates

| Crate | Responsibility |
| :--- | :--- |
| [`skillc-ir`](crates/skillc-ir) | Typed SSA workflow IR (forward-only block DAG) with dominance validation. |
| [`skillc-miner`](crates/skillc-miner) | Trace normalization: literal lifting, structural BLAKE3 hashing, IR synthesis. |
| [`skillc-codegen`](crates/skillc-codegen) | Pure-Rust in-memory IR-to-Wasm emitter (`wasm-encoder`) and host ABI contract. |
| [`skillc-verify`](crates/skillc-verify) | Promotion gate requiring 100% sandboxed replay call, argument, and output equivalence. |
| [`skillc-store`](crates/skillc-store) | Embedded `redb` persistence for traces and skills with fail-closed BLAKE3 checks. |
| [`skillc-runtime`](crates/skillc-runtime) | Sandboxed Wasmtime executor enforcing fuel, memory, handle, and allowlist bounds. |
| [`skillc-proxy`](crates/skillc-proxy) | Cancel-safe MCP stdio JSON-RPC proxy: wiretapping, promotion, `skillc__*` fast path. |
| [`skillc-cli`](crates/skillc-cli) | `skillc` CLI: `demo`, `wrap`, `list`, `inspect`, and `revoke`. |
