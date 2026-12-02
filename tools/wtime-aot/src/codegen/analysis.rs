//! Structured control flow, call graphs, and global preservation analysis.

use super::Kind;
use super::arith::numeric;
use std::collections::BTreeMap;
use wtime_types::FuncType;
use wtime_validate::{Immediate, Instruction};

/// Compact dynamic bitset for per-function global read/write sets.
#[derive(Clone, Default)]
pub(crate) struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    pub(crate) fn new(bits: usize) -> BitSet {
        BitSet {
            words: vec![0; bits.div_ceil(64)],
        }
    }
    pub(crate) fn insert(&mut self, bit: u32) {
        let idx = (bit as usize) / 64;
        if idx >= self.words.len() {
            self.words.resize(idx + 1, 0);
        }
        self.words[idx] |= 1u64 << (bit % 64);
    }
    pub(crate) fn contains(&self, bit: u32) -> bool {
        self.words
            .get((bit as usize) / 64)
            .is_some_and(|w| (w & (1u64 << (bit % 64))) != 0)
    }
    pub(crate) fn remove(&mut self, bit: u32) {
        if let Some(w) = self.words.get_mut((bit as usize) / 64) {
            *w &= !(1u64 << (bit % 64));
        }
    }
    pub(crate) fn set(&mut self, bit: u32, value: bool) {
        if value {
            self.insert(bit);
        } else {
            self.remove(bit);
        }
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.words.iter().all(|&w| w == 0)
    }
    pub(crate) fn union_with(&mut self, other: &BitSet) -> bool {
        if self.words.len() < other.words.len() {
            self.words.resize(other.words.len(), 0);
        }
        let mut changed = false;
        for (a, &b) in self.words.iter_mut().zip(&other.words) {
            let next = *a | b;
            if next != *a {
                *a = next;
                changed = true;
            }
        }
        changed
    }
    pub(crate) fn intersect_with(&mut self, other: &BitSet) {
        for (a, &b) in self.words.iter_mut().zip(&other.words) {
            *a &= b;
        }
        if self.words.len() > other.words.len() {
            for a in &mut self.words[other.words.len()..] {
                *a = 0;
            }
        }
    }
}

/// Visits live instructions of a function body, skipping dead code after
/// unconditional branches identically to `Function::instruction`.
pub(crate) fn visit_live(code: &[Instruction], noreturn: &[bool], mut f: impl FnMut(&Instruction)) {
    let mut unreachable_stack = vec![false];
    let mut dead = 0usize;
    for i in code {
        let op = i.opcode;
        if *unreachable_stack.last().unwrap_or(&false) {
            match op {
                0x02..=0x04 => {
                    dead += 1;
                    continue;
                }
                0x05 if dead > 0 => continue,
                0x0b if dead > 0 => {
                    dead -= 1;
                    continue;
                }
                0x05 | 0x0b => {}
                _ => continue,
            }
        }
        f(i);
        match op {
            0x02..=0x04 => unreachable_stack.push(false),
            0x05 => {
                if let Some(u) = unreachable_stack.last_mut() {
                    *u = false;
                }
                dead = 0;
            }
            0x0b => {
                unreachable_stack.pop();
                if unreachable_stack.is_empty() {
                    break;
                }
            }
            0x00 | 0x0c | 0x0e | 0x0f => {
                if let Some(u) = unreachable_stack.last_mut() {
                    *u = true;
                }
            }
            0x10 => {
                if let Immediate::Index(idx) = i.immediate
                    && noreturn.get(idx as usize).copied().unwrap_or(false)
                    && let Some(u) = unreachable_stack.last_mut()
                {
                    *u = true;
                }
            }
            _ => {}
        }
    }
}

/// Sound structured-control-flow proof that every reachable `global.set g` in
/// `code` writes a value equal to `g`'s own value (assuming `g` starts equal to
/// its constant initializer and no callee ever modifies it). If every defined
/// function passes, `g` is provably constant across the entire module.
pub(super) fn function_writes_only_same_global(
    code: &[Instruction],
    n_locals: usize,
    types: &[FuncType],
    module_types: &[FuncType],
    noreturn: &[bool],
    g: u32,
) -> bool {
    let mut writes_g = false;
    visit_live(code, noreturn, |i| {
        if i.opcode == 0x24 && matches!(i.immediate, Immediate::Index(x) if x == g) {
            writes_g = true;
        }
    });
    if !writes_g {
        return true;
    }

    let mut loop_mod_locals: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
    {
        let mut open_loops: Vec<(usize, usize)> = Vec::new();
        let mut depth = 0usize;
        for (pc, i) in code.iter().enumerate() {
            match i.opcode {
                0x02 | 0x04 => depth += 1,
                0x03 => {
                    depth += 1;
                    open_loops.push((pc, depth));
                }
                0x0b => {
                    if open_loops.last().is_some_and(|&(_, d)| d == depth) {
                        open_loops.pop();
                    }
                    depth = depth.saturating_sub(1);
                }
                0x21 | 0x22 => {
                    if let Immediate::Index(x) = i.immediate {
                        for &(lpc, _) in &open_loops {
                            let v = loop_mod_locals.entry(lpc).or_default();
                            if !v.contains(&x) {
                                v.push(x);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    struct CFrame {
        kind: Kind,
        height: usize,
        results: usize,
        unreachable: bool,
        end_reached: bool,
        end_locals: Vec<bool>,
        if_locals: Vec<bool>,
        has_else: bool,
    }

    let merge = |frame: &mut CFrame, locals: &[bool]| {
        if !frame.end_reached {
            frame.end_reached = true;
            frame.end_locals = locals.to_vec();
        } else {
            for (a, &b) in frame.end_locals.iter_mut().zip(locals) {
                *a &= b;
            }
        }
    };

    let mut locals = vec![false; n_locals];
    let mut stack: Vec<bool> = Vec::new();
    let mut dead = 0usize;
    let mut frames = vec![CFrame {
        kind: Kind::Function,
        height: 0,
        results: 0,
        unreachable: false,
        end_reached: false,
        end_locals: Vec::new(),
        if_locals: Vec::new(),
        has_else: false,
    }];

    for (pc, i) in code.iter().enumerate() {
        let op = i.opcode;
        if frames.last().is_some_and(|f| f.unreachable) {
            match op {
                0x02..=0x04 => {
                    dead += 1;
                    continue;
                }
                0x05 if dead > 0 => continue,
                0x0b if dead > 0 => {
                    dead -= 1;
                    continue;
                }
                0x05 | 0x0b => {}
                _ => continue,
            }
        }
        let block_results = |imm: &Immediate| -> Option<usize> {
            match imm {
                Immediate::Block(-64) => Some(0),
                Immediate::Block(-5..=-1 | -16 | -17) | Immediate::BlockType(_) => Some(1),
                Immediate::Block(n) if *n >= 0 => {
                    let ft = module_types.get(*n as usize)?;
                    if ft.params.is_empty() {
                        Some(ft.results.len())
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        match op {
            0x00 => frames.last_mut().unwrap().unreachable = true,
            0x01 => {}
            0x02 | 0x03 => {
                let Some(results) = block_results(&i.immediate) else {
                    return false;
                };
                if op == 0x03
                    && let Some(mods) = loop_mod_locals.get(&pc)
                {
                    for &x in mods {
                        if let Some(slot) = locals.get_mut(x as usize) {
                            *slot = false;
                        }
                    }
                }
                frames.push(CFrame {
                    kind: if op == 0x03 { Kind::Loop } else { Kind::Block },
                    height: stack.len(),
                    results,
                    unreachable: false,
                    end_reached: false,
                    end_locals: Vec::new(),
                    if_locals: Vec::new(),
                    has_else: false,
                });
            }
            0x04 => {
                let Some(results) = block_results(&i.immediate) else {
                    return false;
                };
                if stack.pop().is_none() {
                    return false;
                }
                frames.push(CFrame {
                    kind: Kind::If,
                    height: stack.len(),
                    results,
                    unreachable: false,
                    end_reached: false,
                    end_locals: Vec::new(),
                    if_locals: locals.clone(),
                    has_else: false,
                });
            }
            0x05 => {
                let Some(frame) = frames.last_mut() else {
                    return false;
                };
                if !frame.unreachable {
                    merge(frame, &locals);
                }
                frame.has_else = true;
                frame.unreachable = false;
                locals.clone_from(&frame.if_locals);
                stack.truncate(frame.height);
                dead = 0;
            }
            0x0b => {
                let Some(mut frame) = frames.pop() else {
                    return false;
                };
                if frame.kind == Kind::Function {
                    return true;
                }
                if !frame.unreachable {
                    merge(&mut frame, &locals);
                }
                if frame.kind == Kind::If && !frame.has_else {
                    let if_locals = std::mem::take(&mut frame.if_locals);
                    merge(&mut frame, &if_locals);
                }
                stack.truncate(frame.height);
                if frame.end_reached {
                    locals = frame.end_locals;
                    stack.resize(stack.len() + frame.results, false);
                } else if let Some(parent) = frames.last_mut() {
                    parent.unreachable = true;
                }
            }
            0x0c => {
                let Immediate::Index(d) = i.immediate else {
                    return false;
                };
                let Some(at) = frames.len().checked_sub(d as usize + 1) else {
                    return false;
                };
                if matches!(frames[at].kind, Kind::Block | Kind::If) {
                    merge(&mut frames[at], &locals);
                }
                frames.last_mut().unwrap().unreachable = true;
            }
            0x0d => {
                let Immediate::Index(d) = i.immediate else {
                    return false;
                };
                if stack.pop().is_none() {
                    return false;
                }
                let Some(at) = frames.len().checked_sub(d as usize + 1) else {
                    return false;
                };
                if matches!(frames[at].kind, Kind::Block | Kind::If) {
                    merge(&mut frames[at], &locals);
                }
            }
            0x0e => {
                let Immediate::BrTable(ref targets, default) = i.immediate else {
                    return false;
                };
                if stack.pop().is_none() {
                    return false;
                }
                for &d in targets.iter().chain(std::iter::once(&default)) {
                    let Some(at) = frames.len().checked_sub(d as usize + 1) else {
                        return false;
                    };
                    if matches!(frames[at].kind, Kind::Block | Kind::If) {
                        merge(&mut frames[at], &locals);
                    }
                }
                frames.last_mut().unwrap().unreachable = true;
            }
            0x0f => frames.last_mut().unwrap().unreachable = true,
            0x10 => {
                let Immediate::Index(f) = i.immediate else {
                    return false;
                };
                let Some(ty) = types.get(f as usize) else {
                    return false;
                };
                if stack.len() < ty.params.len() {
                    return false;
                }
                stack.truncate(stack.len() - ty.params.len());
                if noreturn.get(f as usize).copied().unwrap_or(false) {
                    frames.last_mut().unwrap().unreachable = true;
                } else {
                    stack.resize(stack.len() + ty.results.len(), false);
                }
            }
            0x11 => {
                let Immediate::Pair(ti, _) = i.immediate else {
                    return false;
                };
                let Some(ty) = module_types.get(ti as usize) else {
                    return false;
                };
                if stack.len() < ty.params.len() + 1 {
                    return false;
                }
                stack.truncate(stack.len() - (ty.params.len() + 1));
                stack.resize(stack.len() + ty.results.len(), false);
            }
            0x1a => {
                if stack.pop().is_none() {
                    return false;
                }
            }
            0x1b | 0x1c => {
                if stack.len() < 3 {
                    return false;
                }
                let _c = stack.pop().unwrap();
                let b = stack.pop().unwrap();
                let a = stack.pop().unwrap();
                stack.push(a && b);
            }
            0x20 => {
                let Immediate::Index(x) = i.immediate else {
                    return false;
                };
                let Some(&v) = locals.get(x as usize) else {
                    return false;
                };
                stack.push(v);
            }
            0x21 => {
                let Immediate::Index(x) = i.immediate else {
                    return false;
                };
                let Some(v) = stack.pop() else { return false };
                let Some(slot) = locals.get_mut(x as usize) else {
                    return false;
                };
                *slot = v;
            }
            0x22 => {
                let Immediate::Index(x) = i.immediate else {
                    return false;
                };
                let Some(&v) = stack.last() else { return false };
                let Some(slot) = locals.get_mut(x as usize) else {
                    return false;
                };
                *slot = v;
            }
            0x23 => {
                let Immediate::Index(x) = i.immediate else {
                    return false;
                };
                stack.push(x == g);
            }
            0x24 => {
                let Immediate::Index(x) = i.immediate else {
                    return false;
                };
                let Some(v) = stack.pop() else { return false };
                if x == g && !v {
                    return false;
                }
            }
            0x25 => {
                if stack.pop().is_none() {
                    return false;
                }
                stack.push(false);
            }
            0x26 => {
                if stack.len() < 2 {
                    return false;
                }
                stack.truncate(stack.len() - 2);
            }
            0xd0 => stack.push(false),
            0xd1 => {
                if stack.pop().is_none() {
                    return false;
                }
                stack.push(false);
            }
            0x28..=0x35 | 0xfd00 => {
                if stack.pop().is_none() {
                    return false;
                }
                stack.push(false);
            }
            0x36..=0x3e | 0xfd0b => {
                if stack.len() < 2 {
                    return false;
                }
                stack.truncate(stack.len() - 2);
            }
            0x3f => stack.push(false),
            0x40 => {
                if stack.pop().is_none() {
                    return false;
                }
                stack.push(false);
            }
            0x41..=0x44 | 0xfd0c => stack.push(false),
            0xfc0a | 0xfc0b => {
                if stack.len() < 3 {
                    return false;
                }
                stack.truncate(stack.len() - 3);
            }
            0xfd0f..=0xfd12 | 0xfd1d => {
                if stack.pop().is_none() {
                    return false;
                }
                stack.push(false);
            }
            0xfd1e => {
                if stack.len() < 2 {
                    return false;
                }
                stack.truncate(stack.len() - 2);
                stack.push(false);
            }
            _ => match numeric(op) {
                Some((arity, _, _)) => {
                    if stack.len() < arity {
                        return false;
                    }
                    stack.truncate(stack.len() - arity);
                    stack.push(false);
                }
                None => return false,
            },
        }
    }
    true
}

/// Precomputes for each `loop` instruction pc which locals are written inside
/// its body (invalidated on loop entry).
pub(super) fn compute_loop_mod_locals(code: &[Instruction]) -> BTreeMap<usize, Vec<u32>> {
    let mut loop_mod_locals: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
    let mut open_loops: Vec<(usize, usize)> = Vec::new();
    let mut depth = 0usize;
    for (pc, i) in code.iter().enumerate() {
        match i.opcode {
            0x02 | 0x04 => depth += 1,
            0x03 => {
                depth += 1;
                open_loops.push((pc, depth));
            }
            0x0b => {
                if open_loops.last().is_some_and(|&(_, d)| d == depth) {
                    open_loops.pop();
                }
                depth = depth.saturating_sub(1);
            }
            0x21 | 0x22 => {
                if let Immediate::Index(x) = i.immediate {
                    for &(lpc, _) in &open_loops {
                        let v = loop_mod_locals.entry(lpc).or_default();
                        if !v.contains(&x) {
                            v.push(x);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    loop_mod_locals
}

/// Computes a sound superset of all callees (direct and `call_indirect` targets)
/// that may execute on a path reaching a normal exit of `code`. Uses `BitSet`
/// so large functions with thousands of `if` blocks finish in microseconds.
pub(super) fn compute_normal_exit_callees(
    code: &[Instruction],
    n_funcs: usize,
    ci_index: &BTreeMap<(u32, u32), usize>,
    ci_targets: &[Vec<(u32, usize)>],
    noreturn: &[bool],
) -> Vec<usize> {
    // Track per-loop calls so backedges are handled soundly in a single pass.
    let mut loop_calls: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
    {
        let mut open_loops: Vec<(usize, usize)> = Vec::new();
        let mut depth = 0usize;
        let mut unreachable_stack = vec![false];
        let mut dead = 0usize;
        for (pc, i) in code.iter().enumerate() {
            let op = i.opcode;
            if *unreachable_stack.last().unwrap_or(&false) {
                match op {
                    0x02..=0x04 => {
                        dead += 1;
                        continue;
                    }
                    0x05 if dead > 0 => continue,
                    0x0b if dead > 0 => {
                        dead -= 1;
                        continue;
                    }
                    0x05 | 0x0b => {}
                    _ => continue,
                }
            }
            match op {
                0x02 | 0x04 => {
                    depth += 1;
                    unreachable_stack.push(false);
                }
                0x03 => {
                    depth += 1;
                    open_loops.push((pc, depth));
                    unreachable_stack.push(false);
                }
                0x05 => {
                    if let Some(u) = unreachable_stack.last_mut() {
                        *u = false;
                    }
                    dead = 0;
                }
                0x0b => {
                    if open_loops.last().is_some_and(|&(_, d)| d == depth) {
                        open_loops.pop();
                    }
                    depth = depth.saturating_sub(1);
                    unreachable_stack.pop();
                    if unreachable_stack.is_empty() {
                        break;
                    }
                }
                0x00 | 0x0c | 0x0e | 0x0f => {
                    if let Some(u) = unreachable_stack.last_mut() {
                        *u = true;
                    }
                }
                0x10 => {
                    if let Immediate::Index(f) = i.immediate {
                        if noreturn.get(f as usize).copied().unwrap_or(false) {
                            if let Some(u) = unreachable_stack.last_mut() {
                                *u = true;
                            }
                        } else {
                            for &(lpc, _) in &open_loops {
                                loop_calls.entry(lpc).or_default().push(f);
                            }
                        }
                    }
                }
                0x11 => {
                    if let Immediate::Pair(ti, tbl) = i.immediate
                        && let Some(&ci_id) = ci_index.get(&(tbl, ti))
                    {
                        for &(_, f) in &ci_targets[ci_id] {
                            if !noreturn.get(f).copied().unwrap_or(false) {
                                for &(lpc, _) in &open_loops {
                                    loop_calls.entry(lpc).or_default().push(f as u32);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    struct EFrame {
        kind: Kind,
        unreachable: bool,
        end_reached: bool,
        end_calls: BitSet,
        if_calls: BitSet,
        has_else: bool,
    }
    let merge = |f: &mut EFrame, calls: &BitSet| {
        if !f.end_reached {
            f.end_reached = true;
            f.end_calls = calls.clone();
        } else {
            f.end_calls.union_with(calls);
        }
    };

    let mut cur = BitSet::new(n_funcs);
    let mut exit_calls = BitSet::new(n_funcs);
    let mut dead = 0usize;
    let mut frames = vec![EFrame {
        kind: Kind::Function,
        unreachable: false,
        end_reached: false,
        end_calls: BitSet::default(),
        if_calls: BitSet::default(),
        has_else: false,
    }];

    for (pc, i) in code.iter().enumerate() {
        let op = i.opcode;
        if frames.last().is_some_and(|f| f.unreachable) {
            match op {
                0x02..=0x04 => {
                    dead += 1;
                    continue;
                }
                0x05 if dead > 0 => continue,
                0x0b if dead > 0 => {
                    dead -= 1;
                    continue;
                }
                0x05 | 0x0b => {}
                _ => continue,
            }
        }
        match op {
            0x00 => frames.last_mut().unwrap().unreachable = true,
            0x02 => frames.push(EFrame {
                kind: Kind::Block,
                unreachable: false,
                end_reached: false,
                end_calls: BitSet::default(),
                if_calls: BitSet::default(),
                has_else: false,
            }),
            0x03 => {
                if let Some(lc) = loop_calls.get(&pc) {
                    for &c in lc {
                        cur.insert(c);
                    }
                }
                frames.push(EFrame {
                    kind: Kind::Loop,
                    unreachable: false,
                    end_reached: false,
                    end_calls: BitSet::default(),
                    if_calls: BitSet::default(),
                    has_else: false,
                });
            }
            0x04 => frames.push(EFrame {
                kind: Kind::If,
                unreachable: false,
                end_reached: false,
                end_calls: BitSet::default(),
                if_calls: cur.clone(),
                has_else: false,
            }),
            0x05 => {
                let Some(f) = frames.last_mut() else { break };
                if !f.unreachable {
                    merge(f, &cur);
                }
                f.has_else = true;
                f.unreachable = false;
                cur.clone_from(&f.if_calls);
                dead = 0;
            }
            0x0b => {
                let Some(mut f) = frames.pop() else { break };
                if f.kind == Kind::Function {
                    if !f.unreachable {
                        exit_calls.union_with(&cur);
                    }
                    break;
                }
                if !f.unreachable {
                    merge(&mut f, &cur);
                }
                if f.kind == Kind::If && !f.has_else {
                    let ic = std::mem::take(&mut f.if_calls);
                    merge(&mut f, &ic);
                }
                if f.end_reached {
                    cur = f.end_calls;
                } else if let Some(parent) = frames.last_mut() {
                    parent.unreachable = true;
                }
            }
            0x0c => {
                if let Immediate::Index(d) = i.immediate
                    && let Some(at) = frames.len().checked_sub(d as usize + 1)
                {
                    match frames[at].kind {
                        Kind::Function => {
                            exit_calls.union_with(&cur);
                        }
                        Kind::Block | Kind::If => merge(&mut frames[at], &cur),
                        Kind::Loop => {}
                    }
                }
                frames.last_mut().unwrap().unreachable = true;
            }
            0x0d => {
                if let Immediate::Index(d) = i.immediate
                    && let Some(at) = frames.len().checked_sub(d as usize + 1)
                {
                    match frames[at].kind {
                        Kind::Function => {
                            exit_calls.union_with(&cur);
                        }
                        Kind::Block | Kind::If => merge(&mut frames[at], &cur),
                        Kind::Loop => {}
                    }
                }
            }
            0x0e => {
                if let Immediate::BrTable(ref targets, default) = i.immediate {
                    for &d in targets.iter().chain(std::iter::once(&default)) {
                        if let Some(at) = frames.len().checked_sub(d as usize + 1) {
                            match frames[at].kind {
                                Kind::Function => {
                                    exit_calls.union_with(&cur);
                                }
                                Kind::Block | Kind::If => merge(&mut frames[at], &cur),
                                Kind::Loop => {}
                            }
                        }
                    }
                }
                frames.last_mut().unwrap().unreachable = true;
            }
            0x0f => {
                exit_calls.union_with(&cur);
                frames.last_mut().unwrap().unreachable = true;
            }
            0x10 => {
                if let Immediate::Index(f) = i.immediate {
                    if noreturn.get(f as usize).copied().unwrap_or(false) {
                        frames.last_mut().unwrap().unreachable = true;
                    } else {
                        cur.insert(f);
                    }
                }
            }
            0x11 => {
                if let Immediate::Pair(ti, tbl) = i.immediate
                    && let Some(&ci_id) = ci_index.get(&(tbl, ti))
                {
                    for &(_, f) in &ci_targets[ci_id] {
                        if !noreturn.get(f).copied().unwrap_or(false) {
                            cur.insert(f as u32);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for (wi, &word) in exit_calls.words.iter().enumerate() {
        let mut w = word;
        while w != 0 {
            let tz = w.trailing_zeros() as usize;
            out.push(wi * 64 + tz);
            w &= w - 1;
        }
    }
    out
}

/// Sound structured-control-flow proof that function `code` preserves global `g`
/// on every reachable normal exit, given which callees preserve `g`. Uses a
/// monotonic fixed point for loop-header invariance of `g == entry_g`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn function_preserves_global(
    code: &[Instruction],
    n_locals: usize,
    types: &[FuncType],
    module_types: &[FuncType],
    ci_index: &BTreeMap<(u32, u32), usize>,
    ci_targets: &[Vec<(u32, usize)>],
    noreturn: &[bool],
    callee_preserves: &[bool],
    g: u32,
) -> bool {
    let loop_mod_locals = compute_loop_mod_locals(code);
    function_preserves_global_with_loops(
        code,
        n_locals,
        types,
        module_types,
        ci_index,
        ci_targets,
        noreturn,
        callee_preserves,
        &loop_mod_locals,
        g,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn function_preserves_global_with_loops(
    code: &[Instruction],
    n_locals: usize,
    types: &[FuncType],
    module_types: &[FuncType],
    ci_index: &BTreeMap<(u32, u32), usize>,
    ci_targets: &[Vec<(u32, usize)>],
    noreturn: &[bool],
    callee_preserves: &[bool],
    loop_mod_locals: &BTreeMap<usize, Vec<u32>>,
    g: u32,
) -> bool {
    let mut touches_g = false;
    visit_live(code, noreturn, |i| match (i.opcode, &i.immediate) {
        (0x24, Immediate::Index(x)) if *x == g => touches_g = true,
        (0x10, Immediate::Index(f))
            if !noreturn.get(*f as usize).copied().unwrap_or(false)
                && !callee_preserves.get(*f as usize).copied().unwrap_or(false) =>
        {
            touches_g = true;
        }
        (0x11, Immediate::Pair(ti, tbl)) => {
            let Some(&ci_id) = ci_index.get(&(*tbl, *ti)) else {
                touches_g = true;
                return;
            };
            if ci_targets[ci_id].iter().any(|&(_, f)| {
                !noreturn.get(f).copied().unwrap_or(false)
                    && !callee_preserves.get(f).copied().unwrap_or(false)
            }) {
                touches_g = true;
            }
        }
        _ => {}
    });
    if !touches_g {
        return true;
    }

    struct PFrame {
        kind: Kind,
        pc: usize,
        header_g: bool,
        height: usize,
        results: usize,
        unreachable: bool,
        end_reached: bool,
        end_g: bool,
        end_locals: BitSet,
        if_g: bool,
        if_locals: BitSet,
        has_else: bool,
    }

    let merge = |frame: &mut PFrame, g_entry: bool, locals: &BitSet| {
        if !frame.end_reached {
            frame.end_reached = true;
            frame.end_g = g_entry;
            frame.end_locals = locals.clone();
        } else {
            frame.end_g &= g_entry;
            frame.end_locals.intersect_with(locals);
        }
    };

    // Monotonic set of loop pcs whose backedges did NOT preserve `g == entry_g`.
    let mut loop_not_invariant = vec![false; code.len()];
    loop {
        let mut retry = false;
        let mut g_entry = true;
        let mut locals = BitSet::new(n_locals);
        let mut stack: Vec<bool> = Vec::new();
        let mut dead = 0usize;
        let mut frames = vec![PFrame {
            kind: Kind::Function,
            pc: 0,
            header_g: true,
            height: 0,
            results: 0,
            unreachable: false,
            end_reached: false,
            end_g: true,
            end_locals: BitSet::default(),
            if_g: false,
            if_locals: BitSet::default(),
            has_else: false,
        }];

        for (pc, i) in code.iter().enumerate() {
            let op = i.opcode;
            if frames.last().is_some_and(|f| f.unreachable) {
                match op {
                    0x02..=0x04 => {
                        dead += 1;
                        continue;
                    }
                    0x05 if dead > 0 => continue,
                    0x0b if dead > 0 => {
                        dead -= 1;
                        continue;
                    }
                    0x05 | 0x0b => {}
                    _ => continue,
                }
            }
            let block_results = |imm: &Immediate| -> Option<usize> {
                match imm {
                    Immediate::Block(-64) => Some(0),
                    Immediate::Block(-5..=-1 | -16 | -17) | Immediate::BlockType(_) => Some(1),
                    Immediate::Block(n) if *n >= 0 => {
                        let ft = module_types.get(*n as usize)?;
                        if ft.params.is_empty() {
                            Some(ft.results.len())
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            };
            match op {
                0x00 => frames.last_mut().unwrap().unreachable = true,
                0x01 => {}
                0x02 | 0x03 => {
                    let Some(results) = block_results(&i.immediate) else {
                        return false;
                    };
                    if op == 0x03 {
                        if loop_not_invariant[pc] {
                            g_entry = false;
                        }
                        if let Some(mods) = loop_mod_locals.get(&pc) {
                            for &x in mods {
                                locals.remove(x);
                            }
                        }
                    }
                    frames.push(PFrame {
                        kind: if op == 0x03 { Kind::Loop } else { Kind::Block },
                        pc,
                        header_g: g_entry,
                        height: stack.len(),
                        results,
                        unreachable: false,
                        end_reached: false,
                        end_g: true,
                        end_locals: BitSet::default(),
                        if_g: false,
                        if_locals: BitSet::default(),
                        has_else: false,
                    });
                }
                0x04 => {
                    let Some(results) = block_results(&i.immediate) else {
                        return false;
                    };
                    if stack.pop().is_none() {
                        return false;
                    }
                    frames.push(PFrame {
                        kind: Kind::If,
                        pc,
                        header_g: false,
                        height: stack.len(),
                        results,
                        unreachable: false,
                        end_reached: false,
                        end_g: true,
                        end_locals: BitSet::default(),
                        if_g: g_entry,
                        if_locals: locals.clone(),
                        has_else: false,
                    });
                }
                0x05 => {
                    let Some(frame) = frames.last_mut() else {
                        return false;
                    };
                    if !frame.unreachable {
                        merge(frame, g_entry, &locals);
                    }
                    frame.has_else = true;
                    frame.unreachable = false;
                    g_entry = frame.if_g;
                    locals.clone_from(&frame.if_locals);
                    stack.truncate(frame.height);
                    dead = 0;
                }
                0x0b => {
                    let Some(mut frame) = frames.pop() else {
                        return false;
                    };
                    if frame.kind == Kind::Function {
                        if !frame.unreachable && !g_entry {
                            return false;
                        }
                        break;
                    }
                    if !frame.unreachable {
                        merge(&mut frame, g_entry, &locals);
                    }
                    if frame.kind == Kind::If && !frame.has_else {
                        let if_g = frame.if_g;
                        let if_locals = std::mem::take(&mut frame.if_locals);
                        merge(&mut frame, if_g, &if_locals);
                    }
                    stack.truncate(frame.height);
                    if frame.end_reached {
                        g_entry = frame.end_g;
                        locals = frame.end_locals;
                        stack.resize(stack.len() + frame.results, false);
                    } else if let Some(parent) = frames.last_mut() {
                        parent.unreachable = true;
                    }
                }
                0x0c => {
                    let Immediate::Index(d) = i.immediate else {
                        return false;
                    };
                    let Some(at) = frames.len().checked_sub(d as usize + 1) else {
                        return false;
                    };
                    match frames[at].kind {
                        Kind::Function => {
                            if !g_entry {
                                return false;
                            }
                        }
                        Kind::Block | Kind::If => merge(&mut frames[at], g_entry, &locals),
                        Kind::Loop => {
                            if frames[at].header_g && !g_entry && !loop_not_invariant[frames[at].pc]
                            {
                                loop_not_invariant[frames[at].pc] = true;
                                retry = true;
                            }
                        }
                    }
                    frames.last_mut().unwrap().unreachable = true;
                }
                0x0d => {
                    let Immediate::Index(d) = i.immediate else {
                        return false;
                    };
                    if stack.pop().is_none() {
                        return false;
                    }
                    let Some(at) = frames.len().checked_sub(d as usize + 1) else {
                        return false;
                    };
                    match frames[at].kind {
                        Kind::Function => {
                            if !g_entry {
                                return false;
                            }
                        }
                        Kind::Block | Kind::If => merge(&mut frames[at], g_entry, &locals),
                        Kind::Loop => {
                            if frames[at].header_g && !g_entry && !loop_not_invariant[frames[at].pc]
                            {
                                loop_not_invariant[frames[at].pc] = true;
                                retry = true;
                            }
                        }
                    }
                }
                0x0e => {
                    let Immediate::BrTable(ref targets, default) = i.immediate else {
                        return false;
                    };
                    if stack.pop().is_none() {
                        return false;
                    }
                    for &d in targets.iter().chain(std::iter::once(&default)) {
                        let Some(at) = frames.len().checked_sub(d as usize + 1) else {
                            return false;
                        };
                        match frames[at].kind {
                            Kind::Function => {
                                if !g_entry {
                                    return false;
                                }
                            }
                            Kind::Block | Kind::If => merge(&mut frames[at], g_entry, &locals),
                            Kind::Loop => {
                                if frames[at].header_g
                                    && !g_entry
                                    && !loop_not_invariant[frames[at].pc]
                                {
                                    loop_not_invariant[frames[at].pc] = true;
                                    retry = true;
                                }
                            }
                        }
                    }
                    frames.last_mut().unwrap().unreachable = true;
                }
                0x0f => {
                    if !g_entry {
                        return false;
                    }
                    frames.last_mut().unwrap().unreachable = true;
                }
                0x10 => {
                    let Immediate::Index(f) = i.immediate else {
                        return false;
                    };
                    let Some(ty) = types.get(f as usize) else {
                        return false;
                    };
                    if stack.len() < ty.params.len() {
                        return false;
                    }
                    stack.truncate(stack.len() - ty.params.len());
                    if noreturn.get(f as usize).copied().unwrap_or(false) {
                        frames.last_mut().unwrap().unreachable = true;
                    } else {
                        if !callee_preserves.get(f as usize).copied().unwrap_or(false) {
                            g_entry = false;
                        }
                        stack.resize(stack.len() + ty.results.len(), false);
                    }
                }
                0x11 => {
                    let Immediate::Pair(ti, tbl) = i.immediate else {
                        return false;
                    };
                    let Some(ty) = module_types.get(ti as usize) else {
                        return false;
                    };
                    let Some(&ci_id) = ci_index.get(&(tbl, ti)) else {
                        return false;
                    };
                    if stack.len() < ty.params.len() + 1 {
                        return false;
                    }
                    stack.truncate(stack.len() - (ty.params.len() + 1));
                    if ci_targets[ci_id].iter().any(|&(_, f)| {
                        !noreturn.get(f).copied().unwrap_or(false)
                            && !callee_preserves.get(f).copied().unwrap_or(false)
                    }) {
                        g_entry = false;
                    }
                    stack.resize(stack.len() + ty.results.len(), false);
                }
                0x1a => {
                    if stack.pop().is_none() {
                        return false;
                    }
                }
                0x1b | 0x1c => {
                    if stack.len() < 3 {
                        return false;
                    }
                    let _c = stack.pop().unwrap();
                    let b = stack.pop().unwrap();
                    let a = stack.pop().unwrap();
                    stack.push(a && b);
                }
                0x20 => {
                    let Immediate::Index(x) = i.immediate else {
                        return false;
                    };
                    if (x as usize) >= n_locals {
                        return false;
                    }
                    stack.push(locals.contains(x));
                }
                0x21 => {
                    let Immediate::Index(x) = i.immediate else {
                        return false;
                    };
                    let Some(v) = stack.pop() else { return false };
                    if (x as usize) >= n_locals {
                        return false;
                    }
                    locals.set(x, v);
                }
                0x22 => {
                    let Immediate::Index(x) = i.immediate else {
                        return false;
                    };
                    let Some(&v) = stack.last() else { return false };
                    if (x as usize) >= n_locals {
                        return false;
                    }
                    locals.set(x, v);
                }
                0x23 => {
                    let Immediate::Index(x) = i.immediate else {
                        return false;
                    };
                    stack.push(x == g && g_entry);
                }
                0x24 => {
                    let Immediate::Index(x) = i.immediate else {
                        return false;
                    };
                    let Some(v) = stack.pop() else { return false };
                    if x == g {
                        g_entry = v;
                    }
                }
                0x25 => {
                    if stack.pop().is_none() {
                        return false;
                    }
                    stack.push(false);
                }
                0x26 => {
                    if stack.len() < 2 {
                        return false;
                    }
                    stack.truncate(stack.len() - 2);
                }
                0xd0 => stack.push(false),
                0xd1 => {
                    if stack.pop().is_none() {
                        return false;
                    }
                    stack.push(false);
                }
                0x28..=0x35 | 0xfd00 => {
                    if stack.pop().is_none() {
                        return false;
                    }
                    stack.push(false);
                }
                0x36..=0x3e | 0xfd0b => {
                    if stack.len() < 2 {
                        return false;
                    }
                    stack.truncate(stack.len() - 2);
                }
                0x3f => stack.push(false),
                0x40 => {
                    if stack.pop().is_none() {
                        return false;
                    }
                    stack.push(false);
                }
                0x41..=0x44 | 0xfd0c => stack.push(false),
                0xfc0a | 0xfc0b => {
                    if stack.len() < 3 {
                        return false;
                    }
                    stack.truncate(stack.len() - 3);
                }
                0xfd0f..=0xfd12 | 0xfd1d => {
                    if stack.pop().is_none() {
                        return false;
                    }
                    stack.push(false);
                }
                0xfd1e => {
                    if stack.len() < 2 {
                        return false;
                    }
                    stack.truncate(stack.len() - 2);
                    stack.push(false);
                }
                _ => match numeric(op) {
                    Some((arity, _, _)) => {
                        if stack.len() < arity {
                            return false;
                        }
                        stack.truncate(stack.len() - arity);
                        stack.push(false);
                    }
                    None => return false,
                },
            }
        }
        if !retry {
            return true;
        }
    }
}

/// Tarjan's strongly connected components over `0..n` in reverse topological
/// order (callees before callers).
pub(super) fn tarjan_scc(edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let n = edges.len();
    let mut index = 0usize;
    let mut indices = vec![usize::MAX; n];
    let mut lowlink = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack = Vec::new();
    let mut sccs = Vec::new();

    // Iterative DFS so deep call graphs never overflow the generator's stack.
    for start in 0..n {
        if indices[start] != usize::MAX {
            continue;
        }
        let mut call_stack: Vec<(usize, usize)> = vec![(start, 0)];
        indices[start] = index;
        lowlink[start] = index;
        index += 1;
        stack.push(start);
        on_stack[start] = true;

        while let Some((v, next_e)) = call_stack.last_mut() {
            let v = *v;
            if *next_e < edges[v].len() {
                let w = edges[v][*next_e];
                *next_e += 1;
                if indices[w] == usize::MAX {
                    indices[w] = index;
                    lowlink[w] = index;
                    index += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    call_stack.push((w, 0));
                } else if on_stack[w] {
                    lowlink[v] = lowlink[v].min(indices[w]);
                }
            } else {
                call_stack.pop();
                if let Some(&(parent, _)) = call_stack.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v]);
                }
                if lowlink[v] == indices[v] {
                    let mut scc = Vec::new();
                    while let Some(w) = stack.pop() {
                        on_stack[w] = false;
                        scc.push(w);
                        if w == v {
                            break;
                        }
                    }
                    sccs.push(scc);
                }
            }
        }
    }
    sccs
}
