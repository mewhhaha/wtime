/// Compact 12-byte 3-address register instruction over raw untyped `u64` slots.
///
/// Representation invariant:
/// - `i32` / `f32`: payload in low 32 bits, zero-extended to `u64`.
/// - `i64` / `f64`: full 64-bit payload.
#[derive(Clone, Copy, Debug)]
pub(super) enum RegOp {
    /// Basic-block header on forward control boundaries: charges `fuel` when fuel is active.
    Block {
        meta: u32,
        fuel: u16,
    },
    /// Basic-block header on loop headers, function entries, and MAX_BLOCK_OPS splits:
    /// checks cancellation and charges `fuel` (bails at `meta` if short).
    CheckBlock {
        meta: u32,
        fuel: u16,
    },
    /// Register move: `reg[dst] = reg[src]`.
    Mov {
        dst: u16,
        src: u16,
    },
    /// Load 32-bit constant (zero-extended into `u64`).
    Const32 {
        dst: u16,
        val: u32,
    },
    /// Load 64-bit constant from `consts[idx]`.
    Const64 {
        dst: u16,
        idx: u32,
    },

    // ---- Non-trapping 3-address i32 ALU ----
    I32Eqz {
        dst: u16,
        src: u16,
    },
    I32Add {
        dst: u16,
        a: u16,
        b: u16,
    },
    I32Sub {
        dst: u16,
        a: u16,
        b: u16,
    },
    I32Mul {
        dst: u16,
        a: u16,
        b: u16,
    },
    I32DivS {
        dst: u16,
        a: u16,
        b: u16,
        src_off: u8,
    },
    I32DivU {
        dst: u16,
        a: u16,
        b: u16,
        src_off: u8,
    },
    I32RemS {
        dst: u16,
        a: u16,
        b: u16,
        src_off: u8,
    },
    I32RemU {
        dst: u16,
        a: u16,
        b: u16,
        src_off: u8,
    },
    I32And {
        dst: u16,
        a: u16,
        b: u16,
    },
    I32Or {
        dst: u16,
        a: u16,
        b: u16,
    },
    I32Xor {
        dst: u16,
        a: u16,
        b: u16,
    },
    I32Shl {
        dst: u16,
        a: u16,
        b: u16,
    },
    I32ShrS {
        dst: u16,
        a: u16,
        b: u16,
    },
    I32ShrU {
        dst: u16,
        a: u16,
        b: u16,
    },
    I32Rotl {
        dst: u16,
        a: u16,
        b: u16,
    },
    I32Rotr {
        dst: u16,
        a: u16,
        b: u16,
    },
    I32Cmp {
        cmp: u8,
        dst: u16,
        a: u16,
        b: u16,
    },
    I32CmpImm {
        cmp: u8,
        dst: u16,
        a: u16,
        imm: i32,
    },

    // ---- Superinstructions: immediate i32 ALU ----
    I32AddImm {
        dst: u16,
        src: u16,
        imm: i32,
    },
    I32SubImm {
        dst: u16,
        src: u16,
        imm: i32,
    },
    I32MulImm {
        dst: u16,
        src: u16,
        imm: i32,
    },
    /// Non-zero non-power-of-two constant unsigned divide via Lemire 64-bit reciprocal `consts[cidx]`.
    I32DivUConst {
        dst: u16,
        src: u16,
        cidx: u32,
    },
    /// Non-zero divisor constant unsigned remainder (cannot trap).
    I32RemUImm {
        dst: u16,
        src: u16,
        imm: u32,
    },
    I32AndImm {
        dst: u16,
        src: u16,
        imm: u32,
    },
    I32OrImm {
        dst: u16,
        src: u16,
        imm: u32,
    },
    I32XorImm {
        dst: u16,
        src: u16,
        imm: u32,
    },
    I32ShlImm {
        dst: u16,
        src: u16,
        shift: u32,
    },
    I32ShrSImm {
        dst: u16,
        src: u16,
        shift: u32,
    },
    I32ShrUImm {
        dst: u16,
        src: u16,
        shift: u32,
    },
    I32RotlImm {
        dst: u16,
        src: u16,
        shift: u32,
    },
    I32RotrImm {
        dst: u16,
        src: u16,
        shift: u32,
    },

    // ---- Non-trapping 3-address i64 ALU & conversions ----
    I64Add {
        dst: u16,
        a: u16,
        b: u16,
    },
    I64Sub {
        dst: u16,
        a: u16,
        b: u16,
    },
    I64Mul {
        dst: u16,
        a: u16,
        b: u16,
    },
    I64And {
        dst: u16,
        a: u16,
        b: u16,
    },
    I64Or {
        dst: u16,
        a: u16,
        b: u16,
    },
    I64Xor {
        dst: u16,
        a: u16,
        b: u16,
    },
    I64Shl {
        dst: u16,
        a: u16,
        b: u16,
    },
    I64ShrS {
        dst: u16,
        a: u16,
        b: u16,
    },
    I64ShrU {
        dst: u16,
        a: u16,
        b: u16,
    },
    I64AddImm {
        dst: u16,
        src: u16,
        imm: i32,
    },
    I64Cmp {
        cmp: u8,
        dst: u16,
        a: u16,
        b: u16,
    },
    /// `i32.wrap_i64` and `i64.extend_i32_u` (both zero-extend low 32 bits).
    I32WrapI64 {
        dst: u16,
        src: u16,
    },
    I64ExtendI32S {
        dst: u16,
        src: u16,
    },

    // ---- Non-trapping 3-address f32/f64 ALU ----
    F32Add {
        dst: u16,
        a: u16,
        b: u16,
    },
    F32Sub {
        dst: u16,
        a: u16,
        b: u16,
    },
    F32Mul {
        dst: u16,
        a: u16,
        b: u16,
    },
    F32Div {
        dst: u16,
        a: u16,
        b: u16,
    },
    F64Add {
        dst: u16,
        a: u16,
        b: u16,
    },
    F64Sub {
        dst: u16,
        a: u16,
        b: u16,
    },
    F64Mul {
        dst: u16,
        a: u16,
        b: u16,
    },
    F64Div {
        dst: u16,
        a: u16,
        b: u16,
    },
    F64Min {
        dst: u16,
        a: u16,
        b: u16,
    },
    F64Max {
        dst: u16,
        a: u16,
        b: u16,
    },
    F64Cmp {
        cmp: u8,
        dst: u16,
        a: u16,
        b: u16,
    },
    F64AddConst {
        dst: u16,
        src: u16,
        cidx: u32,
    },
    F64SubConst {
        dst: u16,
        src: u16,
        cidx: u32,
    },
    F64MulConst {
        dst: u16,
        src: u16,
        cidx: u32,
    },
    F64MinConst {
        dst: u16,
        src: u16,
        cidx: u32,
    },
    F64MaxConst {
        dst: u16,
        src: u16,
        cidx: u32,
    },
    /// Fused `dst = acc + (a * b)` with exact two-rounding IEEE-754 Wasm semantics (`f32`).
    F32MulAdd {
        dst: u16,
        acc: u16,
        a: u16,
        b: u16,
    },
    /// Fused `dst = acc + (a * b)` with exact two-rounding IEEE-754 Wasm semantics (`f64`).
    F64MulAdd {
        dst: u16,
        acc: u16,
        a: u16,
        b: u16,
    },

    // ---- Generic scalar unary/binary (including trapping div/rem/trunc) ----
    Unary {
        op: u16,
        dst: u16,
        src: u16,
        src_off: u8,
    },
    Binary {
        op: u16,
        dst: u16,
        a: u16,
        b: u16,
        src_off: u8,
    },

    Select {
        dst: u16,
        a: u16,
        b: u16,
        cond: u16,
    },

    // ---- Scalar globals ----
    GlobalGet {
        dst: u16,
        global: u32,
    },
    GlobalSet {
        src: u16,
        global: u32,
    },

    // ---- Fast memory-0 loads & stores (memory32 & memory64) ----
    /// 4-byte load (`i32.load` and `f32.load`).
    LoadI32 {
        dst: u16,
        addr: u16,
        offset: u32,
        src_off: u8,
    },
    /// 8-byte load (`i64.load` and `f64.load`).
    LoadI64 {
        dst: u16,
        addr: u16,
        offset: u32,
        src_off: u8,
    },
    /// Unsigned 8-bit load (`i32.load8_u`).
    LoadI32U8 {
        dst: u16,
        addr: u16,
        offset: u32,
        src_off: u8,
    },
    /// Unsigned 16-bit load (`i32.load16_u`).
    LoadI32U16 {
        dst: u16,
        addr: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `acc = acc.wrapping_add(mem0[addr + offset] as u8)`.
    LoadU8Add {
        acc: u16,
        addr: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `acc = acc.wrapping_add(u32(mem0[addr + offset]))`.
    LoadI32Add {
        acc: u16,
        addr: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `acc = f32(acc) + f32(mem0[addr + offset])`.
    LoadF32Add {
        acc: u16,
        addr: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `acc = f64(acc) + f64(mem0[addr + offset])`.
    LoadF64Add {
        acc: u16,
        addr: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `acc = acc.wrapping_add(u32(mem0[(base + (idx << 2)) + offset]))` (memory32).
    LoadI32Shl2AddAcc {
        acc: u16,
        base: u16,
        idx: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `acc = f64(acc) + f64(mem0[(base + (idx << 3)) + offset])` (memory32).
    LoadF64Shl3AddAcc {
        acc: u16,
        base: u16,
        idx: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `dst = mem0[(a + b) + offset]` (i32/f32, memory32).
    LoadI32AddAddr {
        dst: u16,
        a: u16,
        b: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `dst = mem0[(a + b) + offset]` (i64/f64, memory32).
    LoadI64AddAddr {
        dst: u16,
        a: u16,
        b: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `dst = mem0[(idx << 2) + offset]` (i32/f32, memory32).
    LoadI32Shl2 {
        dst: u16,
        idx: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `dst = mem0[(base + (idx << 2)) + offset]` (i32/f32, memory32).
    LoadI32Shl2Add {
        dst: u16,
        base: u16,
        idx: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `dst = mem0[(base + (idx << 3)) + offset]` (i64/f64, memory32).
    LoadI64Shl3Add {
        dst: u16,
        base: u16,
        idx: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `dst = mem0[(a + b) + offset] as u8` (memory32).
    LoadU8AddAddr {
        dst: u16,
        a: u16,
        b: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `dst = mem0[(addr as u32).wrapping_add(imm)]` (i32/f32, offset=0, memory32).
    LoadI32AddImm {
        dst: u16,
        addr: u16,
        imm: u32,
        src_off: u8,
    },
    /// Fused `dst = mem0[(addr as u32).wrapping_add(imm)] as u8` (offset=0, memory32).
    LoadU8AddImm {
        dst: u16,
        addr: u16,
        imm: u32,
        src_off: u8,
    },
    /// Fused `acc += mem0[(addr as u32).wrapping_add(imm)] as u8` (offset=0, memory32).
    LoadU8AddImmAcc {
        acc: u16,
        addr: u16,
        imm: u32,
        src_off: u8,
    },
    /// 4-byte store (`i32.store` and `f32.store`).
    StoreI32 {
        addr: u16,
        val: u16,
        offset: u32,
        src_off: u8,
    },
    /// 8-byte store (`i64.store` and `f64.store`).
    StoreI64 {
        addr: u16,
        val: u16,
        offset: u32,
        src_off: u8,
    },
    /// 1-byte store (`i32.store8`).
    StoreI32_8 {
        addr: u16,
        val: u16,
        offset: u32,
        src_off: u8,
    },
    /// 2-byte store (`i32.store16`).
    StoreI32_16 {
        addr: u16,
        val: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused 4-byte immediate store (`mem0[addr + offset] = val`, covers zero-stores & constants).
    StoreI32Imm {
        addr: u16,
        val: u32,
        offset: u16,
        src_off: u8,
    },
    /// Fused 1-byte immediate store (`mem0[addr + offset] = val`).
    StoreI32_8Imm {
        addr: u16,
        val: u8,
        offset: u32,
        src_off: u8,
    },
    /// Fused `mem0[(addr as u32).wrapping_add(imm)] = val as u32` (offset=0, memory32).
    StoreI32AddImm {
        addr: u16,
        val: u16,
        imm: u32,
        src_off: u8,
    },
    /// Fused `mem0[(addr as u32).wrapping_add(imm)] = val as u8` (offset=0, memory32).
    StoreI32_8AddImm {
        addr: u16,
        val: u16,
        imm: u32,
        src_off: u8,
    },
    /// Fused `mem0[(idx << 2) + offset] = val as u32` (memory32).
    StoreI32Shl2 {
        idx: u16,
        val: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `mem0[(base + (idx << 2)) + offset] = val as u32` (memory32).
    StoreI32Shl2Add {
        base: u16,
        idx: u16,
        val: u16,
        offset: u32,
        src_off: u8,
    },
    /// Fused `mem0[(base + (idx << 3)) + offset] = val as u64` (memory32).
    StoreI64Shl3Add {
        base: u16,
        idx: u16,
        val: u16,
        offset: u32,
        src_off: u8,
    },
    /// General scalar load/store (any opcode `0x28..=0x3e`, any memory, full `u64` offset).
    MemGen {
        op: u16,
        addr: u16,
        val: u16,
        arg_idx: u32,
        src_off: u8,
    },
    MemSize {
        dst: u16,
        mem: u32,
    },
    MemGrow {
        dst: u16,
        delta: u16,
        mem: u32,
        src_off: u8,
    },
    /// Fast `memory.copy 0 0` on unshared memory 0.
    MemCopy0 {
        dst: u16,
        src: u16,
        len: u16,
        src_off: u8,
    },
    /// Fast `memory.fill 0` on unshared memory 0.
    MemFill0 {
        dst: u16,
        val: u16,
        len: u16,
        src_off: u8,
    },
    /// General bulk memory/table op:
    /// `0=memory.copy`, `1=memory.fill`, `2=memory.init`, `3=data.drop`,
    /// `4=table.init`, `5=elem.drop`, `6=table.copy`.
    MemBulkGen {
        kind: u8,
        src_off: u8,
        dst: u16,
        src_or_val: u16,
        len: u16,
        arg_idx: u16,
    },
    /// `table.size table` -> `reg[dst] = len`.
    TableSize {
        dst: u16,
        table: u32,
    },

    // ---- Superinstructions: fused compare-and-branch & counted loop step ----
    /// `if cmp(reg[a], reg[b]) { ip = target }`.
    I32CmpBrIf {
        cmp: u8,
        a: u16,
        b: u16,
        target: u32,
    },
    /// `if cmp(reg[a], imm) { ip = target }`.
    I32CmpImmBrIf {
        cmp: u8,
        a: u16,
        imm: i32,
        target: u32,
    },
    /// `if cmp_i64(reg[a], reg[b]) { ip = target }`.
    I64CmpBrIf {
        cmp: u8,
        a: u16,
        b: u16,
        target: u32,
    },
    /// `reg[r] += step; if (reg[r] as u32) < (reg[limit] as u32) { ip = target }`.
    I32IncLtUBrIf {
        reg: u16,
        limit: u16,
        step: i16,
        target: u32,
    },
    /// `reg[r] += step; if (reg[r] as i32) < (reg[limit] as i32) { ip = target }`.
    I32IncLtSBrIf {
        reg: u16,
        limit: u16,
        step: i16,
        target: u32,
    },
    /// `reg[r] += step; if (reg[r] as u32) != (reg[limit] as u32) { ip = target }`.
    I32IncNeBrIf {
        reg: u16,
        limit: u16,
        step: i16,
        target: u32,
    },
    /// `reg[r] += step; if (reg[r] as u32) != 0 { ip = target }`.
    I32IncBrIfNonZero {
        reg: u16,
        step: i32,
        target: u32,
    },
    /// `reg[r] += step; if cmp(reg[r], imm) { ip = target }` (signed `imm` for `lt_s/gt_s/le_s/ge_s`, unsigned otherwise).
    I32IncCmpImmBrIf {
        cmp: u8,
        step: i8,
        reg: u16,
        imm: u16,
        target: u32,
    },
    /// `reg[reg] = (reg[reg] as u32).wrapping_add(imm as u32) as u64; ip = target`.
    I32AddImmJump {
        reg: u16,
        imm: i32,
        target: u32,
    },

    // ---- Control flow ----
    Jump {
        target: u32,
    },
    BrIf {
        cond: u16,
        target: u32,
    },
    BrIfZero {
        cond: u16,
        target: u32,
    },
    /// Branch to `target` if `refs[r]` is null (`br_on_null` / `br_on_non_null` fallthrough).
    BrIfNull {
        r: u16,
        target: u32,
    },
    /// Branch to `target` if `refs[r]` is non-null (`br_on_non_null` / `br_on_null` fallthrough).
    BrIfNonNull {
        r: u16,
        target: u32,
    },
    BrTable {
        selector: u16,
        table_idx: u32,
    },
    MoveRange {
        dst_base: u16,
        src_base: u16,
        count: u16,
    },
    Call {
        call_idx: u32,
        src_off: u8,
    },
    CallIndirect {
        call_idx: u32,
        src_off: u8,
    },
    ReturnCall {
        call_idx: u32,
        src_off: u8,
    },
    ReturnCallIndirect {
        call_idx: u32,
        src_off: u8,
    },
    CallRef {
        call_idx: u32,
        src_off: u8,
    },
    ReturnCallRef {
        call_idx: u32,
        src_off: u8,
    },
    /// Wide 128-bit integer arithmetic (`0=add128, 1=sub128, 2=mul_wide_s, 3=mul_wide_u`)
    /// operating in-place on contiguous slots `base..base+4` (or `+2`) and writing `(lo, hi)` to `base..base+2`.
    WideArith {
        kind: u8,
        base: u16,
    },
    // ---- Native SIMD & Relaxed SIMD (2 consecutive `u64` slots per `v128`) ----
    MovV128 {
        dst: u16,
        src: u16,
    },
    ConstV128 {
        dst: u16,
        idx: u32,
    },
    SelectV128 {
        dst: u16,
        a: u16,
        b: u16,
        cond: u16,
    },
    GlobalGetV128 {
        dst: u16,
        global: u32,
    },
    GlobalSetV128 {
        src: u16,
        global: u32,
    },
    LoadV128 {
        dst: u16,
        addr: u16,
        offset: u32,
        src_off: u8,
    },
    /// Unboxed mem0 SIMD splat/extend/zero load (`kind` in `0..=11`:
    /// `0..=5` = `load{8x8,16x4,32x2}_{s,u}`, `6..=9` = `load{8,16,32,64}_splat`,
    /// `10..=11` = `load{32,64}_zero`).
    LoadV128Kind {
        kind: u8,
        src_off: u8,
        dst: u16,
        addr: u16,
        offset: u32,
    },
    /// Unboxed mem0 `v128.load{8,16,32,64}_lane` (`kind_lane = (width_kind << 4) | lane`).
    LoadV128Lane {
        kind_lane: u8,
        src_off: u8,
        dst: u16,
        addr: u16,
        src_vec: u16,
        offset: u16,
    },
    StoreV128 {
        addr: u16,
        val: u16,
        offset: u32,
        src_off: u8,
    },
    /// Unboxed mem0 `v128.store{8,16,32,64}_lane` (`kind_lane = (width_kind << 4) | lane`).
    StoreV128Lane {
        kind_lane: u8,
        src_off: u8,
        addr: u16,
        src_vec: u16,
        offset: u32,
    },
    SimdMemGen {
        op: u16,
        addr: u16,
        val: u16,
        arg_idx: u32,
        src_off: u8,
    },
    SimdShuffle {
        dst: u16,
        a: u16,
        b: u16,
        mask_idx: u16,
    },
    /// Unboxed `i8x16.splat` directly on `[u64; 2]` slots.
    V128Splat8 {
        dst: u16,
        src: u16,
    },
    /// Unboxed `i16x8.splat` directly on `[u64; 2]` slots.
    V128Splat16 {
        dst: u16,
        src: u16,
    },
    /// Unboxed `i32x4.splat` / `f32x4.splat` directly on `[u64; 2]` slots.
    V128Splat32 {
        dst: u16,
        src: u16,
    },
    /// Unboxed `i64x2.splat` / `f64x2.splat` directly on `[u64; 2]` slots.
    V128Splat64 {
        dst: u16,
        src: u16,
    },
    /// Unboxed `v128.not`.
    V128Not {
        dst: u16,
        src: u16,
    },
    /// Unboxed `v128.and`.
    V128And {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `v128.andnot`.
    V128AndNot {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `v128.or`.
    V128Or {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `v128.xor`.
    V128Xor {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `v128.bitselect` (and relaxed `laneselect`).
    V128Bitselect {
        dst: u16,
        a: u16,
        b: u16,
        c: u16,
    },
    /// Unboxed `v128.any_true`.
    V128AnyTrue {
        dst: u16,
        src: u16,
    },
    /// Unboxed `i8x16.bitmask`.
    I8x16Bitmask {
        dst: u16,
        src: u16,
    },
    /// Unboxed `i32x4.bitmask`.
    I32x4Bitmask {
        dst: u16,
        src: u16,
    },
    /// Unboxed `i32x4.extract_lane` / `f32x4.extract_lane` (zero-extended to `u64`).
    SimdExtract32 {
        dst: u16,
        src: u16,
        lane: u8,
    },
    /// Unboxed `i8x16.add`.
    I8x16Add {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `i8x16.sub`.
    I8x16Sub {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `i16x8.add`.
    I16x8Add {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `i16x8.sub`.
    I16x8Sub {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `i16x8.mul`.
    I16x8Mul {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `i32x4.add`.
    I32x4Add {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `i32x4.sub`.
    I32x4Sub {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `i32x4.mul`.
    I32x4Mul {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `i32x4.{eq,ne,lt_s,lt_u,gt_s,gt_u,le_s,le_u,ge_s,ge_u}` (`cmp` in `0..=9`).
    I32x4Cmp {
        cmp: u8,
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `i32x4.{shl,shr_s,shr_u}` (`kind` in `0..=2`, shift count masked `& 31`).
    I32x4Shift {
        kind: u8,
        dst: u16,
        a: u16,
        sh: u16,
    },
    /// Unboxed `i64x2.add`.
    I64x2Add {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `i64x2.sub`.
    I64x2Sub {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `i64x2.mul`.
    I64x2Mul {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f32x4.abs`.
    F32x4Abs {
        dst: u16,
        src: u16,
    },
    /// Unboxed `f32x4.neg`.
    F32x4Neg {
        dst: u16,
        src: u16,
    },
    /// Unboxed `f32x4.sqrt`.
    F32x4Sqrt {
        dst: u16,
        src: u16,
    },
    /// Unboxed `f32x4.add`.
    F32x4Add {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f32x4.sub`.
    F32x4Sub {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f32x4.mul`.
    F32x4Mul {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f32x4.div`.
    F32x4Div {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f32x4.min` (and `f32x4.relaxed_min`) with canonical Wasm NaN & `-0.0` semantics.
    F32x4Min {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f32x4.max` (and `f32x4.relaxed_max`) with canonical Wasm NaN & `+0.0` semantics.
    F32x4Max {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f32x4.pmin`.
    F32x4PMin {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f32x4.pmax`.
    F32x4PMax {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f32x4.{eq,ne,lt,gt,le,ge}` (`cmp` in `0..=5`).
    F32x4Cmp {
        cmp: u8,
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Fused unboxed `dst = acc + (a * b)` on 4×`f32` with exact two-rounding IEEE-754 semantics.
    F32x4MulAdd {
        dst: u16,
        acc: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f32x4.relaxed_madd`: `a * b + c` (fused single-rounding `mul_add`).
    F32x4RelaxedMadd {
        dst: u16,
        a: u16,
        b: u16,
        c: u16,
    },
    /// Unboxed `f32x4.relaxed_nmadd`: `(-a) * b + c` (fused single-rounding `mul_add`).
    F32x4RelaxedNmadd {
        dst: u16,
        a: u16,
        b: u16,
        c: u16,
    },
    /// Unboxed `f32x4.convert_i32x4_s`.
    F32x4ConvertI32x4S {
        dst: u16,
        src: u16,
    },
    /// Unboxed `f32x4.convert_i32x4_u`.
    F32x4ConvertI32x4U {
        dst: u16,
        src: u16,
    },
    /// Unboxed `f64x2.abs`.
    F64x2Abs {
        dst: u16,
        src: u16,
    },
    /// Unboxed `f64x2.neg`.
    F64x2Neg {
        dst: u16,
        src: u16,
    },
    /// Unboxed `f64x2.sqrt`.
    F64x2Sqrt {
        dst: u16,
        src: u16,
    },
    /// Unboxed `f64x2.add`.
    F64x2Add {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f64x2.sub`.
    F64x2Sub {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f64x2.mul`.
    F64x2Mul {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f64x2.div`.
    F64x2Div {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f64x2.min` (and `f64x2.relaxed_min`) with canonical Wasm NaN & `-0.0` semantics.
    F64x2Min {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f64x2.max` (and `f64x2.relaxed_max`) with canonical Wasm NaN & `+0.0` semantics.
    F64x2Max {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f64x2.pmin`.
    F64x2PMin {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f64x2.pmax`.
    F64x2PMax {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f64x2.{eq,ne,lt,gt,le,ge}` (`cmp` in `0..=5`).
    F64x2Cmp {
        cmp: u8,
        dst: u16,
        a: u16,
        b: u16,
    },
    /// Fused unboxed `dst = acc + (a * b)` on 2×`f64` with exact two-rounding IEEE-754 semantics.
    F64x2MulAdd {
        dst: u16,
        acc: u16,
        a: u16,
        b: u16,
    },
    /// Unboxed `f64x2.relaxed_madd`: `a * b + c` (fused single-rounding `mul_add`).
    F64x2RelaxedMadd {
        dst: u16,
        a: u16,
        b: u16,
        c: u16,
    },
    /// Unboxed `f64x2.relaxed_nmadd`: `(-a) * b + c` (fused single-rounding `mul_add`).
    F64x2RelaxedNmadd {
        dst: u16,
        a: u16,
        b: u16,
        c: u16,
    },
    SimdUnary {
        op: u16,
        dst: u16,
        src: u16,
        lane: u8,
    },
    SimdBinary {
        op: u16,
        dst: u16,
        a: u16,
        b: u16,
        lane: u8,
    },
    SimdTernary {
        op: u16,
        dst: u16,
        a: u16,
        b: u16,
        c: u16,
    },
    // ---- Reference operations (parallel `ref_bank: Vec<RefValue>`) ----
    MovRef {
        dst: u16,
        src: u16,
    },
    MoveRefRange {
        dst_base: u16,
        src_base: u16,
        count: u16,
    },
    RefNull {
        dst: u16,
        heap_idx: u32,
    },
    RefIsNull {
        dst: u16,
        src: u16,
    },
    RefFunc {
        dst: u16,
        func_idx: u32,
    },
    RefEq {
        dst: u16,
        a: u16,
        b: u16,
    },
    RefAsNonNull {
        dst: u16,
        src: u16,
        src_off: u8,
    },
    SelectRef {
        dst: u16,
        a: u16,
        b: u16,
        cond: u16,
    },
    GlobalGetRef {
        dst: u16,
        global: u32,
    },
    GlobalSetRef {
        src: u16,
        global: u32,
    },
    TableGet {
        dst: u16,
        idx: u16,
        table: u32,
        src_off: u8,
    },
    TableSet {
        idx: u16,
        val: u16,
        table: u32,
        src_off: u8,
    },
    /// `table.grow table`: grows `table` by `regs[delta]` elements initialized to `refs[val]`,
    /// writing old length (or `-1` on failure) into `regs[dst]`.
    TableGrow {
        dst: u16,
        val: u16,
        delta: u16,
        table: u32,
    },
    /// `table.fill table`: fills `regs[len]` slots starting at `regs[dst]` with `refs[val]`.
    TableFill {
        dst: u16,
        val: u16,
        len: u16,
        table: u32,
        src_off: u8,
    },
    // ---- Fast non-allocating WasmGC operations ----
    /// `ref.i31`: sign-extending 31-bit tag in `refs[dst]`, zero heap access.
    RefI31 {
        dst: u16,
        src: u16,
    },
    /// `i31.get_s` / `i31.get_u`: untag `refs[src]` into `regs[dst]` (traps on null).
    I31Get {
        signed: bool,
        src_off: u8,
        dst: u16,
        src: u16,
    },
    /// `array.len`: reads length of `refs[src]` directly from `store.gc`.
    ArrayLen {
        dst: u16,
        src: u16,
        src_off: u8,
    },
    /// `struct.get` / `struct.get_s` / `struct.get_u` directly on `store.gc`.
    StructGet {
        kind: u8,
        src_off: u8,
        dst: u16,
        obj: u16,
        field: u16,
    },
    /// `struct.set` directly on `store.gc`.
    StructSet {
        kind: u8,
        src_off: u8,
        obj: u16,
        val: u16,
        field: u16,
    },
    /// `array.get` / `array.get_s` / `array.get_u` directly on `store.gc`.
    ArrayGet {
        kind: u8,
        src_off: u8,
        dst: u16,
        obj: u16,
        idx: u16,
    },
    /// `array.set` directly on `store.gc`.
    ArraySet {
        kind: u8,
        src_off: u8,
        obj: u16,
        idx: u16,
        val: u16,
    },
    /// WasmGC allocations, bulk array operations, and `custom_descriptors` struct allocations
    /// (`gc_alloc_args[arg_idx]`).
    /// `kind`: `0=struct.new`, `1=struct.new_default`, `2=array.new`, `3=array.new_default`,
    /// `4=array.new_fixed`, `5=array.new_data`, `6=array.new_elem`, `7=array.fill`,
    /// `8=array.copy`, `9=array.init_data`, `10=array.init_elem`,
    /// `11=struct.new_desc`, `12=struct.new_default_desc`.
    GcAlloc {
        kind: u8,
        src_off: u8,
        dst: u16,
        arg_idx: u32,
    },
    /// `any.convert_extern` (`to_extern = false`) / `extern.convert_any` (`to_extern = true`).
    ExternConvert {
        to_extern: bool,
        src_off: u8,
        dst: u16,
        src: u16,
    },
    /// `ref.get_desc`: extracts custom descriptor `GcRef` from `refs[src]` into `refs[dst]`.
    RefGetDesc {
        dst: u16,
        src: u16,
        src_off: u8,
    },
    /// GC type tests & casts (`ref.test`, `ref.cast`, `ref.cast_desc_eq`, and `br_on_cast*` test):
    /// bit 0 = `nullable`; bits 1..3 = `0: ref.test`, `1: ref.cast`, `2: ref.cast_desc_eq`,
    /// `3: ref.test_desc_eq` (traps `"null descriptor"` on null `desc`).
    RefCastOp {
        kind: u8,
        src_off: u8,
        dst: u16,
        src: u16,
        desc: u16,
        heap_idx: u16,
    },
    /// `throw tag`: allocates exception from `throw_sites[site_idx]` and unwinds inline.
    Throw {
        site_idx: u32,
        src_off: u8,
    },
    /// `throw_ref`: rethrows `refs[src]` (trapping on null) and unwinds inline.
    ThrowRef {
        src: u16,
        src_off: u8,
    },
    /// Shared-memory / linear-memory atomic operation (`0xfe00..=0xfe03`, `0xfe10..=0xfe4e`):
    /// `op = (opcode - 0xfe00) as u8`, payload in `atomic_args[arg_idx]` (unused for `op == 3` fence).
    AtomicOp {
        op: u8,
        src_off: u8,
        dst: u16,
        arg_idx: u32,
    },
    Return {
        base: u16,
        count: u16,
        ref_base: u16,
        ref_count: u16,
    },
    TrapUnreachable {
        src_off: u8,
    },
    /// Clean bail to the decoded interpreter at block boundary `meta`.
    Bail {
        meta: u32,
    },
}

const _: () = assert!(std::mem::size_of::<RegOp>() == 12);
