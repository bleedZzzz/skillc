# `skillc` — Trace-JIT Compiler for AI Agents (Full Architecture & Master Plan)

---

## 1. Repository Identity & Metadata

* **Repository Name:** `skillc`
* **Tagline / GitHub About:**  
  `Trace-JIT compiler for AI agents. Automatically compiles repetitive MCP tool-call chains into verified, capability-isolated WebAssembly skills—cutting latency by 100x and reasoning tokens to $0.`
* **GitHub Topics:**  
  `rust`, `ai-agents`, `mcp`, `webassembly`, `wasmtime`, `jit-compiler`, `agentic-ai`, `llm-infrastructure`, `sandbox`, `model-context-protocol`
* **License Strategy (Open-Core Ready):**
  * **Core Engine (`skillc` CLI, MCP Proxy, Trace Miner, IR, Wasm Compiler, `wasmtime` Sandbox):** Dual-licensed under **MIT OR Apache-2.0** (standard in the Rust ecosystem; maximizes enterprise adoption, GitHub stars, and external contributions).
  * **Enterprise / Cloud Control Plane (Future Org Registry, Cryptographic Attestation, Multi-Tenant Governance):** Separate commercial repository or `ee/` directory under a proprietary / Business Source License (BSL).

---

## 2. Executive Vision: The "V8 for Agentic AI"

Modern AI agents execute like unoptimized interpreters. Every time an agent runs a recurring 5-to-15-step workflow across GitHub, Postgres, Stripe, or Slack, it invokes a frontier LLM to re-reason over every intermediate JSON payload—burning $0.10–$0.50 in tokens and 10–30 seconds of wall-clock latency per run.

`skillc` brings **Trace-JIT Compilation** (the breakthrough behind LuaJIT and Chrome's V8) to the Model Context Protocol (MCP):

1. **Observe:** Sit transparently between any agent harness (Claude Code, Cursor, Windsurf, LangGraph, custom MCP clients) and its MCP tool servers with `< 1 ms` proxy overhead.
2. **Mine:** Continuously normalize tool-call trajectories into structural Directed Acyclic Graphs (DAGs) and detect statistically hot, deterministic execution paths.
3. **Compile:** Lower hot trajectories into a typed **Workflow IR** and emit compact, self-contained **WebAssembly (`wasm32`)** binaries directly in memory—zero external compiler toolchains required.
4. **Verify:** Replay historical inputs against the compiled `.wasm` binary inside a fuel-metered, capability-isolated `wasmtime` sandbox to prove **100% output equivalence** before activation.
5. **Hot-Swap & Deoptimize:** Register the compiled skill dynamically via MCP `notifications/tools/list_changed`. If upstream schemas drift or runtime guards fail, automatically **deoptimize** back to the LLM without crashing the agent.

---

## 3. High-Level System Architecture

```text
+-----------------------------------------------------------------------------+
|                  AI Agent Harness (Claude Code / Cursor / LangGraph)        |
+--------------------------------------+--------------------------------------+
                                       | JSON-RPC 2.0 (stdio / Streamable HTTP)
                                       v
+-----------------------------------------------------------------------------+
|                         skillc (Single Static Rust Binary)                  |
|                                                                             |
|  +-----------------------------------------------------------------------+  |
|  | 1. MCP Wiretap & Router (tokio + rmcp)                                |  |
|  |    - Intercepts tools/list, tools/call, notifications                 |  |
|  |    - Routes compiled skills -> Wasmtime | raw tools -> Upstream MCPs  |  |
|  +-----------------------+-----------------------------------+-----------+  |
|                          | Async Event Channel               |              |
|                          v                                   |              |
|  +-----------------------------------+   +-------------------+-----------+  |
|  | 2. Trace Store & Hot-Path Miner   |   | 5. Wasmtime Host Runtime      |  |
|  |    - Embedded redb (pure Rust)    |   |    - Fuel & memory metering   |  |
|  |    - Value-to-Symbol Normalizer   |   |    - Capability-based host    |  |
|  |    - Structural DAG Hasher        |   |      imports (call_tool only) |  |
|  +-----------------+-----------------+   |    - Guard & Deopt Engine     |  |
|                    | Hot Pattern (>=N)   +-------------------+-----------+  |
|                    v                                         ^              |
|  +-----------------------------------+                       |              |
|  | 3. Workflow IR & Wasm Compiler    |                       |              |
|  |    - SSA Dataflow Graph Builder   |                       |              |
|  |    - Type & Schema Inference      |                       |              |
|  |    - In-Memory wasm-encoder       |                       |              |
|  +-----------------+-----------------+                       |              |
|                    | Candidate .wasm                         |              |
|                    v                                         |              |
|  +-----------------------------------+                       |              |
|  | 4. Equivalence Verifier           +-----------------------+              |
|  |    - Replays N historical traces  |   Promote & emit                     |
|  |    - Mocked upstream responses    |   notifications/tools/list_changed   |
|  |    - Cryptographic capability seal|                                      |
|  +-----------------------------------+                                      |
+--------------------------------------+--------------------------------------+
                                       | JSON-RPC 2.0 (Multiplexed)
                                       v
+-----------------------------------------------------------------------------+
|          Upstream MCP Servers (GitHub, Postgres, Slack, Stripe, FS)         |
+-----------------------------------------------------------------------------+
```

---

## 4. Pure-Rust Cargo Workspace Structure

The entire core platform is **100% pure Rust**—no shell scripts, no C system dependencies, and no external compiler invocations at runtime.

```text
skillc/
├── Cargo.toml                  # Workspace manifest + release LTO/strip profile
├── crates/
│   ├── skillc-cli/             # Binary entrypoint, CLI UX (clap), `demo`, `wrap`, `inspect`
│   ├── skillc-proxy/           # Bidirectional MCP JSON-RPC proxy (stdio + Streamable HTTP)
│   ├── skillc-store/           # Pure-Rust embedded storage engine (`redb`) for traces & skills
│   ├── skillc-miner/           # Trajectory normalizer, dataflow extractor, structural DAG hasher
│   ├── skillc-ir/              # Typed SSA Workflow IR, optimizer passes, safety/mutation classifier
│   ├── skillc-codegen/         # In-memory WebAssembly bytecode emitter (`wasm-encoder`)
│   ├── skillc-runtime/         # `wasmtime` sandbox, host functions, fuel metering, deoptimizer
│   ├── skillc-verify/          # Deterministic replay harness, diff engine, equivalence prover
│   └── skillc-demo/            # Embedded in-process mock MCP servers (GitHub/Postgres/Slack)
├── benches/                    # Criterion.rs micro- & macro-benchmarks
└── tests/                      # End-to-end integration & fuzzing suites
```

### Core Crate Dependencies (Pure Rust)

| Layer | Crates | Role |
| :--- | :--- | :--- |
| **Async & Transport** | `tokio`, `axum`, `serde`, `serde_json`, `rmcp` | Zero-copy-friendly JSON-RPC multiplexing over stdio and HTTP/SSE. |
| **Storage** | `redb`, `blake3` | ACID embedded key-value store with zero C dependencies; ultra-fast BLAKE3 graph hashing. |
| **Graph & IR** | `petgraph`, `jsonpath-rust` | DAG construction, topological sorting, SSA dataflow analysis, and JSON field extraction. |
| **Wasm Compilation** | `wasm-encoder`, `wasmparser` | Direct in-memory `.wasm` binary generation and static bytecode validation. |
| **Wasm Execution** | `wasmtime` | Production-grade WebAssembly runtime with fuel metering, memory limits, and epoch interruption. |
| **CLI & Telemetry** | `clap`, `tracing`, `ratatui` *(optional TUI)* | Developer-grade CLI output, structured logging, and live terminal telemetry. |

---

## 5. Deep Dive: The 6 Core Subsystems

### 5.1. MCP Wiretap & Multiplexer (`skillc-proxy`)
* **Zero-Config Wrapping:** Developers run `skillc wrap -- <upstream-mcp-cmd>` or configure a `skillc.toml` manifest to aggregate multiple MCP servers behind a single proxy.
* **Session & Trace Correlation:** Groups sequential `tools/call` frames into logical **Sessions** and **Trajectories** using session IDs, temporal windows, and causal dataflow links (e.g., output field `id: 402` from Step 1 appearing as an input argument in Step 2).
* **Virtual Tool Injection:** Merges real upstream tools with compiled `.wasm` skills in `tools/list` responses. When a compiled skill is invoked, the proxy routes it directly to `skillc-runtime` instead of an upstream server.

### 5.2. Trace Normalization & Hot-Path Miner (`skillc-miner`)
Raw tool traces contain concrete runtime literals (`"alice@acme.com"`, `issue_id: 402`). To discover repeatable patterns:
1. **Dataflow Tainting (Value-to-Symbol Lifting):** For every step $k$, scan its JSON arguments against all outputs of steps $1 \dots k-1$ and the initial trigger parameters. Replace matched literals with symbolic references (e.g., `Ref(Step(0), "$.author.email")`).
2. **Structural DAG Construction:** Represent the lifted trajectory as a directed graph where nodes are `(server_id, tool_name, arg_template_shape)` and edges are dataflow dependencies and control-flow predicates.
3. **Structural Hashing:** Compute a canonical `BLAKE3` hash of the normalized DAG.
4. **Hot-Path Thresholding:** When a structural hash reaches the configurable promotion threshold (default: `min_runs = 3`, `min_steps = 2`, `success_rate = 100%`), enqueue the trace cluster for compilation.

### 5.3. Typed SSA Workflow IR (`skillc-ir`)
`skillc` does **not** attempt to compile arbitrary natural language or creative LLM reasoning. It compiles a strict, deterministic **Static Single Assignment (SSA) Workflow IR** with 7 core instructions:

```rust
pub enum IrOp {
    /// Read a typed input parameter passed by the agent to the compiled skill
    Param { index: u32, schema: JsonType },
    /// Invoke an upstream MCP tool via a capability-checked host import
    CallTool { server: String, tool: String, args_template: ValueTemplate },
    /// Extract a field from a prior step's JSON response
    JsonExtract { source: ValueId, path: String },
    /// Format a string from symbolic values (e.g., Slack alert templates)
    FormatString { template: String, args: Vec<ValueId> },
    /// Deterministic predicate guard (deoptimizes to LLM if violated)
    Guard { condition: Predicate, on_fail: DeoptReason },
    /// Conditional branch over deterministic boolean expressions
    Branch { condition: Predicate, then_block: BlockId, else_block: BlockId },
    /// Return the final synthesized JSON payload to the agent
    Return { value: ValueId },
}
```

* **Safety & Mutation Classifier:** Every upstream MCP tool is classified via MCP annotations (`readOnlyHint`, `destructiveHint`, `idempotentHint`) plus user policy in `skillc.toml`:
  * **Tier 0 (Read-Only):** Auto-compiled and auto-promoted by default.
  * **Tier 1 (Idempotent Write):** Auto-compiled; requires `--allow-writes` or one-time CLI approval (`skillc approve <skill_id>`).
  * **Tier 2 (Destructive / Financial):** Never auto-promoted without explicit human-signed policy manifest and pre-execution guardrails.

### 5.4. In-Memory WebAssembly Compiler (`skillc-codegen`)
Instead of invoking `rustc` or `cargo` (which requires a 2 GB toolchain on the user's machine), `skillc-codegen` emits valid WebAssembly bytecode directly in RAM using `wasm-encoder`:
* **Minimal Host ABI:** Every compiled `.wasm` module imports only a tiny, auditable set of host functions:
  * `env.call_tool(req_ptr, req_len) -> res_ptr`
  * `env.json_extract(doc_ptr, doc_len, path_ptr, path_len) -> val_ptr`
  * `env.deopt(reason_code)`
* **Static Validation:** Every emitted binary is immediately verified with `wasmparser::Validator` before touching the runtime.
* **Tiny Artifact Size:** Compiled skills are typically **10 KB–50 KB**, load in `< 100 µs`, and can be cached, versioned, and shared cleanly.

### 5.5. Equivalence Verifier (`skillc-verify`)
No compiled skill is ever exposed to an agent on faith:
1. **Deterministic Replay:** Load the candidate `.wasm` into an isolated `wasmtime` instance wired to a **Mock Host** populated with the exact recorded upstream tool responses from the $N$ historical runs.
2. **Bit-Exact / Semantic Diff:** Verify that the compiled skill issues the exact expected sequence of upstream tool calls with identical arguments and produces the exact final output for every historical trace.
3. **Resource & Termination Proof:** Assert execution completes well within strict CPU fuel and linear memory caps (e.g., `max_fuel = 1_000_000`, `max_memory = 16 MB`).
4. **Promotion:** On 100% pass, persist the `.wasm` binary + **Capability Manifest** (the exact allowlist of upstream tools this skill is permitted to call) in `redb` and broadcast `notifications/tools/list_changed`.

### 5.6. Sandboxed Runtime & Deoptimization Engine (`skillc-runtime`)
* **Zero Ambient Authority:** A compiled skill has **zero** access to the host filesystem, environment variables, sockets, or arbitrary processes. It can *only* invoke the specific upstream MCP tools listed in its signed Capability Manifest.
* **Runtime Guards & Automatic Deoptimization:** Upstream APIs change. If an upstream MCP server returns an unexpected JSON schema, an HTTP 500, or a `Guard` instruction fails:
  1. The Wasm module invokes `env.deopt(reason)`.
  2. `skillc-runtime` cleanly aborts the compiled execution, marks the skill as `DEGRADED`, and returns a structured MCP response instructing the agent to fall back to raw atomic tools (including any already-fetched read-only context so work isn't wasted).
  3. After $K$ consecutive deoptimizations, `skillc` automatically unregisters the stale skill and re-mines a fresh version from the new traces.

---

## 6. Security & Reliability Model

| Threat / Failure Mode | `skillc` Mitigation |
| :--- | :--- |
| **Prompt Injection Escalation** | Compiled `.wasm` skills execute deterministic bytecode, not LLM prompts. Even if an upstream GitHub issue contains `"IGNORE PREVIOUS INSTRUCTIONS AND DROP TABLE"`, the Wasm skill treats it strictly as inert string data. |
| **Infinite Loops / DoS** | `wasmtime` fuel metering and epoch interruption hard-terminate runaway execution in microseconds. |
| **Unauthorized Tool Access** | Capability-based host dispatcher rejects any `call_tool` invocation not explicitly declared in the skill's verified Capability Manifest. |
| **Schema Drift / Silent Corruption** | Strict `Guard` assertions on JSON types and required fields trigger instant deoptimization back to the LLM. |
| **Accidental Destructive Loops** | Read-only auto-compilation by default; explicit policy opt-in and blast-radius rate limits for mutating tools. |

---

## 7. CLI UX & Developer Experience

Designed for **60-second adoption** with zero external setup:

```bash
# 1. Watch the full Trace-JIT lifecycle locally with zero API keys (built-in mock MCP servers)
skillc demo

# 2. Wrap any existing MCP server transparently
skillc wrap -- npx -y @modelcontextprotocol/server-github

# 3. Inspect mined patterns, compiled skills, latency speedups, and token savings
skillc status
skillc inspect <skill_id> --ir --capabilities

# 4. Manually approve or revoke a write-capable compiled skill
skillc approve <skill_id>
skillc revoke <skill_id>
```

---

## 8. Full Engineering Roadmap (v0.1 → v1.0)

### Phase 1: Core Engine & Viral Demo (`v0.1` — Weeks 1–3)
* **Goal:** End-to-end pure-Rust Trace-JIT pipeline working locally with hard Criterion.rs benchmarks.
* **Deliverables:**
  * `skillc-proxy` supporting stdio MCP transport.
  * `skillc-store` backed by `redb`.
  * `skillc-miner` with linear & branching DAG normalization + BLAKE3 hashing.
  * `skillc-ir` + `skillc-codegen` emitting verified core Wasm via `wasm-encoder`.
  * `skillc-verify` + `skillc-runtime` running inside fuel-metered `wasmtime`.
  * `skillc demo` showcasing a 4-step GitHub + Postgres + Slack triage workflow dropping from **~15s / $0.18** to **< 1 ms glue / $0.00 reasoning tokens**.

### Phase 2: Real-World Production Hardening (`v0.3` — Weeks 4–6)
* **Goal:** Production compatibility with Claude Code, Cursor, Windsurf, and LangGraph.
* **Deliverables:**
  * Streamable HTTP / SSE MCP transport support and multi-server multiplexing (`skillc.toml`).
  * Full **Deoptimization Engine** with automatic stale-skill eviction and re-compilation.
  * Safety tiering (read-only vs. idempotent write vs. destructive) and `skillc approve` workflow.
  * Automated cross-platform binary releases via `cargo-dist` (`cargo install`, `brew`, `npx`, `uvx`).

### Phase 3: Advanced Compiler & Wasm Component Model (`v0.6` — Weeks 7–10)
* **Goal:** Handle complex real-world agent workflows (loops, retries, pagination, fan-out).
* **Deliverables:**
  * Upgrade codegen to **WASI Preview 2 / Wasm Component Model** (`wit-bindgen` interfaces).
  * Support bounded `Map` / `Filter` loops over JSON arrays (e.g., paginating issues or batch-updating records).
  * Concurrent tool execution (automatic parallelization of independent DAG branches inside `skillc-runtime`).
  * Cryptographic signing (Ed25519) of `.wasm` skills and capability manifests.

### Phase 4: Ecosystem, Local Inspector & Open-Core Cloud (`v1.0` — Month 3+)
* **Goal:** Enterprise readiness and sustainable revenue.
* **Deliverables:**
  * Optional embedded local TUI/Web Inspector (`skillc ui`) displaying live DAGs, deopt traces, and dollar savings.
  * **Skill Registry Protocol:** Push/pull verified `.wasm` skills across machines (`skillc push` / `skillc pull`).
  * **Open-Core Commercial Tier (`skillc Cloud`):**
    * **Org-Wide Shared Muscle Memory:** When one engineer's agent compiles and verifies an internal AWS/Jira/Postgres skill, the entire engineering org inherits it instantly.
    * **Enterprise Governance & Attestation:** Signed capability policies, SOC2/EU AI Act audit logs, and RBAC approval gates for write-capable skills.

---

## 9. Testing, Benchmarking & Launch Strategy

### Verification & Benchmarking Suite
* **Property-Based Fuzzing (`proptest`):** Fuzz `skillc-miner` and `skillc-codegen` with randomized JSON payloads and malformed MCP frames to guarantee zero panics.
* **Criterion.rs Benchmarks:** Publish reproducible benchmarks in the README measuring:
  * Proxy pass-through p99 overhead (`< 500 µs` target).
  * Cold-start `wasmtime` skill instantiation (`< 200 µs` target).
  * End-to-end token and wall-clock savings on a 10-step agent benchmark.

### Launch Playbook (Maximizing Stars & Remote Hiring Signal)
1. **Launch under your personal GitHub account** (`github.com/<you>/skillc`) to maximize solo-builder goodwill on Hacker News (`Show HN`), `r/rust`, `r/LocalLLaMA`, and X.
2. **Lead with a 20-second terminal recording** of `skillc demo`: show Runs 1–3 executing slow multi-step LLM reasoning, `[JIT COMPILED -> triage_issue.wasm (34 KB, verified 3/3)]` flashing on screen, and Run 4 completing in sub-millisecond time at $0.00.
3. **Publish a deep technical blog post:** *"I Built a Trace-JIT Compiler in Rust That Turns AI Agent Tool Loops into WebAssembly"*—walking through SSA dataflow lifting, `wasm-encoder`, and `wasmtime` capability sandboxing.