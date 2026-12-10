//! Strict validation for SSA workflow IR functions.
//!
//! [`validate`] enforces the structural invariants the compiler relies on:
//! forward-only control flow, exactly one terminator per block, use-after-def
//! SSA references, contiguous `param` indices, non-empty metadata fields, and
//! resource limits on function size.

use crate::{BlockId, DeoptReason, Function, IrOp, Predicate, ValueId, ValueTemplate};
use std::fmt;

/// Why a [`Function`] failed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    /// The function has no blocks.
    EmptyFunction,
    /// The function has more blocks than [`MAX_BLOCKS`].
    TooManyBlocks { blocks: usize },
    /// The function has more instructions than [`MAX_OPS`] (or than a
    /// [`ValueId`] can address).
    TooManyInstructions,
    /// A block does not end in `branch` or `return`.
    MissingTerminator { block: BlockId },
    /// `branch`/`return` appears before the last instruction of a block.
    TerminatorNotLast { block: BlockId, index: usize },
    /// A branch targets a block that does not exist.
    BranchTargetOutOfRange { block: BlockId, target: BlockId },
    /// A branch's two targets are the same block.
    BranchTargetsEqual { block: BlockId, target: BlockId },
    /// A branch targets its own block or an earlier one; control flow is a
    /// forward-only DAG.
    BackwardBranch { block: BlockId, target: BlockId },
    /// A block is neither the entry nor a branch target.
    UnreachableBlock { block: BlockId },
    /// A value reference is out of range.
    ValueOutOfRange {
        block: BlockId,
        index: usize,
        value: ValueId,
    },
    /// A value is read before the instruction that defines it.
    UseBeforeDef {
        block: BlockId,
        index: usize,
        value: ValueId,
        def: u32,
    },
    /// A value is read in a block its defining block does not dominate.
    NonDominatedUse {
        block: BlockId,
        index: usize,
        value: ValueId,
        def_block: BlockId,
    },
    /// A value references a non-value-producing instruction.
    RefToNonValue {
        block: BlockId,
        index: usize,
        value: ValueId,
    },
    /// `param` indices are not exactly `0..n`.
    InvalidParams { detail: String },
    /// A required string field is empty.
    EmptyField {
        field: &'static str,
        block: BlockId,
        index: usize,
    },
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyFunction => write!(f, "function has no blocks"),
            Self::TooManyBlocks { blocks } => {
                write!(f, "function has {blocks} blocks, exceeding the {MAX_BLOCKS}-block limit")
            }
            Self::TooManyInstructions => {
                write!(f, "function exceeds the {MAX_OPS}-instruction limit")
            }
            Self::MissingTerminator { block } => {
                write!(f, "block {block} does not end in `branch` or `return`")
            }
            Self::TerminatorNotLast { block, index } => write!(
                f,
                "terminator in block {block} at index {index} is not the last instruction"
            ),
            Self::BranchTargetOutOfRange { block, target } => {
                write!(f, "branch in block {block} targets missing block {target}")
            }
            Self::BranchTargetsEqual { block, target } => write!(
                f,
                "branch in block {block} has equal then/else targets ({target})"
            ),
            Self::BackwardBranch { block, target } => write!(
                f,
                "branch in block {block} targets block {target}: control flow is forward-only"
            ),
            Self::UnreachableBlock { block } => {
                write!(f, "block {block} is neither the entry nor a branch target")
            }
            Self::ValueOutOfRange { block, index, value } => write!(
                f,
                "instruction {index} in block {block} references out-of-range value {value}"
            ),
            Self::UseBeforeDef { block, index, value, def } => write!(
                f,
                "instruction {index} in block {block} uses {value} defined at flat index {def} (use before def)"
            ),
            Self::NonDominatedUse { block, index, value, def_block } => write!(
                f,
                "instruction {index} in block {block} uses {value} defined in block {def_block}, which does not dominate it"
            ),
            Self::RefToNonValue { block, index, value } => write!(
                f,
                "instruction {index} in block {block} references {value}, which does not define a value"
            ),
            Self::InvalidParams { detail } => write!(f, "invalid `param` indices: {detail}"),
            Self::EmptyField { field, block, index } => write!(
                f,
                "instruction {index} in block {block} has an empty `{field}`"
            ),
        }
    }
}

impl std::error::Error for ValidationError {}

/// Maximum blocks a validated function may contain. The validator's
/// dominance analysis allocates O(n²) booleans, so this cap doubles as a
/// memory bound (~16 MiB of dominance state at the limit); no real mined
/// skill comes anywhere near it, and adversarial IR is rejected up front.
pub const MAX_BLOCKS: usize = 4_096;

/// Maximum total instructions a validated function may contain. Mined hot
/// paths are straight-line chains of a few dozen ops; this cap is orders of
/// magnitude above any legitimate function.
pub const MAX_OPS: usize = 262_144;

/// Validate an SSA workflow function.
///
/// # Errors
///
/// Returns the first [`ValidationError`] found, checked in this order:
/// resource limits, block structure and terminators, branch targets,
/// reachability, SSA value references with dominance (including those nested
/// in [`ValueTemplate`] and [`Predicate`]), empty metadata fields, and
/// `param` index contiguity.
pub fn validate(function: &Function) -> Result<(), ValidationError> {
    let n_blocks = function.blocks.len();
    if n_blocks == 0 {
        return Err(ValidationError::EmptyFunction);
    }
    if n_blocks > MAX_BLOCKS {
        return Err(ValidationError::TooManyBlocks { blocks: n_blocks });
    }

    // `starts[b]` is the flat index of block b's first instruction, so every
    // SSA value is its flat instruction index across the whole function.
    let mut starts = Vec::with_capacity(n_blocks);
    let mut total: usize = 0;
    for block in &function.blocks {
        starts.push(total as u32);
        total += block.ops.len();
        if total > MAX_OPS {
            return Err(ValidationError::TooManyInstructions);
        }
    }

    // Every block ends in exactly one terminator, and branches target
    // strictly later blocks, which keeps control flow a forward-only DAG.
    for (bi, block) in function.blocks.iter().enumerate() {
        let bid = BlockId(bi as u32);
        if block.ops.is_empty() {
            return Err(ValidationError::MissingTerminator { block: bid });
        }
        let last = block.ops.len() - 1;
        for (i, op) in block.ops.iter().enumerate() {
            let is_terminator = matches!(op, IrOp::Branch { .. } | IrOp::Return { .. });
            if is_terminator && i != last {
                return Err(ValidationError::TerminatorNotLast {
                    block: bid,
                    index: i,
                });
            }
            if !is_terminator && i == last {
                return Err(ValidationError::MissingTerminator { block: bid });
            }
            if let IrOp::Branch {
                then_block,
                else_block,
                ..
            } = op
            {
                if then_block == else_block {
                    return Err(ValidationError::BranchTargetsEqual {
                        block: bid,
                        target: *then_block,
                    });
                }
                for target in [*then_block, *else_block] {
                    if target.0 as usize >= n_blocks {
                        return Err(ValidationError::BranchTargetOutOfRange { block: bid, target });
                    }
                    if target.0 <= bid.0 {
                        return Err(ValidationError::BackwardBranch { block: bid, target });
                    }
                }
            }
        }
    }

    // Entry block plus every branch target must be reachable.
    let mut reachable = vec![false; n_blocks];
    reachable[0] = true;
    let mut stack = vec![0usize];
    while let Some(bi) = stack.pop() {
        for op in &function.blocks[bi].ops {
            if let IrOp::Branch {
                then_block,
                else_block,
                ..
            } = op
            {
                for target in [then_block.0 as usize, else_block.0 as usize] {
                    if !reachable[target] {
                        reachable[target] = true;
                        stack.push(target);
                    }
                }
            }
        }
    }
    if let Some(bi) = reachable.iter().position(|&seen| !seen) {
        return Err(ValidationError::UnreachableBlock {
            block: BlockId(bi as u32),
        });
    }

    // Flat instruction index → block that contains it.
    let mut def_block: Vec<usize> = Vec::with_capacity(total);
    for (bi, block) in function.blocks.iter().enumerate() {
        for _ in &block.ops {
            def_block.push(bi);
        }
    }

    // Dominator sets over the forward-only block DAG: `doms[b][d]` is true
    // when block d runs before b on every path from the entry. All edges go
    // strictly forward, so one pass in block order converges.
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for (bi, block) in function.blocks.iter().enumerate() {
        for op in &block.ops {
            if let IrOp::Branch {
                then_block,
                else_block,
                ..
            } = op
            {
                preds[then_block.0 as usize].push(bi);
                preds[else_block.0 as usize].push(bi);
            }
        }
    }
    let mut doms: Vec<Vec<bool>> = vec![Vec::new(); n_blocks];
    doms[0] = vec![false; n_blocks];
    doms[0][0] = true;
    for b in 1..n_blocks {
        let mut dom: Option<Vec<bool>> = None;
        for &pred in &preds[b] {
            dom = Some(match dom.take() {
                None => doms[pred].clone(),
                Some(mut acc) => {
                    for (acc_dom, pred_dom) in acc.iter_mut().zip(&doms[pred]) {
                        *acc_dom &= *pred_dom;
                    }
                    acc
                }
            });
        }
        // Unreachable blocks were rejected above, so every block here has a
        // predecessor; the fallback only satisfies the type checker.
        let mut dom = dom.unwrap_or_else(|| vec![false; n_blocks]);
        dom[b] = true;
        doms[b] = dom;
    }

    let produces: Vec<bool> = function
        .blocks
        .iter()
        .flat_map(|block| block.ops.iter().map(IrOp::defines_value))
        .collect();

    // SSA rule: a use is valid when its definition dominates it — an earlier
    // position in the same block, or a block on every path to the use.
    let check_use = |block: BlockId, index: usize, value: ValueId| -> Result<(), ValidationError> {
        let pos = starts[block.0 as usize] + index as u32;
        if value.0 as usize >= total {
            Err(ValidationError::ValueOutOfRange {
                block,
                index,
                value,
            })
        } else if !produces[value.0 as usize] {
            Err(ValidationError::RefToNonValue {
                block,
                index,
                value,
            })
        } else {
            let def = def_block[value.0 as usize];
            if def != block.0 as usize && !doms[block.0 as usize][def] {
                Err(ValidationError::NonDominatedUse {
                    block,
                    index,
                    value,
                    def_block: BlockId(def as u32),
                })
            } else if def == block.0 as usize && value.0 >= pos {
                Err(ValidationError::UseBeforeDef {
                    block,
                    index,
                    value,
                    def: value.0,
                })
            } else {
                Ok(())
            }
        }
    };

    let mut params = Vec::new();
    for (bi, block) in function.blocks.iter().enumerate() {
        let bid = BlockId(bi as u32);
        for (i, op) in block.ops.iter().enumerate() {
            for value in op.uses() {
                check_use(bid, i, value)?;
            }
            match op {
                IrOp::Param { index, .. } => params.push(*index),
                IrOp::CallTool {
                    server,
                    tool,
                    args_template,
                } => {
                    require_non_empty("server", server, bid, i)?;
                    require_non_empty("tool", tool, bid, i)?;
                    check_template(args_template, bid, i, &check_use)?;
                }
                IrOp::JsonExtract { path, .. } => require_non_empty("path", path, bid, i)?,
                IrOp::FormatString { template, .. } => {
                    require_non_empty("template", template, bid, i)?
                }
                IrOp::Guard { condition, on_fail } => {
                    check_predicate(condition, bid, i)?;
                    check_deopt_reason(on_fail, bid, i)?;
                }
                IrOp::Branch { condition, .. } => check_predicate(condition, bid, i)?,
                IrOp::Return { .. } => {}
            }
        }
    }

    params.sort_unstable();
    if params
        .iter()
        .enumerate()
        .any(|(i, &index)| index != i as u32)
    {
        return Err(ValidationError::InvalidParams {
            detail: format!(
                "param indices must be exactly 0..{}, got {params:?}",
                params.len()
            ),
        });
    }

    Ok(())
}

fn require_non_empty(
    field: &'static str,
    value: &str,
    block: BlockId,
    index: usize,
) -> Result<(), ValidationError> {
    if value.is_empty() {
        Err(ValidationError::EmptyField {
            field,
            block,
            index,
        })
    } else {
        Ok(())
    }
}

fn check_template(
    template: &ValueTemplate,
    block: BlockId,
    index: usize,
    check_use: &impl Fn(BlockId, usize, ValueId) -> Result<(), ValidationError>,
) -> Result<(), ValidationError> {
    match template {
        ValueTemplate::Ref { id } => check_use(block, index, *id),
        ValueTemplate::Literal(_) => Ok(()),
        ValueTemplate::Array(items) => {
            for item in items {
                check_template(item, block, index, check_use)?;
            }
            Ok(())
        }
        ValueTemplate::Object(map) => {
            for value in map.values() {
                check_template(value, block, index, check_use)?;
            }
            Ok(())
        }
    }
}

fn check_predicate(
    condition: &Predicate,
    block: BlockId,
    index: usize,
) -> Result<(), ValidationError> {
    match condition {
        Predicate::True | Predicate::JsonIs { .. } => Ok(()),
        Predicate::JsonEq { path, .. } | Predicate::JsonMissing { path, .. } => {
            require_non_empty("path", path, block, index)
        }
    }
}

fn check_deopt_reason(
    reason: &DeoptReason,
    block: BlockId,
    index: usize,
) -> Result<(), ValidationError> {
    match reason {
        DeoptReason::PredicateFailed { detail } => {
            require_non_empty("detail", detail, block, index)
        }
        DeoptReason::CapabilityMissing { capability } => {
            require_non_empty("capability", capability, block, index)
        }
    }
}

#[cfg(test)]
mod tests;
