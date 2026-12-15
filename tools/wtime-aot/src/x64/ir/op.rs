use super::{
    ByteMaskCombine, CmpBranchKind, CmpOp, FloatBinOp, FloatUnOp, GcFieldLoadKind, GcHeapTarget,
    IntBinOp, LoadKind, SimdLaneKind, SimdSplatKind, StoreKind, TruncOp, Ty, Val, ValRange,
    ValRefKind, VecElemKind, VecReduceKind,
};

#[derive(Clone, Copy, Debug)]
pub enum Op {
    ConstI32(i32),
    ConstI64(i64),
    ConstF32(u32),
    ConstF64(u64),
    ConstV128(u32), // index into IrFunc::v128_consts
    /// Explicit SSA copy inserted by late live-range splitting before register allocation
    /// (coalesces to 0 bytes when `dst` and `src` receive the same physical location).
    Copy(Val),

    I32Eqz(Val),
    I64Eqz(Val),
    I32Clz(Val),
    I32Ctz(Val),
    I32Popcnt(Val),
    I64Clz(Val),
    I64Ctz(Val),
    I64Popcnt(Val),
    I32WrapI64(Val),
    I64ExtendI32S(Val),
    I64ExtendI32U(Val),
    I32Extend8S(Val),
    I32Extend16S(Val),
    I64Extend8S(Val),
    I64Extend16S(Val),
    I64Extend32S(Val),

    I32Bin(IntBinOp, Val, Val),
    I32BinImm(IntBinOp, Val, i32),
    I64Bin(IntBinOp, Val, Val),
    I64BinImm(IntBinOp, Val, i32),
    /// Scaled integer addition `base + (idx << shift) + disp` (`shift ∈ 0..=3`), lowered to a single
    /// 1-cycle `lea` on x64 and `add rd, rn, rm, lsl #shift` (+ optional disp add) on AArch64.
    /// When `!is64`, `base` and `idx` may be `Ty::I32` or `Ty::I64` (low 32 bits used,
    /// zero-extended into 64 bits, folding `I32WrapI64` directly into the address op).
    AddScaled {
        is64: bool,
        base: Val,
        idx: Val,
        shift: u8,
        disp: i32,
    },

    I32Cmp(CmpOp, Val, Val),
    I32CmpImm(CmpOp, Val, i32),
    I64Cmp(CmpOp, Val, Val),
    I64CmpImm(CmpOp, Val, i32),
    F32Cmp(CmpOp, Val, Val),
    F64Cmp(CmpOp, Val, Val),

    F32Un(FloatUnOp, Val),
    F64Un(FloatUnOp, Val),
    F32Bin(FloatBinOp, Val, Val),
    F64Bin(FloatBinOp, Val, Val),

    F32DemoteF64(Val),
    F64PromoteF32(Val),
    F32ConvertI32S(Val),
    F32ConvertI32U(Val),
    F32ConvertI64S(Val),
    F32ConvertI64U(Val),
    F64ConvertI32S(Val),
    F64ConvertI32U(Val),
    F64ConvertI64S(Val),
    F64ConvertI64U(Val),
    I32ReinterpretF32(Val),
    I64ReinterpretF64(Val),
    F32ReinterpretI32(Val),
    F64ReinterpretI64(Val),
    Trunc(TruncOp, Val),

    Select {
        cond: Val,
        a: Val,
        b: Val,
    },
    /// Fused compare + select (`a cmp b ? tv : fv`; `b` unused for `*Imm`).
    CmpSelect {
        kind: CmpBranchKind,
        a: Val,
        b: Val,
        tv: Val,
        fv: Val,
    },

    GlobalGet(u32),
    GlobalSet(u32, Val),
    TableGet {
        table: u32,
        idx: Val,
    },
    TableSet {
        table: u32,
        idx: Val,
        val: Val,
    },

    BoundsCheck {
        addr: Val,
        end_off: u64,
        /// `true` when emitted to guard an atomic bulk-memory op (`MemCopyConst` forwarding)
        /// so standalone guard-page BCE must still execute this check before any stores.
        for_bulk: bool,
    },
    Load {
        kind: LoadKind,
        addr: Val,
        offset: u64,
        checked: bool,
    },
    /// Non-wrapping, already-bounds-checked scaled load (`[mem_base + zero_ext(addr)*scale + offset]`,
    /// `scale ∈ {2, 4, 8}`, Wasm32 only). Emitted late after vectorization/GVN.
    LoadScaled {
        kind: LoadKind,
        addr: Val,
        scale: u8,
        offset: u64,
    },
    Store {
        kind: StoreKind,
        addr: Val,
        val: Val,
        offset: u64,
        checked: bool,
    },
    /// Non-wrapping, already-bounds-checked scaled store (`[mem_base + zero_ext(addr)*scale + offset]`,
    /// `scale ∈ {2, 4, 8}`, Wasm32 only). Emitted late after vectorization/GVN.
    StoreScaled {
        kind: StoreKind,
        addr: Val,
        val: Val,
        scale: u8,
        offset: u64,
    },
    V128LoadLane {
        width: u8,
        addr: Val,
        vec: Val,
        offset: u64,
        lane: u8,
        checked: bool,
    },
    V128StoreLane {
        width: u8,
        addr: Val,
        vec: Val,
        offset: u64,
        lane: u8,
        checked: bool,
    },
    MemSize,
    MemGrow(Val),
    MemCopy {
        dst: Val,
        src: Val,
        len: Val,
    },
    MemFill {
        dst: Val,
        val: Val,
        len: Val,
    },
    /// Multi-memory load targeting memory `mem >= 1` (bounds-checked against `[Ctx + desc_off + 8]`).
    LoadMem {
        mem: u32,
        kind: LoadKind,
        addr: Val,
        offset: u64,
        checked: bool,
    },
    /// Multi-memory store targeting memory `mem >= 1`.
    StoreMem {
        mem: u32,
        kind: StoreKind,
        addr: Val,
        val: Val,
        offset: u64,
    },
    /// Multi-memory SIMD lane load targeting memory `mem >= 1`.
    V128LoadLaneMem {
        mem: u32,
        width: u8,
        addr: Val,
        vec: Val,
        offset: u64,
        lane: u8,
    },
    /// Multi-memory SIMD lane store targeting memory `mem >= 1`.
    V128StoreLaneMem {
        mem: u32,
        width: u8,
        addr: Val,
        vec: Val,
        offset: u64,
        lane: u8,
    },
    /// `memory.size m` for `m >= 1`.
    MemSizeIdx(u32),
    /// Exact byte length of extra memory `m >= 1` (`Ty::I64`), used by host_ro loop-versioning guards.
    MemByteLen(u32),
    /// `memory.grow m` for `m >= 1`.
    MemGrowIdx {
        mem: u32,
        delta: Val,
    },
    /// `memory.copy dst_mem src_mem` when `dst_mem != 0 || src_mem != 0`.
    MemCopyIdx {
        dst_mem: u32,
        src_mem: u32,
        dst: Val,
        src: Val,
        len: Val,
    },
    /// `memory.fill m` for `m >= 1`.
    MemFillIdx {
        mem: u32,
        dst: Val,
        val: Val,
        len: Val,
    },
    /// `memory.init data mem` (`0xfc08`).
    MemInit {
        data: u32,
        mem: u32,
        dst: Val,
        src: Val,
        len: Val,
    },
    /// `data.drop data` (`0xfc09`).
    DataDrop(u32),
    /// `table.init elem table` (`0xfc0c`).
    TableInit {
        elem: u32,
        table: u32,
        dst: Val,
        src: Val,
        len: Val,
    },
    /// `elem.drop elem` (`0xfc0d`).
    ElemDrop(u32),
    /// `table.copy dst_table src_table` (`0xfc0e`).
    TableCopy {
        dst_table: u32,
        src_table: u32,
        dst: Val,
        src: Val,
        len: Val,
    },
    /// `table.grow table` (`0xfc0f`): `(init_val: i64, delta: i32) -> i32`.
    TableGrow {
        table: u32,
        init: Val,
        delta: Val,
    },
    /// `table.size table` (`0xfc10`) -> `i32`.
    TableSize(u32),
    /// `table.fill table` (`0xfc11`): `(dst: i32, val: i64, len: i32)`.
    TableFill {
        table: u32,
        dst: Val,
        val: Val,
        len: Val,
    },
    /// Inline small constant-length bulk copy (`len <= 64`, zero GP clobbers).
    MemCopyConst {
        dst: Val,
        src: Val,
        len: u32,
        dst_checked: bool,
        src_checked: bool,
    },
    /// Inline small constant-length bulk fill (`len <= 64`, zero GP clobbers).
    MemFillConst {
        dst: Val,
        val: Val,
        len: u32,
        checked: bool,
    },
    /// Bounds-checked-by-caller unsigned byte-sum reduction over `mem[base + offset .. + count]`
    /// (`count` is a multiple of 16; returns `i32` sum mod `2^32`, lowered to AVX2/SSE2/NEON).
    MemByteSum {
        base: Val,
        count: Val,
        offset: u64,
    },
    /// Bounds-checked-by-caller, non-overlapping 3-tap unsigned byte blur + constant unsigned
    /// division over `k in 0..count` (`count` is a multiple of 16):
    /// `mem[base + dst_off + k] = ((u32(mem[base + src_off + k]) + u32(mem[base + src_off + k + 1]) + u32(mem[base + src_off + k + 2])) /u divisor) as u8`.
    /// Lowered to 16B/iter AVX2 `vpmovzxbw`/`vpaddw`/`vpmulhuw`/`vpackuswb` (or 8B/iter SSE2).
    MemByteBlur3Div {
        base: Val,
        count: Val,
        src_off: u64,
        dst_off: u64,
        divisor: u16,
    },
    /// Bounds-checked-by-caller 4×`f64` (256-bit) strictly bit-exact IEEE-754 elementwise map
    /// (`mem[dst + dst_off .. +32] = op(mem[lhs + lhs_off .. +32], rhs_mem_or_splat)`).
    /// Lowered to 256-bit AVX2 `vmovupd`/`v{add,sub,mul,div}pd` (`ymm`) + `vzeroupper` when
    /// `isa.has_avx2`, or 2×128-bit SSE2 / NEON otherwise (zero FMA contraction).
    F64x4BinMem {
        op: FloatBinOp,
        dst: Val,
        dst_off: u64,
        lhs: Val,
        lhs_off: u64,
        rhs: Val,
        rhs_off: u64,
        rhs_is_splat: bool,
    },
    /// Bounds-checked-by-caller contiguous 2× (`32 B`, `YMM`) or 4× (`64 B`, `ZMM` / 2×`YMM`)
    /// widened `v128` elementwise load→compute→store chain described by `IrFunc::wide_chains[desc_idx]`.
    /// `args` holds `[dst_addr, load_addr_0..n_loads, bcast_v128_0..n_bcasts]`.
    /// When `desc.need_overlap_check` is set, lowering checks partial overlap against `dst` and
    /// falls back to exact original lane order (`16 B` chunks) on overlap.
    SlpWideChain {
        desc_idx: u32,
        args: ValRange,
    },
    /// Widened 32-byte (`2 × 16 B`) byte equality bitmask producing `i32`:
    /// - `combine == ByteMaskCombine::None`:
    ///   `bitmask(eq(mem_a[addr_a + off_a..+16], vec_a)) | (bitmask(eq(mem_a[addr_a + off_a + 16..+32], vec_a)) << 16)`
    /// - `combine != ByteMaskCombine::None`:
    ///   same with `combine(eq(stream_a, vec_a), eq(stream_b, vec_b))` per 16B half.
    ///
    /// Lowered to 256-bit AVX2 (`vinserti128` + `vpcmpeqb ymm, [mem]` + `vpmovmskb r32, ymm`)
    /// when `isa.has_avx2`, or exact 2×128-bit SSE2 / NEON otherwise.
    Avx2ByteMask32 {
        combine: ByteMaskCombine,
        mem_a: u32,
        addr_a: Val,
        off_a: u32,
        checked_a: bool,
        vec_a: Val,
        mem_b: u32,
        addr_b: Val,
        off_b: u32,
        checked_b: bool,
        vec_b: Val,
    },
    /// Bounds-checked-by-caller, non-overlapping (or exact-same-base) `f64` AXPY loop over
    /// `k in 0..count` (`count: I32` elements):
    /// `mem[dst + k*8] = mem[dst + k*8] (+/-) (mem[src + k*8] * scale)` (strictly bit-exact
    /// IEEE-754 `mul` followed by `add`/`sub`, zero FMA contraction).
    /// Lowered to 2×-unrolled 256-bit AVX2 (8× `f64`/iter) on `x64-v3`, 128-bit SSE2 on `x64-v2`,
    /// or 128-bit NEON on `aarch64`, with scalar tails.
    F64AxpyLoop {
        dst: Val,
        src: Val,
        count: Val,
        scale: Val,
        is_sub: bool,
    },
    /// Guarded contiguous elementwise vector loop over linear memory 0 (`memory32`):
    /// `for k in 0..count { dst[k] = src_a[k] <op> (rhs_is_scalar ? src_b : src_b[k]) }`.
    /// Preheader guarantees in-bounds, no `u32` wrap, and no partial overlap with `dst`.
    VecElemLoop {
        kind: VecElemKind,
        dst: Val,
        src_a: Val,
        src_b: Val,
        count: Val,
        rhs_is_scalar: bool,
    },
    /// Guarded contiguous associative integer reduction loop over linear memory 0 (`memory32`):
    /// returns `sum/xor` over `0..count` (`I32Dot` returns `sum(src_a[k] * src_b[k])`).
    VecReduceLoop {
        kind: VecReduceKind,
        src_a: Val,
        src_b: Val,
        count: Val,
    },

    V128Splat {
        kind: SimdSplatKind,
        val: Val,
    },
    V128ExtractLane {
        kind: SimdLaneKind,
        v: Val,
        lane: u8,
    },
    V128ReplaceLane {
        kind: SimdLaneKind,
        v: Val,
        x: Val,
        lane: u8,
    },
    V128Shuffle {
        a: Val,
        b: Val,
        lanes_idx: u32, // index into IrFunc::v128_consts
    },
    V128Un {
        op: u16, // Wasm 0xfdXX opcode
        a: Val,
    },
    V128Bin {
        op: u16, // Wasm 0xfdXX opcode
        a: Val,
        b: Val,
    },
    V128Ternary {
        op: u16, // Wasm 0xfd52 (bitselect)
        a: Val,
        b: Val,
        c: Val,
    },
    V128ToI32 {
        op: u16, // any_true, all_true, bitmask
        a: Val,
    },
    V128Shift {
        op: u16, // shl, shr_s, shr_u
        v: Val,
        shift: Val,
    },

    Call {
        func: u32,
        args: ValRange,
        rets: ValRange,
    },
    CallIndirect {
        ci_id: u32,
        idx: Val,
        args: ValRange,
        rets: ValRange,
    },

    /// Allocates an exception record in the demand-paged exception slab (`I64` handle).
    ExnAlloc {
        tag: u32,
        args: ValRange,
    },
    /// Stores the active exception handle (`[Ctx + exn_state_off + 0] = handle`).
    ExnSetActive(Val),
    /// Loads the active exception handle (`I64`) from `[Ctx + exn_state_off + 0]`.
    ExnGetActive,
    /// Clears `[Ctx + exn_state_off + 0] = 0`.
    ExnClearActive,
    /// Loads the `u32` tag index (`I32`) of exception handle `h`.
    ExnGetTag(Val),
    /// Loads the Store-global `u32` tag ID (`I32`) for local exception tag `tag` (`StoreCdylib` only).
    TagId(u32),
    /// Loads the Store-wide `*const StoreFuncRef` (`I64`) for local function index `func` (`StoreCdylib` only).
    FuncRef(u32),
    /// Loads payload field `field` (`ty`) of exception handle `h` for `tag`.
    ExnGetPayload {
        handle: Val,
        tag: u32,
        field: u32,
        ty: Ty,
    },

    /// `--pgo-gen` only: increments defined function `func_def_idx`'s entry counter in the `WTPGO1` buffer.
    PgoFuncEnter(u32),
    /// `--pgo-gen` only: records the resolved target of indirect-call site `site` in the `WTPGO1` Boyer–Moore table.
    PgoRecordCi {
        site: u32,
        ci_id: u32,
        idx: Val,
    },
    /// `--pgo-use` speculative devirtualization guard: evaluates to `I32` `1` iff `(ci_id, idx)`
    /// resolves non-trapping to `expected_func` (with matching signature), else `0`.
    CiCheckTarget {
        ci_id: u32,
        idx: Val,
        expected_func: u32,
    },

    /// Outer-vectorized pure nested `f32` loop with early-exit lane masking and wrapping `i32` sum
    /// reduction (`args` = `[start_px: I32, end_px: I32, f32_arg_0..]` for
    /// `IrFunc::outer_simd_loops[desc_idx]`).
    SimdOuterLoop {
        desc_idx: u32,
        args: ValRange,
    },

    // ---- Wasm GC (`0xd3`, `0xfb00..=0xfb1e`) ----
    /// Null reference in the `any` hierarchy (`0u64`, `ValRefKind::GcRef`).
    GcNull,
    /// Null reference in the `extern` hierarchy (`0u64`, `ValRefKind::ExternRef`).
    ExternNull,
    /// Folded constant `ref.i31` (`((x as u32) << 1) | 1`, `ValRefKind::GcRef`).
    GcConstI31(u32),
    /// Folded constant `extern.convert_any(ref.i31)` (`ValRefKind::ExternRef`).
    ExternConstI31(u32),
    /// `ref.eq` (`0xd3`): 64-bit bitwise reference equality -> `I32`.
    RefEq(Val, Val),
    /// `ref.i31` (`0xfb1c`): `I32 -> GcRef` (`((x as u32) << 1) | 1`).
    RefI31(Val),
    /// `i31.get_s` (`0xfb1d`): `GcRef -> I32` (traps `TRAP_INDIRECT_CALL` on null).
    I31GetS(Val),
    /// `i31.get_u` (`0xfb1e`): `GcRef -> I32` (traps `TRAP_INDIRECT_CALL` on null).
    I31GetU(Val),
    /// `any.convert_extern` (`0xfb1a`): `ExternRef -> GcRef` (GC safepoint: may allocate `InternalExternBox`).
    AnyConvertExtern(Val),
    /// `extern.convert_any` (`0xfb1b`): `GcRef -> ExternRef`.
    ExternConvertAny(Val),
    /// `struct.new` (`0xfb00`, GC safepoint).
    StructNew {
        ty: u32,
        fields: ValRange,
    },
    /// `struct.new_default` (`0xfb01`, GC safepoint).
    StructNewDefault(u32),
    /// `struct.new_desc` (`0xfb20`, GC safepoint; traps `TRAP_INDIRECT_CALL` if `desc == 0`).
    StructNewDesc {
        ty: u32,
        desc: Val,
        fields: ValRange,
    },
    /// `struct.new_default_desc` (`0xfb21`, GC safepoint; traps `TRAP_INDIRECT_CALL` if `desc == 0`).
    StructNewDefaultDesc {
        ty: u32,
        desc: Val,
    },
    /// `ref.get_desc` (`0xfb22`): traps on null `obj`, loads non-null descriptor ref at `[obj + 8]`.
    RefGetDesc {
        ty: u32,
        obj: Val,
    },
    /// `struct.get` / `struct.get_s` / `struct.get_u` (`0xfb02..=0xfb04`).
    StructGet {
        ty: u32,
        field: u32,
        kind: GcFieldLoadKind,
        obj: Val,
    },
    /// `struct.set` (`0xfb05`).
    StructSet {
        ty: u32,
        field: u32,
        obj: Val,
        val: Val,
    },
    /// `array.new` (`0xfb06`, GC safepoint).
    ArrayNew {
        ty: u32,
        init: Val,
        len: Val,
    },
    /// `array.new_default` (`0xfb07`, GC safepoint).
    ArrayNewDefault {
        ty: u32,
        len: Val,
    },
    /// `array.new_fixed` (`0xfb08`, GC safepoint).
    ArrayNewFixed {
        ty: u32,
        elems: ValRange,
    },
    /// `array.new_data` (`0xfb09`, GC safepoint).
    ArrayNewData {
        ty: u32,
        data: u32,
        src: Val,
        len: Val,
    },
    /// `array.new_elem` (`0xfb0a`, GC safepoint).
    ArrayNewElem {
        ty: u32,
        elem: u32,
        src: Val,
        len: Val,
    },
    /// `array.get` / `array.get_s` / `array.get_u` (`0xfb0b..=0xfb0d`).
    ArrayGet {
        ty: u32,
        kind: GcFieldLoadKind,
        arr: Val,
        idx: Val,
        checked: bool,
    },
    /// `array.set` (`0xfb0e`).
    ArraySet {
        ty: u32,
        arr: Val,
        idx: Val,
        val: Val,
        checked: bool,
    },
    /// `array.len` (`0xfb0f`).
    ArrayLen(Val),
    /// `array.fill` (`0xfb10`).
    ArrayFill {
        ty: u32,
        arr: Val,
        dst: Val,
        val: Val,
        len: Val,
    },
    /// `array.copy` (`0xfb11`).
    ArrayCopy {
        dst_ty: u32,
        src_ty: u32,
        dst: Val,
        dst_off: Val,
        src: Val,
        src_off: Val,
        len: Val,
    },
    /// `array.init_data` (`0xfb12`).
    ArrayInitData {
        ty: u32,
        data: u32,
        arr: Val,
        dst: Val,
        src: Val,
        len: Val,
    },
    /// `array.init_elem` (`0xfb13`).
    ArrayInitElem {
        ty: u32,
        elem: u32,
        arr: Val,
        dst: Val,
        src: Val,
        len: Val,
    },
    /// `ref.test` / `ref.test null` (`0xfb14` / `0xfb15`) -> `I32` (`0` or `1`).
    RefTest {
        val: Val,
        nullable: bool,
        heap: GcHeapTarget,
    },
    /// `ref.cast` / `ref.cast null` (`0xfb16` / `0xfb17`) -> `I64` (traps `TRAP_INDIRECT_CALL` on failure).
    RefCast {
        val: Val,
        nullable: bool,
        heap: GcHeapTarget,
    },
    /// Descriptor-equality test for `br_on_cast_desc_eq` / `br_on_cast_desc_eq_fail` (`0xfb25` / `0xfb26`) -> `I32`.
    /// Traps `TRAP_INDIRECT_CALL` unconditionally if `desc == 0` (even when `val == 0`).
    RefTestDescEq {
        val: Val,
        desc: Val,
        nullable: bool,
        heap: GcHeapTarget,
    },
    /// `ref.cast_desc_eq` / `ref.cast_desc_eq null` (`0xfb23` / `0xfb24`) -> `I64`.
    /// Traps `TRAP_INDIRECT_CALL` if `desc == 0` or if `val` does not match `(nullable, heap, desc)`.
    RefCastDescEq {
        val: Val,
        desc: Val,
        nullable: bool,
        heap: GcHeapTarget,
    },

    // ---- Wasm Threads / Atomics (`0xfe00..=0xfe4e`) ----
    /// `atomic.fence` (`0xfe03`).
    AtomicFence,
    /// `i32/i64.atomic.load*` (`0xfe10..=0xfe16`).
    AtomicLoad {
        mem: u32,
        width: AtomicWidth,
        res_ty: Ty,
        addr: Val,
        offset: u64,
    },
    /// `i32/i64.atomic.store*` (`0xfe17..=0xfe1d`).
    AtomicStore {
        mem: u32,
        width: AtomicWidth,
        addr: Val,
        val: Val,
        offset: u64,
    },
    /// `i32/i64.atomic.rmw*.{add,sub,and,or,xor,xchg}` (`0xfe1e..=0xfe47`).
    AtomicRmw {
        mem: u32,
        op: AtomicRmwOp,
        width: AtomicWidth,
        res_ty: Ty,
        addr: Val,
        val: Val,
        offset: u64,
    },
    /// `i32/i64.atomic.rmw*.cmpxchg` (`0xfe48..=0xfe4e`).
    AtomicCmpxchg {
        mem: u32,
        width: AtomicWidth,
        res_ty: Ty,
        addr: Val,
        expected: Val,
        replacement: Val,
        offset: u64,
    },
    /// `memory.atomic.wait32` / `memory.atomic.wait64` (`0xfe01` / `0xfe02`).
    AtomicWait {
        mem: u32,
        is_64: bool,
        addr: Val,
        expected: Val,
        timeout: Val,
        offset: u64,
    },
    /// `memory.atomic.notify` (`0xfe00`).
    AtomicNotify {
        mem: u32,
        addr: Val,
        count: Val,
        offset: u64,
    },

    // ---- Wasm stack-switching (`0xe0..=0xe6`, StoreCdylib only) ----
    /// `cont.new $cont_ty` (`0xe0`): allocates a suspended continuation handle (`I64`) from `func_ref`.
    ContNew {
        cont_ty: u32,
        func_ref: Val,
    },
    /// `cont.bind $src_ty $dst_ty` (`0xe1`): binds prefix `args` onto `cont`, returning a new handle (`I64`).
    ContBind {
        src_ty: u32,
        dst_ty: u32,
        cont: Val,
        args: ValRange,
    },
    /// `suspend $tag` (`0xe2`): suspends the active fiber with `tag` and `args`, writing `out_words`
    /// resume payload words into the frame continuation buffer (`word_off >= 1`). When `has_catch`
    /// is true, returns `I32` (`0` = resumed normally, `1` = uncaught exception caught by `try_table`).
    ContSuspend {
        tag: u32,
        args: ValRange,
        out_words: u16,
        has_catch: bool,
    },
    /// `switch $cont_ty $tag` (`0xe6`): switches to `cont` under `tag` with `args`, writing `out_words`
    /// peer payload words into the frame continuation buffer (`word_off >= 1`). When `has_catch`
    /// is true, returns `I32` (`0` = resumed normally, `1` = uncaught exception caught by `try_table`).
    ContSwitch {
        cont_ty: u32,
        tag: u32,
        cont: Val,
        args: ValRange,
        out_words: u16,
        has_catch: bool,
    },
    /// `resume` / `resume_throw` / `resume_throw_ref` (`0xe3..=0xe5`): resumes `cont` with `args`
    /// and handlers `IrFunc::cont_handlers[handlers_start..handlers_start+handlers_len]`.
    /// Returns `I32` status (`0` = normal completion, `1..=handlers_len` = `on $tag $label` match,
    /// `handlers_len + 1` = caught exception when `has_catch == true`). Outputs sit in the frame
    /// continuation buffer (`word_off >= 1`) and are read by immediately following `Op::ContReadResult`.
    ContResume {
        kind: ContResumeKind,
        cont_ty: u32,
        cont: Val,
        args: ValRange,
        handlers_start: u32,
        handlers_len: u16,
        max_out_words: u16,
        has_catch: bool,
    },
    /// Reads one typed result value (`ty`, `ref_kind`) at `word_off` (`>= 1`) from the fixed frame
    /// continuation transfer buffer immediately after `ContSuspend`/`ContSwitch`/`ContResume`.
    ContReadResult {
        word_off: u32,
        ty: Ty,
        ref_kind: ValRefKind,
    },

    Trap(u8),
}

/// Dispatch variant for `Op::ContResume` (`0xe3..=0xe5`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ContResumeKind {
    /// `resume` (`0xe3`): passes continuation function parameters.
    Resume,
    /// `resume_throw` (`0xe4`): throws local exception tag `exn_tag` inside the resumed continuation.
    ResumeThrow { exn_tag: u32 },
    /// `resume_throw_ref` (`0xe5`): throws an existing `exnref` value inside the resumed continuation.
    ResumeThrowRef,
}

/// Access width in bytes for Wasm Threads atomic memory operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtomicWidth {
    B1,
    B2,
    B4,
    B8,
}

impl AtomicWidth {
    #[inline]
    pub const fn bytes(self) -> u32 {
        match self {
            Self::B1 => 1,
            Self::B2 => 2,
            Self::B4 => 4,
            Self::B8 => 8,
        }
    }
}

/// Read-modify-write operation for Wasm Threads `atomic.rmw.*`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtomicRmwOp {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Xchg,
}

impl Op {
    /// Returns `true` iff this instruction allocates on the GC heap (can directly invoke Cheney GC).
    #[inline]
    pub const fn is_gc_alloc(&self) -> bool {
        matches!(
            *self,
            Op::AnyConvertExtern(_)
                | Op::StructNew { .. }
                | Op::StructNewDefault(_)
                | Op::StructNewDesc { .. }
                | Op::StructNewDefaultDesc { .. }
                | Op::ArrayNew { .. }
                | Op::ArrayNewDefault { .. }
                | Op::ArrayNewFixed { .. }
                | Op::ArrayNewData { .. }
                | Op::ArrayNewElem { .. }
        )
    }

    /// Returns `true` iff this instruction invokes `HELPER_STORE_CONT_OP`.
    #[inline]
    pub const fn is_cont_call(&self) -> bool {
        matches!(
            *self,
            Op::ContNew { .. }
                | Op::ContBind { .. }
                | Op::ContSuspend { .. }
                | Op::ContSwitch { .. }
                | Op::ContResume { .. }
        )
    }

    /// Returns `true` iff this instruction is any stack-switching continuation IR op.
    #[inline]
    pub const fn is_cont_op(&self) -> bool {
        self.is_cont_call() || matches!(*self, Op::ContReadResult { .. })
    }

    /// Returns `true` iff Cheney GC can execute during this instruction (calls, continuation ops, or GC allocations).
    #[inline]
    pub const fn is_gc_safepoint(&self) -> bool {
        matches!(*self, Op::Call { .. } | Op::CallIndirect { .. })
            || self.is_gc_alloc()
            || self.is_cont_call()
    }

    /// Returns `true` iff this instruction is any Wasm GC opcode (`0xd3`, `0xfb00..=0xfb1e`, or GC null/i31 const).
    #[inline]
    pub const fn is_gc_op(&self) -> bool {
        matches!(
            *self,
            Op::GcNull
                | Op::ExternNull
                | Op::GcConstI31(_)
                | Op::ExternConstI31(_)
                | Op::RefEq(_, _)
                | Op::RefI31(_)
                | Op::I31GetS(_)
                | Op::I31GetU(_)
                | Op::AnyConvertExtern(_)
                | Op::ExternConvertAny(_)
                | Op::StructNew { .. }
                | Op::StructNewDefault(_)
                | Op::StructNewDesc { .. }
                | Op::StructNewDefaultDesc { .. }
                | Op::RefGetDesc { .. }
                | Op::StructGet { .. }
                | Op::StructSet { .. }
                | Op::ArrayNew { .. }
                | Op::ArrayNewDefault { .. }
                | Op::ArrayNewFixed { .. }
                | Op::ArrayNewData { .. }
                | Op::ArrayNewElem { .. }
                | Op::ArrayGet { .. }
                | Op::ArraySet { .. }
                | Op::ArrayLen(_)
                | Op::ArrayFill { .. }
                | Op::ArrayCopy { .. }
                | Op::ArrayInitData { .. }
                | Op::ArrayInitElem { .. }
                | Op::RefTest { .. }
                | Op::RefCast { .. }
                | Op::RefTestDescEq { .. }
                | Op::RefCastDescEq { .. }
        )
    }

    pub fn has_side_effect(&self) -> bool {
        match *self {
            Op::I32Bin(op, _, _) | Op::I64Bin(op, _, _) => {
                matches!(
                    op,
                    IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU
                )
            }
            Op::I32BinImm(op, _, imm) | Op::I64BinImm(op, _, imm) => {
                matches!(
                    op,
                    IntBinOp::DivS | IntBinOp::DivU | IntBinOp::RemS | IntBinOp::RemU
                ) && (imm == 0 || (op == IntBinOp::DivS && imm == -1))
            }
            Op::Trunc(t, _) => t.can_trap(),
            Op::GlobalSet(_, _)
            | Op::TableGet { .. }
            | Op::TableSet { .. }
            | Op::BoundsCheck { .. }
            | Op::Load { checked: false, .. }
            | Op::Store { .. }
            | Op::StoreScaled { .. }
            | Op::V128LoadLane { checked: false, .. }
            | Op::V128StoreLane { .. }
            | Op::MemGrow(_)
            | Op::MemCopy { .. }
            | Op::MemFill { .. }
            | Op::LoadMem { checked: false, .. }
            | Op::StoreMem { .. }
            | Op::V128LoadLaneMem { .. }
            | Op::V128StoreLaneMem { .. }
            | Op::MemGrowIdx { .. }
            | Op::MemCopyIdx { .. }
            | Op::MemFillIdx { .. }
            | Op::MemInit { .. }
            | Op::DataDrop(_)
            | Op::TableInit { .. }
            | Op::ElemDrop(_)
            | Op::TableCopy { .. }
            | Op::TableGrow { .. }
            | Op::TableFill { .. }
            | Op::MemCopyConst { .. }
            | Op::MemFillConst { .. }
            | Op::MemByteBlur3Div { .. }
            | Op::F64x4BinMem { .. }
            | Op::SlpWideChain { .. }
            | Op::Avx2ByteMask32 { .. }
            | Op::SimdOuterLoop { .. }
            | Op::F64AxpyLoop { .. }
            | Op::VecElemLoop { .. }
            | Op::VecReduceLoop { .. }
            | Op::Call { .. }
            | Op::CallIndirect { .. }
            | Op::ExnAlloc { .. }
            | Op::ExnSetActive(_)
            | Op::ExnGetActive
            | Op::ExnClearActive
            | Op::ExnGetTag(_)
            | Op::ExnGetPayload { .. }
            | Op::PgoFuncEnter(_)
            | Op::PgoRecordCi { .. }
            | Op::I31GetS(_)
            | Op::I31GetU(_)
            | Op::AnyConvertExtern(_)
            | Op::StructNew { .. }
            | Op::StructNewDefault(_)
            | Op::StructNewDesc { .. }
            | Op::StructNewDefaultDesc { .. }
            | Op::RefGetDesc { .. }
            | Op::StructGet { .. }
            | Op::StructSet { .. }
            | Op::ArrayNew { .. }
            | Op::ArrayNewDefault { .. }
            | Op::ArrayNewFixed { .. }
            | Op::ArrayNewData { .. }
            | Op::ArrayNewElem { .. }
            | Op::ArrayGet { .. }
            | Op::ArraySet { .. }
            | Op::ArrayLen(_)
            | Op::ArrayFill { .. }
            | Op::ArrayCopy { .. }
            | Op::ArrayInitData { .. }
            | Op::ArrayInitElem { .. }
            | Op::RefCast { .. }
            | Op::RefTestDescEq { .. }
            | Op::RefCastDescEq { .. }
            | Op::AtomicFence
            | Op::AtomicLoad { .. }
            | Op::AtomicStore { .. }
            | Op::AtomicRmw { .. }
            | Op::AtomicCmpxchg { .. }
            | Op::AtomicWait { .. }
            | Op::AtomicNotify { .. }
            | Op::ContNew { .. }
            | Op::ContBind { .. }
            | Op::ContSuspend { .. }
            | Op::ContSwitch { .. }
            | Op::ContResume { .. }
            | Op::ContReadResult { .. }
            | Op::Trap(_) => true,
            _ => false,
        }
    }

    pub fn for_each_use(&self, pool: &[Val], mut f: impl FnMut(Val)) {
        match *self {
            Op::ConstI32(_)
            | Op::ConstI64(_)
            | Op::ConstF32(_)
            | Op::ConstF64(_)
            | Op::ConstV128(_)
            | Op::GcNull
            | Op::ExternNull
            | Op::GcConstI31(_)
            | Op::ExternConstI31(_)
            | Op::StructNewDefault(_)
            | Op::GlobalGet(_)
            | Op::MemSize
            | Op::MemSizeIdx(_)
            | Op::MemByteLen(_)
            | Op::DataDrop(_)
            | Op::ElemDrop(_)
            | Op::TableSize(_)
            | Op::ExnGetActive
            | Op::ExnClearActive
            | Op::TagId(_)
            | Op::FuncRef(_)
            | Op::PgoFuncEnter(_)
            | Op::ContReadResult { .. }
            | Op::Trap(_) => {}
            Op::Copy(a)
            | Op::PgoRecordCi { idx: a, .. }
            | Op::CiCheckTarget { idx: a, .. }
            | Op::I32Eqz(a)
            | Op::I64Eqz(a)
            | Op::I32Clz(a)
            | Op::I32Ctz(a)
            | Op::I32Popcnt(a)
            | Op::I64Clz(a)
            | Op::I64Ctz(a)
            | Op::I64Popcnt(a)
            | Op::I32WrapI64(a)
            | Op::I64ExtendI32S(a)
            | Op::I64ExtendI32U(a)
            | Op::I32Extend8S(a)
            | Op::I32Extend16S(a)
            | Op::I64Extend8S(a)
            | Op::I64Extend16S(a)
            | Op::I64Extend32S(a)
            | Op::I32BinImm(_, a, _)
            | Op::I64BinImm(_, a, _)
            | Op::I32CmpImm(_, a, _)
            | Op::I64CmpImm(_, a, _)
            | Op::F32Un(_, a)
            | Op::F64Un(_, a)
            | Op::F32DemoteF64(a)
            | Op::F64PromoteF32(a)
            | Op::F32ConvertI32S(a)
            | Op::F32ConvertI32U(a)
            | Op::F32ConvertI64S(a)
            | Op::F32ConvertI64U(a)
            | Op::F64ConvertI32S(a)
            | Op::F64ConvertI32U(a)
            | Op::F64ConvertI64S(a)
            | Op::F64ConvertI64U(a)
            | Op::I32ReinterpretF32(a)
            | Op::I64ReinterpretF64(a)
            | Op::F32ReinterpretI32(a)
            | Op::F64ReinterpretI64(a)
            | Op::Trunc(_, a)
            | Op::GlobalSet(_, a)
            | Op::TableGet { idx: a, .. }
            | Op::BoundsCheck { addr: a, .. }
            | Op::Load { addr: a, .. }
            | Op::LoadScaled { addr: a, .. }
            | Op::LoadMem { addr: a, .. }
            | Op::MemGrow(a)
            | Op::MemGrowIdx { delta: a, .. }
            | Op::V128Splat { val: a, .. }
            | Op::V128ExtractLane { v: a, .. }
            | Op::V128Un { a, .. }
            | Op::V128ToI32 { a, .. }
            | Op::ExnSetActive(a)
            | Op::ExnGetTag(a)
            | Op::ExnGetPayload { handle: a, .. }
            | Op::RefI31(a)
            | Op::I31GetS(a)
            | Op::I31GetU(a)
            | Op::AnyConvertExtern(a)
            | Op::ExternConvertAny(a)
            | Op::StructNewDefaultDesc { desc: a, .. }
            | Op::RefGetDesc { obj: a, .. }
            | Op::StructGet { obj: a, .. }
            | Op::ArrayNewDefault { len: a, .. }
            | Op::ArrayLen(a)
            | Op::RefTest { val: a, .. }
            | Op::RefCast { val: a, .. }
            | Op::ContNew { func_ref: a, .. } => f(a),
            Op::I32Bin(_, a, b)
            | Op::I64Bin(_, a, b)
            | Op::AddScaled {
                base: a, idx: b, ..
            }
            | Op::I32Cmp(_, a, b)
            | Op::I64Cmp(_, a, b)
            | Op::F32Cmp(_, a, b)
            | Op::F64Cmp(_, a, b)
            | Op::F32Bin(_, a, b)
            | Op::F64Bin(_, a, b)
            | Op::TableSet { idx: a, val: b, .. }
            | Op::TableGrow {
                init: a, delta: b, ..
            }
            | Op::Store {
                addr: a, val: b, ..
            }
            | Op::StoreScaled {
                addr: a, val: b, ..
            }
            | Op::StoreMem {
                addr: a, val: b, ..
            }
            | Op::V128LoadLane {
                addr: a, vec: b, ..
            }
            | Op::V128LoadLaneMem {
                addr: a, vec: b, ..
            }
            | Op::V128StoreLane {
                addr: a, vec: b, ..
            }
            | Op::V128StoreLaneMem {
                addr: a, vec: b, ..
            }
            | Op::V128ReplaceLane { v: a, x: b, .. }
            | Op::V128Shuffle { a, b, .. }
            | Op::V128Bin { a, b, .. }
            | Op::V128Shift { v: a, shift: b, .. }
            | Op::RefEq(a, b)
            | Op::RefTestDescEq {
                val: a, desc: b, ..
            }
            | Op::RefCastDescEq {
                val: a, desc: b, ..
            }
            | Op::StructSet { obj: a, val: b, .. }
            | Op::ArrayNew {
                init: a, len: b, ..
            }
            | Op::ArrayNewData { src: a, len: b, .. }
            | Op::ArrayNewElem { src: a, len: b, .. }
            | Op::ArrayGet { arr: a, idx: b, .. } => {
                f(a);
                f(b);
            }
            Op::ArraySet { arr, idx, val, .. } => {
                f(arr);
                f(idx);
                f(val);
            }
            Op::ArrayFill {
                arr, dst, val, len, ..
            } => {
                f(arr);
                f(dst);
                f(val);
                f(len);
            }
            Op::ArrayInitData {
                arr, dst, src, len, ..
            }
            | Op::ArrayInitElem {
                arr, dst, src, len, ..
            } => {
                f(arr);
                f(dst);
                f(src);
                f(len);
            }
            Op::ArrayCopy {
                dst,
                dst_off,
                src,
                src_off,
                len,
                ..
            } => {
                f(dst);
                f(dst_off);
                f(src);
                f(src_off);
                f(len);
            }
            Op::StructNewDesc {
                desc, fields: args, ..
            } => {
                for &v in &pool[args.start as usize..args.start as usize + args.len as usize] {
                    f(v);
                }
                f(desc);
            }
            Op::StructNew { fields: args, .. } | Op::ArrayNewFixed { elems: args, .. } => {
                for &v in &pool[args.start as usize..args.start as usize + args.len as usize] {
                    f(v);
                }
            }
            Op::V128Ternary { a, b, c, .. } => {
                f(a);
                f(b);
                f(c);
            }
            Op::Select { cond, a, b } => {
                f(cond);
                f(a);
                f(b);
            }
            Op::CmpSelect { kind, a, b, tv, fv } => {
                f(a);
                if !matches!(kind, CmpBranchKind::I32Imm(..) | CmpBranchKind::I64Imm(..)) {
                    f(b);
                }
                f(tv);
                f(fv);
            }
            Op::MemCopy { dst, src, len }
            | Op::MemCopyIdx { dst, src, len, .. }
            | Op::MemInit { dst, src, len, .. }
            | Op::TableInit { dst, src, len, .. }
            | Op::TableCopy { dst, src, len, .. } => {
                f(dst);
                f(src);
                f(len);
            }
            Op::MemFill { dst, val, len }
            | Op::MemFillIdx { dst, val, len, .. }
            | Op::TableFill { dst, val, len, .. } => {
                f(dst);
                f(val);
                f(len);
            }
            Op::MemCopyConst { dst, src, .. } => {
                f(dst);
                f(src);
            }
            Op::MemFillConst { dst, val, .. } => {
                f(dst);
                f(val);
            }
            Op::MemByteSum { base, count, .. } | Op::MemByteBlur3Div { base, count, .. } => {
                f(base);
                f(count);
            }
            Op::F64x4BinMem { dst, lhs, rhs, .. } => {
                f(dst);
                f(lhs);
                f(rhs);
            }
            Op::Avx2ByteMask32 {
                combine,
                addr_a,
                vec_a,
                addr_b,
                vec_b,
                ..
            } => {
                f(addr_a);
                f(vec_a);
                if combine != ByteMaskCombine::None {
                    f(addr_b);
                    f(vec_b);
                }
            }
            Op::SlpWideChain { args, .. } | Op::SimdOuterLoop { args, .. } => {
                for &v in &pool[args.start as usize..args.start as usize + args.len as usize] {
                    f(v);
                }
            }
            Op::F64AxpyLoop {
                dst,
                src,
                count,
                scale,
                ..
            } => {
                f(dst);
                f(src);
                f(count);
                f(scale);
            }
            Op::VecElemLoop {
                dst,
                src_a,
                src_b,
                count,
                ..
            } => {
                f(dst);
                f(src_a);
                f(src_b);
                f(count);
            }
            Op::VecReduceLoop {
                src_a,
                src_b,
                count,
                ..
            } => {
                f(src_a);
                f(src_b);
                f(count);
            }
            Op::Call { args, .. } | Op::ExnAlloc { args, .. } => {
                for &v in &pool[args.start as usize..args.start as usize + args.len as usize] {
                    f(v);
                }
            }
            Op::CallIndirect { idx, args, .. } => {
                for &v in &pool[args.start as usize..args.start as usize + args.len as usize] {
                    f(v);
                }
                f(idx);
            }
            Op::AtomicFence => {}
            Op::AtomicLoad { addr, .. } => f(addr),
            Op::AtomicStore { addr, val, .. } | Op::AtomicRmw { addr, val, .. } => {
                f(addr);
                f(val);
            }
            Op::AtomicCmpxchg {
                addr,
                expected,
                replacement,
                ..
            } => {
                f(addr);
                f(expected);
                f(replacement);
            }
            Op::AtomicWait {
                addr,
                expected,
                timeout,
                ..
            } => {
                f(addr);
                f(expected);
                f(timeout);
            }
            Op::AtomicNotify { addr, count, .. } => {
                f(addr);
                f(count);
            }
            Op::ContBind { cont, args, .. }
            | Op::ContSwitch { cont, args, .. }
            | Op::ContResume { cont, args, .. } => {
                f(cont);
                for &v in &pool[args.start as usize..args.start as usize + args.len as usize] {
                    f(v);
                }
            }
            Op::ContSuspend { args, .. } => {
                for &v in &pool[args.start as usize..args.start as usize + args.len as usize] {
                    f(v);
                }
            }
        }
    }
}
