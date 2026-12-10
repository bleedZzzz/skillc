# skillc

[![CI](https://github.com/bleedZzzz/skillc/actions/workflows/ci.yml/badge.svg)](https://github.com/bleedZzzz/skillc/actions/workflows/ci.yml)
[![MIT License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![forbid(unsafe_code)](https://img.shields.io/badge/%23!%5Bforbid%28unsafe_code%29%5D-enforced-blueviolet)](crates)

**Pure-Rust trace-JIT compiler: MCP tool trajectories in, sandboxed WebAssembly skills out.**

**skillc** is a trace-JIT compiler for MCP (Model Context Protocol) agent tool
trajectories. It sits between an MCP client and real MCP servers, wiretaps
repeated tool-call chains, and — once the same trajectory recurs — compiles it
into a sandboxed WebAssembly skill with a minimal capability allowlist, so the
next identical request executes as one fast-path call instead of a multi-step
tool round-trip. Every skill is verified by exact replay against all recorded
traces before promotion, persisted with fail-closed BLAKE3 integrity checks,
and deoptimized cleanly (never crashing, never emitting a wire error) the
moment the upstream's output schema drifts.

<p align="center"><img src="docs/demo.gif" alt="skillc live JIT compilation and guard deoptimization demo" width="840" /></p>

## 30-second quickstart

```sh
cargo run -p skillc-cli -- demo
```

Real captured output (one run; latencies and hashes vary per machine):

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

## Pipeline

```mermaid
flowchart LR
    C[MCP Client] --> P[skillc-proxy]
    P --> M[skillc-miner]
    M --> G[skillc-codegen]
    G --> V[skillc-verify]
    V --> S[skillc-store<br>redb]
    S --> R[skillc-runtime<br>wasmtime]
    R --> P
    P -. wiretapped tool calls .-> U[Upstream MCP servers]
    R -. sandboxed tool calls .-> U
```

The proxy records every upstream call it forwards. The miner lifts concrete
literals into symbolic dataflow references, groups structurally identical runs
by a BLAKE3 hash, and synthesizes a parameterized SSA function once a cluster
reaches the promotion threshold. The codegen crate emits a raw `.wasm` module
in memory; the verifier replays every recorded trace in the sandbox and only
an exact-equivalence candidate is promoted. The store persists the artifact;
the runtime executes it inside wasmtime with the allowlist taken strictly from
the persisted record.

## Crates

| Crate            | Responsibility |
| ---------------- | -------------- |
| `skillc-ir`      | Typed SSA workflow IR (forward-only block DAG) with a dominance-checking validator. |
| `skillc-miner`   | Trace normalization: literal lifting, structural BLAKE3 hashing, cross-run generalization into IR. |
| `skillc-codegen` | In-memory IR → WebAssembly compiler (wasm-encoder only, no external toolchain) and the host ABI contract. |
| `skillc-verify`  | Promotion gate: replay every recorded trace in the sandbox and require 100% call/argument/output equivalence. |
| `skillc-store`   | Embedded `redb` persistence for skills and traces with fail-closed BLAKE3 integrity on write and read. |
| `skillc-runtime` | Sandboxed synchronous wasmtime executor: fuel metering, memory caps, host-handle budgets, no ambient authority. |
| `skillc-proxy`   | Bidirectional MCP JSON-RPC stdio proxy: wiretapping, session commit, auto-promotion, `skillc__*` fast-path tools. |
| `skillc-cli`     | `skillc` binary: `demo`, `wrap` (run the proxy in front of real servers), `list`, `inspect`, `revoke`. |

## Security & verification guarantees

- **`#![forbid(unsafe_code)]` in every crate** — the entire workspace, including
  the codegen and runtime paths, compiles with no unsafe blocks.
- **Zero WASI / zero ambient capabilities** — compiled modules get no
  filesystem, no sockets, no clock. The only way out is the fixed set of
  `"env"` host functions defined by `skillc_codegen::abi`, each backed by a
  per-execution handle table of JSON values.
- **Derived minimal tool allowlists** — a skill's capability allowlist is
  computed from its IR (exactly the `server/tool` pairs it calls) and taken
  strictly from the persisted record at execution time; the caller cannot
  widen it.
- **Resource caps enforced in depth** — wasmtime fuel metering per execution,
  a 4 MiB linear-memory cap via `StoreLimitsBuilder`, and a host-side handle
  budget (count and estimated JSON bytes) that guest-visible memory caps
  cannot be bypassed through.
- **Fail-closed BLAKE3 on-disk integrity** — promotion refuses to write unless
  the digest matches, and every load re-hashes the stored bytes; a single
  tampered byte surfaces as an integrity error instead of executing.
- **Cancel-safe bounded JSON-RPC framing** — newline frames are read under a
  hard byte cap (default 1 MiB client-side, 16 MiB upstream-side); oversized
  frames are drained and rejected, an oversized child line terminates the read
  loop fail-closed, and the stateful reader survives `select!` cancellation
  without desyncing the stream.
- **Structured schema-drift deopt** — guards compiled into the Wasm check each
  extracted value's observed JSON type; drift produces a clean, structured
  deopt (no crash, no RPC error) and upstream steps after the guard never run.

## Current scope & limitations

- **v0.1.0 is experimental.** The design is exercised end-to-end by the demo
  and the test suite, but it has not been hardened against adversarial MCP
  clients or upstreams beyond the guarantees listed above.
- **Per-trace replay equivalence, not semantic equivalence.** The verifier
  proves that a candidate reproduces every *recorded* trace exactly — same
  calls, same arguments, same output. It does not prove the skill computes the
  same function as the trajectory for unobserved inputs; a skill that passes
  verification can still be wrong on inputs the trace never exercised.
- **No `FormatString` mining yet.** The IR and codegen fully support
  `IrOp::FormatString`, but the miner does not synthesize it from traces, so
  trajectories that build strings by interpolating extracted values are
  currently not promotable as-is.
- Single-process, in-memory session state; the proxy is not a distributed or
  multi-tenant service.

## Development

```sh
cargo fmt --all -- --check                          # formatting
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace                              # includes the stdio end-to-end test
cargo run -p skillc-cli -- demo                     # the showcase above
```

CI runs all four on every push and pull request (see
`.github/workflows/ci.yml`).

## License

MIT — see [LICENSE](LICENSE).
