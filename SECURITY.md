# Security Policy

## Supported Versions

| Version | Supported |
| ------- | --------- |
| `0.1.x` | Yes       |
| `< 0.1.0` | No      |

> **Experimental release note:** `skillc` `v0.1.0` is an early experimental release. See [README.md](README.md) for current scope and limitations.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Instead, report vulnerabilities privately through GitHub Security Advisories:

- **Report here:** <https://github.com/bleedZzzz/skillc/security/advisories/new>

When reporting, include:

- Affected crate(s) or module(s) and commit/version (`skillc --version`)
- A minimal reproduction trajectory, malformed JSON-RPC frame, or `.wasm` input
- Expected vs. actual behavior and potential impact (sandbox escape, integrity bypass, DoS, etc.)

### Response Expectations

- **Acknowledgment:** Within 72 hours of report submission
- **Initial triage:** Within 7 days, including severity assessment and affected scope
- **Coordinated disclosure:** We will coordinate remediation and advisory publication with you before public disclosure

## Security Model

`skillc` is designed around defense-in-depth isolation for compiled MCP tool workflows:

- **No `unsafe` Rust:** Every workspace crate enforces `#![forbid(unsafe_code)]`, verified continuously in CI across codegen, runtime, store, and proxy paths.
- **Capability sandboxing (Zero WASI):** Compiled WebAssembly skills receive no filesystem, network, clock, or ambient WASI capabilities. Host calls pass solely through the fixed `"env"` ABI in `skillc_codegen::abi` backed by per-execution handle tables.
- **Derived minimal tool allowlists:** Each skill's `server/tool` allowlist is derived from its IR and loaded strictly from the persisted `redb` record at runtime; callers cannot widen permissions.
- **Resource bounds in depth:** Wasmtime enforces fuel metering, a 4 MiB linear-memory limit (`StoreLimitsBuilder`), and host-side handle count/JSON byte budgets.
- **Fail-closed BLAKE3 integrity:** Skills are hashed on promotion and re-verified on every load from `redb`; any tampered byte fails closed before execution.
- **Bounded framing & schema guards:** The stdio proxy enforces hard JSON-RPC line limits (`1 MiB` client / `16 MiB` upstream) with cancel-safe reading, and compiled schema-drift guards deoptimize cleanly before downstream tool calls execute.
