//! Bounded validation for compilers that consume only part of each body
//! during module-wide analysis, then compile complete bodies independently.

use super::*;

/// A validated projection for compiler analysis. Only [`validate`] produces
/// a [`ValidatedModule`] suitable for execution by the interpreter.
pub struct ProjectedModule {
    module: DecodedModule,
    counts: Vec<usize>,
    features: FeatureSet,
    limits: ResourceLimits,
}

impl ProjectedModule {
    /// Module metadata, locals, and selected instructions in source order.
    /// Offset tables are empty. Use [`Self::decode_body`] for complete code.
    pub fn projection(&self) -> &DecodedModule {
        &self.module
    }

    /// Original instruction counts, including the final end, in definition order.
    pub fn instruction_counts(&self) -> &[usize] {
        &self.counts
    }

    /// Recover a complete validated body with its original offsets and policy.
    pub fn decode_body(&self, index: usize) -> Result<FunctionBody> {
        self.module.decode_body(index, &self.features, &self.limits)
    }
}

/// Validate a module for compilation, retaining only selected instructions in each body.
///
/// Returns `None` if validation fails or conservative resource estimates exceed
/// the limits. Use [`validate`] in that case for precise accounting and diagnostics.
/// The predicate runs on workers before validation of the whole module has
/// succeeded and must not publish code or other effects.
pub fn try_validate_projected(
    bytes: &[u8],
    features: &FeatureSet,
    limits: &ResourceLimits,
    keep: impl Fn(&Instruction) -> bool + Sync,
) -> Option<ProjectedModule> {
    try_validate_projected_with(bytes, features, limits, |_| (), |_, ins| keep(ins)).map(|(m, _)| m)
}

/// Validate and collect per-function compiler data in the projection pass.
///
/// After each body passes validation, a worker calls `init` with its instruction
/// count. In source order, `visit` updates that body's state and returns whether
/// to retain the original instruction. For example, a compiler can encode a
/// compact operation and retain only complex operands in the projection.
///
/// The returned states are in definition order. As with [`try_validate_projected`],
/// callbacks must keep results private until the entire module passes validation
/// and aggregate resource checks. Any failure discards all states and returns `None`.
pub fn try_validate_projected_with<T: Send>(
    bytes: &[u8],
    features: &FeatureSet,
    limits: &ResourceLimits,
    init: impl Fn(usize) -> T + Sync,
    visit: impl Fn(&mut T, &Instruction) -> bool + Sync,
) -> Option<(ProjectedModule, Vec<T>)> {
    project(bytes, features, limits, |m, ctx, scratch, i| {
        let mut body = m.decode_body(i, features, limits).ok()?;
        ctx.body_with_scratch(m.functions[i].0 as usize, &body, scratch)
            .ok()?;
        let count = body.instructions.len();
        let mut state = init(count);
        // Collect explicitly so a sparse projection releases the original capacity.
        let mut selected = Vec::new();
        for ins in body.instructions {
            if visit(&mut state, &ins) {
                selected.push(ins);
            }
        }
        body.instructions = selected;
        body.offsets = Vec::new();
        Some((count, body, state))
    })
}

/// Decode, validate and project one instruction at a time without retaining
/// whole function bodies. The initializer receives the body size in bytes,
/// including its locals. The visitor runs after each instruction passes its
/// checks, before the remainder of the function has been decoded. Return
/// true to retain the instruction in the projection.
///
/// Keep all state private until success. A malformed tail, a failed check
/// or an aggregate limit discards the entire result. Use [`validate`] for
/// precise diagnostics when this conservative path returns `None`.
pub fn try_validate_streaming_with<T: Send>(
    bytes: &[u8],
    features: &FeatureSet,
    limits: &ResourceLimits,
    init: impl Fn(usize) -> T + Sync,
    visit: impl Fn(&mut T, &Instruction) -> bool + Sync,
) -> Option<(ProjectedModule, Vec<T>)> {
    project(bytes, features, limits, |m, ctx, scratch, i| {
        let (locals, stream) = m.stream_body(i, features, limits).ok()?;
        ctx.begin_body(m.functions[i].0 as usize, &locals, scratch)
            .ok()?;
        let span = m.code[i].span;
        let mut state = init(span.end - span.start);
        let mut instructions = Vec::new();
        let count = stream
            .visit(
                #[inline(always)]
                |ins| {
                    ctx.check_body_op(scratch, None, &ins, std::convert::identity)?;
                    if visit(&mut state, &ins) {
                        instructions.push(ins);
                    }
                    Ok(())
                },
            )
            .ok()?;
        if !scratch.stack.controls.is_empty() {
            return None;
        }
        Some((
            count,
            FunctionBody {
                locals,
                instructions,
                offsets: Vec::new(),
                span,
            },
            state,
        ))
    })
}

fn project<T: Send>(
    bytes: &[u8],
    features: &FeatureSet,
    limits: &ResourceLimits,
    body: impl Fn(
        &DecodedModule,
        &Context<'_>,
        &mut BodyScratch,
        usize,
    ) -> Option<(usize, FunctionBody, T)>
    + Sync,
) -> Option<(ProjectedModule, Vec<T>)> {
    // The shell checks aggregate limits before workers expand locals. Its
    // body placeholders are private until every worker has validated its span.
    let mut shell = validate_incremental(bytes, features, limits, |_, raw| {
        CachedBodyMetrics::conservative(raw, features).ok()
    })
    .ok()?;
    let m = &shell.decoded;
    let threads = limits.body_threads(m.code.iter().map(|b| b.span.end - b.span.start).sum());
    let ordinals: Vec<_> = (0..m.code.len()).collect();
    let results = wtime_types::parallel::map_ordered(
        &ordinals,
        threads,
        || shell.body_worker(limits.max_type_work),
        |(ctx, scratch), &i| {
            let before = ctx.types.work();
            let (count, body, state) = body(m, ctx, scratch, i)?;
            if ctx.types.exhausted() {
                return None;
            }
            Some((ctx.types.work() - before, count, body, state))
        },
    );
    let mut work = shell.type_work_used;
    let mut counts = Vec::with_capacity(results.len());
    let mut states = Vec::with_capacity(results.len());
    for (slot, result) in shell.decoded.code.iter_mut().zip(results) {
        let (cost, count, body, state) = result?;
        states.push(state);
        work = work.checked_add(cost)?;
        if work > limits.max_type_work {
            return None;
        }
        counts.push(count);
        *slot = body;
    }
    Some((
        ProjectedModule {
            module: shell.decoded,
            counts,
            features: *features,
            limits: limits.clone(),
        },
        states,
    ))
}
