//! Wave 1 native x64 differential oracle tests against `wtime-runtime`:
//! - `custom_page_sizes` (`memory (pagesize 1)` + `guard_pages: true` + `memory.size`/`grow`/`fill`/`copy`)
//! - Multi-block WasmGC SRA & partial-escape allocation sinking parity
//! - General integer SLP (`i32x4`, `i64x2`, overlapping alias rejection, partial-write OOB traps)
//! - Single-block loop list scheduler parity

use super::helpers::{
    ArgSpec, OracleCall, assert_oracle_matrix, assert_oracle_matrix_with_options, c,
};
use crate::x64::module::X64Target;
use crate::x64::tests_unit::{
    code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
};
use crate::x64::{X64CompileOptions, compile_wasm_to_x64_so};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_x64_custom_page_sizes_1byte_pages_and_guard_page_safety() {
    // Memory 0: `(memory (pagesize 1) 10 10000)` -> flags=0x09, min=10, max=10000, log2=0
    // Memory 1: `(memory 1 2)` (standard 64 KiB pages) to verify multi-memory mixing!
    let mut mem_p = vec![2];
    mem_p.push(0x09);
    leb_u32(&mut mem_p, 10);
    leb_u32(&mut mem_p, 10000);
    leb_u32(&mut mem_p, 0); // page_size_log2 = 0 (1-byte pages)
    mem_p.extend_from_slice(&[0x01, 1, 2]); // memory 1: 64 KiB pages

    // f0: size0(dummy) -> memory.size 0
    let b0 = vec![0x3f, 0x00];
    // f1: grow0(delta) -> memory.grow 0
    let b1 = vec![0x20, 0, 0x40, 0x00];
    // f2: store_load_u8(addr) -> mem0[addr] = (addr ^ 0x5a); return mem0[addr]
    let b2 = vec![
        0x20, 0, 0x20, 0, 0x41, 0x5a, 0x73, 0x3a, 0, 0, // i32.store8
        0x20, 0, 0x2d, 0, 0, // i32.load8_u
    ];
    // f3: load_u8(addr) -> mem0[addr]
    let b3 = vec![0x20, 0, 0x2d, 0, 0];
    // f4: fill_check(len) -> memory.fill 0 (dst=0, val=0x3c, len); return mem0[len - 1]
    let b4 = vec![
        0x41, 0, 0x41, 0x3c, 0x20, 0, 0xfc, 0x0b, 0x00, // memory.fill 0
        0x20, 0, 0x41, 1, 0x6b, 0x2d, 0, 0, // load8_u[len - 1]
    ];
    // f5: copy_check(len) -> memory.copy 0 0 (dst=2, src=0, len); return mem0[2 + len - 1]
    let b5 = vec![
        0x41, 2, 0x41, 0, 0x20, 0, 0xfc, 0x0a, 0x00, 0x00, // memory.copy 0 0
        0x20, 0, 0x41, 1, 0x6a, 0x2d, 0, 0, // load8_u[len + 1]
    ];
    // f6: size1(dummy) -> memory.size 1 (64 KiB pages == 1)
    let b6 = vec![0x3f, 0x01];

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0, 0, 0, 0]),
        section(5, &mem_p),
        export_sec(&[
            ("size0", 0, 0),
            ("grow0", 0, 1),
            ("store_load_u8", 0, 2),
            ("load_u8", 0, 3),
            ("fill_check", 0, 4),
            ("copy_check", 0, 5),
            ("size1", 0, 6),
            ("wtime:memory", 2, 0),
        ]),
        code_sec(&[
            enc_body(&[], &b0),
            enc_body(&[], &b1),
            enc_body(&[], &b2),
            enc_body(&[], &b3),
            enc_body(&[], &b4),
            enc_body(&[], &b5),
            enc_body(&[], &b6),
        ]),
    ]);

    let calls: Vec<OracleCall> = vec![
        c("size0", ArgSpec::I32(0)),            // 10
        c("size1", ArgSpec::I32(0)),            // 1
        c("store_load_u8", ArgSpec::I32(9)),    // last valid byte ok
        c("load_u8", ArgSpec::I32(10)),         // exact byte boundary MUST TRAP OOB!
        c("store_load_u8", ArgSpec::I32(10)),   // OOB store inside same 4K OS page MUST TRAP!
        c("fill_check", ArgSpec::I32(10)),      // exact fill 10 bytes ok
        c("fill_check", ArgSpec::I32(11)),      // 11 bytes MUST TRAP OOB!
        c("copy_check", ArgSpec::I32(8)),       // dst=2 len=8 => end=10 ok
        c("copy_check", ArgSpec::I32(9)),       // dst=2 len=9 => end=11 MUST TRAP!
        c("grow0", ArgSpec::I32(1)),            // returns 10, new size 11
        c("size0", ArgSpec::I32(0)),            // 11
        c("store_load_u8", ArgSpec::I32(10)),   // byte 10 now valid!
        c("load_u8", ArgSpec::I32(11)),         // byte 11 MUST TRAP!
        c("grow0", ArgSpec::I32(7)),            // returns 11, new size 18
        c("size0", ArgSpec::I32(0)),            // 18
        c("store_load_u8", ArgSpec::I32(17)),   // byte 17 valid
        c("load_u8", ArgSpec::I32(18)),         // byte 18 MUST TRAP!
        c("grow0", ArgSpec::I32(4096)),         // crosses OS 4K page boundary! -> 18, new size 4114
        c("size0", ArgSpec::I32(0)),            // 4114
        c("store_load_u8", ArgSpec::I32(4113)), // last valid byte across 4K page
        c("load_u8", ArgSpec::I32(4114)),       // exact byte 4114 MUST TRAP!
        c("grow0", ArgSpec::I32(9000)),         // exceeds max 10000 -> -1
        c("size0", ArgSpec::I32(0)),            // still 4114
    ];

    assert_oracle_matrix("custom_page_sizes_1b", &wasm, &calls, &[], &[(0, 18)]);

    // Also explicitly verify `guard_pages: true` safely disables guard-page elision for pagesize=1
    // so byte `byte_len` inside the same OS 4 KiB page STILL traps cleanly!
    assert_oracle_matrix_with_options(
        "custom_page_sizes_1b_gp",
        &wasm,
        &calls,
        &[],
        &[(0, 18)],
        X64CompileOptions {
            target: X64Target::Cdylib,
            guard_pages: true,
            ..Default::default()
        },
        None,
    );

    // Verify incremental cache key isolation between pagesize=1 and pagesize=65536!
    let wasm_p1 = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 0x09, 1, 2, 0]), // pagesize 1, min=1, max=2
        export_sec(&[("sz", 0, 0)]),
        code_sec(&[enc_body(&[], &[0x3f, 0])]),
    ]);
    let wasm_p64k = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 0x01, 1, 2]), // pagesize 65536, min=1, max=2
        export_sec(&[("sz", 0, 0)]),
        code_sec(&[enc_body(&[], &[0x3f, 0])]),
    ]);
    let cache_dir =
        std::env::temp_dir().join(format!("wtime-x64-pagesize-inc-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);
    std::fs::create_dir_all(&cache_dir).unwrap();
    let inc_opts = X64CompileOptions {
        inc_cache_dir: Some(cache_dir.clone()),
        cache_key_salt: Some([0x77u8; 32]),
        ..Default::default()
    };
    let so1 = compile_wasm_to_x64_so(&wasm_p1, &inc_opts).unwrap();
    let so2 = compile_wasm_to_x64_so(&wasm_p64k, &inc_opts).unwrap();
    let _ = std::fs::remove_dir_all(&cache_dir);
    assert_ne!(
        so1, so2,
        "pagesize=1 and pagesize=65536 modules must have distinct ABI hashes & compiled code"
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_x64_midend_int_slp_alias_trap_and_list_scheduler_parity() {
    // f0: i32x4 non-interleaved load -> add/mul/xor/shl -> store at `dst` (tested with valid + OOB partial-write!)
    let mut b0 = Vec::new();
    // arg = dst byte offset (src_a = 0, src_b = 16)
    for k in 0..4u32 {
        let off = k * 4;
        b0.extend_from_slice(&[0x41, 0, 0x28, 2]);
        leb_u32(&mut b0, off); // load a[k]
        b0.extend_from_slice(&[0x41, 16, 0x28, 2]);
        leb_u32(&mut b0, off); // load b[k]
        b0.push(0x6a); // add
        b0.extend_from_slice(&[0x41, 3, 0x6c]); // mul 3
        b0.extend_from_slice(&[0x41, 0x1f, 0x73]); // xor 0x1f
        b0.extend_from_slice(&[0x41, 2, 0x74]); // shl 2
        b0.extend_from_slice(&[0x21, (1 + k) as u8]);
    }
    for k in 0..4u32 {
        let off = k * 4;
        b0.extend_from_slice(&[0x20, 0, 0x20, (1 + k) as u8, 0x36, 2]);
        leb_u32(&mut b0, off);
    }
    b0.extend_from_slice(&[0x20, 0, 0x28, 2, 0]); // return mem[dst]

    // f1: i64x2 in-place load -> sub -> xor -> shr_u 1 -> store at `base`
    let mut b1 = Vec::new();
    for k in 0..2u32 {
        let off = k * 8;
        b1.extend_from_slice(&[0x20, 0, 0x29, 3]);
        leb_u32(&mut b1, off);
        b1.extend_from_slice(&[0x41, 64, 0x29, 3]);
        leb_u32(&mut b1, off);
        b1.push(0x7d); // i64.sub
        b1.extend_from_slice(&[0x42, 0x2a, 0x85]); // xor 0x2a
        b1.extend_from_slice(&[0x42, 1, 0x88]); // shr_u 1
        b1.extend_from_slice(&[0x21, (1 + k) as u8]);
    }
    for k in 0..2u32 {
        let off = k * 8;
        b1.extend_from_slice(&[0x20, 0, 0x20, (1 + k) as u8, 0x37, 3]);
        leb_u32(&mut b1, off);
    }
    b1.extend_from_slice(&[0x20, 0, 0x28, 2, 0]); // return low i32

    // f2: OVERLAPPING alias test! Interleaved `mem[dst + 4*k] = mem[src + 4*k] + 1` where
    //     `src = 128`, `dst = 128 + arg`. When `arg == 4`, lane 1 MUST see lane 0's written value!
    let mut b2 = Vec::new();
    for k in 0..4u32 {
        let off = k * 4;
        b2.extend_from_slice(&[0x41]);
        leb_i32(&mut b2, 128);
        b2.extend_from_slice(&[0x20, 0, 0x6a]); // dst = 128 + arg
        b2.extend_from_slice(&[0x41]);
        leb_i32(&mut b2, 128);
        b2.extend_from_slice(&[0x28, 2]);
        leb_u32(&mut b2, off); // load mem[128 + 4*k]
        b2.extend_from_slice(&[0x41, 1, 0x6a]); // + 1
        b2.extend_from_slice(&[0x36, 2]);
        leb_u32(&mut b2, off); // store mem[dst + 4*k]
    }
    b2.extend_from_slice(&[0x41]);
    leb_i32(&mut b2, 144);
    b2.extend_from_slice(&[0x28, 2, 0]);

    // f3: init memory with deterministic data
    let mut b3 = Vec::new();
    for i in 0..48i32 {
        b3.push(0x41);
        leb_i32(&mut b3, i * 4);
        b3.push(0x41);
        leb_i32(&mut b3, i * 17 - 11);
        b3.extend_from_slice(&[0x36, 2, 0]);
    }
    b3.extend_from_slice(&[0x41, 1]);

    // f4: loop exercising list scheduler (load + independent FP ops + trap-order div)
    let b4 = vec![
        0x44, 0, 0, 0, 0, 0, 0, 0xf0, 0x3f, 0x21, 1, // acc = 1.0 (local 1: f64)
        0x41, 0, 0x21, 2, // i = 0 (local 2: i32)
        0x02, 0x40, 0x03, 0x40, 0x20, 2, 0x20, 0, 0x4f, 0x0d, 1, // if i >=u n br done
        // independent FP work before load
        0x20, 1, 0x44, 0, 0, 0, 0, 0, 0, 0xf8, 0x3f, 0xa2, // acc * 1.5
        0x44, 0, 0, 0, 0, 0, 0, 0xf0, 0x3f, 0xa0, // + 1.0
        // load i32[i*4] -> f64 and combine
        0x20, 2, 0x41, 2, 0x74, 0x28, 2, 0, 0xb7, // f64.convert_i32_s(load[i*4])
        0xa0, 0x21, 1, // acc = ...
        0x20, 2, 0x41, 1, 0x6a, 0x21, 2, 0x0c, 0, 0x0b, 0x0b, 0x20, 1,
        0xaa, // i32.trunc_f64_s
    ];

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0, 0]),
        section(5, &[1, 1, 1, 1]), // fixed 1-page memory (65536 B)
        export_sec(&[
            ("slp_i32x4", 0, 0),
            ("slp_i64x2", 0, 1),
            ("slp_alias", 0, 2),
            ("init", 0, 3),
            ("sched_loop", 0, 4),
            ("wtime:memory", 2, 0),
        ]),
        code_sec(&[
            enc_body(&[(4, 0x7f)], &b0),
            enc_body(&[(2, 0x7e)], &b1),
            enc_body(&[], &b2),
            enc_body(&[], &b3),
            enc_body(&[(1, 0x7c), (1, 0x7f)], &b4),
        ]),
    ]);

    let calls: Vec<OracleCall> = vec![
        c("init", ArgSpec::I32(0)),
        c("slp_i32x4", ArgSpec::I32(32)),
        c("slp_i64x2", ArgSpec::I32(80)),
        // Overlapping alias: dst = 128 + 4 -> lane 1 MUST observe lane 0's updated value!
        c("slp_alias", ArgSpec::I32(4)),
        // Partial-write OOB trap: dst = 65536 - 8 = 65528 -> lanes 0,1 write BEFORE lane 2 traps OOB!
        c("slp_i32x4", ArgSpec::I32(65528)),
        // List-scheduled loop body
        c("sched_loop", ArgSpec::I32(16)),
    ];
    // Check memory ranges including bytes [65528..65536] to prove partial writes before OOB trap match!
    assert_oracle_matrix(
        "midend_slp_and_sched",
        &wasm,
        &calls,
        &[],
        &[(0, 160), (65528, 8)],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_x64_midend_multiblock_gc_pea_and_sinking_parity() {
    // Tests both:
    //   f0 (diamond_sra): struct.new -> mutated differently on then/else -> read after merge
    //   f1 (partial_escape_sink): struct.new -> mutated in bb0 -> escapes into global ONLY on
    //      cond != 0, while hot path (cond == 0) reads fields without allocating!
    //   f2 (read_escaped): reads back the escaped struct's fields from global 0!
    //   f3 (array_diamond_sra): array.new_fixed 2 -> mutated on then/else -> read after merge
    let mut tsec = Vec::new();
    leb_u32(&mut tsec, 3);
    tsec.extend_from_slice(&[0x5f, 2, 0x7f, 1, 0x7f, 1]); // type 0: struct (mut i32, mut i32)
    tsec.extend_from_slice(&[0x5e, 0x7f, 1]); // type 1: array (mut i32)
    tsec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // type 2: (i32) -> (i32)

    // Global 0: mutable (ref null 0) initialized to ref.null 0
    let glob_sec = section(6, &[1, 0x63, 0, 1, 0xd0, 0, 0x0b]);

    let enc_body_gc = |local_type: u8, code: &[u8]| -> Vec<u8> {
        let mut b = vec![1, 1, 0x63, local_type];
        b.extend_from_slice(code);
        b.push(0x0b);
        let mut out = Vec::new();
        leb_u32(&mut out, b.len() as u32);
        out.extend_from_slice(&b);
        out
    };

    // f0: cond = arg & 1, a = arg + 5, b = arg * 3
    let b0 = vec![
        0x20, 0, 0x41, 5, 0x6a, // a = arg + 5
        0x20, 0, 0x41, 3, 0x6c, // b = arg * 3
        0xfb, 0x00, 0, 0x21, 1, // s = struct.new 0 (a, b)
        0x20, 0, 0x41, 1, 0x71, 0x04, 0x40, // if (arg & 1) != 0
        0x20, 1, 0x20, 0, 0x41, 10, 0x6a, 0xfb, 0x05, 0, 0, // s.0 = arg + 10
        0x05, 0x20, 1, 0x20, 0, 0x41, 20, 0x6a, 0xfb, 0x05, 0, 1, // s.1 = arg + 20
        0x0b, 0x20, 1, 0xfb, 0x02, 0, 0, // s.0
        0x20, 1, 0xfb, 0x02, 0, 1, // s.1
        0x6a,
    ];

    // f1: partial escape sinking: allocates s=(arg+1, arg+2), mutates s.0 += 7;
    //     if arg > 10 { global.set 0 s; return s.0; } else { return s.0 + s.1; }
    let b1 = vec![
        0x20, 0, 0x41, 1, 0x6a, 0x20, 0, 0x41, 2, 0x6a, 0xfb, 0x00, 0, 0x21,
        1, // s = struct.new 0
        0x20, 1, 0x20, 1, 0xfb, 0x02, 0, 0, 0x41, 7, 0x6a, 0xfb, 0x05, 0, 0, // s.0 += 7
        0x20, 0, 0x41, 10, 0x4a, 0x04, 0x7f, // if arg >s 10 -> i32
        0x20, 1, 0x24, 0, // global.set 0 s (ESCAPES!)
        0x20, 1, 0xfb, 0x02, 0, 0, 0x05, // hot non-escaping branch
        0x20, 1, 0xfb, 0x02, 0, 0, 0x20, 1, 0xfb, 0x02, 0, 1, 0x6a, 0x0b,
    ];

    // f2: read back global 0 -> s.0 * 100 + s.1 (or -1 if null)
    let b2 = vec![
        0x23, 0, 0x22, 1, 0xd1, 0x04, 0x7f, 0x41, 0x7f, // -1
        0x05, 0x20, 1, 0xfb, 0x02, 0, 0, 0x41, 100, 0x6c, 0x20, 1, 0xfb, 0x02, 0, 1, 0x6a, 0x0b,
    ];

    // f3: multi-block array.new_fixed diamond SRA
    let b3 = vec![
        0x20, 0, 0x20, 0, 0x41, 9, 0x6a, 0xfb, 0x08, 1, 2, 0x21,
        1, // arr = array.new_fixed 1 len=2 (arg, arg+9)
        0x20, 0, 0x41, 1, 0x71, 0x04, 0x40, 0x20, 1, 0x41, 0, 0x20, 0, 0x41, 4, 0x6c, 0xfb, 0x0e,
        1, // arr[0] = arg * 4
        0x05, 0x20, 1, 0x41, 1, 0x20, 0, 0x41, 5, 0x6c, 0xfb, 0x0e, 1, // arr[1] = arg * 5
        0x0b, 0x20, 1, 0x41, 0, 0xfb, 0x0b, 1, // arr[0]
        0x20, 1, 0x41, 1, 0xfb, 0x0b, 1, // arr[1]
        0x6a, 0x20, 1, 0xfb, 0x0f, // array.len
        0x6a,
    ];

    let wasm = wasm_module(&[
        section(1, &tsec),
        func_sec(&[2, 2, 2, 2]),
        glob_sec,
        export_sec(&[
            ("diamond_sra", 0, 0),
            ("partial_sink", 0, 1),
            ("read_escaped", 0, 2),
            ("array_diamond", 0, 3),
        ]),
        code_sec(&[
            enc_body_gc(0, &b0),
            enc_body_gc(0, &b1),
            enc_body_gc(0, &b2),
            enc_body_gc(1, &b3),
        ]),
    ]);

    let calls: Vec<OracleCall> = vec![
        c("diamond_sra", ArgSpec::I32(4)),
        c("diamond_sra", ArgSpec::I32(7)),
        c("read_escaped", ArgSpec::I32(0)),  // null -> -1
        c("partial_sink", ArgSpec::I32(3)),  // hot non-escaping path
        c("read_escaped", ArgSpec::I32(0)),  // still null -> -1
        c("partial_sink", ArgSpec::I32(25)), // slow escaping path!
        c("read_escaped", ArgSpec::I32(0)),  // must see (25+1+7)*100 + (25+2) = 3327!
        c("array_diamond", ArgSpec::I32(6)),
        c("array_diamond", ArgSpec::I32(9)),
    ];
    assert_oracle_matrix("midend_gc_pea_and_sinking", &wasm, &calls, &[], &[]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_x64_loop_gc_sroa_br_table_and_call_ref_devirt_parity() {
    // Verifies native x64 execution parity against the Wasm interpreter oracle for:
    //   - loop-carried mutable struct with packed i8 field + ref.test + ref.eq (self & other)
    //   - br_table merge over mutable struct
    //   - dead/write-only struct elimination
    //   - closure struct + call_ref + return_call_ref + constant-index call_indirect devirt
    //   - null call_ref trap preservation
    //   - cold vs warm incremental `.so` byte-exact parity when editing a devirtualized callee
    let build_module = |callee_touches_mem: bool| -> Vec<u8> {
        let mut tsec = Vec::new();
        leb_u32(&mut tsec, 4);
        tsec.extend_from_slice(&[0x5f, 2, 0x7f, 1, 0x78, 1]); // type 0: struct (mut i32, mut i8)
        tsec.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 1, 0x7f]); // type 1: (i32, i32) -> i32
        tsec.extend_from_slice(&[0x5f, 2, 0x64, 1, 0, 0x7f, 0]); // type 2: closure (ref 1, i32)
        tsec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // type 3: (i32) -> i32

        let tbl_sec = section(4, &[1, 0x70, 0x00, 2]);
        let mem_sec = section(5, &[1, 0x00, 1]);
        let elem_sec = section(9, &[1, 0x00, 0x41, 0, 0x0b, 2, 0, 1]);

        // f0: (a, b) -> a + b (optionally writes mem[0] so its MemoryEffects change between v1/v2!)
        let b0 = if callee_touches_mem {
            enc_body(&[], &[0x41, 0, 0x20, 0, 0x36, 2, 0, 0x20, 0, 0x20, 1, 0x6a])
        } else {
            enc_body(&[], &[0x20, 0, 0x20, 1, 0x6a])
        };
        // f1: (a, b) -> a * b + 3
        let b1 = enc_body(&[], &[0x20, 0, 0x20, 1, 0x6c, 0x41, 3, 0x6a]);

        // f2 (loop_sroa): n -> loop updating s.0 (i32) and s.1 (packed i8!) + ref.test + ref.eq
        let mut b2_raw = vec![2, 2, 0x63, 0, 1, 0x7f]; // local 1: s, local 2: other, local 3: i
        b2_raw.extend_from_slice(&[
            0x41, 0, 0x41, 0, 0xfb, 0x00, 0, 0x21, 1, // s = struct.new 0 (0, 0)
            0x41, 1, 0x41, 2, 0xfb, 0x00, 0, 0x21, 2, // other = struct.new 0 (1, 2)
            0x41, 0, 0x21, 3, // i = 0
            0x03, 0x40, // loop
            0x20, 1, 0x20, 1, 0xfb, 0x02, 0, 0, 0x20, 3, 0x6a, 0xfb, 0x05, 0, 0, // s.0 += i
            0x20, 1, 0x20, 1, 0xfb, 0x03, 0, 1, 0x41, 17, 0x6a, 0xfb, 0x05, 0, 1, // s.1 += 17
            0x20, 3, 0x41, 1, 0x6a, 0x22, 3, 0x20, 0, 0x48, 0x0d, 0,    // br_if 0 (++i <s n)
            0x0b, // end loop
            0x20, 1, 0xfb, 0x02, 0, 0, // s.0
            0x20, 1, 0xfb, 0x03, 0, 1, // struct.get_s s.1 (tests signed i8 wrap!)
            0x6a, 0x20, 1, 0xfb, 0x14, 0, // ref.test (ref 0) s -> 1
            0x6a, 0x20, 1, 0x20, 1, 0xd3, // ref.eq(s, s) -> 1
            0x6a, 0x20, 1, 0x20, 2, 0xd3, // ref.eq(s, other) -> 0
            0x6b, 0x20, 2, 0xfb, 0x02, 0, 0, // other.0 -> 1
            0x6a, 0x0b,
        ]);
        let mut b2 = Vec::new();
        leb_u32(&mut b2, b2_raw.len() as u32);
        b2.extend_from_slice(&b2_raw);

        // f3 (br_table_sroa): mutates s.0 across a 3-way br_table + default, returns s.0 * 10 + s.1
        let mut b3_raw = vec![1, 1, 0x63, 0];
        b3_raw.extend_from_slice(&[
            0x41, 1, 0x41, 5, 0xfb, 0x00, 0, 0x21, 1, // s = struct.new 0 (1, 5)
            0x02, 0x40, // block $done
            0x02, 0x40, // block $c2
            0x02, 0x40, // block $c1
            0x02, 0x40, // block $c0
            0x20, 0, 0x0e, 3, 0, 1, 2, 2,    // br_table 0 1 2 (default 2)
            0x0b, // end $c0
            0x20, 1, 0x41, 11, 0xfb, 0x05, 0, 0, 0x0c, 2,    // s.0 = 11; br $done
            0x0b, // end $c1
            0x20, 1, 0x41, 22, 0xfb, 0x05, 0, 0, 0x0c, 1,    // s.0 = 22; br $done
            0x0b, // end $c2
            0x20, 1, 0x41, 33, 0xfb, 0x05, 0, 0,    // s.0 = 33
            0x0b, // end $done
            0x20, 1, 0xfb, 0x02, 0, 0, 0x41, 10, 0x6c, 0x20, 1, 0xfb, 0x03, 0, 1, 0x6a, 0x0b,
        ]);
        let mut b3 = Vec::new();
        leb_u32(&mut b3, b3_raw.len() as u32);
        b3.extend_from_slice(&b3_raw);

        // f4 (closure_call_ref): reads mem[4], runs closure call_ref loop, re-reads mem[4]
        let mut b4_raw = vec![2, 1, 0x63, 2, 2, 0x7f];
        b4_raw.extend_from_slice(&[
            0x41, 4, 0x20, 0, 0x36, 2, 0, // mem[4] = n
            0xd2, 0, 0x41, 5, 0xfb, 0x00, 2, 0x21, 1, // c = struct.new 2 (ref.func 0, 5)
            0x03, 0x40, // loop
            0x20, 2, 0x20, 1, 0xfb, 0x02, 2, 1, 0x20, 3, 0x6a, 0x20, 1, 0xfb, 0x02, 2, 0, 0x14, 1,
            0x21, 2, // acc = call_ref 1 (acc, c.1 + i, c.0)
            0x20, 3, 0x41, 1, 0x6a, 0x22, 3, 0x20, 0, 0x48, 0x0d, 0, 0x0b, 0x20, 2, 0x41, 4, 0x28,
            2, 0, 0x6a, // acc + mem[4]
            0x0b,
        ]);
        let mut b4 = Vec::new();
        leb_u32(&mut b4, b4_raw.len() as u32);
        b4.extend_from_slice(&b4_raw);

        // f5 (const_ci_and_tail_ref): if p0 >= 0 { call_indirect idx=1 } else { return_call_ref ref.func 1 }
        let b5 = enc_body(
            &[],
            &[
                0x20, 0, 0x41, 0, 0x4e, 0x04, 0x7f, // if p0 >= 0
                0x20, 0, 0x41, 7, 0x41, 1, 0x11, 1, 0, // call_indirect idx=1 -> f1(p0, 7)
                0x05, 0x20, 0, 0x41, 9, 0xd2, 1, 0x15, 1, // return_call_ref -> f1(p0, 9)
                0x0b,
            ],
        );

        // f6 (null_call_ref_trap): if p0 == 0 traps via call_ref(ref.null 1), else returns f0(p0, 2)
        let b6 = enc_body(
            &[],
            &[
                0x20, 0, 0x45, 0x04, 0x7f, 0x20, 0, 0x41, 2, 0xd0, 1, 0x14,
                1, // null call_ref!
                0x05, 0x20, 0, 0x41, 2, 0xd2, 0, 0x14, 1, // non-null call_ref -> f0!
                0x0b,
            ],
        );

        wasm_module(&[
            section(1, &tsec),
            func_sec(&[1, 1, 3, 3, 3, 3, 3]),
            tbl_sec,
            mem_sec,
            export_sec(&[
                ("loop_sroa", 0, 2),
                ("br_table_sroa", 0, 3),
                ("closure_call_ref", 0, 4),
                ("const_ci_and_tail_ref", 0, 5),
                ("null_call_ref_trap", 0, 6),
            ]),
            elem_sec,
            code_sec(&[b0, b1, b2, b3, b4, b5, b6]),
        ])
    };

    let wasm_v1 = build_module(false);
    let wasm_v2 = build_module(true);

    let calls: Vec<OracleCall> = vec![
        c("loop_sroa", ArgSpec::I32(0)),
        c("loop_sroa", ArgSpec::I32(1)),
        c("loop_sroa", ArgSpec::I32(5)),
        c("loop_sroa", ArgSpec::I32(40)), // exercises signed i8 wraparound!
        c("br_table_sroa", ArgSpec::I32(0)),
        c("br_table_sroa", ArgSpec::I32(1)),
        c("br_table_sroa", ArgSpec::I32(2)),
        c("br_table_sroa", ArgSpec::I32(99)),
        c("closure_call_ref", ArgSpec::I32(0)),
        c("closure_call_ref", ArgSpec::I32(6)),
        c("const_ci_and_tail_ref", ArgSpec::I32(4)),
        c("const_ci_and_tail_ref", ArgSpec::I32(-3)),
        c("null_call_ref_trap", ArgSpec::I32(5)),
        c("null_call_ref_trap", ArgSpec::I32(0)), // must trap identically!
    ];
    assert_oracle_matrix(
        "loop_gc_sroa_and_call_ref_devirt",
        &wasm_v1,
        &calls,
        &[],
        &[],
    );

    // Verify cold vs warm incremental `.so` byte-for-byte parity when editing `f0` (a devirtualized
    // `call_ref` target) to flip its memory-write effect on both Cdylib and StoreCdylib!
    for target in [X64Target::Cdylib, X64Target::StoreCdylib] {
        let opts = X64CompileOptions {
            target,
            inc_cache_dir: None,
            cache_key_salt: None,
            ..Default::default()
        };
        let session = crate::WtimeAotSession::new();
        let _cold_v1 = session.compile_x64(&wasm_v1, &opts).unwrap();
        let warm_v2 = session.compile_x64(&wasm_v2, &opts).unwrap();
        let fresh_cold_v2 = compile_wasm_to_x64_so(&wasm_v2, &opts).unwrap();
        assert_eq!(
            warm_v2, fresh_cold_v2,
            "{target:?}: warm incremental rebuild after editing devirtualized call_ref callee must match cold ELF byte-for-byte"
        );
    }
}
