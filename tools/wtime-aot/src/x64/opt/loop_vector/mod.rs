//! SIMD vectorization of counted loops and pure nested loops.

mod axpy;
mod byte_loops;
mod general;
mod pure_outer;
mod pure_outer_lower;

pub(super) use axpy::vectorize_f64_axpy_loops;
pub(super) use byte_loops::{vectorize_byte_blur3_loops, vectorize_byte_sum_loops};
pub(super) use general::vectorize_general_counted_loops;
pub(super) use pure_outer::vectorize_pure_outer_loops;

use super::CfgDom;
use crate::x64::ir::{BlockId, IrFunc, Term, ValRange};

#[derive(Clone, Copy)]
enum PreEdge {
    Jump,
    ThenArm,
    ElseArm,
}

fn unique_loop_entry(
    ir: &IrFunc,
    dom: &CfgDom,
    bi: usize,
    changed: bool,
) -> Option<(usize, PreEdge, ValRange)> {
    let target = BlockId(bi as u32);
    let arity = ir.blocks[bi].params.len();
    let entry = |p: usize| match ir.blocks[p].term {
        Term::Jump { target: t, args } if t == target => Some((PreEdge::Jump, args)),
        Term::BranchIf {
            then_bb,
            then_args,
            else_bb,
            else_args,
            ..
        }
        | Term::CmpBranch {
            then_bb,
            then_args,
            else_bb,
            else_args,
            ..
        } => match (then_bb == target, else_bb == target) {
            (true, false) => Some((PreEdge::ThenArm, then_args)),
            (false, true) => Some((PreEdge::ElseArm, else_args)),
            _ => None,
        },
        _ => None,
    };
    if !changed && dom.rpo.len() == ir.blocks.len() {
        // The loop has one self-edge. Only a sole outside predecessor can enter it.
        let [a, b] = *dom.preds(target.0) else {
            return None;
        };
        let p = if a == target.0 { b } else { a } as usize;
        let (edge, args) = entry(p)?;
        return (args.len as usize == arity).then_some((p, edge, args));
    }

    // Earlier rewrites in this pass can add predecessors. Also include unreachable
    // predecessors if the IR has not reached its next compaction point.
    let mut result = None;
    for (p, bb) in ir.blocks.iter().enumerate() {
        if p == bi {
            continue;
        }
        let mut edges = 0;
        bb.term
            .for_each_succ(&ir.br_tables, |s| edges += usize::from(s == target));
        if edges != 0 {
            if edges != 1 || result.is_some() {
                return None;
            }
            let (edge, args) = entry(p)?;
            if args.len as usize != arity {
                return None;
            }
            result = Some((p, edge, args));
        }
    }
    result
}
