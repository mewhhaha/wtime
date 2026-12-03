//! Version loops with affine reads from a host read-only mapping.

use super::{
    BTreeMap, BTreeSet, CEmitter, Immediate, Instruction, Module, MultiRets, Res, ValType,
};
use super::{block_type, c_numeric_arity, emit_c_insn, simd};

const MAX_LOOP_INSNS: usize = 896;

#[derive(Clone, Debug)]
struct Sum {
    bias: u32,
    locals: Vec<u32>,
}

impl Sum {
    fn constant(bias: u32) -> Self {
        Self {
            bias,
            locals: Vec::new(),
        }
    }

    fn local(local: u32) -> Self {
        Self {
            bias: 0,
            locals: vec![local],
        }
    }

    fn plus(mut self, other: Self) -> Option<Self> {
        self.bias = self.bias.checked_add(other.bias)?;
        for local in other.locals {
            if self.locals.len() == 3 || self.locals.contains(&local) {
                return None;
            }
            self.locals.push(local);
        }
        Some(self)
    }

    fn without_cursor(mut self, cursor: u32) -> Option<Self> {
        let index = self.locals.iter().position(|&local| local == cursor)?;
        self.locals.remove(index);
        Some(self)
    }

    fn as_local(&self) -> Option<u32> {
        if self.bias == 0 && self.locals.len() == 1 {
            Some(self.locals[0])
        } else {
            None
        }
    }

    fn as_constant(&self) -> Option<u32> {
        self.locals.is_empty().then_some(self.bias)
    }
}

#[derive(Clone, Debug)]
enum Bound {
    Sum(Sum),
    Sub { from: u32, amount: u32 },
}

#[derive(Clone, Debug)]
struct Less {
    left: Bound,
    right: Bound,
}

#[derive(Clone, Debug)]
enum Fact {
    Unknown,
    Bound(Bound),
    Less(Less),
    Either(Less, Less),
}

impl Fact {
    fn from_sum(sum: Sum) -> Self {
        Self::Bound(Bound::Sum(sum))
    }

    fn sum(self) -> Option<Sum> {
        match self {
            Self::Bound(Bound::Sum(sum)) => Some(sum),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Values {
    stack: Vec<Fact>,
    locals: BTreeMap<u32, Fact>,
}

fn index(insn: &Instruction) -> Option<u32> {
    match insn.immediate {
        Immediate::Index(local) => Some(local),
        _ => None,
    }
}

impl Values {
    /// Recover local definitions across straight-line code. After an opaque
    /// control-flow region, any local written in it loses its fact.
    fn process(&mut self, insn: &Instruction) -> Option<()> {
        let fact = match insn.opcode {
            0x20 => {
                let local = index(insn)?;
                self.locals
                    .get(&local)
                    .cloned()
                    .unwrap_or_else(|| Fact::from_sum(Sum::local(local)))
            }
            0x21 | 0x22 => {
                let value = self.stack.pop()?;
                self.locals.insert(index(insn)?, value.clone());
                if insn.opcode == 0x22 {
                    self.stack.push(value);
                }
                return Some(());
            }
            0x41 => {
                let Immediate::I32(x) = insn.immediate else {
                    return None;
                };
                Fact::from_sum(Sum::constant(x as u32))
            }
            0x6a | 0x6b => {
                let right = self.stack.pop()?.sum();
                let left = self.stack.pop()?.sum();
                match (left, right) {
                    (Some(a), Some(b)) if insn.opcode == 0x6a => {
                        a.plus(b).map(Fact::from_sum).unwrap_or(Fact::Unknown)
                    }
                    (Some(a), Some(b)) => match (a.as_local(), b.as_constant()) {
                        (Some(from), Some(amount)) => Fact::Bound(Bound::Sub { from, amount }),
                        _ => Fact::Unknown,
                    },
                    _ => Fact::Unknown,
                }
            }
            0x49 | 0x4b => {
                let right = self.stack.pop()?;
                let left = self.stack.pop()?;
                match (left, right) {
                    (Fact::Bound(a), Fact::Bound(b)) if insn.opcode == 0x49 => {
                        Fact::Less(Less { left: a, right: b })
                    }
                    (Fact::Bound(a), Fact::Bound(b)) => Fact::Less(Less { left: b, right: a }),
                    _ => Fact::Unknown,
                }
            }
            0x72 => {
                let right = self.stack.pop()?;
                let left = self.stack.pop()?;
                match (left, right) {
                    (Fact::Less(a), Fact::Less(b)) => Fact::Either(a, b),
                    _ => Fact::Unknown,
                }
            }
            _ => {
                let (pops, pushes) = match insn.opcode {
                    0x01 => (0, 0),
                    0x1a | 0x24 => (1, 0),
                    0x1b | 0x1c => (3, 1),
                    0x23 | 0x3f | 0x42..=0x44 => (0, 1),
                    0x28..=0x35 => (1, 1),
                    0x36..=0x3e => (2, 0),
                    op => c_numeric_arity(op).or_else(|| simd::stack_effect(op))?,
                };
                self.stack.truncate(self.stack.len().checked_sub(pops)?);
                self.stack
                    .extend(std::iter::repeat_n(Fact::Unknown, pushes));
                return Some(());
            }
        };
        self.stack.push(fact);
        Some(())
    }
}

fn region_end(code: &[Instruction], start: usize) -> Option<usize> {
    let mut depth = 1u32;
    for (pc, insn) in code.iter().enumerate().skip(start + 1) {
        match insn.opcode {
            0x02..=0x04 => depth += 1,
            0x0b => {
                depth -= 1;
                if depth == 0 {
                    return Some(pc);
                }
            }
            _ => {}
        }
    }
    None
}

fn full_then(region: &[Instruction]) -> &[Instruction] {
    if region.last().is_some_and(|insn| insn.opcode == 0x05) {
        &region[..region.len() - 1]
    } else {
        region
    }
}

fn exits_loop(region: &[Instruction]) -> bool {
    full_then(region).split_last().is_some_and(|(last, prior)| {
        last.opcode == 0x0c
            && index(last).is_some_and(|d| d >= 2)
            && !prior
                .iter()
                .any(|insn| matches!(insn.opcode, 0x00 | 0x02..=0x13))
    })
}

// A proof end covers at most limit + bias + the sum of all invariant locals
// in the group. Union is conservative because each component is unsigned.
#[derive(Default)]
struct End {
    bias: u32,
    locals: BTreeSet<u32>,
}

impl End {
    fn add(&mut self, value: &Sum, width: u32, headroom: u32) -> Option<()> {
        let end = value.bias.checked_add(width)?;
        self.bias = self.bias.max(end.saturating_sub(headroom));
        self.locals.extend(value.locals.iter().copied());
        Some(())
    }

    fn expr(&self, limit: u32) -> String {
        let mut expr = format!("(uint64_t)(uint32_t)l{limit}");
        for local in &self.locals {
            expr.push_str(&format!(" + (uint32_t)l{local}"));
        }
        if self.bias != 0 {
            expr.push_str(&format!(" + {}u", self.bias));
        }
        expr
    }
}

struct Read {
    memory: u32,
    address: Sum,
}

struct Plan {
    end: usize,
    wrapped_head: Option<usize>,
    cursor: u32,
    cutoff: u32,
    headroom: u32,
    reads: BTreeMap<usize, Read>,
    span: BTreeMap<u32, End>,
    guards: BTreeMap<usize, usize>,
    view: BTreeMap<u32, End>,
}

fn guarded_access(fact: Fact) -> Option<(u32, u32, Sum)> {
    let Fact::Either(first, second) = fact else {
        return None;
    };
    fn check(size: Less, last: Less) -> Option<(u32, u32, Sum)> {
        let (Bound::Sum(length), Bound::Sum(size)) = (size.left, size.right) else {
            return None;
        };
        let (Bound::Sub { from, amount }, Bound::Sum(at)) = (last.left, last.right) else {
            return None;
        };
        let len = length.as_local()?;
        (len == from && size.as_constant()? == amount && amount > 0).then_some((len, amount, at))
    }
    check(first.clone(), second.clone()).or_else(|| check(second, first))
}

struct LoopHead {
    cursor: u32,
    cutoff: u32,
    headroom: u32,
    body: usize,
    wrapped: Option<usize>,
    values: Values,
}

fn loop_head(code: &[Instruction], latch: usize) -> Option<LoopHead> {
    // The byte-search vectorizer emits this when it precomputes the first
    // disallowed start. The original comparison has no wrapping addition.
    if let Some([cursor, cutoff, cmp, exit]) = code.get(1..5)
        && cursor.opcode == 0x20
        && cutoff.opcode == 0x20
        && cmp.opcode == 0x4f
        && exit.opcode == 0x0d
        && index(exit)? > 0
    {
        return Some(LoopHead {
            cursor: index(cursor)?,
            cutoff: index(cutoff)?,
            headroom: 1,
            body: 5,
            wrapped: None,
            values: Values::default(),
        });
    }

    let mut values = Values::default();
    let mut pc = 1;
    while pc < latch && code[pc].opcode != 0x04 {
        values.process(&code[pc])?;
        pc += 1;
    }
    let Fact::Less(Less {
        left: Bound::Sum(limit),
        right: Bound::Sum(start),
    }) = values.stack.pop()?
    else {
        return None;
    };
    if !values.stack.is_empty()
        || start.locals.len() != 1
        || !(1..=0x7fff_ffff).contains(&start.bias)
        || code[pc].immediate != Immediate::Block(-64)
    {
        return None;
    }
    let end = region_end(code, pc)?;
    if !exits_loop(&code[pc + 1..end]) {
        return None;
    }
    Some(LoopHead {
        cursor: start.locals[0],
        cutoff: limit.as_local()?,
        headroom: start.bias,
        body: end + 1,
        wrapped: Some(pc),
        values,
    })
}

fn plan(module: &Module, code: &[Instruction], locals: &[ValType]) -> Option<Plan> {
    if code.first()?.opcode != 0x03 || code[0].immediate != Immediate::Block(-64) {
        return None;
    }
    let code = &code[..code.len().min(MAX_LOOP_INSNS)];
    let end = region_end(code, 0)?;
    let latch = end.checked_sub(1)?;
    if code[latch].opcode != 0x0c || index(&code[latch])? != 0 {
        return None;
    }

    let mut depth = 0;
    let mut writes = BTreeMap::new();
    let mut exits = BTreeMap::new();
    for (pc, insn) in code[..end].iter().enumerate().skip(1) {
        if depth == 0 && insn.opcode == 0x04 && insn.immediate == Immediate::Block(-64) {
            let close = region_end(code, pc)?;
            if exits_loop(&code[pc + 1..close]) {
                exits.insert(pc, close);
            }
        }
        match insn.opcode {
            // The re-emitter preserves all validated internal and exit
            // branches. Only this latch may reenter the cloned loop.
            0x02..=0x04 => depth += 1,
            0x0b => depth -= 1,
            0x0c | 0x0d if index(insn)? == depth && pc != latch => return None,
            0x21 | 0x22 => {
                writes.entry(index(insn)?).or_insert_with(Vec::new).push(pc);
            }
            // A direct call in an opaque block may use the same host view.
            // Admit it only when the module cannot call back into the host.
            0x10 if depth != 0 && module.imports.is_empty() => {}
            0x06..=0x0a | 0x0e | 0x10..=0x19 | 0x1f | 0x40 => return None,
            _ => {}
        }
    }
    let invariant =
        |id| locals.get(id as usize) == Some(&ValType::I32) && !writes.contains_key(&id);
    let LoopHead {
        cursor,
        cutoff,
        headroom,
        body,
        wrapped,
        mut values,
    } = loop_head(code, latch)?;
    if cursor == cutoff || locals.get(cursor as usize) != Some(&ValType::I32) || !invariant(cutoff)
    {
        return None;
    }
    // A successful search can update the cursor before exiting. Only
    // writes on paths that reach the loop latch advance the scan.
    let mut updates = writes
        .get(&cursor)?
        .iter()
        .copied()
        .filter(|pc| !exits.iter().any(|(start, end)| start < pc && pc < end));
    let cursor_write = updates.next()?;
    if cursor_write < body || updates.next().is_some() {
        return None;
    }

    let mut result = Plan {
        end,
        wrapped_head: wrapped,
        cursor,
        cutoff,
        headroom,
        reads: BTreeMap::new(),
        span: BTreeMap::new(),
        guards: BTreeMap::new(),
        view: BTreeMap::new(),
    };
    // An exit arm does not contribute facts to the next iteration.
    let mut pc = body;
    while pc < latch {
        let insn = &code[pc];
        match insn.opcode {
            0x02..=0x04 => {
                let end = region_end(code, pc)?;
                if insn.opcode == 0x04 {
                    let condition = values.stack.pop()?;
                    let is_trap_guard = insn.immediate == Immediate::Block(-64)
                        && full_then(&code[pc + 1..end]).len() == 1
                        && code[pc + 1].opcode == 0x00;
                    if is_trap_guard
                        && let Some((length, width, at)) = guarded_access(condition)
                        && invariant(length)
                        && let Some(extra) = at.without_cursor(cursor)
                        && extra.locals.iter().copied().all(invariant)
                    {
                        result
                            .view
                            .entry(length)
                            .or_default()
                            .add(&extra, width, headroom)?;
                        result.guards.insert(pc, end);
                    }
                }
                let (params, results) = block_type(module, &insn.immediate).ok()?;
                let rest = values.stack.len().checked_sub(params.len())?;
                values.stack.truncate(rest);
                values
                    .stack
                    .extend(std::iter::repeat_n(Fact::Unknown, results.len()));
                if !exits.contains_key(&pc) {
                    for insn in &code[pc + 1..end] {
                        if matches!(insn.opcode, 0x21 | 0x22) {
                            values.locals.insert(index(insn)?, Fact::Unknown);
                        }
                    }
                }
                pc = end;
            }
            0xfd00 => {
                let address = values.stack.pop()?.sum();
                values.stack.push(Fact::Unknown);
                if pc < cursor_write
                    && let Immediate::MemArg { memory, offset, .. } = insn.immediate
                    && module
                        .host_ro_mems
                        .get(&memory)
                        .is_some_and(|&cap| cap <= 0x1_0000_0000)
                    && let Some(address) = address
                    && let Some(mut extra) = address.without_cursor(cursor)
                    && extra.locals.iter().copied().all(invariant)
                {
                    extra.bias = extra.bias.checked_add(u32::try_from(offset).ok()?)?;
                    result
                        .span
                        .entry(memory)
                        .or_default()
                        .add(&extra, 16, headroom)?;
                    result.reads.insert(
                        pc,
                        Read {
                            memory,
                            address: extra,
                        },
                    );
                }
            }
            _ => values.process(insn)?,
        }
        pc += 1;
    }
    let update = values.locals.get(&cursor)?.clone().sum()?;
    if result.reads.is_empty()
        || update.locals.as_slice() != [cursor]
        || !(1..=0x7fff_ffff).contains(&update.bias)
        || !values.stack.is_empty()
    {
        return None;
    }
    Some(result)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_emit(
    module: &Module,
    multi: &MultiRets,
    locals: &[ValType],
    ml: &str,
    emitter: &mut CEmitter,
    code: &[Instruction],
    pc: usize,
    loop_written_globals: &BTreeMap<usize, Vec<u32>>,
) -> Res<()> {
    if module.host_ro_mems.is_empty()
        || emitter.frames.last().is_some_and(|frame| frame.unreachable)
    {
        return Ok(());
    }
    let Some(plan) = plan(module, &code[pc..], locals) else {
        return Ok(());
    };
    let Plan {
        cursor,
        cutoff,
        headroom,
        ..
    } = plan;
    emitter.materialize(|_| true, None)?;

    // Both entry indices are below 2^31. While the loop runs, index +
    // headroom <= cutoff and the positive latch update is below 2^31.
    // Thus the next head test (even the one that exits) cannot wrap.
    // Each address is <= the checked end of the actual host mapping.
    // Preserve the original loop on the complement, including the first
    // trapping load of a short binding.
    let mut condition = format!(
        "((uint32_t)l{cursor} | (uint32_t)l{cutoff}) <= 0x7fffffffu && (uint32_t)l{cutoff} >= {headroom}u"
    );
    for (&len, end) in &plan.view {
        condition.push_str(&format!(" && {} <= (uint32_t)l{len}", end.expr(cutoff)));
    }
    for (&memory, end) in &plan.span {
        condition.push_str(&format!(" && {} <= wt_ro_len_{memory}", end.expr(cutoff)));
    }
    emitter.line("#ifndef WT_SPECTRE_MITIGATIONS");
    emitter.line(&format!("if ({condition}) {{"));
    let mut offset = 0;
    let entry_dirty = emitter.dirty_globals.clone();
    while offset <= plan.end {
        if let Some(&end) = plan.guards.get(&offset) {
            // The guard body contains only unreachable. Keep evaluation of
            // its operands and any intervening local writes.
            emitter.pop()?;
            offset = end + 1;
            continue;
        }
        let insn = &code[pc + offset];
        if Some(offset) == plan.wrapped_head {
            emitter.pop()?;
            emitter.push(
                ValType::I32,
                &format!("((uint32_t)l{cursor} > (uint32_t)l{cutoff} - {headroom}u)"),
            )?;
        }
        if let Some(read) = plan.reads.get(&offset) {
            emitter.pop()?;
            let mut addr = format!("wt_ro_ptr_{} + (uint32_t)l{cursor}", read.memory);
            for local in &read.address.locals {
                addr.push_str(&format!(" + (uint32_t)l{local}"));
            }
            if read.address.bias != 0 {
                addr.push_str(&format!(" + {}u", read.address.bias));
            }
            let tmp = emitter.declare("wt_span_v128", "wt_v128");
            emitter.line(&format!("memcpy(&{tmp}, {addr}, 16);"));
            emitter.push(ValType::V128, &tmp)?;
        } else {
            emit_c_insn(
                module,
                multi,
                locals,
                ml,
                emitter,
                pc + offset,
                insn,
                loop_written_globals,
            )?;
        }
        offset += 1;
    }
    // The clone terminates at the unconditional latch or exits to an
    // enclosing Wasm frame. Compilation of the checked branch starts
    // with the initial cache state. Branches out of the clone have
    // already merged their dirty globals into the enclosing frames.
    emitter.dirty_globals = entry_dirty;
    emitter.line("}");
    emitter.line("#endif");
    Ok(())
}
