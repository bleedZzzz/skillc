//! Cross-run generalization and IR synthesis (spec steps 5.2.2–5.2.4).
//!
//! All runs in a cluster share one structural hash, so their lifted step
//! templates agree in shape. Synthesis walks them in lockstep:
//! - fields identical across every run stay constant literals;
//! - fields that vary across runs become [`skillc_ir::IrOp::Param`] inputs;
//! - step-output references become [`skillc_ir::IrOp::JsonExtract`] ops whose
//!   extracted value is bound into the tool-call template as `{"$ref": id}`.
//!
//! The emitted function is a single block — params, then per step the
//! extracts it needs followed by its `call_tool`, then `return` — so every
//! SSA use is dominated by its definition by construction. The result is
//! checked with [`skillc_ir::validate`] before being returned.

use crate::lift::{LiftedTrace, Source, SymbolicValue};
use crate::MinerError;
use skillc_ir::{Block, Function, IrOp, JsonType, ValueId, ValueTemplate};
use std::collections::{BTreeMap, HashMap};

/// Generalize the cluster's runs in lockstep and emit a parameterized SSA
/// function.
///
/// # Errors
///
/// Returns [`MinerError::InconsistentShape`] if runs disagree structurally
/// (unreachable for same-hash clusters, kept as a defensive guard) and
/// [`MinerError::InvalidFunction`] if the emitted function fails IR
/// validation.
pub fn synthesize(runs: &[LiftedTrace]) -> Result<Function, MinerError> {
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

    let mut synth = Synth::default();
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

    let function = Function { blocks: vec![Block { ops: synth.ops }] };
    skillc_ir::validate(&function).map_err(|error| MinerError::InvalidFunction(error.to_string()))?;
    Ok(function)
}

#[derive(Default)]
struct Synth {
    ops: Vec<IrOp>,
    params: Vec<JsonType>,
    extracts: HashMap<(usize, String), ValueId>,
    call_ids: Vec<ValueId>,
}

impl Synth {
    fn push(&mut self, op: IrOp) -> ValueId {
        let id = ValueId(self.ops.len() as u32);
        self.ops.push(op);
        id
    }

    fn param(&mut self, sample: &serde_json::Value) -> ValueId {
        let schema = json_schema(sample);
        let index = self.params.len() as u32;
        self.params.push(schema);
        self.push(IrOp::Param { index, schema })
    }

    /// One [`IrOp::JsonExtract`] per (source step, path), deduplicated across
    /// the whole function so repeated reads reuse the same SSA value.
    fn extract(&mut self, step: usize, path: &str) -> Result<ValueId, MinerError> {
        if let Some(&id) = self.extracts.get(&(step, path.to_owned())) {
            return Ok(id);
        }
        let source = *self.call_ids.get(step).ok_or(MinerError::InconsistentShape)?;
        let id = self.push(IrOp::JsonExtract { source, path: path.to_owned() });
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
                // same constant in every run stays constant, otherwise the
                // field is a skill input.
                Source::Trigger => {
                    let values = trigger_values(triggers, path)?;
                    Ok(const_or_param(&values, synth))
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
            Ok(const_or_param(&values, synth))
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

/// Identical in every run → constant literal; otherwise a new input param.
fn const_or_param(values: &[serde_json::Value], synth: &mut Synth) -> ValueTemplate {
    if values.iter().all(|value| value == &values[0]) {
        ValueTemplate::Literal(values[0].clone())
    } else {
        ValueTemplate::Ref { id: synth.param(&values[0]) }
    }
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
