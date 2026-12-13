//! Summarize context switches and select small helpers for Store functions.

use crate::x64::ir::{CTX_FLAG_CLOBBERS_MEM_REGS, CTX_FLAG_TAIL_SWITCH};
use crate::x64::module::{CompileBudget, X64Module};

/// A normal Store call restores its own context before returning. Only
/// imports and functions with tail calls can return in another instance.
/// Conservatively assume all callees can clobber memory registers. If the
/// optional summary cannot be built, lowering restores context on every call.
pub(super) fn context_flags(
    bodies: &[wtime_validate::FunctionBody],
    imports: usize,
    workers: usize,
    budget: &CompileBudget,
) -> Option<std::sync::Arc<[u8]>> {
    let both = CTX_FLAG_CLOBBERS_MEM_REGS | CTX_FLAG_TAIL_SWITCH;
    super::super::parallel_try_map(imports + bodies.len(), workers, |fi| {
        let Some(i) = fi.checked_sub(imports) else {
            return Some(both);
        };
        for chunk in bodies[i].instructions.chunks(4096) {
            budget.check_deadline().ok()?;
            if chunk
                .iter()
                .any(|op| matches!(op.opcode, 0x12 | 0x13 | 0x15))
            {
                return Some(both);
            }
        }
        Some(CTX_FLAG_CLOBBERS_MEM_REGS)
    })
    .map(Into::into)
}

pub(super) const MAX_HELPER: usize = 384;

fn direct_calls(
    body: &wtime_validate::FunctionBody,
    imports: usize,
) -> impl Iterator<Item = usize> + '_ {
    body.instructions.iter().filter_map(move |op| {
        if matches!(op.opcode, 0x10 | 0x12)
            && let wtime_validate::Immediate::Index(func) = op.immediate
        {
            return (func as usize).checked_sub(imports);
        }
        None
    })
}

/// Resolve helpers for this caller only. A fixed per-caller limit bounds
/// temporary IR independently of module size and worker scheduling.
pub(super) fn inline_targets(
    caller: &wtime_validate::FunctionBody,
    bodies: &[wtime_validate::FunctionBody],
    imports: usize,
) -> Vec<usize> {
    const MAX_TARGETS: usize = 8;
    let mut targets = Vec::new();
    for target in direct_calls(caller, imports) {
        let body = &bodies[target];
        if body.instructions.len() > MAX_HELPER || targets.contains(&target) {
            continue;
        }
        targets.push(target);
        // Include one wrapper level. prepare_leaves verifies both bodies
        // before any expansion, so cycles and non-leaves cannot recurse.
        let mut nested = direct_calls(body, imports);
        if targets.len() < MAX_TARGETS
            && let Some(inner) = nested.next()
            && nested.next().is_none()
            && bodies[inner].instructions.len() <= MAX_HELPER
            && !targets.contains(&inner)
        {
            targets.push(inner);
        }
        if targets.len() >= MAX_TARGETS {
            break;
        }
    }
    targets
}

/// Follow direct calls in breadth-first order, so aliases and export order
/// cannot affect a loop's distance from the nearest Store entry point.
/// A depth bound limits the cost of optimizing deeply nested library code.
pub(super) fn select_kernels(
    bodies: &[wtime_validate::FunctionBody],
    module: &X64Module,
    budget: &CompileBudget,
) -> Result<Vec<bool>, String> {
    const MAX_BODY: usize = 8192;
    const MAX_CALL_DEPTH: usize = 8;
    let imports = module.imports.len();
    let mut selected = vec![false; bodies.len()];
    let mut queue = Vec::new();
    let mut enqueue = |queue: &mut Vec<usize>, i: usize| {
        if !selected[i] && bodies[i].instructions.len() <= MAX_BODY {
            selected[i] = true;
            queue.push(i);
        }
    };
    for func in module
        .exported_funcs
        .iter()
        .map(|&(_, fi)| fi)
        .chain(module.start.map(|fi| fi as usize))
    {
        if let Some(i) = func.checked_sub(imports) {
            enqueue(&mut queue, i);
        }
    }
    let mut next = 0;
    for _ in 0..MAX_CALL_DEPTH {
        let end = queue.len();
        while next < end {
            budget.check_deadline()?;
            for target in direct_calls(&bodies[queue[next]], imports) {
                enqueue(&mut queue, target);
            }
            next += 1;
        }
    }
    // Include compact loops even when reached indirectly. Small modules
    // can afford all loops, including large indirect entry points.
    let total: usize = bodies.iter().map(|b| b.instructions.len()).sum();
    let compact_limit = if total <= MAX_BODY { MAX_BODY } else { 256 };
    for (i, body) in bodies.iter().enumerate() {
        if i.is_multiple_of(256) {
            budget.check_deadline()?;
        }
        selected[i] = (selected[i] || body.instructions.len() <= compact_limit)
            && body.instructions.iter().any(|op| op.opcode == 0x03);
    }
    Ok(selected)
}
