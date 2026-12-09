//! Cross-run generalization and IR synthesis (spec steps 5.2.2–5.2.4).
//!
//! All runs in a cluster share one structural hash, so their lifted step
//! templates agree in shape. Synthesis walks them in lockstep:
//! - fields identical across every run stay constant literals;
//! - fields that vary across runs become [`skillc_ir::IrOp::Param`] inputs,
//!   one per distinct trigger field (deduplicated) and one per varying
//!   literal position;
//! - step-output references become deduplicated [`skillc_ir::IrOp::JsonExtract`]
//!   ops, each immediately followed by a [`skillc_ir::IrOp::Guard`] pinning
//!   the JSON type observed in the representative run — an upstream schema
//!   change then deopts cleanly at runtime instead of passing null downstream.
//!
//! The emitted function is a single block — params, then per step the
//! extracts (with guards) it needs followed by its `call_tool`, then `return`
//! — so every SSA use is dominated by its definition by construction. The
//! result is checked with [`skillc_ir::validate`] before being returned.

use crate::lift::{LiftedTrace, Source, SymbolicValue};
use crate::MinerError;
use skillc_ir::{Block, DeoptReason, Function, IrOp, JsonType, Predicate, ValueId, ValueTemplate};
use std::collections::{BTreeMap, HashMap};

/// What [`synthesize`] produced for a promoted cluster.
#[derive(Debug, Clone, PartialEq)]
pub struct SynthesisOutput {
    pub function: Function,
    /// For each run (in cluster order), the exact argument list for the
    /// function's `IrOp::Param` inputs, indexed by param index.
    pub replay_inputs: Vec<Vec<serde_json::Value>>,
}

/// Generalize the cluster's runs in lockstep and emit a parameterized SSA
/// function plus per-run replay inputs.
///
/// # Errors
///
/// Returns [`MinerError::InconsistentShape`] if runs disagree structurally
/// (unreachable for same-hash clusters, kept as a defensive guard) and
/// [`MinerError::InvalidFunction`] if the emitted function fails IR
/// validation.
pub fn synthesize(runs: &[LiftedTrace]) -> Result<SynthesisOutput, MinerError> {
    let (first, rest) = runs.split_first().ok_or(MinerError::InconsistentShape)?;
    for run in rest {
        if run.steps.len() != first.steps.len() {
            return Err(MinerError::InconsistentShape);
        }
    }
    for run in rest {
        for (a, b) in first.steps.iter().zip(run.steps.iter()) {
            if a.server != b.server || a.tool != b.tool {
                return Err(MinerError::InconsistentShape);
            }
        }
    }

    let mut synth = Synth {
        outputs: first.steps.iter().map(|step| step.output.clone()).collect(),
        ..Synth::default()
    };
    let triggers: Vec<&serde_json::Value> = runs.iter().map(|run| &run.trigger).collect();

    for k in 0..first.steps.len() {
        let templates: Vec<&SymbolicValue> =
            runs.iter().map(|run| &run.steps[k].args_template).collect();
        let args_template = build_value(&templates, &triggers, &mut synth)?;
        let server = first.steps[k].server.clone();
        let tool = first.steps[k].tool.clone();
        let id = synth.push(IrOp::CallTool { server, tool, args_template });
        synth.call_ids.push(id);
    }

    let return_value = *synth.call_ids.last().ok_or(MinerError::InconsistentShape)?;
    synth.push(IrOp::Return { value: return_value });

    let function = Function { blocks: vec![Block { ops: std::mem::take(&mut synth.ops) }] };
    skillc_ir::validate(&function).map_err(|error| MinerError::InvalidFunction(error.to_string()))?;
    let replay_inputs = replay_inputs(&synth.params, runs, &triggers)?;
    Ok(SynthesisOutput { function, replay_inputs })
}

#[derive(Default)]
struct Synth {
    ops: Vec<IrOp>,
    /// One entry per emitted param, in param-index order: how to recover the
    /// value from a recorded run.
    params: Vec<ParamSource>,
    /// Deduplicated (source step, path) → extracted value.
    extracts: HashMap<(usize, String), ValueId>,
    /// Deduplicated trigger path → param value: one input per trigger field,
    /// however many steps consume it.
    trigger_params: HashMap<String, ValueId>,
    /// Per-step call-tool result values, indexed by step.
    call_ids: Vec<ValueId>,
    /// Representative run's step outputs, indexed by step: pins guard types.
    outputs: Vec<serde_json::Value>,
}

/// How a param's concrete value is recovered from a recorded run.
enum ParamSource {
    /// The parameter's value in each recorded run, in run order.
    Literals(Vec<serde_json::Value>),
    /// The parameter's value lives at this path in every run's trigger.
    TriggerRef(String),
}

impl Synth {
    fn push(&mut self, op: IrOp) -> ValueId {
        let id = ValueId(self.ops.len() as u32);
        self.ops.push(op);
        id
    }

    fn param(&mut self, source: ParamSource, sample: &serde_json::Value) -> ValueId {
        let schema = json_schema(sample);
        let index = self.params.len() as u32;
        self.params.push(source);
        self.push(IrOp::Param { index, schema })
    }

    /// One extract (plus type guard) per (source step, path), deduplicated
    /// across the whole function so repeated reads reuse the same SSA value.
    fn extract(&mut self, step: usize, path: &str) -> Result<ValueId, MinerError> {
        if let Some(&id) = self.extracts.get(&(step, path.to_owned())) {
            return Ok(id);
        }
        let source = *self.call_ids.get(step).ok_or(MinerError::InconsistentShape)?;
        let id = self.push(IrOp::JsonExtract { source, path: path.to_owned() });
        let output = self.outputs.get(step).ok_or(MinerError::InconsistentShape)?;
        let schema = json_schema(json_get(output, path).ok_or(MinerError::InconsistentShape)?);
        self.push(IrOp::Guard {
            condition: Predicate::JsonIs { source: id, schema },
            on_fail: DeoptReason::PredicateFailed {
                detail: format!("step {step} output at {path} is no longer {schema:?}"),
            },
        });
        self.extracts.insert((step, path.to_owned()), id);
        Ok(id)
    }
}

/// Build one template position from the per-run templates at that position.
fn build_value(
    templates: &[&SymbolicValue],
    triggers: &[&serde_json::Value],
    synth: &mut Synth,
) -> Result<ValueTemplate, MinerError> {
    match templates[0] {
        SymbolicValue::Ref { source, path } => {
            for other in templates.iter().skip(1) {
                match other {
                    SymbolicValue::Ref { source: s, path: p } if s == source && p == path => {}
                    _ => return Err(MinerError::InconsistentShape),
                }
            }
            match source {
                Source::Step(step) => {
                    let id = synth.extract(*step, path)?;
                    Ok(ValueTemplate::Ref { id })
                }
                // Trigger references resolve to the underlying values: the
                // same constant in every run stays constant; otherwise the
                // field is one skill input, deduplicated across all uses.
                Source::Trigger => {
                    if let Some(&id) = synth.trigger_params.get(path.as_str()) {
                        return Ok(ValueTemplate::Ref { id });
                    }
                    let values = trigger_values(triggers, path)?;
                    let template =
                        const_or_param(&values, ParamSource::TriggerRef(path.clone()), synth);
                    if let ValueTemplate::Ref { id } = template {
                        synth.trigger_params.insert(path.clone(), id);
                    }
                    Ok(template)
                }
            }
        }
        SymbolicValue::Literal(value) => {
            let mut values = vec![value.clone()];
            for other in templates.iter().skip(1) {
                match other {
                    SymbolicValue::Literal(v) => values.push(v.clone()),
                    _ => return Err(MinerError::InconsistentShape),
                }
            }
            Ok(const_or_param(&values, ParamSource::Literals(values.clone()), synth))
        }
        SymbolicValue::Array(items) => {
            let mut built = Vec::with_capacity(items.len());
            for i in 0..items.len() {
                built.push(build_value(&nth_of(templates, i)?, triggers, synth)?);
            }
            Ok(ValueTemplate::Array(built))
        }
        SymbolicValue::Object(map) => {
            let mut built = BTreeMap::new();
            for key in map.keys() {
                let mut per_run = Vec::with_capacity(templates.len());
                for template in templates {
                    match template {
                        SymbolicValue::Object(o) => {
                            per_run.push(o.get(key).ok_or(MinerError::InconsistentShape)?);
                        }
                        _ => return Err(MinerError::InconsistentShape),
                    }
                }
                built.insert(key.clone(), build_value(&per_run, triggers, synth)?);
            }
            Ok(ValueTemplate::Object(built))
        }
    }
}

fn nth_of<'a>(
    templates: &[&'a SymbolicValue],
    index: usize,
) -> Result<Vec<&'a SymbolicValue>, MinerError> {
    templates
        .iter()
        .map(|template| match template {
            SymbolicValue::Array(items) => {
                items.get(index).ok_or(MinerError::InconsistentShape)
            }
            _ => Err(MinerError::InconsistentShape),
        })
        .collect()
}

/// Identical in every run → constant literal; otherwise a new input param
/// whose per-run values travel in `source` for replay.
fn const_or_param(
    values: &[serde_json::Value],
    source: ParamSource,
    synth: &mut Synth,
) -> ValueTemplate {
    if values.iter().all(|value| value == &values[0]) {
        ValueTemplate::Literal(values[0].clone())
    } else {
        ValueTemplate::Ref { id: synth.param(source, &values[0]) }
    }
}

/// Column-wise param resolution, transposed to per-run argument lists.
fn replay_inputs(
    params: &[ParamSource],
    runs: &[LiftedTrace],
    triggers: &[&serde_json::Value],
) -> Result<Vec<Vec<serde_json::Value>>, MinerError> {
    let columns = params
        .iter()
        .map(|source| match source {
            ParamSource::Literals(values) => Ok(values.clone()),
            ParamSource::TriggerRef(path) => trigger_values(triggers, path),
        })
        .collect::<Result<Vec<_>, MinerError>>()?;
    Ok((0..runs.len())
        .map(|run| columns.iter().map(|column| column[run].clone()).collect())
        .collect())
}

fn trigger_values(
    triggers: &[&serde_json::Value],
    path: &str,
) -> Result<Vec<serde_json::Value>, MinerError> {
    triggers
        .iter()
        .map(|trigger| {
            json_get(trigger, path)
                .cloned()
                .ok_or(MinerError::InconsistentShape)
        })
        .collect()
}

fn json_schema(value: &serde_json::Value) -> JsonType {
    match value {
        serde_json::Value::Null => JsonType::Null,
        serde_json::Value::Bool(_) => JsonType::Bool,
        serde_json::Value::Number(_) => JsonType::Number,
        serde_json::Value::String(_) => JsonType::String,
        serde_json::Value::Array(_) => JsonType::Array,
        serde_json::Value::Object(_) => JsonType::Object,
    }
}

/// Resolve a lifted `$`-path (e.g. `$.a.b[0]`) inside a JSON value.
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

#[cfg(test)]
mod tests;
