#![forbid(unsafe_code)]

//! Typed SSA workflow IR for `skillc`, the trace-JIT compiler that turns MCP
//! agent tool trajectories into WebAssembly.
//!
//! A [`Function`] is an ordered list of [`Block`]s; block `0` is the entry.
//! Every block ends in a terminator ([`IrOp::Branch`] or [`IrOp::Return`]),
//! and branches may only target strictly later blocks, so control flow is a
//! forward-only DAG — the shape of the acyclic tool trajectories the compiler
//! traces.
//!
//! Value-producing ops ([`IrOp::Param`], [`IrOp::CallTool`],
//! [`IrOp::JsonExtract`], [`IrOp::FormatString`]) define the SSA [`ValueId`]
//! equal to their flat instruction index; every reference must point at a
//! definition that dominates the using block. Run [`validate`] before handing
//! a function to the compiler.

pub mod path;
pub mod validate;

pub use path::{encode_path, json_get, parse_path, PathSegment};
pub use validate::{validate, ValidationError};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;

/// The JSON type of a typed input parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JsonType {
    Null,
    Bool,
    Number,
    String,
    Array,
    Object,
}

/// An SSA value: the flat index of the instruction that defines it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ValueId(pub u32);

impl fmt::Display for ValueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

/// A block: the index of a [`Block`] in [`Function::blocks`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BlockId(pub u32);

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "b{}", self.0)
    }
}

/// Why a guard deoptimizes the compiled skill back to the LLM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeoptReason {
    /// A deterministic predicate failed at runtime.
    PredicateFailed { detail: String },
    /// The compiled skill lacks a capability the trajectory needs.
    CapabilityMissing { capability: String },
}

impl fmt::Display for DeoptReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeoptReason::PredicateFailed { detail } => write!(f, "predicate failed: {detail}"),
            DeoptReason::CapabilityMissing { capability } => {
                write!(f, "missing capability: {capability}")
            }
        }
    }
}

/// A deterministic boolean expression over SSA values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Predicate {
    /// Constant true (e.g. an unconditional deopt guard).
    True,
    /// The value at `path` in `source` equals `expected`.
    JsonEq {
        source: ValueId,
        path: String,
        expected: serde_json::Value,
    },
    /// `source` has no value at `path`.
    JsonMissing { source: ValueId, path: String },
    /// `source` itself has the given JSON type; used by guards that pin the
    /// shape observed at compile time so upstream schema drift deopts.
    JsonIs { source: ValueId, schema: JsonType },
}

/// A JSON template for MCP tool arguments with embedded SSA value references.
/// References serialize as `{"$ref": <id>}`; that key is reserved, so a
/// template object can never hold a numeric `"$ref"` entry. Deserialization
/// canonicalizes: every parsed object becomes [`ValueTemplate::Object`] (or a
/// [`ValueTemplate::Ref`]), so after a round-trip [`ValueTemplate::Literal`]
/// holds only scalars.
#[derive(Debug, Clone, PartialEq)]
pub enum ValueTemplate {
    Ref { id: ValueId },
    Literal(serde_json::Value),
    Array(Vec<ValueTemplate>),
    Object(BTreeMap<String, ValueTemplate>),
}

impl ValueTemplate {
    fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Ref { id } => serde_json::json!({ "$ref": id.0 }),
            Self::Literal(value) => value.clone(),
            Self::Array(items) => {
                serde_json::Value::Array(items.iter().map(Self::to_json).collect())
            }
            Self::Object(map) => serde_json::Value::Object(
                map.iter()
                    .map(|(key, value)| (key.clone(), value.to_json()))
                    .collect(),
            ),
        }
    }

    fn from_json(value: serde_json::Value) -> Result<Self, String> {
        match value {
            serde_json::Value::Object(map) => {
                let mut ref_id = None;
                if map.len() == 1 {
                    if let Some(raw) = map.get("$ref").and_then(|v| v.as_u64()) {
                        if raw <= u32::MAX as u64 {
                            ref_id = Some(raw);
                        }
                    }
                }
                if let Some(raw) = ref_id {
                    return Ok(Self::Ref {
                        id: ValueId(raw as u32),
                    });
                }
                Ok(Self::Object(
                    map.into_iter()
                        .map(|(key, value)| Ok((key, Self::from_json(value)?)))
                        .collect::<Result<BTreeMap<_, _>, String>>()?,
                ))
            }
            serde_json::Value::Array(items) => Ok(Self::Array(
                items
                    .into_iter()
                    .map(Self::from_json)
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            value => Ok(Self::Literal(value)),
        }
    }
}

impl Serialize for ValueTemplate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ValueTemplate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        Self::from_json(value).map_err(serde::de::Error::custom)
    }
}

/// One SSA instruction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IrOp {
    /// Read the typed input parameter at `index`, as passed by the agent.
    Param { index: u32, schema: JsonType },
    /// Invoke an upstream MCP tool via a capability-checked host import.
    CallTool {
        server: String,
        tool: String,
        args_template: ValueTemplate,
    },
    /// Extract the value at `path` from a prior step's JSON response.
    JsonExtract { source: ValueId, path: String },
    /// Format a string from a template with SSA value slots.
    FormatString {
        template: String,
        args: Vec<ValueId>,
    },
    /// Deterministic predicate guard; deoptimizes to the LLM on failure.
    Guard {
        condition: Predicate,
        on_fail: DeoptReason,
    },
    /// Conditional branch over a deterministic predicate.
    Branch {
        condition: Predicate,
        then_block: BlockId,
        else_block: BlockId,
    },
    /// Return the final synthesized JSON payload to the agent.
    Return { value: ValueId },
}

impl IrOp {
    /// Whether this instruction defines an SSA value.
    pub fn defines_value(&self) -> bool {
        matches!(
            self,
            IrOp::Param { .. }
                | IrOp::CallTool { .. }
                | IrOp::JsonExtract { .. }
                | IrOp::FormatString { .. }
        )
    }

    /// Every SSA value this instruction reads.
    pub fn uses(&self) -> Vec<ValueId> {
        let mut uses = Vec::new();
        match self {
            IrOp::Param { .. } => {}
            IrOp::CallTool { args_template, .. } => collect_template_refs(args_template, &mut uses),
            IrOp::JsonExtract { source, .. } => uses.push(*source),
            IrOp::FormatString { args, .. } => uses.extend_from_slice(args),
            IrOp::Guard { condition, .. } | IrOp::Branch { condition, .. } => {
                collect_predicate_refs(condition, &mut uses);
            }
            IrOp::Return { value } => uses.push(*value),
        }
        uses
    }
}

fn collect_template_refs(template: &ValueTemplate, out: &mut Vec<ValueId>) {
    match template {
        ValueTemplate::Ref { id } => out.push(*id),
        ValueTemplate::Literal(_) => {}
        ValueTemplate::Array(items) => {
            for item in items {
                collect_template_refs(item, out);
            }
        }
        ValueTemplate::Object(map) => {
            for value in map.values() {
                collect_template_refs(value, out);
            }
        }
    }
}

fn collect_predicate_refs(predicate: &Predicate, out: &mut Vec<ValueId>) {
    match predicate {
        Predicate::True => {}
        Predicate::JsonEq { source, .. }
        | Predicate::JsonMissing { source, .. }
        | Predicate::JsonIs { source, .. } => {
            out.push(*source);
        }
    }
}

/// A straight-line sequence of instructions ending in a terminator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Block {
    pub ops: Vec<IrOp>,
}

/// An SSA function: an ordered list of blocks; block `0` is the entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Function {
    pub blocks: Vec<Block>,
}

#[cfg(test)]
mod tests;
