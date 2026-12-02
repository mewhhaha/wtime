use super::helpers::{ArgSpec, OracleCall, RetMode, assert_oracle_matrix, c};
use super::simd_opcodes::{push_simd_op, push_v128_const};
use super::{build_bulk_memory_and_table_ops_test_wasm, build_table64_and_funcref_test_wasm};
use crate::x64::tests_unit::{
    code_sec, enc_body, enc_str, export_sec, func_sec, leb_i32, leb_i64, leb_u32, section,
    type_sec, wasm_module,
};

// ---- Suite 4: Memory (overlap copy, len==0 OOB & 0-cap NULL, offset > i32::MAX spilled store,
//               load-run trap ordering), externref tables, call_indirect, post-trap state parity ----

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_memory_tables_indirect_and_post_trap_parity() {
    // 2 host imports: idx 0 = ok_cb(i32)->(i32), idx 1 = fail_cb(i32)->(i32) (returns host error!)
    let mut imp_p = vec![2];
    enc_str(&mut imp_p, "env");
    enc_str(&mut imp_p, "ok");
    imp_p.push(0);
    leb_u32(&mut imp_p, 0);
    enc_str(&mut imp_p, "env");
    enc_str(&mut imp_p, "fail");
    imp_p.push(0);
    leb_u32(&mut imp_p, 0);

    // Tables: table 0 = funcref min=6; table 1 = externref min=4 max=4
    let tbl_p = vec![2, 0x70, 0x00, 6, 0x6f, 0x01, 4, 4];
    // Memory: min=1 max=2
    let mem_p = vec![1, 0x01, 1, 2];
    // Globals: g0 = mut i32 (10), g1 = mut i64 (20)
    let mut glob_p = vec![2];
    glob_p.extend_from_slice(&[0x7f, 1, 0x41, 10, 0x0b]);
    glob_p.extend_from_slice(&[0x7e, 1, 0x42, 20, 0x0b]);
    // Active elem on table 0: slot 0 = import 0, slot 1 = f2 (type 0), slot 2 = f3 (type 1, mismatch!), slot 3 = null (hole!)
    let elem_p = vec![
        2, 0x00, 0x41, 0, 0x0b, 3, 0, 2, 3, 0x00, 0x41, 4, 0x0b, 1, 2,
    ];

    // f2 (type 0: (i32)->(i32)): x * 3 + 1
    let b2 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 1, 0x6a];
    // f3 (type 1: (i64)->(i64)): x + 9 (wrong signature for type 0 call_indirect!)
    let b3 = vec![0x20, 0, 0x42, 9, 0x7c];

    // f4 (type 0): call_indirect dispatch test (idx = arg, uses equivalent type 2 == (i32)->(i32))
    let b4 = vec![0x41, 7, 0x20, 0, 0x11, 2, 0];

    // f5 (type 0): memory.copy / memory.fill overlapping forward/backward + len==0 OOB!
    let mut b5 = Vec::new();
    // arg == 0: fill 0..16 with 0x11, write 0..8 bytes 1..8, overlapping backward copy (dst=4, src=0, len=8), then forward copy (dst=2, src=4, len=8)
    // arg == 1: memory.copy(dst=65537, src=0, len=0) -> MUST trap OOB (2)!
    // arg == 2: memory.fill(dst=65537, val=0, len=0) -> MUST trap OOB (2)!
    // arg == 3: memory.copy(dst=65536, src=65536, len=0) -> in-bounds len==0 -> OK (returns 99)!
    b5.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x7f]);
    b5.extend_from_slice(&[0x41, 0, 0x41, 0x11, 0x41, 16, 0xfc, 0x0b, 0x00]);
    for i in 0..8u8 {
        b5.extend_from_slice(&[0x41, i, 0x41, i + 1, 0x3a, 0, 0]);
    }
    b5.extend_from_slice(&[0x41, 4, 0x41, 0, 0x41, 8, 0xfc, 0x0a, 0x00, 0x00]); // backward overlap
    b5.extend_from_slice(&[0x41, 2, 0x41, 4, 0x41, 8, 0xfc, 0x0a, 0x00, 0x00]); // forward overlap
    b5.extend_from_slice(&[0x41, 42]);
    b5.extend_from_slice(&[0x05, 0x20, 0, 0x41, 1, 0x46, 0x04, 0x7f]);
    b5.push(0x41);
    leb_i32(&mut b5, 65537);
    b5.extend_from_slice(&[0x41, 0, 0x41, 0, 0xfc, 0x0a, 0x00, 0x00, 0x41, 0]);
    b5.extend_from_slice(&[0x05, 0x20, 0, 0x41, 2, 0x46, 0x04, 0x7f]);
    b5.push(0x41);
    leb_i32(&mut b5, 65537);
    b5.extend_from_slice(&[0x41, 0, 0x41, 0, 0xfc, 0x0b, 0x00, 0x41, 0]);
    b5.extend_from_slice(&[0x05]);
    b5.push(0x41);
    leb_i32(&mut b5, 65536);
    b5.push(0x41);
    leb_i32(&mut b5, 65536);
    b5.extend_from_slice(&[0x41, 0, 0xfc, 0x0a, 0x00, 0x00, 0x41, 99]);
    b5.extend_from_slice(&[0x0b, 0x0b, 0x0b]);

    // f6 (type 0): externref table.get / table.set / OOB trap 3
    let mut b6 = Vec::new();
    // table.set 1 (arg, ref.null extern); table.get 1 (arg); ref.is_null
    b6.extend_from_slice(&[0x20, 0, 0xd0, 0x6f, 0x26, 1, 0x20, 0, 0x25, 1, 0xd1]);

    // f7 (type 0): post-trap observable state parity!
    // Writes mem[64..68] = 0x11223344, increments g0 by 5, sets g1 = 999, calls import 0 (ok),
    // then based on arg: 0 -> OOB load (trap 2), 1 -> import 1 (trap 19), 2 -> unreachable (trap 1), 3 -> offset > i32::MAX store (trap 2)
    let mut b7 = Vec::new();
    b7.extend_from_slice(&[0x41, 64]);
    b7.push(0x41);
    leb_i32(&mut b7, 0x1122_3344);
    b7.extend_from_slice(&[0x36, 2, 0]);
    b7.extend_from_slice(&[0x23, 0, 0x41, 5, 0x6a, 0x24, 0]);
    b7.push(0x42);
    leb_i64(&mut b7, 999);
    b7.extend_from_slice(&[0x24, 1]);
    b7.extend_from_slice(&[0x20, 0, 0x10, 0, 0x1a]); // call ok_cb(arg); drop
    b7.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x7f]);
    // load-run trap order: load valid [64] then OOB [65536]
    b7.extend_from_slice(&[0x41, 64, 0x28, 2, 0]);
    b7.push(0x41);
    leb_i32(&mut b7, 65536);
    b7.extend_from_slice(&[0x28, 2, 0, 0x6a]);
    b7.extend_from_slice(&[0x05, 0x20, 0, 0x41, 1, 0x46, 0x04, 0x7f]);
    b7.extend_from_slice(&[0x41, 77, 0x10, 1]); // call fail_cb -> TRAP_HOST
    b7.extend_from_slice(&[0x05, 0x20, 0, 0x41, 2, 0x46, 0x04, 0x7f]);
    b7.extend_from_slice(&[0x00]); // unreachable -> TRAP_UNREACHABLE
    b7.extend_from_slice(&[0x05]);
    // offset > i32::MAX (0x8000_0004) store with spilled val -> MUST trap OOB (2)!
    b7.extend_from_slice(&[0x41, 0, 0x41, 9, 0x36, 2]);
    leb_u32(&mut b7, 0x8000_0004);
    b7.extend_from_slice(&[0x41, 0, 0x0b, 0x0b, 0x0b]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7e], &[0x7e]), (&[0x7f], &[0x7f])]),
        section(2, &imp_p),
        func_sec(&[0, 1, 0, 0, 0, 0]), // f2..f7
        section(4, &tbl_p),
        section(5, &mem_p),
        section(6, &glob_p),
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("g0", 3, 0),
            ("g1", 3, 1),
            ("ci", 0, 4),
            ("mops", 0, 5),
            ("etbl", 0, 6),
            ("post_trap", 0, 7),
        ]),
        section(9, &elem_p),
        code_sec(&[
            enc_body(&[], &b2),
            enc_body(&[], &b3),
            enc_body(&[], &b4),
            enc_body(&[], &b5),
            enc_body(&[], &b6),
            enc_body(&[], &b7),
        ]),
    ]);

    let calls = vec![
        c("ci", ArgSpec::I32(0)),  // imported func via call_indirect!
        c("ci", ArgSpec::I32(1)),  // defined func hit
        c("ci", ArgSpec::I32(2)),  // type mismatch -> trap 4
        c("ci", ArgSpec::I32(3)),  // null hole -> trap 4
        c("ci", ArgSpec::I32(4)),  // defined func hit via 2nd elem seg
        c("ci", ArgSpec::I32(6)),  // table OOB -> trap 3
        c("ci", ArgSpec::I32(-1)), // unsigned table OOB -> trap 3
        c("mops", ArgSpec::I32(0)),
        c("mops", ArgSpec::I32(1)), // copy len==0 OOB -> trap 2
        c("mops", ArgSpec::I32(2)), // fill len==0 OOB -> trap 2
        c("mops", ArgSpec::I32(3)), // copy len==0 at mem_len -> OK!
        c("etbl", ArgSpec::I32(0)),
        c("etbl", ArgSpec::I32(3)),
        c("etbl", ArgSpec::I32(4)),      // extern table OOB -> trap 3
        c("post_trap", ArgSpec::I32(0)), // OOB after mutations + callback
        c("post_trap", ArgSpec::I32(1)), // host fail after mutations + ok callback
        c("post_trap", ArgSpec::I32(2)), // unreachable after mutations + ok callback
        c("post_trap", ArgSpec::I32(3)), // offset > i32::MAX OOB
    ];
    assert_oracle_matrix(
        "mem_tbl_ci_trap",
        &wasm,
        &calls,
        &["g0", "g1"],
        &[(0, 16), (64, 8)],
    );
}

// ---- Suite 5: 0-capacity memory (`min=0, max=0`, `R14 == NULL`) len==0 safety ----

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_zero_capacity_memory_null_base_safety() {
    // Active 0-length data segment at offset 0 on 0-capacity memory (`R14 == NULL`) MUST succeed,
    // and memory.copy/fill with len==0 at 0 MUST succeed while offset=1, len=0 MUST trap OOB (2)!
    let mem_p = vec![1, 0x01, 0, 0];
    let data_p = vec![1, 0x00, 0x41, 0x00, 0x0b, 0]; // active 0-len data at off=0
    let mut b0 = Vec::new();
    // arg == 0: copy(0,0,0) + fill(0,9,0) + memory.size -> 0
    // arg == 1: copy(1,0,0) -> trap 2
    // arg == 2: fill(1,0,0) -> trap 2
    // arg == 3: memory.grow(1) -> -1 (0xffff_ffff zero-ext)
    b0.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x7f]);
    b0.extend_from_slice(&[0x41, 0, 0x41, 0, 0x41, 0, 0xfc, 0x0a, 0, 0]);
    b0.extend_from_slice(&[0x41, 0, 0x41, 9, 0x41, 0, 0xfc, 0x0b, 0]);
    b0.extend_from_slice(&[0x3f, 0]);
    b0.extend_from_slice(&[0x05, 0x20, 0, 0x41, 1, 0x46, 0x04, 0x7f]);
    b0.extend_from_slice(&[0x41, 1, 0x41, 0, 0x41, 0, 0xfc, 0x0a, 0, 0, 0x41, 0]);
    b0.extend_from_slice(&[0x05, 0x20, 0, 0x41, 2, 0x46, 0x04, 0x7f]);
    b0.extend_from_slice(&[0x41, 1, 0x41, 0, 0x41, 0, 0xfc, 0x0b, 0, 0x41, 0]);
    b0.extend_from_slice(&[0x05, 0x41, 1, 0x40, 0, 0x0b, 0x0b, 0x0b]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &mem_p),
        export_sec(&[("wtime:memory", 2, 0), ("zcap", 0, 0)]),
        code_sec(&[enc_body(&[], &b0)]),
        section(11, &data_p),
    ]);
    let calls = vec![
        c("zcap", ArgSpec::I32(0)),
        c("zcap", ArgSpec::I32(1)),
        c("zcap", ArgSpec::I32(2)),
        c("zcap", ArgSpec::I32(3)),
    ];
    assert_oracle_matrix("zero_cap_mem", &wasm, &calls, &[], &[]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_stage25_remat_fixed_mem_r13_self_nan_and_dynamic_memcopy_fill() {
    // Fixed 1-page memory (`min=1, max=1`) frees R13 as a 4th callee-saved GP register, and no
    // hot mutable global frees R12 as a 3rd callee-saved GP register.
    // Exercises:
    //  f0: dynamic `memory.copy` + `memory.fill` across ALL fast/medium/large buckets
    //      (`0, 1, 2, 3, 4, 7, 8, 15, 16, 24, 32, 33, 64, 100, 1024, 1025, 1200`), both forward and
    //      overlapping backward (shift 1 and shift 17), plus `memory.grow(0)`/`memory.grow(1)` on fixed memory,
    //      while keeping 10 GP locals live across every helper call (proving R12/R13 preservation!).
    //  f1: `Loc::Remat(0)` + non-zero constants in `CmpSelect` (proving RFLAGS preservation!),
    //      direct immediate `Store` + `GlobalSet` + overflow-return `Remat` values!
    //  f2: self-NaN `f32.eq(x, x)` / `f32.ne(x, x)` in `CmpSelect`, `CmpBranch`, and `F32Cmp`
    //      on +0.0, -0.0, 1.5, +inf, -inf, qNaN, sNaN.
    //  f3: 10-return multi-value helper returning remat constants (0, 0.0f32, 0.0f64, 42, -1) into overflow buffer.

    // f0(len: i32) -> i32:
    //   fills [0..2048] with distinct byte pattern `((i * 37 + 13) & 255)`,
    //   keeps 8 GP locals (l2..l9) initialized from `len` live across:
    //     1) dynamic memory.fill(4096, 0xA5, len)
    //     2) dynamic forward memory.copy(8192, 0, len)
    //     3) dynamic backward-overlap memory.copy(1 + 12288, 12288, len) after seeding [12288..12288+len]
    //     4) dynamic backward-overlap shift-17 memory.copy(17 + 16384, 16384, len)
    //     5) memory.grow(0) (must return 1) and memory.grow(1) (must return -1 on fixed 1-page memory)
    //   hashes affected ranges + all 8 preserved GP locals!
    let mut b0 = Vec::new();
    // Seed [0..2048] with non-repeating pattern using l1 = i
    b0.extend_from_slice(&[0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x41]);
    leb_i32(&mut b0, 2048);
    b0.extend_from_slice(&[
        0x4f, 0x0d, 1, 0x20, 1, 0x20, 1, 0x41, 37, 0x6c, 0x41, 13, 0x6a, 0x41,
    ]);
    leb_i32(&mut b0, 255);
    b0.extend_from_slice(&[
        0x71, 0x3a, 0, 0, // store8 [i]
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Seed l2..l9 (8 GP locals) with distinct values derived from `len` (forces R12 & R13 usage!).
    for k in 0..8u32 {
        b0.extend_from_slice(&[0x20, 0, 0x41]);
        leb_i32(&mut b0, (k as i32 + 1) * 97);
        b0.extend_from_slice(&[0x73, 0x21]); // xor, local.set (2+k)
        leb_u32(&mut b0, 2 + k);
    }
    // 1. Dynamic memory.fill(4096, 0xA5, len)
    b0.push(0x41);
    leb_i32(&mut b0, 4096);
    b0.push(0x41);
    leb_i32(&mut b0, 0xA5);
    b0.extend_from_slice(&[0x20, 0, 0xfc, 0x0b, 0x00]);
    // 2. Dynamic forward memory.copy(8192, 0, len)
    b0.push(0x41);
    leb_i32(&mut b0, 8192);
    b0.extend_from_slice(&[0x41, 0, 0x20, 0, 0xfc, 0x0a, 0x00, 0x00]);
    // 3. Seed [12288..12288+len] from [0..len], then backward overlap shift +1: copy(12289, 12288, len)
    b0.push(0x41);
    leb_i32(&mut b0, 12288);
    b0.extend_from_slice(&[0x41, 0, 0x20, 0, 0xfc, 0x0a, 0x00, 0x00]);
    b0.push(0x41);
    leb_i32(&mut b0, 12289);
    b0.push(0x41);
    leb_i32(&mut b0, 12288);
    b0.extend_from_slice(&[0x20, 0, 0xfc, 0x0a, 0x00, 0x00]);
    // 4. Seed [16384..16384+len] from [0..len], then backward overlap shift +17: copy(16401, 16384, len)
    b0.push(0x41);
    leb_i32(&mut b0, 16384);
    b0.extend_from_slice(&[0x41, 0, 0x20, 0, 0xfc, 0x0a, 0x00, 0x00]);
    b0.push(0x41);
    leb_i32(&mut b0, 16401);
    b0.push(0x41);
    leb_i32(&mut b0, 16384);
    b0.extend_from_slice(&[0x20, 0, 0xfc, 0x0a, 0x00, 0x00]);
    // 4b. Overlapping FORWARD shifts (-1, -17, -32) exercising the `src - dst < 32` guard and `== 32` boundary!
    for (base, shift) in [(20480i32, 1i32), (24576, 17), (28672, 32)] {
        b0.push(0x41);
        leb_i32(&mut b0, base + shift);
        b0.extend_from_slice(&[0x41, 0, 0x20, 0, 0xfc, 0x0a, 0x00, 0x00]);
        b0.push(0x41);
        leb_i32(&mut b0, base);
        b0.push(0x41);
        leb_i32(&mut b0, base + shift);
        b0.extend_from_slice(&[0x20, 0, 0xfc, 0x0a, 0x00, 0x00]);
    }
    // 5. memory.grow(0) + memory.grow(1) + memory.size on fixed 1-page memory
    b0.extend_from_slice(&[
        0x41, 0, 0x40, 0x00, 0x41, 1, 0x40, 0x00, 0x6a, 0x3f, 0x00, 0x6a,
    ]);
    // Fold all 8 live GP locals l2..l9 into accumulator in l10:
    b0.extend_from_slice(&[0x21, 10]);
    for k in 0..8u32 {
        b0.extend_from_slice(&[0x20, 10, 0x41, 31, 0x6c, 0x20]);
        leb_u32(&mut b0, 2 + k);
        b0.extend_from_slice(&[0x73, 0x21, 10]);
    }
    // Hash bytes across all fill/copy target regions (forward, backward-overlap, forward-overlap):
    for base in [4096i32, 8192, 12288, 16384, 20480, 24576, 28672] {
        b0.extend_from_slice(&[0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40]);
        b0.extend_from_slice(&[0x20, 1, 0x20, 0, 0x41, 20, 0x6a, 0x4f, 0x0d, 1]);
        b0.extend_from_slice(&[0x20, 10, 0x41, 31, 0x6c, 0x20, 1, 0x41]);
        leb_i32(&mut b0, base);
        b0.extend_from_slice(&[0x6a, 0x2d, 0, 0, 0x6a, 0x21, 10]);
        b0.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b]);
    }
    b0.extend_from_slice(&[0x20, 10]);

    // f3 (type 2): () -> (10 i32s + 10 f32s) returning rematerialized zeros & constants into overflow buffer!
    let mut b3 = Vec::new();
    for k in 0..10i32 {
        b3.push(0x41);
        leb_i32(&mut b3, if k % 2 == 0 { 0 } else { k * 7 - 3 });
    }
    for k in 0..10u32 {
        b3.push(0x43);
        let bits = if k % 2 == 0 {
            0.0f32.to_bits()
        } else {
            (k as f32 + 0.5).to_bits()
        };
        b3.extend_from_slice(&bits.to_le_bytes());
    }

    // f1(x: i32) -> i32: tests Remat(0) in CmpSelect (RFLAGS preservation!), direct remat Store & GlobalSet, & f3 overflow ret!
    let mut b1 = Vec::new();
    // Direct immediate stores of 0 and non-zero remat constants to [0..32]:
    b1.extend_from_slice(&[0x41, 0, 0x41, 0, 0x36, 2, 0]); // store i32 0
    b1.extend_from_slice(&[0x41, 4, 0x42, 0, 0x37, 3, 0]); // store i64 0
    b1.extend_from_slice(&[0x41, 12, 0x43, 0, 0, 0, 0, 0x38, 2, 0]); // store f32 0.0
    b1.extend_from_slice(&[0x41, 16, 0x44, 0, 0, 0, 0, 0, 0, 0, 0, 0x39, 3, 0]); // store f64 0.0
    b1.extend_from_slice(&[0x41, 0, 0x24, 0]); // global.set 0 = 0
    // CmpSelect with Remat(0) as both tv and fv (must NOT clobber EFLAGS with xor!):
    // a = select(0, 77, x > 5); b = select(99, 0, x < -5)
    b1.extend_from_slice(&[0x41, 0, 0x41]);
    leb_i32(&mut b1, 77);
    b1.extend_from_slice(&[0x20, 0, 0x41, 5, 0x4a, 0x1b]);
    b1.extend_from_slice(&[0x41]);
    leb_i32(&mut b1, 99);
    b1.extend_from_slice(&[0x41, 0, 0x20, 0, 0x41]);
    leb_i32(&mut b1, -5);
    b1.extend_from_slice(&[0x48, 0x1b, 0x6a]); // a + b
    // Call f3() -> 10 i32s + 10 f32s; fold all 20 returned values!
    b1.extend_from_slice(&[0x10, 3]);
    b1.extend(std::iter::repeat_n(0x92u8, 9)); // f32.add
    b1.extend_from_slice(&[0xfc, 0x00]); // i32.trunc_sat_f32_s
    b1.extend(std::iter::repeat_n(0x6au8, 11)); // i32.add (12 i32s -> 1 i32)
    b1.extend_from_slice(&[0x23, 0, 0x6a]); // + global 0

    // f2(x: f32) -> i32: tests self-NaN `f32.eq(x, x)` & `f32.ne(x, x)` in CmpSelect, CmpBranch, and F32Cmp!
    let mut b2 = Vec::new();
    // r1 = select(x, 42.0f32, f32.eq(x, x)) -> i32.trunc_sat_f32_s
    b2.extend_from_slice(&[0x20, 0, 0x43]);
    b2.extend_from_slice(&42.0f32.to_bits().to_le_bytes());
    b2.extend_from_slice(&[0x20, 0, 0x20, 0, 0x5b, 0x1b, 0xfc, 0x00]);
    // r2 = if f32.ne(x, x) { 1000 } else { 2000 }
    b2.extend_from_slice(&[0x20, 0, 0x20, 0, 0x5c, 0x04, 0x7f, 0x41]);
    leb_i32(&mut b2, 1000);
    b2.extend_from_slice(&[0x05, 0x41]);
    leb_i32(&mut b2, 2000);
    b2.extend_from_slice(&[0x0b, 0x6a]);
    // r3 = f32.eq(x, x) * 10 + f32.ne(x, x) * 100
    b2.extend_from_slice(&[0x20, 0, 0x20, 0, 0x5b, 0x41, 10, 0x6c, 0x6a]);
    b2.extend_from_slice(&[0x20, 0, 0x20, 0, 0x5c, 0x41]);
    leb_i32(&mut b2, 100);
    b2.extend_from_slice(&[0x6c, 0x6a]);

    let mut f3_rets = vec![0x7fu8; 10];
    f3_rets.extend([0x7du8; 10]);

    let wasm = wasm_module(&[
        type_sec(&[
            (&[0x7f], &[0x7f]), // 0: (i32)->(i32)
            (&[0x7d], &[0x7f]), // 1: (f32)->(i32)
            (&[], &f3_rets),    // 2: ()->(10 i32, 10 f32)
        ]),
        func_sec(&[0, 0, 1, 2]),
        section(5, &[1, 0x01, 1, 1]), // FIXED 1-page memory (frees R13!)
        // 1 mutable global with only 2 accesses -> below pin threshold -> frees R12!
        section(6, &[1, 0x7f, 1, 0x41, 7, 0x0b]),
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("mem_dyn", 0, 0),
            ("remat_sel", 0, 1),
            ("self_nan", 0, 2),
        ]),
        code_sec(&[
            enc_body(&[(10, 0x7f)], &b0),
            enc_body(&[], &b1),
            enc_body(&[], &b2),
            enc_body(&[], &b3),
        ]),
    ]);

    let mut calls = Vec::new();
    for len in [
        0, 1, 2, 3, 4, 7, 8, 15, 16, 24, 32, 33, 63, 64, 65, 100, 1024, 1025, 1200,
    ] {
        calls.push(c("mem_dyn", ArgSpec::I32(len)));
    }
    for x in [-10, -5, 0, 5, 10] {
        calls.push(c("remat_sel", ArgSpec::I32(x)));
    }
    for bits in [
        0.0f32.to_bits(),
        (-0.0f32).to_bits(),
        1.5f32.to_bits(),
        f32::INFINITY.to_bits(),
        f32::NEG_INFINITY.to_bits(),
        0x7fc0_0000, // qNaN
        0x7f80_0001, // sNaN
    ] {
        calls.push(c("self_nan", ArgSpec::F32(bits)));
    }
    assert_oracle_matrix("stage25_features", &wasm, &calls, &[], &[(0, 32)]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_hill1_memory64() {
    // Active data segment with i64.const offset = 16
    let mut data_sec = vec![1, 0x00, 0x42, 16, 0x0b, 8];
    data_sec.extend_from_slice(&0x0123_4567_89ab_cdefu64.to_le_bytes());

    // f0: (i64) -> (i64): i64.load align=0 offset=0 at addr
    let b0 = vec![0x20, 0, 0x29, 0, 0];
    // f1: (i64) -> (i64): i64.load align=0 offset=0x1_0000_0000 (4 GiB offset -> always OOB on 4-page mem!)
    let mut b1 = vec![0x20, 0, 0x29, 0];
    // LEB128 u64 for 0x1_0000_0000 (4294967296): [0x80, 0x80, 0x80, 0x80, 0x10]
    b1.extend_from_slice(&[0x80, 0x80, 0x80, 0x80, 0x10]);
    // f2: (i64) -> (i64): memory.grow(delta) -> returns old pages or -1i64
    let b2 = vec![0x20, 0, 0x40, 0];
    // f3: (i64) -> (i64): memory.size
    let b3 = vec![0x3f, 0];
    // f4: (i64) -> (i64): memory.fill(dst=addr, val=0x5a, len=32) + memory.copy(dst=addr+16, src=addr, len=32) + i64.load(addr+24)
    let b4 = vec![
        0x20, 0, 0x41, 0x5a, 0x42, 32, 0xfc, 11, 0, // memory.fill
        0x20, 0, 0x42, 16, 0x7c, 0x20, 0, 0x42, 32, 0xfc, 10, 0, 0, // memory.copy
        0x20, 0, 0x29, 0, 24, // i64.load offset=24
    ];
    // f5: (i64) -> (i64): v128.load(addr) -> i64x2.add with v128.const -> v128.store(addr + 32) -> i64.load(addr + 40)
    let mut b5 = vec![0x20, 0, 0x42, 32, 0x7c, 0x20, 0];
    push_simd_op(&mut b5, 0xfd00); // v128.load
    b5.extend_from_slice(&[0, 0]);
    push_v128_const(&mut b5, [1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]);
    push_simd_op(&mut b5, 0xfdce); // i64x2.add
    push_simd_op(&mut b5, 0xfd0b); // v128.store
    b5.extend_from_slice(&[0, 0]);
    b5.extend_from_slice(&[0x20, 0, 0x29, 0, 40]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7e], &[0x7e])]),
        func_sec(&[0, 0, 0, 0, 0, 0]),
        // memory64 with min=1, max=3 (flags = 0x05)
        section(5, &[1, 0x05, 1, 3]),
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("load64", 0, 0),
            ("load_hi_off", 0, 1),
            ("grow64", 0, 2),
            ("size64", 0, 3),
            ("copyfill64", 0, 4),
            ("simd64", 0, 5),
        ]),
        code_sec(&[
            enc_body(&[], &b0),
            enc_body(&[], &b1),
            enc_body(&[], &b2),
            enc_body(&[], &b3),
            enc_body(&[], &b4),
            enc_body(&[], &b5),
        ]),
        section(11, &data_sec),
    ]);

    let calls = vec![
        c("size64", ArgSpec::I64(0)),
        c("load64", ArgSpec::I64(16)),
        c("load64", ArgSpec::I64(65_528)), // exact in-bounds end
        c("load64", ArgSpec::I64(65_529)), // OOB trap
        c("load64", ArgSpec::I64(-1)),     // u64::MAX + 8 overflow OOB trap!
        c("load_hi_off", ArgSpec::I64(0)), // offset 2^32 OOB trap!
        c("simd64", ArgSpec::I64(16)),
        c("copyfill64", ArgSpec::I64(128)),
        c("copyfill64", ArgSpec::I64(-4)), // u64 overflow in memory.fill -> trap!
        c("grow64", ArgSpec::I64(2)),      // 1 -> 3 (ok, returns 1)
        c("size64", ArgSpec::I64(0)),      // 3
        c("load64", ArgSpec::I64(131_072)), // now in bounds on page 2!
        c("grow64", ArgSpec::I64(1)),      // exceeds max=3 -> returns -1i64!
        c("grow64", ArgSpec::I64(1 << 40)), // huge delta -> returns -1i64!
    ];
    assert_oracle_matrix("hill1_memory64", &wasm, &calls, &[], &[(0, 256)]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_bulk_memory_and_table_ops() {
    let c = |export: &str, arg: ArgSpec| OracleCall {
        export: export.into(),
        arg,
        ret_mode: RetMode::Exact,
    };
    let wasm = build_bulk_memory_and_table_ops_test_wasm();
    let calls: Vec<OracleCall> = (0..=10).map(|k| c("dispatch", ArgSpec::I32(k))).collect();
    assert_oracle_matrix("bulk_mem_table_ops", &wasm, &calls, &[], &[(0, 32)]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_wasm3_table64_and_function_references() {
    let c = |export: &str, arg: ArgSpec| OracleCall {
        export: export.into(),
        arg,
        ret_mode: RetMode::Exact,
    };
    let wasm = build_table64_and_funcref_test_wasm();
    let calls: Vec<OracleCall> = (0..=16).map(|k| c("dispatch", ArgSpec::I32(k))).collect();
    assert_oracle_matrix("wasm3_table64_funcref", &wasm, &calls, &[], &[]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_x64_extra_memory_store_spilled_and_const_hardening() {
    // Regression for `Op::StoreMem` + `emit_store_to_mem`: when storing a spilled integer
    // or non-inline rematerialized constant (`i32.store16`, large `i64.store`) into an extra
    // memory (`mem >= 1`), `SCRATCH_GP1` holds an absolute host pointer and must be preserved
    // as `[SCRATCH_GP2]` rather than `[R14 + SCRATCH_GP2]`.
    fn push_sleb_i32(out: &mut Vec<u8>, mut v: i32) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if (v == 0 && (byte & 0x40) == 0) || (v == -1 && (byte & 0x40) != 0) {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }
    fn push_sleb_i64(out: &mut Vec<u8>, mut v: i64) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if (v == 0 && (byte & 0x40) == 0) || (v == -1 && (byte & 0x40) != 0) {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }

    // Export 0 (`const_stores(arg: i32) -> i32`):
    // Stores rematerialized constants (`i32.store16` and large 64-bit `i64.store`) into memory 1
    // (32-bit extra memory) and memory 2 (64-bit extra memory), then reads them back.
    let mut f0 = Vec::new();
    // mem1[0] = (i16)0x5a3c via i32.store16 (align=0x41 -> memidx=1, offset=0)
    f0.extend_from_slice(&[0x41, 0, 0x41]);
    push_sleb_i32(&mut f0, 0x5a3c);
    f0.extend_from_slice(&[0x3b, 0x41, 1, 0]);
    // mem1[8] = 0x1122_3344_5566_7788 via i64.store (align=0x43 -> memidx=1, offset=8)
    f0.extend_from_slice(&[0x41, 0, 0x42]);
    push_sleb_i64(&mut f0, 0x1122_3344_5566_7788);
    f0.extend_from_slice(&[0x37, 0x43, 1, 8]);
    // mem2[16] = 0x0fed_cba9_8765_4321 via i64.store (memory64 memidx=2, offset=16)
    f0.extend_from_slice(&[0x42, 0, 0x42]);
    push_sleb_i64(&mut f0, 0x0fed_cba9_8765_4321);
    f0.extend_from_slice(&[0x37, 0x43, 2, 16]);
    // Return (i32.load16_u mem1[0]) + wrap(i64.load mem1[8] ^ i64.load mem2[16]) + arg
    f0.extend_from_slice(&[
        0x41, 0, 0x2f, 0x41, 1, 0, // i32.load16_u mem=1 off=0
        0x41, 0, 0x29, 0x43, 1, 8, // i64.load mem=1 off=8
        0x42, 0, 0x29, 0x43, 2, 16,   // i64.load mem=2 off=16
        0x85, // i64.xor
        0xa7, // i32.wrap_i64
        0x6a, // i32.add
        0x20, 0, 0x6a, // + arg
    ]);

    // Export 1 (`spilled_stores(arg: i32) -> i32`):
    // Keeps 20 live GP locals (`local 1..=20`) across the function so several are spilled,
    // then stores every local into memory 1 (`i32.store`, `i32.store16`, `i32.store8`) and
    // sums both the stored values from memory 1 and all live locals.
    let mut f1 = Vec::new();
    for i in 1u8..=20 {
        f1.extend_from_slice(&[0x20, 0, 0x41]);
        push_sleb_i32(&mut f1, i32::from(i) * 131 + 7);
        f1.extend_from_slice(&[0x6a, 0x21, i]);
    }
    for i in 1u8..=20 {
        // mem1[i*8] = local i (i32.store mem=1)
        f1.push(0x41);
        push_sleb_i32(&mut f1, i32::from(i) * 8);
        f1.extend_from_slice(&[0x20, i, 0x36, 0x42, 1, 0]);
        // mem1[256 + i*4] = local i (i32.store16 mem=1)
        f1.push(0x41);
        push_sleb_i32(&mut f1, 256 + i32::from(i) * 4);
        f1.extend_from_slice(&[0x20, i, 0x3b, 0x41, 1, 0]);
        // mem1[512 + i] = local i (i32.store8 mem=1)
        f1.push(0x41);
        push_sleb_i32(&mut f1, 512 + i32::from(i));
        f1.extend_from_slice(&[0x20, i, 0x3a, 0x40, 1, 0]);
    }
    f1.extend_from_slice(&[0x41, 0]); // acc = 0
    for i in 1u8..=20 {
        f1.push(0x41);
        push_sleb_i32(&mut f1, i32::from(i) * 8);
        f1.extend_from_slice(&[0x28, 0x42, 1, 0, 0x6a]);
        f1.push(0x41);
        push_sleb_i32(&mut f1, 256 + i32::from(i) * 4);
        f1.extend_from_slice(&[0x2f, 0x41, 1, 0, 0x6a]);
        f1.push(0x41);
        push_sleb_i32(&mut f1, 512 + i32::from(i));
        f1.extend_from_slice(&[0x2d, 0x40, 1, 0, 0x6a]);
        // Keep all 20 locals live past all stores!
        f1.extend_from_slice(&[0x20, i, 0x6a]);
    }

    // 3 memories: mem0 (32-bit, 1..2), mem1 (32-bit, 1..2), mem2 (64-bit, 1..2)
    let mems = section(5, &[3, 0x01, 1, 2, 0x01, 1, 2, 0x05, 1, 2]);
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        mems,
        export_sec(&[("const_stores", 0, 0), ("spilled_stores", 0, 1)]),
        code_sec(&[enc_body(&[], &f0), enc_body(&[(20, 0x7f)], &f1)]),
    ]);
    let c = |export: &str, arg: ArgSpec| OracleCall {
        export: export.into(),
        arg,
        ret_mode: RetMode::Exact,
    };
    assert_oracle_matrix(
        "x64_extra_memory_store_spilled_and_const",
        &wasm,
        &[
            c("const_stores", ArgSpec::I32(11)),
            c("spilled_stores", ArgSpec::I32(19)),
            c("spilled_stores", ArgSpec::I32(-42)),
        ],
        &[],
        &[],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_wasm_threads_atomics_all_opcodes_and_traps() {
    fn push_sleb_i32(out: &mut Vec<u8>, mut v: i32) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if (v == 0 && (byte & 0x40) == 0) || (v == -1 && (byte & 0x40) != 0) {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }
    fn push_sleb_i64(out: &mut Vec<u8>, mut v: i64) {
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            if (v == 0 && (byte & 0x40) == 0) || (v == -1 && (byte & 0x40) != 0) {
                out.push(byte);
                break;
            }
            out.push(byte | 0x80);
        }
    }
    fn push_i32(out: &mut Vec<u8>, v: i32) {
        out.push(0x41);
        push_sleb_i32(out, v);
    }
    fn push_i64(out: &mut Vec<u8>, v: i64) {
        out.push(0x42);
        push_sleb_i64(out, v);
    }
    fn push_atomic(out: &mut Vec<u8>, sub: u32, align: u8, mem: u32, offset: u32) {
        out.push(0xfe);
        leb_u32(out, sub);
        if sub == 3 {
            out.push(0); // atomic.fence reserved byte
            return;
        }
        if mem == 0 {
            out.push(align);
        } else {
            out.push(align | 0x40);
            leb_u32(out, mem);
        }
        leb_u32(out, offset);
    }

    // Memories:
    // 0: shared 32-bit (min=1, max=4, flags=0x03)
    // 1: non-shared 32-bit (min=1, max=2, flags=0x01)
    let mem_sec = section(5, &[2, 0x03, 1, 4, 0x01, 1, 2]);

    // fn0: run_all_atomics(seed: i32) -> i64
    // Exercises ALL 67 Wasm Threads opcodes (`0xfe00..=0xfe03`, `0xfe10..=0xfe4e`) on BOTH
    // shared memory 0 and non-shared extra memory 1, plus `memory.grow` on shared memory 0!
    let mut f0 = Vec::new();
    // local 1: i64 acc = i64.extend_i32_u(seed)
    f0.extend_from_slice(&[0x20, 0, 0xad, 0x21, 1]);
    // atomic.fence
    push_atomic(&mut f0, 3, 0, 0, 0);

    // For both mem 0 (shared) and mem 1 (non-shared), test all 7 lanes across load, store,
    // all 6 rmw ops (add/sub/and/or/xor/xchg), and cmpxchg (hit + miss)!
    let lanes: &[(u32, u8, bool)] = &[
        (0, 2, false), // i32 (4B)
        (1, 3, true),  // i64 (8B)
        (2, 0, false), // i32.8_u (1B)
        (3, 1, false), // i32.16_u (2B)
        (4, 0, true),  // i64.8_u (1B)
        (5, 1, true),  // i64.16_u (2B)
        (6, 2, true),  // i64.32_u (4B)
    ];
    for mem in 0u32..=1 {
        for &(lane, align, is64) in lanes {
            let base = (lane * 16 + 16) as i32;
            // 1. atomic.store (0xfe17 + lane)
            push_i32(&mut f0, base);
            if is64 {
                push_i64(
                    &mut f0,
                    0x1122_3344_5566_7788 ^ i64::from(lane * 13 + mem * 7),
                );
            } else {
                push_i32(&mut f0, 0x1234_5678 ^ ((lane * 19 + mem * 11) as i32));
            }
            push_atomic(&mut f0, 23 + lane, align, mem, 0);
            // 2. atomic.load (0xfe10 + lane)
            push_i32(&mut f0, base);
            push_atomic(&mut f0, 16 + lane, align, mem, 0);
            if !is64 {
                f0.push(0xad); // i64.extend_i32_u
            }
            f0.extend_from_slice(&[0x20, 1, 0x7c, 0x21, 1]);
            // 3. All 6 RMW ops: add(30), sub(37), and(44), or(51), xor(58), xchg(65)
            for (gi, base_sub) in [30u32, 37, 44, 51, 58, 65].into_iter().enumerate() {
                push_i32(&mut f0, base);
                if is64 {
                    push_i64(
                        &mut f0,
                        0x0f0f_1234_abcd_0055i64.wrapping_add(gi as i64 * 17),
                    );
                } else {
                    push_i32(&mut f0, 0x00ff_55aai32.wrapping_add(gi as i32 * 29));
                }
                push_atomic(&mut f0, base_sub + lane, align, mem, 0);
                if !is64 {
                    f0.push(0xad);
                }
                f0.extend_from_slice(&[0x20, 1, 0x85, 0x21, 1]); // xor into acc
            }
            // 4. cmpxchg miss (expected = 0xdead) -> does NOT modify memory
            push_i32(&mut f0, base);
            if is64 {
                push_i64(&mut f0, 0xdead);
                push_i64(&mut f0, 0xbeef);
            } else {
                push_i32(&mut f0, 0xdead);
                push_i32(&mut f0, 0xbeef);
            }
            push_atomic(&mut f0, 72 + lane, align, mem, 0);
            // Keep returned actual old value to use as expected in the hit cmpxchg!
            if is64 {
                // local 2 (i64) = old
                f0.extend_from_slice(&[0x22, 2, 0x20, 1, 0x7c, 0x21, 1]);
                push_i32(&mut f0, base);
                f0.extend_from_slice(&[0x20, 2]);
                push_i64(&mut f0, 0x7766_5544_3322_1100);
            } else {
                // local 3 (i32) = old
                f0.extend_from_slice(&[0x22, 3, 0xad, 0x20, 1, 0x7c, 0x21, 1]);
                push_i32(&mut f0, base);
                f0.extend_from_slice(&[0x20, 3]);
                push_i32(&mut f0, 0x7654_3210);
            }
            push_atomic(&mut f0, 72 + lane, align, mem, 0);
            if !is64 {
                f0.push(0xad);
            }
            f0.extend_from_slice(&[0x20, 1, 0x7c, 0x21, 1]);
            // Reload after cmpxchg hit!
            push_i32(&mut f0, base);
            push_atomic(&mut f0, 16 + lane, align, mem, 0);
            if !is64 {
                f0.push(0xad);
            }
            f0.extend_from_slice(&[0x20, 1, 0x7c, 0x21, 1]);
        }
    }

    // Test wait32, wait64, and notify return values (0/1/2) on shared mem 0 + notify on non-shared mem 1!
    // Store 0x1111_2222_3333_4444 at mem0[256]
    push_i32(&mut f0, 256);
    push_i64(&mut f0, 0x1111_2222_3333_4444);
    push_atomic(&mut f0, 24, 3, 0, 0); // i64.atomic.store
    // wait32 mismatch -> 1
    push_i32(&mut f0, 256);
    push_i32(&mut f0, 0x9999_9999u32 as i32);
    push_i64(&mut f0, -1);
    push_atomic(&mut f0, 1, 2, 0, 0);
    f0.extend_from_slice(&[0xad, 0x20, 1, 0x7c, 0x21, 1]);
    // wait32 match + timeout 0 -> 2
    push_i32(&mut f0, 256);
    push_i32(&mut f0, 0x3333_4444);
    push_i64(&mut f0, 0);
    push_atomic(&mut f0, 1, 2, 0, 0);
    f0.extend_from_slice(&[0xad, 0x42, 10, 0x7e, 0x20, 1, 0x7c, 0x21, 1]);
    // wait32 match + short positive timeout (5000 ns) -> 2
    push_i32(&mut f0, 256);
    push_i32(&mut f0, 0x3333_4444);
    push_i64(&mut f0, 5_000);
    push_atomic(&mut f0, 1, 2, 0, 0);
    f0.extend_from_slice(&[0xad, 0x42, 100, 0x7e, 0x20, 1, 0x7c, 0x21, 1]);
    // wait64 mismatch in HIGH 32 bits only (same low 32 bits!) -> 1
    push_i32(&mut f0, 256);
    push_i64(&mut f0, 0x9999_2222_3333_4444u64 as i64);
    push_i64(&mut f0, 0);
    push_atomic(&mut f0, 2, 3, 0, 0);
    f0.extend_from_slice(&[0xad, 0x42]);
    push_sleb_i64(&mut f0, 1000);
    f0.extend_from_slice(&[0x7e, 0x20, 1, 0x7c, 0x21, 1]);
    // wait64 match + timeout 0 -> 2
    push_i32(&mut f0, 256);
    push_i64(&mut f0, 0x1111_2222_3333_4444);
    push_i64(&mut f0, 0);
    push_atomic(&mut f0, 2, 3, 0, 0);
    f0.extend_from_slice(&[0xad, 0x42]);
    push_sleb_i64(&mut f0, 10000);
    f0.extend_from_slice(&[0x7e, 0x20, 1, 0x7c, 0x21, 1]);
    // notify on mem0 (0 waiters, count=u32::MAX) -> 0; notify on non-shared mem1 -> 0
    push_i32(&mut f0, 256);
    push_i32(&mut f0, -1);
    push_atomic(&mut f0, 0, 2, 0, 0);
    f0.extend_from_slice(&[0xad, 0x20, 1, 0x7c, 0x21, 1]);
    push_i32(&mut f0, 256);
    push_i32(&mut f0, 1);
    push_atomic(&mut f0, 0, 2, 1, 0);
    f0.extend_from_slice(&[0xad, 0x20, 1, 0x7c, 0x21, 1]);

    // Grow shared memory 0 by 1 page and do atomic RMW at offset 65536!
    f0.extend_from_slice(&[0x41, 1, 0x40, 0]); // memory.grow 0 (1)
    f0.extend_from_slice(&[0xad, 0x20, 1, 0x7c, 0x21, 1]);
    push_i32(&mut f0, 65536);
    push_i64(&mut f0, 0x1234_5678_9abc_def0);
    push_atomic(&mut f0, 31, 3, 0, 0); // i64.atomic.rmw.add
    f0.extend_from_slice(&[0x20, 1, 0x7c, 0x21, 1]);
    push_i32(&mut f0, 65536);
    push_atomic(&mut f0, 17, 3, 0, 0); // i64.atomic.load
    f0.extend_from_slice(&[0x20, 1, 0x7c]);

    // fn1: atomic_traps(case: i32) -> i32
    let mut f1 = Vec::new();
    let push_case = |code: &mut Vec<u8>, id: i32, body: &[u8]| {
        code.push(0x20);
        code.push(0);
        push_i32(code, id);
        code.extend_from_slice(&[0x46, 0x04, 0x40]);
        code.extend_from_slice(body);
        code.push(0x0b);
    };
    // 0: unaligned i32.atomic.load (addr=2) -> trap 13
    {
        let mut b = Vec::new();
        push_i32(&mut b, 2);
        push_atomic(&mut b, 16, 2, 0, 0);
        b.push(0x0f);
        push_case(&mut f1, 0, &b);
    }
    // 1: unaligned i64.atomic.load (addr=4) -> trap 13
    {
        let mut b = Vec::new();
        push_i32(&mut b, 4);
        push_atomic(&mut b, 17, 3, 0, 0);
        b.extend_from_slice(&[0xa7, 0x0f]);
        push_case(&mut f1, 1, &b);
    }
    // 2: unaligned i32.atomic.load16_u (addr=1) -> trap 13
    {
        let mut b = Vec::new();
        push_i32(&mut b, 1);
        push_atomic(&mut b, 19, 1, 0, 0);
        b.push(0x0f);
        push_case(&mut f1, 2, &b);
    }
    // 3: unaligned i32.atomic.rmw.cmpxchg (addr=3) -> trap 13
    {
        let mut b = Vec::new();
        push_i32(&mut b, 3);
        push_i32(&mut b, 0);
        push_i32(&mut b, 1);
        push_atomic(&mut b, 72, 2, 0, 0);
        b.push(0x0f);
        push_case(&mut f1, 3, &b);
    }
    // 4: unaligned wait32 (addr=2) -> trap 13
    {
        let mut b = Vec::new();
        push_i32(&mut b, 2);
        push_i32(&mut b, 0);
        push_i64(&mut b, 0);
        push_atomic(&mut b, 1, 2, 0, 0);
        b.push(0x0f);
        push_case(&mut f1, 4, &b);
    }
    // 5: unaligned wait64 (addr=4) -> trap 13
    {
        let mut b = Vec::new();
        push_i32(&mut b, 4);
        push_i64(&mut b, 0);
        push_i64(&mut b, 0);
        push_atomic(&mut b, 2, 3, 0, 0);
        b.push(0x0f);
        push_case(&mut f1, 5, &b);
    }
    // 6: unaligned notify on non-shared mem 1 (addr=2) -> trap 13
    {
        let mut b = Vec::new();
        push_i32(&mut b, 2);
        push_i32(&mut b, 1);
        push_atomic(&mut b, 0, 2, 1, 0);
        b.push(0x0f);
        push_case(&mut f1, 6, &b);
    }
    // 7: aligned OOB i32.atomic.load (addr=65536 on 1-page mem 1) -> trap 2
    {
        let mut b = Vec::new();
        push_i32(&mut b, 65536);
        push_atomic(&mut b, 16, 2, 1, 0);
        b.push(0x0f);
        push_case(&mut f1, 7, &b);
    }
    // 8: aligned OOB notify on mem 1 (addr=65536) -> trap 2
    {
        let mut b = Vec::new();
        push_i32(&mut b, 65536);
        push_i32(&mut b, 1);
        push_atomic(&mut b, 0, 2, 1, 0);
        b.push(0x0f);
        push_case(&mut f1, 8, &b);
    }
    // 9: wait32 on non-shared mem 1 -> trap 1
    {
        let mut b = Vec::new();
        push_i32(&mut b, 0);
        push_i32(&mut b, 0);
        push_i64(&mut b, 0);
        push_atomic(&mut b, 1, 2, 1, 0);
        b.push(0x0f);
        push_case(&mut f1, 9, &b);
    }
    // 10: wait64 on non-shared mem 1 -> trap 1
    {
        let mut b = Vec::new();
        push_i32(&mut b, 0);
        push_i64(&mut b, 0);
        push_i64(&mut b, 0);
        push_atomic(&mut b, 2, 3, 1, 0);
        b.push(0x0f);
        push_case(&mut f1, 10, &b);
    }
    f1.extend_from_slice(&[0x41, 0]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7e]), (&[0x7f], &[0x7f])]),
        func_sec(&[0, 1]),
        mem_sec,
        export_sec(&[("run_all_atomics", 0, 0), ("atomic_traps", 0, 1)]),
        code_sec(&[enc_body(&[(2, 0x7e), (1, 0x7f)], &f0), enc_body(&[], &f1)]),
    ]);

    let c = |export: &str, arg: ArgSpec| OracleCall {
        export: export.into(),
        arg,
        ret_mode: RetMode::Exact,
    };
    let mut calls = vec![c("run_all_atomics", ArgSpec::I32(42))];
    for tc in 0..=10 {
        calls.push(c("atomic_traps", ArgSpec::I32(tc)));
    }
    assert_oracle_matrix("x64_wasm_threads_atomics", &wasm, &calls, &[], &[]);
}
