//! Sandboxed synchronous runtime for `skillc` compiled skills.
//!
//! A [`CompiledSkill`] is a `wasmtime::Module` compiled once from raw
//! `.wasm` bytes (see `skillc_codegen`). [`SkillRuntime::execute`] runs its
//! `run` export inside a strict sandbox:
//!
//! - **Fuel metering**: every execution gets a configurable fuel budget
//!   (`Config::consume_fuel(true)`); exhaustion maps to
//!   [`RuntimeError::FuelExhausted`], never an opaque trap.
//! - **Linear memory cap**: enforced with `StoreLimitsBuilder` (4 MiB
//!   default).
//! - **Host handle budget**: every host call that produces a value charges
//!   its estimated JSON size against a configurable byte budget (64 MiB
//!   default) and handle-count cap; exceeding either fails cleanly with
//!   [`RuntimeError::HandleBudgetExceeded`], so guest-visible memory caps
//!   cannot be bypassed through host-side retention.
//! - **Zero ambient authority**: no WASI, no filesystem, no sockets. The
//!   module can only reach the outside world through the nine `"env"` host
//!   functions of `skillc_codegen::abi`, all backed here by a per-execution
//!   handle table of JSON values.
//! - **Capability allowlist**: when one is configured, every `env.call_tool`
//!   is checked *before* the [`ToolExecutor`] is invoked; unlisted
//!   `(server, tool)` pairs abort cleanly with [`RuntimeError::ToolBlocked`].
//! - **Clean deoptimization**: `env.deopt` records the reason blob in host
//!   state and aborts; [`SkillRuntime::execute`] surfaces it as
//!   [`ExecutionOutcome::Deopted`] instead of a trap.
//!
//! The ABI contract (import names, `"env"` module, `JsonType` wire codes,
//! memory layout) is taken verbatim from `skillc_codegen::abi`, the single
//! source of truth.

#![forbid(unsafe_code)]

use skillc_codegen::abi;
use skillc_ir::json_get;
use std::collections::HashSet;
use wasmtime::{
    Caller, Config, Engine, Extern, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder,
    Trap,
};

/// Default per-execution fuel budget.
pub const DEFAULT_FUEL_BUDGET: u64 = 1_000_000;

/// Default linear-memory cap for a guest instance.
pub const DEFAULT_MAX_MEMORY_BYTES: u64 = 4 * 1024 * 1024;

/// Default per-execution budget on the total estimated JSON size of the
/// host-side value handle table.
pub const DEFAULT_MAX_HANDLE_BYTES: u64 = 64 * 1024 * 1024;

/// Default per-execution cap on the number of retained value handles.
pub const DEFAULT_MAX_HANDLES: usize = 1_000_000;

/// Why a tool invocation failed, as reported by the [`ToolExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolError {
    /// The upstream tool invocation failed; carries the executor's detail.
    Failed(String),
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(detail) => write!(f, "tool failed: {detail}"),
        }
    }
}

impl std::error::Error for ToolError {}

/// The host-side executor every `env.call_tool` is routed to.
pub trait ToolExecutor {
    /// Invoke one upstream MCP tool with fully resolved JSON arguments.
    fn call_tool(
        &mut self,
        server: &str,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, ToolError>;
}

/// How an execution ended.
#[derive(Debug, Clone, PartialEq)]
pub enum ExecutionOutcome {
    /// The workflow completed; `result` is the value passed to
    /// `env.set_return`. `fuel_consumed` is the wasmtime fuel actually
    /// burned during the run.
    Completed {
        result: serde_json::Value,
        fuel_consumed: u64,
    },
    /// The guest called `env.deopt`; the skill must fall back to raw atomic
    /// tools. The blob is the reason text emitted by the compiler's
    /// `emit_deopt` — the ABI transmits only this string (the `detail` of a
    /// `PredicateFailed` or the `capability` of a `CapabilityMissing`), so
    /// the variant itself is not recoverable on the wire.
    Deopted { detail: String, fuel_consumed: u64 },
}

/// Why an execution failed before producing an outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeError {
    /// The guest ran out of its fuel budget.
    FuelExhausted,
    /// A `(server, tool)` pair outside the capability allowlist was called.
    ToolBlocked { server: String, tool: String },
    /// The [`ToolExecutor`] rejected an invocation.
    ToolFailed(ToolError),
    /// Module compilation, instantiation, the host ABI, or guest memory
    /// access failed; the string is the detail.
    Sandbox(String),
    /// The execution exceeded its host-side handle budget (count or bytes).
    HandleBudgetExceeded,
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FuelExhausted => write!(f, "fuel exhausted"),
            Self::ToolBlocked { server, tool } => write!(f, "tool not allowed: {server}/{tool}"),
            Self::ToolFailed(error) => write!(f, "{error}"),
            Self::Sandbox(detail) => write!(f, "sandbox violation: {detail}"),
            Self::HandleBudgetExceeded => write!(f, "handle budget exceeded"),
        }
    }
}

impl std::error::Error for RuntimeError {}

/// Error payloads smuggled through `wasmtime::Error` (anyhow) so `execute`
/// can map them back to structured `RuntimeError`s.
#[derive(Debug)]
struct BlockedTool {
    server: String,
    tool: String,
}

impl std::fmt::Display for BlockedTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "tool not allowed: {}/{}", self.server, self.tool)
    }
}

impl std::error::Error for BlockedTool {}

/// Error payload signalling that the host-side handle budget was exceeded.
#[derive(Debug)]
struct HandleBudget;

impl std::fmt::Display for HandleBudget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "handle budget exceeded")
    }
}

impl std::error::Error for HandleBudget {}

struct ToolFailure(ToolError);

impl std::fmt::Debug for ToolFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ToolFailure({self})")
    }
}

impl std::fmt::Display for ToolFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ToolFailure {}

/// A `.wasm` skill compiled once into a reusable `wasmtime::Module`, paired
/// with the engine it belongs to; repeated [`SkillRuntime::execute`] calls
/// skip recompilation entirely.
pub struct CompiledSkill {
    engine: Engine,
    module: Module,
}

/// Sandboxed runner: engine configuration plus execution policy.
///
/// Construct with [`SkillRuntime::new`], tune with the `with_*` builders,
/// then [`SkillRuntime::compile`] each skill once and [`execute`] it many
/// times.
pub struct SkillRuntime {
    engine: Engine,
    fuel_budget: u64,
    max_memory_bytes: u64,
    max_handle_bytes: u64,
    max_handles: usize,
    /// `None` = every tool allowed; `Some(set)` = allowlist.
    allowed: Option<HashSet<(String, String)>>,
}

/// Per-execution host state behind the `"env"` imports.
struct HostState<E> {
    params: Vec<serde_json::Value>,
    /// Handle table: every SSA value the guest owns is an index into here.
    handles: Vec<serde_json::Value>,
    /// Running estimated byte size of `handles`; capped by `max_handle_bytes`.
    handle_bytes: u64,
    max_handle_bytes: u64,
    max_handles: usize,
    returned: Option<serde_json::Value>,
    deopt: Option<String>,
    executor: E,
    allowed: Option<HashSet<(String, String)>>,
    limits: StoreLimits,
}

impl<E> HostState<E> {
    /// Retain a produced value behind a new handle, charging its estimated
    /// JSON size against the host-side budget. Fails cleanly once the budget
    /// is exhausted instead of growing without bound.
    fn push_handle(&mut self, value: serde_json::Value) -> Result<i32, wasmtime::Error> {
        if self.handles.len() >= self.max_handles {
            return Err(wasmtime::Error::new(HandleBudget));
        }
        self.handle_bytes = self.handle_bytes.saturating_add(json_size(&value));
        if self.handle_bytes > self.max_handle_bytes {
            return Err(wasmtime::Error::new(HandleBudget));
        }
        self.handles.push(value);
        Ok((self.handles.len() - 1) as i32)
    }

    fn handle(&self, id: i32) -> Result<&serde_json::Value, wasmtime::Error> {
        if id < 0 {
            return Err(wasmtime::Error::msg("negative value handle"));
        }
        self.handles
            .get(id as u32 as usize)
            .ok_or_else(|| wasmtime::Error::msg(format!("unknown value handle {id}")))
    }
}

impl SkillRuntime {
    /// A runtime with default fuel, memory, and no tool allowlist.
    ///
    /// # Errors
    ///
    /// Fails only if wasmtime cannot create its engine (effectively never).
    pub fn new() -> Result<Self, RuntimeError> {
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine =
            Engine::new(&config).map_err(|error| RuntimeError::Sandbox(error.to_string()))?;
        Ok(Self {
            engine,
            fuel_budget: DEFAULT_FUEL_BUDGET,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
            max_handle_bytes: DEFAULT_MAX_HANDLE_BYTES,
            max_handles: DEFAULT_MAX_HANDLES,
            allowed: None,
        })
    }

    /// Set the per-execution fuel budget.
    pub fn with_fuel_budget(mut self, fuel_budget: u64) -> Self {
        self.fuel_budget = fuel_budget;
        self
    }

    /// Set the guest linear-memory cap in bytes.
    pub fn with_max_memory(mut self, max_memory_bytes: u64) -> Self {
        self.max_memory_bytes = max_memory_bytes;
        self
    }

    /// Set the per-execution budget on the host-side handle table's total
    /// estimated JSON size in bytes.
    pub fn with_max_handle_bytes(mut self, max_handle_bytes: u64) -> Self {
        self.max_handle_bytes = max_handle_bytes;
        self
    }

    /// Set the per-execution cap on the number of retained value handles.
    pub fn with_max_handles(mut self, max_handles: usize) -> Self {
        self.max_handles = max_handles;
        self
    }

    /// Allow exactly one `(server, tool)` pair. Calling this once switches
    /// the runtime from "everything allowed" to allowlist mode; repeat calls
    /// add more pairs.
    pub fn allow_tool(mut self, server: impl Into<String>, tool: impl Into<String>) -> Self {
        self.allowed
            .get_or_insert_with(HashSet::new)
            .insert((server.into(), tool.into()));
        self
    }

    /// Compile raw `.wasm` bytes once for repeated execution.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::Sandbox`] if the bytes are not a valid module.
    pub fn compile(&self, wasm: &[u8]) -> Result<CompiledSkill, RuntimeError> {
        let module = Module::new(&self.engine, wasm)
            .map_err(|error| RuntimeError::Sandbox(error.to_string()))?;
        Ok(CompiledSkill {
            engine: self.engine.clone(),
            module,
        })
    }

    /// Execute a compiled skill with the given input parameters.
    ///
    /// The executor is owned for the duration of the run and handed back in
    /// the second tuple element on every path — completion, deopt, or error —
    /// so callers can inspect or reuse it.
    ///
    /// The outcome is [`ExecutionOutcome::Completed`] or
    /// [`ExecutionOutcome::Deopted`], or one of the errors:
    /// [`RuntimeError::FuelExhausted`] on an empty fuel budget,
    /// [`RuntimeError::ToolBlocked`] for allowlist violations (raised before
    /// the executor is touched), [`RuntimeError::ToolFailed`] when the
    /// executor itself errors, and [`RuntimeError::Sandbox`] for anything
    /// that breaks the host ABI or escapes guest memory bounds.
    pub fn execute<E: ToolExecutor + 'static>(
        &self,
        skill: &CompiledSkill,
        params: &[serde_json::Value],
        executor: E,
    ) -> (Result<ExecutionOutcome, RuntimeError>, E) {
        let mut linker = Linker::new(&skill.engine);
        if let Err(error) = link_host_functions(&mut linker) {
            return (Err(RuntimeError::Sandbox(error.to_string())), executor);
        }

        let state = HostState {
            params: params.to_vec(),
            handles: Vec::new(),
            handle_bytes: 0,
            max_handle_bytes: self.max_handle_bytes,
            max_handles: self.max_handles,
            returned: None,
            deopt: None,
            executor,
            allowed: self.allowed.clone(),
            limits: StoreLimitsBuilder::new()
                .memory_size(self.max_memory_bytes as usize)
                .build(),
        };
        let mut store = Store::new(&skill.engine, state);
        store.limiter(|state| &mut state.limits);

        // Fuel must be loaded before instantiation: active data segments are
        // initialized by metered host code, so a zero-fuel store traps inside
        // `instantiate` regardless of the configured budget.
        if let Err(error) = store.set_fuel(self.fuel_budget) {
            return (
                Err(RuntimeError::Sandbox(error.to_string())),
                store.into_data().executor,
            );
        }
        let instance = match linker.instantiate(&mut store, &skill.module) {
            Ok(instance) => instance,
            Err(error) => return (Err(map_error(error)), store.into_data().executor),
        };
        let run = match instance.get_typed_func::<(), i32>(&mut store, abi::ENTRY_EXPORT) {
            Ok(run) => run,
            Err(error) => {
                return (
                    Err(RuntimeError::Sandbox(error.to_string())),
                    store.into_data().executor,
                );
            }
        };
        let call = run.call(&mut store, ());

        // Fuel consumed so far, reported on every outcome. `get_fuel` fails
        // only if metering was somehow disabled; treat that as "no burn".
        let fuel_consumed = self
            .fuel_budget
            .saturating_sub(store.get_fuel().unwrap_or(self.fuel_budget));

        // A deopt aborts the guest via a deliberate host error; it takes
        // precedence over any trap and is reported as a clean outcome.
        if let Some(detail) = store.data_mut().deopt.take() {
            return (
                Ok(ExecutionOutcome::Deopted {
                    detail,
                    fuel_consumed,
                }),
                store.into_data().executor,
            );
        }
        let outcome = match call {
            Ok(0) => match store.data_mut().returned.take() {
                Some(result) => Ok(ExecutionOutcome::Completed {
                    result,
                    fuel_consumed,
                }),
                None => Err(RuntimeError::Sandbox(
                    "guest returned without set_return".into(),
                )),
            },
            Ok(other) => Err(RuntimeError::Sandbox(format!("run returned {other}"))),
            Err(error) => Err(map_error(error)),
        };
        (outcome, store.into_data().executor)
    }
}

/// Map a wasmtime failure back to a structured [`RuntimeError`].
fn map_error(error: wasmtime::Error) -> RuntimeError {
    if let Some(blocked) = error.downcast_ref::<BlockedTool>() {
        return RuntimeError::ToolBlocked {
            server: blocked.server.clone(),
            tool: blocked.tool.clone(),
        };
    }
    if error.downcast_ref::<HandleBudget>().is_some() {
        return RuntimeError::HandleBudgetExceeded;
    }
    if let Some(failure) = error.downcast_ref::<ToolFailure>() {
        return RuntimeError::ToolFailed(failure.0.clone());
    }
    if matches!(error.downcast_ref::<Trap>(), Some(Trap::OutOfFuel)) {
        return RuntimeError::FuelExhausted;
    }
    RuntimeError::Sandbox(format!("{error:#}"))
}

/// Register all nine `"env"` host functions on a linker.
fn link_host_functions<E: ToolExecutor + 'static>(
    linker: &mut Linker<HostState<E>>,
) -> Result<(), wasmtime::Error> {
    linker.func_wrap(
        abi::HOST_MODULE,
        "get_param",
        |mut caller: Caller<'_, HostState<E>>, index: i32| -> Result<i32, wasmtime::Error> {
            if index < 0 {
                return Err(wasmtime::Error::msg("negative param index"));
            }
            let value = caller
                .data()
                .params
                .get(index as u32 as usize)
                .cloned()
                .ok_or_else(|| wasmtime::Error::msg(format!("param index {index} out of range")))?;
            caller.data_mut().push_handle(value)
        },
    )?;

    linker.func_wrap(
        abi::HOST_MODULE,
        "call_tool",
        |mut caller: Caller<'_, HostState<E>>,
         server_ptr: i32,
         server_len: i32,
         tool_ptr: i32,
         tool_len: i32,
         args_ptr: i32,
         args_len: i32,
         handles_ptr: i32,
         handle_count: i32|
         -> Result<i32, wasmtime::Error> {
            let server = read_string(&mut caller, server_ptr, server_len)?;
            let tool = read_string(&mut caller, tool_ptr, tool_len)?;
            let template: serde_json::Value =
                serde_json::from_slice(&read_bytes(&mut caller, args_ptr, args_len)?)?;
            let handles = read_handles(&mut caller, handles_ptr, handle_count)?;
            let resolved: Vec<serde_json::Value> = handles
                .iter()
                .map(|&id| caller.data().handle(id).cloned())
                .collect::<Result<Vec<_>, _>>()?;
            let args = decode_template(template, &resolved)?;
            // Capability check strictly before the executor is invoked.
            if let Some(allowed) = caller.data().allowed.as_ref() {
                if !allowed.contains(&(server.clone(), tool.clone())) {
                    return Err(wasmtime::Error::new(BlockedTool { server, tool }));
                }
            }
            let output = caller
                .data_mut()
                .executor
                .call_tool(&server, &tool, args)
                .map_err(|error| wasmtime::Error::new(ToolFailure(error)))?;
            caller.data_mut().push_handle(output)
        },
    )?;

    linker.func_wrap(
        abi::HOST_MODULE,
        "json_extract",
        |mut caller: Caller<'_, HostState<E>>,
         source: i32,
         path_ptr: i32,
         path_len: i32|
         -> Result<i32, wasmtime::Error> {
            let path = read_string(&mut caller, path_ptr, path_len)?;
            let value = json_get(caller.data().handle(source)?, &path)
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            caller.data_mut().push_handle(value)
        },
    )?;

    linker.func_wrap(
        abi::HOST_MODULE,
        "format_string",
        |mut caller: Caller<'_, HostState<E>>,
         template_ptr: i32,
         template_len: i32,
         handles_ptr: i32,
         handle_count: i32|
         -> Result<i32, wasmtime::Error> {
            let template = read_string(&mut caller, template_ptr, template_len)?;
            let handles = read_handles(&mut caller, handles_ptr, handle_count)?;
            let resolved: Vec<serde_json::Value> = handles
                .iter()
                .map(|&id| caller.data().handle(id).cloned())
                .collect::<Result<Vec<_>, _>>()?;
            let rendered = render_template(&template, &resolved)?;
            caller
                .data_mut()
                .push_handle(serde_json::Value::String(rendered))
        },
    )?;

    linker.func_wrap(
        abi::HOST_MODULE,
        "eval_json_eq",
        |mut caller: Caller<'_, HostState<E>>,
         source: i32,
         path_ptr: i32,
         path_len: i32,
         expected_ptr: i32,
         expected_len: i32|
         -> Result<i32, wasmtime::Error> {
            let path = read_string(&mut caller, path_ptr, path_len)?;
            let expected: serde_json::Value =
                serde_json::from_slice(&read_bytes(&mut caller, expected_ptr, expected_len)?)?;
            let hit = json_get(caller.data().handle(source)?, &path) == Some(&expected);
            Ok(i32::from(hit))
        },
    )?;

    linker.func_wrap(
        abi::HOST_MODULE,
        "eval_json_missing",
        |mut caller: Caller<'_, HostState<E>>,
         source: i32,
         path_ptr: i32,
         path_len: i32|
         -> Result<i32, wasmtime::Error> {
            let path = read_string(&mut caller, path_ptr, path_len)?;
            let missing = json_get(caller.data().handle(source)?, &path).is_none();
            Ok(i32::from(missing))
        },
    )?;

    linker.func_wrap(
        abi::HOST_MODULE,
        "eval_json_is",
        |caller: Caller<'_, HostState<E>>,
         source: i32,
         schema: i32|
         -> Result<i32, wasmtime::Error> {
            Ok(i32::from(
                json_type_code(caller.data().handle(source)?) == schema,
            ))
        },
    )?;

    linker.func_wrap(
        abi::HOST_MODULE,
        "deopt",
        |mut caller: Caller<'_, HostState<E>>,
         reason_ptr: i32,
         reason_len: i32|
         -> Result<(), wasmtime::Error> {
            caller.data_mut().deopt = Some(read_string(&mut caller, reason_ptr, reason_len)?);
            // Abort the guest; `execute` reports the stored reason cleanly.
            Err(wasmtime::Error::msg("deopt"))
        },
    )?;

    linker.func_wrap(
        abi::HOST_MODULE,
        "set_return",
        |mut caller: Caller<'_, HostState<E>>, handle: i32| -> Result<(), wasmtime::Error> {
            caller.data_mut().returned = Some(caller.data().handle(handle)?.clone());
            Ok(())
        },
    )?;

    Ok(())
}

/// Estimated encoded size of a JSON value in bytes, used to charge the
/// host-side handle budget.
/// shortcut: the estimate ignores JSON escaping (up to ~6x for exotic control
/// characters) — it is a heuristic backstop against runaway retention, not an
/// exact meter; upgrade to `serde_json::to_vec(...).len()` if precision matters.
fn json_size(value: &serde_json::Value) -> u64 {
    match value {
        serde_json::Value::Null => 4,
        serde_json::Value::Bool(_) => 5,
        serde_json::Value::Number(number) => number.to_string().len() as u64,
        serde_json::Value::String(string) => string.len() as u64 + 2,
        serde_json::Value::Array(items) => {
            items.iter().map(json_size).sum::<u64>() + 2 + items.len() as u64
        }
        serde_json::Value::Object(map) => {
            map.iter()
                .map(|(key, value)| key.len() as u64 + json_size(value) + 4)
                .sum::<u64>()
                + 2
        }
    }
}

/// The guest's exported linear memory, fetched through the `Caller`.
fn guest_memory<E>(caller: &mut Caller<'_, HostState<E>>) -> Result<Memory, wasmtime::Error> {
    match caller.get_export(abi::MEMORY_EXPORT) {
        Some(Extern::Memory(memory)) => Ok(memory),
        _ => Err(wasmtime::Error::msg("module does not export `memory`")),
    }
}

/// Bounds-checked read of `len` bytes at `ptr` in guest linear memory.
fn read_bytes<E>(
    caller: &mut Caller<'_, HostState<E>>,
    ptr: i32,
    len: i32,
) -> Result<Vec<u8>, wasmtime::Error> {
    if ptr < 0 || len < 0 {
        return Err(wasmtime::Error::msg("negative pointer or length"));
    }
    let start = ptr as u32 as usize;
    let end = start
        .checked_add(len as u32 as usize)
        .ok_or_else(|| wasmtime::Error::msg("blob range overflows"))?;
    let data = guest_memory(caller)?.data(&*caller);
    data.get(start..end)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| wasmtime::Error::msg(format!("blob access out of bounds at {start}..{end}")))
}

/// Bounds-checked read of a UTF-8 static blob.
fn read_string<E>(
    caller: &mut Caller<'_, HostState<E>>,
    ptr: i32,
    len: i32,
) -> Result<String, wasmtime::Error> {
    String::from_utf8(read_bytes(caller, ptr, len)?)
        .map_err(|_| wasmtime::Error::msg("static blob is not valid UTF-8"))
}

/// Bounds-checked read of `handle_count` little-endian `i32` handles from the
/// guest's scratch region.
fn read_handles<E>(
    caller: &mut Caller<'_, HostState<E>>,
    ptr: i32,
    count: i32,
) -> Result<Vec<i32>, wasmtime::Error> {
    if count < 0 {
        return Err(wasmtime::Error::msg("negative handle count"));
    }
    let bytes = read_bytes(
        caller,
        ptr,
        count
            .checked_mul(4)
            .ok_or_else(|| wasmtime::Error::msg("handle count overflows"))?,
    )?;
    Ok(bytes
        .chunks_exact(4)
        .map(|chunk| i32::from_le_bytes(chunk.try_into().expect("chunks_exact(4)")))
        .collect())
}

/// Decode a tagged template node (see `skillc_codegen::abi` for the wire
/// encoding), replacing every `{"r": k}` reference slot with the value at
/// `values[k]` (bounds-checked); literal data — including payloads that use a
/// `"$ref"` key — passes through verbatim.
fn decode_template(
    node: serde_json::Value,
    values: &[serde_json::Value],
) -> Result<serde_json::Value, wasmtime::Error> {
    let map = node
        .as_object()
        .ok_or_else(|| wasmtime::Error::msg("template node is not an object"))?;
    if map.len() != 1 {
        return Err(wasmtime::Error::msg(
            "template node must have exactly one tag key",
        ));
    }
    let (tag, payload) = map
        .iter()
        .next()
        .ok_or_else(|| wasmtime::Error::msg("empty template node"))?;
    match tag.as_str() {
        "l" => Ok(payload.clone()),
        "r" => {
            let slot = payload
                .as_u64()
                .ok_or_else(|| wasmtime::Error::msg("malformed template reference slot"))?;
            let index = usize::try_from(slot)
                .map_err(|_| wasmtime::Error::msg("malformed template reference slot"))?;
            values
                .get(index)
                .cloned()
                .ok_or_else(|| wasmtime::Error::msg(format!("template slot {index} out of range")))
        }
        "a" => {
            let items = payload
                .as_array()
                .ok_or_else(|| wasmtime::Error::msg("template array payload must be an array"))?;
            let decoded = items
                .iter()
                .cloned()
                .map(|item| decode_template(item, values))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(serde_json::Value::Array(decoded))
        }
        "o" => {
            let pairs = payload.as_array().ok_or_else(|| {
                wasmtime::Error::msg("template object payload must be an array of pairs")
            })?;
            let mut object = serde_json::Map::new();
            for pair in pairs {
                let pair = pair.as_array().ok_or_else(|| {
                    wasmtime::Error::msg("template object entry must be a [key, node] pair")
                })?;
                if pair.len() != 2 {
                    return Err(wasmtime::Error::msg(
                        "template object entry must be a [key, node] pair",
                    ));
                }
                let key = pair[0]
                    .as_str()
                    .ok_or_else(|| wasmtime::Error::msg("template object key must be a string"))?;
                object.insert(key.to_string(), decode_template(pair[1].clone(), values)?);
            }
            Ok(serde_json::Value::Object(object))
        }
        other => Err(wasmtime::Error::msg(format!(
            "unknown template tag {other}"
        ))),
    }
}

/// Substitute every `{k}` slot in a format template with the JSON encoding of
/// `handles[k]`, per the ABI contract. Non-slot braces are copied verbatim.
fn render_template(
    template: &str,
    handles: &[serde_json::Value],
) -> Result<String, wasmtime::Error> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            out.push_str(&rest[open..]);
            return Ok(out);
        };
        let slot = &after[..close];
        if slot.is_empty() || !slot.bytes().all(|byte| byte.is_ascii_digit()) {
            out.push_str(&rest[open..=open + close]);
            rest = &after[close + 1..];
            continue;
        }
        let index: usize = slot
            .parse()
            .map_err(|_| wasmtime::Error::msg("format slot too large"))?;
        let value = handles
            .get(index)
            .ok_or_else(|| wasmtime::Error::msg(format!("format slot {index} out of range")))?;
        out.push_str(&serde_json::to_string(value)?);
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The wire code of a value's JSON type, mirroring `abi::schema_code` without
/// depending on the IR type.
fn json_type_code(value: &serde_json::Value) -> i32 {
    match value {
        serde_json::Value::Null => 0,
        serde_json::Value::Bool(_) => 1,
        serde_json::Value::Number(_) => 2,
        serde_json::Value::String(_) => 3,
        serde_json::Value::Array(_) => 4,
        serde_json::Value::Object(_) => 5,
    }
}

#[cfg(test)]
mod tests;
