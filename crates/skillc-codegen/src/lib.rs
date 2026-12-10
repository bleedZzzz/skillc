#![forbid(unsafe_code)]

//! In-memory WebAssembly compiler for `skillc` SSA workflow IR.
//!
//! [`compile`] turns a validated [`skillc_ir::Function`] into raw `.wasm`
//! bytes — no `rustc`, no external tools, nothing but `wasm-encoder` in RAM.
//!
//! The emitted module (see [`abi`] for the full host contract) owns control
//! flow: Wasm `block`s for the forward-only block DAG, `i32` locals for SSA
//! value handles, and a static linear-memory image with all constants. JSON
//! and MCP operations are imported host calls under `"env"`; a failed
//! `Guard` calls `env.deopt` and never returns. The module exports
//! `run() -> i32` and `memory` so `skillc-runtime` can wire a host and read
//! results via handle APIs.

pub mod abi;
mod emit;

use emit::Lowering;
use skillc_ir::Function;
use wasm_encoder::{
    CodeSection, ConstExpr, DataSection, EntityType, ExportKind, ExportSection,
    Function as WasmFunction, FunctionSection, ImportSection, MemorySection, MemoryType, Module,
    TypeSection, ValType,
};

/// WebAssembly page size (64 KiB); memory minimums are whole pages.
const WASM_PAGE: u64 = 65_536;

/// Why compilation failed. Nothing is emitted on failure.
#[derive(Debug, Clone, PartialEq)]
pub enum CodegenError {
    /// The IR failed [`skillc_ir::validate`]; no bytecode was produced.
    InvalidIr(String),
}

impl std::fmt::Display for CodegenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidIr(detail) => write!(f, "invalid IR: {detail}"),
        }
    }
}

impl std::error::Error for CodegenError {}

/// Compile a validated SSA workflow function into raw `.wasm` bytes.
///
/// # Errors
///
/// The IR is validated with [`skillc_ir::validate`] first; invalid IR is
/// rejected with [`CodegenError::InvalidIr`] and no bytecode is emitted.
pub fn compile(function: &Function) -> Result<Vec<u8>, CodegenError> {
    skillc_ir::validate(function).map_err(|error| CodegenError::InvalidIr(error.to_string()))?;
    Ok(assemble(emit::lower(function)))
}

fn assemble(lowering: Lowering) -> Vec<u8> {
    let mut module = Module::new();

    // Types: one per import (fixed order), then the `run` signature.
    let mut types = TypeSection::new();
    for (param_count, has_result) in abi::IMPORTS
        .iter()
        .map(|(_, count, result)| (*count, *result))
    {
        let (params, results) = abi::signature(param_count, has_result);
        types.ty().function(params, results);
    }
    types.ty().function(vec![], vec![ValType::I32]);
    module.section(&types);

    let mut imports = ImportSection::new();
    for (index, (name, ..)) in abi::IMPORTS.iter().enumerate() {
        imports.import(abi::HOST_MODULE, name, EntityType::Function(index as u32));
    }
    module.section(&imports);

    let mut functions = FunctionSection::new();
    functions.function(abi::RUN_FUNC_INDEX);
    module.section(&functions);

    // Static blobs plus the handle scratch region, rounded up to pages.
    let bytes_needed = lowering.data.len() as u64 + 4 * u64::from(lowering.scratch_slots);
    let pages = bytes_needed.div_ceil(WASM_PAGE).max(1);
    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
        minimum: pages,
        maximum: None,
        memory64: false,
        shared: false,
        page_size_log2: None,
    });
    module.section(&memories);

    let mut exports = ExportSection::new();
    exports.export(abi::ENTRY_EXPORT, ExportKind::Func, abi::RUN_FUNC_INDEX);
    exports.export(abi::MEMORY_EXPORT, ExportKind::Memory, 0);
    module.section(&exports);

    let mut run = WasmFunction::new(lowering.locals);
    for instruction in &lowering.code {
        run.instruction(instruction);
    }
    run.instruction(&wasm_encoder::Instruction::End);
    let mut codes = CodeSection::new();
    codes.function(&run);
    module.section(&codes);

    if !lowering.data.is_empty() {
        let mut data = DataSection::new();
        data.active(0, &ConstExpr::i32_const(0), lowering.data);
        module.section(&data);
    }

    module.finish()
}

#[cfg(test)]
mod e2e;
#[cfg(test)]
mod tests;
