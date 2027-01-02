namespace waot;

import std;
import types.types;
import decode.module;
import validate.subtype;
import aot.x64_asm;
import aot.x64_vreg;
import aot.x64_ssa_alloc;
import aot.x64_ssa_bounds;
import aot.x64_ssa_simd;
import aot.x64_ssa_sums;
import aot.x64_tables;

// An optimizing compiler for functions of standalone programs and of
// libraries whose memory has guard pages. Programs that are not built with
// --optimize use it only where ssa_worth or ssa_leave_cold says that it pays.
// A function goes through these steps:
//   1. ssa_graph     structured control flow becomes a graph of blocks that
//                    refer to ranges of Wasm instructions
//   2. ssa_thread    small blocks are copied into the blocks that jump to them,
//                    where that decides a branch or moves a loop test to the end
//   3. ssa_analyze   order, dominators, loops and estimated frequencies
//   4. ssa_fill      Wasm instructions become values, each computed once
//   5. ssa_views     vectors that only carry two numbers, such as the start and
//                    length of an array, become two numbers
//   6. ssa_sink      loads move to the branch that needs them
//   7. ssa_order_sums decides in which order the parts of long sums are added
//   8. x64_ssa_alloc.goose and x64_ssa_emit.goose assign registers and write
//      the machine code
// A function that uses something this file does not know is left to the
// one-pass generator in x64_vreg.goose. Both follow the same register ABI.

const SO_CONST: u16 = 1;   // imm, and the place in `wides` of the upper half of a vector in b
const SO_PARAM: u16 = 2;   // imm is the index
const SO_PHI: u16 = 3;     // a is the first argument in args, b the count, one for each predecessor
const SO_CALL: u16 = 4;    // a is the first argument in args, b the count, imm the function. With scale 1 the last argument is a
                           // place in table c, and imm is the type of the function there
const SO_RESULT: u16 = 5;  // result b of call a
const SSA_UNROLL: i64 = 48; // the longest loop body that gets three copies, in instructions of the module
const SSA_DEPTH: i64 = 4000; // the most blocks that a search for a definition goes back
const SSA_TABLE: i64 = 1 << 22; // the most entries of the table of definitions
const SSA_SIZE: i64 = 1000000; // the most blocks times locals in a library without counts, which bounds the phis and live values
const SSA_GATES: i64 = 32; // the most branches above a condition that a search for its value looks at
const SSA_RECALL: i64 = 1000; // the most parts of conditions that a search for a known one visits
const SO_MOVI: u16 = 6;    // constant a in a register
const SO_COPY: u16 = 7;    // c bytes from index b to index a, 4 to 64, or 128 with AVX
const SO_ENTRY: u16 = 8;
const SO_JUMP: u16 = 9;
const SO_BRANCH: u16 = 10;
const SO_TABLE: u16 = 11;
const SO_RET: u16 = 12;
const SO_TRAP: u16 = 13;
const SO_LEA: u16 = 14;    // a + b << scale + imm
const SO_SELECT: u16 = 15; // a if c is not zero, else b
const SO_FMIN: u16 = 16;   // a if a < b, else b
const SO_FMAX: u16 = 17;   // a if a > b, else b
const SO_CHECK: u16 = 18;  // stops the program unless a is below the length of memory, or with scale 1 not above it
const SO_CLEAR: u16 = 19;  // makes c bytes at index a zero, 4 to 128
const SO_SWAP: u16 = 20;   // a with its bytes in reverse order, or the lower four of them if zero is set
const SO_RECORD: u16 = 22; // the address of a part of `tables`, minus c. The upper half of imm is its start, the lower one its length
const SO_BORROW: u16 = 21; // a minus the highest bit of b, or plus that bit if scale is 1. With scale 2, a + 1, or 1 if that is 0
const SO_CAS: u16 = 23;    // inline lock cmpxchg [base + a<<scale + imm], c with old in b/RAX

const ST_INT: u8 = 0;
const ST_F32: u8 = 1;
const ST_F64: u8 = 2;
const ST_V128: u8 = 3;

const SSA_MAX_INSNS: i64 = 60000;
const SSA_INLINE: u64 = 128; // the most bytes that are copied or cleared without a call
const SSA_LOADS: i64 = 64; // known memory words at one point
const SSA_NONE: i64 = -1;

struct SsaValue {
    op: u16 = 0,
    ty: u8 = 0,
    zero: bool = false,    // the upper 32 bits are zero
    scale: u8 = 0,
    live: bool = false,
    folded: bool = false,  // computed as part of its only user
    rough: bool = false,   // a comparison that is only right in its lowest byte
    a: i32 = -1,
    b: i32 = -1,
    c: i32 = -1,
    imm: u64 = 0,
    bb: i32 = 0,
    uses: i32 = 0,
    next: i32 = -1,        // the next phi of the block, or the next value in a hash chain
    same: i32 = -1,        // the value that replaces this one
    stamp: i32 = 0,        // memory state of a load
    hint: i32 = -1,        // a phi that takes this value
    checked: i32 = -1,     // the last check of an address made from this value
}

// A range of Wasm instructions without control transfer. h is the height of
// the operand stack at its start, of which the topmost `moved` were passed by a branch.
struct SsaRange {
    from: i64 = 0,
    to: i64 = 0,
    h: i64 = 0,
    moved: i64 = 0,
    out: i64 = -1,         // of one from another block, the height of the stack after what stands before it
    next: i64 = -1,
}

struct SsaBlock {
    first: i64 = -1,       // ranges
    last: i64 = -1,
    term: u16 = 0,
    s0: i64 = -1,          // successor, or the one taken when the condition is not zero
    s1: i64 = -1,
    table: i64 = 0,        // the targets of SO_TABLE in table_pool, the default last
    table_len: i64 = 0,
    table_checked: bool = false, // dominating guards prove 0 <= cond < table_len - 1
    table_zero: bool = false,    // cond is known to be zero-extended in [0, 2^31)
    h: i64 = 0,
    moved: i64 = 0,
    out: i64 = 0,          // height after the terminator took its operand
    loop_start: bool = false,
    inside: i64 = 0,       // the blocks after a loop start and before this one belong to the loop
    pred: i64 = 0,
    preds: i64 = 0,
    rpo: i64 = -1,
    idom: i64 = -1,
    gate: i64 = 0,         // this block or the next above it in the dominator tree that only one side of a branch leads to
    dom_in: i64 = 0,
    dom_out: i64 = 0,
    header: i64 = -1,      // innermost loop
    outer: i64 = -1,       // of a header, the loop around it
    depth: i64 = 0,
    body: i64 = 0,         // of a header, its blocks in body_pool
    body_len: i64 = 0,
    cold: bool = false,
    freq: f64 = 0.0,
    count: f64 = -1.0,     // how often it ran, see ssa_weigh. Every change of the graph keeps that up to date
    share: f64 = 0.5,      // of a branch, the part that goes to s0
    reached: bool = false,
    only: i64 = -1,        // the predecessor of a block that starts with what the predecessor ended with
    cond: i64 = -1,
    sums: bool = false,    // of a header, whether its own blocks have long sums
    lo: i64 = 0,           // values in order
    hi: i64 = 0,
    phis: i64 = -1,
    loads: i64 = 0,
    loads_len: i64 = 0,
    from: i64 = 0,         // positions
    to: i64 = 0,
    label: i64 = -1,
    bare: bool = false,    // runs before the function has saved registers or made its frame
    entry: i64 = -1,       // the label that does that first, for jumps from such a block
    bare_ret: i64 = -1,    // bare return stub for a clean SO_RET block reached by both bare and framed paths
    pure_ret: bool = false, // single-SO_RET block whose predecessors place operands directly into fixed return/tail regs
    placed: bool = false,
    moves: i64 = -1,       // moves at the start or the end
    tail: i64 = -1,        // the call that it ends with as a jump
}

struct SsaFrame {
    op: u16 = 0,
    target: i64 = -1,
    done: i64 = -1,
    other: i64 = -1,
    h: i64 = 0,
    params: i64 = 0,
    results: i64 = 0,
    live: bool = true,
}

struct SsaLoad {
    op: u16 = 0,
    scale: u8 = 0,
    size: i64 = 0,
    index: i64 = -1,
    disp: i64 = 0,
    value: i64 = -1,
}

struct SsaAddress {
    index: i64 = -1,
    scale: u8 = 0,
    disp: i64 = 0,
}

root struct Ssa {
    // For the module.
    depth: i64 = 0,            // of the search for a definition
    steps: i64 = 0,            // left for the search for a known condition
    tries: i64 = 0,            // left for the search for the bounds of a number
    guarded: bool = false,     // accesses to memory can trap
    library: bool = false,     // functions share the registers as libraries do
    exact: bool = false,       // there are no guard pages, so the end of each access is compared with the length of memory
    wide_abi: bool = false,    // RSI and R10 are volatile (library or free_r13_r14)
    six_abi: bool = false,     // RSI is volatile, R10+R13 are preserved (free_r13 -> 6 vol / 6 pres)
    checks: bool = false,      // addresses need a comparison with the length of memory first
    least: u64 = 0,            // the length of memory at the start
    memory64: bool = false,
    far: i64 = 0, // where R14 points in memory 0 if that is beyond 2 GiB, see ssa_place
    isa: i32 = 0,
    stack_trap: i64 = -1,
    cas_func: i64 = -1,        // env.wt_word_cas import index when !guarded
    vol: u32 = 0,              // registers that calls change, and that they preserve
    pres: u32 = 0,
    labels: i64[>..] = [],     // register entries by function
    wide_args: bool[>..] = [], // functions that pass up to 7 scalar params in registers
    dispatch: i64[>..] = [],   // for each type, where calls through a table go, or -1
    writes: bool[>..] = [],    // functions that may change memory or globals
    writes_mem: bool[>..] = [], // functions that may change linear memory or memory.size
    writes_gmask: u64[>..] = [], // globals 0..63 that each function may change
    writes_ghi: bool[>..] = [], // whether each function may change a global >= 64
    call_clobbers: u32[>..] = [], // volatile GPRs written by each compiled function's fast entry
    call_xmm: u16[>..] = [],      // XMM0..XMM10 written by each compiled function's fast entry
    // For the function.
    body: i64 = 0,
    locals: i64 = 0,
    results: i64 = 0,
    kinds: u8[>..] = [],       // types of locals, 4 for i32
    blocks: SsaBlock[>..] = [],
    ranges: SsaRange[>..] = [],
    frames: SsaFrame[>..] = [],
    table_pool: i64[>..] = [],
    pred_pool: i64[>..] = [],
    var_words: i64 = 0,        // of the sets of locals
    var_def: u64[>..] = [],    // the locals that each block writes
    var_odd: u64[>..] = [],    // the locals that each block sets to anything but themselves plus a small number
    bounds: SsaBounds[>..] = [], // of the phis of counters
    var_live: u64[>..] = [],   // the locals whose value at the start of each block matters
    var_writes_mem: bool[>..] = [], // whether a block writes linear memory or memory.size
    var_writes_gmask: u64[>..] = [], // globals 0..63 that a block may write
    var_writes_ghi: bool[>..] = [], // whether a block may write a global >= 64
    var_calls: bool[>..] = [], // whether a block contains a call
    var_lowest: i64[>..] = [], // the lowest height of the operand stack in each block
    pred_live: bool[>..] = [], // whether that predecessor still leads there, known when the block starts
    body_pool: i64[>..] = [],
    order: i64[>..] = [],      // blocks in reverse postorder
    trap_calls: i64[>..] = [],
    values: SsaValue[>..] = [],
    wides: u64[>..] = [],      // upper halves of vector constants
    tables: u8[>..] = [],      // records of constants
    ready: i32[>..] = [],      // about when each value is known, in cycles from the start of its loop
    sum_of: i32[>..] = [],     // the sum that a sum is an operand of and nothing else uses
    list: i64[>..] = [],       // values except phis, in order
    args: i64[>..] = [],
    heads: i64[>..] = [],      // hash table of values
    def_table: i32[>..] = [],  // the definitions of variables by block, plus one: a row of def_row for each block
    def_row: i64 = 0,          // zero if that would be too large
    def_keys: u64[>..] = [],   // hash table of the definitions then
    def_values: i64[>..] = [],
    defs: i64 = 0,
    stack: i64[>..] = [],      // operand stack, -1 for a value of the block's start
    loads: SsaLoad[>..] = [],  // known memory contents
    load_pool: SsaLoad[>..] = [],
    current: i64 = 0,
    state: i64 = 0,            // changes when memory does
    marks: i64[>..] = [],
    mark: i64 = 0,
    work: i64[>..] = [],
    seen: u8[>..] = [],
    failed: bool = false,
    rotate: bool = true,       // move the tests of loops to their ends
    // Of the register allocation.
    ra_code: SsaInstr[>..] = [],
    ra_uses: SsaUse[>..] = [],
    ra_defs: SsaDef[>..] = [],
    ra_layout: i64[>..] = [],
    ra_turns: i64[>..] = [],      // the blocks in the order in which ssa_layout can place them
    ra_at: i64[>..] = [],         // instruction of a value
    ra_first: i64[>..] = [],      // first interval of a value
    ra_last: i64[>..] = [],       // interval found last for a value
    ra_intervals: SsaInterval[>..] = [],
    ra_spans: SsaSpan[>..] = [],
    ra_points: SsaPoint[>..] = [],
    ra_heap: i64[>..] = [],
    ra_active: i64[32] = [-1; 32],
    ra_inactive: i64[>..] = [],
    ra_change: i64 = 0,
    ra_scan_pos: i64 = 0,
    ra_queue: i64[>..] = [],
    ra_parted: u64[>..] = [],
    ra_cut: u64[>..] = [],
    ra_clobbers: i64[>..] = [],   // positions
    ra_masks: u32[>..] = [],
    ra_strong: i64[>..] = [],     // positions of instructions that change preserved registers
    ra_strong_masks: u32[>..] = [],
    ra_weight: f64[>..] = [],     // frequency of clobbers before each one
    ra_crossing: i64[>..] = [],   // of XMM registers
    ra_crossing_masks: u16[>..] = [], // XMM0..XMM10 masks parallel to ra_crossing
    ra_used: u32 = 0,             // preserved registers in use
    ra_emit_vol: u32 = 0,         // volatile GPRs written during ssa_emit
    ra_emit_xmm: u16 = 0,         // XMM0..XMM10 written during ssa_emit
    ra_global: i64[>..] = [],     // number of a value that lives in several blocks
    ra_globals: i64[>..] = [],
    ra_live_in: u64[>..] = [],
    ra_live_out: u64[>..] = [],
    ra_gen: u64[>..] = [],
    ra_kill: u64[>..] = [],
    ra_words: i64 = 0,
    ra_moves: SsaMove[>..] = [],
    ra_edges: SsaMove[>..] = [],  // pos is the block * 2, + 1 for its end
    ra_stored: bool[>..] = [],    // values that go to their slot when they are made
    ra_enter_vals: i64[>..] = [], // entry-block values stored once at ssa_enter
    ra_enter_regs: i64[>..] = [],
    ra_slotted: bool[>..] = [],   // values that have a slot
    ra_out_cost: f64[>..] = [],
    ra_home: i64[>..] = [],       // offset of the slot, set after allocation
    places: i64[>..] = [],        // where the parameters arrive, see ssa_places
    extra: i64 = 0,               // how many of them come on the stack
    ra_out_bytes: i64 = 0,
    ra_frame: i64 = 0,
    ra_bare_delta: i64 = 0,       // ra_frame + pushes * 8: offset shift between framed and bare blocks
    ra_back: i64 = 0,             // offset from RSP of the results that the caller reads from the stack
    ra_checked: bool = false,     // the function looks whether the stack has room
    ra_part: i64 = -1,            // the first block of ra_layout that a call may come before, or -1
    ra_frame_freq: f64 = 1.0,     // frequency of entering the framed part when ra_part > 0
    bare: bool = false,           // the block being emitted runs without the frame
    split: i64 = -1,              // the label where its rare blocks start, which ssa_bodies puts behind all functions
    ra_movis: i64[>..] = [],      // constants in registers of the current block
    ra_hoist_to: i64[>..] = [],   // preheader block where a loop block's 64-bit constants live, or -1
    ra_hoist_lo: i64[>..] = [],   // slice range in ra_hoist_pool for each preheader block
    ra_hoist_hi: i64[>..] = [],
    ra_hoist_pool: i64[>..] = [], // pairs (const_value_id, movi_value_id)
    ra_writes: i64 = 0,
    ra_batch: SsaMove[>..] = [],
}

// Operands taken and results given by an instruction, or -1 for one that this
// compiler does not handle.
fn ssa_effect(m: const wdec::Module&, ins: const wdec::Instruction&) -> i64, i64 {
    let op = ins.opcode;
    if op == 0x20 || op == 0x23 || op >= 0x41 && op <= 0x44 { return 0, 1; }
    if op == 0x21 || op == 0x24 || op == 0x1A { return 1, 0; }
    if op == 0x22 { return 1, 1; }
    if op == 0x01 { return 0, 0; }
    if op == 0x10 {
        let ty = m.subtypes[wdec_func_type(m, ins.a)];
        return ty.len1, ty.len2;
    }
    if op == 0x11 {
        let ty = m.subtypes[ins.a];
        return ty.len1 + 1, ty.len2;
    }
    if op >= 0x28 && op <= 0x3E {
        if ins.b != 0 { return -1, 0; }
        if op >= 0x36 { return 2, 0; }
        return 1, 1;
    }
    if op == 0x45 || op == 0x50 || op >= 0x67 && op <= 0x69 || op >= 0x79 && op <= 0x7B { return 1, 1; }
    if op >= 0x46 && op <= 0x66 { return 2, 1; }
    if op >= 0x6A && op <= 0x78 || op >= 0x7C && op <= 0x8A { return 2, 1; }
    if op >= 0x8B && op <= 0x91 || op >= 0x99 && op <= 0x9F { return 1, 1; }
    if op >= 0x92 && op <= 0x98 || op >= 0xA0 && op <= 0xA6 { return 2, 1; }
    if op >= 0xA7 && op <= 0xC4 { return 1, 1; }
    if op == 0x1B || op == 0x1C { return 3, 1; }
    if op == 0x3F && ins.a == 0 { return 0, 1; }
    if op == 0x40 && ins.a == 0 { return 1, 1; }
    if op >= 0xFC00 && op <= 0xFC07 { return 1, 1; }
    if op == 0xFC0A && ins.a == 0 && ins.b == 0 { return 3, 0; }
    if op == 0xFC0B && ins.a == 0 { return 3, 0; }
    if op >= 0xFD00 && op <= 0xFDFF { return ssa_simd_effect(ins); }
    return -1, 0;
}

fn wdec_func_type(m: const wdec::Module&, f: u32) -> i64 {
    let t, _ = wdec::mod_func_type_idx(m, f);
    return t as i64;
}

// Whether a call through a table can use registers. In a library every function with parameters and results that fit has a
// register entry, except for the imported ones.
fn ssa_calls_table(s: const Ssa&, m: const wdec::Module&, ins: const wdec::Instruction&) -> bool {
    if !s.library || !ssa_signature(m, m.subtypes[ins.a], SSA_LIBRARY_RESULTS) || table_offset(m, ins.b as i64) > 1 << 30 { return false; }
    for f in 0..m.imported_funcs {
        let tid, ok = wdec::mod_func_type_idx(m, f);
        if ok && wval::defined_subtype(m, 0, tid, 0, ins.a) { return false; }
    }
    return true;
}

// The type of the function that an SO_CALL calls.
fn ssa_callee_type(m: const wdec::Module&, x: const SsaValue&) -> wtype::SubTypeRec {
    return m.subtypes[if x.scale == 1 { x.imm as! i64 } else { wdec_func_type(m, x.imm as! u32) }];
}

fn ssa_kind(vt: wtype::ValType) -> u8 {
    match vt.kind {
        I32 => { return 4; },
        I64 => { return ST_INT; },
        F32 => { return ST_F32; },
        F64 => { return ST_F64; },
        V128 => { return ST_V128; },
        _ => { return 9; },
    }
}

// Whether calls to a function of this type pass everything in registers and stack words. Results after the first seven are
// stack words above those of the arguments, and then none of them can be a vector.
fn ssa_signature(m: const wdec::Module&, ty: wtype::SubTypeRec, limit: i64) -> bool {
    if ty.len1 > (if limit > 7 { limit } else { 32 }) || ty.len2 > limit { return false; }
    var vectors: i64 = 0;
    for i in 0..ty.len1 {
        let k = ssa_kind(m.val_types[ty.start1 + i]);
        if k == 9 { return false; }
        if k == ST_V128 { vectors += 1; }
    }
    for i in 0..ty.len2 {
        let k = ssa_kind(m.val_types[ty.start2 + i]);
        if k == 9 || k == ST_V128 && ssa_rest(ty.len2) > 0 { return false; }
    }
    return vectors <= SSA_VECTORS;
}

// Whether a function is likely to take much of the time: it has a loop, or does much work for each call in it.
fn ssa_worth(m: const wdec::Module&, bi: i64) -> bool {
    let body = m.bodies[bi];
    var calls: i64 = 0;
    for ip in body.insns_start..body.insns_start + body.insns_len {
        let op = m.insns[ip].opcode;
        if op == 0x03 { return true; }
        if op >= 0x10 && op <= 0x15 { calls += 1; }
    }
    return body.insns_len >= SSA_LEAF * (calls + 1);
}
const SSA_LEAF: i64 = 60;

fn ssa_new_block(s: Ssa&, h: i64, moved: i64) -> i64 {
    s.blocks.push(SsaBlock { h: h, moved: moved, .. });
    return s.blocks.len - 1;
}

fn ssa_add_range(s: Ssa&, b: i64, r: SsaRange) {
    let id = s.ranges.len;
    s.ranges.push(r);
    if s.blocks[b].first < 0 { s.blocks[b].first = id; }
    else { s.ranges[s.blocks[b].last].next = id; }
    s.blocks[b].last = id;
}

fn ssa_block_type(m: const wdec::Module&, ins: const wdec::Instruction&) -> i64, i64 {
    let bt = ins.u64_val as! i64;
    if ins.imm_kind == wdec::IMM_BLOCK_TYPE { return 0, 1; }
    if bt < 0 { return 0, if bt == -64 { 0 } else { 1 }; }
    let ty = m.subtypes[bt];
    return ty.len1, ty.len2;
}

// The block that a branch out of `depth` frames goes to. Leaving the function
// needs a block of its own that returns.
fn ssa_branch_target(s: Ssa&, depth: i64, h: i64) -> i64 {
    let f = s.frames.len - 1 - depth;
    if f == 0 {
        let r = ssa_new_block(s, h, 0);
        s.blocks[r].term = SO_RET;
        s.blocks[r].out = h;
        return r;
    }
    return s.frames[f].target;
}

fn ssa_graph(s: Ssa&, m: const wdec::Module&) -> bool {
    let body = m.bodies[s.body];
    let end = body.insns_start + body.insns_len;
    var cur = ssa_new_block(s, 0, 0);
    s.frames.push(SsaFrame { op: 0, results: s.results, .. });
    var h: i64 = 0;
    var from = body.insns_start;
    var base: i64 = 0;       // height at the start of the open range
    var moved: i64 = 0;
    var ip = body.insns_start;
    while ip < end {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x02 {
            let p, r = ssa_block_type(m, ins);
            let done = ssa_new_block(s, h - p + r, r);
            s.frames.push(SsaFrame { op: op, target: done, done: done, h: h - p, params: p, results: r, .. });
            ip += 1;
            continue;
        }
        if op == 0x03 {
            let p, r = ssa_block_type(m, ins);
            let done = ssa_new_block(s, h - p + r, r);
            let start = ssa_new_block(s, h, p);
            s.blocks[start].loop_start = true;
            ssa_close(s, cur, from, ip, base, moved, h);
            s.blocks[cur].term = SO_JUMP;
            s.blocks[cur].s0 = start;
            s.frames.push(SsaFrame { op: op, target: start, done: done, h: h - p, params: p, results: r, .. });
            cur = start;
            ip += 1;
            from = ip; base = h; moved = p;
            continue;
        }
        if op == 0x04 {
            let p, r = ssa_block_type(m, ins);
            h -= 1;
            let done = ssa_new_block(s, h - p + r, r);
            let yes = ssa_new_block(s, h, 0);
            let no = ssa_new_block(s, h, 0);
            ssa_close(s, cur, from, ip, base, moved, h);
            s.blocks[cur].term = SO_BRANCH;
            s.blocks[cur].s0 = yes;
            s.blocks[cur].s1 = no;
            s.frames.push(SsaFrame { op: op, target: done, done: done, other: no, h: h - p, params: p, results: r, .. });
            cur = yes;
            ip += 1;
            from = ip; base = h; moved = 0;
            continue;
        }
        var ended = false;       // nothing after this instruction runs
        if op == 0x05 || op == 0x0B {
            let fi = s.frames.len - 1;
            let f = s.frames[fi];
            if fi == 0 {
                ssa_close(s, cur, from, ip, base, moved, h);
                s.blocks[cur].term = SO_RET;
                break;
            }
            if cur >= 0 {
                ssa_close(s, cur, from, ip, base, moved, h);
                s.blocks[cur].term = SO_JUMP;
                s.blocks[cur].s0 = f.done;
            }
            if op == 0x05 {
                cur = f.other;
                s.frames[fi].other = -1;
                h = f.h + f.params;
                ip += 1;
                from = ip; base = h; moved = 0;
                continue;
            }
            if f.other >= 0 {
                // An `if` without `else` passes its parameters on.
                s.blocks[f.other].term = SO_JUMP;
                s.blocks[f.other].s0 = f.done;
                s.blocks[f.other].out = f.h + f.params;
            }
            if f.op == 0x03 { s.blocks[f.target].inside = s.blocks.len; }
            s.frames.pop();
            cur = f.done;
            h = f.h + f.results;
            ip += 1;
            from = ip; base = h; moved = f.results;
            continue;
        }
        if op == 0x0C {
            ssa_close(s, cur, from, ip, base, moved, h);
            let f = s.frames.len - 1 - (ins.a as i64);
            if f == 0 { s.blocks[cur].term = SO_RET; }
            else {
                s.blocks[cur].term = SO_JUMP;
                s.blocks[cur].s0 = s.frames[f].target;
            }
            ended = true;
        } else if op == 0x0D {
            h -= 1;
            ssa_close(s, cur, from, ip, base, moved, h);
            let taken = ssa_branch_target(s, ins.a as i64, h);
            let next = ssa_new_block(s, h, 0);
            s.blocks[cur].term = SO_BRANCH;
            s.blocks[cur].s0 = taken;
            s.blocks[cur].s1 = next;
            cur = next;
            ip += 1;
            from = ip; base = h; moved = 0;
            continue;
        } else if op == 0x0E {
            h -= 1;
            ssa_close(s, cur, from, ip, base, moved, h);
            s.blocks[cur].term = SO_TABLE;
            let n = wdec::pool_len(ins);
            let start = s.table_pool.len;
            for k in 0..n + 1 {
                let d = if k < n { m.u32_pool[wdec::pool_start(ins) + k] } else { ins.b };
                let t = ssa_branch_target(s, d as i64, h);
                s.table_pool.push(t);
            }
            s.blocks[cur].table = start;
            s.blocks[cur].table_len = n + 1;
            ended = true;
        } else if op == 0x0F {
            ssa_close(s, cur, from, ip, base, moved, h);
            s.blocks[cur].term = SO_RET;
            ended = true;
        } else if op == 0x00 {
            ssa_close(s, cur, from, ip, base, moved, h);
            s.blocks[cur].term = SO_TRAP;
            ended = true;
        }
        if ended {
            // Skip to the `else` or `end` of this frame.
            var depth: i64 = 0;
            ip += 1;
            while ip < end {
                let o = m.insns[ip].opcode;
                if o == 0x02 || o == 0x03 || o == 0x04 { depth += 1; }
                else if o == 0x0B { if depth == 0 { break; } depth -= 1; }
                else if o == 0x05 && depth == 0 { break; }
                else if o == 0x1F { return false; }
                ip += 1;
            }
            cur = -1;
            if ip >= end || s.frames.len == 1 { break; }
            continue;
        }
        let pop, push = ssa_effect(m, ins);
        if pop < 0 || op == 0x11 && !ssa_calls_table(s, m, ins) { return false; }
        h += push - pop;
        ip += 1;
    }
    return true;
}

fn ssa_close(s: Ssa&, b: i64, from: i64, to: i64, h: i64, moved: i64, out: i64) {
    if to > from || s.blocks[b].first < 0 { ssa_add_range(s, b, SsaRange { from: from, to: to, h: h, moved: moved, .. }); }
    s.blocks[b].out = out;
}

// ---- Copies of small blocks ----

// Counts the instructions of a block up to a limit. Calls and stores count as too many.
fn ssa_size(s: const Ssa&, m: const wdec::Module&, b: i64, limit: i64, allow_store: bool = false) -> i64 {
    var n: i64 = 0;
    var r = s.blocks[b].first;
    while r >= 0 {
        for ip in s.ranges[r].from..s.ranges[r].to {
            let op = m.insns[ip].opcode;
            if op == 0x02 || op == 0x0B { continue; }
            if op == 0x10 || op == 0x11 || (!allow_store && op >= 0x36 && op <= 0x3E) || op == 0x24 || op == 0x40 || op >= 0xFC00 { return limit + 1; }
            n += 1;
            if n > limit { return n; }
        }
        r = s.ranges[r].next;
    }
    return n;
}

fn ssa_has_call(s: const Ssa&, m: const wdec::Module&, b: i64) -> bool {
    var r = s.blocks[b].first;
    while r >= 0 {
        for ip in s.ranges[r].from..s.ranges[r].to {
            let op = m.insns[ip].opcode;
            if op == 0x10 || op == 0x11 || op == 0x40 || op == 0xFC0A || op == 0xFC0B { return true; }
        }
        r = s.ranges[r].next;
    }
    return false;
}

// The size of a small block, where copies of locals are free because they only give values other names.
fn ssa_small(s: const Ssa&, m: const wdec::Module&, b: i64, limit: i64) -> bool {
    var n: i64 = 0;
    var total: i64 = 0;
    var copied = false;
    var r = s.blocks[b].first;
    while r >= 0 {
        for ip in s.ranges[r].from..s.ranges[r].to {
            let op = m.insns[ip].opcode;
            if op == 0x02 || op == 0x0B { continue; }
            if op == 0x10 || op == 0x11 || op >= 0x36 && op <= 0x3E || op == 0x24 || op == 0x40 || op >= 0xFC00 { return false; }
            if op == 0x21 && copied { n -= 1; } else { n += 1; }
            copied = op == 0x20;
            total += 1;
            if n > limit + 1 || total > SSA_COPIES { return false; }
        }
        r = s.ranges[r].next;
    }
    return n <= limit;
}
const SSA_COPIES: i64 = 64;

// The constant that a block leaves in a local or stack slot, if it is easy to see. Only what is before `end` counts, and
// `depth` more copies from other locals are followed.
recursive fn ssa_left(s: const Ssa&, m: const wdec::Module&, b: i64, local: i64, end: i64 = -1, depth: i64 = 4) -> bool, i64 {
    var found = false;
    var value: i64 = 0;
    var constant = false;    // whether the last instruction left a constant
    var last: i64 = 0;
    var source: i64 = -1;    // the local that the last instruction read
    var source_at: i64 = 0;
    var from: i64 = -1;      // the local that the wanted one is a copy of, and where in the block that was
    var at: i64 = 0;
    var i: i64 = 0;
    var r = s.blocks[b].first;
    while r >= 0 && i != end {
        // Where nothing moves along, what the last instruction left is not on top of the stack anymore.
        if r != s.blocks[b].first && s.ranges[r].moved == 0 { constant = false; source = -1; }
        for ip in s.ranges[r].from..s.ranges[r].to {
            if i == end { break; }
            i += 1;
            let ins = m.insns[ip];
            let op = ins.opcode;
            if op == 0x02 || op == 0x0B { continue; }
            if op == 0x41 { constant = true; last = (ins.a as! u32) as i64; source = -1; continue; }
            if op == 0x42 { constant = true; last = ins.u64_val as! i64; source = -1; continue; }
            if (op == 0x21 || op == 0x22) && (ins.a as i64) == local { found = constant; value = last; from = source; at = i - 1; }
            if op != 0x22 { constant = false; source = -1; }
            if op == 0x20 { source = ins.a as i64; source_at = i - 1; }
        }
        r = s.ranges[r].next;
    }
    if local < 0 {
        if !constant && source >= 0 && depth > 0 { let known, x = ssa_left(s, m, b, source, source_at, depth - 1); return known, x; }
        return constant, last;
    }
    if from >= 0 && depth > 0 { let known, x = ssa_left(s, m, b, from, at, depth - 1); return known, x; }
    return found, value;
}

// Whether the branch at the end of b is decided when it is entered from p, and the condition.
fn ssa_decided(s: const Ssa&, m: const wdec::Module&, p: i64, b: i64) -> bool, bool {
    var known: bool[4] = [false; 4];
    var value: i64[4] = [0; 4];
    var n: i64 = 0;
    // The locals that b has set.
    var locals: i64[SSA_SETS] = [0; SSA_SETS];
    var set_known: bool[SSA_SETS] = [false; SSA_SETS];
    var set_value: i64[SSA_SETS] = [0; SSA_SETS];
    var sets: i64 = 0;
    if s.blocks[b].moved > 0 {
        let m_in = s.blocks[b].moved;
        if m_in > 4 { return false, false; }
        known[m_in - 1], value[m_in - 1] = ssa_left(s, m, p, -1);
        n = m_in;
    }
    var r = s.blocks[b].first;
    while r >= 0 {
        if r != s.blocks[b].first {
            // Only the values that move along stay on top of the stack. Those below them are not known here.
            let moved = s.ranges[r].moved;
            if moved > 4 || moved > n { return false, false; }
            for k in 0..moved { known[k] = known[n - moved + k]; value[k] = value[n - moved + k]; }
            n = moved;
        }
        for ip in s.ranges[r].from..s.ranges[r].to {
            let ins = m.insns[ip];
            let op = ins.opcode;
            if op == 0x02 || op == 0x0B { continue; }
            if op == 0x1A {
                if n < 1 { return false, false; }
                n -= 1;
            } else if op == 0x20 {
                if n >= 4 { return false, false; }
                var k = sets - 1;
                while k >= 0 && locals[k] != ins.a as i64 { k -= 1; }
                if k >= 0 { known[n] = set_known[k]; value[n] = set_value[k]; }
                else { known[n], value[n] = ssa_left(s, m, p, ins.a as i64); }
                n += 1;
            } else if op == 0x41 {
                if n >= 4 { return false, false; }
                known[n] = true; value[n] = (ins.a as! u32) as i64; n += 1;
            } else if op == 0x42 {
                if n >= 4 { return false, false; }
                known[n] = true; value[n] = ins.u64_val as! i64; n += 1;
            } else if op == 0x21 || op == 0x22 {
                if n < 1 || sets == SSA_SETS { return false, false; }
                locals[sets] = ins.a as i64; set_known[sets] = known[n - 1]; set_value[sets] = value[n - 1];
                sets += 1;
                if op == 0x21 { n -= 1; }
            } else if op == 0x45 {
                if n < 1 { return false, false; }
                value[n - 1] = if (value[n - 1] as! u32) == 0 { 1 } else { 0 };
            } else if op == 0x50 {
                if n < 1 { return false, false; }
                value[n - 1] = if value[n - 1] == 0 { 1 } else { 0 };
            } else if op == 0xA7 {
                if n < 1 { return false, false; }
                value[n - 1] = (value[n - 1] as! u32) as i64;
            } else if op == 0xAC {
                if n < 1 { return false, false; }
                value[n - 1] = (value[n - 1] as! i32) as i64;
            } else if op == 0xAD {
                if n < 1 { return false, false; }
                value[n - 1] = ((value[n - 1] as! u32) as u64) as! i64;
            } else if op >= 0x46 && op <= 0x4F {
                if n < 2 { return false, false; }
                n -= 1;
                known[n - 1] = known[n - 1] && known[n];
                let a = value[n - 1] as! u32;
                let b = value[n] as! u32;
                let sa = a as! i32;
                let sb = b as! i32;
                let r = if op == 0x46 { a == b } else if op == 0x47 { a != b }
                    else if op == 0x48 { sa < sb } else if op == 0x49 { a < b }
                    else if op == 0x4A { sa > sb } else if op == 0x4B { a > b }
                    else if op == 0x4C { sa <= sb } else if op == 0x4D { a <= b }
                    else if op == 0x4E { sa >= sb } else { a >= b };
                value[n - 1] = if r { 1 } else { 0 };
            } else if op >= 0x51 && op <= 0x5A {
                if n < 2 { return false, false; }
                n -= 1;
                known[n - 1] = known[n - 1] && known[n];
                let sa = value[n - 1];
                let sb = value[n];
                let a = sa as! u64;
                let b = sb as! u64;
                let r = if op == 0x51 { sa == sb } else if op == 0x52 { sa != sb }
                    else if op == 0x53 { sa < sb } else if op == 0x54 { a < b }
                    else if op == 0x55 { sa > sb } else if op == 0x56 { a > b }
                    else if op == 0x57 { sa <= sb } else if op == 0x58 { a <= b }
                    else if op == 0x59 { sa >= sb } else { a >= b };
                value[n - 1] = if r { 1 } else { 0 };
            } else { return false, false; }
        }
        r = s.ranges[r].next;
    }
    return n >= 1 && known[n - 1], n >= 1 && value[n - 1] != 0;
}
const SSA_SETS: i64 = 32;

// How often the block b went to its successor k.
fn ssa_flow(s: const Ssa&, b: i64, k: i64) -> f64 {
    let x = s.blocks[b];
    if x.count < 0.0 { return -1.0; }
    if x.term == SO_BRANCH { return x.count * (if k == 0 { x.share } else { 1.0 - x.share }); }
    if x.term != SO_TABLE { return x.count; }
    var all = 0.0;
    for j in 0..x.table_len {
        var again = false;
        for i in 0..j { if s.table_pool[x.table + i] == s.table_pool[x.table + j] { again = true; break; } }
        if !again { all += max(s.blocks[s.table_pool[x.table + j]].count, 0.0); }
    }
    let to = max(s.blocks[s.table_pool[x.table + k]].count, 0.0);
    return if all > 0.0 { min(x.count * to / all, to) } else { 0.0 };
}

// The executions of b that came from p do not pass it anymore. They went to the successor `side`, or to either if that is -1.
fn ssa_bypass(s: Ssa&, p: i64, b: i64, side: i64 = -1) {
    let n = s.blocks[p].count;
    let x = s.blocks[b];
    if n < 0.0 || x.count < 0.0 { return; }
    if side < 0 || x.term != SO_BRANCH { s.blocks[b].count = max(x.count - n, 0.0); return; }
    let f = max(x.count * x.share - (if side == 0 { n } else { 0.0 }), 0.0);
    let g = max(x.count * (1.0 - x.share) - (if side == 1 { n } else { 0.0 }), 0.0);
    s.blocks[b].count = f + g;
    if f + g > 0.0 { s.blocks[b].share = f / (f + g); }
}

// Appends the ranges and the terminator of b to p, which ends with a jump to b.
fn ssa_append(s: Ssa&, p: i64, b: i64) {
    var r = s.blocks[b].first;
    let out = s.blocks[p].out;
    if r < 0 { ssa_add_range(s, p, SsaRange { h: s.blocks[b].h, moved: s.blocks[b].moved, out: out, .. }); }
    while r >= 0 {
        var copy = s.ranges[r];
        let next = copy.next;
        copy.next = -1;
        if r == s.blocks[b].first { copy.h = s.blocks[b].h; copy.moved = s.blocks[b].moved; copy.out = out; }
        ssa_add_range(s, p, copy);
        r = next;
    }
    s.blocks[p].term = s.blocks[b].term;
    s.blocks[p].share = s.blocks[b].share;
    s.blocks[p].s0 = s.blocks[b].s0;
    s.blocks[p].s1 = s.blocks[b].s1;
    s.blocks[p].table = s.blocks[b].table;
    s.blocks[p].table_len = s.blocks[b].table_len;
    s.blocks[p].out = s.blocks[b].out;
    if s.blocks[b].term != SO_TABLE { return; }
    // ssa_set_succ changes the ways out of one of them only.
    s.blocks[p].table = s.table_pool.len;
    for k in 0..s.blocks[b].table_len { let t = s.table_pool[s.blocks[b].table + k]; s.table_pool.push(t); }
}

// Whether a loop starts with a small test that can leave it.
fn ssa_rotates(s: const Ssa&, m: const wdec::Module&, b: i64) -> bool {
    let x = s.blocks[b];
    if !x.loop_start || x.term != SO_BRANCH || x.moved != 0 || ssa_size(s, m, b, 16) > 16 { return false; }
    return ssa_stays(s, b, x.s0) != ssa_stays(s, b, x.s1);
}

// Whether a successor of the start b of a loop goes on in the loop. One that only jumps out of it does not.
fn ssa_stays(s: const Ssa&, b: i64, successor: i64) -> bool {
    var t = successor;
    for _ in 0..32 {
        if t < b || t >= s.blocks[b].inside || s.blocks[t].term == SO_RET || s.blocks[t].term == SO_TRAP { return false; }
        if t == b || s.blocks[t].term != SO_JUMP { return true; }
        t = s.blocks[t].s0;
    }
    return true;
}

// Gives each jump of a branch to the start of such a loop a block that can take a copy of the test.
fn ssa_part_jumps(s: Ssa&, m: const wdec::Module&, p: i64) {
    if s.blocks[p].term == SO_JUMP { return; }
    for k in 0..ssa_succ_count(s, p) {
        let b = ssa_succ(s, p, k);
        if !ssa_rotates(s, m, b) { continue; }
        let n = ssa_flow(s, p, k);
        let e = ssa_new_block(s, s.blocks[b].h, 0);
        s.blocks[e].count = n;
        s.blocks[e].term = SO_JUMP;
        s.blocks[e].s0 = b;
        s.blocks[e].out = s.blocks[b].h;
        ssa_set_succ(s, p, k, e);
    }
}

const SSA_HOPS: i64 = 4;

// Copies the small blocks after p up to a branch that is decided when it is entered from p, and leads p past that branch.
// Blocks before it can only give values other names. Without such a branch nothing changes.
fn ssa_decide(s: Ssa&, m: const wdec::Module&, p: i64) -> bool {
    let before = s.blocks[p];
    let count = s.ranges.len;
    var passed: i64[SSA_HOPS] = [0; SSA_HOPS];
    for hop in 0..SSA_HOPS {
        let b = s.blocks[p].s0;
        let term = s.blocks[b].term;
        if b == p || s.blocks[b].loop_start || term != SO_JUMP && term != SO_BRANCH || !ssa_small(s, m, b, if term == SO_JUMP { 0 } else { 8 }) { break; }
        passed[hop] = b;
        if term == SO_JUMP { ssa_append(s, p, b); continue; }
        let decided, holds = ssa_decided(s, m, p, b);
        if !decided { break; }
        for k in 0..hop { ssa_bypass(s, p, passed[k]); }
        ssa_bypass(s, p, b, if holds { 0 } else { 1 });
        ssa_append(s, p, b);
        // The condition stays on the stack, where a value that moves along could be mistaken for it.
        let next = if holds { s.blocks[p].s0 } else { s.blocks[p].s1 };
        if s.blocks[next].moved == 0 {
            s.blocks[p].term = SO_JUMP;
            s.blocks[p].s0 = next;
            s.blocks[p].s1 = -1;
        }
        return true;
    }
    s.ranges.resize(count, SsaRange {});
    s.blocks[p] = before;
    if before.last >= 0 { s.ranges[before.last].next = -1; }
    return false;
}

// True when b is a tiny (<= 3 op) branch reading a local that p just set (e.g. from an inlined bool/cmp helper).
fn ssa_local_branch(s: const Ssa&, m: const wdec::Module&, p: i64, b: i64) -> bool {
    if s.blocks[b].moved != 0 || !ssa_small(s, m, b, 3) { return false; }
    var first_local: i64 = -1;
    var r = s.blocks[b].first;
    while r >= 0 {
        for ip in s.ranges[r].from..s.ranges[r].to {
            let op = m.insns[ip].opcode;
            if op == 0x02 || op == 0x0B { continue; }
            if op == 0x20 { first_local = m.insns[ip].a as i64; break; }
            return false;
        }
        if first_local >= 0 { break; }
        r = s.ranges[r].next;
    }
    if first_local < 0 { return false; }
    var last_set: i64 = -1;
    r = s.blocks[p].first;
    while r >= 0 {
        for ip in s.ranges[r].from..s.ranges[r].to {
            let op = m.insns[ip].opcode;
            if op == 0x02 || op == 0x0B { continue; }
            if op == 0x21 || op == 0x22 { last_set = m.insns[ip].a as i64; }
            else { last_set = -1; }
        }
        r = s.ranges[r].next;
    }
    return last_set == first_local;
}

fn ssa_thread(s: Ssa&, m: const wdec::Module&) {
    // Blocks that only call a function without parameters and stop are the same everywhere.
    s.trap_calls.clear();
    for b in 0..s.blocks.len {
        for side in 0..2 {
            let t = if side == 0 { s.blocks[b].s0 } else { s.blocks[b].s1 };
            if t < 0 || s.blocks[b].term != SO_BRANCH || s.blocks[t].term != SO_TRAP { continue; }
            let r = s.blocks[t].first;
            var f: i64 = -1;
            if r >= 0 {
                let range = s.ranges[r];
                if range.next >= 0 || range.to > range.from + 1 { continue; }
                if range.to > range.from {
                    let ins = m.insns[range.from];
                    if ins.opcode != 0x10 || m.subtypes[wdec_func_type(m, ins.a)].len1 != 0 { continue; }
                    f = ins.a as i64;
                }
            }
            var known: i64 = -1;
            for k in 0..s.trap_calls.len / 2 { if s.trap_calls[k * 2] == f { known = s.trap_calls[k * 2 + 1]; break; } }
            if known < 0 { if s.trap_calls.len < 64 { s.trap_calls.push(f); s.trap_calls.push(t); } }
            else if side == 0 { s.blocks[b].s0 = known; }
            else { s.blocks[b].s1 = known; }
        }
    }
    // The test at the start of a loop can only move if every jump there gets a copy: a rest would be a second way in.
    if s.rotate { for p in 0..s.blocks.len { ssa_part_jumps(s, m, p); } }
    let most = s.blocks.len * 4 + 64;
    var changed = true;
    while changed && s.blocks.len < most {
        changed = false;
        var p: i64 = 0;
        while p < s.blocks.len {
            for _ in 0..4 {
                if s.blocks[p].term != SO_JUMP { break; }
                let b = s.blocks[p].s0;
                if b == p { break; }
                let term = s.blocks[b].term;
                var copy = false;
                if term == SO_RET { copy = ssa_size(s, m, b, 6) <= 6 || ssa_has_call(s, m, p) && ssa_size(s, m, b, 24, true) <= 24; }
                else if term == SO_BRANCH {
                    if s.blocks[b].loop_start { copy = s.rotate && ssa_rotates(s, m, b); }
                    else if s.blocks[p].first >= 0 && (s.blocks[b].moved > 0 && ssa_small(s, m, b, 2) || ssa_local_branch(s, m, p, b)) { copy = true; }
                }
                if copy { ssa_bypass(s, p, b); ssa_append(s, p, b); }
                else if !ssa_decide(s, m, p) { break; }
                if s.rotate { ssa_part_jumps(s, m, p); }
                changed = true;
            }
            p += 1;
        }
    }
    // Merge single-predecessor fallthrough blocks left after jump threading (restores true PGO counts & compare-branch folding).
    ssa_order(s, false);
    var pcnt: i32[>..] = [];
    pcnt.resize(s.blocks.len, 0);
    for b in s.order {
        let n = ssa_succ_count(s, b);
        for k in 0..n {
            let t = ssa_succ(s, b, k);
            if t >= 0 { pcnt[t] += 1; }
        }
    }
    var dead: bool[>..] = [];
    dead.resize(s.blocks.len, false);
    for p in s.order {
        if dead[p] || s.blocks[p].first < 0 { continue; }
        while s.blocks[p].term == SO_JUMP {
            let b = s.blocks[p].s0;
            if b <= 0 || b == p || dead[b] || pcnt[b] != 1 || s.blocks[b].loop_start || s.blocks[b].term == SO_TABLE { break; }
            ssa_append(s, p, b);
            dead[b] = true;
        }
    }
    let count = s.blocks.len;
    for b in 0..count { ssa_unroll(s, m, b); }
    ssa_split_rets(s, m);
}

// Counts instructions of a return block for one-time bare-path splitting.
// Stores and global.set are allowed because each bare predecessor executes them once before returning;
// only calls and bulk/memory-grow ops disqualify a block from bare return.
fn ssa_ret_size(s: const Ssa&, m: const wdec::Module&, b: i64, limit: i64) -> i64 {
    var n: i64 = 0;
    var r = s.blocks[b].first;
    while r >= 0 {
        for ip in s.ranges[r].from..s.ranges[r].to {
            let ins = m.insns[ip];
            let op = ins.opcode;
            if op == 0x02 || op == 0x0B { continue; }
            if op == 0x10 && (ins.a as i64) == s.cas_func { n += 1; if n > limit { return n; } continue; }
            if op == 0x10 || op == 0x11 || op == 0x40 || op == 0xFC0A || op == 0xFC0B { return limit + 1; }
            n += 1;
            if n > limit { return n; }
        }
        r = s.ranges[r].next;
    }
    return n;
}

// Splits small call-free return epilogues (up to 3 acyclic blocks ending in SO_RET) reached by both
// call-free and post-call paths so bare fast paths can return without building a frame.
fn ssa_split_rets(s: Ssa&, m: const wdec::Module&) {
    ssa_order(s, false);
    let nb = s.blocks.len;
    var own_call: bool[>..] = [];
    own_call.resize(nb, false);
    var framed: bool[>..] = [];
    framed.resize(nb, false);
    s.work.clear();
    for b in s.order {
        var r = s.blocks[b].first;
        var has = false;
        while r >= 0 && !has {
            for ip in s.ranges[r].from..s.ranges[r].to {
                let ins = m.insns[ip];
                let op = ins.opcode;
                if op == 0x10 && (ins.a as i64) == s.cas_func { continue; }
                if op == 0x10 || op == 0x11 || op == 0x40 || op == 0xFC0A || op == 0xFC0B { has = true; break; }
            }
            r = s.ranges[r].next;
        }
        if has { own_call[b] = true; framed[b] = true; s.work.push(b); }
    }
    if s.work.len == 0 || framed[0] { return; }
    while s.work.len > 0 {
        let b = s.work[s.work.len - 1];
        s.work.pop();
        for k in 0..ssa_succ_count(s, b) {
            let t = ssa_succ(s, b, k);
            if t >= 0 && !framed[t] { framed[t] = true; s.work.push(t); }
        }
    }
    // Depth of acyclic call-free return epilogue starting at each framed block (1 = SO_RET, 2..3 = JUMP/BRANCH -> epilogue).
    var depth: i32[>..] = [];
    depth.resize(nb, 0);
    var i = s.order.len;
    while i > 0 {
        i -= 1;
        let b = s.order[i];
        if !framed[b] || own_call[b] || s.blocks[b].loop_start { continue; }
        let term = s.blocks[b].term;
        if term != SO_RET && term != SO_JUMP && term != SO_BRANCH { continue; }
        if ssa_ret_size(s, m, b, 32) > 32 { continue; }
        if term == SO_RET { depth[b] = 1; continue; }
        var best: i32 = 0;
        let n = ssa_succ_count(s, b);
        for k in 0..n {
            let t = ssa_succ(s, b, k);
            if t >= 0 && t < nb && depth[t] > 0 && depth[t] < 5 && s.blocks[t].rpo > s.blocks[b].rpo {
                let d = depth[t] + 1;
                if best == 0 || d < best { best = d; }
            }
        }
        depth[b] = best;
    }
    var bare_copy: i64[>..] = [];
    bare_copy.resize(nb, -1);
    var added: f64[>..] = [];
    added.resize(nb, 0.0);
    let min_multi = if s.blocks[0].count > 0.0 { s.blocks[0].count * 0.05 } else { 0.0 };
    for b in s.order {
        if framed[b] { continue; }
        let n = ssa_succ_count(s, b);
        for k in 0..n {
            let t = ssa_succ(s, b, k);
            if t < 0 || t >= nb || !framed[t] || depth[t] == 0 { continue; }
            let flow = max(ssa_flow(s, b, k), 0.0);
            if depth[t] > 1 && s.blocks[0].count > 0.0 && flow < min_multi { continue; }
            if bare_copy[t] < 0 {
                let c = ssa_new_block(s, s.blocks[t].h, s.blocks[t].moved);
                s.blocks[c].count = if s.blocks[t].count >= 0.0 { 0.0 } else { -1.0 };
                if s.blocks[t].first >= 0 { ssa_append(s, c, t); }
                else {
                    s.blocks[c].term = s.blocks[t].term;
                    s.blocks[c].s0 = s.blocks[t].s0;
                    s.blocks[c].s1 = s.blocks[t].s1;
                    s.blocks[c].share = s.blocks[t].share;
                    s.blocks[c].out = s.blocks[t].out;
                }
                bare_copy[t] = c;
            }
            added[t] += flow;
            ssa_set_succ(s, b, k, bare_copy[t]);
        }
    }
    for t in s.order {
        let c = bare_copy[t];
        if c < 0 { continue; }
        let f = added[t];
        if s.blocks[t].count >= 0.0 {
            s.blocks[c].count = f;
            s.blocks[t].count = max(s.blocks[t].count - f, 0.0);
        }
        let n = ssa_succ_count(s, c);
        for k in 0..n {
            let u = ssa_succ(s, c, k);
            if u < 0 || u >= nb || !framed[u] || depth[u] == 0 || s.blocks[u].rpo <= s.blocks[t].rpo { continue; }
            if bare_copy[u] < 0 {
                let cu = ssa_new_block(s, s.blocks[u].h, s.blocks[u].moved);
                s.blocks[cu].count = if s.blocks[u].count >= 0.0 { 0.0 } else { -1.0 };
                if s.blocks[u].first >= 0 { ssa_append(s, cu, u); }
                else {
                    s.blocks[cu].term = s.blocks[u].term;
                    s.blocks[cu].s0 = s.blocks[u].s0;
                    s.blocks[cu].s1 = s.blocks[u].s1;
                    s.blocks[cu].share = s.blocks[u].share;
                    s.blocks[cu].out = s.blocks[u].out;
                }
                bare_copy[u] = cu;
            }
            let uf = if s.blocks[c].term == SO_BRANCH { f * (if k == 0 { s.blocks[c].share } else { 1.0 - s.blocks[c].share }) } else { f };
            added[u] += uf;
            ssa_set_succ(s, c, k, bare_copy[u]);
        }
    }
}

// Repeats the body of a short loop without other branches, so that fewer jumps are taken. Each copy can leave the loop.
fn ssa_unroll(s: Ssa&, m: const wdec::Module&, b: i64) {
    if s.blocks[b].term != SO_BRANCH { return; }
    var side: i64 = -1;
    for k in 0..2 {
        var t = ssa_succ(s, b, k);
        for _ in 0..4 {
            if t == b || s.blocks[t].term != SO_JUMP || s.blocks[t].first >= 0 { break; }
            t = s.blocks[t].s0;
        }
        if t == b { side = k; }
    }
    if side < 0 { return; }
    var size: i64 = 0;
    var r = s.blocks[b].first;
    while r >= 0 {
        size += s.ranges[r].to - s.ranges[r].from;
        for ip in s.ranges[r].from..s.ranges[r].to { if m.insns[ip].opcode == 0x10 || m.insns[ip].opcode == 0x11 { return; } }
        if size > SSA_UNROLL { return; }
        r = s.ranges[r].next;
    }
    let back = ssa_succ(s, b, side);
    // Each copy runs as often as the one before it goes on.
    let on = if side == 0 { s.blocks[b].share } else { 1.0 - s.blocks[b].share };
    if s.blocks[b].count >= 0.0 { s.blocks[b].count = s.blocks[b].count / (1.0 + on + on * on + on * on * on); }
    var last = b;
    for _ in 0..3 {
        let copy = ssa_new_block(s, s.blocks[b].h, s.blocks[b].moved);
        ssa_append(s, copy, b);
        s.blocks[copy].count = if s.blocks[b].count >= 0.0 { s.blocks[last].count * on } else { -1.0 };
        ssa_set_succ(s, copy, side, back);
        ssa_set_succ(s, last, side, copy);
        last = copy;
    }
}

// ---- Order, dominators, loops, frequencies ----

inline fn ssa_succ_count(s: const Ssa&, b: i64) -> i64 {
    let t = s.blocks[b].term;
    if t == SO_JUMP { return 1; }
    if t == SO_BRANCH { return 2; }
    if t == SO_TABLE { return s.blocks[b].table_len; }
    return 0;
}

inline fn ssa_succ(s: const Ssa&, b: i64, k: i64) -> i64 {
    if s.blocks[b].term == SO_TABLE { return s.table_pool[s.blocks[b].table + k]; }
    return if k == 0 { s.blocks[b].s0 } else { s.blocks[b].s1 };
}

fn ssa_set_succ(s: Ssa&, b: i64, k: i64, t: i64) {
    if s.blocks[b].term == SO_TABLE { s.table_pool[s.blocks[b].table + k] = t; }
    else if k == 0 { s.blocks[b].s0 = t; }
    else { s.blocks[b].s1 = t; }
}

// Finds the blocks that can be reached, in reverse postorder.
fn ssa_order(s: Ssa&, collapse: bool = true) {
    s.order.clear();
    s.work.clear();
    for b in 0..s.blocks.len {
        s.blocks[b].rpo = -1;
        s.blocks[b].preds = 0;
        if !collapse || s.blocks[b].term != SO_TABLE { continue; }
        let t = ssa_succ(s, b, 0);
        var only = true;
        for k in 1..s.blocks[b].table_len { if ssa_succ(s, b, k) != t { only = false; break; } }
        if only { s.blocks[b].term = SO_JUMP; s.blocks[b].s0 = t; }
    }
    s.seen.clear();
    s.seen.resize(s.blocks.len, 0);
    s.work.push(0);
    s.work.push(0);
    s.seen[0] = 1;
    while s.work.len > 0 {
        let k = s.work[s.work.len - 1];
        let b = s.work[s.work.len - 2];
        let n = ssa_succ_count(s, b);
        if k < n {
            s.work[s.work.len - 1] = k + 1;
            let t = ssa_succ(s, b, n - 1 - k);
            if s.seen[t] == 0 { s.seen[t] = 1; s.work.push(t); s.work.push(0); }
        } else {
            s.work.pop();
            s.work.pop();
            s.order.push(b);
        }
    }
    let n = s.order.len;
    for i in 0..n / 2 { let t = s.order[i]; s.order[i] = s.order[n - 1 - i]; s.order[n - 1 - i] = t; }
    for i in 0..n { s.blocks[s.order[i]].rpo = i; }
}

fn ssa_analyze(s: Ssa&) -> bool {
    ssa_order(s);
    // A block between two blocks where the first has several successors and the
    // second several predecessors gives moves on that edge a place.
    for b in s.order {
        let n = ssa_succ_count(s, b);
        for k in 0..n {
            let t = ssa_succ(s, b, k);
            var again = false;
            for j in 0..k { if ssa_succ(s, b, j) == t { again = true; } }
            if !again || s.blocks[b].term == SO_BRANCH { s.blocks[t].preds += 1; }
        }
    }
    let count = s.order.len;
    for i in 0..count {
        let b = s.order[i];
        let n = ssa_succ_count(s, b);
        if n < 2 { continue; }
        for k in 0..n {
            let t = ssa_succ(s, b, k);
            if s.blocks[t].preds < 2 { continue; }
            let flow = ssa_flow(s, b, k);
            let e = ssa_new_block(s, s.blocks[t].h, s.blocks[t].moved);
            s.blocks[e].count = flow;
            s.blocks[e].term = SO_JUMP;
            s.blocks[e].s0 = t;
            s.blocks[e].out = s.blocks[t].h;
            for j in k..n { if (j == k || s.blocks[b].term == SO_TABLE) && ssa_succ(s, b, j) == t { ssa_set_succ(s, b, j, e); } }
        }
    }
    ssa_order(s);
    // Predecessors.
    s.pred_pool.clear();
    for b in s.order { ssa_count_preds(s, b, false); }
    var total: i64 = 0;
    for b in s.order { s.blocks[b].pred = total; total += s.blocks[b].preds; s.blocks[b].preds = 0; }
    s.pred_pool.resize(total, -1);
    for b in s.order { ssa_count_preds(s, b, true); }
    // Dominators.
    s.blocks[0].idom = 0;
    var changed = true;
    while changed {
        changed = false;
        for i in 1..s.order.len {
            let b = s.order[i];
            var d: i64 = -1;
            for k in 0..s.blocks[b].preds {
                let p = s.pred_pool[s.blocks[b].pred + k];
                if s.blocks[p].idom < 0 { continue; }
                if d < 0 { d = p; continue; }
                var x = p;
                while x != d {
                    while s.blocks[x].rpo > s.blocks[d].rpo { x = s.blocks[x].idom; }
                    while s.blocks[d].rpo > s.blocks[x].rpo { d = s.blocks[d].idom; }
                }
            }
            if s.blocks[b].idom != d { s.blocks[b].idom = d; changed = true; }
        }
    }
    // Numbers of a walk over the dominator tree. dom_out first counts blocks below.
    var r = s.order.len - 1;
    for b in s.order { s.blocks[b].dom_out = 1; }
    while r > 0 { let b = s.order[r]; s.blocks[s.blocks[b].idom].dom_out += s.blocks[b].dom_out; r -= 1; }
    s.marks.clear();
    s.marks.resize(s.blocks.len, 0);
    for b in s.order {
        // marks holds the next free number below each here.
        let start = if b == 0 { 0 } else { s.marks[s.blocks[b].idom] };
        if b != 0 { s.marks[s.blocks[b].idom] = start + s.blocks[b].dom_out; }
        s.blocks[b].dom_in = start;
        s.marks[b] = start + 1;
        s.blocks[b].dom_out = start + s.blocks[b].dom_out;
    }
    // Loops, outer ones first.
    s.body_pool.clear();
    s.marks.clear();
    s.marks.resize(s.blocks.len, -1);
    for b in s.order {
        let start = s.body_pool.len;
        for k in 0..s.blocks[b].preds {
            let p = s.pred_pool[s.blocks[b].pred + k];
            if s.blocks[p].rpo < s.blocks[b].rpo { continue; }
            if !ssa_dominates(s, b, p) { return false; }
            if s.marks[p] != b { s.marks[p] = b; s.body_pool.push(p); }
        }
        if s.body_pool.len == start { continue; }
        if s.marks[b] != b { s.marks[b] = b; s.body_pool.push(b); }
        var i = start;
        while i < s.body_pool.len {
            let x = s.body_pool[i];
            i += 1;
            if x == b { continue; }
            for k in 0..s.blocks[x].preds {
                let p = s.pred_pool[s.blocks[x].pred + k];
                if s.marks[p] != b { s.marks[p] = b; s.body_pool.push(p); }
            }
        }
        s.blocks[b].body = start;
        s.blocks[b].body_len = s.body_pool.len - start;
        s.blocks[b].outer = s.blocks[b].header;
        for k in start..s.body_pool.len { s.blocks[s.body_pool[k]].header = b; s.blocks[s.body_pool[k]].depth += 1; }
    }
    // Frequencies. Blocks that lead to a trap count as never executed.
    r = s.order.len - 1;
    while r >= 0 {
        let b = s.order[r];
        let n = ssa_succ_count(s, b);
        var cold = s.blocks[b].term == SO_TRAP || n > 0;
        for k in 0..n {
            let t = ssa_succ(s, b, k);
            if s.blocks[t].rpo <= r || !s.blocks[t].cold { cold = false; }
        }
        s.blocks[b].cold = cold;
        r -= 1;
    }
    for b in s.order { s.blocks[b].freq = 0.0; }
    s.blocks[0].freq = 1.0;
    for b in s.order {
        if s.blocks[b].body_len > 0 { s.blocks[b].freq = s.blocks[b].freq * 8.0; }
        let f = s.blocks[b].freq;
        let n = ssa_succ_count(s, b);
        for k in 0..n {
            let t = ssa_succ(s, b, k);
            if s.blocks[t].rpo <= s.blocks[b].rpo { continue; }
            var share = 1.0 / (n as f64);
            if n == 2 {
                let o = ssa_succ(s, b, 1 - k);
                if s.blocks[t].cold { share = 0.0005; }
                else if s.blocks[o].cold { share = 0.9995; }
                else if s.blocks[b].header >= 0 {
                    let here = ssa_inside(s, t, s.blocks[b].header);
                    let there = ssa_inside(s, o, s.blocks[b].header);
                    if here && !there { share = 0.875; }
                    else if there && !here { share = 0.125; }
                }
            }
            s.blocks[t].freq += f * share;
        }
    }
    return true;
}

fn ssa_count_preds(s: Ssa&, b: i64, record: bool) {
    let n = ssa_succ_count(s, b);
    for k in 0..n {
        let t = ssa_succ(s, b, k);
        var again = false;
        for j in 0..k { if ssa_succ(s, b, j) == t { again = true; } }
        if again { continue; }
        if record { s.pred_pool[s.blocks[t].pred + s.blocks[t].preds] = b; }
        s.blocks[t].preds += 1;
    }
}

inline fn ssa_dominates(s: const Ssa&, a: i64, b: i64) -> bool {
    return s.blocks[a].dom_in <= s.blocks[b].dom_in && s.blocks[b].dom_in < s.blocks[a].dom_out;
}

fn ssa_inside(s: const Ssa&, b: i64, header: i64) -> bool {
    var h = s.blocks[b].header;
    while h >= 0 { if h == header { return true; } h = s.blocks[h].outer; }
    return false;
}

// ---- Values ----

inline fn ssa_find(s: const Ssa&, v: i64) -> i64 {
    var x = v;
    while s.values[x].same >= 0 { x = s.values[x].same; }
    return x;
}

inline fn ssa_is_const(s: const Ssa&, v: i64) -> bool { return s.values[v].op == SO_CONST; }

fn ssa_mix(op: u16, ty: u8, scale: u8, a: i64, b: i64, c: i64, imm: u64) -> u64 {
    var h = (op as u64) * 0x9E3779B97F4A7C15 ^ (ty as u64) << 8 ^ (scale as u64) << 12;
    h = (h ^ a as! u64) * 0xff51afd7ed558ccd;
    h = (h ^ h >> 32 ^ b as! u64) * 0xc4ceb9fe1a85ec53;
    h = (h ^ h >> 29 ^ imm ^ ((c + 1) as! u64) << 40) * 0x9E3779B97F4A7C15;
    return h ^ h >> 32;
}

// The value of a pure operation, from an earlier place that is always passed if there is one.
fn ssa_pure(s: Ssa&, op: u16, ty: u8, zero: bool, a: i64, b: i64, imm: u64, scale: u8 = 0, c: i64 = -1) -> i64 {
    let slot = (ssa_mix(op, ty, scale, a, b, c, imm) & ((s.heads.len - 1) as u64)) as i64;
    var v = s.heads[slot];
    while v >= 0 {
        let x = s.values[v];
        if x.op == op && x.a == a && x.b == b && x.c == c && x.imm == imm && x.ty == ty && x.scale == scale
            && (op == SO_CONST || ssa_dominates(s, x.bb, s.current)) { return v; }
        v = x.next;
    }
    let id = s.values.len;
    s.values.push(SsaValue { op: op, ty: ty, zero: zero, scale: scale, a: a as! i32, b: b as! i32, c: c as! i32, imm: imm, bb: s.current as! i32, next: s.heads[slot] as! i32, .. });
    s.heads[slot] = id;
    if op != SO_CONST { s.list.push(id); }
    return id;
}

fn ssa_const(s: Ssa&, x: u64) -> i64 { return ssa_pure(s, SO_CONST, ST_INT, x >> 32 == 0, -1, -1, x); }

// The place of the upper half of a vector constant. Zero has the first one.
fn ssa_wide(s: Ssa&, x: u64) -> i64 {
    for w, i in s.wides { if w == x { return i; } }
    s.wides.push(x);
    return s.wides.len - 1;
}

fn ssa_add_value(s: Ssa&, v: SsaValue) -> i64 {
    let id = s.values.len;
    s.values.push(v);
    s.values[id].bb = s.current as! i32;
    s.list.push(id);
    return id;
}

// ---- Definitions of variables: locals, then slots of the operand stack ----

inline fn ssa_lookup(s: const Ssa&, b: i64, variable: i64) -> i64 {
    if s.def_row > 0 { return s.def_table[b * s.def_row + variable] - 1; }
    return ssa_lookup_key(s, b, variable);
}

inline fn ssa_define(s: Ssa&, b: i64, variable: i64, v: i64) {
    if s.def_row > 0 { s.def_table[b * s.def_row + variable] = (v + 1) as! i32; }
    else { ssa_add_key(s, b, variable, v); }
}

// Makes room for the definitions of the function.
fn ssa_clear_definitions(s: Ssa&, size: i64) {
    var row: i64 = 0;
    for b in s.blocks { row = max(row, max(b.h, b.out)); }
    row += s.locals;
    s.def_row = if row * s.blocks.len <= SSA_TABLE { row } else { 0 };
    s.def_table.clear();
    s.def_table.resize(s.def_row * s.blocks.len, 0);
    s.defs = 0;
    s.def_keys.clear();
    s.def_values.clear();
    if s.def_row > 0 { return; }
    s.def_keys.resize(size, 0);
    s.def_values.resize(size, -1);
}

fn ssa_lookup_key(s: const Ssa&, b: i64, variable: i64) -> i64 {
    let key = ((b as u64) << 32 | variable as u64) + 1;
    let mask = (s.def_keys.len - 1) as u64;
    var at = (key * 0x9E3779B97F4A7C15 >> 36) & mask;
    while s.def_keys[at as i64] != 0 {
        if s.def_keys[at as i64] == key { return s.def_values[at as i64]; }
        at = (at + 1) & mask;
    }
    return -1;
}

fn ssa_add_key(s: Ssa&, b: i64, variable: i64, v: i64) {
    if s.defs * 2 >= s.def_keys.len {
        var keys: u64[>..] = [];
        var values: i64[>..] = [];
        keys.append(s.def_keys);
        values.append(s.def_values);
        let size = s.def_keys.len * 2;
        s.def_keys.clear();
        s.def_keys.resize(size, 0);
        s.def_values.resize(size, -1);
        s.defs = 0;
        for k, i in keys { if k != 0 { ssa_define_key(s, k, values[i]); } }
    }
    ssa_define_key(s, ((b as u64) << 32 | variable as u64) + 1, v);
}

fn ssa_define_key(s: Ssa&, key: u64, v: i64) {
    let mask = (s.def_keys.len - 1) as u64;
    var at = (key * 0x9E3779B97F4A7C15 >> 36) & mask;
    while s.def_keys[at as i64] != 0 && s.def_keys[at as i64] != key { at = (at + 1) & mask; }
    if s.def_keys[at as i64] == 0 { s.def_keys[at as i64] = key; s.defs += 1; }
    s.def_values[at as i64] = v;
}

// The variable that b's predecessor p calls `variable`.
inline fn ssa_translate(s: const Ssa&, p: i64, b: i64, variable: i64) -> i64 {
    if variable < s.locals { return variable; }
    let i = variable - s.locals;
    let kept = s.blocks[b].h - s.blocks[b].moved;
    if i < kept { return variable; }
    return s.locals + s.blocks[p].out - s.blocks[b].moved + i - kept;
}

fn ssa_reaches(s: const Ssa&, p: i64, b: i64) -> bool {
    if !s.blocks[p].reached { return false; }
    for k in 0..ssa_succ_count(s, p) { if ssa_succ(s, p, k) == b { return true; } }
    return false;
}

fn ssa_new_phi(s: Ssa&, b: i64, variable: i64) -> i64 {
    let id = s.values.len;
    let args = s.args.len;
    let n = s.blocks[b].preds;
    for _ in 0..n { s.args.push(-1); }
    var ty = ST_INT;
    var zero = false;
    if variable < s.locals {
        zero = s.kinds[variable] == 4;
        if !zero { ty = s.kinds[variable]; }
    }
    s.values.push(SsaValue { op: SO_PHI, ty: ty, zero: zero, a: args as! i32, b: n as! i32, imm: variable as u64, bb: b as! i32, next: s.blocks[b].phis as! i32, .. });
    s.blocks[b].phis = id;
    return id;
}

inline fn ssa_read(s: Ssa&, b: i64, variable: i64) -> i64 {
    let known = ssa_lookup(s, b, variable);
    return if known >= 0 { known } else { ssa_search(s, b, variable) };
}

recursive fn ssa_search(s: Ssa&, b: i64, variable: i64) -> i64 {
    if s.blocks[b].only >= 0 && variable < s.locals {
        var p = s.blocks[b].only;
        var v = ssa_lookup(s, p, variable);
        while v < 0 && s.blocks[p].only >= 0 { p = s.blocks[p].only; v = ssa_lookup(s, p, variable); }
        if v < 0 { v = ssa_search(s, p, variable); }
        var at = b;
        while at != p { ssa_define(s, at, variable, v); at = s.blocks[at].only; }
        return v;
    }
    if b == 0 {
        let k = if variable < s.locals { s.kinds[variable] } else { 0 };
        let zero = ssa_pure(s, SO_CONST, if k == 4 { ST_INT } else { k }, k == 4 || k == 0, -1, if k == ST_V128 { 0 } else { -1 }, 0);
        ssa_define(s, b, variable, zero);
        return zero;
    }
    // Leave a function to the other generator rather than run out of stack.
    if s.depth > SSA_DEPTH || s.failed { s.failed = true; return ssa_const(s, 0); }
    s.depth += 1;
    let first = s.blocks[b].pred;
    let n = s.blocks[b].preds;
    var v: i64 = -1;
    var same = true;
    var args: i64[8] = [-1; 8];
    for k in 0..n {
        if !s.pred_live[first + k] { continue; }
        let p = s.pred_pool[first + k];
        let there = ssa_translate(s, p, b, variable);
        var x = ssa_lookup(s, p, there);
        if x < 0 { x = ssa_search(s, p, there); }
        if k < 8 { args[k] = x; }
        if v < 0 { v = x; } else if v != x { same = false; }
    }
    if same {
        s.depth -= 1;
        ssa_define(s, b, variable, v);
        return v;
    }
    let phi = ssa_new_phi(s, b, variable);
    ssa_define(s, b, variable, phi);
    var zero = true;
    for k in 0..n {
        if !s.pred_live[first + k] { continue; }
        let p = s.pred_pool[first + k];
        let x = if k < 8 { args[k] } else { ssa_lookup(s, p, ssa_translate(s, p, b, variable)) };
        s.args[s.values[phi].a + k] = x;
        if !s.values[x].zero { zero = false; }
        if variable >= s.locals { s.values[phi].ty = s.values[x].ty; }
    }
    s.depth -= 1;
    if s.blocks[b].body_len > 0 { s.work.push(phi); }
    else if variable >= s.locals { s.values[phi].zero = zero; }
    return phi;
}

fn ssa_pop(s: Ssa&) -> i64 {
    let i = s.stack.len - 1;
    let v = s.stack[i];
    s.stack.pop();
    if v >= 0 { return v; }
    return ssa_read(s, s.current, s.locals + i);
}

// ---- Arithmetic ----

// Whether an operation gives 0 or 1 and can leave it in the flags instead.
fn ssa_compares(op: u16) -> bool { return op >= 0x45 && op <= 0x66 || ssa_tests(op); }

// The tests of a whole vector.
fn ssa_tests(op: u16) -> bool { return op == 0xFD53 || op == 0xFD63 || op == 0xFD83 || op == 0xFDA3 || op == 0xFDC3; }

// An operand of which only the lower 32 bits matter.
fn ssa_low(s: Ssa&, v: i64) -> i64 {
    var x = v;
    while s.values[x].op == 0xA7 { x = s.values[x].a; }
    return x;
}

fn ssa_signed(w32: bool, x: u64) -> i64 { return if w32 { (x as! u32) as! i32 as i64 } else { x as! i64 }; }

fn ssa_fold(op: u16, a: u64, b: u64) -> bool, u64 {
    let w32 = op >= 0x6A && op <= 0x78 || op >= 0x46 && op <= 0x4F;
    if op >= 0x46 && op <= 0x4F || op >= 0x51 && op <= 0x5A {
        let k = if w32 { op - 0x46 } else { op - 0x51 };
        let x = if w32 { a & 0xFFFFFFFF } else { a };
        let y = if w32 { b & 0xFFFFFFFF } else { b };
        let i = ssa_signed(w32, a);
        let j = ssa_signed(w32, b);
        let r = if k == 0 { x == y } else if k == 1 { x != y } else if k == 2 { i < j } else if k == 3 { x < y }
            else if k == 4 { i > j } else if k == 5 { x > y } else if k == 6 { i <= j } else if k == 7 { x <= y }
            else if k == 8 { i >= j } else { x >= y };
        return true, if r { 1 } else { 0 };
    }
    let k = if w32 { op - 0x6A } else { op - 0x7C };
    let width: u64 = if w32 { 32 } else { 64 };
    let x = if w32 { a & 0xFFFFFFFF } else { a };
    let y = if w32 { b & 0xFFFFFFFF } else { b };
    let n = (y % width) as! u32;
    var r: u64 = 0;
    if k == 0 { r = x + y; } else if k == 1 { r = x - y; } else if k == 2 { r = x * y; }
    else if k == 7 { r = x & y; } else if k == 8 { r = x | y; } else if k == 9 { r = x ^ y; }
    else if k == 10 { r = x << n; }
    else if k == 11 { r = (ssa_signed(w32, x) >> n) as! u64; }
    else if k == 12 { r = x >> n; }
    else { return false, 0; }
    return true, if w32 { r & 0xFFFFFFFF } else { r };
}

// The comparison with its operands exchanged.
fn ssa_mirror(op: u16) -> u16 {
    let base: u16 = if op >= 0x51 { 0x51 } else { 0x46 };
    let k = op - base;
    if k < 2 { return op; }
    if k == 2 { return base + 4; }
    if k == 3 { return base + 5; }
    if k == 4 { return base + 2; }
    if k == 5 { return base + 3; }
    if k == 6 { return base + 8; }
    if k == 7 { return base + 9; }
    if k == 8 { return base + 6; }
    return base + 7;
}

// The comparison that holds when this one of integers does not.
fn ssa_opposite(op: u16) -> u16 {
    let base: u16 = if op >= 0x51 { 0x51 } else { 0x46 };
    let k = op - base;
    if k == 0 { return base + 1; }
    if k == 1 { return base; }
    if k == 2 { return base + 8; }
    if k == 3 { return base + 9; }
    if k == 4 { return base + 6; }
    if k == 5 { return base + 7; }
    if k == 6 { return base + 4; }
    if k == 7 { return base + 5; }
    if k == 8 { return base + 2; }
    return base + 3;
}

// Whether two SSA values are the same value (or equal constants at width w32).
inline fn ssa_same_val(s: const Ssa&, u: i64, w: i64, w32: bool) -> bool {
    if u == w { return true; }
    if !ssa_is_const(s, u) || !ssa_is_const(s, w) { return false; }
    let a = s.values[u].imm;
    let b = s.values[w].imm;
    return if w32 { (a & 0xFFFFFFFF) == (b & 0xFFFFFFFF) } else { a == b };
}

// If v is a min/max SO_SELECT of two values one of which equals target at width w32, returns the
// comparison kind (6=le_s, 7=le_u, 8=ge_s, 9=ge_u) guaranteed for (v, target), else -1.
fn ssa_select_bound_kind(s: const Ssa&, v: i64, target: i64, w32: bool) -> i64 {
    let sv = s.values[v];
    if sv.op != SO_SELECT || sv.c < 0 { return -1; }
    let base: u16 = if w32 { 0x46 } else { 0x51 };
    let cv = s.values[sv.c];
    if cv.op < base + 2 || cv.op > base + 9 { return -1; }
    let sx = if w32 { ssa_low(s, sv.a) } else { sv.a };
    let sy = if w32 { ssa_low(s, sv.b) } else { sv.b };
    if !ssa_same_val(s, target, sx, w32) && !ssa_same_val(s, target, sy, w32) { return -1; }
    var ck: i64 = -1;
    if ssa_same_val(s, cv.a, sx, w32) && ssa_same_val(s, cv.b, sy, w32) { ck = (cv.op - base) as i64; }
    else if ssa_same_val(s, cv.a, sy, w32) && ssa_same_val(s, cv.b, sx, w32) { ck = (ssa_mirror(cv.op) - base) as i64; }
    if ck == 2 || ck == 6 { return 6; } // min_s -> v <=_s sx, sy
    if ck == 3 || ck == 7 { return 7; } // min_u -> v <=_u sx, sy
    if ck == 4 || ck == 8 { return 8; } // max_s -> v >=_s sx, sy
    if ck == 5 || ck == 9 { return 9; } // max_u -> v >=_u sx, sy
    return -1;
}

fn ssa_compare(s: Ssa&, o: u16, x: i64, y: i64) -> i64 {
    var op = o;
    var a = x;
    var b = y;
    if op < 0x51 { a = ssa_low(s, a); b = ssa_low(s, b); }
    if ssa_is_const(s, a) && ssa_is_const(s, b) {
        let _, r = ssa_fold(op, s.values[a].imm, s.values[b].imm);
        return ssa_const(s, r);
    }
    if op >= 0x51 && s.values[a].zero && s.values[b].zero {
        // Both are below 2^32, so an unsigned comparison of 32 bits decides.
        var k = op - 0x51;
        if k == 2 || k == 4 || k == 6 || k == 8 { k += 1; }
        op = 0x46 + k;
    }
    if ssa_is_const(s, a) { let t = a; a = b; b = t; op = ssa_mirror(op); }
    let w32 = op < 0x51;
    if ssa_is_const(s, b) {
        let base: u16 = if w32 { 0x46 } else { 0x51 };
        var c = s.values[b].imm;
        if w32 { c = c & 0xFFFFFFFF; }
        var k = op - base;
        // Unsigned comparisons with 0, 1, and max_u (plus signed min_s / max_s) fold or simplify.
        let max_u: u64 = if w32 { 0xFFFFFFFF } else { ~(0 as u64) };
        let max_s: u64 = if w32 { 0x7FFFFFFF } else { 0x7FFFFFFFFFFFFFFF };
        let min_s: u64 = if w32 { 0x80000000 } else { 0x8000000000000000 };
        if c == 0 && k == 5 { k = 1; } else if c == 0 && k == 7 { k = 0; }
        else if c == 1 && k == 3 { k = 0; c = 0; } else if c == 1 && k == 9 { k = 1; c = 0; }
        else if c == 0 && k == 9 { return ssa_const(s, 1); } else if c == 0 && k == 3 { return ssa_const(s, 0); }
        else if c == max_u && k == 7 { return ssa_const(s, 1); } else if c == max_u && k == 5 { return ssa_const(s, 0); }
        else if c == max_u && k == 3 { k = 1; } else if c == max_u && k == 9 { k = 0; }
        else if c == max_s && k == 6 { return ssa_const(s, 1); } else if c == max_s && k == 4 { return ssa_const(s, 0); }
        else if c == min_s && k == 8 { return ssa_const(s, 1); } else if c == min_s && k == 2 { return ssa_const(s, 0); }
        op = base + k;
        b = ssa_const(s, c);
        let v = s.values[a];
        if c == 0 && k <= 1 && ssa_compares(v.op) {
            if k == 1 { return a; }
            if v.op < 0x5B { return ssa_pure(s, ssa_opposite(v.op), ST_INT, true, v.a, v.b, 0); }
        }
        if c == 1 && k <= 1 && ssa_compares(v.op) {
            if k == 0 { return a; }
            if v.op < 0x5B { return ssa_pure(s, ssa_opposite(v.op), ST_INT, true, v.a, v.b, 0); }
        }
    } else if a == b {
        let k = op - (if w32 { 0x46 } else { 0x51 });
        return ssa_const(s, if k == 0 || k >= 6 { 1 } else { 0 });
    }
    let base: u16 = if w32 { 0x46 } else { 0x51 };
    let ak = ssa_select_bound_kind(s, a, b, w32);
    if ak >= 0 {
        let r = ssa_implied_pair(ak as! u16, op - base);
        if r >= 0 { return ssa_const(s, r as! u64); }
    }
    let bk = ssa_select_bound_kind(s, b, a, w32);
    if bk >= 0 {
        let r = ssa_implied_pair(bk as! u16, ssa_mirror(op) - base);
        if r >= 0 { return ssa_const(s, r as! u64); }
    }
    return ssa_pure(s, op, ST_INT, true, a, b, 0);
}

// x / c for a constant c that is not zero, as a multiplication or shifts, or -1.
recursive fn ssa_divide(s: Ssa&, x: i64, c: u64, w32: bool, signed: bool) -> i64 {
    let bits: u32 = if w32 { 32 } else { 64 };
    let base: u16 = if w32 { 0x6A } else { 0x7C };
    let by = ssa_signed(w32, c);
    if c == 1 { return ssa_same_width(s, x, w32); }
    if signed && by < 0 {
        if by == -1 || 0 - by == by || w32 && by == -2147483648 { return -1; }
        let q = ssa_divide(s, x, (0 - by) as! u64, w32, true);
        return if q < 0 { -1 } else { ssa_binary(s, base + 1, ssa_const(s, 0), q) };
    }
    var n: u32 = 0; // the bits of c - 1
    while n < 64 && (c - 1) >> n != 0 { n += 1; }
    if c & (c - 1) == 0 {
        if !signed { return ssa_binary(s, base + 12, x, ssa_const(s, n as u64)); }
        // Round towards zero.
        let sign = ssa_binary(s, base + 11, x, ssa_const(s, bits as u64 - 1));
        let more = ssa_binary(s, base + 12, sign, ssa_const(s, bits as u64 - n as u64));
        return ssa_binary(s, base + 11, ssa_binary(s, base, x, more), ssa_const(s, n as u64));
    }
    if !w32 { return -1; }
    if n == 32 { return ssa_compare(s, 0x4F, x, ssa_const(s, c)); }
    let from = if signed { ssa_pure(s, 0xAC, ST_INT, false, ssa_low(s, x), -1, 0) } else { ssa_wrap(s, x) };
    // The smallest m = 2^(32 + k) / c, rounded up, that is exact for every x.
    for k in 0..n + 1 {
        let one = (1 as u64) << (32 + k);
        let m = (one - 1) / c + 1;
        if m >> 32 != 0 { break; }
        if m * c - one > (1 as u64) << (if signed { k + 1 } else { k }) { continue; }
        let product = ssa_binary(s, 0x7E, from, ssa_const(s, m));
        if !signed { return ssa_wrap(s, ssa_binary(s, 0x88, product, ssa_const(s, 32 + k as u64))); }
        let q = ssa_binary(s, 0x87, product, ssa_const(s, 32 + k as u64));
        return ssa_binary(s, 0x6A, ssa_wrap(s, q), ssa_binary(s, 0x76, ssa_low(s, x), ssa_const(s, 31)));
    }
    if signed { return -1; }
    // m has 33 bits. Its top bit adds x itself.
    let one = (1 as u64) << (32 + n);
    let m = (one - 1) / c + 1;
    let high = ssa_binary(s, 0x88, ssa_binary(s, 0x7E, from, ssa_const(s, m & 0xFFFFFFFF)), ssa_const(s, 32));
    return ssa_wrap(s, ssa_binary(s, 0x88, ssa_binary(s, 0x7C, high, from), ssa_const(s, n as u64)));
}

// A division or its remainder without a division instruction, or -1.
fn ssa_divided(s: Ssa&, op: u16, x: i64, y: i64) -> i64 {
    let w32 = op <= 0x78;
    let base: u16 = if w32 { 0x6A } else { 0x7C };
    let k = op - base;
    var c = s.values[y].imm;
    if w32 { c = c & 0xFFFFFFFF; }
    if c == 0 { return -1; }
    if k == 6 && c & (c - 1) == 0 { return ssa_binary(s, base + 7, x, ssa_const(s, c - 1)); }
    let q = ssa_divide(s, x, c, w32, k == 3 || k == 5);
    if q < 0 || k <= 4 { return q; }
    return ssa_binary(s, base + 1, x, ssa_binary(s, base + 2, q, ssa_const(s, c)));
}

// What an operation with a constant is applied to, or -1.
fn ssa_under(s: const Ssa&, v: i64, op: u16, c: u64) -> i64 {
    let x = s.values[v];
    return if x.op == op && ssa_is_const(s, x.b) && s.values[x.b].imm == c { x.a } else { -1 };
}

// Whether v is x with neighbouring parts of n bits exchanged, where mask has the lower part of each pair. Gives x or -1.
fn ssa_exchanged(s: const Ssa&, v: i64, n: u64, mask: u64) -> i64 {
    let w = s.values[v];
    if w.op != 0x84 { return -1; }
    for side in 0..2 {
        let up = ssa_under(s, if side == 0 { w.a } else { w.b }, 0x86, n);
        let down = ssa_under(s, if side == 0 { w.b } else { w.a }, 0x83, mask);
        if up < 0 || down < 0 { continue; }
        let x = ssa_under(s, up, 0x83, mask);
        if x >= 0 && x == ssa_under(s, down, 0x88, n) { return x; }
    }
    return -1;
}

// The number that an operation turns around, in the ways that goosew writes that, or -1.
fn ssa_reversed(s: const Ssa&, op: u16, a: i64, b: i64) -> i64 {
    if op == 0x72 {
        for side in 0..2 {
            let p = ssa_under(s, if side == 0 { a } else { b }, 0x77, 24);
            let q = ssa_under(s, if side == 0 { b } else { a }, 0x77, 8);
            if p < 0 || q < 0 { continue; }
            let x = ssa_under(s, p, 0x71, 0x00FF00FF);
            if x >= 0 && x == ssa_under(s, q, 0x71, 0xFF00FF00) { return x; }
        }
    } else if op == 0x89 && ssa_is_const(s, b) && s.values[b].imm == 32 {
        let x = ssa_exchanged(s, a, 16, 0x0000FFFF0000FFFF);
        if x >= 0 { return ssa_exchanged(s, x, 8, 0x00FF00FF00FF00FF); }
    }
    return -1;
}

// The number of 16 bits whose two bytes `a | b` exchanges, or -1.
fn ssa_exchanged16(s: const Ssa&, a: i64, b: i64) -> i64 {
    for side in 0..2 {
        let up = ssa_under(s, if side == 0 { a } else { b }, 0x74, 8);
        let x = ssa_under(s, if side == 0 { b } else { a }, 0x76, 8);
        if up < 0 || x < 0 || ssa_under(s, up, 0x71, 255) != x { continue; }
        if s.values[x].op == 0x2F || s.values[x].op == 0x33 { return x; }
    }
    return -1;
}

// a - b where one contains the other, such as the length of data[at..at + 64], or -1.
fn ssa_difference(s: Ssa&, add: u16, a: i64, b: i64) -> i64 {
    if a == b { return ssa_const(s, 0); }
    let x = s.values[a];
    if x.op == add {
        if x.a == b { return x.b; }
        if x.b == b { return x.a; }
    }
    let y = s.values[b];
    let of_x = if x.op == add && ssa_is_const(s, x.b) { x.a } else { a };
    let of_y = if y.op == add && ssa_is_const(s, y.b) { y.a } else { b };
    if of_x != of_y { return -1; }
    let more = if of_x == a { 0 } else { s.values[x.b].imm };
    let less = if of_y == b { 0 } else { s.values[y.b].imm };
    return ssa_const(s, if add == 0x6A { (more - less) & 0xFFFFFFFF } else { more - less });
}

// Whether a value is a sum of something and a constant.
inline fn ssa_moves_out(s: const Ssa&, v: i64) -> bool { return s.values[v].op == 0x7C && ssa_is_const(s, s.values[v].b); }

recursive fn ssa_binary(s: Ssa&, o: u16, x: i64, y: i64) -> i64 {
    var op = o;
    var a = x;
    var b = y;
    let w32 = op <= 0x78;
    if w32 { a = ssa_low(s, a); b = ssa_low(s, b); }
    let base: u16 = if w32 { 0x6A } else { 0x7C };
    let k = op - base;
    if k >= 10 && k <= 14 {
        let smask: u64 = if w32 { 31 } else { 63 };
        let and_op: u16 = if w32 { 0x71 } else { 0x83 };
        while s.values[b].op == and_op && ssa_is_const(s, s.values[b].b) && (s.values[s.values[b].b].imm & smask) == smask {
            b = s.values[b].a;
        }
    }
    if ssa_is_const(s, a) && ssa_is_const(s, b) {
        let ok, r = ssa_fold(op, s.values[a].imm, s.values[b].imm);
        if ok { return ssa_const(s, r); }
    }
    if a == b {
        if k == 1 || k == 9 { return ssa_const(s, 0); }
        if k == 7 || k == 8 { return ssa_same_width(s, a, w32); }
    }
    if ssa_is_const(s, a) && (k == 0 || k == 2 || k == 7 || k == 8 || k == 9) { let t = a; a = b; b = t; }
    if ssa_is_const(s, b) {
        var c = s.values[b].imm;
        if w32 { c = c & 0xFFFFFFFF; }
        if k == 1 { return ssa_binary(s, base, a, ssa_const(s, if w32 { (0 - c) & 0xFFFFFFFF } else { 0 - c })); }
        if c == 0 && (k <= 1 || k >= 8 && k <= 14) { return ssa_same_width(s, a, w32); }
        if c == 0 && (k == 2 || k == 7) { return ssa_const(s, 0); }
        // A turn to the right is one to the left, so that byte swaps are found in either form.
        if k == 14 { return ssa_binary(s, base + 13, a, ssa_const(s, if w32 { (32 - (c & 31)) & 31 } else { (64 - (c & 63)) & 63 })); }
        if k == 2 {
            if c == 1 { return ssa_same_width(s, a, w32); }
            if c & (c - 1) == 0 {
                var n: u64 = 0;
                while (1 as u64) << (n as u32) != c { n += 1; }
                return ssa_binary(s, base + 10, a, ssa_const(s, n));
            }
        }
        if k == 7 && !w32 && c == 0xFFFFFFFF { return ssa_wrap(s, a); }
        if k == 7 && w32 && c == 0xFFFFFFFF { return ssa_same_width(s, a, w32); }
        if k == 7 {
            let av = s.values[a];
            if (av.op == 0x2D || av.op == 0x31) && (c & 0xFF) == 0xFF { return ssa_same_width(s, a, w32); }
            if (av.op == 0x2F || av.op == 0x33) && (c & 0xFFFF) == 0xFFFF { return ssa_same_width(s, a, w32); }
            if ssa_compares(av.op) && (c & 1) == 1 { return ssa_same_width(s, a, w32); }
            if av.op == 0x76 && ssa_is_const(s, av.b) {
                let sh = (s.values[av.b].imm & 31) as u32;
                if sh > 0 {
                    let rem = ((1 as u64) << (32 - sh)) - 1;
                    if (c & rem) == rem { return ssa_same_width(s, a, w32); }
                }
            } else if av.op == 0x88 && ssa_is_const(s, av.b) {
                let sh = (s.values[av.b].imm & 63) as u32;
                if sh > 0 {
                    let rem = (~(0 as u64)) >> sh;
                    if (c & rem) == rem { return ssa_same_width(s, a, w32); }
                }
            } else if w32 && av.op == 0x83 && ssa_is_const(s, av.b) {
                let prev_m = s.values[av.b].imm & 0xFFFFFFFF;
                if (prev_m & ~c) == 0 { return ssa_wrap(s, a); }
            }
        }
        let v = s.values[a];
        if (k == 0 || k == 7 || k == 8 || k == 9) && v.op == op && ssa_is_const(s, v.b) {
            let _, r = ssa_fold(op, s.values[v.b].imm, c);
            return ssa_binary(s, op, v.a, ssa_const(s, r));
        }
        // Constants move outwards, to where an address can take them.
        if k == 10 && !w32 && v.op == 0x7C && ssa_is_const(s, v.b) {
            return ssa_binary(s, 0x7C, ssa_binary(s, op, v.a, b), ssa_const(s, s.values[v.b].imm << ((c & 63) as! u32)));
        }
        if k == 9 && c == 1 && ssa_compares(v.op) && v.op < 0x5B {
            return ssa_pure(s, ssa_opposite(if v.op == 0x45 { 0x46 } else { v.op }), ST_INT, true, v.a, v.b, 0);
        }
        if w32 && k == 7 && ssa_compares(v.op) {
            return if c & 1 != 0 { a } else { ssa_const(s, 0) };
        }
        if w32 && k == 7 && (v.op == 0x2D && (c & 0xFF) == 0xFF || v.op == 0x2F && (c & 0xFFFF) == 0xFFFF) {
            return a;
        }
        b = ssa_const(s, c);
    } else if k == 0 && !w32 && ssa_moves_out(s, a) {
        return ssa_binary(s, op, ssa_binary(s, op, s.values[a].a, b), s.values[a].b);
    } else if k == 0 && !w32 && ssa_moves_out(s, b) {
        return ssa_binary(s, op, ssa_binary(s, op, a, s.values[b].a), s.values[b].b);
    } else if a > b && (k == 0 || k == 2 || k == 7 || k == 8 || k == 9) { let t = a; a = b; b = t; }
    if k == 1 {
        let v = ssa_difference(s, base, a, b);
        if v >= 0 { return ssa_same_width(s, v, w32); }
    }
    let turned = ssa_reversed(s, op, a, b);
    if turned >= 0 {
        let v = s.values[turned];
        if v.op == SO_SWAP && v.zero == w32 { return ssa_same_width(s, v.a, w32); }
        return ssa_pure(s, SO_SWAP, ST_INT, w32, turned, -1, 0);
    }
    if op == 0x72 {
        let x = ssa_exchanged16(s, a, b);
        if x >= 0 { return ssa_binary(s, 0x76, ssa_pure(s, SO_SWAP, ST_INT, true, x, -1, 0), ssa_const(s, 16)); }
    }
    if k == 0 || k == 8 || k == 9 {
        let v = ssa_masked(s, a, b, w32);
        if v >= 0 { return v; }
    }
    let zero = w32 || k == 7 && (s.values[a].zero || s.values[b].zero) || k == 8 && s.values[a].zero && s.values[b].zero
        || k == 9 && s.values[a].zero && s.values[b].zero || k == 12 && s.values[a].zero
        || k == 12 && ssa_is_const(s, b) && s.values[b].imm % 64 >= 32;
    return ssa_pure(s, op, ST_INT, zero, a, b, 0);
}

// (p & mask) | (q & ~mask) where the mask is all zeros or all ones takes one of two values. Programs that must not
// branch on secrets write that, and this doesn't either: such a selection is always a cmov.
fn ssa_masked(s: Ssa&, a: i64, b: i64, w32: bool) -> i64 {
    let both: u16 = if w32 { 0x71 } else { 0x83 };
    let all: u64 = if w32 { 0xFFFFFFFF } else { ~(0 as u64) };
    let x = s.values[a];
    let y = s.values[b];
    if x.op != both || y.op != both { return -1; }
    for i in 0..2 {
        let m = if i == 0 { x.a } else { x.b };
        for j in 0..2 {
            let n = if j == 0 { y.a } else { y.b };
            var c: i64 = -1;
            let turned = ssa_under(s, n, both + 2, all) == m;
            if turned { c = ssa_mask_of(s, m, w32); }
            else if ssa_under(s, m, both + 2, all) == n { c = ssa_mask_of(s, n, w32); }
            if c < 0 { continue; }
            var p: i64 = if i == 0 { x.b } else { x.a };
            var q: i64 = if j == 0 { y.b } else { y.a };
            if w32 { p = ssa_wrap(s, p); q = ssa_wrap(s, q); }
            return if turned { ssa_select(s, p, q, c) } else { ssa_select(s, q, p, c) };
        }
    }
    return -1;
}

// What decides whether a mask is all ones: 0 - x for a single bit x, or -1.
fn ssa_mask_of(s: Ssa&, m: i64, w32: bool) -> i64 {
    let v = s.values[m];
    if v.op != (if w32 { 0x6B } else { 0x7D }) || !ssa_is_const(s, v.a) || s.values[v.a].imm != 0 { return -1; }
    let x = s.values[v.b];
    if ssa_compares(x.op) { return v.b; }
    if ssa_under(s, v.b, if w32 { 0x76 } else { 0x88 }, if w32 { 31 } else { 63 }) >= 0 { return v.b; }
    return if ssa_under(s, v.b, if w32 { 0x71 } else { 0x83 }, 1) >= 0 { ssa_wrap(s, v.b) } else { -1 };
}

// The value itself, or its lower half where the operation has 32 bits.
recursive fn ssa_same_width(s: Ssa&, a: i64, w32: bool) -> i64 { return if w32 { ssa_wrap(s, a) } else { a }; }

recursive fn ssa_wrap(s: Ssa&, x: i64) -> i64 {
    let v = s.values[x];
    if v.zero { return x; }
    if v.op == SO_CONST { return ssa_const(s, v.imm & 0xFFFFFFFF); }
    if v.op == 0xAC { return ssa_wrap(s, v.a); }
    // Lower halves of these depend on lower halves only.
    if v.op == 0x7C || v.op == 0x7D || v.op == 0x7E || v.op >= 0x83 && v.op <= 0x85 {
        return ssa_binary(s, v.op - 0x12, v.a, v.b);
    }
    return ssa_pure(s, 0xA7, ST_INT, true, x, -1, 0);
}

// ---- Memory ----

inline fn ssa_fits(x: i64) -> bool { return x >= -2147483648 && x <= 2147483647; }

let SSA_FAR_LIMIT: i64 = 1 << 46;
let SSA_FAR_ZERO: i64 = 1 << 30;

// What to add to the index of a memory access, if that fits into an instruction. Where R14 points beyond 2 GiB, a number
// below -SSA_FAR_ZERO / 2 stands for a place around it, -SSA_FAR_ZERO for the place itself. Such places are never next to
// the others, so the distance between two numbers says as much about an overlap as the distance between the places.
fn ssa_place(s: const Ssa&, disp: i64) -> bool, i64 {
    if s.far == 0 { return ssa_fits(disp), disp; }
    if disp >= -(1 << 28) && disp < 0x7FFF0000 { return true, disp; }
    let near = disp - s.far;
    if near >= -(1 << 29) && near < 1 << 29 { return true, near - SSA_FAR_ZERO; }
    return false, 0;
}

// Whether `more` bytes, at most 15, can be added to the displacement of an access.
fn ssa_reaches_on(s: const Ssa&, disp: i64, more: i64) -> bool {
    let to = disp + more;
    return if disp < -(SSA_FAR_ZERO / 2) { to < -(SSA_FAR_ZERO / 2) } else { ssa_fits(to) && (s.far == 0 || to < 0x7FFF0000) };
}

// Splits an address into index << scale + disp. The parts of an address of 32 bits
// can wrap around, so only its offset is apart.
fn ssa_address(s: Ssa&, address: i64, offset: u64) -> SsaAddress {
    var v = address;
    var more = offset as! i64;
    if !s.memory64 { v = ssa_wrap(s, v); }
    var fits, disp = ssa_place(s, more);
    if s.far == 0 && !fits {
        v = ssa_binary(s, 0x7C, v, ssa_const(s, offset));
        more = 0;
        disp = 0;
    }
    if s.memory64 && s.values[v].op == 0x7C && ssa_is_const(s, s.values[v].b) {
        let c = s.values[s.values[v].b].imm as! i64;
        if (ssa_fits(c) || s.far != 0 && c < SSA_FAR_LIMIT && c > -SSA_FAR_LIMIT) && more >= 0 && more < SSA_FAR_LIMIT {
            let near, all = ssa_place(s, c + more);
            if near { fits = true; disp = all; v = s.values[v].a; }
        }
    }
    if !s.memory64 && fits && s.values[v].op == 0x6A && ssa_is_const(s, s.values[v].b) {
        let c = (s.values[s.values[v].b].imm & 0xFFFFFFFF) as! i64;
        let base_a = s.values[v].a as i64;
        if c > 0 && c < 0x7FFF0000 && more >= 0 && more < SSA_FAR_LIMIT && s.values[base_a].zero {
            let near, all = ssa_place(s, c + more);
            if near {
                var no_wrap = !s.exact && !s.checks && (s.values[base_a].checked as i64) >= c;
                if !no_wrap {
                    for l in s.loads {
                        if l.op != 0x23 && l.op != 0x3F && l.scale == 0 && l.index == base_a && l.disp >= c { no_wrap = true; break; }
                    }
                }
                if !no_wrap {
                    s.tries = 16;
                    let kb = ssa_known(s, s.current, base_a, 2);
                    if kb.lo >= 0 && kb.hi + c <= 0xFFFFFFFF { no_wrap = true; }
                }
                if no_wrap { fits = true; disp = all; v = base_a; }
            }
        }
    }
    if !fits && s.far != 0 {
        v = ssa_binary(s, 0x7C, v, ssa_const(s, offset));
        more = 0;
        disp = 0;
    }
    let x = s.values[v];
    if x.op == SO_CONST {
        let c = x.imm as! i64;
        if s.far == 0 {
            if ssa_fits(c) && ssa_fits(c + disp) { return SsaAddress { disp: c + disp, .. }; }
        } else if c == 0 { return SsaAddress { disp: disp, .. }; }
        else if c > 0 && c < SSA_FAR_LIMIT && more >= 0 && more < SSA_FAR_LIMIT && v == address {
            let near, all = ssa_place(s, c + more);
            if near { return SsaAddress { disp: all, .. }; }
        }
        return SsaAddress { index: v, disp: disp, .. };
    }
    if s.memory64 && x.op == 0x86 && ssa_is_const(s, x.b) && s.values[x.b].imm <= 3 {
        return SsaAddress { index: x.a, scale: s.values[x.b].imm as! u8, disp: disp };
    }
    return SsaAddress { index: v, disp: disp, .. };
}

// An address as a value and what is added to it.
fn ssa_root(s: const Ssa&, address: i64) -> i64, i64 {
    let x = s.values[address];
    if x.op == 0x7C && ssa_is_const(s, x.b) {
        let c = s.values[x.b].imm as! i64;
        if ssa_fits(c) { return x.a, c; }
    }
    return address, 0;
}

// Stops the program if an address is not below the length of memory. The pages behind that length cannot be accessed, so
// they catch what lies up to MEM64_GUARD_TAIL above an address that passed.
recursive fn ssa_check(s: Ssa&, address: i64, offset: u64, size: i64) {
    if s.exact { ssa_check_end(s, address, (offset as! i64) + size); return; }
    if !s.checks { return; }
    if offset >= 1 << 62 { s.failed = true; return; }
    if offset + size as u64 > MEM64_GUARD_TAIL {
        // The length is far less than 2^62, so the sum of an address that passed and the offset does not wrap around.
        ssa_check(s, address, 0, size);
        ssa_check(s, ssa_binary(s, 0x7C, address, ssa_const(s, offset)), 0, size);
        return;
    }
    let reach = (offset as! i64) + size;
    let x = s.values[address];
    if x.op == SO_CONST && x.imm <= max(s.least, MEM64_GUARD_TAIL) - reach as u64 { return; }
    let root, above = ssa_root(s, address);
    // An address that is a little above one that passed cannot wrap around either.
    var k = s.values[root].checked;
    while k >= 0 {
        let known = s.values[k];
        let far = above - known.imm as! i64;
        if far >= 0 && far + reach <= MEM64_GUARD_TAIL as! i64 && ssa_dominates(s, known.bb, s.current) { return; }
        k = known.stamp;
    }
    // The same for a sum of an address that passed and a number with known bounds.
    let y = s.values[root];
    if y.op == 0x7C {
        for side in 0..2 {
            let base = if side == 0 { y.a } else { y.b };
            var known = s.values[base].checked;
            if known < 0 { continue; }
            s.tries = SSA_BOUND_STEPS;
            let more = ssa_known(s, s.current, if side == 0 { y.b } else { y.a }, 4);
            if more.lo < 0 || more.hi > MEM64_GUARD_TAIL as! i64 { continue; }
            for _ in 0..64 {
                if known < 0 { break; }
                let c = s.values[known];
                let near = above + more.lo - c.imm as! i64;
                if near >= 0 && above + more.hi - c.imm as! i64 + reach <= MEM64_GUARD_TAIL as! i64 && ssa_dominates(s, c.bb, s.current) { return; }
                known = c.stamp;
            }
        }
    }
    if ssa_low_memory(s, address, reach) { return; }
    let v = ssa_add_value(s, SsaValue { op: SO_CHECK, a: address as! i32, imm: above as! u64, stamp: s.values[root].checked, .. });
    s.values[root].checked = v as! i32;
}

const CHECK_NEAR: i64 = 64; // the most values between two checks that become one

// Stops the program if an access of a library without guard pages goes beyond memory. The address has 32 bits, so the end
// does not wrap around. Memory only grows, so what passed once passes again.
fn ssa_check_end(s: Ssa&, address: i64, reach: i64) {
    let root = ssa_wrap(s, address);
    var k = s.values[root].checked;
    while k >= 0 {
        let known = s.values[k];
        if known.imm as! i64 >= reach && ssa_dominates(s, known.bb, s.current) { return; }
        k = known.stamp;
    }
    s.tries = SSA_BOUND_STEPS;
    let x = ssa_known(s, s.current, root, 4);
    if x.lo >= 0 && x.hi + reach <= s.least as! i64 { return; }
    // If the last one of the same address is so near that nothing could be seen in between, it checks for both.
    let last = s.values[root].checked as i64;
    if last >= 0 && s.values[last].bb as i64 == s.current && s.values.len - last <= CHECK_NEAR && ssa_fits(reach) {
        var seen = false;
        for i in last + 1..s.values.len { if sink_shows(s, s.values[i].op) { seen = true; break; } }
        if !seen {
            s.values[last].imm = reach as! u64;
            s.values[s.values[s.values[last].a].b].imm = reach as! u64;
            return;
        }
    }
    // Both have a value of their own, so that the distance can change.
    let more = s.values.len;
    s.values.push(SsaValue { op: SO_CONST, ty: ST_INT, zero: reach >> 32 == 0, imm: reach as! u64, bb: s.current as! i32, .. });
    let end = ssa_add_value(s, SsaValue { op: 0x7C, ty: ST_INT, a: root as! i32, b: more as! i32, .. });
    let v = ssa_add_value(s, SsaValue { op: SO_CHECK, scale: 1, a: end as! i32, imm: reach as! u64, stamp: s.values[root].checked, .. });
    s.values[root].checked = v as! i32;
}

fn ssa_loads(op: u16) -> bool { return op >= 0x28 && op <= 0x35 || op >= 0xFD00 && op <= 0xFD0A || op == 0xFD5C || op == 0xFD5D; }

fn ssa_stores(op: u16) -> bool { return op >= 0x36 && op <= 0x3E || op == 0xFD0B || op >= 0xFD58 && op <= 0xFD5B; }

// Loads into one lane. Their other operand is c.
fn ssa_lane_loads(op: u16) -> bool { return op >= 0xFD54 && op <= 0xFD57; }

fn ssa_load_size(op: u16) -> i64 {
    if op >= 0xFD01 && op <= 0xFD06 || op == 0xFD0A || op == 0xFD5D { return 8; }
    if op == 0xFD09 || op == 0xFD5C { return 4; }
    if op == 0xFD07 { return 1; }
    if op == 0x28 || op == 0x2A || op == 0x34 || op == 0x35 { return 4; }
    if op == 0x29 || op == 0x2B { return 8; }
    if op == 0xFD00 { return 16; }
    if op == 0x2C || op == 0x2D || op == 0x30 || op == 0x31 { return 1; }
    return 2;
}

fn ssa_store_size(op: u16) -> i64 {
    if op == 0x36 || op == 0x38 || op == 0x3E { return 4; }
    if op == 0x37 || op == 0x39 { return 8; }
    if op == 0xFD0B { return 16; }
    if op >= 0xFD58 { return 1 << ((op - 0xFD58) as u32); }
    if op == 0x3A || op == 0x3C { return 1; }
    return 2;
}

fn ssa_remember(s: Ssa&, l: SsaLoad) {
    if s.loads.len >= SSA_LOADS {
        for i in 1..s.loads.len { s.loads[i - 1] = s.loads[i]; }
        s.loads.pop();
    }
    s.loads.push(l);
}

// Forgets what a write to an address may change.
fn ssa_forget(s: Ssa&, at: SsaAddress, size: i64) {
    var n: i64 = 0;
    for i in 0..s.loads.len {
        let l = s.loads[i];
        let apart = l.op == 0x23 || l.op == 0x3F || l.index == at.index && l.scale == at.scale && (l.disp + l.size <= at.disp || at.disp + size <= l.disp);
        if apart { s.loads[n] = l; n += 1; }
    }
    s.loads.resize(n, SsaLoad {});
    s.state += 1;
}

fn ssa_load(s: Ssa&, op: u16, at: SsaAddress) -> i64 {
    if !s.memory64 && !s.exact && !s.checks && at.scale == 0 && at.index >= 0 && at.disp > 0 && at.disp < 0x7FFF0000
        && (s.current == 0 || s.current == (s.values[at.index].bb as i64)) && at.disp > (s.values[at.index].checked as i64) {
        s.values[at.index].checked = at.disp as! i32;
    }
    for l in s.loads { if l.op == op && l.index == at.index && l.scale == at.scale && l.disp == at.disp { return l.value; } }
    let ty = if op == 0x2A { ST_F32 } else if op == 0x2B { ST_F64 } else if op >= 0xFD00 { ST_V128 } else { ST_INT };
    let zero = ty == ST_INT && op != 0x29 && op != 0x30 && op != 0x32 && op != 0x34;
    let v = ssa_add_value(s, SsaValue { op: op, ty: ty, zero: zero, scale: at.scale, a: at.index as! i32, b: at.disp as! i32, stamp: s.state as! i32, .. });
    ssa_remember(s, SsaLoad { op: op, scale: at.scale, size: ssa_load_size(op), index: at.index, disp: at.disp, value: v });
    return v;
}

fn ssa_store(s: Ssa&, op: u16, at: SsaAddress, x: i64) {
    if !s.memory64 && !s.exact && !s.checks && at.scale == 0 && at.index >= 0 && at.disp > 0 && at.disp < 0x7FFF0000
        && (s.current == 0 || s.current == (s.values[at.index].bb as i64)) && at.disp > (s.values[at.index].checked as i64) {
        s.values[at.index].checked = at.disp as! i32;
    }
    var value = x;
    let size = ssa_store_size(op);
    if s.values[value].ty == ST_INT && size < 8 { value = ssa_low(s, value); }
    // The store takes only the lower bits, so a mask that keeps them does nothing.
    while (op == 0x3A || op == 0x3B || op >= 0x3C && op <= 0x3E) && (s.values[value].op == 0x71 || s.values[value].op == 0x83) && ssa_is_const(s, s.values[value].b) {
        let all = ((1 as u64) << (size * 8) as! u32) - 1;
        if s.values[s.values[value].b].imm & all != all { break; }
        value = ssa_low(s, s.values[value].a);
    }
    let _ = ssa_add_value(s, SsaValue { op: op, scale: at.scale, a: at.index as! i32, b: at.disp as! i32, c: value as! i32, .. });
    ssa_forget(s, at, size);
    let load: u16 = if op == 0x36 { 0x28 } else if op == 0x37 { 0x29 } else if op == 0x38 { 0x2A } else if op == 0x39 { 0x2B } else if op == 0xFD0B { 0xFD00 } else { 0 };
    if load == 0 || load == 0x28 && !s.values[x].zero { return; }
    ssa_remember(s, SsaLoad { op: load, scale: at.scale, size: size, index: at.index, disp: at.disp, value: x });
}

// ---- Instructions ----

fn ssa_instruction(s: Ssa&, m: const wdec::Module&, ins: const wdec::Instruction&) {
    let op = ins.opcode;
    let b = s.current;
    if op == 0x01 || op == 0x02 || op == 0x0B { return; }
    if op == 0x20 { s.stack.push(ssa_read(s, b, ins.a as i64)); return; }
    if op == 0x21 { ssa_define(s, b, ins.a as i64, ssa_pop(s)); return; }
    if op == 0x22 { let v = ssa_pop(s); ssa_define(s, b, ins.a as i64, v); s.stack.push(v); return; }
    if op == 0x1A { s.stack.pop(); return; }
    if op == 0x41 { s.stack.push(ssa_const(s, ins.a as u64)); return; }
    if op == 0x42 { s.stack.push(ssa_const(s, ins.u64_val)); return; }
    if op == 0x43 { s.stack.push(ssa_pure(s, SO_CONST, ST_F32, false, -1, -1, ins.a as u64)); return; }
    if op == 0x44 { s.stack.push(ssa_pure(s, SO_CONST, ST_F64, false, -1, -1, ins.u64_val)); return; }
    if op == 0xFD0C { s.stack.push(ssa_pure(s, SO_CONST, ST_V128, false, -1, ssa_wide(s, ins.u64_val2), ins.u64_val)); return; }
    if op == 0x10 || op == 0x11 {
        let table = op == 0x11;
        if !table && (ins.a as i64) == s.cas_func {
            let next = ssa_pop(s);
            let old = ssa_pop(s);
            let _count = ssa_pop(s);
            let address = ssa_pop(s);
            let at = ssa_address(s, address, 0);
            let cas = ssa_add_value(s, SsaValue { op: SO_CAS, ty: ST_INT, zero: true, scale: at.scale, a: at.index as! i32, b: old as! i32, c: next as! i32, imm: at.disp as! u64, .. });
            s.loads.clear();
            s.state += 1;
            s.stack.push(cas);
            return;
        }
        let ty = m.subtypes[if table { ins.a as i64 } else { wdec_func_type(m, ins.a) }];
        let first = s.args.len;
        let count = ty.len1 + (if table { 1 } else { 0 });
        for _ in 0..count { s.args.push(-1); }
        var i = count;
        while i > 0 { i -= 1; let v = ssa_pop(s); s.args[first + i] = v; }
        let call = ssa_add_value(s, SsaValue { op: SO_CALL, scale: if table { 1 } else { 0 }, a: first as! i32, b: count as! i32,
            c: if table { ins.b as! i32 } else { -1 }, imm: ins.a as u64, .. });
        if table { s.loads.clear(); s.state += 1; }
        else if s.writes[ins.a] {
            if s.writes_mem[ins.a] { s.loads.clear(); }
            else {
                // Evict globals across calls so cheap 1-insn VMContext reloads do not spill across calls.
                var n: i64 = 0;
                for i in 0..s.loads.len {
                    if s.loads[i].op != 0x23 { s.loads[n] = s.loads[i]; n += 1; }
                }
                s.loads.resize(n, SsaLoad {});
            }
            s.state += 1;
        }
        for r in 0..ty.len2 {
            let k = ssa_kind(m.val_types[ty.start2 + r]);
            s.stack.push(ssa_add_value(s, SsaValue { op: SO_RESULT, ty: if k == 4 { ST_INT } else { k }, zero: k == 4, a: call as! i32, b: r as! i32, .. }));
        }
        return;
    }
    if ssa_loads(op) {
        let address = ssa_pop(s);
        ssa_check(s, address, ins.u64_val, ssa_load_size(op));
        s.stack.push(ssa_load(s, op, ssa_address(s, address, ins.u64_val)));
        return;
    }
    if ssa_lane_loads(op) {
        let v = ssa_pop(s);
        let address = ssa_pop(s);
        ssa_check(s, address, ins.u64_val, 1 << ((op - 0xFD54) as u32));
        let at = ssa_address(s, address, ins.u64_val);
        s.stack.push(ssa_add_value(s, SsaValue { op: op, ty: ST_V128, scale: at.scale, a: at.index as! i32, b: at.disp as! i32, c: v as! i32, imm: ins.aux as u64, .. }));
        return;
    }
    if op >= 0xFD58 && op <= 0xFD5B {
        let v = ssa_pop(s);
        let address = ssa_pop(s);
        ssa_check(s, address, ins.u64_val, ssa_store_size(op));
        let at = ssa_address(s, address, ins.u64_val);
        let _ = ssa_add_value(s, SsaValue { op: op, scale: at.scale, a: at.index as! i32, b: at.disp as! i32, c: v as! i32, imm: ins.aux as u64, .. });
        ssa_forget(s, at, ssa_store_size(op));
        return;
    }
    if op >= 0x36 && op <= 0x3E || op == 0xFD0B {
        let v = ssa_pop(s);
        let address = ssa_pop(s);
        ssa_check(s, address, ins.u64_val, ssa_store_size(op));
        ssa_store(s, op, ssa_address(s, address, ins.u64_val), v);
        return;
    }
    if op == 0x23 {
        for l in s.loads { if l.op == op && l.disp == (ins.a as i64) { s.stack.push(l.value); return; } }
        let k = ssa_kind(m.globals[ins.a].ty.value);
        let v = ssa_add_value(s, SsaValue { op: op, ty: if k == 4 { ST_INT } else { k }, zero: k == 4, imm: ins.a as u64, stamp: s.state as! i32, .. });
        if k == 9 || k == ST_V128 { s.failed = true; }
        ssa_remember(s, SsaLoad { op: op, disp: ins.a as i64, value: v, .. });
        s.stack.push(v);
        return;
    }
    if op == 0x24 {
        let v = ssa_pop(s);
        let k = ssa_kind(m.globals[ins.a].ty.value);
        if k == 9 || k == ST_V128 { s.failed = true; }
        let g = ins.a as i64;
        let check_v = if k == 4 { ssa_low(s, v) } else { v };
        for l in s.loads {
            if l.op == 0x23 && l.disp == g && ssa_same_val(s, if k == 4 { ssa_low(s, l.value) } else { l.value }, check_v, k == 4) { return; }
        }
        let _ = ssa_add_value(s, SsaValue { op: op, a: v as! i32, imm: ins.a as u64, .. });
        var n: i64 = 0;
        for i in 0..s.loads.len { let l = s.loads[i]; if l.op != 0x23 || l.disp != g { s.loads[n] = l; n += 1; } }
        s.loads.resize(n, SsaLoad {});
        s.state += 1;
        ssa_remember(s, SsaLoad { op: 0x23, disp: g, value: v, .. });
        return;
    }
    if op == 0x45 || op == 0x50 { let v = ssa_pop(s); s.stack.push(ssa_compare(s, op + 1, v, ssa_const(s, 0))); return; }
    if op >= 0x46 && op <= 0x5A {
        let y = ssa_pop(s);
        let x = ssa_pop(s);
        s.stack.push(ssa_compare(s, op, x, y));
        return;
    }
    if op >= 0x6A && op <= 0x78 || op >= 0x7C && op <= 0x8A {
        let y = ssa_pop(s);
        let x = ssa_pop(s);
        let k = if op <= 0x78 { op - 0x6A } else { op - 0x7C };
        if k >= 3 && k <= 6 {
            if ssa_is_const(s, y) {
                let r = ssa_divided(s, op, x, y);
                if r >= 0 { s.stack.push(r); return; }
            }
            // Divisions can stop the program, so they stay in place.
            s.stack.push(ssa_add_value(s, SsaValue { op: op, zero: op <= 0x78, a: x as! i32, b: y as! i32, .. }));
            return;
        }
        s.stack.push(ssa_binary(s, op, x, y));
        return;
    }
    if op >= 0x5B && op <= 0x66 {
        let y = ssa_pop(s);
        let x = ssa_pop(s);
        s.stack.push(ssa_pure(s, op, ST_INT, true, x, y, 0));
        return;
    }
    if op == 0x1B || op == 0x1C {
        let c = ssa_pop(s);
        let y = ssa_pop(s);
        let x = ssa_pop(s);
        s.stack.push(ssa_select(s, x, y, c));
        return;
    }
    if op == 0x3F {
        for l in s.loads { if l.op == op { s.stack.push(l.value); return; } }
        let v = ssa_add_value(s, SsaValue { op: op, zero: !s.memory64, stamp: s.state as! i32, .. });
        ssa_remember(s, SsaLoad { op: op, value: v, .. });
        s.stack.push(v);
        return;
    }
    if op == 0x40 {
        let x = ssa_pop(s);
        s.stack.push(ssa_add_value(s, SsaValue { op: op, zero: !s.memory64, a: x as! i32, .. }));
        s.loads.clear();
        s.state += 1;
        return;
    }
    if op >= 0xA8 && op <= 0xAB || op >= 0xAE && op <= 0xB1 {
        // These can stop the program as well.
        let x = ssa_pop(s);
        s.stack.push(ssa_add_value(s, SsaValue { op: op, zero: op <= 0xAB, a: x as! i32, .. }));
        return;
    }
    if op >= 0x92 && op <= 0x98 || op >= 0xA0 && op <= 0xA6 {
        let y = ssa_pop(s);
        let x = ssa_pop(s);
        s.stack.push(ssa_pure(s, op, if op < 0xA0 { ST_F32 } else { ST_F64 }, false, x, y, 0));
        return;
    }
    if op == 0xA7 { let v = ssa_pop(s); s.stack.push(ssa_wrap(s, v)); return; }
    if op == 0xAD { return; }
    if op == 0xAC || op == 0xC4 {
        let v = ssa_pop(s);
        if ssa_is_const(s, v) { s.stack.push(ssa_const(s, ssa_signed(true, s.values[v].imm) as! u64)); }
        else { s.stack.push(ssa_pure(s, 0xAC, ST_INT, false, ssa_low(s, v), -1, 0)); }
        return;
    }
    if op == 0xFC0A || op == 0xFC0B {
        let n = ssa_pop(s);
        let y = ssa_pop(s);
        let x = ssa_pop(s);
        let copy_limit: u64 = if s.isa >= 3 { if s.blocks[s.current].cold { SSA_INLINE } else { SSA_INLINE * 2 } } else { SSA_INLINE / 2 };
        if op == 0xFC0A && ssa_is_const(s, n) && s.values[n].imm >= 4 && s.values[n].imm <= copy_limit {
            let size = s.values[n].imm as! i64;
            ssa_check(s, x, 0, size);
            ssa_check(s, y, 0, size);
            let to = ssa_address(s, x, 0);
            let from = ssa_address(s, y, 0);
            if ssa_fits(to.disp + size) && ssa_fits(from.disp + size) && (to.index < 0 || !ssa_is_const(s, to.index)) && (from.index < 0 || !ssa_is_const(s, from.index)) {
                let _ = ssa_add_value(s, SsaValue { op: SO_COPY, scale: to.scale | from.scale << 2, a: to.index as! i32, b: from.index as! i32, c: size as! i32,
                    imm: (to.disp as! u64) & 0xFFFFFFFF | (from.disp as! u64) << 32, .. });
                ssa_forget(s, to, size);
                return;
            }
        }
        if op == 0xFC0B && ssa_is_const(s, n) && s.values[n].imm >= 4 && s.values[n].imm <= SSA_INLINE && ssa_is_const(s, y) && s.values[y].imm & 255 == 0 {
            let size = s.values[n].imm as! i64;
            ssa_check(s, x, 0, size);
            let to = ssa_address(s, x, 0);
            if ssa_fits(to.disp + size) && (to.index < 0 || !ssa_is_const(s, to.index)) {
                let _ = ssa_add_value(s, SsaValue { op: SO_CLEAR, scale: to.scale, a: to.index as! i32, c: size as! i32, imm: (to.disp as! u64) & 0xFFFFFFFF, .. });
                ssa_forget(s, to, size);
                return;
            }
        }
        let v = ssa_add_value(s, SsaValue { op: op, a: x as! i32, b: y as! i32, c: n as! i32, .. });
        if s.checks && ssa_is_const(s, n) && s.values[n].imm > 0 {
            // It stops the program itself unless the first byte is in memory.
            let root, above = ssa_root(s, x);
            s.values[v].imm = above as! u64;
            s.values[v].stamp = s.values[root].checked;
            s.values[root].checked = v as! i32;
        }
        s.loads.clear();
        s.state += 1;
        return;
    }
    if op >= 0xFD00 { ssa_simd_value(s, ins); return; }
    // The other operations take and give one value.
    let x = ssa_pop(s);
    if op >= 0xC0 && op <= 0xC3 {
        // Bytes that were just read can be read with their sign.
        let y = s.values[x];
        let narrow = op == 0xC0 || op == 0xC2;
        if (if narrow { y.op == 0x2D || y.op == 0x31 } else { y.op == 0x2F || y.op == 0x33 }) && y.scale == 0 {
            for l in s.loads {
                if l.value != x || l.op != y.op { continue; }
                let signed: u16 = if narrow { 0x2C } else { 0x2E };
                s.stack.push(ssa_load(s, if op >= 0xC2 { signed + 4 } else { signed }, SsaAddress { index: l.index, disp: l.disp, .. }));
                return;
            }
        }
    }
    var ty = ST_INT;
    if op >= 0x8B && op <= 0x91 || op >= 0xB2 && op <= 0xB6 || op == 0xBE { ty = ST_F32; }
    if op >= 0x99 && op <= 0x9F || op >= 0xB7 && op <= 0xBB || op == 0xBF { ty = ST_F64; }
    let zero = op >= 0x67 && op <= 0x69 || op >= 0x79 && op <= 0x7B || op == 0xBC || op == 0xC0 || op == 0xC1 || op >= 0xFC00 && op <= 0xFC03;
    s.stack.push(ssa_pure(s, op, ty, zero, x, -1, 0));
}

// x if c is not zero, else y.
fn ssa_select(s: Ssa&, p: i64, q: i64, cond: i64) -> i64 {
    var x = p;
    var y = q;
    var c = ssa_low(s, cond);
    while true {
        let v = s.values[c];
        if (v.op != 0x46 && v.op != 0x47) || !ssa_is_const(s, v.b) || s.values[v.b].imm != 0 { break; }
        if v.op == 0x46 { let t = x; x = y; y = t; }
        c = v.a;
    }
    if ssa_is_const(s, c) { return if s.values[c].imm & 0xFFFFFFFF != 0 { x } else { y }; }
    if x == y { return x; }
    let a = s.values[x];
    let b = s.values[y];
    let v = s.values[c];
    if a.op == SO_CONST && b.op == SO_CONST && a.ty == ST_INT && ssa_compares(v.op) {
        if a.imm == 1 && b.imm == 0 { return c; }
        if a.imm == 0 && b.imm == 1 { return ssa_compare(s, 0x46, c, ssa_const(s, 0)); }
    }
    if v.op >= 0x5B && v.op <= 0x66 && (v.a == x && v.b == y || v.a == y && v.b == x) {
        // A comparison of the two values themselves is one minss or maxss.
        let k = if v.op >= 0x61 { v.op - 0x61 } else { v.op - 0x5B };
        if k == 2 || k == 3 { return ssa_pure(s, if (k == 2) == (v.a == x) { SO_FMIN } else { SO_FMAX }, a.ty, false, x, y, 0); }
    }
    return ssa_pure(s, SO_SELECT, if a.op == SO_CONST { a.ty } else { max(a.ty, b.ty) }, a.zero && b.zero, x, y, 0, 0, c);
}

// Finds what a loop assigns, gives those variables phis, and filters s.loads for what the loop may write.
fn ssa_enter_loop(s: Ssa&, m: const wdec::Module&, header: i64) {
    var writes_mem = false;
    var writes_gmask: u64 = 0;
    var writes_ghi = false;
    var has_call = false;
    var lowest = s.blocks[header].h - s.blocks[header].moved;
    let start = s.blocks[header].body;
    let end = start + s.blocks[header].body_len;
    for k in start..end {
        let b = s.body_pool[k];
        lowest = min(lowest, s.var_lowest[b]);
        if s.var_writes_mem[b] { writes_mem = true; }
        writes_gmask |= s.var_writes_gmask[b];
        if s.var_writes_ghi[b] { writes_ghi = true; }
        if s.var_calls[b] { has_call = true; }
    }
    // Only a local that the loop or something after it reads before writing it needs a phi.
    let words = s.var_words;
    for w in 0..words {
        var bits: u64 = 0;
        var odd: u64 = 0;
        for k in start..end {
            bits |= s.var_def[s.body_pool[k] * words + w];
            odd |= s.var_odd[s.body_pool[k] * words + w];
        }
        bits &= s.var_live[header * words + w];
        while bits != 0 {
            let variable = w * 64 + ssa_lowest(bits);
            let phi = ssa_loop_phi(s, header, variable);
            if odd & bits & (~bits + 1) == 0 { ssa_count_bounds(s, m, header, variable, phi); }
            bits = bits & (bits - 1);
        }
    }
    for i in lowest..s.blocks[header].h { let _ = ssa_loop_phi(s, header, s.locals + i); }
    if writes_mem || writes_gmask != 0 || writes_ghi || has_call {
        var n: i64 = 0;
        for i in 0..s.loads.len {
            let l = s.loads[i];
            let keep = if l.op == 0x23 {
                !has_call && (if l.disp < 64 { (writes_gmask >> (l.disp as u32) & 1) == 0 } else { !writes_ghi })
            } else { !writes_mem };
            if keep { s.loads[n] = l; n += 1; }
        }
        s.loads.resize(n, SsaLoad {});
    }
}

// Finds what each block writes, and the locals whose value at its start something can read.
fn ssa_find_live(s: Ssa&, m: const wdec::Module&) {
    var loops = false;
    for b in s.order { if s.blocks[b].body_len > 0 { loops = true; break; } }
    if !loops { return; }
    let words = (s.locals + 63) >> 6;
    s.var_words = words;
    s.var_def.clear();
    s.var_def.resize(s.blocks.len * words, 0);
    s.var_odd.clear();
    s.var_odd.resize(s.blocks.len * words, 0);
    s.var_live.clear();
    s.var_live.resize(s.blocks.len * words, 0);
    s.var_writes_mem.clear();
    s.var_writes_mem.resize(s.blocks.len, false);
    s.var_writes_gmask.clear();
    s.var_writes_gmask.resize(s.blocks.len, 0);
    s.var_writes_ghi.clear();
    s.var_writes_ghi.resize(s.blocks.len, false);
    s.var_calls.clear();
    s.var_calls.resize(s.blocks.len, false);
    s.var_lowest.clear();
    s.var_lowest.resize(s.blocks.len, 0);
    for b in s.order {
        let row = b * words;
        var lowest = s.blocks[b].h - s.blocks[b].moved;
        var r = s.blocks[b].first;
        while r >= 0 {
            let range = s.ranges[r];
            lowest = min(lowest, range.h - range.moved);
            for ip in range.from..range.to {
                let op = m.insns[ip].opcode;
                if op >= 0x20 && op <= 0x22 {
                    let v = m.insns[ip].a as i64;
                    let at = row + (v >> 6);
                    let bit = (1 as u64) << ((v & 63) as u32);
                    if op != 0x20 {
                        s.var_def[at] |= bit;
                        if !ssa_steps_up(m, range.from, ip) { s.var_odd[at] |= bit; }
                    }
                    else if s.var_def[at] & bit == 0 { s.var_live[at] |= bit; }
                } else if op == 0x11 || op == 0x13 || op == 0x14 || op == 0x15 {
                    s.var_writes_mem[b] = true;
                    s.var_writes_gmask[b] = ~(0 as u64);
                    s.var_writes_ghi[b] = true;
                    s.var_calls[b] = true;
                } else if op == 0x10 {
                    let f = m.insns[ip].a as i64;
                    if s.writes_mem[f] { s.var_writes_mem[b] = true; }
                    s.var_writes_gmask[b] |= s.writes_gmask[f];
                    if s.writes_ghi[f] { s.var_writes_ghi[b] = true; }
                    s.var_calls[b] = true;
                } else if op == 0x24 {
                    let g = m.insns[ip].a as i64;
                    if g < 64 { s.var_writes_gmask[b] |= (1 as u64) << (g as u32); }
                    else { s.var_writes_ghi[b] = true; }
                } else if op >= 0x36 && op <= 0x3E || op == 0x40 || op >= 0xFC08 && op < 0xFD00 || op >= 0xFD00 && ssa_stores(op) || op >= 0xFE00 {
                    s.var_writes_mem[b] = true;
                }
            }
            r = range.next;
        }
        s.var_lowest[b] = lowest;
    }
    var changed = true;
    while changed {
        changed = false;
        var i = s.order.len - 1;
        while i >= 0 {
            let b = s.order[i];
            i -= 1;
            let row = b * words;
            for k in 0..ssa_succ_count(s, b) {
                let next = ssa_succ(s, b, k) * words;
                for w in 0..words {
                    let grown = s.var_live[next + w] & ~s.var_def[row + w] & ~s.var_live[row + w];
                    if grown != 0 { s.var_live[row + w] |= grown; changed = true; }
                }
            }
        }
    }
}

fn ssa_loop_phi(s: Ssa&, header: i64, variable: i64) -> i64 {
    // Only the value from before the loop tells the type of a slot of the operand stack.
    var ty = ST_INT;
    if variable >= s.locals {
        for k in 0..s.blocks[header].preds {
            let p = s.pred_pool[s.blocks[header].pred + k];
            if s.pred_live[s.blocks[header].pred + k] {
                ty = s.values[ssa_read(s, p, ssa_translate(s, p, header, variable))].ty;
                break;
            }
        }
    }
    let phi = ssa_new_phi(s, header, variable);
    if variable >= s.locals { s.values[phi].ty = ty; }
    ssa_define(s, header, variable, phi);
    s.work.push(phi);
    return phi;
}

// Known memory contents at the start of a bb: what all predecessors agree on.
fn ssa_merge_loads(s: Ssa&, b: i64) {
    s.loads.clear();
    let first = s.blocks[b].pred;
    var some = false;
    for k in 0..s.blocks[b].preds {
        let p = s.pred_pool[first + k];
        if !s.pred_live[first + k] { continue; }
        let known = s.load_pool[s.blocks[p].loads..s.blocks[p].loads + s.blocks[p].loads_len];
        if !some {
            some = true;
            s.loads.append(known);
            if s.blocks[b].preds > 1 { s.state += 1; }
            continue;
        }
        var n: i64 = 0;
        for i in 0..s.loads.len {
            let l = s.loads[i];
            var both = false;
            for o in known { if o.value == l.value && o.op == l.op && o.index == l.index && o.scale == l.scale && o.disp == l.disp { both = true; break; } }
            if both { s.loads[n] = l; n += 1; }
        }
        s.loads.resize(n, SsaLoad {});
    }
}

// What integer comparison target_k must be when known_k holds on the same (a, b) at the same width.
fn ssa_implied_pair(known_k: u16, target_k: u16) -> i64 {
    if known_k == target_k { return 1; }
    if known_k == 0 { return if target_k == 6 || target_k == 7 || target_k == 8 || target_k == 9 { 1 } else { 0 }; }
    if known_k == 1 { return if target_k == 0 { 0 } else { -1 }; }
    if known_k == 2 {
        if target_k == 1 || target_k == 6 { return 1; }
        return if target_k == 0 || target_k == 4 || target_k == 8 { 0 } else { -1 };
    }
    if known_k == 3 {
        if target_k == 1 || target_k == 7 { return 1; }
        return if target_k == 0 || target_k == 5 || target_k == 9 { 0 } else { -1 };
    }
    if known_k == 4 {
        if target_k == 1 || target_k == 8 { return 1; }
        return if target_k == 0 || target_k == 2 || target_k == 6 { 0 } else { -1 };
    }
    if known_k == 5 {
        if target_k == 1 || target_k == 9 { return 1; }
        return if target_k == 0 || target_k == 3 || target_k == 7 { 0 } else { -1 };
    }
    if known_k == 6 { return if target_k == 4 { 0 } else { -1 }; }
    if known_k == 7 { return if target_k == 5 { 0 } else { -1 }; }
    if known_k == 8 { return if target_k == 2 { 0 } else { -1 }; }
    if known_k == 9 { return if target_k == 3 { 0 } else { -1 }; }
    return -1;
}

// What a condition is, if another one is known to be zero or not: 0, 1, or -1 if that does not tell.
recursive fn ssa_implied(s: Ssa&, whole: i64, zero: bool, c: i64) -> i64 {
    if whole == c { return if zero { 0 } else { 1 }; }
    s.steps -= 1;
    if s.steps < 0 { return -1; }
    let w = s.values[whole];
    let x = s.values[c];
    // Comparisons of floating-point numbers have no opposite.
    let w_cmp = w.op >= 0x46 && w.op <= 0x4F || w.op >= 0x51 && w.op <= 0x5A;
    let x_cmp = x.op >= 0x46 && x.op <= 0x4F || x.op >= 0x51 && x.op <= 0x5A;
    if w_cmp && x_cmp && (w.op < 0x51) == (x.op < 0x51) && w.b >= 0 {
        let base: u16 = if x.op < 0x51 { 0x46 } else { 0x51 };
        let known_op = if zero { ssa_opposite(w.op) } else { w.op };
        if w.a == x.a && w.b == x.b {
            let r = ssa_implied_pair(known_op - base, x.op - base);
            if r >= 0 { return r; }
        } else if w.a == x.b && w.b == x.a {
            let r = ssa_implied_pair(ssa_mirror(known_op) - base, x.op - base);
            if r >= 0 { return r; }
        }
    }
    if w.op == (if zero { 0x72 } else { 0x71 }) {
        let r = ssa_implied(s, w.a, zero, c);
        return if r >= 0 { r } else { ssa_implied(s, w.b, zero, c) };
    }
    return -1;
}

// Whether only one side of a branch, or one or more cases of a jump table, lead to a block.
fn ssa_gated(s: const Ssa&, b: i64) -> bool {
    let p = s.blocks[b].only;
    if p < 0 { return false; }
    return s.blocks[p].term == SO_TABLE || s.blocks[p].term == SO_BRANCH && s.blocks[p].s0 != s.blocks[p].s1;
}

// The constant that x equals at the start of a block, if the way into it from p tells: a case of a jump table, or a
// comparison with the constant.
fn ssa_settled(s: const Ssa&, p: i64, at: i64, x: i64, w32: bool) -> bool, u64 {
    if s.blocks[p].term != SO_TABLE && s.blocks[p].term != SO_BRANCH { return false, 0; }
    let c = s.blocks[p].cond;
    let v = s.values[c];
    if s.blocks[p].term == SO_TABLE {
        let cases = s.blocks[p].table_len - 1;
        let moved = (v.op == 0x6A || v.op == 0x6B) && v.a == x && ssa_is_const(s, v.b);
        if !w32 || c != x && !moved || cases > 1024 || s.table_pool[s.blocks[p].table + cases] == at { return false, 0; }
        var found: i64 = -1;
        for k in 0..cases {
            if s.table_pool[s.blocks[p].table + k] != at { continue; }
            if found >= 0 { return false, 0; }
            found = k;
        }
        if found < 0 { return false, 0; }
        var n = found as! u64;
        if c != x { n = if v.op == 0x6A { n - s.values[v.b].imm } else { n + s.values[v.b].imm }; }
        return true, n & 0xFFFFFFFF;
    }
    if s.blocks[p].s0 == s.blocks[p].s1 { return false, 0; }
    if w32 && c == x && s.blocks[p].s1 == at { return true, 0; }
    let equal: u16 = if w32 { 0x46 } else { 0x51 };
    if v.a == x && v.op == (if s.blocks[p].s0 == at { equal } else { equal + 1 }) && ssa_is_const(s, v.b) { return true, s.values[v.b].imm; }
    return false, 0;
}

// Extracts (target_val, mask, k, eq, is_eq_test) from a bitmask condition, or target_val = -1.
// For (x & M) != 0: returns (x, M, 0, false, false).
// For (x & M) == K or != K: returns (x, M, K, op==eq, true).
fn ssa_bit_test(s: const Ssa&, c: i64) -> i64, u64, u64, bool, bool {
    if c < 0 { return -1, 0, 0, false, false; }
    let v = s.values[c];
    if (v.op == 0x71 || v.op == 0x83) && v.a >= 0 && v.b >= 0 && ssa_is_const(s, v.b) {
        let m = if v.op == 0x71 { s.values[v.b].imm & 0xFFFFFFFF } else { s.values[v.b].imm };
        return v.a as i64, m, 0, false, false;
    }
    if (v.op == 0x46 || v.op == 0x47 || v.op == 0x51 || v.op == 0x52) && v.a >= 0 && v.b >= 0 && ssa_is_const(s, v.b) {
        let w32 = v.op <= 0x47;
        let eq = v.op == 0x46 || v.op == 0x51;
        let k = if w32 { s.values[v.b].imm & 0xFFFFFFFF } else { s.values[v.b].imm };
        let a = s.values[v.a];
        if (a.op == 0x71 || a.op == 0x83) && a.a >= 0 && a.b >= 0 && ssa_is_const(s, a.b) && (!w32 || a.op == 0x71 || a.zero) {
            let m = if a.op == 0x71 || w32 { s.values[a.b].imm & 0xFFFFFFFF } else { s.values[a.b].imm };
            return a.a as i64, m, k, eq, true;
        }
    }
    return -1, 0, 0, false, false;
}

// Applies one dominating branch condition gc (holding when holds==true) to known bitmasks of target_x.
fn ssa_bit_gate(s: const Ssa&, gc: i64, holds: bool, target_x: i64, must_one: u64&, must_zero: u64&, ineq_m: u64[4]&, ineq_k: u64[4]&, ineq_n: i64&) {
    if gc < 0 { return; }
    let v = s.values[gc];
    if (v.op == 0x46 || v.op == 0x47 || v.op == 0x51 || v.op == 0x52) && v.a as i64 == target_x && v.b >= 0 && ssa_is_const(s, v.b) {
        let eq = (v.op == 0x46 || v.op == 0x51) == holds;
        if eq {
            let full: u64 = if v.op <= 0x47 { 0xFFFFFFFF } else { ~(0 as u64) };
            let k = s.values[v.b].imm & full;
            must_one |= k;
            must_zero |= full & ~k;
        }
        return;
    }
    let x, m, k, eq_op, is_eq = ssa_bit_test(s, gc);
    if x != target_x || m == 0 { return; }
    if !is_eq {
        if !holds { must_zero |= m; }
        else if (m & (m - 1)) == 0 { must_one |= m; }
        else if ineq_n < 4 { ineq_m[ineq_n] = m; ineq_k[ineq_n] = 0; ineq_n += 1; }
        return;
    }
    let eq_holds = eq_op == holds;
    if eq_holds {
        must_one |= k & m;
        must_zero |= m & ~k;
    } else if (k & ~m) == 0 && ineq_n < 4 {
        ineq_m[ineq_n] = m;
        ineq_k[ineq_n] = k;
        ineq_n += 1;
    }
}

// Decides a bitmask branch condition c using dominating bitmask tests along the dominator chain.
fn ssa_recall_bits(s: Ssa&, b: i64, c: i64) -> i64 {
    let target_x, n, k, eq_op, is_eq = ssa_bit_test(s, c);
    if target_x < 0 || n == 0 { return c; }
    var must_one: u64 = 0;
    var must_zero: u64 = 0;
    var ineq_m: u64[4] = [0; 4];
    var ineq_k: u64[4] = [0; 4];
    var ineq_n: i64 = 0;
    var at = b;
    for _ in 0..SSA_GATES {
        at = s.blocks[at].gate;
        if at == 0 { break; }
        let p = s.blocks[at].only;
        if s.blocks[p].term == SO_BRANCH {
            let holds = s.blocks[p].s0 == at;
            var gc = s.blocks[p].cond;
            let joins: u16 = if holds { 0x71 } else { 0x72 };
            for _ in 0..8 {
                let w = s.values[gc];
                if w.op == joins && w.a >= 0 && w.b >= 0 && !ssa_is_const(s, w.b) {
                    ssa_bit_gate(s, w.a, holds, target_x, must_one, must_zero, ineq_m, ineq_k, ineq_n);
                    gc = w.b;
                } else { break; }
            }
            ssa_bit_gate(s, gc, holds, target_x, must_one, must_zero, ineq_m, ineq_k, ineq_n);
        }
        at = p;
    }
    if must_one == 0 && must_zero == 0 && ineq_n == 0 { return c; }
    for _ in 0..2 {
        var progress = false;
        for i in 0..ineq_n {
            let im = ineq_m[i];
            let ik = ineq_k[i];
            let known = must_one | must_zero;
            let unk = im & ~known;
            if unk != 0 && (unk & (unk - 1)) == 0 {
                if (must_one & im) == (ik & ~unk) && (must_zero & im & ik) == 0 {
                    if (ik & unk) == 0 { must_one |= unk; } else { must_zero |= unk; }
                    progress = true;
                }
            }
        }
        if !progress { break; }
    }
    // Contradiction check (unreachable path): don't fold arbitrarily.
    if (must_one & must_zero) != 0 { return c; }
    if !is_eq {
        if (n & must_one) != 0 { return ssa_const(s, 1); }
        if (n & ~must_zero) == 0 { return ssa_const(s, 0); }
        for i in 0..ineq_n {
            if ineq_k[i] == 0 && (ineq_m[i] & n) == ineq_m[i] { return ssa_const(s, 1); }
        }
        return c;
    }
    if (k & ~n) != 0 || (n & must_one & ~k) != 0 || (n & must_zero & k) != 0 {
        return ssa_const(s, if eq_op { 0 } else { 1 });
    }
    if (n & ~(must_one | must_zero)) == 0 {
        return ssa_const(s, if eq_op { 1 } else { 0 });
    }
    for i in 0..ineq_n {
        if ineq_m[i] == n && ineq_k[i] == k { return ssa_const(s, if eq_op { 0 } else { 1 }); }
    }
    return c;
}

// Whether m is (n - 1) at width w32.
fn ssa_is_minus_one(s: const Ssa&, m: i64, n: i64, w32: bool) -> bool {
    let mv = s.values[m];
    let add_op: u16 = if w32 { 0x6A } else { 0x7C };
    let sub_op: u16 = if w32 { 0x6B } else { 0x7D };
    if mv.op == add_op && mv.a as i64 == n && ssa_is_const(s, mv.b) {
        let imm = s.values[mv.b].imm;
        return if w32 { (imm & 0xFFFFFFFF) == 0xFFFFFFFF } else { imm == ~(0 as u64) };
    }
    if mv.op == sub_op && mv.a as i64 == n && ssa_is_const(s, mv.b) {
        return s.values[mv.b].imm == 1;
    }
    return false;
}

inline fn ssa_masked_below_direct(s: const Ssa&, u: i64, n: i64, w32: bool) -> bool {
    let uv = s.values[u];
    let and_op: u16 = if w32 { 0x71 } else { 0x83 };
    return uv.op == and_op && (ssa_is_minus_one(s, uv.a, n, w32) || ssa_is_minus_one(s, uv.b, n, w32));
}

// Whether u is bitwise-ANDed with (n - 1) at width w32 (directly, or across all non-self args of a phi).
fn ssa_masked_below(s: const Ssa&, u: i64, n: i64, w32: bool, allow_phi: bool) -> bool {
    if ssa_masked_below_direct(s, u, n, w32) { return true; }
    let uv = s.values[u];
    if allow_phi && uv.op == SO_PHI && uv.b > 0 {
        var any = false;
        for k in 0..uv.b {
            let arg = s.args[uv.a + k];
            if arg < 0 { continue; }
            let a = ssa_find(s, arg);
            if a == u { continue; }
            if !ssa_masked_below_direct(s, a, n, w32) { return false; }
            any = true;
        }
        return any;
    }
    return false;
}

// Decides `(x & (n - 1)) <_u n` (and mirrored/opposite unsigned comparisons) when `n >= 1` holds at block b.
fn ssa_decide_masked(s: Ssa&, b: i64, c: i64, allow_phi: bool) -> i64 {
    let x = s.values[c];
    let w32 = x.op >= 0x46 && x.op <= 0x4F;
    let w64 = x.op >= 0x51 && x.op <= 0x5A;
    if !w32 && !w64 { return c; }
    let base: u16 = if w32 { 0x46 } else { 0x51 };
    let k = x.op - base;
    if k != 3 && k != 5 && k != 7 && k != 9 { return c; }
    for side in 0..2 {
        let u = if side == 0 { x.a as i64 } else { x.b as i64 };
        let n = if side == 0 { x.b as i64 } else { x.a as i64 };
        if !ssa_masked_below(s, u, n, w32, allow_phi) { continue; }
        s.tries = SSA_BOUND_STEPS;
        let nb = ssa_known(s, b, n, 3);
        if nb.lo >= 1 && (!w32 || nb.hi <= 0xFFFFFFFF) {
            let tk = if side == 0 { k } else { ssa_mirror(x.op) - base };
            let r = ssa_implied_pair(3, tk); // u <_u n holds
            if r >= 0 { return ssa_const(s, r as! u64); }
        }
    }
    return c;
}

// The condition of a branch at the end of b as far as the branches on the way there leave it open.
recursive fn ssa_recall(s: Ssa&, b: i64, c: i64) -> i64 {
    s.steps -= 1;
    if s.steps < 0 || ssa_is_const(s, c) { return c; }
    let x = s.values[c];
    var at = b;
    let compares = (x.op >= 0x46 && x.op <= 0x4F || x.op >= 0x51 && x.op <= 0x5A) && ssa_is_const(s, x.b);
    for _ in 0..SSA_GATES {
        at = s.blocks[at].gate;
        if at == 0 { break; }
        let p = s.blocks[at].only;
        let settled, n = ssa_settled(s, p, at, if compares { x.a } else { c }, !compares || x.op < 0x51);
        if settled {
            if !compares { return ssa_const(s, if n & 0xFFFFFFFF != 0 { 1 } else { 0 }); }
            let _, r = ssa_fold(x.op, n, s.values[x.b].imm);
            return ssa_const(s, r);
        }
        if s.blocks[p].term == SO_BRANCH {
            let known = ssa_implied(s, s.blocks[p].cond, s.blocks[p].s1 == at, c);
            if known >= 0 { return ssa_const(s, known as! u64); }
        }
        at = p;
    }
    let bit_res = ssa_recall_bits(s, b, c);
    if bit_res != c { return bit_res; }
    if x.op == 0x71 && ssa_compares(s.values[x.a].op) && ssa_compares(s.values[x.b].op) {
        let p = ssa_recall(s, b, x.a);
        let q = ssa_recall(s, b, x.b);
        if ssa_is_const(s, p) && s.values[p].imm == 0 || ssa_is_const(s, q) && s.values[q].imm == 0 { return ssa_const(s, 0); }
        if ssa_is_const(s, p) && s.values[p].imm != 0 { return q; }
        if ssa_is_const(s, q) && s.values[q].imm != 0 { return p; }
        if p != x.a || q != x.b { return ssa_binary(s, 0x71, p, q); }
        return c;
    }
    if x.op != 0x72 {
        s.steps -= 20;
        if s.steps < 0 { return c; }
        let dc = ssa_decide_compare(s, b, c);
        if dc != c { return dc; }
        return ssa_decide_masked(s, b, c, false);
    }
    let p = ssa_recall(s, b, x.a);
    let q = ssa_recall(s, b, x.b);
    if ssa_is_const(s, p) && s.values[p].imm != 0 || ssa_is_const(s, q) && s.values[q].imm != 0 { return ssa_const(s, 1); }
    if ssa_is_const(s, p) && s.values[p].imm == 0 { return q; }
    if ssa_is_const(s, q) && s.values[q].imm == 0 { return p; }
    if p != x.a || q != x.b { return ssa_binary(s, 0x72, p, q); }
    return c;
}

// The one value that all arguments of a phi are, or -1.
fn ssa_phi_value(s: const Ssa&, phi: i64) -> i64 {
    var one: i64 = -1;
    for k in 0..s.values[phi].b {
        let a = s.args[s.values[phi].a + k];
        if a < 0 { continue; }
        let x = ssa_find(s, a);
        if x == phi || x == one { continue; }
        if one >= 0 { return -1; }
        one = x;
    }
    return one;
}

fn ssa_fill(s: Ssa&, m: const wdec::Module&, params: i64) {
    s.work.clear();
    s.marks.clear();
    s.marks.resize(s.locals, 0);
    s.mark = 0;
    s.depth = 0;
    s.bounds.clear();
    ssa_find_live(s, m);
    s.pred_live.clear();
    s.pred_live.resize(s.pred_pool.len, false);
    if (s.guarded || s.exact) && x64_counts.len == 0 && s.order.len * s.locals > SSA_SIZE { s.failed = true; return; }
    for bi in 0..s.order.len {
        if s.failed { return; }
        let b = s.order[bi];
        s.current = b;
        var ways: i64 = 0;
        var back = false;
        for k in 0..s.blocks[b].preds {
            let p = s.pred_pool[s.blocks[b].pred + k];
            if s.blocks[p].rpo >= bi { back = true; continue; }
            if ssa_reaches(s, p, b) { s.pred_live[s.blocks[b].pred + k] = true; s.blocks[b].only = p; ways += 1; }
        }
        if ways != 1 || back { s.blocks[b].only = -1; }
        let reached = b == 0 || ways > 0;
        s.blocks[b].reached = reached;
        // The blocks above are done, so their branches stay as they are.
        if b != 0 {
            let dom = if s.blocks[b].only >= 0 { s.blocks[b].only } else { s.blocks[b].idom };
            s.blocks[b].gate = if ssa_gated(s, b) { b } else { s.blocks[dom].gate };
        }
        s.blocks[b].lo = s.list.len;
        s.blocks[b].hi = s.list.len;
        if !reached { continue; }
        if b == 0 {
            for p in 0..params {
                let k = s.kinds[p];
                let v = ssa_add_value(s, SsaValue { op: SO_PARAM, ty: if k == 4 { ST_INT } else { k }, zero: k == 4, imm: p as u64, .. });
                ssa_define(s, 0, p, v);
            }
            s.loads.clear();
        } else { ssa_merge_loads(s, b); }
        if s.blocks[b].body_len > 0 { ssa_enter_loop(s, m, b); }
        s.stack.clear();
        for _ in 0..s.blocks[b].h { s.stack.push(-1); }
        var r = s.blocks[b].first;
        var first = true;
        while r >= 0 {
            let range = s.ranges[r];
            if !first {
                // The condition of a branch that became a jump is still there.
                if range.out >= 0 && s.stack.len > range.out { s.stack.resize(range.out, -1); }
                let from = s.stack.len - range.moved;
                let to = range.h - range.moved;
                for k in 0..range.moved {
                    var v = s.stack[from + k];
                    if v < 0 && from != to { v = ssa_read(s, b, s.locals + from + k); }
                    s.trap_calls.push(v);
                }
                s.stack.resize(to, -1);
                for k in 0..range.moved { s.stack.push(s.trap_calls[s.trap_calls.len - range.moved + k]); }
                for _ in 0..range.moved { s.trap_calls.pop(); }
            }
            first = false;
            for ip in range.from..range.to { ssa_instruction(s, m, m.insns[ip]); }
            r = range.next;
        }
        let term = s.blocks[b].term;
        if term == SO_BRANCH || term == SO_TABLE {
            var c = ssa_pop(s);
            if term == SO_BRANCH {
                c = ssa_low(s, c);
                // The test for zero is part of the branch.
                while true {
                    let v = s.values[c];
                    if (v.op == 0x46 || v.op == 0x47) && ssa_is_const(s, v.b) && s.values[v.b].imm == 0 {
                        c = v.a;
                        if v.op == 0x46 { let t = s.blocks[b].s0; s.blocks[b].s0 = s.blocks[b].s1; s.blocks[b].s1 = t; }
                    } else { break; }
                }
                s.steps = SSA_RECALL;
                c = ssa_recall(s, b, c);
                if ssa_is_const(s, c) {
                    s.blocks[b].term = SO_JUMP;
                    if s.values[c].imm & 0xFFFFFFFF == 0 { s.blocks[b].s0 = s.blocks[b].s1; }
                    s.blocks[b].s1 = -1;
                }
            } else {
                let n = s.blocks[b].table_len - 1;
                if n > 0 {
                    s.tries = SSA_BOUND_STEPS;
                    var y = ssa_known(s, b, c, 4);
                    if y.lo >= 0 && y.hi < n {
                        s.blocks[b].table_checked = true;
                        s.blocks[b].table_zero = true;
                    } else if s.values[c].op == 0xA7 {
                        let inner = s.values[c].a;
                        s.tries = SSA_BOUND_STEPS;
                        y = ssa_known(s, b, inner, 4);
                        if y.lo >= 0 && y.hi < n {
                            s.blocks[b].table_checked = true;
                            s.blocks[b].table_zero = true;
                            c = inner;
                        }
                    } else if s.values[c].op == 0x6A && ssa_is_const(s, s.values[c].b) {
                        let ca = s.values[c].a;
                        let ck = s.values[s.values[c].b].imm & 0xFFFFFFFF;
                        var at = s.blocks[b].gate;
                        for _ in 0..4 {
                            if at == 0 { break; }
                            let p = s.blocks[at].idom;
                            if s.blocks[p].term == SO_BRANCH {
                                let gw = s.values[s.blocks[p].cond];
                                if gw.op >= 0x51 && gw.op <= 0x5A && ssa_is_const(s, gw.b) {
                                    let cand = gw.a as i64;
                                    let cv = s.values[cand];
                                    if cv.op == 0x7C && ssa_is_const(s, cv.b) && (s.values[cv.b].imm & 0xFFFFFFFF) == ck
                                        && (cv.a == ca || ssa_low(s, cv.a) == ca) {
                                        s.tries = SSA_BOUND_STEPS;
                                        y = ssa_known(s, b, cand, 4);
                                        if y.lo >= 0 && y.hi < n {
                                            s.blocks[b].table_checked = true;
                                            s.blocks[b].table_zero = true;
                                            c = cand;
                                            break;
                                        }
                                    }
                                }
                            }
                            at = s.blocks[p].gate;
                        }
                    }
                }
            }
            s.blocks[b].cond = c;
        } else if term == SO_RET {
            let first_arg = s.args.len;
            for _ in 0..s.results { s.args.push(-1); }
            var i = s.results;
            while i > 0 { i -= 1; let v = ssa_pop(s); s.args[first_arg + i] = v; }
            s.blocks[b].cond = first_arg;
        }
        // The index of a jump table with a single target is still there. ssa_order made that a jump.
        if s.stack.len > s.blocks[b].out { s.stack.resize(s.blocks[b].out, -1); }
        for v, i in s.stack { if v >= 0 { ssa_define(s, b, s.locals + i, v); } }
        s.blocks[b].hi = s.list.len;
        s.blocks[b].loads = s.load_pool.len;
        s.blocks[b].loads_len = s.loads.len;
        s.load_pool.append(s.loads);
        if s.values.len > 400000 { s.failed = true; }
        if s.failed { return; }
    }
    // The arguments that loops pass to their own start.
    var i: i64 = 0;
    while i < s.work.len {
        let phi = s.work[i];
        i += 1;
        let b = s.values[phi].bb;
        let variable = s.values[phi].imm as i64;
        var ty = s.values[phi].ty;
        for k in 0..s.blocks[b].preds {
            let p = s.pred_pool[s.blocks[b].pred + k];
            if !ssa_reaches(s, p, b) { continue; }
            let v = ssa_read(s, p, ssa_translate(s, p, b, variable));
            s.args[s.values[phi].a + k] = v;
            if variable >= s.locals && s.blocks[p].rpo < s.blocks[b].rpo { ty = s.values[v].ty; }
        }
        s.values[phi].ty = ty;
    }
    // Phis whose arguments are all one value are that value.
    var changed = true;
    while changed {
        changed = false;
        for b in s.order {
            var phi = s.blocks[b].phis;
            while phi >= 0 {
                let next = s.values[phi].next;
                if s.values[phi].same < 0 {
                    let one = ssa_phi_value(s, phi);
                    if one >= 0 { s.values[phi].same = one as! i32; changed = true; }
                }
                phi = next;
            }
        }
    }
    // Now that loop-header phi arguments are populated, fold `(phi & (n - 1)) <_u n` checks.
    var folded_branch = false;
    for b in s.order {
        if !s.blocks[b].reached || s.blocks[b].term != SO_BRANCH { continue; }
        let c = ssa_find(s, s.blocks[b].cond);
        let dc = ssa_decide_masked(s, b, c, true);
        if dc != c && ssa_is_const(s, dc) {
            s.blocks[b].cond = dc;
            s.blocks[b].term = SO_JUMP;
            if s.values[dc].imm & 0xFFFFFFFF == 0 { s.blocks[b].s0 = s.blocks[b].s1; }
            s.blocks[b].s1 = -1;
            folded_branch = true;
        }
    }
    if folded_branch {
        for i in 1..s.order.len {
            let b = s.order[i];
            if !s.blocks[b].reached { continue; }
            var live_in = false;
            for k in 0..s.blocks[b].preds {
                let p = s.pred_pool[s.blocks[b].pred + k];
                if s.blocks[p].rpo < i && s.blocks[p].reached && ssa_reaches(s, p, b) { live_in = true; break; }
            }
            if !live_in { s.blocks[b].reached = false; }
        }
    }
}
