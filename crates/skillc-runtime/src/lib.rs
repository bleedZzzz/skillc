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

use skillc_codegen::abi;
use std::collections::HashSet;
use wasmtime::{Caller, Config, Engine, Extern, Linker, Memory, Module, Store, StoreLimits,
               StoreLimitsBuilder, Trap};

/// Default per-execution fuel budget.
pub const DEFAULT_FUEL_BUDGET: u64 = 1_000_000;

/// Default linear-memory cap for a guest instance.
pub const DEFAULT_MAX_MEMORY_BYTES: u64 = 4 * 1024 * 1024;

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
    fn call_tool(&mut self, server: &str, tool: &str, args: serde_json::Value)
        -> Result<serde_json::Value, ToolError>;
}

/// How an execution ended.
#[derive(Debug, Clone, PartialEq)]
pub enum ExecutionOutcome {
    /// The workflow completed; `result` is the value passed to
    /// `env.set_return`.
    Completed { result: serde_json::Value },
    /// The guest called `env.deopt`; the skill must fall back to raw atomic
    /// tools. The blob is the reason text emitted by the compiler's
    /// `emit_deopt` — the ABI transmits only this string (the `detail` of a
    /// `PredicateFailed` or the `capability` of a `CapabilityMissing`), so
    /// the variant itself is not recoverable on the wire.
    Deopted { detail: String },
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
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FuelExhausted => write!(f, "fuel exhausted"),
            Self::ToolBlocked { server, tool } => write!(f, "tool not allowed: {server}/{tool}"),
            Self::ToolFailed(error) => write!(f, "{error}"),
            Self::Sandbox(detail) => write!(f, "sandbox violation: {detail}"),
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

/// Raw handle to the caller-supplied executor. `wasmtime` requires store
/// data to be `'static`, so the `execute`-scoped `&mut dyn ToolExecutor` is
/// smuggled as a raw pointer. SAFETY: it is dereferenced only inside host
/// functions while `run.call` holds the store mutably — strictly within the
/// executor's borrow in `execute`, on the calling thread.
struct ExecutorPtr(*mut dyn ToolExecutor);

unsafe impl Send for ExecutorPtr {}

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
    /// `None` = every tool allowed; `Some(set)` = allowlist.
    allowed: Option<HashSet<(String, String)>>,
}

/// Per-execution host state behind the `"env"` imports.
struct HostState {
    params: Vec<serde_json::Value>,
    /// Handle table: every SSA value the guest owns is an index into here.
    handles: Vec<serde_json::Value>,
    returned: Option<serde_json::Value>,
    deopt: Option<String>,
    executor: ExecutorPtr,
    allowed: Option<HashSet<(String, String)>>,
    limits: StoreLimits,
}

impl HostState {
    fn push_handle(&mut self, value: serde_json::Value) -> i32 {
        self.handles.push(value);
        (self.handles.len() - 1) as i32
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
        let engine = Engine::new(&config).map_err(|error| RuntimeError::Sandbox(error.to_string()))?;
        Ok(Self {
            engine,
            fuel_budget: DEFAULT_FUEL_BUDGET,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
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
        Ok(CompiledSkill { engine: self.engine.clone(), module })
    }

    /// Execute a compiled skill with the given input parameters.
    ///
    /// # Errors
    ///
    /// [`RuntimeError::FuelExhausted`] on an empty fuel budget,
    /// [`RuntimeError::ToolBlocked`] for allowlist violations (raised before
    /// the executor is touched), [`RuntimeError::ToolFailed`] when the
    /// executor itself errors, and [`RuntimeError::Sandbox`] for anything
    /// that breaks the host ABI or escapes guest memory bounds.
    pub fn execute(
        &self,
        skill: &CompiledSkill,
        params: &[serde_json::Value],
        executor: &mut dyn ToolExecutor,
    ) -> Result<ExecutionOutcome, RuntimeError> {
        println!("[probe-enter] execute called, fuel_budget={}", self.fuel_budget);
        let mut linker = Linker::new(&skill.engine);
        link_host_functions(&mut linker).map_err(|error| RuntimeError::Sandbox(error.to_string()))?;
        println!("[probe-1] linked");

        let state = HostState {
            params: params.to_vec(),
            handles: Vec::new(),
            returned: None,
            deopt: None,
            executor: ExecutorPtr(unsafe {
                std::mem::transmute::<&mut dyn ToolExecutor, *mut (dyn ToolExecutor + 'static)>(
                    executor,
                )
            }),
            allowed: self.allowed.clone(),
            limits: StoreLimitsBuilder::new().memory_size(self.max_memory_bytes as usize).build(),
        };
        let mut store = Store::new(&skill.engine, state);
        store.limiter(|state| &mut state.limits);
        println!("[probe-2] store ready");

        // Fuel must be loaded before instantiation: active data segments are
        // initialized by metered host code, so a zero-fuel store traps inside
        // `instantiate` regardless of the configured budget.
        store
            .set_fuel(self.fuel_budget)
            .map_err(|error| RuntimeError::Sandbox(error.to_string()))?;
        println!("[probe-3] fuel set before instantiate");
        let instance = linker
            .instantiate(&mut store, &skill.module)
            .map_err(map_error)?;
        println!("[probe-4] instantiated");
        let run = instance
            .get_typed_func::<(), i32>(&mut store, abi::ENTRY_EXPORT)
            .map_err(|error| RuntimeError::Sandbox(error.to_string()))?;
        println!("[probe-5] got run func");
        let fuel_before = store.get_fuel().ok();
        println!("[probe-pre] fuel={fuel_before:?}");
        let call = run.call(&mut store, ());
        println!("[probe-post] call={call:?}");
        if let Err(error) = &call {
            println!(
                "[probe] fuel after={:?} err={error:?} trap={:?} root={:?}",
                store.get_fuel().ok(),
                error.downcast_ref::<Trap>(),
                error.root_cause()
            );
        }

        // A deopt aborts the guest via a deliberate host error; it takes
        // precedence over any trap and is reported as a clean outcome.
        if let Some(detail) = store.data_mut().deopt.take() {
            return Ok(ExecutionOutcome::Deopted { detail });
        }
        match call {
            Ok(result) if result == 0 => {
                let result = store
                    .data_mut()
                    .returned
                    .take()
                    .ok_or_else(|| RuntimeError::Sandbox("guest returned without set_return".into()))?;
                Ok(ExecutionOutcome::Completed { result })
            }
            Ok(other) => Err(RuntimeError::Sandbox(format!("run returned {other}"))),
            Err(error) => Err(map_error(error)),
        }
    }
}

/// Map a wasmtime failure back to a structured [`RuntimeError`].
fn map_error(error: wasmtime::Error) -> RuntimeError {
    println!(
        "[probe-maperror] err={error:?} trap={:?} root={:?}",
        error.downcast_ref::<Trap>(),
        error.root_cause()
    );
    if let Some(blocked) = error.downcast_ref::<BlockedTool>() {
        return RuntimeError::ToolBlocked {
            server: blocked.server.clone(),
            tool: blocked.tool.clone(),
        };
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
fn link_host_functions(linker: &mut Linker<HostState>) -> Result<(), wasmtime::Error> {
    linker.func_wrap(abi::HOST_MODULE, "get_param", |mut caller: Caller<'_, HostState>, index: i32| -> Result<i32, wasmtime::Error> {
        if index < 0 {
            return Err(wasmtime::Error::msg("negative param index"));
        }
        let value = caller
            .data()
            .params
            .get(index as u32 as usize)
            .cloned()
            .ok_or_else(|| wasmtime::Error::msg(format!("param index {index} out of range")))?;
        Ok(caller.data_mut().push_handle(value))
    })?;

    linker.func_wrap(abi::HOST_MODULE, "call_tool", |mut caller: Caller<'_, HostState>,
        server_ptr: i32, server_len: i32, tool_ptr: i32, tool_len: i32,
        args_ptr: i32, args_len: i32, handles_ptr: i32, handle_count: i32|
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
        let args = substitute_refs(template, &resolved)?;
        // Capability check strictly before the executor is invoked.
        if let Some(allowed) = caller.data().allowed.as_ref() {
            if !allowed.contains(&(server.clone(), tool.clone())) {
                return Err(wasmtime::Error::new(BlockedTool { server, tool }));
            }
        }
        let output = unsafe { &mut *caller.data().executor.0 }
            .call_tool(&server, &tool, args)
            .map_err(|error| wasmtime::Error::new(ToolFailure(error)))?;
        Ok(caller.data_mut().push_handle(output))
    })?;

    linker.func_wrap(abi::HOST_MODULE, "json_extract", |mut caller: Caller<'_, HostState>, source: i32, path_ptr: i32, path_len: i32| -> Result<i32, wasmtime::Error> {
        let path = read_string(&mut caller, path_ptr, path_len)?;
        let value = json_get(caller.data().handle(source)?, &path).cloned()
            .unwrap_or(serde_json::Value::Null);
        Ok(caller.data_mut().push_handle(value))
    })?;

    linker.func_wrap(abi::HOST_MODULE, "format_string", |mut caller: Caller<'_, HostState>,
        template_ptr: i32, template_len: i32, handles_ptr: i32, handle_count: i32|
        -> Result<i32, wasmtime::Error> {
        let template = read_string(&mut caller, template_ptr, template_len)?;
        let handles = read_handles(&mut caller, handles_ptr, handle_count)?;
        let resolved: Vec<serde_json::Value> = handles
            .iter()
            .map(|&id| caller.data().handle(id).cloned())
            .collect::<Result<Vec<_>, _>>()?;
        let rendered = render_template(&template, &resolved)?;
        Ok(caller.data_mut().push_handle(serde_json::Value::String(rendered)))
    })?;

    linker.func_wrap(abi::HOST_MODULE, "eval_json_eq", |mut caller: Caller<'_, HostState>,
        source: i32, path_ptr: i32, path_len: i32, expected_ptr: i32, expected_len: i32|
        -> Result<i32, wasmtime::Error> {
        let path = read_string(&mut caller, path_ptr, path_len)?;
        let expected: serde_json::Value =
            serde_json::from_slice(&read_bytes(&mut caller, expected_ptr, expected_len)?)?;
        let hit = json_get(caller.data().handle(source)?, &path) == Some(&expected);
        Ok(i32::from(hit))
    })?;

    linker.func_wrap(abi::HOST_MODULE, "eval_json_missing", |mut caller: Caller<'_, HostState>,
        source: i32, path_ptr: i32, path_len: i32| -> Result<i32, wasmtime::Error> {
        let path = read_string(&mut caller, path_ptr, path_len)?;
        let missing = json_get(caller.data().handle(source)?, &path).is_none();
        Ok(i32::from(missing))
    })?;

    linker.func_wrap(abi::HOST_MODULE, "eval_json_is", |caller: Caller<'_, HostState>, source: i32, schema: i32| -> Result<i32, wasmtime::Error> {
        Ok(i32::from(json_type_code(caller.data().handle(source)?) == schema))
    })?;

    linker.func_wrap(abi::HOST_MODULE, "deopt", |mut caller: Caller<'_, HostState>,
        reason_ptr: i32, reason_len: i32| -> Result<(), wasmtime::Error> {
        caller.data_mut().deopt = Some(read_string(&mut caller, reason_ptr, reason_len)?);
        // Abort the guest; `execute` reports the stored reason cleanly.
        Err(wasmtime::Error::msg("deopt"))
    })?;

    linker.func_wrap(abi::HOST_MODULE, "set_return", |mut caller: Caller<'_, HostState>, handle: i32| -> Result<(), wasmtime::Error> {
        caller.data_mut().returned = Some(caller.data().handle(handle)?.clone());
        Ok(())
    })?;

    Ok(())
}

/// The guest's exported linear memory, fetched through the `Caller`.
fn guest_memory(caller: &mut Caller<'_, HostState>) -> Result<Memory, wasmtime::Error> {
    match caller.get_export(abi::MEMORY_EXPORT) {
        Some(Extern::Memory(memory)) => Ok(memory),
        _ => Err(wasmtime::Error::msg("module does not export `memory`")),
    }
}

/// Bounds-checked read of `len` bytes at `ptr` in guest linear memory.
fn read_bytes(
    caller: &mut Caller<'_, HostState>,
    ptr: i32,
    len: i32,
) -> Result<Vec<u8>, wasmtime::Error> {
    if ptr < 0 || len < 0 {
        return Err(wasmtime::Error::msg("negative pointer or length"));
    }
    let start = ptr as u32 as usize;
    let end = start.checked_add(len as u32 as usize).ok_or_else(|| {
        wasmtime::Error::msg("blob range overflows")
    })?;
    let data = guest_memory(caller)?.data(&*caller);
    data.get(start..end)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| wasmtime::Error::msg(format!("blob access out of bounds at {start}..{end}")))
}

/// Bounds-checked read of a UTF-8 static blob.
fn read_string(
    caller: &mut Caller<'_, HostState>,
    ptr: i32,
    len: i32,
) -> Result<String, wasmtime::Error> {
    String::from_utf8(read_bytes(caller, ptr, len)?)
        .map_err(|_| wasmtime::Error::msg("static blob is not valid UTF-8"))
}

/// Bounds-checked read of `handle_count` little-endian `i32` handles from the
/// guest's scratch region.
fn read_handles(
    caller: &mut Caller<'_, HostState>,
    ptr: i32,
    count: i32,
) -> Result<Vec<i32>, wasmtime::Error> {
    if count < 0 {
        return Err(wasmtime::Error::msg("negative handle count"));
    }
    let bytes = read_bytes(caller, ptr, count.checked_mul(4).ok_or_else(|| {
        wasmtime::Error::msg("handle count overflows")
    })?)?;
    Ok(bytes
        .chunks_exact(4)
        .map(|chunk| i32::from_le_bytes(chunk.try_into().expect("chunks_exact(4)")))
        .collect())
}

/// Replace every `{"$ref": k}` placeholder in a tool-args template with the
/// value at slot `k` (bounds-checked); other content passes through.
fn substitute_refs(
    template: serde_json::Value,
    values: &[serde_json::Value],
) -> Result<serde_json::Value, wasmtime::Error> {
    match template {
        serde_json::Value::Object(ref map)
            if map.len() == 1 && map.contains_key("$ref") =>
        {
            let slot = map["$ref"]
                .as_u64()
                .ok_or_else(|| wasmtime::Error::msg("malformed $ref placeholder"))?;
            let index = usize::try_from(slot)
                .map_err(|_| wasmtime::Error::msg("malformed $ref placeholder"))?;
            values.get(index).cloned().ok_or_else(|| {
                wasmtime::Error::msg(format!("$ref slot {index} out of range"))
            })
        }
        serde_json::Value::Array(items) => {
            let resolved = items
                .into_iter()
                .map(|item| substitute_refs(item, values))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(serde_json::Value::Array(resolved))
        }
        serde_json::Value::Object(map) => {
            let resolved = map
                .into_iter()
                .map(|(key, value)| substitute_refs(value, values).map(|value| (key, value)))
                .collect::<Result<serde_json::Map<String, _>, _>>()?;
            Ok(serde_json::Value::Object(resolved))
        }
        scalar => Ok(scalar),
    }
}

/// Substitute every `{k}` slot in a format template with the JSON encoding of
/// `handles[k]`, per the ABI contract. Non-slot braces are copied verbatim.
fn render_template(template: &str, handles: &[serde_json::Value]) -> Result<String, wasmtime::Error> {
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
        let index: usize = slot.parse().map_err(|_| wasmtime::Error::msg("format slot too large"))?;
        let value = handles
            .get(index)
            .ok_or_else(|| wasmtime::Error::msg(format!("format slot {index} out of range")))?;
        out.push_str(&serde_json::to_string(value)?);
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Resolve a lifted `$`-path (e.g. `$.a.b[0]`) inside a JSON value; identical
/// semantics to the miner's path resolution.
fn json_get<'a>(
    value: &'a serde_json::Value,
    path: &str,
) -> Option<&'a serde_json::Value> {
    let mut rest = path.strip_prefix('$')?;
    let mut current = value;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('[') {
            let end = after.find(']')?;
            let index: usize = after[..end].parse().ok()?;
            current = current.get(index)?;
            rest = &after[end + 1..];
        } else {
            let after = rest.strip_prefix('.')?;
            let end = after.find(['.', '[']).unwrap_or(after.len());
            current = current.get(&after[..end])?;
            rest = &after[end..];
        }
    }
    Some(current)
}

/// Wire code of a value's JSON type, mirroring `abi::schema_code` without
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
