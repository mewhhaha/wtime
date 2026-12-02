use super::analysis::{function_preserves_global, function_writes_only_same_global, tarjan_scc};
use super::function::bare_operands;
use super::{ConstVal, Target, eval_constant, generate, generate_target};
use wtime_types::{FuncType, ValType};
use wtime_validate::{Immediate, Instruction};

fn insn(opcode: u16, immediate: Immediate) -> Instruction {
    Instruction { opcode, immediate }
}

fn void_fn() -> FuncType {
    FuncType {
        params: vec![],
        results: vec![],
    }
}

#[test]
fn whole_values_lose_their_parentheses() {
    let cases = [
        ("l15 = (self.g0);", "l15 = self.g0;"),
        (
            "l16 = ((l15).wrapping_add((176i32)));",
            "l16 = (l15).wrapping_add(176i32);",
        ),
        (
            "self.f7((3872i32), (26i32), ((l1) + (l2)))?;",
            "self.f7(3872i32, 26i32, (l1) + (l2))?;",
        ),
        ("if ((l1) != 0) {", "if (l1) != 0 {"),
        ("if (l1) != 0 {", "if (l1) != 0 {"),
        ("(r1, r2) = ((l1), (l2));", "(r1, r2) = (l1, l2);"),
        (
            "let v: i32 = ((l1) == ((l2) == (l3)));",
            "let v: i32 = (l1) == ((l2) == (l3));",
        ),
        ("x = (a) <= (b);", "x = (a) <= (b);"),
        ("diff (a) {", "diff (a) {"),
        ("f(());", "f(());"),
        (
            "'L27: { if ((((l2) as u64) > ((((l24).wrapping_sub((l23))) as u32 as i64) as u64)) as i32) != 0 {",
            "'L27: { if ((((l2) as u64) > ((((l24).wrapping_sub(l23)) as u32 as i64) as u64)) as i32) != 0 {",
        ),
        ("'L1: { if (x) {", "'L1: { if x {"),
    ];
    for (line, bare) in cases {
        assert_eq!(bare_operands(line), bare, "{line}");
    }
}

#[test]
fn eval_constant_handles_chains_and_extended_ops() {
    let consts = [Some(ConstVal::I32(10)), None, Some(ConstVal::I64(100))];
    // global.get 0 + 5 * 2 = 20
    let expr = [
        insn(0x23, Immediate::Index(0)),
        insn(0x41, Immediate::I32(5)),
        insn(0x41, Immediate::I32(2)),
        insn(0x6c, Immediate::None),
        insn(0x6a, Immediate::None),
        insn(0x0b, Immediate::None),
    ];
    assert_eq!(eval_constant(&expr, &consts), Some(ConstVal::I32(20)));
    // i64 sub
    let expr64 = [
        insn(0x23, Immediate::Index(2)),
        insn(0x42, Immediate::I64(37)),
        insn(0x7d, Immediate::None),
        insn(0x0b, Immediate::None),
    ];
    assert_eq!(eval_constant(&expr64, &consts), Some(ConstVal::I64(63)));
    // Non-constant global reference must return None.
    let non_const = [insn(0x23, Immediate::Index(1)), insn(0x0b, Immediate::None)];
    assert_eq!(eval_constant(&non_const, &consts), None);
}

#[test]
fn writes_only_same_global_accepts_save_restore_and_rejects_mutation() {
    let types = [void_fn()];
    let noreturn = [false];
    // Save g0 into l0, restore g0 inside a block and loop without mutating l0.
    let save_restore = [
        insn(0x23, Immediate::Index(0)),
        insn(0x21, Immediate::Index(0)),
        insn(0x03, Immediate::Block(-64)),
        insn(0x20, Immediate::Index(0)),
        insn(0x24, Immediate::Index(0)),
        insn(0x0b, Immediate::None),
        insn(0x0b, Immediate::None),
    ];
    assert!(function_writes_only_same_global(
        &save_restore,
        1,
        &types,
        &types,
        &noreturn,
        0
    ));

    // Writing a computed value rejects constant-init elimination.
    let mutated = [
        insn(0x23, Immediate::Index(0)),
        insn(0x41, Immediate::I32(1)),
        insn(0x6a, Immediate::None),
        insn(0x24, Immediate::Index(0)),
        insn(0x0b, Immediate::None),
    ];
    assert!(!function_writes_only_same_global(
        &mutated, 1, &types, &types, &noreturn, 0
    ));

    // Modifying saved local inside a loop must invalidate it at loop header.
    let loop_clobber = [
        insn(0x23, Immediate::Index(0)),
        insn(0x21, Immediate::Index(0)),
        insn(0x03, Immediate::Block(-64)),
        insn(0x20, Immediate::Index(0)),
        insn(0x24, Immediate::Index(0)),
        insn(0x41, Immediate::I32(9)),
        insn(0x21, Immediate::Index(0)),
        insn(0x0c, Immediate::Index(0)),
        insn(0x0b, Immediate::None),
        insn(0x0b, Immediate::None),
    ];
    assert!(!function_writes_only_same_global(
        &loop_clobber,
        1,
        &types,
        &types,
        &noreturn,
        0
    ));
}

#[test]
fn preserves_global_handles_loops_branches_and_callees() {
    // f0 = noreturn abort, f1 = preserving callee, f2 = mutating callee.
    let types = [void_fn(), void_fn(), void_fn()];
    let ci_index = std::collections::BTreeMap::new();
    let ci_targets: Vec<Vec<(u32, usize)>> = Vec::new();
    let noreturn = [true, false, false];
    let preserves = [true, true, false];

    // Save g0, bump g0, call preserving f1, optionally abort via f0, restore g0.
    let ok_loop = [
        insn(0x23, Immediate::Index(0)),
        insn(0x21, Immediate::Index(0)),
        insn(0x03, Immediate::Block(-64)),
        insn(0x23, Immediate::Index(0)),
        insn(0x41, Immediate::I32(1)),
        insn(0x6a, Immediate::None),
        insn(0x24, Immediate::Index(0)),
        insn(0x10, Immediate::Index(1)),
        insn(0x41, Immediate::I32(0)),
        insn(0x04, Immediate::Block(-64)),
        insn(0x10, Immediate::Index(0)), // noreturn abort while g0 is bumped
        insn(0x0b, Immediate::None),
        insn(0x20, Immediate::Index(0)),
        insn(0x24, Immediate::Index(0)), // restored before backedge
        insn(0x41, Immediate::I32(1)),
        insn(0x0d, Immediate::Index(0)),
        insn(0x0b, Immediate::None),
        insn(0x0b, Immediate::None),
    ];
    assert!(function_preserves_global(
        &ok_loop,
        1,
        &types,
        &types,
        &ci_index,
        &ci_targets,
        &noreturn,
        &preserves,
        0
    ));

    // Early return before restoring g0 must be rejected.
    let bad_early_ret = [
        insn(0x23, Immediate::Index(0)),
        insn(0x21, Immediate::Index(0)),
        insn(0x41, Immediate::I32(1)),
        insn(0x24, Immediate::Index(0)),
        insn(0x41, Immediate::I32(1)),
        insn(0x04, Immediate::Block(-64)),
        insn(0x0f, Immediate::None),
        insn(0x0b, Immediate::None),
        insn(0x20, Immediate::Index(0)),
        insn(0x24, Immediate::Index(0)),
        insn(0x0b, Immediate::None),
    ];
    assert!(!function_preserves_global(
        &bad_early_ret,
        1,
        &types,
        &types,
        &ci_index,
        &ci_targets,
        &noreturn,
        &preserves,
        0
    ));

    // Loop backedge taken while g0 is modified breaks header invariant on retry.
    let bad_loop_backedge = [
        insn(0x03, Immediate::Block(-64)),
        insn(0x23, Immediate::Index(0)),
        insn(0x21, Immediate::Index(0)), // saved inside loop -> invalidated
        insn(0x41, Immediate::I32(1)),
        insn(0x24, Immediate::Index(0)),
        insn(0x41, Immediate::I32(1)),
        insn(0x0d, Immediate::Index(0)), // backedge with g0 mutated!
        insn(0x20, Immediate::Index(0)),
        insn(0x24, Immediate::Index(0)),
        insn(0x0b, Immediate::None),
        insn(0x0b, Immediate::None),
    ];
    assert!(!function_preserves_global(
        &bad_loop_backedge,
        1,
        &types,
        &types,
        &ci_index,
        &ci_targets,
        &noreturn,
        &preserves,
        0
    ));

    // Calling non-preserving f2 fails unless g0 is restored from saved local afterwards.
    let bad_call = [insn(0x10, Immediate::Index(2)), insn(0x0b, Immediate::None)];
    assert!(!function_preserves_global(
        &bad_call,
        1,
        &types,
        &types,
        &ci_index,
        &ci_targets,
        &noreturn,
        &preserves,
        0
    ));
    let ok_call_restored = [
        insn(0x23, Immediate::Index(0)),
        insn(0x21, Immediate::Index(0)),
        insn(0x10, Immediate::Index(2)),
        insn(0x20, Immediate::Index(0)),
        insn(0x24, Immediate::Index(0)),
        insn(0x0b, Immediate::None),
    ];
    assert!(function_preserves_global(
        &ok_call_restored,
        1,
        &types,
        &types,
        &ci_index,
        &ci_targets,
        &noreturn,
        &preserves,
        0
    ));
}

#[test]
fn tarjan_scc_orders_callees_before_callers_and_finds_cycles() {
    // 0 -> 1 -> 2, 1 <-> 3 (cycle), 4 -> 4 (self-loop), 3 -> 2
    let edges = vec![vec![1], vec![2, 3], vec![], vec![1, 2], vec![4]];
    let sccs = tarjan_scc(&edges);
    let pos = |u: usize| sccs.iter().position(|c| c.contains(&u)).unwrap();
    // Callees appear before callers in reverse topological order.
    assert!(pos(2) < pos(1));
    assert!(pos(1) < pos(0));
    // 1 and 3 form a 2-node SCC.
    let mut cycle = sccs[pos(1)].clone();
    cycle.sort_unstable();
    assert_eq!(cycle, vec![1, 3]);
    assert_eq!(sccs[pos(4)], vec![4]);
}

/// Minimal valid memory64 Wasm module with:
/// - 1 memory64 (min=1, max=4)
/// - g0 (i64 mut, preserved via save/restore -> register-passed `gv0`)
/// - g1 (i32 mut, written only with itself -> constant-folded out of `Ctx`)
/// - f0: non-growing loop with 2 loads (gets `if mf` in chunked64)
/// - f1: growing loop with `memory.grow` and 2 loads (must NOT get `if mf`)
fn sample_mem64_wasm() -> Vec<u8> {
    fn section(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![id];
        leb_u32(&mut out, payload.len() as u32);
        out.extend_from_slice(payload);
        out
    }
    fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    // Type section: 1 type () -> ()
    wasm.extend(section(1, &[1, 0x60, 0, 0]));
    // Function section: 2 functions of type 0
    wasm.extend(section(3, &[2, 0, 0]));
    // Memory section: 1 memory64, flags=5 (memory64 + max), min=1, max=4
    wasm.extend(section(5, &[1, 0x05, 1, 4]));
    // Global section: g0 = mut i64 0, g1 = mut i32 7
    wasm.extend(section(
        6,
        &[2, 0x7e, 1, 0x42, 0, 0x0b, 0x7f, 1, 0x41, 7, 0x0b],
    ));
    // Export section: "_start" -> func 0, "memory" -> mem 0
    let mut exp = vec![2];
    exp.push(6);
    exp.extend_from_slice(b"_start");
    exp.extend_from_slice(&[0x00, 0]);
    exp.push(6);
    exp.extend_from_slice(b"memory");
    exp.extend_from_slice(&[0x02, 0]);
    wasm.extend(section(7, &exp));

    // f0 body: 1 local i64; save g0, bump g0, loop with 2 i64.load, restore g0, set g1 = g1, call f1.
    let f0 = vec![
        1, 1, 0x7e, // 1 local: l0: i64
        0x23, 0, 0x21, 0, // l0 = g0
        0x23, 0, 0x42, 8, 0x7c, 0x24, 0, // g0 = g0 + 8
        0x03, 0x40, // loop (void)
        0x42, 0, 0x29, 0x03, 0, 0x1a, // drop (i64.load align=8 off=0 (0))
        0x42, 8, 0x29, 0x03, 0, 0x1a, // drop (i64.load align=8 off=0 (8))
        0x0b, // end loop
        0x20, 0, 0x24, 0, // g0 = l0
        0x23, 1, 0x24, 1, // g1 = g1 (constant-init)
        0x10, 1, // call f1
        0x0b,
    ];
    // f1 body: 0 locals; loop with memory.grow and 2 loads (must NOT specialize under `if mf`).
    let f1 = vec![
        0, // 0 locals
        0x03, 0x40, // loop (void)
        0x42, 0, 0x40, 0, 0x1a, // drop (memory.grow 0)
        0x42, 0, 0x29, 0x03, 0, 0x1a, // drop (i64.load 0)
        0x42, 8, 0x29, 0x03, 0, 0x1a, // drop (i64.load 8)
        0x0b, // end loop
        0x0b,
    ];
    let mut code = vec![2];
    leb_u32(&mut code, f0.len() as u32);
    code.extend_from_slice(&f0);
    leb_u32(&mut code, f1.len() as u32);
    code.extend_from_slice(&f1);
    wasm.extend(section(10, &code));
    wasm
}

#[test]
fn generate_emits_cap64_chunked_regions_and_global_analyses() {
    let wasm = sample_mem64_wasm();
    let rt = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("rt");
    let root = std::env::temp_dir().join(format!("wtime-aot-codegen-test-{}", std::process::id()));
    let flat_dir = root.join("flat");
    let chunk_dir = root.join("chunked");
    let _ = std::fs::remove_dir_all(&root);

    generate(&wasm, &flat_dir, "test-flat", &rt, "test.wasm", true).unwrap();
    let core_flat = std::fs::read_to_string(flat_dir.join("core/src/lib.rs")).unwrap();
    let fns_flat = std::fs::read_to_string(flat_dir.join("p0/src/f0.rs")).unwrap();
    assert!(core_flat.contains("pub const CAP64: usize = 262144;"));
    assert!(core_flat.contains("pub g0: i64,"));
    // g1 is proven constant (only written with itself), so omitted from Ctx.
    assert!(!core_flat.contains("pub g1:"));
    // g0 is preserved across all functions -> register-passed `mut gv0: i64`.
    assert!(fns_flat.contains("mut gv0: i64"));
    // Flat64 uses fixed-capacity m64f:: accesses.
    assert!(fns_flat.contains("m64f::l64::<CAP64>"));
    assert!(!fns_flat.contains("if mf {"));

    generate(&wasm, &chunk_dir, "test-chunked", &rt, "test.wasm", false).unwrap();
    let core_chunk = std::fs::read_to_string(chunk_dir.join("core/src/lib.rs")).unwrap();
    let fns_chunk = std::fs::read_to_string(chunk_dir.join("p0/src/f0.rs")).unwrap();
    assert!(!core_chunk.contains("CAP64"));
    // f0's non-growing loop specializes under `if mf { ... m64::fl64 ... } else { ... m64::l64 ... }`.
    let f0_idx = fns_chunk.find("pub fn f0<M>").unwrap();
    let f1_idx = fns_chunk.find("pub fn f1<M>").unwrap();
    let f0_src = &fns_chunk[f0_idx..f1_idx];
    let f1_src = &fns_chunk[f1_idx..];
    assert!(f0_src.contains("if mf {"));
    assert!(f0_src.contains("m64::fl64("));
    assert!(f0_src.contains("m64::l64("));
    // f1's loop executes `memory.grow`, so it must NOT specialize under `if mf`.
    assert!(!f1_src.contains("if mf {"));

    let _ = std::fs::remove_dir_all(&root);
    let _ = ValType::I32;
}

/// Minimal valid wtime-aot cdylib-style 32-bit Wasm module exercising:
/// - static funcref table (6 targets for `call_indirect` -> O(1) static table)
/// - mutable externref table (`table.get` / `table.set` / `ref.null` / `ref.is_null`)
/// - multi-value `(i32, i32)` return (`RetAbi::Pair32` -> `(u64, Option<Trap>)`)
/// - `br_table`
/// - global caching ROI + dirty-tracking spill elimination
/// - `Target::Cdylib` C-ABI generation
#[test]
fn generate_cdylib_emits_ci_table_scalarpair_and_dirty_tracking() {
    fn section(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![id];
        leb_u32(&mut out, payload.len() as u32);
        out.extend_from_slice(payload);
        out
    }
    fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    // Type section:
    // t0: (externref) -> ()          [main]
    // t1: (i32) -> (i32, i32)        [pair32 indirect targets]
    // t2: (i32) -> (i32)             [wtime:allocate]
    // t3: (externref, i32) -> (i32)  [wtime:host/1 import]
    wasm.extend(section(
        1,
        &[
            4, 0x60, 1, 0x6f, 0, // t0
            0x60, 1, 0x7f, 2, 0x7f, 0x7f, // t1
            0x60, 1, 0x7f, 1, 0x7f, // t2
            0x60, 2, 0x6f, 0x7f, 1, 0x7f, // t3
        ],
    ));
    // Import section: 1 import "wtime:host/1"."call_array_f32_array_f32" : t3
    let mut imp = vec![1];
    imp.push(b"wtime:host/1".len() as u8);
    imp.extend_from_slice(b"wtime:host/1");
    imp.push(24);
    imp.extend_from_slice(b"call_array_f32_array_f32");
    imp.extend_from_slice(&[0x00, 3]);
    wasm.extend(section(2, &imp));
    // Function section: f1(t0 main), f2..f6(t1 targets), f7(t2 allocate)
    wasm.extend(section(3, &[7, 0, 1, 1, 1, 1, 1, 2]));
    // Table section: table 0 = funcref min=8 max=8; table 1 = externref min=1 max=1
    wasm.extend(section(4, &[2, 0x70, 0x01, 8, 8, 0x6f, 0x01, 1, 1]));
    // Memory section: 1 fixed 32-bit memory min=1 max=1
    wasm.extend(section(5, &[1, 0x01, 1, 1]));
    // Global section: g0 = mut i32 0 (mutated by f2..f6), g1 = mut i32 0 (rarely read in f1)
    wasm.extend(section(
        6,
        &[2, 0x7f, 1, 0x41, 0, 0x0b, 0x7f, 1, 0x41, 0, 0x0b],
    ));
    // Export section: "main" -> f1, "wtime:allocate" -> f7, "wtime:memory" -> mem 0
    let mut exp = vec![3];
    exp.push(4);
    exp.extend_from_slice(b"main");
    exp.extend_from_slice(&[0x00, 1]);
    exp.push(b"wtime:allocate".len() as u8);
    exp.extend_from_slice(b"wtime:allocate");
    exp.extend_from_slice(&[0x00, 7]);
    exp.push(b"wtime:memory".len() as u8);
    exp.extend_from_slice(b"wtime:memory");
    exp.extend_from_slice(&[0x02, 0]);
    wasm.extend(section(7, &exp));
    // Element section: table 0 at offset 1 -> [f2, f3, f4, f5, f6] (5 targets => static table!)
    wasm.extend(section(9, &[1, 0x00, 0x41, 1, 0x0b, 5, 2, 3, 4, 5, 6]));

    // f1 (main): stores param externref in table 1, checks ref.is_null,
    // reads g1 once, calls call_indirect t1 twice (with br_table), calls import 0.
    let f1: Vec<u8> = vec![
        0, // 0 locals
        0x41, 0, 0x20, 0, 0x26, 1, // table.set 1 (0, p0)
        0x41, 0, 0x25, 1, 0xd1, 0x1a, // drop (ref.is_null (table.get 1 0))
        0xd0, 0x6f, 0xd1, 0x1a, // drop (ref.is_null (ref.null extern))
        0x23, 1, 0x10, 7, 0x1a, // drop (call f7 (global.get 1))
        0x02, 0x40, // block
        0x41, 0, 0x0e, 1, 0, 0,    // br_table [0] 0
        0x0b, // end
        0x41, 1, 0x41, 1, 0x11, 1, 0, 0x1a, 0x1a, // call_indirect t1 tbl 0
        0x41, 2, 0x41, 2, 0x11, 1, 0, 0x1a, 0x1a, // call_indirect t1 tbl 0
        0x41, 0, 0x25, 1, 0x41, 0, 0x10, 0, 0x1a, // call import0
        0x0b,
    ];
    // f2..f6: bump g0 and g1, return (p0, g0)
    let target_body = |k: u8| -> Vec<u8> {
        vec![
            0, 0x23, 0, 0x41, k, 0x6a, 0x24, 0, // g0 += k
            0x23, 1, 0x41, 1, 0x6a, 0x24, 1, // g1 += 1
            0x20, 0, 0x23, 0, // return (p0, g0)
            0x0b,
        ]
    };
    // f7 (wtime:allocate): return p0
    let f7: Vec<u8> = vec![0, 0x20, 0, 0x0b];
    let bodies = [
        f1,
        target_body(1),
        target_body(2),
        target_body(3),
        target_body(4),
        target_body(5),
        f7,
    ];
    let mut code = vec![bodies.len() as u8];
    for b in &bodies {
        leb_u32(&mut code, b.len() as u32);
        code.extend_from_slice(b);
    }
    wasm.extend(section(10, &code));

    let rt = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("rt");
    let root = std::env::temp_dir().join(format!("wtime-aot-cdylib-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    generate_target(
        &wasm,
        &root,
        "test-cdylib",
        &rt,
        "test.wasm",
        false,
        Target::Cdylib,
    )
    .unwrap();

    let lib_src = std::fs::read_to_string(root.join("src/lib.rs")).unwrap();
    let core_src = std::fs::read_to_string(root.join("core/src/lib.rs")).unwrap();
    let fns_src = std::fs::read_to_string(root.join("p0/src/f0.rs")).unwrap();
    // O(1) static fn-pointer table emitted for 5-target call_indirect
    assert!(lib_src.contains("static CI0_TBL: [Option<Ci0Fn>; 5]"));
    assert!(lib_src.contains("pub extern \"C\" fn wtime_aot_call_export"));
    // Externref table field emitted in Ctx (heap-allocated Box<[u64]>)
    assert!(core_src.contains("pub t1: Box<[u64]>,"));
    // ScalarPair & Pair32 return ABIs used for void / 2x32-bit pairs, R<i32> for i32
    assert!(fns_src.contains("-> Option<Trap>"));
    assert!(fns_src.contains("-> (u64, Option<Trap>)"));
    assert!(fns_src.contains("-> R<i32>"));
    // ROI check: f1 reads g1 once across 3 mutating calls, so g1 is NOT cached in f1
    let f1_start = fns_src.find("pub fn f1<M>").unwrap();
    let f2_start = fns_src.find("pub fn f2<M>").unwrap();
    let f1_src = &fns_src[f1_start..f2_start];
    assert!(!f1_src.contains("let mut gv1:"));
    assert!(f1_src.contains("ctx.g1"));

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(target_os = "linux")]
fn host_views_fixture() -> Vec<u8> {
    use crate::x64::tests_unit::{
        code_sec, enc_body, enc_str, export_sec, func_sec, section, type_sec, wasm_module,
    };
    let mut imports = vec![2];
    for (module, name) in [("env", "inspect"), ("squid:par", "dispatch")] {
        enc_str(&mut imports, module);
        enc_str(&mut imports, name);
        imports.extend([0, 0]);
    }
    let mut exports = vec![
        ("memory".to_owned(), 2, 0),
        ("squid:host_ro".into(), 2, 1),
        ("squid:host_rw".into(), 2, 2),
        ("squid:host_rw_second".into(), 2, 3),
        ("squid:host_ro_second".into(), 2, 4),
    ];
    // Wasm index 2 is the real four-argument worker installed in table slot 0.
    let mut bodies = vec![enc_body(&[], &[0x20, 0])];
    let mut add = |name: &str, body: &[u8]| {
        exports.push((name.into(), 0, bodies.len() as u32 + 2));
        bodies.push(enc_body(&[], body));
    };
    add("inspect", &[0x20, 0, 0x10, 0]);
    add("dispatch", &[0x20, 0, 0x10, 1]);
    // The host supplies dst/src offsets in mem0 words 0 and 1, and length as an argument.
    let offsets = [0x41, 0, 0x28, 2, 0, 0x41, 4, 0x28, 2, 0];
    for (dst, src) in [(0, 0), (0, 1), (0, 2), (2, 0), (2, 1), (2, 2), (3, 2)] {
        let mut op = offsets.to_vec();
        op.extend([0x20, 0, 0xfc, 10, dst, src, 0x20, 0]);
        add(&format!("copy{dst}{src}"), &op);
    }
    add(
        "fill",
        &[0x41, 0, 0x28, 2, 0, 0x41, 33, 0x20, 0, 0xfc, 11, 2, 0x20, 0],
    );
    // Write and read back 32 bits at the requested byte offset in RW.
    add(
        "scalar",
        &[
            0x20, 0, 0x41, 42, 0x36, 0x42, 2, 0, 0x20, 0, 0x28, 0x42, 2, 0,
        ],
    );
    add(
        "vector",
        &[
            0x20, 0, 0x41, 0, 0xfd, 0, 0x40, 1, 0, 0xfd, 11, 0x40, 2, 0, 0x20, 0, 0xfd, 0, 0x40, 2,
            0, 0xfd, 0x16, 15,
        ],
    );
    // Replace lane 3 with RO[1], store just that lane to RW, read it back.
    add(
        "lane",
        &[
            0x20, 0, 0x41, 1, 0x41, 0, 0xfd, 0, 0x40, 2, 0, 0xfd, 0x54, 0x40, 1, 0, 3, 0xfd, 0x58,
            0x40, 2, 0, 3, 0x20, 0, 0x2d, 0x40, 2, 0,
        ],
    );
    add("size", &[0x3f, 2]);
    for op in (1..=10).chain([0x5c, 0x5d]) {
        // Load from RO at argument + 1 and store all result lanes in RW.
        add(
            &format!("simd{op}"),
            &[
                0x41, 0, 0x20, 0, 0xfd, op, 0x40, 1, 1, 0xfd, 11, 0x40, 2, 0, 0x20, 0,
            ],
        );
    }
    // A worker reads a byte from RO, writes it to its own mem0 offset and returns it.
    let worker_index = bodies.len() as u32 + 2;
    bodies.push(enc_body(
        &[],
        &[
            0x20, 1, 0x20, 0, 0x2d, 0x40, 1, 0, 0x3a, 0, 0, 0x20, 1, 0x2d, 0, 0,
        ],
    ));
    let mut types = vec![0; bodies.len()];
    types[0] = 1;
    *types.last_mut().unwrap() = 1;
    let exports: Vec<_> = exports
        .iter()
        .map(|(n, k, i)| (n.as_str(), *k, *i))
        .collect();
    wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f; 4], &[0x7f])]),
        section(2, &imports),
        func_sec(&types),
        section(4, &[1, 0x70, 1, 2, 2]),
        section(5, &[5, 1, 1, 3, 1, 0, 1, 1, 0, 1, 1, 0, 1, 1, 0, 1]),
        export_sec(&exports),
        section(9, &[1, 0, 0x41, 0, 0x0b, 2, 2, worker_index as u8]),
        code_sec(&bodies),
    ])
}

#[cfg(target_os = "linux")]
#[test]
fn rust_host_views_native() {
    use std::{path::Path, process::Command};

    let root = crate::build::create_fresh_test_root("rust-host-views");
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let project = root.0.join("guest");
    let wasm = host_views_fixture();
    let generate = |target| {
        generate_target(
            &wasm,
            &project,
            "host-views",
            &manifest.join("rt"),
            "views.wasm",
            false,
            target,
        )
    };
    assert!(
        generate(Target::GooseBin)
            .unwrap_err()
            .contains("more than one memory")
    );
    generate(Target::Cdylib).unwrap();

    let run = |cmd: &mut Command| {
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{cmd:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| root.0.join("target"));
    let target = std::path::absolute(target).unwrap();
    run(Command::new(env!("CARGO"))
        .arg("build")
        .arg("--offline")
        .current_dir(&project)
        .env("CARGO_TARGET_DIR", &target)
        .env("RUSTFLAGS", "-Dwarnings"));
    let driver = root.0.join("driver");
    let cc = match crate::cgen::detect_cc_with_deadline("native", None, None) {
        Ok(cc) => cc,
        Err(err)
            if std::env::var_os("WTIME_AOT_REQUIRE_NATIVE_TESTS").is_some_and(|v| v == "1") =>
        {
            panic!("{err}")
        }
        Err(_) => return,
    };
    run(Command::new(&cc.cc_path)
        .arg(manifest.join("src/x64/tests_abi_faults/host_rw_driver.c"))
        .args(["-ldl", "-o"])
        .arg(&driver));
    run(Command::new(driver)
        .arg(target.join("debug/libhost_views.so"))
        .arg("rust"));
    let simd_driver = root.0.join("simd-driver");
    run(Command::new(cc.cc_path)
        .arg(manifest.join("src/codegen/host_views_driver.c"))
        .arg(target.join("debug/libhost_views.so"))
        .arg("-pthread")
        .arg("-o")
        .arg(&simd_driver));
    run(&mut Command::new(simd_driver));
}

#[test]
fn rust_host_view_admission() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, section, type_sec, wasm_module,
    };
    let root = crate::build::create_fresh_test_root("rust-view-admission");
    let reject =
        |roles: &[(&str, u8, u32)], extra: &[u8], code: &[u8], data: Option<&[u8]>, error: &str| {
            let mut memories = vec![3, 1, 1, 3];
            memories.extend(extra);
            memories.extend([1, 0, 1]);
            let mut sections = vec![
                type_sec(&[(&[], &[])]),
                func_sec(&[0]),
                section(5, &memories),
                export_sec(roles),
            ];
            if data.is_some() {
                sections.push(section(12, &[1]));
            }
            sections.push(code_sec(&[enc_body(&[], code)]));
            if let Some(data) = data {
                sections.push(section(11, data));
            }
            let err = generate_target(
                &wasm_module(&sections),
                &root.0,
                "reject",
                &root.0,
                "bad.wasm",
                false,
                Target::Cdylib,
            )
            .unwrap_err();
            assert!(err.contains(error), "{err}: expected {error}");
        };
    let roles = [("squid:host_ro", 2, 1), ("squid:host_rw_dst", 2, 2)];
    let valid = [1, 0, 1];
    let zeros = [0x41, 0, 0x41, 0, 0x41, 0];
    for tail in [&[0xfc, 10, 1, 2][..], &[0xfc, 10, 1, 0], &[0xfc, 11, 1]] {
        reject(
            &roles,
            &valid,
            &[zeros.as_slice(), tail].concat(),
            None,
            "cannot be mutated",
        );
    }
    for mem in [1, 2] {
        let error = if mem == 1 {
            "cannot be mutated"
        } else {
            "grow or initialize"
        };
        reject(&roles, &valid, &[0x41, 0, 0x40, mem, 0x1a], None, error);
        reject(
            &roles,
            &valid,
            &[zeros.as_slice(), &[0xfc, 8, 0, mem]].concat(),
            Some(&[1, 1, 1, 42]),
            error,
        );
        reject(
            &roles,
            &valid,
            &[],
            Some(&[1, 2, mem, 0x41, 0, 0x0b, 1, 42]),
            "active data",
        );
    }
    reject(
        &[roles[0], roles[1], ("squid:host_rw_conflict", 2, 1)],
        &valid,
        &[],
        None,
        "conflicting",
    );
    for extra in [&[0, 0][..], &[1, 1, 1], &[5, 0, 1], &[3, 0, 1]] {
        reject(&roles, extra, &[], None, "host memory");
    }
}
