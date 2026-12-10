//! The proxy core: request routing, trace sessions, auto-promotion, and the
//! compiled-skill fast path.

#![forbid(unsafe_code)]

use crate::rpc;
use crate::upstream::{UpstreamError, UpstreamServer};
use serde_json::Value;
use skillc_ir::{Function, IrOp, JsonType};
use skillc_miner::{Miner, MinerError, ToolCall, Trace};
use skillc_runtime::{
    CompiledSkill, ExecutionOutcome, RuntimeError, SkillRuntime, ToolError, ToolExecutor,
};
use skillc_store::{SkillStore, SkillSummary, StoreError};
use skillc_verify::{VerifyConfig, VerifyError};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

/// Prefix of every virtual compiled-skill tool name.
pub const SKILL_TOOL_PREFIX: &str = "skillc__";

/// Proxy tuning.
#[derive(Debug, Clone)]
pub struct ProxyConfig {
    /// Hard cap on one JSON-RPC frame in bytes.
    pub max_frame_bytes: usize,
    /// Commit a trace session once it has been idle this long. `None`
    /// disables the idle trigger (explicit commits still work).
    pub idle_after: Option<Duration>,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self { max_frame_bytes: rpc::DEFAULT_MAX_FRAME_BYTES, idle_after: None }
    }
}

/// One upstream tool invocation performed by a compiled skill's Wasm, in
/// execution order.
#[derive(Debug, Clone, PartialEq)]
pub struct SkillExecution {
    pub server: String,
    pub tool: String,
    pub arguments: Value,
}

/// Why a proxy operation failed.
#[derive(Debug)]
pub enum ProxyError {
    /// No such upstream server or tool.
    UnknownTool(String),
    /// The `tools/call` arguments are unusable.
    InvalidParams(String),
    /// The upstream server rejected or failed the call.
    Upstream { server: String, error: UpstreamError },
    /// The compiled skill deoptimized; the caller must fall back to the raw
    /// upstream tools. Not a wire error — surfaced as a structured result.
    Deopted { detail: String },
    /// An upstream server name collides with the virtual `skillc__*` tool
    /// namespace.
    ReservedServerName(String),
    Store(StoreError),
    Miner(MinerError),
    Verify(VerifyError),
    Runtime(RuntimeError),
    Internal(String),
}

impl std::fmt::Display for ProxyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownTool(name) => write!(f, "unknown tool: {name}"),
            Self::InvalidParams(detail) => write!(f, "invalid params: {detail}"),
            Self::Upstream { server, error } => write!(f, "upstream {server} failed: {error}"),
            Self::Deopted { detail } => write!(f, "skill deoptimized: {detail}"),
            Self::ReservedServerName(name) => write!(
                f,
                "reserved upstream server name: {name} — its tools would collide with virtual skillc__* tools"
            ),
            Self::Store(error) => write!(f, "skill store: {error}"),
            Self::Miner(error) => write!(f, "miner: {error}"),
            Self::Verify(error) => write!(f, "verification failed: {error}"),
            Self::Runtime(error) => write!(f, "sandbox: {error}"),
            Self::Internal(detail) => write!(f, "internal error: {detail}"),
        }
    }
}

impl std::error::Error for ProxyError {}

/// An in-progress trace session: consecutive upstream `tools/call` frames
/// believed to belong to one agent trajectory.
struct Session {
    /// Wall time of the last recorded step (tokio clock, so tests can pause it).
    last_activity: tokio::time::Instant,
    steps: Vec<ToolCall>,
}

/// The bidirectional MCP proxy.
pub struct Proxy {
    upstreams: HashMap<String, Arc<dyn UpstreamServer>>,
    store: Arc<SkillStore>,
    miner: Mutex<Miner>,
    session: Mutex<Option<Session>>,
    config: ProxyConfig,
    notifications: broadcast::Sender<Value>,
    /// Upstream calls performed by compiled skills, in execution order.
    executions: Arc<Mutex<Vec<SkillExecution>>>,
    /// Fast-path cache: wasm BLAKE3 hex → the compiled
    /// `(SkillRuntime, CompiledSkill)` pair. Keeping the pair together pins
    /// one engine per artifact, so a cached skill can never be executed on a
    /// foreign `wasmtime::Engine`.
    compiled: Mutex<HashMap<String, Arc<(SkillRuntime, CompiledSkill)>>>,
}

impl Proxy {
    /// A proxy routing to `upstreams` (keyed by server name) and persisting
    /// promoted skills in `store`.
    ///
    /// # Errors
    ///
    /// [`ProxyError::ReservedServerName`] when an upstream server name would
    /// make its `server__tool` names collide with virtual `skillc__*` tools.
    pub fn new(
        store: Arc<SkillStore>,
        upstreams: HashMap<String, Arc<dyn UpstreamServer>>,
        config: ProxyConfig,
    ) -> Result<Self, ProxyError> {
        for name in upstreams.keys() {
            // `skillc` yields `skillc__tool`, and any `skillc__…` name strips
            // straight to the virtual fast path — both would shadow (or be
            // shadowed by) promoted skills, so neither may be registered.
            if name == "skillc" || name.starts_with(SKILL_TOOL_PREFIX) {
                return Err(ProxyError::ReservedServerName(name.clone()));
            }
        }
        let (notifications, _) = broadcast::channel(16);
        Ok(Self {
            upstreams,
            store,
            miner: Mutex::new(Miner::default()),
            session: Mutex::new(None),
            config,
            notifications,
            executions: Arc::new(Mutex::new(Vec::new())),
            compiled: Mutex::new(HashMap::new()),
        })
    }

    /// Proxy tuning as configured.
    pub fn config(&self) -> &ProxyConfig {
        &self.config
    }

    /// Subscribe to server-initiated notifications
    /// (e.g. `notifications/tools/list_changed`).
    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.notifications.subscribe()
    }

    /// The upstream calls performed by compiled skills so far, in order.
    pub fn skill_executions(&self) -> Vec<SkillExecution> {
        self.executions.lock().expect("execution log").clone()
    }

    /// Number of compiled skills currently held in the fast-path cache.
    pub fn compiled_cache_len(&self) -> usize {
        self.compiled.lock().expect("compiled-skill cache").len()
    }

    /// Dispatch one parsed JSON-RPC message.
    ///
    /// Returns the response for requests; `None` for notifications and
    /// ignored messages. Server-initiated notifications go to
    /// [`Proxy::subscribe`] subscribers, not to this return value.
    pub async fn handle_message(&self, message: &Value) -> Option<Value> {
        let id = message.get("id").cloned().filter(|id| !id.is_null());
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return id.map(|id| rpc::error_response(id, rpc::INVALID_REQUEST, "not a JSON-RPC request"));
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "initialize" => Some(rpc::result(
                id?,
                serde_json::json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "tools": { "listChanged": true } },
                    "serverInfo": { "name": "skillc-proxy", "version": "0.1.0" },
                }),
            )),
            "ping" => Some(rpc::result(id?, serde_json::json!({}))),
            "tools/list" => Some(match self.tools_list().await {
                Ok(tools) => rpc::result(id?, serde_json::json!({ "tools": tools })),
                Err(error) => rpc::error_response(id?, rpc::INTERNAL_ERROR, error),
            }),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let arguments = params.get("arguments").cloned().unwrap_or_else(|| serde_json::json!({}));
                let id = id?;
                Some(match self.call_tool(name, arguments).await {
                    Ok(result) => rpc::result(
                        id,
                        mcp_call_result(result),
                    ),
                    Err(ProxyError::Deopted { detail }) => rpc::result(
                        id,
                        serde_json::json!({
                            "content": [{ "type": "text", "text": format!("skill deoptimized: {detail}") }],
                            "structuredContent": { "deopted": true, "reason": detail },
                            "isError": false,
                        }),
                    ),
                    Err(error) => rpc::error_response(id, error_code(&error), error),
                })
            }
            // Notifications never get a response; unknown notifications are
            // ignored, unknown requests are method-not-found errors.
            _ if id.is_none() => None,
            _ => Some(rpc::error_response(id?, rpc::METHOD_NOT_FOUND, format!("unknown method: {method}"))),
        }
    }

    /// The merged `tools/list`: every upstream tool under its
    /// `server__tool` namespace plus one virtual tool per promoted skill.
    pub async fn tools_list(&self) -> Result<Vec<Value>, ProxyError> {
        let mut names: Vec<&String> = self.upstreams.keys().collect();
        names.sort();
        let mut tools = Vec::new();
        for server in names {
            let upstream = &self.upstreams[server];
            for tool in upstream.list_tools().await.map_err(|error| ProxyError::Upstream {
                server: server.clone(),
                error,
            })? {
                tools.push(serde_json::json!({
                    "name": format!("{server}__{}", tool.name),
                    "description": tool.description.clone(),
                    "inputSchema": tool.input_schema,
                }));
            }
        }
        for summary in self.store.list_skills().map_err(ProxyError::Store)? {
            // Fail closed: a skill that no longer passes integrity is not
            // advertised. shortcut: a corrupt record is silently dropped
            // from the listing; upgrade to surfacing a degraded marker.
            let Ok(record) = self.store.load_skill(&summary.structural_hash) else {
                continue;
            };
            tools.push(serde_json::json!({
                "name": virtual_tool_name(&summary),
                "description": format!(
                    "auto-promoted compiled skill: {}",
                    describe_chain(&record.allowed_tools)
                ),
                "inputSchema": input_schema(&record.function),
            }));
        }
        Ok(tools)
    }

    /// Route one `tools/call`: compiled skills take the fast path, everything
    /// else is forwarded to its namespaced upstream and wiretapped.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, ProxyError> {
        if let Some(key) = name.strip_prefix(SKILL_TOOL_PREFIX) {
            return self.call_compiled(key, arguments).await;
        }
        let Some((server, tool)) = name.split_once("__") else {
            return Err(ProxyError::UnknownTool(name.to_owned()));
        };
        self.call_upstream(server, tool, arguments).await
    }

    async fn call_upstream(
        &self,
        server: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, ProxyError> {
        let Some(upstream) = self.upstreams.get(server) else {
            return Err(ProxyError::UnknownTool(format!("{server}__{tool}")));
        };
        self.commit_session_if_idle().ok(); // a failed background promotion must not fail the call
        let result = upstream.call_tool(tool.to_owned(), arguments.clone()).await;
        let success = result.is_ok();
        {
            let mut session = self.session.lock().expect("session");
            let session = session.get_or_insert_with(|| Session {
                last_activity: tokio::time::Instant::now(),
                steps: Vec::new(),
            });
            session.last_activity = tokio::time::Instant::now();
            session.steps.push(ToolCall {
                server: server.to_owned(),
                tool: tool.to_owned(),
                arguments,
                output: result.as_ref().unwrap_or(&Value::Null).clone(),
                success,
            });
        }
        result.map_err(|error| ProxyError::Upstream { server: server.to_owned(), error })
    }

    /// Fast path: execute a promoted compiled skill in the sandbox.
    async fn call_compiled(&self, key: &str, arguments: Value) -> Result<Value, ProxyError> {
        let summaries = self.store.list_skills().map_err(ProxyError::Store)?;
        let wanted = format!("{SKILL_TOOL_PREFIX}{key}");
        let summary = summaries
            .iter()
            .find(|summary| virtual_tool_name(summary) == wanted)
            .ok_or_else(|| ProxyError::UnknownTool(wanted.clone()))?;
        let hash = summary.structural_hash.clone();
        // Fail-closed BLAKE3 integrity check happens inside load_skill: the
        // on-disk bytes are re-hashed on every call, so a tampered store is
        // rejected before the cache is ever consulted.
        let record = self.store.load_skill(&hash).map_err(ProxyError::Store)?;
        let params = extract_params(&record.function, &arguments)?;
        // Fast-path cache keyed by the wasm digest: a warm call skips
        // Cranelift entirely. Compilation happens under the lock so a
        // concurrent first call cannot compile the same module twice.
        let pair = {
            let mut cache = self.compiled.lock().expect("compiled-skill cache");
            match cache.get(&record.wasm_hash) {
                Some(pair) => Arc::clone(pair),
                None => {
                    let mut runtime = SkillRuntime::new().map_err(ProxyError::Runtime)?;
                    // The capability allowlist comes strictly from the persisted record.
                    for (server, tool) in &record.allowed_tools {
                        runtime = runtime.allow_tool(server.clone(), tool.clone());
                    }
                    let skill =
                        runtime.compile(&record.wasm_bytes).map_err(ProxyError::Runtime)?;
                    let pair = Arc::new((runtime, skill));
                    cache.insert(record.wasm_hash.clone(), Arc::clone(&pair));
                    pair
                }
            }
        };
        let upstreams = self.upstreams.clone();
        let executions = self.executions.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let (runtime, skill) = &*pair;
            let executor = BridgeExecutor {
                upstreams,
                executions,
                handle: tokio::runtime::Handle::current(),
            };
            runtime.execute(skill, &params, executor)
        })
        .await
        .map_err(|error| ProxyError::Internal(error.to_string()))?;
        let (outcome, _executor) = outcome;
        match outcome {
            Ok(ExecutionOutcome::Completed { result, .. }) => {
                self.store.record_execution(&hash, false).map_err(ProxyError::Store)?;
                Ok(result)
            }
            Ok(ExecutionOutcome::Deopted { detail, .. }) => {
                self.store.record_execution(&hash, true).map_err(ProxyError::Store)?;
                Err(ProxyError::Deopted { detail })
            }
            Err(error) => Err(ProxyError::Runtime(error)),
        }
    }

    /// Explicit trace-commit hook: feed the active session's completed
    /// trajectory into the miner → verifier → store pipeline.
    ///
    /// Returns the promoted skill's structural hash when this commit pushed
    /// a cluster over the promotion threshold (and emits
    /// `notifications/tools/list_changed`).
    pub fn commit_session(&self) -> Result<Option<String>, ProxyError> {
        let trace = {
            let mut session = self.session.lock().expect("session");
            let Some(session) = session.take() else {
                return Ok(None);
            };
            if session.steps.is_empty() {
                return Ok(None);
            }
            // The trigger is the arguments of the trajectory's first step.
            Trace { trigger: session.steps[0].arguments.clone(), steps: session.steps }
        };
        self.promote(trace)
    }

    /// The idle trigger: commit the active session once it has been quiet
    /// for `idle_after`.
    pub fn commit_session_if_idle(&self) -> Result<Option<String>, ProxyError> {
        let Some(idle_after) = self.config.idle_after else {
            return Ok(None);
        };
        let idle = {
            let session = self.session.lock().expect("session");
            session.as_ref().is_none_or(|s| s.last_activity.elapsed() >= idle_after)
        };
        if idle {
            self.commit_session()
        } else {
            Ok(None)
        }
    }

    fn promote(&self, trace: Trace) -> Result<Option<String>, ProxyError> {
        let observed = self.miner.lock().expect("miner").observe(&trace).map_err(ProxyError::Miner)?;
        let Some(candidate) = observed else {
            return Ok(None);
        };
        let verified = skillc_verify::verify(&candidate, &VerifyConfig::default())
            .map_err(ProxyError::Verify)?;
        self.store.promote_skill(&verified, None).map_err(ProxyError::Store)?;
        let hash = verified.structural_hash.to_hex().to_string();
        for trace in &candidate.traces {
            self.store.append_trace(&hash, trace).map_err(ProxyError::Store)?;
        }
        let _ = self.notifications.send(rpc::tools_list_changed());
        Ok(Some(hash))
    }
}

/// Map a proxy error to a JSON-RPC error code.
fn error_code(error: &ProxyError) -> i64 {
    match error {
        ProxyError::UnknownTool(_) | ProxyError::InvalidParams(_) => rpc::INVALID_PARAMS,
        ProxyError::Upstream { .. } => -32000, // upstream/server error
        ProxyError::Deopted { .. } => rpc::INTERNAL_ERROR, // unreachable: handled as a result
        _ => rpc::INTERNAL_ERROR,
    }
}

/// Wrap a tool output into an MCP `tools/call` result payload.
fn mcp_call_result(output: Value) -> Value {
    serde_json::json!({
        "content": [{ "type": "text", "text": output.to_string() }],
        "structuredContent": output,
        "isError": false,
    })
}

/// The virtual tool name for a promoted skill: its stored name when the
/// promoter gave one, otherwise a short hash — unambiguous either way.
fn virtual_tool_name(summary: &SkillSummary) -> String {
    match &summary.name {
        Some(name) => format!("{SKILL_TOOL_PREFIX}{name}"),
        None => format!("{SKILL_TOOL_PREFIX}{}", &summary.structural_hash[..12]),
    }
}

/// Human-readable `(server/tool)` chain for skill descriptions.
fn describe_chain(allowed_tools: &std::collections::BTreeSet<(String, String)>) -> String {
    allowed_tools
        .iter()
        .map(|(server, tool)| format!("{server}/{tool}"))
        .collect::<Vec<_>>()
        .join(" -> ")
}

/// The `(param index, JSON type)` pairs of a function's `IrOp::Param` ops.
fn function_params(function: &Function) -> BTreeMap<u32, JsonType> {
    function
        .blocks
        .iter()
        .flat_map(|block| &block.ops)
        .filter_map(|op| match op {
            IrOp::Param { index, schema } => Some((*index, *schema)),
            _ => None,
        })
        .collect()
}

/// JSON Schema for a compiled skill's inputs: one `p<index>` property per
/// `IrOp::Param`, all required.
fn input_schema(function: &Function) -> Value {
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    for (index, schema) in function_params(function) {
        properties.insert(format!("p{index}"), serde_json::json!({ "type": json_type_name(schema) }));
        required.push(Value::String(format!("p{index}")));
    }
    serde_json::json!({ "type": "object", "properties": properties, "required": required })
}

fn json_type_name(schema: JsonType) -> &'static str {
    match schema {
        JsonType::Null => "null",
        JsonType::Bool => "boolean",
        JsonType::Number => "number",
        JsonType::String => "string",
        JsonType::Array => "array",
        JsonType::Object => "object",
    }
}

/// Resolve `{"p0": ..., "p1": ...}` into the positional parameter vector the
/// sandbox expects, in `IrOp::Param` index order.
fn extract_params(function: &Function, arguments: &Value) -> Result<Vec<Value>, ProxyError> {
    let object = arguments
        .as_object()
        .ok_or_else(|| ProxyError::InvalidParams("arguments must be an object".into()))?;
    function_params(function)
        .keys()
        .map(|index| {
            object
                .get(&format!("p{index}"))
                .cloned()
                .ok_or_else(|| ProxyError::InvalidParams(format!("missing parameter p{index}")))
        })
        .collect()
}

/// Synchronous-to-async bridge: runs inside `spawn_blocking` on behalf of the
/// sandbox and drives async upstream calls via `Handle::block_on` (legal on
/// the blocking pool; never blocks a Tokio worker thread).
struct BridgeExecutor {
    upstreams: HashMap<String, Arc<dyn UpstreamServer>>,
    executions: Arc<Mutex<Vec<SkillExecution>>>,
    handle: tokio::runtime::Handle,
}

impl ToolExecutor for BridgeExecutor {
    fn call_tool(
        &mut self,
        server: &str,
        tool: &str,
        arguments: Value,
    ) -> Result<Value, ToolError> {
        let Some(upstream) = self.upstreams.get(server) else {
            return Err(ToolError::Failed(format!("unknown upstream server {server}")));
        };
        let output = self
            .handle
            .block_on(upstream.call_tool(tool.to_owned(), arguments.clone()))
            .map_err(|error| ToolError::Failed(format!("{server}/{tool}: {error}")))?;
        self.executions.lock().expect("execution log").push(SkillExecution {
            server: server.to_owned(),
            tool: tool.to_owned(),
            arguments,
        });
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skillc_ir::{Block, ValueId};

    #[test]
    fn param_schema_and_extraction_round_trip() {
        let function = Function {
            blocks: vec![Block {
                ops: vec![
                    IrOp::Param { index: 1, schema: JsonType::Number },
                    IrOp::Param { index: 0, schema: JsonType::String },
                    IrOp::Return { value: ValueId(0) },
                ],
            }],
        };
        let schema = input_schema(&function);
        assert_eq!(
            schema["properties"]["p1"],
            serde_json::json!({ "type": "number" })
        );
        assert_eq!(schema["required"], serde_json::json!(["p0", "p1"]));
        let params =
            extract_params(&function, &serde_json::json!({ "p0": "x", "p1": 7 })).unwrap();
        assert_eq!(params, vec![Value::String("x".into()), Value::from(7)]);
        assert!(extract_params(&function, &serde_json::json!({ "p0": "x" })).is_err());
    }

    #[test]
    fn virtual_names_prefer_stored_name_then_short_hash() {
        let named = SkillSummary {
            structural_hash: "ab".repeat(32),
            name: Some("triage".into()),
            allowed_tools: Default::default(),
            verified_runs: 1,
            hit_count: 0,
            deopt_count: 0,
            last_used_unix: None,
        };
        assert_eq!(virtual_tool_name(&named), "skillc__triage");
        let unnamed = SkillSummary { name: None, ..named };
        assert_eq!(virtual_tool_name(&unnamed), "skillc__abababababab");
    }
}
