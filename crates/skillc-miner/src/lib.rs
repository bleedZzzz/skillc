#![forbid(unsafe_code)]

//! Trace normalization and hot-path mining for `skillc`.
//!
//! Raw MCP tool traces contain concrete runtime literals (`"alice@acme.com"`,
//! `issue_id: 402`). The miner lifts those literals into symbolic dataflow
//! references ([`lift`]), groups structurally identical runs by a canonical
//! BLAKE3 hash ([`structural_hash`]), and — once the promotion threshold is
//! reached — generalizes across runs and synthesizes a parameterized
//! [`skillc_ir::Function`] ([`synthesize`]).
//!
//! This crate is pure, IO-free Rust: callers record [`Trace`]s and feed them
//! to [`Miner::observe`]; there is no storage, stdio, or networking here.

pub mod lift;
pub mod synthesize;

pub use lift::{is_distinguishing, lift, LiftedStep, LiftedTrace, Source, SymbolicValue};
pub use synthesize::{synthesize, SynthesisOutput};

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One recorded MCP tool invocation: its request and its JSON response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub server: String,
    pub tool: String,
    pub arguments: serde_json::Value,
    pub output: serde_json::Value,
    /// Whether the upstream call succeeded. The spec requires a 100% success
    /// rate for promotion, so runs with a failed step never count.
    pub success: bool,
}

/// A recorded agent trajectory: the agent-supplied trigger parameters plus
/// the tool calls they caused, in execution order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trace {
    pub trigger: serde_json::Value,
    pub steps: Vec<ToolCall>,
}

/// Promotion thresholds (spec defaults: `min_runs = 3`, `min_steps = 2`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MinerConfig {
    /// Successful structurally identical runs required before synthesis.
    pub min_runs: usize,
    /// Minimum number of tool steps a promotable trajectory must have.
    pub min_steps: usize,
}

impl Default for MinerConfig {
    fn default() -> Self {
        Self {
            min_runs: 3,
            min_steps: 2,
        }
    }
}

#[derive(Debug, Default)]
struct Cluster {
    /// The recorded runs that formed the cluster, parallel to `runs`.
    traces: Vec<Trace>,
    runs: Vec<LiftedTrace>,
    promoted: bool,
}

/// In-memory hot-path miner. Cluster key is the structural BLAKE3 hash; only
/// fully successful runs of at least `min_steps` steps accumulate.
#[derive(Debug, Default)]
pub struct Miner {
    config: MinerConfig,
    clusters: HashMap<blake3::Hash, Cluster>,
}

/// Why mining or synthesis failed.
#[derive(Debug, Clone, PartialEq)]
pub enum MinerError {
    /// A lockstep template walk found a structural difference. Unreachable
    /// for traces that share a structural hash; kept as a defensive guard.
    InconsistentShape,
    /// The synthesized function failed [`skillc_ir::validate`] — an internal
    /// invariant breach, never a property of the input traces.
    InvalidFunction(String),
}

impl std::fmt::Display for MinerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InconsistentShape => write!(f, "clustered traces disagree on template shape"),
            Self::InvalidFunction(detail) => {
                write!(f, "synthesized function failed validation: {detail}")
            }
        }
    }
}

impl std::error::Error for MinerError {}

/// A hot path ready for compilation and equivalence verification.
#[derive(Debug, Clone, PartialEq)]
pub struct PromotedCandidate {
    /// Structural BLAKE3 hash of the promoted cluster.
    pub hash: blake3::Hash,
    /// Synthesized, validated SSA function.
    pub function: skillc_ir::Function,
    /// The recorded runs that formed the cluster, in observation order.
    pub traces: Vec<Trace>,
    /// For each recorded trace, the exact argument list for `function`'s
    /// `IrOp::Param` inputs, indexed by param index — so `skillc-verify` can
    /// replay every run directly, without re-mining.
    pub replay_inputs: Vec<Vec<serde_json::Value>>,
}

impl Miner {
    pub fn new(config: MinerConfig) -> Self {
        Self {
            config,
            clusters: HashMap::new(),
        }
    }

    /// Record one observed run.
    ///
    /// Returns a [`PromotedCandidate`] exactly once, on the observation that
    /// pushes a cluster to the promotion threshold. Runs with a failed step
    /// or fewer than `min_steps` steps are ignored: they can never contribute
    /// to promotion (100% success rate requirement).
    ///
    /// # Errors
    ///
    /// Returns [`MinerError`] if cross-run generalization finds an
    /// inconsistency (defensive) or the synthesized function fails IR
    /// validation.
    pub fn observe(&mut self, trace: &Trace) -> Result<Option<PromotedCandidate>, MinerError> {
        if trace.steps.len() < self.config.min_steps {
            return Ok(None);
        }
        if !trace.steps.iter().all(|step| step.success) {
            return Ok(None);
        }
        let lifted = lift(trace);
        let hash = structural_hash(&lifted);
        let cluster = self.clusters.entry(hash).or_default();
        cluster.traces.push(trace.clone());
        cluster.runs.push(lifted);
        if cluster.promoted || cluster.runs.len() < self.config.min_runs {
            return Ok(None);
        }
        cluster.promoted = true;
        let output = synthesize(&cluster.runs)?;
        let candidate = PromotedCandidate {
            hash,
            function: output.function,
            traces: cluster.traces.clone(),
            replay_inputs: output.replay_inputs,
        };
        // Memory cap: the promoted runs now live in the store's trace log;
        // retaining them here let an in-memory cluster grow without bound.
        cluster.traces.clear();
        cluster.runs.clear();
        Ok(Some(candidate))
    }
}

/// Canonical BLAKE3 hash of a lifted trace's structure: per step, the server,
/// the tool, and the lifted argument shape.
///
/// Literal leaves contribute only their JSON type, so runs that differ only
/// in concrete values hash together. References are part of the structure
/// (source + JSON path), so a run where a value happened to link and a run
/// where it did not land in different clusters — the coincidence filter.
/// The trigger's shape is deliberately not hashed; it contributes values at
/// referenced paths during synthesis.
pub fn structural_hash(lifted: &LiftedTrace) -> blake3::Hash {
    let mut hasher = blake3::Hasher::new();
    for step in &lifted.steps {
        hasher.update(step.server.as_bytes());
        hasher.update(&[0x1f]);
        hasher.update(step.tool.as_bytes());
        hasher.update(&[0x1f]);
        hasher.update(shape(&step.args_template).as_bytes());
        hasher.update(&[0x1e]);
    }
    hasher.finalize()
}

fn shape(value: &SymbolicValue) -> String {
    match value {
        SymbolicValue::Ref { source, path } => match source {
            Source::Trigger => format!("t({path})"),
            Source::Step(step) => format!("r({step},{path})"),
        },
        SymbolicValue::Literal(value) => format!("v:{}", json_type_name(value)),
        SymbolicValue::Array(items) => {
            let inner: Vec<String> = items.iter().map(shape).collect();
            format!("[{}]", inner.join(","))
        }
        SymbolicValue::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(key, value)| format!("{key}:{}", shape(value)))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
    }
}

fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "bool",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests;
