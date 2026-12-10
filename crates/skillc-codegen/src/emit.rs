//! Lowering of validated SSA workflow IR into Wasm instructions plus the
//! static linear-memory image they reference.

use crate::abi;
use skillc_ir::{DeoptReason, Function, IrOp, Predicate, ValueId, ValueTemplate};
use std::collections::HashMap;
use wasm_encoder::{BlockType, Instruction, MemArg, MemArgTarget, ValType};

/// `MemArg` for the 4-byte scratch handle stores.
const STORE_HANDLE: MemArg = MemArg {
    offset: 0,
    align: 2,
    target: MemArgTarget::Memory(0),
    ordering: None,
};

/// One emitted instruction, or an address in the scratch region whose final
/// offset is only known once static data collection is complete.
enum Item {
    Instr(Instruction<'static>),
    ScratchAddr(u32),
}

trait Emit {
    fn instr(&mut self, instruction: Instruction<'static>);
}

impl Emit for Vec<Item> {
    fn instr(&mut self, instruction: Instruction<'static>) {
        self.push(Item::Instr(instruction));
    }
}

/// The lowered `run` body and its memory image.
pub struct Lowering {
    /// Compressed local declarations for the `run` body (all `i32`); one
    /// local per SSA value-producing instruction.
    pub locals: Vec<(u32, ValType)>,
    pub code: Vec<Instruction<'static>>,
    /// Static linear-memory image: interned blobs at offset 0, scratch after.
    pub data: Vec<u8>,
    /// Number of `i32` handle slots in the scratch region.
    pub scratch_slots: u32,
}

/// Lower a **validated** function. Callers must run `skillc_ir::validate`
/// first; the lowering assumes every invariant it enforces.
pub fn lower(function: &Function) -> Lowering {
    let mut gen = Codegen::new(function);
    let mut items = Vec::new();

    // Forward-only DAG lowering: `n_blocks - 1` nested blocks. Block `i`'s
    // code sits right after the `end` of block `i - 1`, so branching from
    // block `i` to a forward target `t > i` is `br (t - i - 1)`: it exits the
    // innermost blocks down to the label whose continuation is block `t`'s
    // code. Block `n - 1` can never branch (no forward target exists), so it
    // needs no label and `n - 1` blocks suffice.
    for _ in 0..function.blocks.len().saturating_sub(1) {
        items.instr(Instruction::Block(BlockType::Empty));
    }
    for (bi, block) in function.blocks.iter().enumerate() {
        if bi > 0 {
            // Close block `bi - 1`; execution continues into block `bi`'s code.
            items.instr(Instruction::End);
        }
        for (j, op) in block.ops.iter().enumerate() {
            let flat = gen.starts[bi] + j as u32;
            gen.emit_op(op, flat, bi, &mut items);
        }
    }

    let scratch_base = gen.data.len() as u32;
    let code = items
        .into_iter()
        .map(|item| match item {
            Item::Instr(instruction) => instruction,
            Item::ScratchAddr(slot) => Instruction::I32Const((scratch_base + 4 * slot) as i32),
        })
        .collect();
    Lowering {
        locals: if gen.total_locals == 0 {
            Vec::new()
        } else {
            vec![(gen.total_locals, ValType::I32)]
        },
        code,
        data: gen.data,
        scratch_slots: gen.scratch_slots,
    }
}

struct Codegen {
    /// Block index → flat index of its first instruction.
    starts: Vec<u32>,
    /// Flat instruction index → local index, for value-producing ops only
    /// (non-producing entries are dummy zeros that are never read).
    value_locals: Vec<u32>,
    total_locals: u32,
    /// Deduplication of static blobs: content → offset in `data`.
    blobs: HashMap<Vec<u8>, u32>,
    data: Vec<u8>,
    scratch_slots: u32,
}

impl Codegen {
    fn new(function: &Function) -> Self {
        let mut starts = Vec::with_capacity(function.blocks.len());
        let mut total: u32 = 0;
        for block in &function.blocks {
            starts.push(total);
            total += block.ops.len() as u32;
        }
        let mut value_locals = vec![0u32; total as usize];
        let mut next = 0u32;
        for (bi, block) in function.blocks.iter().enumerate() {
            for (j, op) in block.ops.iter().enumerate() {
                if op.defines_value() {
                    value_locals[starts[bi] as usize + j] = next;
                    next += 1;
                }
            }
        }
        Self {
            starts,
            value_locals,
            total_locals: next,
            blobs: HashMap::new(),
            data: Vec::new(),
            scratch_slots: 0,
        }
    }

    fn local_of(&self, flat: u32) -> u32 {
        self.value_locals[flat as usize]
    }

    /// Intern a static blob, returning its `(ptr, len)` in linear memory.
    fn intern(&mut self, bytes: &[u8]) -> (u32, u32) {
        let len = bytes.len() as u32;
        let offset = match self.blobs.get(bytes) {
            Some(&offset) => offset,
            None => {
                let offset = self.data.len() as u32;
                self.blobs.insert(bytes.to_vec(), offset);
                self.data.extend_from_slice(bytes);
                offset
            }
        };
        (offset, len)
    }

    fn emit_op(&mut self, op: &IrOp, flat: u32, block_index: usize, items: &mut Vec<Item>) {
        match op {
            IrOp::Param { index, .. } => {
                items.instr(Instruction::I32Const(*index as i32));
                items.instr(Instruction::Call(abi::GET_PARAM));
                items.instr(Instruction::LocalSet(self.local_of(flat)));
            }
            IrOp::CallTool {
                server,
                tool,
                args_template,
            } => {
                let mut refs = Vec::new();
                let mut json = serde_json::Value::Null;
                walk_template(args_template, &mut refs, &mut json);
                for (slot, id) in refs.iter().enumerate() {
                    items.push(Item::ScratchAddr(slot as u32));
                    items.instr(Instruction::LocalGet(self.local_of(id.0)));
                    items.instr(Instruction::I32Store(STORE_HANDLE));
                }
                let (server_ptr, server_len) = self.intern(server.as_bytes());
                let (tool_ptr, tool_len) = self.intern(tool.as_bytes());
                let (args_ptr, args_len) = self.intern(json.to_string().as_bytes());
                items.instr(Instruction::I32Const(server_ptr as i32));
                items.instr(Instruction::I32Const(server_len as i32));
                items.instr(Instruction::I32Const(tool_ptr as i32));
                items.instr(Instruction::I32Const(tool_len as i32));
                items.instr(Instruction::I32Const(args_ptr as i32));
                items.instr(Instruction::I32Const(args_len as i32));
                // The handle array always starts at the scratch base.
                items.push(Item::ScratchAddr(0));
                items.instr(Instruction::I32Const(refs.len() as i32));
                items.instr(Instruction::Call(abi::CALL_TOOL));
                items.instr(Instruction::LocalSet(self.local_of(flat)));
                self.scratch_slots = self.scratch_slots.max(refs.len() as u32);
            }
            IrOp::JsonExtract { source, path } => {
                items.instr(Instruction::LocalGet(self.local_of(source.0)));
                let (ptr, len) = self.intern(path.as_bytes());
                items.instr(Instruction::I32Const(ptr as i32));
                items.instr(Instruction::I32Const(len as i32));
                items.instr(Instruction::Call(abi::JSON_EXTRACT));
                items.instr(Instruction::LocalSet(self.local_of(flat)));
            }
            IrOp::FormatString { template, args } => {
                for (slot, id) in args.iter().enumerate() {
                    items.push(Item::ScratchAddr(slot as u32));
                    items.instr(Instruction::LocalGet(self.local_of(id.0)));
                    items.instr(Instruction::I32Store(STORE_HANDLE));
                }
                let (ptr, len) = self.intern(template.as_bytes());
                items.instr(Instruction::I32Const(ptr as i32));
                items.instr(Instruction::I32Const(len as i32));
                items.push(Item::ScratchAddr(0));
                items.instr(Instruction::I32Const(args.len() as i32));
                items.instr(Instruction::Call(abi::FORMAT_STRING));
                items.instr(Instruction::LocalSet(self.local_of(flat)));
                self.scratch_slots = self.scratch_slots.max(args.len() as u32);
            }
            IrOp::Guard { condition, on_fail } => {
                self.emit_eval(condition, items);
                if !matches!(condition, Predicate::True) {
                    items.instr(Instruction::I32Eqz);
                    items.instr(Instruction::If(BlockType::Empty));
                    self.emit_deopt(on_fail, items);
                    items.instr(Instruction::End);
                }
            }
            IrOp::Branch {
                condition,
                then_block,
                else_block,
            } => {
                self.emit_eval(condition, items);
                match condition {
                    Predicate::True => {
                        items.instr(Instruction::Br(depth(block_index, then_block.0)));
                    }
                    _ => {
                        items.instr(Instruction::BrIf(depth(block_index, then_block.0)));
                        items.instr(Instruction::Br(depth(block_index, else_block.0)));
                    }
                }
            }
            IrOp::Return { value } => {
                items.instr(Instruction::LocalGet(self.local_of(value.0)));
                items.instr(Instruction::Call(abi::SET_RETURN));
                items.instr(Instruction::I32Const(0));
                items.instr(Instruction::Return);
            }
        }
    }

    /// Evaluate a predicate, leaving an `i32` (1 = holds) on the stack.
    /// `Predicate::True` emits nothing: it always holds.
    fn emit_eval(&mut self, condition: &Predicate, items: &mut Vec<Item>) {
        match condition {
            Predicate::True => {}
            Predicate::JsonEq {
                source,
                path,
                expected,
            } => {
                items.instr(Instruction::LocalGet(self.local_of(source.0)));
                let (path_ptr, path_len) = self.intern(path.as_bytes());
                let (expected_ptr, expected_len) = self.intern(expected.to_string().as_bytes());
                items.instr(Instruction::I32Const(path_ptr as i32));
                items.instr(Instruction::I32Const(path_len as i32));
                items.instr(Instruction::I32Const(expected_ptr as i32));
                items.instr(Instruction::I32Const(expected_len as i32));
                items.instr(Instruction::Call(abi::EVAL_JSON_EQ));
            }
            Predicate::JsonMissing { source, path } => {
                items.instr(Instruction::LocalGet(self.local_of(source.0)));
                let (ptr, len) = self.intern(path.as_bytes());
                items.instr(Instruction::I32Const(ptr as i32));
                items.instr(Instruction::I32Const(len as i32));
                items.instr(Instruction::Call(abi::EVAL_JSON_MISSING));
            }
            Predicate::JsonIs { source, schema } => {
                items.instr(Instruction::LocalGet(self.local_of(source.0)));
                items.instr(Instruction::I32Const(abi::schema_code(*schema)));
                items.instr(Instruction::Call(abi::EVAL_JSON_IS));
            }
        }
    }

    fn emit_deopt(&mut self, reason: &DeoptReason, items: &mut Vec<Item>) {
        let text = match reason {
            DeoptReason::PredicateFailed { detail } => detail,
            DeoptReason::CapabilityMissing { capability } => capability,
        };
        let (ptr, len) = self.intern(text.as_bytes());
        items.instr(Instruction::I32Const(ptr as i32));
        items.instr(Instruction::I32Const(len as i32));
        items.instr(Instruction::Call(abi::DEOPT));
        // The host never returns from `deopt`; `unreachable` keeps the body
        // well-typed all the same.
        items.instr(Instruction::Unreachable);
    }
}

/// Branch label depth from block `i` to a forward target `t > i`.
fn depth(block_index: usize, target: u32) -> u32 {
    (target as usize - block_index - 1) as u32
}

/// Serialize a template into the tagged wire encoding documented in `abi`:
/// every node is a one-key object — `{"l": <literal>}`, `{"r": <slot>}`,
/// `{"a": [nodes]}`, or `{"o": [[key, node], ...]}` — so literal data
/// (including payloads that legitimately use a `"$ref"` key) can never be
/// mistaken for a reference. `refs` collects the referenced value ids in walk
/// order, so slot `k` corresponds to `refs[k]` on the guest side.
fn walk_template(template: &ValueTemplate, refs: &mut Vec<ValueId>, json: &mut serde_json::Value) {
    match template {
        ValueTemplate::Ref { id } => {
            *json = serde_json::json!({ "r": refs.len() });
            refs.push(*id);
        }
        ValueTemplate::Literal(value) => *json = serde_json::json!({ "l": value }),
        ValueTemplate::Array(items) => {
            let mut nodes = Vec::with_capacity(items.len());
            for item in items {
                let mut entry = serde_json::Value::Null;
                walk_template(item, refs, &mut entry);
                nodes.push(entry);
            }
            *json = serde_json::json!({ "a": nodes });
        }
        ValueTemplate::Object(map) => {
            let mut pairs = Vec::with_capacity(map.len());
            for (key, value) in map {
                let mut entry = serde_json::Value::Null;
                walk_template(value, refs, &mut entry);
                pairs.push(serde_json::json!([key, entry]));
            }
            *json = serde_json::json!({ "o": pairs });
        }
    }
}
