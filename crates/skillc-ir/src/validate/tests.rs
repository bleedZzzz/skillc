//! Unit tests for strict SSA workflow IR validation.

use crate::validate::{validate, ValidationError};
use crate::*;
use std::collections::BTreeMap;

fn param(index: u32) -> IrOp {
    IrOp::Param {
        index,
        schema: JsonType::String,
    }
}

fn ret(value: u32) -> IrOp {
    IrOp::Return {
        value: ValueId(value),
    }
}

fn branch(condition: Predicate, then_block: u32, else_block: u32) -> IrOp {
    IrOp::Branch {
        condition,
        then_block: BlockId(then_block),
        else_block: BlockId(else_block),
    }
}

fn call_tool(server: &str, tool: &str, args_template: ValueTemplate) -> IrOp {
    IrOp::CallTool {
        server: server.into(),
        tool: tool.into(),
        args_template,
    }
}

fn function(blocks: Vec<Vec<IrOp>>) -> Function {
    Function {
        blocks: blocks.into_iter().map(|ops| Block { ops }).collect(),
    }
}

fn err(function: &Function) -> ValidationError {
    validate(function).expect_err("expected validation to fail")
}

fn empty_template() -> ValueTemplate {
    ValueTemplate::Object(BTreeMap::new())
}

#[test]
fn minimal_function_is_valid() {
    let f = function(vec![vec![param(0), ret(0)]]);
    assert_eq!(validate(&f), Ok(()));
}

#[test]
fn branching_function_is_valid() {
    let f = function(vec![
        vec![
            param(0),
            branch(
                Predicate::JsonEq {
                    source: ValueId(0),
                    path: "$.kind".into(),
                    expected: serde_json::json!("search"),
                },
                1,
                2,
            ),
        ],
        vec![ret(0)],
        vec![
            call_tool(
                "github-mcp",
                "create_issue",
                ValueTemplate::Object(
                    [
                        ("q".into(), ValueTemplate::Ref { id: ValueId(0) }),
                        (
                            "opts".into(),
                            ValueTemplate::Array(vec![ValueTemplate::Literal("a".into())]),
                        ),
                    ]
                    .into_iter()
                    .collect(),
                ),
            ),
            ret(3),
        ],
    ]);
    assert_eq!(validate(&f), Ok(()));
}

#[test]
fn guard_with_capability_reason_is_valid() {
    let f = function(vec![vec![
        param(0),
        IrOp::Guard {
            condition: Predicate::JsonEq {
                source: ValueId(0),
                path: "$.ok".into(),
                expected: serde_json::json!(true),
            },
            on_fail: DeoptReason::CapabilityMissing {
                capability: "write:issues".into(),
            },
        },
        ret(0),
    ]]);
    assert_eq!(validate(&f), Ok(()));
}

#[test]
fn empty_function_is_rejected() {
    assert_eq!(err(&Function::default()), ValidationError::EmptyFunction);
}

#[test]
fn empty_block_is_rejected() {
    let f = function(vec![vec![], vec![ret(0)]]);
    assert_eq!(
        err(&f),
        ValidationError::MissingTerminator { block: BlockId(0) }
    );
}

#[test]
fn unterminated_block_is_rejected() {
    let f = function(vec![vec![param(0)]]);
    assert_eq!(
        err(&f),
        ValidationError::MissingTerminator { block: BlockId(0) }
    );
}

#[test]
fn terminator_must_be_last() {
    let f = function(vec![vec![ret(0), param(0)]]);
    assert_eq!(
        err(&f),
        ValidationError::TerminatorNotLast {
            block: BlockId(0),
            index: 0
        }
    );
}

#[test]
fn branch_target_out_of_range_is_rejected() {
    let f = function(vec![
        vec![param(0), branch(Predicate::True, 1, 5)],
        vec![ret(0)],
    ]);
    assert_eq!(
        err(&f),
        ValidationError::BranchTargetOutOfRange {
            block: BlockId(0),
            target: BlockId(5)
        }
    );
}

#[test]
fn branch_with_equal_targets_is_rejected() {
    let f = function(vec![
        vec![param(0), branch(Predicate::True, 1, 1)],
        vec![ret(0)],
    ]);
    assert_eq!(
        err(&f),
        ValidationError::BranchTargetsEqual {
            block: BlockId(0),
            target: BlockId(1)
        }
    );
}

#[test]
fn backward_branch_is_rejected() {
    let f = function(vec![
        vec![param(0), branch(Predicate::True, 1, 0)],
        vec![ret(0)],
    ]);
    assert_eq!(
        err(&f),
        ValidationError::BackwardBranch {
            block: BlockId(0),
            target: BlockId(0)
        }
    );
}

#[test]
fn unreachable_block_is_rejected() {
    let f = function(vec![vec![param(0), ret(0)], vec![param(1), ret(1)]]);
    assert_eq!(
        err(&f),
        ValidationError::UnreachableBlock { block: BlockId(1) }
    );
}

#[test]
fn out_of_range_value_is_rejected() {
    let f = function(vec![vec![param(0), ret(9)]]);
    assert_eq!(
        err(&f),
        ValidationError::ValueOutOfRange {
            block: BlockId(0),
            index: 1,
            value: ValueId(9)
        }
    );
}

#[test]
fn use_before_def_is_rejected() {
    let f = function(vec![vec![
        param(0),
        IrOp::FormatString {
            template: "{0}".into(),
            args: vec![ValueId(2)],
        },
        call_tool("s", "t", empty_template()),
        ret(0),
    ]]);
    assert_eq!(
        err(&f),
        ValidationError::UseBeforeDef {
            block: BlockId(0),
            index: 1,
            value: ValueId(2),
            def: 2
        }
    );
}

#[test]
fn cross_block_use_before_def_is_rejected() {
    let f = function(vec![
        vec![param(0), branch(Predicate::True, 1, 2)],
        vec![ret(3)],
        vec![call_tool("s", "t", empty_template()), ret(3)],
    ]);
    assert_eq!(
        err(&f),
        ValidationError::NonDominatedUse {
            block: BlockId(1),
            index: 0,
            value: ValueId(3),
            def_block: BlockId(2)
        }
    );
}

#[test]
fn dominated_defs_are_usable_downstream() {
    let f = function(vec![
        vec![param(0), branch(Predicate::True, 1, 4)],
        vec![
            call_tool("s", "t", empty_template()),
            branch(Predicate::True, 2, 3),
        ],
        vec![ret(2)],
        vec![ret(2)],
        vec![ret(0)],
    ]);
    assert_eq!(validate(&f), Ok(()));
}

#[test]
fn cross_branch_ref_to_then_block_def_is_rejected() {
    let f = function(vec![
        vec![
            param(0),
            branch(
                Predicate::JsonEq {
                    source: ValueId(0),
                    path: "$.kind".into(),
                    expected: serde_json::json!("search"),
                },
                1,
                2,
            ),
        ],
        vec![call_tool("s", "t", empty_template()), ret(2)],
        vec![ret(2)],
    ]);
    assert_eq!(
        err(&f),
        ValidationError::NonDominatedUse {
            block: BlockId(2),
            index: 0,
            value: ValueId(2),
            def_block: BlockId(1)
        }
    );
}

#[test]
fn merge_block_ref_to_single_branch_def_is_rejected() {
    let f = function(vec![
        vec![param(0), branch(Predicate::True, 1, 2)],
        vec![
            call_tool("s", "t", empty_template()),
            branch(Predicate::True, 3, 4),
        ],
        vec![branch(Predicate::True, 3, 4)],
        vec![ret(2)],
        vec![ret(0)],
    ]);
    assert_eq!(
        err(&f),
        ValidationError::NonDominatedUse {
            block: BlockId(3),
            index: 0,
            value: ValueId(2),
            def_block: BlockId(1)
        }
    );
}

#[test]
fn merge_block_can_use_pre_branch_defs() {
    let f = function(vec![
        vec![param(0), branch(Predicate::True, 1, 2)],
        vec![
            call_tool("s", "t", empty_template()),
            branch(Predicate::True, 3, 4),
        ],
        vec![branch(Predicate::True, 3, 4)],
        vec![ret(0)],
        vec![ret(0)],
    ]);
    assert_eq!(validate(&f), Ok(()));
}

#[test]
fn reference_to_non_value_op_is_rejected() {
    let f = function(vec![vec![
        IrOp::Guard {
            condition: Predicate::True,
            on_fail: DeoptReason::PredicateFailed { detail: "x".into() },
        },
        ret(0),
    ]]);
    assert_eq!(
        err(&f),
        ValidationError::RefToNonValue {
            block: BlockId(0),
            index: 1,
            value: ValueId(0)
        }
    );
}

#[test]
fn duplicate_param_index_is_rejected() {
    let f = function(vec![vec![param(1), param(1), ret(0)]]);
    assert_eq!(
        err(&f),
        ValidationError::InvalidParams {
            detail: "param indices must be exactly 0..2, got [1, 1]".into()
        }
    );
}

#[test]
fn param_gap_is_rejected() {
    let f = function(vec![vec![param(0), param(2), ret(0)]]);
    assert_eq!(
        err(&f),
        ValidationError::InvalidParams {
            detail: "param indices must be exactly 0..2, got [0, 2]".into()
        }
    );
}

#[test]
fn empty_calltool_fields_are_rejected() {
    let f = function(vec![vec![call_tool("", "t", empty_template()), ret(0)]]);
    assert_eq!(
        err(&f),
        ValidationError::EmptyField {
            field: "server",
            block: BlockId(0),
            index: 0
        }
    );

    let f = function(vec![vec![call_tool("s", "", empty_template()), ret(0)]]);
    assert_eq!(
        err(&f),
        ValidationError::EmptyField {
            field: "tool",
            block: BlockId(0),
            index: 0
        }
    );
}

#[test]
fn empty_json_extract_path_is_rejected() {
    let f = function(vec![vec![
        param(0),
        IrOp::JsonExtract {
            source: ValueId(0),
            path: "".into(),
        },
        ret(1),
    ]]);
    assert_eq!(
        err(&f),
        ValidationError::EmptyField {
            field: "path",
            block: BlockId(0),
            index: 1
        }
    );
}

#[test]
fn empty_format_template_is_rejected() {
    let f = function(vec![vec![
        param(0),
        IrOp::FormatString {
            template: "".into(),
            args: vec![ValueId(0)],
        },
        ret(1),
    ]]);
    assert_eq!(
        err(&f),
        ValidationError::EmptyField {
            field: "template",
            block: BlockId(0),
            index: 1
        }
    );
}

#[test]
fn empty_guard_details_are_rejected() {
    let f = function(vec![vec![
        param(0),
        IrOp::Guard {
            condition: Predicate::True,
            on_fail: DeoptReason::PredicateFailed { detail: "".into() },
        },
        ret(0),
    ]]);
    assert_eq!(
        err(&f),
        ValidationError::EmptyField {
            field: "detail",
            block: BlockId(0),
            index: 1
        }
    );

    let f = function(vec![vec![
        param(0),
        IrOp::Guard {
            condition: Predicate::True,
            on_fail: DeoptReason::CapabilityMissing {
                capability: "".into(),
            },
        },
        ret(0),
    ]]);
    assert_eq!(
        err(&f),
        ValidationError::EmptyField {
            field: "capability",
            block: BlockId(0),
            index: 1
        }
    );
}

#[test]
fn empty_predicate_path_is_rejected() {
    let f = function(vec![
        vec![
            param(0),
            branch(
                Predicate::JsonMissing {
                    source: ValueId(0),
                    path: "".into(),
                },
                1,
                2,
            ),
        ],
        vec![ret(0)],
        vec![ret(0)],
    ]);
    assert_eq!(
        err(&f),
        ValidationError::EmptyField {
            field: "path",
            block: BlockId(0),
            index: 1
        }
    );
}

#[test]
fn template_refs_are_validated() {
    // v2 is the `return` itself, which does not produce a value.
    let f = function(vec![vec![
        call_tool("s", "t", ValueTemplate::Ref { id: ValueId(2) }),
        param(0),
        ret(0),
    ]]);
    assert_eq!(
        err(&f),
        ValidationError::RefToNonValue {
            block: BlockId(0),
            index: 0,
            value: ValueId(2)
        }
    );

    let f = function(vec![vec![
        call_tool(
            "s",
            "t",
            ValueTemplate::Array(vec![ValueTemplate::Ref { id: ValueId(1) }]),
        ),
        param(0),
        ret(0),
    ]]);
    assert_eq!(
        err(&f),
        ValidationError::UseBeforeDef {
            block: BlockId(0),
            index: 0,
            value: ValueId(1),
            def: 1
        }
    );
}

#[test]
fn errors_display_without_panicking() {
    let e = err(&function(vec![vec![param(0)]]));
    assert!(e.to_string().contains("block b0"), "{e}");
}

/// Resource limits: oversized functions are rejected up front, before the
/// validator's superlinear dominance analysis can allocate.
#[test]
fn oversized_functions_are_rejected_by_resource_limits() {
    use crate::validate::{MAX_BLOCKS, MAX_OPS};

    // Block-count cap, checked before any per-instruction work.
    let too_many_blocks = Function {
        blocks: (0..MAX_BLOCKS + 1)
            .map(|_| Block { ops: vec![ret(0)] })
            .collect(),
    };
    assert!(matches!(
        validate(&too_many_blocks),
        Err(ValidationError::TooManyBlocks { .. })
    ));

    // Instruction cap, checked before dominance matrices allocate.
    let guard = IrOp::Guard {
        condition: Predicate::True,
        on_fail: DeoptReason::CapabilityMissing {
            capability: "cap".into(),
        },
    };
    let too_many_ops = function(vec![vec![guard; MAX_OPS + 1]]);
    assert!(matches!(
        validate(&too_many_ops),
        Err(ValidationError::TooManyInstructions)
    ));

    // A function at exactly the limits still validates. Every block must be
    // reachable, so the chain branches strictly forward: block i targets
    // i+1 and i+2, and the last two blocks return.
    let mut blocks = Vec::with_capacity(MAX_BLOCKS);
    for i in 0..MAX_BLOCKS - 2 {
        // Only the entry block defines the param; every block branches
        // strictly forward to i+1 and i+2, keeping the whole chain reachable.
        let mut ops = Vec::new();
        if i == 0 {
            ops.push(param(0));
        }
        ops.push(branch(Predicate::True, (i + 1) as u32, (i + 2) as u32));
        blocks.push(Block { ops });
    }
    blocks.push(Block { ops: vec![ret(0)] });
    blocks.push(Block { ops: vec![ret(0)] });
    assert!(validate(&Function { blocks }).is_ok());
}
