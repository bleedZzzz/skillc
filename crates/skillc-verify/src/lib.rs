//! Deterministic replay equivalence verifier for `skillc` compiled skills.
//!
//! [`verify`] is the promotion gate between `skillc-miner` and deployment:
//! it compiles a [`PromotedCandidate`] once, then replays **every** recorded
//! trace inside `skillc-runtime`'s sandbox against a [`ReplayExecutor`] that
//! serves the recorded tool responses and asserts the skill issues the exact
//! recorded sequence of tool calls with identical arguments. A candidate is
//! promotable only when every run completes with 100% equivalence: same
//! calls, same arguments, same final output, no deopts, and every run well
//! inside the configured fuel / memory / handle budgets.
//!
//! Like the crates it verifies, this crate is pure and synchronous.

#![forbid(unsafe_code)]

use skillc_codegen::compile;
use skillc_ir::{Function, IrOp};
use skillc_miner::{PromotedCandidate, ToolCall};
use skillc_runtime::{
    CompiledSkill, ExecutionOutcome, RuntimeError, SkillRuntime, ToolError, ToolExecutor,
};
use std::collections::BTreeSet;

/// Verification policy: resource budgets forwarded verbatim to
/// [`SkillRuntime`]'s `with_*` builders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyConfig {
    /// Per-execution wasmtime fuel budget.
    pub fuel_budget: u64,
    /// Guest linear-memory cap in bytes.
    pub max_memory_bytes: u64,
    /// Per-execution host handle-table byte budget.
    pub max_handle_bytes: u64,
    /// Per-execution cap on retained value handles.
    pub max_handles: usize,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            fuel_budget: skillc_runtime::DEFAULT_FUEL_BUDGET,
            max_memory_bytes: skillc_runtime::DEFAULT_MAX_MEMORY_BYTES,
            max_handle_bytes: skillc_runtime::DEFAULT_MAX_HANDLE_BYTES,
            max_handles: skillc_runtime::DEFAULT_MAX_HANDLES,
        }
    }
}

/// How a replayed tool call diverged from the recorded trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayMismatch {
    /// The skill invoked a `(server, tool)` pair other than the recorded one.
    ToolMismatch {
        expected_server: String,
        expected_tool: String,
        actual_server: String,
        actual_tool: String,
    },
    /// The resolved arguments differ from the recorded ones.
    ArgumentMismatch {
        expected: serde_json::Value,
        actual: serde_json::Value,
    },
    /// The skill invoked more tools than the trace recorded.
    UnexpectedCall,
}

/// Deterministic replay executor (`skillc_runtime::ToolExecutor`): serves the
/// recorded outputs of one trace, in order, with zero real side effects, and
/// asserts each `call_tool` matches the next recorded step exactly.
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayExecutor {
    steps: Vec<ToolCall>,
    next: usize,
    /// The structured divergence that caused the last rejection, if any.
    pub mismatch: Option<ReplayMismatch>,
}

impl ReplayExecutor {
    /// An executor for one recorded trace, positioned before its first step.
    pub fn new(steps: Vec<ToolCall>) -> Self {
        Self {
            steps,
            next: 0,
            mismatch: None,
        }
    }

    /// Number of recorded steps consumed so far.
    pub fn consumed(&self) -> usize {
        self.next
    }
}

impl ToolExecutor for ReplayExecutor {
    fn call_tool(
        &mut self,
        server: &str,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, ToolError> {
        let Some(step) = self.steps.get(self.next) else {
            self.mismatch = Some(ReplayMismatch::UnexpectedCall);
            return Err(ToolError::Failed(format!(
                "unexpected call #{}: {server}/{tool} — trace records only {} steps",
                self.next + 1,
                self.steps.len()
            )));
        };
        if step.server != server || step.tool != tool {
            let detail = ReplayMismatch::ToolMismatch {
                expected_server: step.server.clone(),
                expected_tool: step.tool.clone(),
                actual_server: server.to_string(),
                actual_tool: tool.to_string(),
            };
            self.mismatch = Some(detail);
            return Err(ToolError::Failed(format!(
                "call #{}: expected {}/{}, skill invoked {}/{}",
                self.next + 1,
                step.server,
                step.tool,
                server,
                tool
            )));
        }
        if step.arguments != args {
            self.mismatch = Some(ReplayMismatch::ArgumentMismatch {
                expected: step.arguments.clone(),
                actual: args,
            });
            return Err(ToolError::Failed(format!(
                "call #{} ({}/{}): arguments differ from the recorded step",
                self.next + 1,
                step.server,
                step.tool
            )));
        }
        let output = step.output.clone();
        self.next += 1;
        Ok(output)
    }
}

/// Why a candidate was rejected from promotion.
#[derive(Debug, Clone, PartialEq)]
pub enum VerifyError {
    /// The candidate is structurally unusable (no traces, mismatched
    /// replay-input counts, or a trace without steps).
    InvalidCandidate(String),
    /// `skillc_codegen::compile` rejected the function.
    Codegen(String),
    /// The sandbox rejected the module or broke the host ABI.
    Sandbox(String),
    /// A replayed run deoptimized (a `Guard` failed or a capability was
    /// missing); the skill must fall back to raw atomic tools.
    Deopted { run: usize, detail: String },
    /// A replayed run exhausted its fuel budget.
    FuelExhausted { run: usize },
    /// A replayed run exceeded the handle or guest-memory limit.
    ResourceLimit { run: usize, detail: String },
    /// A replayed run called a tool outside the derived allowlist.
    ToolBlocked {
        run: usize,
        server: String,
        tool: String,
    },
    /// A replayed call's resolved arguments differ from the recorded ones.
    ArgumentMismatch {
        run: usize,
        step: usize,
        expected: serde_json::Value,
        actual: serde_json::Value,
    },
    /// A replayed call hit a `(server, tool)` pair other than the recorded one.
    ToolMismatch {
        run: usize,
        step: usize,
        expected_server: String,
        expected_tool: String,
        actual_server: String,
        actual_tool: String,
    },
    /// A replayed run invoked more tools than the trace records.
    UnexpectedCall { run: usize, step: usize },
    /// A replayed run completed while recorded steps were never consumed.
    UnconsumedSteps { run: usize, remaining: usize },
    /// A replayed run completed with a final output different from the
    /// recorded final step's output.
    OutputMismatch {
        run: usize,
        expected: serde_json::Value,
        actual: serde_json::Value,
    },
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidCandidate(detail) => write!(f, "invalid candidate: {detail}"),
            Self::Codegen(detail) => write!(f, "compilation failed: {detail}"),
            Self::Sandbox(detail) => write!(f, "sandbox failure: {detail}"),
            Self::Deopted { run, detail } => write!(f, "run {run} deoptimized: {detail}"),
            Self::FuelExhausted { run } => write!(f, "run {run} exhausted its fuel budget"),
            Self::ResourceLimit { run, detail } => {
                write!(f, "run {run} hit a resource limit: {detail}")
            }
            Self::ToolBlocked { run, server, tool } => {
                write!(f, "run {run} called unlisted tool {server}/{tool}")
            }
            Self::ArgumentMismatch {
                run,
                step,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "run {run} call {step} argument mismatch: expected {expected}, got {actual}"
                )
            }
            Self::ToolMismatch {
                run,
                step,
                expected_server,
                expected_tool,
                actual_server,
                actual_tool,
            } => {
                write!(
                    f,
                    "run {run} call {step} tool mismatch: expected {expected_server}/{expected_tool}, got {actual_server}/{actual_tool}"
                )
            }
            Self::UnexpectedCall { run, step } => {
                write!(f, "run {run} made an unexpected call at step {step}")
            }
            Self::UnconsumedSteps { run, remaining } => {
                write!(f, "run {run} left {remaining} recorded steps unconsumed")
            }
            Self::OutputMismatch {
                run,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "run {run} output mismatch: expected {expected}, got {actual}"
                )
            }
        }
    }
}

impl std::error::Error for VerifyError {}

/// A skill that passed 100% replay equivalence on every recorded trace.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedSkill {
    /// Structural BLAKE3 hash of the promoted cluster.
    pub structural_hash: blake3::Hash,
    /// BLAKE3 digest of the compiled `.wasm` bytecode.
    pub wasm_hash: blake3::Hash,
    /// The raw `.wasm` bytes, ready to persist and deploy.
    pub wasm_bytes: Vec<u8>,
    /// The synthesized SSA function that was compiled.
    pub function: Function,
    /// The exact `(server, tool)` allowlist derived from the function's
    /// `CallTool` ops.
    pub allowed_tools: BTreeSet<(String, String)>,
    /// How many recorded traces were replayed successfully.
    pub verified_runs: usize,
    /// The highest fuel consumption observed across all replay runs.
    pub max_fuel_used: u64,
}

/// The minimal capability allowlist: every `(server, tool)` pair referenced
/// by a `CallTool` op in `function`, nothing else.
fn allowed_tools(function: &Function) -> BTreeSet<(String, String)> {
    function
        .blocks
        .iter()
        .flat_map(|block| &block.ops)
        .filter_map(|op| match op {
            IrOp::CallTool { server, tool, .. } => Some((server.clone(), tool.clone())),
            _ => None,
        })
        .collect()
}

/// Verify a promoted candidate by deterministic replay of every recorded
/// trace inside the sandbox.
///
/// Compiles `candidate.function` once, builds one `SkillRuntime` wired to
/// `config`'s budgets and to the minimal capability allowlist derived from
/// the function's `CallTool` ops, then replays every trace with its
/// `replay_inputs`. Returns a [`VerifiedSkill`] only when every run
/// completes with the exact recorded call sequence, arguments, and final
/// output — any deopt, fuel exhaustion, resource-limit hit, divergence, or
/// unconsumed step rejects promotion with a structured [`VerifyError`].
pub fn verify(
    candidate: &PromotedCandidate,
    config: &VerifyConfig,
) -> Result<VerifiedSkill, VerifyError> {
    if candidate.traces.is_empty() {
        return Err(VerifyError::InvalidCandidate(
            "candidate has no traces".into(),
        ));
    }
    if candidate.replay_inputs.len() != candidate.traces.len() {
        return Err(VerifyError::InvalidCandidate(format!(
            "{} replay inputs for {} traces",
            candidate.replay_inputs.len(),
            candidate.traces.len()
        )));
    }

    // Compile once; the resulting artifact is reused for every replay run.
    let wasm_bytes =
        compile(&candidate.function).map_err(|error| VerifyError::Codegen(error.to_string()))?;
    let wasm_hash = blake3::hash(&wasm_bytes);
    let allowed_tools = allowed_tools(&candidate.function);

    let mut runtime =
        SkillRuntime::new().map_err(|error| VerifyError::Sandbox(error.to_string()))?;
    for (server, tool) in &allowed_tools {
        runtime = runtime.allow_tool(server.as_str(), tool.as_str());
    }
    let runtime = runtime
        .with_fuel_budget(config.fuel_budget)
        .with_max_memory(config.max_memory_bytes)
        .with_max_handle_bytes(config.max_handle_bytes)
        .with_max_handles(config.max_handles);
    let skill: CompiledSkill = runtime
        .compile(&wasm_bytes)
        .map_err(|error| VerifyError::Sandbox(error.to_string()))?;

    let mut max_fuel_used = 0u64;
    for (run, (trace, inputs)) in candidate
        .traces
        .iter()
        .zip(&candidate.replay_inputs)
        .enumerate()
    {
        if trace.steps.is_empty() {
            return Err(VerifyError::InvalidCandidate(format!(
                "trace {run} has no steps"
            )));
        }
        let (outcome, executor) =
            runtime.execute(&skill, inputs, ReplayExecutor::new(trace.steps.clone()));
        max_fuel_used = match &outcome {
            // Fuel accounting only makes sense once the run got off the
            // ground; failed outcomes are rejected below regardless.
            Ok(outcome) => {
                let fuel = match outcome {
                    ExecutionOutcome::Completed { fuel_consumed, .. }
                    | ExecutionOutcome::Deopted { fuel_consumed, .. } => *fuel_consumed,
                };
                max_fuel_used.max(fuel)
            }
            Err(_) => max_fuel_used,
        };

        match outcome {
            Ok(ExecutionOutcome::Completed { result, .. }) => {
                if executor.consumed() < trace.steps.len() {
                    return Err(VerifyError::UnconsumedSteps {
                        run,
                        remaining: trace.steps.len() - executor.consumed(),
                    });
                }
                // 100% equivalence: the completed output must equal the
                // recorded final step's output exactly.
                let expected = &trace.steps.last().expect("checked non-empty").output;
                if &result != expected {
                    return Err(VerifyError::OutputMismatch {
                        run,
                        expected: expected.clone(),
                        actual: result,
                    });
                }
            }
            Ok(ExecutionOutcome::Deopted { detail, .. }) => {
                return Err(VerifyError::Deopted { run, detail });
            }
            Err(RuntimeError::FuelExhausted) => {
                return Err(VerifyError::FuelExhausted { run });
            }
            Err(RuntimeError::ToolBlocked { server, tool }) => {
                return Err(VerifyError::ToolBlocked { run, server, tool });
            }
            Err(RuntimeError::HandleBudgetExceeded) => {
                return Err(VerifyError::ResourceLimit {
                    run,
                    detail: "host handle budget exceeded".into(),
                });
            }
            Err(RuntimeError::ToolFailed(_)) => {
                let step = executor.consumed();
                return Err(match executor.mismatch {
                    Some(ReplayMismatch::ArgumentMismatch { expected, actual }) => {
                        VerifyError::ArgumentMismatch {
                            run,
                            step,
                            expected,
                            actual,
                        }
                    }
                    Some(ReplayMismatch::ToolMismatch {
                        expected_server,
                        expected_tool,
                        actual_server,
                        actual_tool,
                    }) => VerifyError::ToolMismatch {
                        run,
                        step,
                        expected_server,
                        expected_tool,
                        actual_server,
                        actual_tool,
                    },
                    Some(ReplayMismatch::UnexpectedCall) => {
                        VerifyError::UnexpectedCall { run, step }
                    }
                    None => {
                        VerifyError::Sandbox("executor failed without a recorded mismatch".into())
                    }
                });
            }
            Err(RuntimeError::Sandbox(detail)) => {
                return Err(VerifyError::Sandbox(detail));
            }
        }
    }

    Ok(VerifiedSkill {
        structural_hash: candidate.hash,
        wasm_hash,
        wasm_bytes,
        function: candidate.function.clone(),
        allowed_tools,
        verified_runs: candidate.traces.len(),
        max_fuel_used,
    })
}

#[cfg(test)]
mod tests;
