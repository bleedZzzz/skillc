//! Value-to-symbol lifting: rewrite concrete argument literals into symbolic
//! references to earlier outputs (dataflow tainting, spec step 5.2.1).

use crate::Trace;
use skillc_ir::{encode_path, PathSegment};
use std::collections::BTreeMap;

/// Where a lifted value came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The agent-supplied trigger parameters.
    Trigger,
    /// The JSON output of the 0-based step `n`.
    Step(usize),
}

/// A lifted argument template: concrete leaves plus symbolic references.
#[derive(Debug, Clone, PartialEq)]
pub enum SymbolicValue {
    Ref { source: Source, path: String },
    Literal(serde_json::Value),
    Array(Vec<SymbolicValue>),
    Object(BTreeMap<String, SymbolicValue>),
}

/// One lifted step.
#[derive(Debug, Clone, PartialEq)]
pub struct LiftedStep {
    pub server: String,
    pub tool: String,
    pub args_template: SymbolicValue,
    /// The recorded JSON output, carried so synthesis can pin extract guard
    /// types to what was actually observed.
    pub output: serde_json::Value,
}

/// A lifted trace. The trigger is carried along because synthesis resolves
/// trigger references against it, but it is not part of the structural hash.
#[derive(Debug, Clone, PartialEq)]
pub struct LiftedTrace {
    pub trigger: serde_json::Value,
    pub steps: Vec<LiftedStep>,
}

/// Numbers at or below this magnitude are too common to link on (`1`, `9`).
pub const MIN_LINKED_NUMBER_MAGNITUDE: f64 = 10.0;
/// Strings shorter than this are too common to link on (`"hi"`).
pub const MIN_LINKED_STRING_LEN: usize = 3;

/// Whether a scalar is specific enough to serve as a dataflow link.
///
/// This is the linking rule that keeps coincidental matches out: booleans and
/// nulls are never linked; numbers need `|v| >= 10`; strings need at least 3
/// characters. `true`, `1`, and `"hi"` therefore always stay literals, even
/// when an earlier output happens to contain the same value.
pub fn is_distinguishing(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => s.chars().count() >= MIN_LINKED_STRING_LEN,
        serde_json::Value::Number(n) => {
            matches!(n.as_f64(), Some(f) if f.abs() >= MIN_LINKED_NUMBER_MAGNITUDE)
        }
        _ => false,
    }
}

/// Lift one trace: replace argument leaves that equal a distinguishing value
/// from the trigger or an earlier step's output with symbolic references.
///
/// Matching rules (deterministic by construction):
/// - **Temporal-first:** sources are searched trigger first, then steps
///   `0..k` in order; the first source containing the value wins.
/// - **Lexicographic-first:** within one source, the first matching path in
///   sorted key order wins, so duplicate values resolve identically everywhere.
/// - **Leaves only:** arrays and objects are recursed into, never matched
///   wholesale; only scalars can link.
pub fn lift(trace: &Trace) -> LiftedTrace {
    let mut sources: Vec<SourceEntry<'_>> = Vec::with_capacity(trace.steps.len() + 1);
    sources.push(SourceEntry {
        source: Source::Trigger,
        json: &trace.trigger,
    });
    for (i, step) in trace.steps.iter().enumerate() {
        sources.push(SourceEntry {
            source: Source::Step(i),
            json: &step.output,
        });
    }

    let steps = trace
        .steps
        .iter()
        .enumerate()
        .map(|(k, step)| LiftedStep {
            server: step.server.clone(),
            tool: step.tool.clone(),
            // Sources 0..=k are the trigger plus steps 0..k-1: the step's own
            // output and later steps are excluded by construction.
            args_template: lift_value(&step.arguments, &sources[..k + 1]),
            output: step.output.clone(),
        })
        .collect();
    LiftedTrace {
        trigger: trace.trigger.clone(),
        steps,
    }
}

struct SourceEntry<'a> {
    source: Source,
    json: &'a serde_json::Value,
}

fn lift_value(value: &serde_json::Value, sources: &[SourceEntry<'_>]) -> SymbolicValue {
    match value {
        serde_json::Value::Array(items) => {
            SymbolicValue::Array(items.iter().map(|v| lift_value(v, sources)).collect())
        }
        serde_json::Value::Object(map) => SymbolicValue::Object(
            map.iter()
                .map(|(key, v)| (key.clone(), lift_value(v, sources)))
                .collect(),
        ),
        scalar => match find_ref(scalar, sources) {
            Some((source, path)) => SymbolicValue::Ref { source, path },
            None => SymbolicValue::Literal(scalar.clone()),
        },
    }
}

/// First match in temporal source order, lexicographically first path within
/// a source. Returns `None` for values too common to link on.
fn find_ref(value: &serde_json::Value, sources: &[SourceEntry<'_>]) -> Option<(Source, String)> {
    if !is_distinguishing(value) {
        return None;
    }
    sources.iter().find_map(|entry| {
        let path = find_path(entry.json, value)?;
        Some((entry.source.clone(), path))
    })
}

/// Lexicographically first path at which `needle` appears as a leaf, encoded
/// with [`skillc_ir::encode_path`] so keys containing `.`, `[`, `]`, or
/// quotes round-trip exactly into the runtime's parser.
fn find_path(json: &serde_json::Value, needle: &serde_json::Value) -> Option<String> {
    fn walk(
        json: &serde_json::Value,
        needle: &serde_json::Value,
        segments: &mut Vec<PathSegment>,
    ) -> Option<()> {
        match json {
            serde_json::Value::Object(map) => map.iter().find_map(|(key, value)| {
                segments.push(PathSegment::Key(key.clone()));
                if walk(value, needle, segments).is_some() {
                    Some(())
                } else {
                    segments.pop();
                    None
                }
            }),
            serde_json::Value::Array(items) => {
                items.iter().enumerate().find_map(|(index, value)| {
                    segments.push(PathSegment::Index(index));
                    if walk(value, needle, segments).is_some() {
                        Some(())
                    } else {
                        segments.pop();
                        None
                    }
                })
            }
            leaf if leaf == needle => Some(()),
            _ => None,
        }
    }
    let mut segments = Vec::new();
    walk(json, needle, &mut segments)?;
    Some(encode_path(&segments))
}
