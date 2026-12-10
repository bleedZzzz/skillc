//! Codegen unit tests: every IR shape, all predicates, determinism, and
//! invalid-IR rejection — every emitted module checked with `wasmparser`.

use crate::{compile, CodegenError};
use skillc_ir::*;
use std::collections::BTreeMap;

/// Validate an emitted module with `wasmparser` (the spec's static gate).
fn assert_valid(wasm: &[u8]) {
    wasmparser::Validator::new()
        .validate_all(wasm)
        .expect("emitted module must pass wasmparser::Validator");
}

fn object(entries: &[(&str, ValueTemplate)]) -> ValueTemplate {
    ValueTemplate::Object(
        entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect::<BTreeMap<_, _>>(),
    )
}

fn function(blocks: Vec<Vec<IrOp>>) -> Function {
    Function {
        blocks: blocks.into_iter().map(|ops| Block { ops }).collect(),
    }
}

/// Linear chain exercising `Param`, `JsonExtract`, `Guard` (`JsonIs`),
/// `CallTool` (with refs + literals, nested containers), `FormatString`, and
/// `Return`.
fn linear_chain() -> Function {
    function(vec![vec![
        IrOp::Param {
            index: 0,
            schema: JsonType::String,
        },
        IrOp::JsonExtract {
            source: ValueId(0),
            path: "$.user".into(),
        },
        IrOp::Guard {
            condition: Predicate::JsonIs {
                source: ValueId(1),
                schema: JsonType::String,
            },
            on_fail: DeoptReason::PredicateFailed {
                detail: "user is no longer a string".into(),
            },
        },
        IrOp::CallTool {
            server: "github-mcp".into(),
            tool: "create_issue".into(),
            args_template: object(&[
                ("title", ValueTemplate::Ref { id: ValueId(1) }),
                (
                    "labels",
                    ValueTemplate::Array(vec![ValueTemplate::Literal("bug".into())]),
                ),
            ]),
        },
        IrOp::FormatString {
            template: "issue {0}".into(),
            args: vec![ValueId(3)],
        },
        IrOp::Return { value: ValueId(4) },
    ]])
}

/// Diamond DAG: `branch` over `JsonEq`, a `call_tool` in one arm, a
/// `JsonMissing` branch in the other, both arms landing on two merge blocks.
fn diamond() -> Function {
    function(vec![
        vec![
            IrOp::Param {
                index: 0,
                schema: JsonType::Number,
            },
            IrOp::Branch {
                condition: Predicate::JsonEq {
                    source: ValueId(0),
                    path: "$.kind".into(),
                    expected: serde_json::json!("a"),
                },
                then_block: BlockId(1),
                else_block: BlockId(2),
            },
        ],
        vec![
            IrOp::CallTool {
                server: "s".into(),
                tool: "t".into(),
                args_template: ValueTemplate::Literal(serde_json::json!({ "x": 1 })),
            },
            IrOp::Branch {
                condition: Predicate::True,
                then_block: BlockId(3),
                else_block: BlockId(4),
            },
        ],
        vec![IrOp::Branch {
            condition: Predicate::JsonMissing {
                source: ValueId(0),
                path: "$.x".into(),
            },
            then_block: BlockId(3),
            else_block: BlockId(4),
        }],
        vec![
            IrOp::FormatString {
                template: "got {0}".into(),
                args: vec![ValueId(0)],
            },
            IrOp::Return { value: ValueId(5) },
        ],
        vec![IrOp::Return { value: ValueId(0) }],
    ])
}

#[test]
fn linear_chain_validates() {
    let wasm = compile(&linear_chain()).expect("must compile");
    assert_valid(&wasm);
    assert_eq!(&wasm[..4], b"\0asm", "raw wasm magic");
}

#[test]
fn multi_block_diamond_validates() {
    let wasm = compile(&diamond()).expect("must compile");
    assert_valid(&wasm);
}

#[test]
fn guard_with_every_predicate_validates() {
    let predicates = [
        Predicate::True,
        Predicate::JsonEq {
            source: ValueId(0),
            path: "$.kind".into(),
            expected: serde_json::json!({"deep": [1, 2]}),
        },
        Predicate::JsonMissing {
            source: ValueId(0),
            path: "$.x".into(),
        },
        Predicate::JsonIs {
            source: ValueId(0),
            schema: JsonType::Number,
        },
    ];
    for condition in predicates {
        let f = function(vec![vec![
            IrOp::Param {
                index: 0,
                schema: JsonType::Object,
            },
            IrOp::Guard {
                condition,
                on_fail: DeoptReason::CapabilityMissing {
                    capability: "write:issues".into(),
                },
            },
            IrOp::Return { value: ValueId(0) },
        ]]);
        let wasm = compile(&f).expect("must compile");
        assert_valid(&wasm);
    }
}

#[test]
fn same_function_compiles_byte_for_byte_identical() {
    let a = compile(&diamond()).expect("must compile");
    let b = compile(&diamond()).expect("must compile");
    assert_eq!(a, b, "compilation must be deterministic");
}

#[test]
fn invalid_ir_is_rejected_without_emitting() {
    // Missing terminator.
    let invalid = function(vec![vec![IrOp::Param {
        index: 0,
        schema: JsonType::String,
    }]]);
    assert_eq!(
        compile(&invalid),
        Err(CodegenError::InvalidIr(
            "block b0 does not end in `branch` or `return`".into()
        ))
    );
    // Empty function.
    assert_eq!(
        compile(&Function::default()),
        Err(CodegenError::InvalidIr("function has no blocks".into()))
    );
    // Non-dominating cross-branch use.
    let invalid = function(vec![
        vec![
            IrOp::Param {
                index: 0,
                schema: JsonType::String,
            },
            IrOp::Branch {
                condition: Predicate::True,
                then_block: BlockId(1),
                else_block: BlockId(2),
            },
        ],
        vec![IrOp::CallTool {
            server: "s".into(),
            tool: "t".into(),
            args_template: ValueTemplate::Literal(serde_json::json!({})),
        }],
        vec![IrOp::Return { value: ValueId(1) }],
    ]);
    assert!(matches!(compile(&invalid), Err(CodegenError::InvalidIr(_))));
}

#[test]
fn emitted_module_has_the_abi_surface() {
    let wasm = compile(&linear_chain()).expect("must compile");
    let mut imports = Vec::new();
    let mut exports = Vec::new();
    for payload in wasmparser::Parser::new(0).parse_all(&wasm) {
        match payload.expect("parseable payload") {
            wasmparser::Payload::ImportSection(reader) => {
                for entry in reader {
                    match entry.expect("valid import") {
                        wasmparser::Imports::Single(_, import) => {
                            imports.push(import.name.to_string());
                        }
                        other => panic!("unexpected import encoding: {other:?}"),
                    }
                }
            }
            wasmparser::Payload::ExportSection(reader) => {
                for export in reader {
                    exports.push(export.expect("valid export").name.to_string());
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        imports,
        vec![
            "get_param",
            "call_tool",
            "json_extract",
            "format_string",
            "eval_json_eq",
            "eval_json_missing",
            "eval_json_is",
            "deopt",
            "set_return",
        ]
    );
    assert_eq!(exports, vec!["run", "memory"]);
}

/// Import-arity regression guard (the `eval_json_eq` mismatch): every
/// `abi::IMPORTS` row must equal the Wasm function type emitted for it, and
/// a module that calls all nine host functions must still validate, so any
/// drift between the emitter's call sites and the declared imports fails
/// here instead of at runtime.
#[test]
fn import_arities_match_emitted_types() {
    // One op per imported host function: `get_param` (Param), `call_tool`
    // (CallTool), `json_extract`, `format_string`, the three `eval_json_*`
    // predicates (Guards), `deopt` (each guard's failure arm), and
    // `set_return` (Return).
    let function = function(vec![vec![
        IrOp::Param {
            index: 0,
            schema: JsonType::Object,
        },
        IrOp::JsonExtract {
            source: ValueId(0),
            path: "$.a".into(),
        },
        IrOp::Guard {
            condition: Predicate::JsonEq {
                source: ValueId(1),
                path: "$".into(),
                expected: serde_json::json!("x"),
            },
            on_fail: DeoptReason::PredicateFailed {
                detail: "eq".into(),
            },
        },
        IrOp::Guard {
            condition: Predicate::JsonMissing {
                source: ValueId(1),
                path: "$.b".into(),
            },
            on_fail: DeoptReason::CapabilityMissing {
                capability: "missing".into(),
            },
        },
        IrOp::Guard {
            condition: Predicate::JsonIs {
                source: ValueId(1),
                schema: JsonType::String,
            },
            on_fail: DeoptReason::PredicateFailed {
                detail: "is".into(),
            },
        },
        IrOp::FormatString {
            template: "{0}".into(),
            args: vec![ValueId(1)],
        },
        IrOp::CallTool {
            server: "srv".into(),
            tool: "tool".into(),
            args_template: ValueTemplate::Literal(serde_json::json!({})),
        },
        IrOp::Return { value: ValueId(6) },
    ]]);
    let wasm = compile(&function).expect("module calling every host function must compile");

    // Call-site arity: wasmparser rejects any `call` whose argument count
    // disagrees with the imported function's declared type.
    assert_valid(&wasm);

    let mut types: Vec<(usize, usize)> = Vec::new();
    let mut imports: Vec<(&str, &str, u32)> = Vec::new();
    for payload in wasmparser::Parser::new(0).parse_all(&wasm) {
        match payload.expect("parseable payload") {
            wasmparser::Payload::TypeSection(reader) => {
                for group in reader {
                    for ty in group.expect("valid rec group").types() {
                        let func = ty.unwrap_func();
                        types.push((func.params().len(), func.results().len()));
                    }
                }
            }
            wasmparser::Payload::ImportSection(reader) => {
                for entry in reader {
                    match entry.expect("valid import") {
                        wasmparser::Imports::Single(_, import) => {
                            let wasmparser::TypeRef::Func(type_index) = import.ty else {
                                panic!("host import {} must be a function", import.name);
                            };
                            imports.push((import.module, import.name, type_index));
                        }
                        other => panic!("unexpected import encoding: {other:?}"),
                    }
                }
            }
            _ => {}
        }
    }

    assert_eq!(
        imports.len(),
        crate::abi::IMPORTS.len(),
        "every host import must be emitted"
    );
    for (index, &(module, name, type_index)) in imports.iter().enumerate() {
        let (expected_name, param_count, has_result) = crate::abi::IMPORTS[index];
        assert_eq!(module, crate::abi::HOST_MODULE);
        assert_eq!(name, expected_name, "import {index} out of order");
        let (params, results) = types[type_index as usize];
        assert_eq!(params, param_count, "import {name} param count drift");
        assert_eq!(results > 0, has_result, "import {name} result arity drift");
    }
}
