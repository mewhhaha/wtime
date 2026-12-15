//! Version loops with affine or bounded reads from a host read-only mapping.

use super::{
    BTreeMap, BTreeSet, CEmitter, Immediate, Instruction, Module, MultiRets, Res, ValType,
};
use super::{block_type, c_numeric_arity, emit_c_insn, simd};

const MAX_LOOP_INSNS: usize = 2048;

#[derive(Clone, Debug)]
struct Sum {
    bias: u32,
    extra_max: u64,
    locals: Vec<u32>,
}

impl Sum {
    fn constant(bias: u32) -> Self {
        Self {
            bias,
            extra_max: 0,
            locals: Vec::new(),
        }
    }

    fn local(local: u32) -> Self {
        Self {
            bias: 0,
            extra_max: 0,
            locals: vec![local],
        }
    }

    fn bounded(max: u32) -> Self {
        Self {
            bias: 0,
            extra_max: u64::from(max),
            locals: Vec::new(),
        }
    }

    fn plus(mut self, other: Self) -> Option<Self> {
        self.bias = self.bias.checked_add(other.bias)?;
        self.extra_max = self.extra_max.checked_add(other.extra_max)?;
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
        if self.bias == 0 && self.extra_max == 0 && self.locals.len() == 1 {
            Some(self.locals[0])
        } else {
            None
        }
    }

    fn as_constant(&self) -> Option<u32> {
        (self.extra_max == 0 && self.locals.is_empty()).then_some(self.bias)
    }

    fn max_bias(&self) -> Option<u64> {
        u64::from(self.bias).checked_add(self.extra_max)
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
    Bounded { max: u32, local: Option<u32> },
    IsZero(u32),
    Less(Less),
    Le(Less),
    Either(Less, Less),
}

impl Fact {
    fn from_sum(sum: Sum) -> Self {
        Self::Bound(Bound::Sum(sum))
    }

    fn sum(self) -> Option<Sum> {
        match self {
            Self::Bound(Bound::Sum(sum)) => Some(sum),
            Self::Bounded { max, .. } => Some(Sum::bounded(max)),
            _ => None,
        }
    }

    fn as_local(&self) -> Option<u32> {
        match self {
            Self::Bound(Bound::Sum(sum)) => sum.as_local(),
            Self::Bounded {
                local: Some(loc), ..
            } => Some(*loc),
            _ => None,
        }
    }

    fn as_constant(&self) -> Option<u32> {
        match self {
            Self::Bound(Bound::Sum(sum)) => sum.as_constant(),
            _ => None,
        }
    }

    fn bounded_max(&self) -> Option<u32> {
        match self {
            Self::Bounded { max, .. } => Some(*max),
            Self::Bound(Bound::Sum(sum)) => sum.as_constant(),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Values {
    stack: Vec<Fact>,
    locals: BTreeMap<u32, Fact>,
    nonzero: BTreeSet<u32>,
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
                match self.locals.get(&local) {
                    Some(Fact::Bounded { max, .. }) => Fact::Bounded {
                        max: *max,
                        local: Some(local),
                    },
                    Some(f) => f.clone(),
                    None => Fact::from_sum(Sum::local(local)),
                }
            }
            0x21 | 0x22 => {
                let value = self.stack.pop()?;
                let local = index(insn)?;
                self.nonzero.remove(&local);
                let stored = match &value {
                    Fact::Bounded { max, .. } => Fact::Bounded {
                        max: *max,
                        local: None,
                    },
                    other => other.clone(),
                };
                self.locals.insert(local, stored);
                if insn.opcode == 0x22 {
                    let pushed = match value {
                        Fact::Bounded { max, .. } => Fact::Bounded {
                            max,
                            local: Some(local),
                        },
                        other => other,
                    };
                    self.stack.push(pushed);
                }
                return Some(());
            }
            0x41 => {
                let Immediate::I32(x) = insn.immediate else {
                    return None;
                };
                Fact::from_sum(Sum::constant(x as u32))
            }
            0x45 => {
                let val = self.stack.pop()?;
                val.as_local().map_or(Fact::Unknown, Fact::IsZero)
            }
            0x46 => {
                let right = self.stack.pop()?;
                let left = self.stack.pop()?;
                if left.as_constant() == Some(0) {
                    right.as_local().map_or(Fact::Unknown, Fact::IsZero)
                } else if right.as_constant() == Some(0) {
                    left.as_local().map_or(Fact::Unknown, Fact::IsZero)
                } else {
                    Fact::Unknown
                }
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
            0x67 | 0x69 => {
                self.stack.pop()?;
                Fact::Bounded {
                    max: 32,
                    local: None,
                }
            }
            0x68 => {
                let val = self.stack.pop()?;
                let max = match val {
                    Fact::Bounded {
                        max,
                        local: Some(loc),
                    } if max > 0 && self.nonzero.contains(&loc) => 31 - max.leading_zeros(),
                    _ => 32,
                };
                Fact::Bounded { max, local: None }
            }
            0x71 => {
                let right = self.stack.pop()?;
                let left = self.stack.pop()?;
                match (left.bounded_max(), right.bounded_max()) {
                    (Some(a), Some(b)) => Fact::Bounded {
                        max: a.min(b),
                        local: None,
                    },
                    (Some(a), None) | (None, Some(a)) => Fact::Bounded {
                        max: a,
                        local: None,
                    },
                    (None, None) => Fact::Unknown,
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
            0x4d | 0x4f => {
                let right = self.stack.pop()?;
                let left = self.stack.pop()?;
                match (left, right) {
                    (Fact::Bound(a), Fact::Bound(b)) if insn.opcode == 0x4d => {
                        Fact::Le(Less { left: a, right: b })
                    }
                    (Fact::Bound(a), Fact::Bound(b)) => Fact::Le(Less { left: b, right: a }),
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
            0xfd64 => {
                self.stack.pop()?;
                Fact::Bounded {
                    max: 65_535,
                    local: None,
                }
            }
            0xfd84 => {
                self.stack.pop()?;
                Fact::Bounded {
                    max: 255,
                    local: None,
                }
            }
            0xfda4 => {
                self.stack.pop()?;
                Fact::Bounded {
                    max: 15,
                    local: None,
                }
            }
            0xfdc4 => {
                self.stack.pop()?;
                Fact::Bounded {
                    max: 3,
                    local: None,
                }
            }
            0x2d => {
                self.stack.pop()?;
                Fact::Bounded {
                    max: 255,
                    local: None,
                }
            }
            0x2f => {
                self.stack.pop()?;
                Fact::Bounded {
                    max: 65_535,
                    local: None,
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

fn split_if_arms(region: &[Instruction]) -> (&[Instruction], Option<&[Instruction]>) {
    let mut depth = 0u32;
    for (i, insn) in region.iter().enumerate() {
        match insn.opcode {
            0x02..=0x04 => depth += 1,
            0x0b => depth = depth.saturating_sub(1),
            0x05 if depth == 0 => return (&region[..i], Some(&region[i + 1..])),
            _ => {}
        }
    }
    (region, None)
}

fn exits_loop(arm: &[Instruction]) -> bool {
    arm.split_last().is_some_and(|(last, prior)| {
        last.opcode == 0x0c
            && index(last).is_some_and(|d| d >= 2)
            && !prior
                .iter()
                .any(|insn| matches!(insn.opcode, 0x00 | 0x02..=0x13))
    })
}

fn is_straight_line_block(body: &[Instruction]) -> bool {
    !body
        .iter()
        .any(|insn| matches!(insn.opcode, 0x00 | 0x02..=0x13 | 0x1f | 0x40))
}

fn load_width(opcode: u16) -> Option<u64> {
    match opcode {
        0xfd00 => Some(16),
        0x2c | 0x2d | 0x30 | 0x31 => Some(1),
        0x2e | 0x2f | 0x32 | 0x33 => Some(2),
        0x28 | 0x2a | 0x34 | 0x35 => Some(4),
        0x29 | 0x2b => Some(8),
        _ => None,
    }
}

// A proof end covers at most limit + bias + the sum of all invariant locals
// in the group. Union is conservative because each component is unsigned.
#[derive(Default)]
struct End {
    bias: u64,
    locals: BTreeSet<u32>,
}

impl End {
    fn add(&mut self, value: &Sum, mem_off: u64, width: u64, headroom: u64) -> Option<()> {
        let end = value.max_bias()?.checked_add(mem_off)?.checked_add(width)?;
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
            expr.push_str(&format!(" + {}ULL", self.bias));
        }
        expr
    }
}

struct Read {
    memory: u32,
    opcode: u16,
    offset: u32,
}

enum HeadMode {
    Headroom {
        head: usize,
        cursor: u32,
        cutoff: u32,
        headroom: u32,
    },
    DirectLimit,
}

struct Plan {
    end: usize,
    mode: HeadMode,
    reads: BTreeMap<usize, Read>,
    /// `(memory, cutoff_local) -> End`
    span: BTreeMap<(u32, u32), End>,
    guards: BTreeMap<usize, usize>,
    /// `(len_local, cutoff_local) -> End`
    view: BTreeMap<(u32, u32), End>,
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

fn match_direct_limit_guard(
    condition: &Fact,
    then_arm: &[Instruction],
    else_arm: Option<&[Instruction]>,
) -> Option<(u32, u32)> {
    match condition {
        Fact::Less(Less {
            left: Bound::Sum(limit),
            right: Bound::Sum(start),
        }) if exits_loop(then_arm) && else_arm.is_none_or(|e| e.is_empty()) => {
            Some((start.as_local()?, limit.as_local()?))
        }
        Fact::Le(Less {
            left: Bound::Sum(start),
            right: Bound::Sum(limit),
        }) if then_arm.is_empty() && else_arm.is_some_and(exits_loop) => {
            Some((start.as_local()?, limit.as_local()?))
        }
        _ => None,
    }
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
    let mut writes: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for (pc, insn) in code[..end].iter().enumerate().skip(1) {
        match insn.opcode {
            // The re-emitter preserves all validated internal and exit
            // branches. Only this latch may reenter the cloned loop.
            0x02..=0x04 => depth += 1,
            0x0b => depth -= 1,
            0x0c | 0x0d if index(insn)? == depth && pc != latch => return None,
            0x21 | 0x22 => {
                writes.entry(index(insn)?).or_default().push(pc);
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
    let mut values = Values::default();
    let mut pc = 1;
    while pc < latch && code[pc].opcode != 0x04 {
        values.process(&code[pc])?;
        pc += 1;
    }
    let head = pc;
    if head >= latch || code[head].immediate != Immediate::Block(-64) {
        return None;
    }
    let head_cond = values.stack.pop()?;
    if !values.stack.is_empty() {
        return None;
    }
    let head_end = region_end(code, head)?;
    let (head_then, head_else) = split_if_arms(&code[head + 1..head_end]);

    // `active_cursors`: cursor_local -> (cutoff_local, headroom, guard_end_pc, first_write_pc)
    let mut active_cursors: BTreeMap<u32, (u32, u64, usize, usize)> = BTreeMap::new();
    let mode = if let Fact::Less(Less {
        left: Bound::Sum(ref limit),
        right: Bound::Sum(ref start),
    }) = head_cond
        && head_else.is_none_or(|e| e.is_empty())
        && exits_loop(head_then)
        && start.locals.len() == 1
        && start.extra_max == 0
        && (1..=0x7fff_ffff).contains(&start.bias)
    {
        let cutoff = limit.as_local()?;
        let cursor = start.locals[0];
        let headroom = start.bias;
        let cursor_writes = writes.get(&cursor)?;
        if !invariant(cutoff)
            || cursor_writes.len() != 1
            || cursor == cutoff
            || cursor_writes[0] <= head_end
        {
            return None;
        }
        active_cursors.insert(
            cursor,
            (cutoff, u64::from(headroom), head_end, cursor_writes[0]),
        );
        HeadMode::Headroom {
            head,
            cursor,
            cutoff,
            headroom,
        }
    } else if let Some((cursor, cutoff)) =
        match_direct_limit_guard(&head_cond, head_then, head_else)
    {
        if !invariant(cutoff)
            || locals.get(cursor as usize) != Some(&ValType::I32)
            || cursor == cutoff
        {
            return None;
        }
        let first_write = writes
            .get(&cursor)
            .and_then(|v| v.first().copied())
            .unwrap_or(usize::MAX);
        if first_write <= head_end {
            return None;
        }
        active_cursors.insert(cursor, (cutoff, 0, head_end, first_write));
        HeadMode::DirectLimit
    } else {
        return None;
    };

    let mut result = Plan {
        end,
        mode,
        reads: BTreeMap::new(),
        span: BTreeMap::new(),
        guards: BTreeMap::new(),
        view: BTreeMap::new(),
    };

    // Only the non-exiting arm reaches the body, so writes inside exiting arms
    // do not affect the body state.
    pc = head_end + 1;
    while pc < latch {
        let insn = &code[pc];
        match insn.opcode {
            0x02..=0x04 => {
                let blk_end = region_end(code, pc)?;
                // Pass through branch-free straight-line void blocks (e.g. inlined ctz helpers).
                if insn.opcode == 0x02
                    && insn.immediate == Immediate::Block(-64)
                    && is_straight_line_block(&code[pc + 1..blk_end])
                {
                    let saved_height = values.stack.len();
                    let mut ok = true;
                    for sub in &code[pc + 1..blk_end] {
                        if values.process(sub).is_none() {
                            ok = false;
                            break;
                        }
                    }
                    if ok && values.stack.len() == saved_height {
                        pc = blk_end + 1;
                        continue;
                    }
                    return None;
                }
                let mut skip_invalidate = false;
                if insn.opcode == 0x04 {
                    let condition = values.stack.pop()?;
                    let (then_arm, else_arm) = split_if_arms(&code[pc + 1..blk_end]);
                    let is_trap_guard = insn.immediate == Immediate::Block(-64)
                        && else_arm.is_none_or(|e| e.is_empty())
                        && then_arm.len() == 1
                        && then_arm[0].opcode == 0x00;
                    if is_trap_guard
                        && let Some((length, width, at)) = guarded_access(condition.clone())
                        && invariant(length)
                        && let Some((cutoff, headroom, extra)) =
                            resolve_cursor(&active_cursors, &at, pc, invariant)
                    {
                        result.view.entry((length, cutoff)).or_default().add(
                            &extra,
                            0,
                            u64::from(width),
                            headroom,
                        )?;
                        result.guards.insert(pc, blk_end);
                        skip_invalidate = true;
                    } else if insn.immediate == Immediate::Block(-64) {
                        if matches!(result.mode, HeadMode::DirectLimit)
                            && let Some((c2, cut2)) =
                                match_direct_limit_guard(&condition, then_arm, else_arm)
                            && invariant(cut2)
                            && locals.get(c2 as usize) == Some(&ValType::I32)
                            && c2 != cut2
                            && !active_cursors.contains_key(&c2)
                        {
                            let fw = writes
                                .get(&c2)
                                .and_then(|v| v.first().copied())
                                .unwrap_or(usize::MAX);
                            if fw > blk_end {
                                active_cursors.insert(c2, (cut2, 0, blk_end, fw));
                            }
                        }
                        if else_arm.is_none_or(|e| e.is_empty()) && exits_loop(then_arm) {
                            if let Fact::IsZero(loc) = condition {
                                values.nonzero.insert(loc);
                            }
                            skip_invalidate = true;
                        } else if then_arm.is_empty() && else_arm.is_some_and(exits_loop) {
                            skip_invalidate = true;
                        }
                    }
                }
                let (params, results) = block_type(module, &insn.immediate).ok()?;
                let rest = values.stack.len().checked_sub(params.len())?;
                values.stack.truncate(rest);
                values
                    .stack
                    .extend(std::iter::repeat_n(Fact::Unknown, results.len()));
                if !skip_invalidate {
                    for sub in &code[pc + 1..blk_end] {
                        if matches!(sub.opcode, 0x21 | 0x22) {
                            let loc = index(sub)?;
                            values.locals.insert(loc, Fact::Unknown);
                            values.nonzero.remove(&loc);
                        }
                    }
                }
                pc = blk_end;
            }
            op if load_width(op).is_some() => {
                let width = load_width(op).unwrap();
                let address = values.stack.pop()?.sum();
                let res_fact = match op {
                    0x2d => Fact::Bounded {
                        max: 255,
                        local: None,
                    },
                    0x2f => Fact::Bounded {
                        max: 65_535,
                        local: None,
                    },
                    _ => Fact::Unknown,
                };
                values.stack.push(res_fact);
                if let Immediate::MemArg { memory, offset, .. } = insn.immediate
                    && module
                        .host_ro_mems
                        .get(&memory)
                        .is_some_and(|&cap| cap <= 0x1_0000_0000)
                    && let Ok(off32) = u32::try_from(offset)
                    && let Some(address) = address
                    && let Some((cutoff, headroom, extra)) =
                        resolve_cursor(&active_cursors, &address, pc, invariant)
                {
                    result.span.entry((memory, cutoff)).or_default().add(
                        &extra,
                        u64::from(off32),
                        width,
                        headroom,
                    )?;
                    result.reads.insert(
                        pc,
                        Read {
                            memory,
                            opcode: op,
                            offset: off32,
                        },
                    );
                }
            }
            _ => values.process(insn)?,
        }
        pc += 1;
    }

    if result.reads.is_empty() || !values.stack.is_empty() {
        return None;
    }
    if let HeadMode::Headroom { cursor, .. } = result.mode {
        let update = values.locals.get(&cursor)?.clone().sum()?;
        if update.locals.as_slice() != [cursor]
            || update.extra_max != 0
            || !(1..=0x7fff_ffff).contains(&update.bias)
        {
            return None;
        }
    }
    Some(result)
}

fn resolve_cursor(
    active_cursors: &BTreeMap<u32, (u32, u64, usize, usize)>,
    address: &Sum,
    pc: usize,
    invariant: impl Fn(u32) -> bool,
) -> Option<(u32, u64, Sum)> {
    for (&cursor, &(cutoff, headroom, guard_end, first_write)) in active_cursors {
        if pc > guard_end
            && pc < first_write
            && let Some(extra) = address.clone().without_cursor(cursor)
            && extra.locals.iter().copied().all(&invariant)
        {
            return Some((cutoff, headroom, extra));
        }
    }
    None
}

fn emit_unchecked_ro_load(emitter: &mut CEmitter, read: &Read) -> Res<()> {
    let (addr_expr, _) = emitter.pop()?;
    let ptr = if read.offset == 0 {
        format!(
            "wt_ro_ptr_{} + (uint64_t)(uint32_t)({addr_expr})",
            read.memory
        )
    } else {
        format!(
            "wt_ro_ptr_{} + ((uint64_t)(uint32_t)({addr_expr}) + {}ULL)",
            read.memory, read.offset
        )
    };
    if read.opcode == 0xfd00 {
        let tmp = emitter.declare("wt_span_v128", "wt_v128");
        emitter.line(&format!("memcpy(&{tmp}, {ptr}, 16);"));
        return emitter.push(ValType::V128, &tmp);
    }
    let (bytes, raw_ty, raw_var, res_ty, conv): (usize, &str, &str, ValType, &str) =
        match read.opcode {
            0x28 => (4, "uint32_t", "tm32", ValType::I32, "(int32_t)({})"),
            0x29 => (8, "uint64_t", "tm64", ValType::I64, "(int64_t)({})"),
            0x2a => (4, "uint32_t", "tm32", ValType::F32, "wt_f32_bits({})"),
            0x2b => (8, "uint64_t", "tm64", ValType::F64, "wt_f64_bits({})"),
            0x2c => (1, "uint8_t", "tm8", ValType::I32, "(int32_t)(int8_t)({})"),
            0x2d => (1, "uint8_t", "tm8", ValType::I32, "(int32_t)({})"),
            0x2e => (
                2,
                "uint16_t",
                "tm16",
                ValType::I32,
                "(int32_t)(int16_t)({})",
            ),
            0x2f => (2, "uint16_t", "tm16", ValType::I32, "(int32_t)({})"),
            0x30 => (1, "uint8_t", "tm8", ValType::I64, "(int64_t)(int8_t)({})"),
            0x31 => (1, "uint8_t", "tm8", ValType::I64, "(int64_t)({})"),
            0x32 => (
                2,
                "uint16_t",
                "tm16",
                ValType::I64,
                "(int64_t)(int16_t)({})",
            ),
            0x33 => (2, "uint16_t", "tm16", ValType::I64, "(int64_t)({})"),
            0x34 => (
                4,
                "uint32_t",
                "tm32",
                ValType::I64,
                "(int64_t)(int32_t)({})",
            ),
            0x35 => (4, "uint32_t", "tm32", ValType::I64, "(int64_t)({})"),
            op => return Err(format!("unexpected host_range load {op:#x}")),
        };
    emitter.declare(raw_var, raw_ty);
    emitter.line(&format!("memcpy(&{raw_var}, {ptr}, {bytes});"));
    emitter.push(res_ty, &conv.replace("{}", raw_var))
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
    emitter.materialize(|_| true, None)?;

    // Build the entry proof condition.
    // - `Headroom`: both entry indices are < 2^31, index + headroom <= cutoff,
    //   and the positive constant stride is < 2^31 so the head never wraps.
    // - `DirectLimit`: the loop head checks `(uint32_t)cursor <= (uint32_t)cutoff`
    //   directly on every iteration (never wraps regardless of step); each checked
    //   span end <= wt_ro_len_m <= 2^32 guarantees no u32 address sum wraps and
    //   every eliminated read is in bounds.
    let mut clauses: Vec<String> = Vec::new();
    if let HeadMode::Headroom {
        cursor,
        cutoff,
        headroom,
        ..
    } = plan.mode
    {
        clauses.push(format!(
            "((uint32_t)l{cursor} | (uint32_t)l{cutoff}) <= 0x7fffffffu && (uint32_t)l{cutoff} >= {headroom}u"
        ));
    }
    for (&(len, cutoff), end) in &plan.view {
        clauses.push(format!("{} <= (uint32_t)l{len}", end.expr(cutoff)));
    }
    for (&(memory, cutoff), end) in &plan.span {
        clauses.push(format!("{} <= wt_ro_len_{memory}", end.expr(cutoff)));
    }
    let condition = clauses.join(" && ");

    emitter.line("#ifndef WT_SPECTRE_MITIGATIONS");
    emitter.line(&format!("if (WT_LIKELY({condition})) {{"));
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
        if let HeadMode::Headroom {
            head,
            cursor,
            cutoff,
            headroom,
        } = plan.mode
            && offset == head
        {
            emitter.pop()?;
            emitter.push(
                ValType::I32,
                &format!("((uint32_t)l{cursor} > (uint32_t)l{cutoff} - {headroom}u)"),
            )?;
        }
        if let Some(read) = plan.reads.get(&offset) {
            emit_unchecked_ro_load(emitter, read)?;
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
