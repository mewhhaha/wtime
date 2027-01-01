namespace waot;

import std;
import binary;
import aot.store_dwarf;
import aot.embedding_layout;

// x86-64 GP registers
let RAX: u8 = 0;
let RCX: u8 = 1;
let RDX: u8 = 2;
let RBX: u8 = 3;
let RSP: u8 = 4;
let RBP: u8 = 5;
let RSI: u8 = 6;
let RDI: u8 = 7;
let R8: u8 = 8;
let R9: u8 = 9;
let R10: u8 = 10;
let R11: u8 = 11;
let R12: u8 = 12;
let R13: u8 = 13;
let R14: u8 = 14;
let R15: u8 = 15;
// HW_CAPS_SLOT bits 0..1 share the library initialization word (bit 2).
// BEGIN standalone context (scripts/x64_context.py)
const CTX_BYTES: i32 = 1024;
const CTX_ENV_LIMIT: i32 = 64;
const CTX_CORE: i32 = 0; // [0, 48)
const HW_CAPS_SLOT: i32 = 48; // [48, 56)
const CLOCK_STEP: i32 = 56; // [56, 64)
const CLOCK_ORIGIN: i32 = 64; // [64, 72)
const TIMING_PATH: i32 = 72; // [72, 80)
const START_NS: i32 = 80; // [80, 88)
const END_NS: i32 = 88; // [88, 96)
const RESERVING: i32 = 96; // [96, 104)
const OUTPUT_LIMIT: i32 = 104; // [104, 112)
const DIR_COUNT: i32 = 112; // [112, 120)
const TABLE_BASE: i32 = 120; // [120, 128)
const DIR_FDS: i32 = 128; // [128, 384)
const ENV_COUNT: i32 = 384; // [384, 392)
const ENV_KEYS: i32 = 392; // [392, 904)
const ENVP: i32 = 904; // [904, 912)
const PROGRAM: i32 = 912; // [912, 920)
const CTX_PROFILE: i32 = 920; // [920, 928)
const FILE_WRITTEN: i32 = 928; // [928, 936)
const THREAD_CONTROL: i32 = 936; // [936, 944)
const OWNER_CONTROL: i32 = 944; // [944, 952)
const HOST_STATE: i32 = 952; // [952, 960)
const FAST_DISP_SLOT: i32 = 960; // [960, 968)
const CTX_MEM0_LEN: i32 = 968; // [968, 976)
const CTX_RESERVED: i32 = 976; // [976, 984)
const ROOT_GRANT: i32 = 984; // [984, 992)
const FORK_STATE: i32 = 992; // [992, 1000)
const FILE_BUFFER: i32 = 1000; // [1000, 1008)
// END standalone context
// --function-map: fast-entry label of each wasm function, then the finished
// "address index" lines.
var x64_map_functions: bool = false;
var x64_map_labels: i64[>..] = [];
var x64_map_text: u8[>..] = [];
var x64_huge_pages: bool = false; // set from --huge-pages before compilation
var x64_hot_code: i64 = 0; // with --block-counts, where the code ends that nearly all time goes to
var x64_optimize: bool = false; // set from --optimize before compilation
var x64_trusted_memory: bool = false; // set from --unsafe-no-memory-checks before compilation
var x64_stack_mib: i64 = 0; // set from --native-stack-mib
let MEM64_GUARD_TAIL: u64 = 0x400000; // 4 MiB PROT_NONE tail for standalone memory64 guard-page BCE

// Condition codes (0x80 + cc for jcc rel32, 0x90 + cc for setcc)
let CC_O: u8 = 0x0;
let CC_NO: u8 = 0x1;
let CC_B: u8 = 0x2;
let CC_AE: u8 = 0x3;
let CC_E: u8 = 0x4;
let CC_NE: u8 = 0x5;
let CC_BE: u8 = 0x6;
let CC_A: u8 = 0x7;
let CC_P: u8 = 0xA;
let CC_NP: u8 = 0xB;
let CC_L: u8 = 0xC;
let CC_GE: u8 = 0xD;
let CC_LE: u8 = 0xE;
let CC_G: u8 = 0xF;

struct X64Fixup {
    pos: i64 = 0,       // offset of rel32 or imm64 to patch
    label: i64 = 0,     // label index (kind 0/4/5), rodata offset (kind 1/2), or bss offset (kind 3)
    // Kinds 6 and 7 mark conditional and unconditional branches until compaction.
    kind: u8 = 0,       // 0 = rel32 code label, 1 = imm64 rodata, 2 = rip-rel32 rodata, 3 = rip-rel32 bss, 4 = inline table, 5 = Store table
}

const X64_LANES: i64 = 16;
const X64_PIECE_HEADER: i64 = 68;

// What the lanes of try_compile_x64_parallel share. Each piece ends up in its own slot of `handle`, or in `data` if there
// is one lane.
root struct X64ParallelBlobs {
    data: u8[>..] = [],
    ends: i64[>..] = [],
    live: u8[>..] = [],
    canon: i32[>..] = [],
    workers: i64[>..] = [],
    handle: i64 = -1,
    queue: i64 = -1, // hands out the pieces
    lanes: i64 = 1,
    pieces: i64 = 0,
    tag: i64 = 0,
    waiting: bool = true, // until x64_finish_pieces has run, pieces are still being compiled
    ok: bool = false,
    locals: i64 = 0,
    instructions: i64 = 0,
    type_work: i64 = 0,
}

struct X64CmpFact {
    lhs: u32 = 0,
    rhs: u32 = 0,
    imm: u64 = 0,
    cc: u8 = 0,
    w64: bool = false,
    rhs_imm: bool = false,
    active: bool = false,
}

struct X64Block {
    opcode: u16 = 0,
    start_lbl: i64 = 0,
    else_lbl: i64 = -1,
    end_lbl: i64 = 0,
    arity: i64 = 0,
    is_loop: bool = false,
    save_height: bool = true,
    outer_handler: i64 = -1,
    res_mode: u8 = 0, // 0=stack [RSP], 1=scalar in RAX, 2=v128 in XMM0
    has_else_cache: bool = false,
    restore_end_cache: bool = false,
    if_exits_always: bool = false,
    has_if_cmp: bool = false,
    if_cmp: X64CmpFact = X64CmpFact {},
    else_gpc: i32[5] = [-1, -1, -1, -1, -1],
    else_vc: i32[4] = [-1, -1, -1, -1],
    is_cold_outlined: bool = false,
    is_loop_tail: bool = false,
    cold_terminates: bool = false,
    cold_saved_relax: bool = false,
    cold_saved_first_lbl: i64 = 0,
    cold_lbl: i64 = -1,
    cold_code_start: i64 = 0,
    cold_fx_start: i64 = 0,
    cold_lbl_start: i64 = 0,
    cold_keep_vpair: bool = false,
    cold_vp_loc: i32 = -1,
    cold_vp_bbo: bool = false,
    cold_vp_lo_kind: u8 = 0,
    cold_vp_lo_reg: u8 = 0,
    cold_vp_lo_imm: u64 = 0,
    cold_vp_hi_kind: u8 = 0,
    cold_vp_hi_reg: u8 = 0,
    cold_vp_hi_imm: u64 = 0,
    is_switch_case: bool = false,
    kept_len: u8 = 0,
    kept_kind: u8[2] = [0, 0],
    kept_loc: u32[2] = [0, 0],
    kept_imm: u64[2] = [0, 0],
    kept_is64: bool[2] = [false, false],
    is_noop_block: bool = false,
    dom_active: bool = false,
}

struct X64Traps {
    bounds: i64,
    overflow: i64,
    divide: i64,
    table_bounds: i64,
    bad_call: i64,
    unreachable: i64,
    invalid_conversion: i64,
    unaligned: i64,
}

struct X64Leaf {
    start: i64 = 0,
    end: i64 = 0,
    first_fixup: i64 = 0,
    last_fixup: i64 = 0,
}

// A movable region begins at a Wasm control-flow boundary. The linker
// fills in its file placement after the entire function has been emitted.
struct X64Region {
    start: i64,
    ordinal: i64,
    falls_through: bool = true,
    slot: i64 = -1,
    hot: bool = true,
    dest: i64 = 0,
    maps: i64 = 0,
}

struct X64LeafInstruction {
    start: i64,
    end: i64,
    stack_disp: i32 = -1,
    reg: u8 = 0,
    wide: bool = false,
    store: bool = false,
}

const VS_FAST_ARGS: u8[5] = [7, 2, 1, 0, 11]; // RDI, RDX, RCX, RAX, R11 (disjoint from VS_PIN_REGS!)

struct X64NumericLeaf {
    start: u32 = 0,
    len: u16 = 0,
    reserve: u16 = 0,
    xmm_len: u16 = 0,
    pair_len: u8 = 0,
    clamp_f64: bool = false,
    sum_squares: bool = false,
    preserves_high_xmm: bool = false,
}

struct X64Branch {
    fixup: i64,
    pos: i64,
    target: i64,
    saved: i64,
    short: bool = false,
}

root struct X64Asm {
    stable_pairs: bool[>..] = [],
    checked_leaves: bool[>..] = [],
    numeric_leaves: X64NumericLeaf[>..] = [],
    numeric_code: u8[>..] = [],
    platform_call: i64 = -1,
    object: EmbeddingObject&? = null,
    windows_abi: bool = false,
    tls_table: i64 = -1,
    isa: i32 = 2,
    has_hw_caps: bool = false,
    crc32_ro_off: i64 = -1,
    grow_helper: i64 = -1,
    grow_used: bool = false,
    small: bool = false,
    small_chk_base: i64 = -1,
    small_chk_used: u64[3] = [0, 0, 0],
    compress: bool = false,
    streaming: bool = false, // Only the current function body is decoded.
    relax_store: bool = false,
    relax_branches: bool = false,
    rx_fixup_start: i64 = -1,
    rx_bounds_lbl: i64 = -1,
    rx_island_lbl: i64 = -1,
    rx_island_pos: i64 = -1,
    rx_split: i64 = -1,
    branches: X64Branch[>..] = [],
    rx_prefix: i64[>..] = [],
    rx_fwd: i64[>..] = [],
    last_push_end: i64 = -1,
    last_push_len: u8 = 0,
    last_push_reg: u8 = 0,
    last_label_end: i64 = -1,
    zero_end: i64 = -1, // where code ends whose flags tell whether zero_reg is zero
    zero_reg: u8 = 0,
    zero_cc: u8 = 0, // the condition for not zero
    zero_wide: bool = false,
    zero_exact: bool = false, // the flags are all as after a test of zero_reg
    cmp_end: i64 = -1, // where code ends whose flags hold cmp cmp_a, (cmp_imm | cmp_b)
    cmp_a: u8 = 0,
    cmp_b: u8 = 0,
    cmp_wide: bool = false,
    cmp_is_imm: bool = false,
    cmp_imm: i32 = 0,
    vex: bool = false, // Encode packed operations with three operands.
    vec: X64Vec = X64Vec {},
    // Preserve rel32 fixups when an incremental body branches into
    // another body or a shared stub. Local short jumps can move intact.
    first_local_label: i64 = 0,
    scrub_library: bool = false,
    integer_library: bool = false,
    typed_callbacks: bool = false,
    direct_exports: bool = false,
    outlining: bool = false,
    leaf_instructions: X64LeafInstruction[>..] = [],
    short_guards: X64LeafInstruction[>..] = [],
    recording_layout: bool = false,
    splitting: bool = false,
    regions: X64Region[>..] = [],
    native_program: bool = false,
    implicit_guards: bool = false,
    implicit_guards64: bool = false,
    // --unsafe-no-memory-checks: memory64 accesses rely on the reservation
    // faulting. An address past the reservation is not caught.
    trusted64: bool = false,
    static_table0: bool = false,
    static_table0_slots: i32[>..] = [],
    free_r13_r14: bool = false,
    free_r13: bool = false,
    host_init: i64 = -1, // sets up a --host module's memory
    mem0_len_slot: i32 = CTX_MEM0_LEN,
    globals_offset: i32 = CTX_BYTES,
    free_r14: bool = false,
    callback: i64 = -1, // with --optimize, where imports enter goose.reserve. They are written before view is known
    view: i64 = 0, // if not 0, R14 holds the address of memory 0 plus this instead of the globals
    import_ref_state: u8 = 0, // 0=unknown, 1=false, 2=true
    cold_outlining: bool = false,
    cold_depth: i32 = 0,
    cold_code: u8[>..] = [],
    cold_fixups: X64Fixup[>..] = [],
    cold_lbl_ids: i64[>..] = [],
    cold_lbl_offs: i64[>..] = [],
    ltail_owner: i64 = -1,
    ltail_code: u8[>..] = [],
    ltail_fixups: X64Fixup[>..] = [],
    ltail_lbl_ids: i64[>..] = [],
    ltail_lbl_offs: i64[>..] = [],
    ltail_stub_off: i64[>..] = [],
    ltail_stub_len: i64[>..] = [],
    ltail_stub_fx0: i64[>..] = [],
    ltail_stub_fxn: i64[>..] = [],
    always_throws: bool[>..] = [],
    vec_ro_offs: i64[>..] = [],
    f64_ro_offs: i64[>..] = [],
    // Standalone instances use private heap state and local type indices.
    native_gc: bool = false,
    native_collect: i64 = -1,
    gc_state: i32 = 144,
    gc_elements: i32 = 184,
    gc_reserve_bytes: u64 = 0,
    extra_end: i32 = 16368,
    profile_base: i32 = CTX_PROFILE,
    signal_state: bool = false,
    // Standalone executables that import env::wt_snapshot.
    snapshot_slot: i64 = -1, // .rodata offset of { image file offset, header size, globals size, whether it is light }
    snapshot_resume: i64 = -1, // function index of the wt_resume export
    snapshot_restore: i64 = -1, // label of the startup support function
    snapshot_init: i64 = -1,
    region_meta: i64 = -1,
    region_count: i64 = 0,
    code: u8[>..] = [],
    rodata: u8[>..] = [],
    labels: i64[>..] = [],
    fixups: X64Fixup[>..] = [],
    // Store ABI 5 return addresses and frame-relative root displacements.
    exceptions: bool = false,
    can_throw: bool[>..] = [],
    tail_target: bool[>..] = [],
    uses_r13: bool[>..] = [],
    uses_r14: bool[>..] = [],
    exception_offset: i32 = 0,
    exception_bytes: i32 = 0,
    uncaught: i64 = -1,
    exception_full: i64 = -1,
    caller_guards: bool = false,
    optimize_store: bool = true,
    compact_store: bool = false,
    debug_info: bool = false,
    baseline: bool = false,
    frame_push: i64 = -1,
    frame_end: i64 = 0,
    returns: ReturnSites = ReturnSites {},
    collect: i64 = -1,
    collect_nested: i64 = -1,
    cold: u8[>..] = [],
    cont_op: i64 = -1,
    refill: i64 = -1,
    // A definition reached only via the Store ABI can share a frame
    // with its argument adapter. Return directly to its result packer.
    store_finish: i64 = -1,
    store_prefix: u32 = 0,
    tail_args: i32 = 0,
    collect_return: i64 = -1,
    next_map: i64 = 0,
    safepoints: u8[>..] = [],
    roots: u32[>..] = [],
    fixed_calls: i64[>..] = [],
    leaves: X64Leaf[>..] = [],
    leaf_code: u8[>..] = [],
    leaf_fixups: X64Fixup[>..] = [],
    pre_hr_words: u64[>..] = [],
    rx_tmp: u8[>..] = [],
}

// Branches inside a leaf retain their displacements. References to shared
// traps and read-only data need a relocation at each copy of the body.
fn x64_expand_leaf(a: X64Asm&, leaf: X64Leaf) {
    let delta = a.code.len-leaf.start;
    a.code.append(a.leaf_code[leaf.start..leaf.end]);
    for fx in a.leaf_fixups[leaf.first_fixup..leaf.last_fixup] {
        a.fixups.push(X64Fixup { fx.pos+delta,fx.label,fx.kind });
    }
}

fn x64_new_label(a: X64Asm&) -> i64 {
    let id = a.labels.len;
    a.labels.push(-1);
    return id;
}

fn x64_bind(a: X64Asm&, lbl: i64) {
    a.labels[lbl] = a.code.len;
    a.last_label_end = a.code.len;
}

// A function starts on a 32-byte boundary. One that fits in 32 bytes then never
// spreads over two cache lines, which costs up to a third of its time.
fn x64_align_entry(a: X64Asm&) {
    if !a.baseline { x64_align(a, 32); }
}
fn x64_align16(a: X64Asm&) { x64_align(a, 16); }
// Pad with canonical multi-byte NOPs so that the next instruction starts at a
// multiple of `to`, a power of two.
fn x64_align(a: X64Asm&, to: i64) {
    if a.small { return; }
    let rem = -a.code.len & (to - 1);
    if rem == 0 { return; }
    var left = rem;
    while left >= 8 {
        a.code.append("\x0f\x1f\x84\x00\x00\x00\x00\x00");
        left -= 8;
    }
    if left == 7 { a.code.append("\x0f\x1f\x80\x00\x00\x00\x00"); }
    else if left == 6 { a.code.append("\x66\x0f\x1f\x44\x00\x00"); }
    else if left == 5 { a.code.append("\x0f\x1f\x44\x00\x00"); }
    else if left == 4 { a.code.append("\x0f\x1f\x40\x00"); }
    else if left == 3 { a.code.append("\x0f\x1f\x00"); }
    else if left == 2 { a.code.append("\x66\x90"); }
    else if left == 1 { a.code.push(0x90); }
}

fn x64_add_rodata(a: X64Asm&, bytes: const u8[:]) -> i64 {
    let off = a.rodata.len;
    a.rodata.append(bytes);
    return off;
}

fn x64_rex(a: X64Asm&, w: bool, r: u8, x: u8, b: u8) {
    let rex: u8 = (if w { 0x48 } else { 0x40 }) | ((r & 8) >> 1) | ((x & 8) >> 2) | ((b & 8) >> 3);
    if rex != 0x40 { a.code.push(rex); }
}

fn x64_rex_byte(a: X64Asm&, w: bool, r: u8, x: u8, b: u8) {
    let rex: u8 = (if w { 0x48 } else { 0x40 }) | ((r & 8) >> 1) | ((x & 8) >> 2) | ((b & 8) >> 3);
    if rex != 0x40 || r >= 4 || b >= 4 { a.code.push(rex); }
}

inline fn x64_modrm_reg(a: X64Asm&, reg: u8, rm: u8) {
    a.code.push(0xC0 | ((reg & 7) << 3) | (rm & 7));
}

fn x64_modrm_disp(a: X64Asm&, reg: u8, base: u8, disp: i32) {
    let b7 = base & 7;
    let r7 = (reg & 7) << 3;
    if disp == 0 && b7 != 5 {
        a.code.push(r7 | b7);
        if b7 == 4 { a.code.push(0x24); }
    } else if disp >= -128 && disp <= 127 {
        a.code.push(0x40 | r7 | b7);
        if b7 == 4 { a.code.push(0x24); }
        a.code.push(disp as! u8);
    } else {
        a.code.push(0x80 | r7 | b7);
        if b7 == 4 { a.code.push(0x24); }
        { let _u = (disp) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    }
}

fn x64_modrm_sib(a: X64Asm&, reg: u8, base: u8, idx: u8) {
    // [base + idx * 1 + 0]
    let b7 = base & 7;
    let i7 = idx & 7;
    let r7 = (reg & 7) << 3;
    if b7 == 5 {
        a.code.push(0x44 | r7);
        a.code.push((i7 << 3) | b7);
        a.code.push(0);
    } else {
        a.code.push(0x04 | r7);
        a.code.push((i7 << 3) | b7);
    }
}

fn x64_modrm_sib_disp(a: X64Asm&, reg: u8, base: u8, idx: u8, disp: i32, scale: u8 = 0) {
    // [base + idx * (1 << scale) + disp]; idx must not be RSP/R12
    let b7 = base & 7;
    let i7 = idx & 7;
    let r7 = (reg & 7) << 3;
    let sib = (scale << 6) | (i7 << 3) | b7;
    if disp == 0 && b7 != 5 {
        a.code.push(0x04 | r7);
        a.code.push(sib);
    } else if disp >= -128 && disp <= 127 {
        a.code.push(0x44 | r7);
        a.code.push(sib);
        a.code.push(disp as! u8);
    } else {
        a.code.push(0x84 | r7);
        a.code.push(sib);
        { let _u = (disp) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    }
}

fn x64_push(a: X64Asm&, r: u8) {
    let start = a.code.len;
    if (r & 8) != 0 { a.code.push(0x41); }
    a.code.push(0x50 | (r & 7));
    a.last_push_end = a.code.len;
    a.last_push_len = (a.code.len - start) as u8;
    a.last_push_reg = r;
}

fn x64_pop(a: X64Asm&, r: u8) {
    if !a.recording_layout && !a.splitting && !a.outlining && !a.debug_info
        && a.last_push_end == a.code.len && a.last_label_end < a.code.len
        && a.last_push_reg == r && a.code.len >= (a.last_push_len as i64) {
        let _ = a.code.pop();
        if a.last_push_len == 2 { let _ = a.code.pop(); }
        a.last_push_end = -1;
        a.vec.end = -1;
        return;
    }
    if (r & 8) != 0 { a.code.push(0x41); }
    a.code.push(0x58 | (r & 7));
}

fn x64_push_m(a: X64Asm&, base: u8, disp: i32) {
    if (base & 8) != 0 { a.code.push(0x41); }
    a.code.push(0xFF);
    x64_modrm_disp(a, 6, base, disp);
}

fn x64_global_address(a: const X64Asm&, index: i32) -> u8, i32 {
    if a.free_r13_r14 || a.free_r14 || a.view != 0 { return R15, a.globals_offset + index*8; }
    return R14, index*8;
}

// The address base must be independent of RSP. pop computes the
// destination address after advancing the stack pointer.
fn x64_stack_slot(a: X64Asm&, base: u8, disp: i32, push: bool) {
    x64_rex(a,false,0,0,base);
    a.code.push(if push { 0xff } else { 0x8f });
    x64_modrm_disp(a,if push { 6 } else { 0 },base,disp);
}

fn x64_lea_disp(a: X64Asm&, dst: u8, base: u8, disp: i32) {
    x64_rex(a,true,dst,0,base);
    a.code.push(0x8d);
    x64_modrm_disp(a,dst,base,disp);
}

// Points R14 into memory 0 once the globals are set.
fn x64_set_view(a: X64Asm&) {
    if a.view > 0x7FFFFFFF { x64_mov_ri64(a, R14, a.view as! u64); x64_add_rr(a, true, R14, R12); }
    else if a.view != 0 { x64_lea_disp(a, R14, R12, a.view as! i32); }
}

// Gives R14 its usual content again, before a call that does not return from a function that uses it for a local.
fn x64_reset_r14(a: X64Asm&, globals: i32) {
    if a.view != 0 { x64_set_view(a); } else { x64_lea_disp(a, R14, R15, globals); }
}

fn x64_lea_disp_w(a: X64Asm&, w64: bool, dst: u8, base: u8, disp: i32) {
    x64_rex(a, w64, dst, 0, base);
    a.code.push(0x8d);
    x64_modrm_disp(a, dst, base, disp);
}

// dst = idx * (1 << scale) + disp. idx must not be RSP.
fn x64_lea_scaled(a: X64Asm&, dst: u8, idx: u8, scale: u8, disp: i32) {
    x64_rex(a, true, dst, idx, 0);
    let bits = disp as! u32;
    a.code.append([0x8d, 0x04 | ((dst & 7) << 3), (scale << 6) | ((idx & 7) << 3) | 5,
                   bits as! u8, (bits >> 8) as! u8, (bits >> 16) as! u8, (bits >> 24) as! u8]);
}

fn x64_lea_sib_w(a: X64Asm&, w64: bool, dst: u8, base: u8, idx: u8) {
    x64_rex(a, w64, dst, idx, base);
    a.code.push(0x8d);
    x64_modrm_sib(a, dst, base, idx);
}

fn x64_lea_sib_scale_w(a: X64Asm&, w64: bool, dst: u8, base: u8, idx: u8, scale: u8) {
    // [base + idx * (1<<scale)]; idx must not be RSP (4)
    x64_rex(a, w64, dst, idx, base);
    a.code.push(0x8d);
    let b7 = base & 7;
    let i7 = idx & 7;
    let r7 = (dst & 7) << 3;
    let sib = (scale << 6) | (i7 << 3) | b7;
    if b7 == 5 {
        a.code.push(0x44 | r7);
        a.code.push(sib);
        a.code.push(0);
    } else {
        a.code.push(0x04 | r7);
        a.code.push(sib);
    }
}

fn x64_ret(a: X64Asm&) { a.code.push(0xC3); }
fn x64_nop(a: X64Asm&) { a.code.push(0x90); }
fn x64_ud2(a: X64Asm&) { a.code.push(0x0F); a.code.push(0x0B); }
// Ends a thread that a tool's platform started, see macos.goose and windows.goose. Returns on the main thread.
let PLATFORM_THREAD_EXIT: u32 = 0x10007;

fn x64_syscall(a: X64Asm&) {
    if a.platform_call >= 0 { x64_call(a,a.platform_call); }
    else { a.code.append([0x0f,0x05]); }
}
fn x64_cdq(a: X64Asm&) { a.code.push(0x99); }
fn x64_cqo(a: X64Asm&) { a.code.push(0x48); a.code.push(0x99); }

fn x64_mov_rr(a: X64Asm&, w64: bool, dst: u8, src: u8) {
    if w64 && dst == src { return; }
    let start = a.code.len;
    x64_rex(a, w64, src, 0, dst);
    a.code.push(0x89);
    x64_modrm_reg(a, src, dst);
    if a.outlining && dst != RSP && src != RSP { a.leaf_instructions.push(X64LeafInstruction { start: start,end: a.code.len, .. }); }
}

fn x64_xchg_rr(a: X64Asm&, r1: u8, r2: u8) {
    x64_rex(a, true, r1, 0, r2);
    a.code.push(0x87);
    x64_modrm_reg(a, r1, r2);
}

fn x64_mov_ri64(a: X64Asm&, dst: u8, imm: u64) {
    let start = a.code.len;
    if imm <= 0xFFFFFFFF {
        x64_rex(a, false, 0, 0, dst);
        a.code.push(0xB8 | (dst & 7));
        { let _u: u32 = imm as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    } else if ((imm as! i32) as i64 as! u64) == imm {
        x64_rex(a, true, 0, 0, dst);
        a.code.push(0xC7);
        x64_modrm_reg(a, 0, dst);
        { let _u = (imm as! i32) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    } else {
        x64_rex(a, true, 0, 0, dst);
        a.code.push(0xB8 | (dst & 7));
        { let _u: u64 = imm; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8, (_u >> 32) as! u8, (_u >> 40) as! u8, (_u >> 48) as! u8, (_u >> 56) as! u8]); }
    }
    if a.outlining && dst != RSP { a.leaf_instructions.push(X64LeafInstruction { start: start,end: a.code.len, .. }); }
}

fn x64_mov_ri32(a: X64Asm&, dst: u8, imm: u32) {
    let start = a.code.len;
    x64_rex(a, false, 0, 0, dst);
    a.code.push(0xB8 | (dst & 7));
    { let _u: u32 = imm; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    if a.outlining && dst != RSP { a.leaf_instructions.push(X64LeafInstruction { start: start,end: a.code.len, .. }); }
}

fn x64_mov_ri_opt(a: X64Asm&, w64: bool, dst: u8, imm: u64) {
    if imm == 0 {
        x64_xor_rr(a, false, dst, dst);
    } else if !w64 {
        x64_mov_ri32(a, dst, imm as! u32);
    } else {
        x64_mov_ri64(a, dst, imm);
    }
}

fn x64_push_imm32(a: X64Asm&, imm: i32) {
    if imm >= -128 && imm <= 127 {
        a.code.push(0x6A);
        a.code.push(imm as! u8);
    } else {
        a.code.push(0x68);
        { let _u = (imm) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    }
}

fn x64_mov_mi32(a: X64Asm&, w64: bool, base: u8, disp: i32, imm: i32) {
    x64_rex(a, w64, 0, 0, base);
    a.code.push(0xC7);
    x64_modrm_disp(a, 0, base, disp);
    { let _u = (imm) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
}

fn x64_mov_mi16(a: X64Asm&, base: u8, disp: i32, imm: u16) {
    a.code.push(0x66);
    x64_rex(a, false, 0, 0, base);
    a.code.push(0xC7);
    x64_modrm_disp(a, 0, base, disp);
    binary::write_u16le(a.code, imm);
}

fn x64_mov_mi8(a: X64Asm&, base: u8, disp: i32, imm: u8) {
    x64_rex(a, false, 0, 0, base);
    a.code.push(0xC6);
    x64_modrm_disp(a, 0, base, disp);
    a.code.push(imm);
}

fn x64_cmp_mi8(a: X64Asm&, w64: bool, base: u8, disp: i32, imm: i8) {
    x64_rex(a, w64, 0, 0, base);
    a.code.push(0x83);
    x64_modrm_disp(a, 7, base, disp);
    a.code.push(imm as! u8);
}

fn x64_mov_rodata_addr(a: X64Asm&, dst: u8, ro_off: i64) {
    x64_lea_rip(a, dst, 2, ro_off);
}

fn x64_lea_rip(a: X64Asm&, dst: u8, kind: u8, off: i64) {
    // LEA dst, [RIP + disp32]
    x64_rex(a, true, dst, 0, 0);
    a.code.push(0x8D);
    a.code.push(((dst & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: off, kind: kind });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

// Only fixed nonnegative stack slots are above the helper return
// address. Record operands so displacement width is chosen again.
fn x64_record_move(a: X64Asm&, start: i64, base: u8, disp: i32, reg: u8, wide: bool, store: bool) {
    if base == RSP && (disp < 0 || disp > 2147483639) { return; }
    a.leaf_instructions.push(X64LeafInstruction { start,a.code.len,if base == RSP { disp+8 } else { -1 },reg,wide,store });
}

fn x64_mov_rm(a: X64Asm&, w64: bool, dst: u8, base: u8, disp: i32) {
    let start = a.code.len;
    x64_rex(a, w64, dst, 0, base);
    a.code.push(0x8B);
    x64_modrm_disp(a, dst, base, disp);
    if a.outlining && dst != RSP { x64_record_move(a,start,base,disp,dst,w64,false); }
}

fn x64_mov_mr(a: X64Asm&, w64: bool, base: u8, disp: i32, src: u8) {
    let start = a.code.len;
    x64_rex(a, w64, src, 0, base);
    a.code.push(0x89);
    x64_modrm_disp(a, src, base, disp);
    if a.outlining && src != RSP { x64_record_move(a,start,base,disp,src,w64,true); }
}

// Indexed memory loads/stores [base + idx]
fn x64_load_idx64(a: X64Asm&, dst: u8, base: u8, idx: u8) {
    x64_rex(a, true, dst, idx, base);
    a.code.push(0x8B);
    x64_modrm_sib(a, dst, base, idx);
}

fn x64_load_idx32(a: X64Asm&, dst: u8, base: u8, idx: u8) {
    x64_rex(a, false, dst, idx, base);
    a.code.push(0x8B);
    x64_modrm_sib(a, dst, base, idx);
}

fn x64_load_idx16_zx(a: X64Asm&, dst: u8, base: u8, idx: u8) {
    x64_rex(a, false, dst, idx, base);
    a.code.push(0x0F); a.code.push(0xB7);
    x64_modrm_sib(a, dst, base, idx);
}

fn x64_load_idx16_sx(a: X64Asm&, w64: bool, dst: u8, base: u8, idx: u8) {
    x64_rex(a, w64, dst, idx, base);
    a.code.push(0x0F); a.code.push(0xBF);
    x64_modrm_sib(a, dst, base, idx);
}

fn x64_load_idx8_zx(a: X64Asm&, dst: u8, base: u8, idx: u8) {
    x64_rex(a, false, dst, idx, base);
    a.code.push(0x0F); a.code.push(0xB6);
    x64_modrm_sib(a, dst, base, idx);
}

fn x64_load_idx8_sx(a: X64Asm&, w64: bool, dst: u8, base: u8, idx: u8) {
    x64_rex(a, w64, dst, idx, base);
    a.code.push(0x0F); a.code.push(0xBE);
    x64_modrm_sib(a, dst, base, idx);
}

fn x64_load_idx32_sx64(a: X64Asm&, dst: u8, base: u8, idx: u8) {
    x64_rex(a, true, dst, idx, base);
    a.code.push(0x63);
    x64_modrm_sib(a, dst, base, idx);
}

fn x64_store_idx64(a: X64Asm&, base: u8, idx: u8, src: u8) {
    x64_rex(a, true, src, idx, base);
    a.code.push(0x89);
    x64_modrm_sib(a, src, base, idx);
}

fn x64_store_idx32(a: X64Asm&, base: u8, idx: u8, src: u8) {
    x64_rex(a, false, src, idx, base);
    a.code.push(0x89);
    x64_modrm_sib(a, src, base, idx);
}

fn x64_store_idx16(a: X64Asm&, base: u8, idx: u8, src: u8) {
    a.code.push(0x66);
    x64_rex(a, false, src, idx, base);
    a.code.push(0x89);
    x64_modrm_sib(a, src, base, idx);
}

fn x64_store_idx8(a: X64Asm&, base: u8, idx: u8, src: u8) {
    x64_rex_byte(a, false, src, idx, base);
    a.code.push(0x88);
    x64_modrm_sib(a, src, base, idx);
}

// Indexed memory loads/stores [base + idx * (1 << scale) + disp]
fn x64_load_idx64_d(a: X64Asm&, dst: u8, base: u8, idx: u8, disp: i32, scale: u8 = 0) {
    x64_rex(a, true, dst, idx, base);
    a.code.push(0x8B);
    x64_modrm_sib_disp(a, dst, base, idx, disp, scale);
}

fn x64_load_idx32_d(a: X64Asm&, dst: u8, base: u8, idx: u8, disp: i32, scale: u8 = 0) {
    x64_rex(a, false, dst, idx, base);
    a.code.push(0x8B);
    x64_modrm_sib_disp(a, dst, base, idx, disp, scale);
}

fn x64_load_idx16_zx_d(a: X64Asm&, dst: u8, base: u8, idx: u8, disp: i32, scale: u8 = 0) {
    x64_rex(a, false, dst, idx, base);
    a.code.push(0x0F); a.code.push(0xB7);
    x64_modrm_sib_disp(a, dst, base, idx, disp, scale);
}

fn x64_load_idx16_sx_d(a: X64Asm&, w64: bool, dst: u8, base: u8, idx: u8, disp: i32, scale: u8 = 0) {
    x64_rex(a, w64, dst, idx, base);
    a.code.push(0x0F); a.code.push(0xBF);
    x64_modrm_sib_disp(a, dst, base, idx, disp, scale);
}

fn x64_load_idx8_zx_d(a: X64Asm&, dst: u8, base: u8, idx: u8, disp: i32, scale: u8 = 0) {
    x64_rex(a, false, dst, idx, base);
    a.code.push(0x0F); a.code.push(0xB6);
    x64_modrm_sib_disp(a, dst, base, idx, disp, scale);
}

fn x64_load_idx8_sx_d(a: X64Asm&, w64: bool, dst: u8, base: u8, idx: u8, disp: i32, scale: u8 = 0) {
    x64_rex(a, w64, dst, idx, base);
    a.code.push(0x0F); a.code.push(0xBE);
    x64_modrm_sib_disp(a, dst, base, idx, disp, scale);
}

fn x64_load_idx32_sx64_d(a: X64Asm&, dst: u8, base: u8, idx: u8, disp: i32, scale: u8 = 0) {
    x64_rex(a, true, dst, idx, base);
    a.code.push(0x63);
    x64_modrm_sib_disp(a, dst, base, idx, disp, scale);
}

fn x64_store_idx64_d(a: X64Asm&, base: u8, idx: u8, src: u8, disp: i32, scale: u8 = 0) {
    x64_rex(a, true, src, idx, base);
    a.code.push(0x89);
    x64_modrm_sib_disp(a, src, base, idx, disp, scale);
}

fn x64_store_idx32_d(a: X64Asm&, base: u8, idx: u8, src: u8, disp: i32, scale: u8 = 0) {
    x64_rex(a, false, src, idx, base);
    a.code.push(0x89);
    x64_modrm_sib_disp(a, src, base, idx, disp, scale);
}

fn x64_store_idx16_d(a: X64Asm&, base: u8, idx: u8, src: u8, disp: i32, scale: u8 = 0) {
    a.code.push(0x66);
    x64_rex(a, false, src, idx, base);
    a.code.push(0x89);
    x64_modrm_sib_disp(a, src, base, idx, disp, scale);
}

fn x64_store_idx8_d(a: X64Asm&, base: u8, idx: u8, src: u8, disp: i32, scale: u8 = 0) {
    x64_rex_byte(a, false, src, idx, base);
    a.code.push(0x88);
    x64_modrm_sib_disp(a, src, base, idx, disp, scale);
}

fn x64_store_idx64_imm32_d(a: X64Asm&, base: u8, idx: u8, imm: i32, disp: i32, scale: u8 = 0) {
    x64_rex(a, true, 0, idx, base);
    a.code.push(0xC7);
    x64_modrm_sib_disp(a, 0, base, idx, disp, scale);
    { let _u = (imm) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
}

fn x64_store_idx32_imm32_d(a: X64Asm&, base: u8, idx: u8, imm: i32, disp: i32, scale: u8 = 0) {
    x64_rex(a, false, 0, idx, base);
    a.code.push(0xC7);
    x64_modrm_sib_disp(a, 0, base, idx, disp, scale);
    { let _u = (imm) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
}

fn x64_store_idx16_imm16_d(a: X64Asm&, base: u8, idx: u8, imm: u16, disp: i32, scale: u8 = 0) {
    a.code.push(0x66);
    x64_rex(a, false, 0, idx, base);
    a.code.push(0xC7);
    x64_modrm_sib_disp(a, 0, base, idx, disp, scale);
    binary::write_u16le(a.code, imm);
}

fn x64_store_idx8_imm8_d(a: X64Asm&, base: u8, idx: u8, imm: u8, disp: i32, scale: u8 = 0) {
    x64_rex(a, false, 0, idx, base);
    a.code.push(0xC6);
    x64_modrm_sib_disp(a, 0, base, idx, disp, scale);
    a.code.push(imm);
}

// Direct base+disp loads/stores for constant-offset memory accesses [base + disp]
fn x64_load_disp16_zx(a: X64Asm&, dst: u8, base: u8, disp: i32) {
    x64_rex(a, false, dst, 0, base);
    a.code.push(0x0F); a.code.push(0xB7);
    x64_modrm_disp(a, dst, base, disp);
}

fn x64_load_disp16_sx(a: X64Asm&, w64: bool, dst: u8, base: u8, disp: i32) {
    x64_rex(a, w64, dst, 0, base);
    a.code.push(0x0F); a.code.push(0xBF);
    x64_modrm_disp(a, dst, base, disp);
}

fn x64_load_disp8_zx(a: X64Asm&, dst: u8, base: u8, disp: i32) {
    x64_rex(a, false, dst, 0, base);
    a.code.push(0x0F); a.code.push(0xB6);
    x64_modrm_disp(a, dst, base, disp);
}

fn x64_load_disp8_sx(a: X64Asm&, w64: bool, dst: u8, base: u8, disp: i32) {
    x64_rex(a, w64, dst, 0, base);
    a.code.push(0x0F); a.code.push(0xBE);
    x64_modrm_disp(a, dst, base, disp);
}

fn x64_load_disp32_sx64(a: X64Asm&, dst: u8, base: u8, disp: i32) {
    x64_rex(a, true, dst, 0, base);
    a.code.push(0x63);
    x64_modrm_disp(a, dst, base, disp);
}

fn x64_store_disp16(a: X64Asm&, base: u8, disp: i32, src: u8) {
    a.code.push(0x66);
    x64_rex(a, false, src, 0, base);
    a.code.push(0x89);
    x64_modrm_disp(a, src, base, disp);
}

fn x64_store_disp8(a: X64Asm&, base: u8, disp: i32, src: u8) {
    x64_rex_byte(a, false, src, 0, base);
    a.code.push(0x88);
    x64_modrm_disp(a, src, base, disp);
}

// ALU r/r
fn x64_alu_rr(a: X64Asm&, w64: bool, op: u8, dst: u8, src: u8) {
    let start = a.code.len;
    x64_rex(a, w64, src, 0, dst);
    a.code.push(op);
    x64_modrm_reg(a, src, dst);
    if a.outlining && dst != RSP && src != RSP { a.leaf_instructions.push(X64LeafInstruction { start: start,end: a.code.len, .. }); }
}

fn x64_add_rr(a: X64Asm&, w64: bool, d: u8, s: u8) { x64_alu_rr(a, w64, 0x01, d, s); }
fn x64_or_rr(a: X64Asm&, w64: bool, d: u8, s: u8) { x64_alu_rr(a, w64, 0x09, d, s); }
fn x64_and_rr(a: X64Asm&, w64: bool, d: u8, s: u8) { x64_alu_rr(a, w64, 0x21, d, s); }
fn x64_sub_rr(a: X64Asm&, w64: bool, d: u8, s: u8) { x64_alu_rr(a, w64, 0x29, d, s); }
fn x64_xor_rr(a: X64Asm&, w64: bool, d: u8, s: u8) { x64_alu_rr(a, w64, 0x31, d, s); }
fn x64_cmp_rr(a: X64Asm&, w64: bool, d: u8, s: u8) { x64_alu_rr(a, w64, 0x39, d, s); }
fn x64_test_rr(a: X64Asm&, w64: bool, d: u8, s: u8) { x64_alu_rr(a, w64, 0x85, d, s); }

fn x64_add_ri(a: X64Asm&, w64: bool, dst: u8, imm: i32) {
    let start = a.code.len;
    x64_rex(a, w64, 0, 0, dst);
    if imm >= -128 && imm <= 127 {
        a.code.push(0x83);
        x64_modrm_reg(a, 0, dst);
        a.code.push(imm as! u8);
    } else {
        a.code.push(0x81);
        x64_modrm_reg(a, 0, dst);
        { let _u = (imm) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    }
    if a.outlining && dst != RSP { a.leaf_instructions.push(X64LeafInstruction { start: start,end: a.code.len, .. }); }
}

// Win64 embedders borrow an arbitrary caller's stack. A single large
// subtraction can skip the guard page that extends its committed extent.
// Each 4 KiB step must touch memory before the next stack adjustment.
fn x64_reserve_stack(a: X64Asm&, bytes: i32, probe: bool) {
    var left = bytes;
    if probe {
        while left >= 4096 {
            x64_sub_ri(a,true,RSP,4096);
            x64_cmp_mi8(a,false,RSP,0,0);
            left -= 4096;
        }
    }
    if left != 0 { x64_sub_ri(a,true,RSP,left); }
}

fn x64_sub_ri(a: X64Asm&, w64: bool, dst: u8, imm: i32) {
    let start = a.code.len;
    x64_rex(a, w64, 0, 0, dst);
    if imm >= -128 && imm <= 127 {
        a.code.push(0x83);
        x64_modrm_reg(a, 5, dst);
        a.code.push(imm as! u8);
    } else {
        a.code.push(0x81);
        x64_modrm_reg(a, 5, dst);
        { let _u = (imm) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    }
    if a.outlining && dst != RSP { a.leaf_instructions.push(X64LeafInstruction { start: start,end: a.code.len, .. }); }
}

fn x64_cmp_ri(a: X64Asm&, w64: bool, dst: u8, imm: i32) {
    let start = a.code.len;
    x64_rex(a, w64, 0, 0, dst);
    if imm >= -128 && imm <= 127 {
        a.code.push(0x83);
        x64_modrm_reg(a, 7, dst);
        a.code.push(imm as! u8);
    } else {
        a.code.push(0x81);
        x64_modrm_reg(a, 7, dst);
        { let _u = (imm) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    }
    if a.outlining && dst != RSP { a.leaf_instructions.push(X64LeafInstruction { start: start,end: a.code.len, .. }); }
}

fn x64_cmp_r16_i16(a: X64Asm&, dst: u8, imm: i32) {
    a.code.push(0x66);
    x64_rex(a, false, 0, 0, dst);
    if imm >= -128 && imm <= 127 {
        a.code.push(0x83);
        x64_modrm_reg(a, 7, dst);
        a.code.push(imm as! u8);
    } else if dst == RAX {
        a.code.push(0x3D);
        a.code.push(imm as! u8);
        a.code.push((imm >> 8) as! u8);
    } else {
        a.code.push(0x81);
        x64_modrm_reg(a, 7, dst);
        a.code.push(imm as! u8);
        a.code.push((imm >> 8) as! u8);
    }
}

fn x64_cmp_m16_i16(a: X64Asm&, base: u8, disp: i32, imm: i32) {
    a.code.push(0x66);
    x64_rex(a, false, 0, 0, base);
    if imm >= -128 && imm <= 127 {
        a.code.push(0x83);
        x64_modrm_disp(a, 7, base, disp);
        a.code.push(imm as! u8);
    } else {
        a.code.push(0x81);
        x64_modrm_disp(a, 7, base, disp);
        a.code.push(imm as! u8);
        a.code.push((imm >> 8) as! u8);
    }
}

fn x64_alu_ri(a: X64Asm&, w64: bool, sub: u8, dst: u8, imm: i32) {
    x64_rex(a, w64, 0, 0, dst);
    if imm >= -128 && imm <= 127 {
        a.code.push(0x83);
        x64_modrm_reg(a, sub, dst);
        a.code.push(imm as! u8);
    } else {
        a.code.push(0x81);
        x64_modrm_reg(a, sub, dst);
        { let _u = (imm) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    }
}

fn x64_test_ri(a: X64Asm&, w64: bool, dst: u8, imm: i32) {
    x64_rex(a, w64, 0, 0, dst);
    a.code.push(0xF7);
    x64_modrm_reg(a, 0, dst);
    { let _u = (imm) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
}

fn x64_alu_mi(a: X64Asm&, w64: bool, sub: u8, base: u8, disp: i32, imm: i32) {
    x64_rex(a, w64, 0, 0, base);
    if imm >= -128 && imm <= 127 {
        a.code.push(0x83);
        x64_modrm_disp(a, sub, base, disp);
        a.code.push(imm as! u8);
    } else {
        a.code.push(0x81);
        x64_modrm_disp(a, sub, base, disp);
        { let _u = (imm) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    }
}

fn x64_alu_rm(a: X64Asm&, w64: bool, op: u8, dst: u8, base: u8, disp: i32) {
    x64_rex(a, w64, dst, 0, base);
    a.code.push(op);
    x64_modrm_disp(a, dst, base, disp);
}

// dst = dst op the constant at ro_off
fn x64_alu_rip(a: X64Asm&, w64: bool, op: u8, dst: u8, ro_off: i64) {
    x64_rex(a, w64, dst, 0, 0);
    a.code.push(op);
    a.code.push(((dst & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: ro_off, kind: 2 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

fn x64_cmovcc(a: X64Asm&, w64: bool, cc: u8, dst: u8, src: u8) {
    x64_rex(a, w64, dst, 0, src);
    a.code.push(0x0F);
    a.code.push(0x40 | cc);
    x64_modrm_reg(a, dst, src);
}

// Use equality tests for sparse exceptions or unsigned upper bounds for
// consecutive ranges. Dense switches and wide selectors keep the jump table.
fn x64_emit_br_table_pic(a: X64Asm&, targets: const i64[:], def_lbl: i64, spectre: bool, store: bool = false, wide: bool = false, clean: bool = false) {
    if targets.len >= 128 && !wide {
        var runs: i64 = 1;
        var exceptions: i64 = 0;
        for t,i in targets {
            if i > 0 && t != targets[i-1] { runs += 1; }
            if t != def_lbl { exceptions += 1; }
            if min(runs,exceptions) > 16 { break; }
        }
        if min(runs,exceptions) <= 16 {
            for t,i in targets {
                var cc = CC_E;
                if exceptions <= runs {
                    if t == def_lbl { continue; }
                } else {
                    if i+1 < targets.len && targets[i+1] == t { continue; }
                    if i+1 == targets.len && t == def_lbl { break; }
                    cc = CC_BE;
                }
                x64_cmp_ri(a,false,RAX,i as i32);
                x64_jcc(a,cc,t);
            }
            x64_jmp(a,def_lbl);
            return;
        }
    }
    let tbl_lbl = if store { -1 } else { x64_new_label(a) };
    x64_cmp_ri(a, wide, RAX, targets.len as! i32);
    x64_jcc(a, CC_AE, def_lbl);
    // clean says that the upper half of RAX is known to be zero.
    if !clean { x64_mov_rr(a, false, RAX, RAX); }
    if store {
        // Keep one relocation per slot at the LEA displacement until the
        // linker assigns contiguous read-only storage for this definition.
        x64_lea_rip(a,RCX,5,targets[0]);
        for t in targets[1..] { a.fixups.push(X64Fixup { a.code.len-4,t,5 }); }
    } else { x64_lea_rip(a, RCX, 0, tbl_lbl); }
    // lea rcx, [rcx + rax*4]
    a.code.append([0x48, 0x8D, 0x0C, 0x81]);
    // movsxd rdx, dword [rcx]
    a.code.append([0x48, 0x63, 0x11]);
    x64_add_rr(a, true, RCX, RDX);
    if spectre { a.code.append([0x0F, 0xAE, 0xE8]); } // lfence
    // jmp rcx
    a.code.append([0xFF, 0xE1]);
    if store { return; }
    x64_bind(a, tbl_lbl);
    for t in targets {
        a.fixups.push(X64Fixup { pos: a.code.len, label: t, kind: 4 });
        a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
    }
}

fn x64_imul_rr(a: X64Asm&, w64: bool, dst: u8, src: u8) {
    x64_rex(a, w64, dst, 0, src);
    a.code.push(0x0F); a.code.push(0xAF);
    x64_modrm_reg(a, dst, src);
}

fn x64_imul_rri(a: X64Asm&, w64: bool, dst: u8, src: u8, imm: i32) {
    x64_rex(a, w64, dst, 0, src);
    if imm >= -128 && imm <= 127 {
        a.code.push(0x6B);
        x64_modrm_reg(a, dst, src);
        a.code.push(imm as! u8);
    } else {
        a.code.push(0x69);
        x64_modrm_reg(a, dst, src);
        { let _u = (imm) as! u32; a.code.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    }
}

fn x64_idiv(a: X64Asm&, w64: bool, divisor: u8) {
    x64_rex(a, w64, 0, 0, divisor);
    a.code.push(0xF7);
    x64_modrm_reg(a, 7, divisor);
}

fn x64_div(a: X64Asm&, w64: bool, divisor: u8) {
    x64_rex(a, w64, 0, 0, divisor);
    a.code.push(0xF7);
    x64_modrm_reg(a, 6, divisor);
}

fn x64_shift_cl(a: X64Asm&, w64: bool, sub: u8, dst: u8) {
    // sub: 0=rol, 1=ror, 4=shl, 5=shr, 7=sar
    x64_rex(a, w64, 0, 0, dst);
    a.code.push(0xD3);
    x64_modrm_reg(a, sub, dst);
}

fn x64_shift_imm(a: X64Asm&, w64: bool, sub: u8, dst: u8, imm: u8) {
    x64_rex(a, w64, 0, 0, dst);
    a.code.push(0xC1);
    x64_modrm_reg(a, sub, dst);
    a.code.push(imm);
}

fn x64_setcc(a: X64Asm&, cc: u8, dst: u8) {
    x64_rex_byte(a, false, 0, 0, dst);
    a.code.push(0x0F);
    a.code.push(0x90 | cc);
    x64_modrm_reg(a, 0, dst);
}

fn x64_movzx_r8(a: X64Asm&, dst: u8, src: u8) {
    x64_rex_byte(a, false, dst, 0, src);
    a.code.push(0x0F); a.code.push(0xB6);
    x64_modrm_reg(a, dst, src);
}

fn x64_movzx_r16(a: X64Asm&, dst: u8, src: u8) {
    x64_rex(a, false, dst, 0, src);
    a.code.push(0x0F); a.code.push(0xB7);
    x64_modrm_reg(a, dst, src);
}

fn x64_movsx_r8(a: X64Asm&, w64: bool, dst: u8, src: u8) {
    x64_rex_byte(a, w64, dst, 0, src);
    a.code.push(0x0F); a.code.push(0xBE);
    x64_modrm_reg(a, dst, src);
}

fn x64_movsx_r16(a: X64Asm&, w64: bool, dst: u8, src: u8) {
    x64_rex(a, w64, dst, 0, src);
    a.code.push(0x0F); a.code.push(0xBF);
    x64_modrm_reg(a, dst, src);
}

fn x64_movsx_r32(a: X64Asm&, dst: u8, src: u8) {
    x64_rex(a, true, dst, 0, src);
    a.code.push(0x63);
    x64_modrm_reg(a, dst, src);
}

// CPUID clobbers RAX, RBX, RCX and RDX. Call before entering any guest
// code, including its start function. Test OSXSAVE before using XGETBV.
fn x64_require_isa(a: X64Asm&, fail: i64) {
    x64_xor_rr(a,false,RAX,RAX);
    a.code.append([0x0f,0xa2]);
    x64_cmp_ri(a,false,RAX,if a.isa >= 3 { 7 } else { 1 });
    x64_jcc(a,CC_B,fail);
    x64_mov_ri32(a,RAX,1);
    a.code.append([0x0f,0xa2]);
    // SSSE3, SSE4.1, SSE4.2, POPCNT, plus OSXSAVE and AVX on v3+.
    let basic: i32 = if a.isa >= 3 { 0x18980200 } else { 0x00980200 };
    x64_alu_ri(a,false,4,RCX,basic);
    x64_cmp_ri(a,false,RCX,basic);
    x64_jcc(a,CC_NE,fail);
    if a.isa < 3 { return; }
    x64_xor_rr(a,false,RCX,RCX);
    a.code.append([0x0f,0x01,0xd0]);
    let state: i32 = if a.isa >= 4 { 0xe6 } else { 6 };
    x64_alu_ri(a,false,4,RAX,state);
    x64_cmp_ri(a,false,RAX,state);
    x64_jcc(a,CC_NE,fail);
    x64_mov_ri32(a,RAX,0x80000000);
    a.code.append([0x0f,0xa2]);
    x64_cmp_ri(a,false,RAX,-2147483647);
    x64_jcc(a,CC_B,fail);
    x64_mov_ri32(a,RAX,0x80000001);
    a.code.append([0x0f,0xa2]);
    x64_test_ri(a,false,RCX,32); // LZCNT
    x64_jcc(a,CC_E,fail);
    x64_mov_ri32(a,RAX,7);
    x64_xor_rr(a,false,RCX,RCX);
    a.code.append([0x0f,0xa2]);
    // BMI1, BMI2, AVX2, plus AVX512F/DQ/BW/VL on v4.
    let ext: u32 = if a.isa >= 4 { 0xc0030128 } else { 0x128 };
    x64_alu_ri(a,false,4,RBX,ext as! i32);
    x64_cmp_ri(a,false,RBX,ext as! i32);
    x64_jcc(a,CC_NE,fail);
}

// Probe optional CPU features beyond baseline x86-64-v2 and save bitmask in [R15 + HW_CAPS_SLOT]:
//   bit 0 (1): PCLMULQDQ
//   bit 1 (2): AVX2 + OSXSAVE + XGETBV(0) XMM/YMM
//   bit 3 (8): SHA
// Call right after x64_require_isa before entering guest code. Clobbers RAX, RBX, RCX, RDX, RSI, RDI.
fn x64_probe_hw_caps(a: X64Asm&) {
    x64_xor_rr(a, false, RDI, RDI);
    x64_xor_rr(a, false, RAX, RAX);
    a.code.append([0x0f, 0xa2]); // cpuid(0)
    x64_mov_rr(a, false, RSI, RAX);
    let l_done = x64_new_label(a);
    let l_no_pclmul = x64_new_label(a);
    let l_no_sha = x64_new_label(a);
    x64_cmp_ri(a, false, RSI, 1);
    x64_jcc(a, CC_B, l_done);
    x64_mov_ri32(a, RAX, 1);
    a.code.append([0x0f, 0xa2]); // cpuid(1)
    x64_test_ri(a, false, RCX, 2); // ECX bit 1 = PCLMULQDQ
    x64_jcc(a, CC_E, l_no_pclmul);
    x64_alu_ri(a, false, 1, RDI, 1); // or edi, 1
    x64_bind(a, l_no_pclmul);
    x64_cmp_ri(a, false, RSI, 7);
    x64_jcc(a, CC_B, l_done);
    x64_mov_rr(a, false, RSI, RCX);
    x64_mov_ri32(a, RAX, 7);
    x64_xor_rr(a, false, RCX, RCX);
    a.code.append([0x0f, 0xa2]); // cpuid(7, 0)
    x64_test_ri(a, false, RBX, 0x20000000); // EBX bit 29 = SHA
    x64_jcc(a, CC_E, l_no_sha);
    x64_alu_ri(a, false, 1, RDI, 8); // or edi, 8
    x64_bind(a, l_no_sha);
    // OSXSAVE (bit 27) + AVX (bit 28) = 0x18000000
    x64_alu_ri(a, false, 4, RSI, 0x18000000);
    x64_cmp_ri(a, false, RSI, 0x18000000);
    x64_jcc(a, CC_NE, l_done);
    x64_xor_rr(a, false, RCX, RCX);
    a.code.append([0x0f, 0x01, 0xd0]); // xgetbv(0)
    x64_alu_ri(a, false, 4, RAX, 6);
    x64_cmp_ri(a, false, RAX, 6);
    x64_jcc(a, CC_NE, l_done);
    x64_test_ri(a, false, RBX, 0x20); // EBX bit 5 = AVX2
    x64_jcc(a, CC_E, l_done);
    x64_alu_ri(a, false, 1, RDI, 2); // or edi, 2
    x64_bind(a, l_done);
    if !a.native_program { x64_alu_ri(a,false,1,RDI,4); }
    x64_mov_mr(a, true, R15, HW_CAPS_SLOT, RDI);
}

fn x64_count_zeros(a: X64Asm&, wide: bool, leading: bool, dst: u8, tmp: u8) {
    // The F3 forms define the zero-input result only with LZCNT/BMI1.
    if a.isa >= 3 { a.code.push(0xf3); }
    if leading { x64_bsr(a,wide,dst,dst); }
    else { x64_bsf(a,wide,dst,dst); }
    if a.isa >= 3 { return; }
    let width: u32 = if wide { 64 } else { 32 };
    x64_mov_ri32(a,tmp,if leading { 2*width-1 } else { width });
    x64_cmovcc(a,wide,CC_E,dst,tmp);
    if leading { x64_alu_ri(a,wide,6,dst,(width-1) as i32); }
}

// VEX.NDS encodes the count in inverted vvvv. RORX leaves vvvv reserved.
fn x64_vex_rrr(a: X64Asm&, map: u8, pp: u8, wide: bool, op: u8, dst: u8, v: u8, src: u8) {
    a.code.push(0xc4);
    a.code.push((0xe0 ^ ((dst & 8) << 4) ^ ((src & 8) << 2)) | map);
    a.code.push((if wide { 0x80 } else { 0 }) | ((v ^ 15) << 3) | pp);
    a.code.push(op);
    x64_modrm_reg(a,dst,src);
}

// Packed operations with three operands. The last one emitted can still
// change: a copy or load that only feeds the next operation becomes its
// operand, and a result moved into a local is computed there.
const LAST_NONE: u8 = 0;
const LAST_OP: u8 = 1;    // result in the reg field
const LAST_COPY: u8 = 2;  // from register `src`
const LAST_RIP: u8 = 3;   // from the constant `src`
const LAST_FRAME: u8 = 4; // from [rbp + src]
const LAST_SHIFT: u8 = 5; // result in the vvvv field
struct X64Vec { kind: u8 = 0, dst: u8 = 0, src: i64 = 0, start: i64 = 0, end: i64 = -1 }

fn x64_vec_last(a: const X64Asm&, dst: u8) -> u8 {
    if a.recording_layout || a.splitting || a.outlining || a.debug_info
        || a.vec.end != a.code.len || a.last_label_end >= a.code.len || a.vec.dst != dst { return LAST_NONE; }
    return a.vec.kind;
}

// Take back the last copy or load.
fn x64_vec_undo(a: X64Asm&) -> i64 {
    a.code.resize(a.vec.start, 0);
    if a.vec.kind == LAST_RIP { let _ = a.fixups.pop(); }
    a.vec.end = -1;
    return a.vec.src;
}

// dst = op(v, operand), where the operand is a register, a constant or a frame
// slot as told by kind. Operations with one operand pass zero for v.
fn x64_vec_emit(a: X64Asm&, map: u8, pp: u8, op: u8, dst: u8, v: u8, kind: u8, src: i64) {
    let start = a.code.len;
    let high: u8 = if kind == LAST_COPY && src >= 8 { 0x20 } else { 0 };
    let tail = ((v ^ 15) << 3) | pp;
    if map == 1 && high == 0 {
        a.code.push(0xC5);
        a.code.push((0x80 ^ ((dst & 8) << 4)) | tail);
    } else {
        a.code.push(0xC4);
        a.code.push((0xE0 ^ ((dst & 8) << 4) ^ high) | map);
        a.code.push(tail);
    }
    a.code.push(op);
    if kind == LAST_COPY { x64_modrm_reg(a, dst, src as! u8); }
    else if kind == LAST_FRAME { x64_modrm_disp(a, dst, RBP, src as! i32); }
    else {
        a.code.push(((dst & 7) << 3) | 5);
        a.fixups.push(X64Fixup { pos: a.code.len, label: src, kind: 2 });
        a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
    }
    a.vec = X64Vec { kind: LAST_OP, dst: dst, start: start, end: a.code.len, .. };
}

fn x64_vec_commutes(map: u8, op: u8) -> bool {
    if map == 2 { return op >= 0x38 && op <= 0x40; }
    return op == 0x58 || op == 0x59 || op == 0xD4 || op == 0xD5 || op >= 0xDA && op <= 0xDE && op != 0xD8
        || op == 0xE0 || op == 0xE3 || op == 0xE4 || op == 0xE5 || op >= 0xEA && op <= 0xEF && op != 0xE8
        || op == 0xF4 || op == 0xF5 || op >= 0xFC;
}

// dst = op(l, r). dead: nothing reads r afterwards.
fn x64_vec_op(a: X64Asm&, map: u8, pp: u8, op: u8, dst: u8, l: u8, r: u8, dead: bool = false) {
    let from_r = x64_vec_last(a, r);
    if from_r != LAST_NONE && r != l && (dead || r == dst) && from_r >= LAST_COPY && from_r <= LAST_FRAME {
        let src = x64_vec_undo(a);
        x64_vec_emit(a, map, pp, op, dst, l, from_r, src);
        return;
    }
    let from_l = x64_vec_last(a, l);
    if l == dst && from_l == LAST_COPY {
        let src = x64_vec_undo(a);
        x64_vec_emit(a, map, pp, op, dst, src as! u8, LAST_COPY, if r == l { src } else { r as i64 });
        return;
    }
    if l == dst && r != l && (from_l == LAST_RIP || from_l == LAST_FRAME) && x64_vec_commutes(map, op) {
        let src = x64_vec_undo(a);
        x64_vec_emit(a, map, pp, op, dst, r, from_l, src);
        return;
    }
    x64_vec_emit(a, map, pp, op, dst, l, LAST_COPY, r as i64);
}

// dst = op(r) for operations with one operand.
fn x64_vec_unary(a: X64Asm&, map: u8, pp: u8, op: u8, dst: u8, r: u8) {
    let from = x64_vec_last(a, r);
    if r == dst && from >= LAST_COPY && from <= LAST_FRAME {
        let src = x64_vec_undo(a);
        x64_vec_emit(a, map, pp, op, dst, 0, from, src);
        return;
    }
    x64_vec_emit(a, map, pp, op, dst, 0, LAST_COPY, r as i64);
}

// Load or copy into dst in a form that the next operation can absorb.
fn x64_vec_move(a: X64Asm&, dst: u8, kind: u8, src: i64) {
    x64_vec_emit(a, 1, if kind == LAST_COPY { 1 } else { 2 }, 0x6F, dst, 0, kind, src);
    a.vec.kind = kind;
    a.vec.src = src;
}

// Let the last operation write to `to` instead of `from`, whose value nothing
// else reads.
fn x64_vec_retarget(a: X64Asm&, from: u8, to: u8) -> bool {
    let kind = x64_vec_last(a, from);
    if kind == LAST_NONE { return false; }
    let at = a.vec.start;
    let long: i64 = if a.code[at] == 0xC4 { 1 } else { 0 };
    if kind == LAST_SHIFT {
        a.code[at + 1 + long] = (a.code[at + 1 + long] & 0x87) | ((to ^ 15) << 3);
    } else {
        a.code[at + 1] = (a.code[at + 1] & 0x7F) | (if to < 8 { 0x80 } else { 0 });
        a.code[at + 3 + long] = (a.code[at + 3 + long] & 0xC7) | ((to & 7) << 3);
    }
    a.vec.dst = to;
    return true;
}

// How a legacy packed operation reads its operands: 2 for dst = op(dst, src),
// 1 for dst = op(src), 0 to keep the legacy encoding.
fn x64_vec_shape(prefix: u8, op: u8) -> i32 {
    if prefix != 0 && prefix != 0x66 {
        return if prefix == 0xF3 && (op == 0x5B || op == 0xE6) { 1 } else { 0 };
    }
    if op == 0x51 || op == 0x5B { return 1; }
    if op >= 0x54 && op <= 0x59 || op >= 0x5C && op <= 0x5F || op == 0x14 || op == 0x15 { return 2; }
    if prefix == 0 { return 0; }
    if op >= 0x60 && op <= 0x6D || op >= 0x74 && op <= 0x76 || op >= 0xD1 && op <= 0xD5
        || op >= 0xD8 && op <= 0xE5 || op >= 0xE8 && op <= 0xEF || op >= 0xF1 && op <= 0xF6 || op >= 0xF8 && op <= 0xFE { return 2; }
    return 0;
}
fn x64_vec_shape38(op: u8) -> i32 {
    if op <= 0x0B || op >= 0x28 && op <= 0x29 || op == 0x2B || op >= 0x37 && op <= 0x40 { return 2; }
    if op >= 0x1C && op <= 0x1E || op >= 0x20 && op <= 0x25 || op >= 0x30 && op <= 0x35 { return 1; }
    return 0;
}

fn x64_vex_shift_imm(a: X64Asm&, sh_op: u8, ext: u8, dst: u8, src: u8, imm: u8) {
    x64_vex_rrr(a, 1, 1, false, sh_op, ext, dst, src);
    a.code.push(imm);
}

// VEX.128.0F RIP-relative rodata fold: dst = op(v, [rip + ro_off])
fn x64_vex_rip(a: X64Asm&, pp: u8, op: u8, dst: u8, v: u8, ro_off: i64) {
    a.code.push(0xc4);
    a.code.push((0xe0 ^ ((dst & 8) << 4)) | 1);
    a.code.push(((v ^ 15) << 3) | pp);
    a.code.push(op);
    a.code.push(((dst & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: ro_off, kind: 2 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

fn x64_bmi_shift(a: X64Asm&, wide: bool, sub: u8, dst: u8, count: u8) {
    let pp: u8 = if sub == 4 { 1 } else if sub == 7 { 2 } else { 3 };
    x64_vex_rrr(a,2,pp,wide,0xf7,dst,count,dst);
}

fn x64_bitselect(a: X64Asm&, dst: u8, b: u8, mask: u8) {
    if a.isa >= 4 {
        // VPTERNLOGD with a, b and mask as truth-table bits 2, 1 and 0.
        a.code.push(0x62);
        a.code.push(0xf3 ^ ((dst & 8) << 4) ^ ((mask & 8) << 2));
        a.code.push(0x05 | ((b ^ 15) << 3));
        a.code.append([0x08,0x25]);
        x64_modrm_reg(a,dst,mask);
        a.code.push(0xe4);
    } else if a.isa == 3 {
        x64_vex_rrr(a,1,1,false,0xef,dst,dst,b);
        x64_vex_rrr(a,1,1,false,0xdb,dst,dst,mask);
        x64_vex_rrr(a,1,1,false,0xef,dst,dst,b);
    } else {
        x64_sse_op(a,0x66,0xef,dst,b);
        x64_sse_op(a,0x66,0xdb,dst,mask);
        x64_sse_op(a,0x66,0xef,dst,b);
    }
}

fn x64_bsr(a: X64Asm&, w64: bool, dst: u8, src: u8) {
    x64_rex(a, w64, dst, 0, src);
    a.code.push(0x0F); a.code.push(0xBD);
    x64_modrm_reg(a, dst, src);
}

fn x64_bsf(a: X64Asm&, w64: bool, dst: u8, src: u8) {
    x64_rex(a, w64, dst, 0, src);
    a.code.push(0x0F); a.code.push(0xBC);
    x64_modrm_reg(a, dst, src);
}

// Jumps & calls
fn x64_jmp(a: X64Asm&, lbl: i64) {
    if a.relax_branches {
        a.code.push(0xE9);
        a.fixups.push(X64Fixup { pos: a.code.len, label: lbl, kind: 7 });
        a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
        return;
    }
    if !a.recording_layout && !a.splitting && !a.outlining && lbl >= a.first_local_label && lbl < a.labels.len && a.labels[lbl] >= 0 {
        let d = a.labels[lbl] - (a.code.len + 2);
        if d >= -128 && d <= 127 {
            a.code.push(0xEB);
            a.code.push((d as! i8) as! u8);
            return;
        }
    }
    x64_jmp_rel32(a,lbl);
}

// A jump from a relocatable body to its Store adapter must retain
// its fixup even if the two are currently within rel8 range.
fn x64_jmp_rel32(a: X64Asm&, lbl: i64) {
    a.code.push(0xE9);
    a.fixups.push(X64Fixup { pos: a.code.len, label: lbl, kind: 0 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

fn x64_jcc(a: X64Asm&, cc: u8, lbl: i64) {
    if a.relax_branches {
        var target = lbl;
        if lbl == a.rx_bounds_lbl && a.rx_island_lbl >= 0 && (a.code.len - a.rx_island_pos) <= 124 {
            target = a.rx_island_lbl;
        }
        a.code.push(0x0F);
        a.code.push(0x80 | cc);
        a.fixups.push(X64Fixup { pos: a.code.len, label: target, kind: 6 });
        a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
        return;
    }
    if !a.recording_layout && !a.splitting && !a.outlining && lbl >= a.first_local_label && lbl < a.labels.len && a.labels[lbl] >= 0 {
        let d = a.labels[lbl] - (a.code.len + 2);
        if d >= -128 && d <= 127 {
            a.code.push(0x70 | cc);
            a.code.push((d as! i8) as! u8);
            return;
        }
    }
    a.code.push(0x0F);
    a.code.push(0x80 | cc);
    a.fixups.push(X64Fixup { pos: a.code.len, label: lbl, kind: 0 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

// Emit a dead-zone `jmp traps.bounds` trampoline if >= 2 nearby branches target traps.bounds.
// Must ONLY be called immediately after an unconditional ret/jmp.
fn x64_flush_bounds_island(a: X64Asm&) {
    if !a.relax_branches || a.rx_bounds_lbl < 0 || a.rx_fixup_start < 0 { return; }
    let here = a.code.len;
    let blbl = a.rx_bounds_lbl;
    var count: i64 = 0;
    var fi = a.fixups.len - 1;
    while fi >= a.rx_fixup_start {
        let fx = a.fixups[fi];
        let op_pos = fx.pos - (if fx.kind == 6 { 2 } else { 1 });
        if here - op_pos > 124 { break; }
        if fx.kind == 6 && fx.label == blbl { count += 1; }
        fi -= 1;
    }
    if count < 2 { return; }
    let isl = x64_new_label(a);
    x64_bind(a, isl);
    x64_jmp_rel32(a, blbl);
    fi = a.fixups.len - 1;
    while fi >= a.rx_fixup_start {
        let fx = a.fixups[fi];
        let op_pos = fx.pos - (if fx.kind == 6 { 2 } else { 1 });
        if here - op_pos > 124 { break; }
        if fx.kind == 6 && fx.label == blbl { a.fixups[fi].label = isl; }
        fi -= 1;
    }
    a.rx_island_lbl = isl;
    a.rx_island_pos = here;
}

// Bytes removed strictly before a label. Each pass only shortens branches,
// so distances can never grow and stopping early is always safe.
fn x64_shifted_pos(pos: i64, branches: const X64Branch[:], prefix: const i64[:]) -> i64 {
    var lo: i64 = 0;
    var hi = branches.len;
    while lo < hi {
        let mid = (lo + hi) >> 1;
        if branches[mid].pos < pos { lo = mid + 1; } else { hi = mid; }
    }
    return pos - prefix[lo];
}

fn x64_splice_to_cold(a: X64Asm&, entry_lbl: i64, c0: i64, fx0: i64, lbl0: i64) {
    let c1 = a.code.len;
    let cold_base = a.cold_code.len;
    if entry_lbl >= 0 {
        a.cold_lbl_ids.push(entry_lbl);
        a.cold_lbl_offs.push(cold_base);
        a.labels[entry_lbl] = -1;
    }
    if c1 > c0 {
        a.cold_code.append(a.code[c0..c1]);
    }
    for l in lbl0..a.labels.len {
        let lp = a.labels[l];
        if lp >= c0 && lp <= c1 {
            a.cold_lbl_ids.push(l);
            a.cold_lbl_offs.push(cold_base + (lp - c0));
            a.labels[l] = -1;
        }
    }
    for fi in fx0..a.fixups.len {
        var fx = a.fixups[fi];
        if fx.pos >= c0 && fx.pos <= c1 {
            if fx.kind == 6 || fx.kind == 7 { fx.kind = 0; }
            fx.pos = cold_base + (fx.pos - c0);
            a.cold_fixups.push(fx);
        }
    }
    a.code.resize(c0, 0);
    a.fixups.resize(fx0, X64Fixup {});
    a.last_push_end = -1;
    a.vec.end = -1;
    a.last_label_end = -1;
}

fn x64_flush_cold(a: X64Asm&) {
    if a.cold_code.len == 0 && a.cold_lbl_ids.len == 0 { return; }
    let base = a.code.len;
    a.code.append(a.cold_code);
    for i in 0..a.cold_lbl_ids.len {
        a.labels[a.cold_lbl_ids[i]] = base + a.cold_lbl_offs[i];
    }
    for i in 0..a.cold_fixups.len {
        var fx = a.cold_fixups[i];
        fx.pos += base;
        a.fixups.push(fx);
    }
    a.cold_code.clear();
    a.cold_fixups.clear();
    a.cold_lbl_ids.clear();
    a.cold_lbl_offs.clear();
}

fn x64_splice_to_loop_tail(a: X64Asm&, entry_lbl: i64, c0: i64, fx0: i64, lbl0: i64, saved_first_lbl: i64, saved_relax: bool) {
    let c1 = a.code.len;
    let slen = c1 - c0;
    var has_inner_lbl = false;
    for l in lbl0..a.labels.len {
        let lp = a.labels[l];
        if lp >= c0 && lp <= c1 { has_inner_lbl = true; break; }
    }
    var stub_fx: X64Fixup[>..] = [];
    for fi in fx0..a.fixups.len {
        var fx = a.fixups[fi];
        if fx.pos >= c0 && fx.pos <= c1 {
            if saved_relax && fx.kind == 0 && fx.label >= saved_first_lbl && fx.pos > c0 && a.code[fx.pos - 1] == 0xE9 {
                fx.kind = 7;
            }
            fx.pos = fx.pos - c0;
            stub_fx.push(fx);
        }
    }
    if !has_inner_lbl && entry_lbl >= 0 && slen > 0 {
        for si in 0..a.ltail_stub_off.len {
            if a.ltail_stub_len[si] != slen || a.ltail_stub_fxn[si] != stub_fx.len { continue; }
            let boff = a.ltail_stub_off[si];
            var eq = true;
            for bi in 0..slen {
                if a.ltail_code[boff + bi] != a.code[c0 + bi] { eq = false; break; }
            }
            if !eq { continue; }
            let bfx0 = a.ltail_stub_fx0[si];
            for fxi in 0..stub_fx.len {
                let f1 = a.ltail_fixups[bfx0 + fxi];
                let f2 = stub_fx[fxi];
                if f1.pos - boff != f2.pos || f1.label != f2.label || f1.kind != f2.kind {
                    eq = false; break;
                }
            }
            if eq {
                a.ltail_lbl_ids.push(entry_lbl);
                a.ltail_lbl_offs.push(boff);
                a.labels[entry_lbl] = -1;
                a.code.resize(c0, 0);
                a.fixups.resize(fx0, X64Fixup {});
                a.last_push_end = -1;
                a.vec.end = -1;
                a.last_label_end = -1;
                return;
            }
        }
    }
    let base = a.ltail_code.len;
    let fx_base = a.ltail_fixups.len;
    if entry_lbl >= 0 {
        a.ltail_lbl_ids.push(entry_lbl);
        a.ltail_lbl_offs.push(base);
        a.labels[entry_lbl] = -1;
    }
    if slen > 0 {
        a.ltail_code.append(a.code[c0..c1]);
    }
    if has_inner_lbl {
        for l in lbl0..a.labels.len {
            let lp = a.labels[l];
            if lp >= c0 && lp <= c1 {
                a.ltail_lbl_ids.push(l);
                a.ltail_lbl_offs.push(base + (lp - c0));
                a.labels[l] = -1;
            }
        }
    }
    for fx in stub_fx {
        var nfx = fx;
        nfx.pos = base + fx.pos;
        a.ltail_fixups.push(nfx);
    }
    if !has_inner_lbl && entry_lbl >= 0 && slen > 0 {
        a.ltail_stub_off.push(base);
        a.ltail_stub_len.push(slen);
        a.ltail_stub_fx0.push(fx_base);
        a.ltail_stub_fxn.push(stub_fx.len);
    }
    a.code.resize(c0, 0);
    a.fixups.resize(fx0, X64Fixup {});
    a.last_push_end = -1;
    a.vec.end = -1;
    a.last_label_end = -1;
}

fn x64_flush_loop_tail(a: X64Asm&, next_lbl: i64 = -1) {
    if a.ltail_code.len == 0 && a.ltail_lbl_ids.len == 0 {
        a.ltail_owner = -1;
        return;
    }
    if next_lbl >= 0 && a.ltail_code.len >= 5 && a.ltail_fixups.len > 0 {
        let last_fx = a.ltail_fixups[a.ltail_fixups.len - 1];
        if last_fx.label == next_lbl && last_fx.pos == a.ltail_code.len - 4
            && a.ltail_code[a.ltail_code.len - 5] == 0xE9
            && (last_fx.kind == 0 || last_fx.kind == 7) {
            var lbl_ok = true;
            for off in a.ltail_lbl_offs {
                if off > a.ltail_code.len - 5 { lbl_ok = false; break; }
            }
            if lbl_ok {
                let _ = a.ltail_fixups.pop();
                a.ltail_code.resize(a.ltail_code.len - 5, 0);
            }
        }
    }
    let base = a.code.len;
    a.code.append(a.ltail_code);
    for i in 0..a.ltail_lbl_ids.len {
        a.labels[a.ltail_lbl_ids[i]] = base + a.ltail_lbl_offs[i];
    }
    for i in 0..a.ltail_fixups.len {
        var fx = a.ltail_fixups[i];
        fx.pos += base;
        a.fixups.push(fx);
    }
    a.ltail_code.clear();
    a.ltail_fixups.clear();
    a.ltail_lbl_ids.clear();
    a.ltail_lbl_offs.clear();
    a.ltail_stub_off.clear();
    a.ltail_stub_len.clear();
    a.ltail_stub_fx0.clear();
    a.ltail_stub_fxn.clear();
    a.ltail_owner = -1;
    a.last_push_end = -1;
    a.vec.end = -1;
    a.last_label_end = -1;
}

fn x64_relax_branches(a: X64Asm&, code_start: i64, fixup_start: i64, lbl_start: i64) {
    a.last_push_end = -1;
    a.vec.end = -1;
    let code_end = a.code.len;
    let fx_end = a.fixups.len;
    // Jump-threading: redirect local jcc/jmp fixups targeting a bare `jmp rel32` to its final local target.
    let n_lbls = a.labels.len - lbl_start;
    if n_lbls > 0 && fx_end > fixup_start {
        var any_fwd = false;
        for l in lbl_start..a.labels.len {
            let pos = a.labels[l];
            if pos < code_start || pos + 5 > code_end || a.code[pos] != 0xE9 { continue; }
            let want = pos + 1;
            var lo = fixup_start;
            var hi = fx_end;
            while lo < hi {
                let mid = (lo + hi) >> 1;
                if a.fixups[mid].pos < want { lo = mid + 1; } else { hi = mid; }
            }
            if lo < fx_end && a.fixups[lo].pos == want {
                let fj = a.fixups[lo];
                if (fj.kind == 0 || fj.kind == 7) && fj.label >= lbl_start && fj.label != l {
                    let tpos = a.labels[fj.label];
                    if tpos >= code_start && tpos <= code_end {
                        if !any_fwd {
                            a.rx_fwd.clear();
                            a.rx_fwd.resize(n_lbls, -1);
                            any_fwd = true;
                        }
                        a.rx_fwd[l - lbl_start] = fj.label;
                    }
                }
            }
        }
        if any_fwd {
            for fi in fixup_start..fx_end {
                let fk = a.fixups[fi].kind;
                if fk != 6 && fk != 7 { continue; }
                var cur = a.fixups[fi].label;
                for _ in 0..4 {
                    if cur < lbl_start { break; }
                    let nxt = a.rx_fwd[cur - lbl_start];
                    if nxt < 0 || nxt == cur { break; }
                    cur = nxt;
                }
                a.fixups[fi].label = cur;
            }
        }
    }
    a.branches.clear();
    for fi in fixup_start..fx_end {
        let fx = a.fixups[fi];
        if fx.kind != 6 && fx.kind != 7 { continue; }
        a.fixups[fi].kind = 0;
        if fx.label < lbl_start { continue; }
        let target = a.labels[fx.label];
        if target < code_start || target > code_end { continue; }
        // The part after the split goes somewhere else.
        if a.rx_split >= 0 && (fx.pos < a.rx_split) != (target < a.rx_split) { continue; }
        let saved: i64 = if fx.kind == 6 { 4 } else { 3 };
        let pos = fx.pos + 2 - saved;
        if pos < code_start { continue; }
        a.branches.push(X64Branch { fixup: fi, pos: pos, target: target, saved: saved, .. });
    }
    let count = a.branches.len;
    if count == 0 { return; }
    a.rx_prefix.clear();
    a.rx_prefix.resize(count + 1, 0);
    for pass in 4 {
        var changed = false;
        for branch, i in a.branches {
            if branch.short { continue; }
            let raw_d = branch.target - branch.pos;
            if raw_d > 400 || raw_d < -400 { continue; }
            var target = branch.target;
            if pass != 0 { target = x64_shifted_pos(target, a.branches, a.rx_prefix); }
            // A forward target also moves when this instruction shrinks.
            if branch.target > branch.pos { target -= branch.saved; }
            let disp = target - (branch.pos - a.rx_prefix[i] + 2);
            if disp >= -128 && disp <= 127 {
                a.branches[i].short = true;
                changed = true;
            }
        }
        if !changed { break; }
        var removed: i64 = 0;
        for branch, i in a.branches {
            if branch.short { removed += branch.saved; }
            a.rx_prefix[i + 1] = removed;
        }
    }
    if a.rx_prefix[count] == 0 { return; }
    var cur_bi: i64 = 0;
    for l in lbl_start..a.labels.len {
        let pos = a.labels[l];
        if pos >= code_start && pos <= code_end {
            if cur_bi > 0 && a.branches[cur_bi - 1].pos >= pos {
                var lo: i64 = 0;
                var hi = cur_bi;
                while lo < hi {
                    let mid = (lo + hi) >> 1;
                    if a.branches[mid].pos < pos { lo = mid + 1; } else { hi = mid; }
                }
                cur_bi = lo;
            } else if cur_bi < count && a.branches[cur_bi].pos < pos {
                if cur_bi + 8 < count && a.branches[cur_bi + 8].pos < pos {
                    var lo = cur_bi + 8;
                    var hi = count;
                    while lo < hi {
                        let mid = (lo + hi) >> 1;
                        if a.branches[mid].pos < pos { lo = mid + 1; } else { hi = mid; }
                    }
                    cur_bi = lo;
                } else {
                    while cur_bi < count && a.branches[cur_bi].pos < pos { cur_bi += 1; }
                }
            }
            a.labels[l] = pos - a.rx_prefix[cur_bi];
        }
    }

    // Fixups are ordered by instruction. Move the code and the remaining
    // relocations together, keeping repeated jump-table positions intact.
    // Batch surviving code spans via `rx_tmp.append` (AVX2 memory.copy) instead of byte loops.
    var src = code_start;
    var dst = code_start;
    var first_dst: i64 = -1;
    var write = fixup_start;
    var next: i64 = 0;
    for fi in fixup_start..fx_end {
        var fx = a.fixups[fi];
        if next < count && a.branches[next].fixup == fi {
            let branch = a.branches[next];
            next += 1;
            if branch.short {
                if first_dst < 0 {
                    first_dst = branch.pos;
                    dst = branch.pos;
                    a.rx_tmp.clear();
                } else if branch.pos > src {
                    a.rx_tmp.append(a.code[src..branch.pos]);
                    dst += branch.pos - src;
                }
                let disp = a.labels[fx.label] - (dst + 2);
                a.rx_tmp.push(if branch.saved == 4 { 0x70 | (a.code[branch.pos + 1] & 15) } else { 0xEB });
                a.rx_tmp.push((disp as i8) as! u8);
                src = branch.pos + branch.saved + 2;
                dst += 2;
                continue;
            }
        }
        fx.pos -= src - dst;
        a.fixups[write] = fx;
        write += 1;
    }
    if first_dst >= 0 {
        if code_end > src {
            a.rx_tmp.append(a.code[src..code_end]);
        }
        a.code.resize(first_dst, 0);
        a.code.append(a.rx_tmp);
    }
    a.fixups.resize(write, X64Fixup {});
}

fn x64_call(a: X64Asm&, lbl: i64) {
    a.code.push(0xE8);
    a.fixups.push(X64Fixup { pos: a.code.len, label: lbl, kind: 0 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

// SSE2 scalar FP helpers (XMM0, XMM1)
fn x64_movq_xmm_gpr(a: X64Asm&, xmm: u8, gpr: u8) {
    a.code.push(0x66);
    x64_rex(a, true, xmm, 0, gpr);
    a.code.push(0x0F); a.code.push(0x6E);
    x64_modrm_reg(a, xmm, gpr);
}

fn x64_movd_xmm_gpr(a: X64Asm&, xmm: u8, gpr: u8) {
    a.code.push(0x66);
    x64_rex(a, false, xmm, 0, gpr);
    a.code.push(0x0F); a.code.push(0x6E);
    x64_modrm_reg(a, xmm, gpr);
}

fn x64_movq_gpr_xmm(a: X64Asm&, gpr: u8, xmm: u8) {
    a.code.push(0x66);
    x64_rex(a, true, xmm, 0, gpr);
    a.code.push(0x0F); a.code.push(0x7E);
    x64_modrm_reg(a, xmm, gpr);
}

fn x64_movd_gpr_xmm(a: X64Asm&, gpr: u8, xmm: u8) {
    a.code.push(0x66);
    x64_rex(a, false, xmm, 0, gpr);
    a.code.push(0x0F); a.code.push(0x7E);
    x64_modrm_reg(a, xmm, gpr);
}

// SSE4.1 (x86-64-v2 baseline): pextrb gpr, xmm, lane
fn x64_pextrb(a: X64Asm&, gpr: u8, xmm: u8, lane: u8) {
    a.code.push(0x66);
    x64_rex(a, false, xmm, 0, gpr);
    a.code.push(0x0F); a.code.push(0x3A); a.code.push(0x14);
    x64_modrm_reg(a, xmm, gpr);
    a.code.push(lane);
}

// SSE2: pextrw gpr, xmm, lane (reg=gpr, rm=xmm)
fn x64_pextrw(a: X64Asm&, gpr: u8, xmm: u8, lane: u8) {
    a.code.push(0x66);
    x64_rex(a, false, gpr, 0, xmm);
    a.code.push(0x0F); a.code.push(0xC5);
    x64_modrm_reg(a, gpr, xmm);
    a.code.push(lane);
}

// SSE2: pinsrw xmm, gpr, lane
fn x64_pinsrw(a: X64Asm&, xmm: u8, gpr: u8, lane: u8) {
    a.code.push(0x66);
    x64_rex(a, false, xmm, 0, gpr);
    a.code.push(0x0F); a.code.push(0xC4);
    x64_modrm_reg(a, xmm, gpr);
    a.code.push(lane);
}

// SSE4.1 (x86-64-v2 baseline): pinsrq xmm, gpr, lane
fn x64_pinsrq(a: X64Asm&, xmm: u8, gpr: u8, lane: u8) {
    a.code.push(0x66);
    x64_rex(a, true, xmm, 0, gpr);
    a.code.push(0x0F); a.code.push(0x3A); a.code.push(0x22);
    x64_modrm_reg(a, xmm, gpr);
    a.code.push(lane);
}

// SSE4.1 (x86-64-v2 baseline): pextrq gpr, xmm, lane
fn x64_pextrq(a: X64Asm&, gpr: u8, xmm: u8, lane: u8) {
    a.code.push(0x66);
    x64_rex(a, true, xmm, 0, gpr);
    a.code.push(0x0F); a.code.push(0x3A); a.code.push(0x16);
    x64_modrm_reg(a, xmm, gpr);
    a.code.push(lane);
}

// SSE4.1 (x86-64-v2 baseline): pextrd gpr, xmm, lane
fn x64_pextrd(a: X64Asm&, gpr: u8, xmm: u8, lane: u8) {
    a.code.push(0x66);
    x64_rex(a, false, xmm, 0, gpr);
    a.code.push(0x0F); a.code.push(0x3A); a.code.push(0x16);
    x64_modrm_reg(a, xmm, gpr);
    a.code.push(lane);
}

fn x64_pmovmskb(a: X64Asm&, gpr: u8, xmm: u8) {
    a.code.push(0x66);
    x64_rex(a, false, gpr, 0, xmm);
    a.code.push(0x0F); a.code.push(0xD7);
    x64_modrm_reg(a, gpr, xmm);
}

fn x64_movmskps(a: X64Asm&, gpr: u8, xmm: u8) {
    x64_rex(a, false, gpr, 0, xmm);
    a.code.push(0x0F); a.code.push(0x50);
    x64_modrm_reg(a, gpr, xmm);
}

fn x64_movmskpd(a: X64Asm&, gpr: u8, xmm: u8) {
    a.code.push(0x66);
    x64_rex(a, false, gpr, 0, xmm);
    a.code.push(0x0F); a.code.push(0x50);
    x64_modrm_reg(a, gpr, xmm);
}

fn x64_sse_shift_imm(a: X64Asm&, op: u8, ext: u8, xmm: u8, imm: u8) {
    if a.vex {
        let from = if x64_vec_last(a, xmm) == LAST_COPY { x64_vec_undo(a) as! u8 } else { xmm };
        let start = a.code.len;
        x64_vec_emit(a, 1, 1, op, ext, xmm, LAST_COPY, from as i64);
        a.code.push(imm);
        a.vec = X64Vec { kind: LAST_SHIFT, dst: xmm, start: start, end: a.code.len, .. };
        return;
    }
    a.code.push(0x66);
    x64_rex(a, false, 0, 0, xmm);
    a.code.push(0x0F); a.code.push(op);
    x64_modrm_reg(a, ext, xmm);
    a.code.push(imm);
}

fn x64_movdqu_rm(a: X64Asm&, xmm: u8, base: u8, disp: i32) {
    if a.vex && base == RBP { x64_vec_move(a, xmm, LAST_FRAME, disp as i64); return; }
    a.code.push(0xF3);
    x64_rex(a, false, xmm, 0, base);
    a.code.push(0x0F); a.code.push(0x6F);
    x64_modrm_disp(a, xmm, base, disp);
}

fn x64_movdqu_mr(a: X64Asm&, base: u8, disp: i32, xmm: u8) {
    a.code.push(0xF3);
    x64_rex(a, false, xmm, 0, base);
    a.code.push(0x0F); a.code.push(0x7F);
    x64_modrm_disp(a, xmm, base, disp);
}

fn x64_movdqu_idx_d(a: X64Asm&, xmm: u8, base: u8, idx: u8, disp: i32) {
    a.code.push(0xF3);
    x64_rex(a, false, xmm, idx, base);
    a.code.push(0x0F); a.code.push(0x6F);
    x64_modrm_sib_disp(a, xmm, base, idx, disp);
}

fn x64_movdqu_store_idx_d(a: X64Asm&, base: u8, idx: u8, xmm: u8, disp: i32) {
    a.code.push(0xF3);
    x64_rex(a, false, xmm, idx, base);
    a.code.push(0x0F); a.code.push(0x7F);
    x64_modrm_sib_disp(a, xmm, base, idx, disp);
}

// [base + idx + disp] operand of an SSE instruction in map 0F, 0F38 or 0F3A.
// The caller appends the immediate of a 0F3A instruction.
fn x64_sse_idx_d(a: X64Asm&, prefix: u8, map: u8, op: u8, xmm: u8, base: u8, idx: u8, disp: i32) {
    if prefix != 0 { a.code.push(prefix); }
    x64_rex(a, false, xmm, idx, base);
    a.code.push(0x0F);
    if map != 0 { a.code.push(map); }
    a.code.push(op);
    x64_modrm_sib_disp(a, xmm, base, idx, disp);
}

fn x64_movdqu_rip(a: X64Asm&, xmm: u8, ro_off: i64) {
    if a.vex { x64_vec_move(a, xmm, LAST_RIP, ro_off); return; }
    a.code.push(0xF3);
    x64_rex(a, false, xmm, 0, 0);
    a.code.push(0x0F); a.code.push(0x6F);
    a.code.push(((xmm & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: ro_off, kind: 2 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

fn x64_sse_op_rm(a: X64Asm&, prefix: u8, op: u8, dst: u8, base: u8, disp: i32) {
    if prefix != 0 { a.code.push(prefix); }
    x64_rex(a, false, dst, 0, base);
    a.code.push(0x0F); a.code.push(op);
    x64_modrm_disp(a, dst, base, disp);
}

fn x64_sse_op(a: X64Asm&, prefix: u8, op: u8, dst: u8, src: u8) {
    if a.vex {
        if prefix == 0x66 && op == 0x6F || prefix == 0 && op == 0x28 { x64_vec_move(a, dst, LAST_COPY, src as i64); return; }
        let pp: u8 = if prefix == 0x66 { 1 } else if prefix == 0xF3 { 2 } else { 0 };
        let shape = x64_vec_shape(prefix, op);
        if shape == 2 { x64_vec_op(a, 1, pp, op, dst, dst, src); return; }
        if shape == 1 { x64_vec_unary(a, 1, pp, op, dst, src); return; }
    }
    if prefix != 0 { a.code.push(prefix); }
    x64_rex(a, false, dst, 0, src);
    a.code.push(0x0F); a.code.push(op);
    x64_modrm_reg(a, dst, src);
}

fn x64_pshufd(a: X64Asm&, dst: u8, src: u8, imm: u8) {
    a.code.push(0x66);
    x64_rex(a, false, dst, 0, src);
    a.code.push(0x0F); a.code.push(0x70);
    x64_modrm_reg(a, dst, src);
    a.code.push(imm);
}

fn x64_shufps(a: X64Asm&, dst: u8, src: u8, imm: u8) {
    x64_rex(a, false, dst, 0, src);
    a.code.push(0x0F); a.code.push(0xC6);
    x64_modrm_reg(a, dst, src);
    a.code.push(imm);
}

// SSSE3/SSE4.1/SSE4.2 (x86-64-v2 baseline): 66 0F 38 op dst, src
fn x64_sse38_op(a: X64Asm&, op: u8, dst: u8, src: u8) {
    if a.vex {
        let shape = x64_vec_shape38(op);
        if shape == 2 { x64_vec_op(a, 2, 1, op, dst, dst, src); return; }
        if shape == 1 { x64_vec_unary(a, 2, 1, op, dst, src); return; }
    }
    a.code.push(0x66);
    x64_rex(a, false, dst, 0, src);
    a.code.push(0x0F); a.code.push(0x38); a.code.push(op);
    x64_modrm_reg(a, dst, src);
}

// SSE2 16-byte aligned RIP-relative rodata fold: 66 0F op dst, [rip + ro_off]
fn x64_sse_rip(a: X64Asm&, op: u8, dst: u8, ro_off: i64) {
    if a.vex && x64_vec_shape(0x66, op) == 2 {
        let v = if x64_vec_last(a, dst) == LAST_COPY { x64_vec_undo(a) as! u8 } else { dst };
        x64_vec_emit(a, 1, 1, op, dst, v, LAST_RIP, ro_off);
        return;
    }
    a.code.push(0x66);
    x64_rex(a, false, dst, 0, 0);
    a.code.push(0x0F); a.code.push(op);
    a.code.push(((dst & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: ro_off, kind: 2 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

// SSSE3/SSE4.1 16-byte aligned RIP-relative rodata fold: 66 0F 38 op dst, [rip + ro_off]
fn x64_sse38_rip(a: X64Asm&, op: u8, dst: u8, ro_off: i64) {
    if a.vex && x64_vec_shape38(op) == 2 {
        let v = if x64_vec_last(a, dst) == LAST_COPY { x64_vec_undo(a) as! u8 } else { dst };
        x64_vec_emit(a, 2, 1, op, dst, v, LAST_RIP, ro_off);
        return;
    }
    a.code.push(0x66);
    x64_rex(a, false, dst, 0, 0);
    a.code.push(0x0F); a.code.push(0x38); a.code.push(op);
    a.code.push(((dst & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: ro_off, kind: 2 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

// SSSE3/SSE4.1 (x86-64-v2 baseline): 66 0F 3A op dst, src, imm8
fn x64_sse3a_op_imm(a: X64Asm&, op: u8, dst: u8, src: u8, imm: u8) {
    a.code.push(0x66);
    x64_rex(a, false, dst, 0, src);
    a.code.push(0x0F); a.code.push(0x3A); a.code.push(op);
    x64_modrm_reg(a, dst, src);
    a.code.push(imm);
}

fn x64_pinsrd_mem(a: X64Asm&, dst: u8, base: u8, disp: i32, lane: u8) {
    a.code.push(0x66);
    x64_rex(a,false,dst,0,base);
    a.code.append([0x0f,0x3a,0x22]);
    x64_modrm_disp(a,dst,base,disp);
    a.code.push(lane);
}

fn x64_add_u32_rodata(a: X64Asm&, val: u32) -> i64 {
    while (a.rodata.len & 3) != 0 { a.rodata.push(0); }
    let off = a.rodata.len;
    { let _u: u32 = val; a.rodata.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8]); }
    return off;
}

fn x64_movss_idx_d(a: X64Asm&, xmm: u8, base: u8, idx: u8, disp: i32, scale: u8 = 0) {
    a.code.push(0xF3);
    x64_rex(a, false, xmm, idx, base);
    a.code.push(0x0F); a.code.push(0x10);
    x64_modrm_sib_disp(a, xmm, base, idx, disp, scale);
}

fn x64_movsd_idx_d(a: X64Asm&, xmm: u8, base: u8, idx: u8, disp: i32, scale: u8 = 0) {
    a.code.push(0xF2);
    x64_rex(a, false, xmm, idx, base);
    a.code.push(0x0F); a.code.push(0x10);
    x64_modrm_sib_disp(a, xmm, base, idx, disp, scale);
}

fn x64_movss_store_idx_d(a: X64Asm&, base: u8, idx: u8, xmm: u8, disp: i32, scale: u8 = 0) {
    a.code.push(0xF3);
    x64_rex(a, false, xmm, idx, base);
    a.code.push(0x0F); a.code.push(0x11);
    x64_modrm_sib_disp(a, xmm, base, idx, disp, scale);
}

fn x64_movsd_store_idx_d(a: X64Asm&, base: u8, idx: u8, xmm: u8, disp: i32, scale: u8 = 0) {
    a.code.push(0xF2);
    x64_rex(a, false, xmm, idx, base);
    a.code.push(0x0F); a.code.push(0x11);
    x64_modrm_sib_disp(a, xmm, base, idx, disp, scale);
}

fn x64_movss_rm(a: X64Asm&, xmm: u8, base: u8, disp: i32) {
    a.code.push(0xF3);
    x64_rex(a, false, xmm, 0, base);
    a.code.push(0x0F); a.code.push(0x10);
    x64_modrm_disp(a, xmm, base, disp);
}

fn x64_movsd_rm(a: X64Asm&, xmm: u8, base: u8, disp: i32) {
    a.code.push(0xF2);
    x64_rex(a, false, xmm, 0, base);
    a.code.push(0x0F); a.code.push(0x10);
    x64_modrm_disp(a, xmm, base, disp);
}

fn x64_movss_mr(a: X64Asm&, base: u8, disp: i32, xmm: u8) {
    a.code.push(0xF3);
    x64_rex(a, false, xmm, 0, base);
    a.code.push(0x0F); a.code.push(0x11);
    x64_modrm_disp(a, xmm, base, disp);
}

fn x64_movsd_mr(a: X64Asm&, base: u8, disp: i32, xmm: u8) {
    a.code.push(0xF2);
    x64_rex(a, false, xmm, 0, base);
    a.code.push(0x0F); a.code.push(0x11);
    x64_modrm_disp(a, xmm, base, disp);
}

fn x64_sse_scalar_rip(a: X64Asm&, prefix: u8, op: u8, dst: u8, ro_off: i64) {
    if a.vex && prefix == 0 && x64_vec_shape(0, op) == 2 {
        let v = if x64_vec_last(a, dst) == LAST_COPY { x64_vec_undo(a) as! u8 } else { dst };
        x64_vec_emit(a, 1, 0, op, dst, v, LAST_RIP, ro_off);
        return;
    }
    if prefix != 0 { a.code.push(prefix); }
    x64_rex(a, false, dst, 0, 0);
    a.code.push(0x0F); a.code.push(op);
    a.code.push(((dst & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: ro_off, kind: 2 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

fn x64_add_v128_rodata(a: X64Asm&, lo: u64, hi: u64) -> i64 {
    // Bound lookup cost on large modules. Only reuse aligned constants
    // emitted here, never unrelated (possibly relocatable) data.
    for off in a.vec_ro_offs {
        if binary::u64le(a.rodata, off) == lo && binary::u64le(a.rodata, off+8) == hi { return off; }
    }
    while (a.rodata.len & 15) != 0 { a.rodata.push(0); }
    let off = a.rodata.len;
    { let _u: u64 = lo; a.rodata.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8, (_u >> 32) as! u8, (_u >> 40) as! u8, (_u >> 48) as! u8, (_u >> 56) as! u8]); }
    { let _u: u64 = hi; a.rodata.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8, (_u >> 32) as! u8, (_u >> 40) as! u8, (_u >> 48) as! u8, (_u >> 56) as! u8]); }
    if a.vec_ro_offs.len < 128 { a.vec_ro_offs.push(off); }
    return off;
}

fn x64_add_u64_rodata(a: X64Asm&, val: u64) -> i64 {
    for off in a.f64_ro_offs {
        if binary::u64le(a.rodata, off) == val { return off; }
    }
    while (a.rodata.len & 7) != 0 { a.rodata.push(0); }
    let off = a.rodata.len;
    { let _u: u64 = val; a.rodata.append([_u as! u8, (_u >> 8) as! u8, (_u >> 16) as! u8, (_u >> 24) as! u8, (_u >> 32) as! u8, (_u >> 40) as! u8, (_u >> 48) as! u8, (_u >> 56) as! u8]); }
    if a.f64_ro_offs.len < 256 {
        a.f64_ro_offs.push(off);
    }
    return off;
}

fn x64_movsd_rip(a: X64Asm&, dst: u8, ro_off: i64) {
    a.code.push(0xF2);
    x64_rex(a, false, dst, 0, 0);
    a.code.push(0x0F); a.code.push(0x10);
    a.code.push(((dst & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: ro_off, kind: 2 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

fn x64_movss_rip(a: X64Asm&, dst: u8, ro_off: i64) {
    a.code.push(0xF3);
    x64_rex(a, false, dst, 0, 0);
    a.code.push(0x0F); a.code.push(0x10);
    a.code.push(((dst & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: ro_off, kind: 2 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

fn x64_ucomiss_rip(a: X64Asm&, dst: u8, ro_off: i64) {
    x64_rex(a, false, dst, 0, 0);
    a.code.push(0x0F); a.code.push(0x2E);
    a.code.push(((dst & 7) << 3) | 5);
    a.fixups.push(X64Fixup { pos: a.code.len, label: ro_off, kind: 2 });
    a.code.append([0 as u8, 0 as u8, 0 as u8, 0 as u8]);
}

fn x64_ucomiss(a: X64Asm&, lhs: u8, rhs: u8) {
    x64_rex(a, false, lhs, 0, rhs);
    a.code.push(0x0F); a.code.push(0x2E);
    x64_modrm_reg(a, lhs, rhs);
}

fn x64_ucomisd(a: X64Asm&, lhs: u8, rhs: u8) {
    a.code.push(0x66);
    x64_rex(a, false, lhs, 0, rhs);
    a.code.push(0x0F); a.code.push(0x2E);
    x64_modrm_reg(a, lhs, rhs);
}

// The conversion keeps the upper part of its destination. Clear that first, or
// it waits for whatever wrote the register last.
fn x64_cvtsi2fp(a: X64Asm&, w64: bool, is_f64: bool, xmm_dst: u8, gpr_src: u8) {
    x64_sse_op(a, 0, 0x57, xmm_dst, xmm_dst);
    a.code.push(if is_f64 { 0xF2 } else { 0xF3 });
    x64_rex(a, w64, xmm_dst, 0, gpr_src);
    a.code.push(0x0F); a.code.push(0x2A);
    x64_modrm_reg(a, xmm_dst, gpr_src);
}

fn x64_cvttfp2si(a: X64Asm&, w64: bool, is_f64: bool, gpr_dst: u8, xmm_src: u8) {
    a.code.push(if is_f64 { 0xF2 } else { 0xF3 });
    x64_rex(a, w64, gpr_dst, 0, xmm_src);
    a.code.push(0x0F); a.code.push(0x2C);
    x64_modrm_reg(a, gpr_dst, xmm_src);
}

fn x64_patch_fixups_pic(a: X64Asm&, code_vaddr: u64, rodata_vaddr: u64, bss_vaddr: u64) {
    for fx in a.fixups {
        if fx.kind == 0 {
            let target = a.labels[fx.label];
            assert(target >= 0);
            let rel = (target - (fx.pos + 4)) as! i32;
            let u = rel as! u32;
            a.code[fx.pos] = u as! u8;
            a.code[fx.pos + 1] = (u >> 8) as! u8;
            a.code[fx.pos + 2] = (u >> 16) as! u8;
            a.code[fx.pos + 3] = (u >> 24) as! u8;
        } else if fx.kind == 1 {
            let addr = rodata_vaddr + (fx.label as u64);
            for k in 8 {
                a.code[fx.pos + k] = ((addr >> (k * 8)) & 0xFF) as! u8;
            }
        } else if fx.kind == 5 {
            let slot = (rodata_vaddr as i64)+fx.pos;
            let rel = ((code_vaddr as i64)+a.labels[fx.label]-slot) as! u32;
            for k in 4 { a.rodata[fx.pos+k] = (rel>>(8*k)) as! u8; }
        } else if fx.kind == 4 {
            let target = a.labels[fx.label];
            let rel = (target - fx.pos) as! i32;
            let u = rel as! u32;
            a.code[fx.pos] = u as! u8;
            a.code[fx.pos + 1] = (u >> 8) as! u8;
            a.code[fx.pos + 2] = (u >> 16) as! u8;
            a.code[fx.pos + 3] = (u >> 24) as! u8;
        } else {
            let target_vaddr = (if fx.kind == 2 { rodata_vaddr } else { bss_vaddr }) + (fx.label as u64);
            let next_rip = code_vaddr + ((fx.pos + 4) as u64);
            let rel = ((target_vaddr as! i64) - (next_rip as! i64)) as! i32;
            let u = rel as! u32;
            a.code[fx.pos] = u as! u8;
            a.code[fx.pos + 1] = (u >> 8) as! u8;
            a.code[fx.pos + 2] = (u >> 16) as! u8;
            a.code[fx.pos + 3] = (u >> 24) as! u8;
        }
    }
}

fn x64_patch_fixups(a: X64Asm&, rodata_vaddr: u64) {
    x64_patch_fixups_pic(a, 0, rodata_vaddr, 0);
}

// Copy a checked rightward overlap from the end. Each load precedes its
// store even for a one-byte shift. RCX counts bytes, XMM0 is scratch.
fn x64_backward_blocks(a: X64Asm&, src: u8) {
    let copy16 = x64_new_label(a);
    let check = x64_new_label(a);
    x64_jmp(a,check);
    // Keep the hot backward copy loop aligned as the host image changes.
    x64_align16(a);
    x64_bind(a,copy16);
    x64_movdqu_idx_d(a,0,src,RCX,0);
    x64_movdqu_store_idx_d(a,RDI,RCX,0,0);
    x64_bind(a,check);
    x64_sub_ri(a,true,RCX,16);
    x64_jcc(a,CC_AE,copy16);
    x64_add_ri(a,true,RCX,16); // Restore the 0..15 byte prefix after underflow.
}

// RSI and RDI are checked source and destination pointers. RCX is the
// byte count. Use addresses so distinct imports of one table can alias.
fn x64_memmove(a: X64Asm&) {
    let forward = x64_new_label(a);
    let done = x64_new_label(a);
    x64_mov_rr(a,true,RAX,RDI);
    x64_sub_rr(a,true,RAX,RSI);
    x64_jcc(a,CC_BE,forward);
    x64_cmp_rr(a,true,RAX,RCX);
    x64_jcc(a,CC_AE,forward);
    x64_backward_blocks(a,RSI);
    x64_test_rr(a,true,RCX,RCX);
    x64_jcc(a,CC_E,done);
    let prefix = x64_new_label(a);
    x64_bind(a,prefix);
    x64_sub_ri(a,true,RCX,1);
    x64_load_idx8_zx(a,RAX,RSI,RCX);
    x64_store_idx8(a,RDI,RCX,RAX);
    x64_jcc(a,CC_NE,prefix);
    x64_jmp(a,done);
    x64_bind(a,forward);
    a.code.append("\xf3\xa4");
    x64_bind(a,done);
}

fn x64_mprotect_rw(a: X64Asm&, failure: i64) {
    x64_mov_ri32(a, RAX, 10); // SYS_mprotect(RDI, RSI, PROT_READ | PROT_WRITE)
    x64_mov_ri32(a, RDX, 3);
    x64_syscall(a);
    x64_test_rr(a, true, RAX, RAX);
    x64_jcc(a, CC_NE, failure);
}
