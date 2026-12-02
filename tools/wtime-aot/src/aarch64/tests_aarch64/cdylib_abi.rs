use std::collections::BTreeMap;

use super::emulator::A64Vm;
use super::helpers::verify_disasm_aarch64;
use crate::aarch64::{A64CompileOptions, compile_wasm_to_aarch64_for_test};
use crate::x64::module::X64Target;

#[test]
fn aarch64_cdylib_abi8_full_18_exports_callbacks_reentry_globals_and_mem_grow() {
    use super::asm::{A64Asm, Cond, Reg};
    use crate::x64::tests_unit::{
        code_sec, enc_body, enc_str, export_sec, func_sec, leb_i32, leb_u32, section, type_sec,
        wasm_module,
    };

    // Module with:
    // - import 0: env::cb(i32) -> i32
    // - memory 0: min=1, max=4
    // - global 0: mut i32 = 100 (exported "g_mut", pinned!)
    // - global 1: immut i32 = -5 (exported "g_neg", folded negative i32 -> 32-bit zero-ext!)
    // - global 2: mut i64 = 0x1122_3344_5566_7788 (exported "g_i64")
    // - f1 ("wtime:allocate"): g0 += arg; return g0
    // - f2 ("wtime:reset"): g0 = arg; return arg + 1
    // - f3 ("wtime:finish_invocation"): return g0
    // - f4 ("call_cb"): g0 += 1; return env::cb(arg)
    // - f5 ("div_trap"): 100 / arg
    let mut imp = vec![1];
    enc_str(&mut imp, "env");
    enc_str(&mut imp, "cb");
    imp.push(0x00);
    leb_u32(&mut imp, 0);

    let mut globs = vec![3];
    globs.extend_from_slice(&[0x7f, 1, 0x41]);
    leb_i32(&mut globs, 100);
    globs.push(0x0b);
    globs.extend_from_slice(&[0x7f, 0, 0x41]);
    leb_i32(&mut globs, -5);
    globs.push(0x0b);
    globs.extend_from_slice(&[0x7e, 1, 0x42]);
    crate::x64::tests_unit::leb_i64(&mut globs, 0x1122_3344_5566_7788);
    globs.push(0x0b);

    let b1 = vec![0x23, 0, 0x20, 0, 0x6a, 0x24, 0, 0x23, 0];
    let b2 = vec![0x20, 0, 0x24, 0, 0x20, 0, 0x41, 1, 0x6a];
    let b3 = vec![0x23, 0];
    let b4 = vec![0x23, 0, 0x41, 1, 0x6a, 0x24, 0, 0x20, 0, 0x10, 0];
    let b5 = vec![0x41, 0xe4, 0x00, 0x20, 0, 0x6d];

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[], &[0x7f])]),
        section(2, &imp),
        func_sec(&[0, 0, 1, 0, 0]),
        section(5, &[1, 0x01, 1, 4]),
        section(6, &globs),
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("wtime:allocate", 0, 1),
            ("wtime:reset", 0, 2),
            ("wtime:finish_invocation", 0, 3),
            ("call_cb", 0, 4),
            ("div_trap", 0, 5),
            ("g_mut", 3, 0),
            ("g_neg", 3, 1),
            ("g_i64", 3, 2),
        ]),
        code_sec(&[
            enc_body(&[], &b1),
            enc_body(&[], &b2),
            enc_body(&[], &b3),
            enc_body(&[], &b4),
            enc_body(&[], &b5),
        ]),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            target: X64Target::Cdylib,
            optimize: true,
            jobs: 2,
            deadline: None,
            ..Default::default()
        },
    )
    .expect("aarch64 cdylib compile with host imports");
    verify_disasm_aarch64("a64_cdylib_abi8_full", &img.elf);

    let exp: BTreeMap<String, u64> = img.export_vaddrs.iter().cloned().collect();
    assert_eq!(
        exp.len(),
        crate::x64::runtime::EXPORT_NAMES.len(),
        "all wtime-aot cdylib ABI 8 exports must be present"
    );

    let mut vm = A64Vm::new(&img);
    let page = vm.alloc_seg(4096);
    let p0 = page;
    let p1 = page + 16;
    let p2 = page + 32;
    let p3 = page + 48;
    let sbuf = page + 128;

    // 1. abi_version == 1, import_count == 1, import_name(0) == ("env", "cb"), import_name(1) == 1
    vm.run_until_ret(exp["wtime_aot_abi_version"], 100).unwrap();
    assert_eq!(vm.x[0], 1);
    vm.run_until_ret(exp["wtime_aot_import_count"], 100)
        .unwrap();
    assert_eq!(vm.x[0], 1);

    vm.x[0] = 0;
    vm.x[1] = p0;
    vm.x[2] = p1;
    vm.x[3] = p2;
    vm.x[4] = p3;
    vm.run_until_ret(exp["wtime_aot_import_name"], 1000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    let mod_ptr = vm.read_u64(p0).unwrap();
    let mod_len = vm.read_u64(p1).unwrap() as usize;
    let name_ptr = vm.read_u64(p2).unwrap();
    let name_len = vm.read_u64(p3).unwrap() as usize;
    assert_eq!(vm.read_bytes(mod_ptr, mod_len).unwrap(), b"env");
    assert_eq!(vm.read_bytes(name_ptr, name_len).unwrap(), b"cb");
    vm.x[0] = 1;
    vm.run_until_ret(exp["wtime_aot_import_name"], 1000)
        .unwrap();
    assert_eq!(vm.x[0], 1);

    // 2. Build an executable AArch64 host callback in A64Vm that verifies `ActiveCall*` via
    //    `wtime_aot_active_mem_data`, `wtime_aot_active_get_global`, and reentrant `wtime_aot_active_allocate`!
    let cb_page = vm.alloc_seg(4096);
    let cb_scratch = page + 512;
    let gmut_name = page + 640;
    vm.write_bytes(gmut_name, b"g_mut").unwrap();
    let mut cb = A64Asm::new();
    let cb_fail = cb.new_label();
    let cb_ep = cb.new_label();
    // AAPCS64 args: X0=user, X1=ac, W2=imp_idx, X3=tok, X4=arg, X5=res_out
    cb.stp_x_pre(Reg::FP, Reg::LR, Reg::SP, -64);
    cb.stp_x(Reg::X19, Reg::X20, Reg::SP, 16);
    cb.stp_x(Reg::X21, Reg::X22, Reg::SP, 32);
    cb.mov_r(true, Reg::X19, Reg::X1); // ac
    cb.mov_r(true, Reg::X20, Reg::X4); // arg
    cb.mov_r(true, Reg::X21, Reg::X5); // res_out
    // (a) active_mem_data(ac, &mp, &ml) -> verify ml == 131072 (after mem_grow(1))
    cb.mov_r(true, Reg::X0, Reg::X19);
    cb.mov_imm64(Reg::X1, cb_scratch);
    cb.mov_imm64(Reg::X2, cb_scratch + 8);
    cb.mov_imm64(Reg::X9, exp["wtime_aot_active_mem_data"]);
    cb.blr(Reg::X9);
    cb.mov_imm64(Reg::X9, cb_scratch + 8);
    cb.ldr_uimm(true, Reg::X10, Reg::X9, 0);
    cb.mov_imm64(Reg::X11, 131072);
    cb.cmp_r(true, Reg::X10, Reg::X11);
    cb.b_cond(Cond::Ne, cb_fail);
    // (b) active_get_global(ac, "g_mut", 5, &gv, &gk) -> X22 = gv (must see 101 after call_cb's g0+=1!)
    cb.mov_r(true, Reg::X0, Reg::X19);
    cb.mov_imm64(Reg::X1, gmut_name);
    cb.mov_imm64(Reg::X2, 5);
    cb.mov_imm64(Reg::X3, cb_scratch + 16);
    cb.mov_imm64(Reg::X4, cb_scratch + 24);
    cb.mov_imm64(Reg::X9, exp["wtime_aot_active_get_global"]);
    cb.blr(Reg::X9);
    cb.cbnz(false, Reg::X0, cb_fail);
    cb.mov_imm64(Reg::X9, cb_scratch + 16);
    cb.ldr_uimm(true, Reg::X22, Reg::X9, 0);
    // (c) active_allocate(ac, 10, &ares, &atr) -> g0 becomes 111, ares == 111!
    cb.mov_r(true, Reg::X0, Reg::X19);
    cb.mov_imm32(Reg::X1, 10);
    cb.mov_imm64(Reg::X2, cb_scratch + 32);
    cb.mov_imm64(Reg::X3, cb_scratch + 40);
    cb.mov_imm64(Reg::X9, exp["wtime_aot_active_allocate"]);
    cb.blr(Reg::X9);
    cb.cbnz(false, Reg::X0, cb_fail);
    cb.mov_imm64(Reg::X9, cb_scratch + 32);
    cb.ldr_uimm(false, Reg::X10, Reg::X9, 0); // ares (111)
    // *res_out = arg * 2 + gv + ares
    cb.lsl_imm(true, Reg::X11, Reg::X20, 1);
    cb.add_r(true, Reg::X11, Reg::X11, Reg::X22);
    cb.add_r(true, Reg::X11, Reg::X11, Reg::X10);
    cb.str_uimm(true, Reg::X11, Reg::X21, 0);
    cb.movz(false, Reg::X0, 0, 0);
    cb.b(cb_ep);
    cb.bind(cb_fail);
    cb.mov_imm32(Reg::X0, 1);
    cb.bind(cb_ep);
    cb.ldp_x(Reg::X21, Reg::X22, Reg::SP, 32);
    cb.ldp_x(Reg::X19, Reg::X20, Reg::SP, 16);
    cb.ldp_x_post(Reg::FP, Reg::LR, Reg::SP, 64);
    cb.ret();
    cb.finish().unwrap();
    vm.write_bytes(cb_page, &cb.code).unwrap();

    // 3. wtime_aot_new with mem_limit_pages = 2 (PAGES, not bytes!)
    vm.x[0] = 0;
    vm.x[1] = cb_page;
    vm.x[2] = 2; // mem_limit_pages = 2
    vm.x[3] = p0;
    vm.run_until_ret(exp["wtime_aot_new"], 10_000_000).unwrap();
    let ctx = vm.x[0];
    assert_ne!(ctx, 0, "wtime_aot_new(limit=2 pages) failed");

    // 4. wtime_aot_mem_data & wtime_aot_mem_grow (respects mem_limit_pages=2!)
    vm.x[0] = ctx;
    vm.x[1] = p0;
    vm.x[2] = p1;
    vm.run_until_ret(exp["wtime_aot_mem_data"], 1000).unwrap();
    assert_ne!(vm.read_u64(p0).unwrap(), 0);
    assert_eq!(vm.read_u64(p1).unwrap(), 65536);

    vm.x[0] = ctx;
    vm.x[1] = 1;
    vm.run_until_ret(exp["wtime_aot_mem_grow"], 10_000).unwrap();
    assert_eq!(vm.x[0], 1);
    vm.x[0] = ctx;
    vm.x[1] = 1;
    vm.run_until_ret(exp["wtime_aot_mem_grow"], 10_000).unwrap();
    assert_eq!(
        vm.x[0],
        u64::MAX,
        "grow past mem_limit_pages=2 must return -1"
    );

    // 5. wtime_aot_get_global (folded negative i32 zero-ext, mutable i64) & wtime_aot_set_global
    vm.write_bytes(sbuf, b"g_neg").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 5;
    vm.x[3] = p0;
    vm.x[4] = p1;
    vm.run_until_ret(exp["wtime_aot_get_global"], 10_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    assert_eq!(vm.read_u64(p0).unwrap(), 0x0000_0000_ffff_fffb);
    assert_eq!(vm.read_bytes(p1, 1).unwrap()[0], 0);

    vm.write_bytes(sbuf, b"g_i64").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 5;
    vm.x[3] = 0xfeed_face_cafe_babe;
    vm.run_until_ret(exp["wtime_aot_set_global"], 10_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 5;
    vm.x[3] = p0;
    vm.x[4] = p1;
    vm.run_until_ret(exp["wtime_aot_get_global"], 10_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    assert_eq!(vm.read_u64(p0).unwrap(), 0xfeed_face_cafe_babe);
    assert_eq!(vm.read_bytes(p1, 1).unwrap()[0], 1);

    // 6. wtime_aot_call_export("call_cb", 5) -> host cb sees g_mut=101, calls active_allocate(10)->111, returns 5*2+101+111=222!
    vm.write_bytes(sbuf, b"call_cb").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 7;
    vm.x[3] = 5;
    vm.x[4] = p0;
    vm.x[5] = p1;
    vm.run_until_ret(exp["wtime_aot_call_export"], 10_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 0, "call_cb failed");
    assert_eq!(vm.read_u64(p0).unwrap(), 222);

    // 7. wtime_aot_call_allocate(9) -> 111+9 = 120; wtime_aot_call_reset(50) -> 51; wtime_aot_call_finish_invocation() -> 50
    vm.x[0] = ctx;
    vm.x[1] = 9;
    vm.x[2] = p0;
    vm.x[3] = p1;
    vm.run_until_ret(exp["wtime_aot_call_allocate"], 10_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    assert_eq!(
        u32::from_le_bytes(vm.read_bytes(p0, 4).unwrap().try_into().unwrap()),
        120
    );

    vm.x[0] = ctx;
    vm.x[1] = 50;
    vm.x[2] = p0;
    vm.x[3] = p1;
    vm.run_until_ret(exp["wtime_aot_call_reset"], 10_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    assert_eq!(
        u32::from_le_bytes(vm.read_bytes(p0, 4).unwrap().try_into().unwrap()),
        51
    );

    vm.x[0] = ctx;
    vm.x[1] = p0;
    vm.x[2] = p1;
    vm.run_until_ret(exp["wtime_aot_call_finish_invocation"], 10_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 0);
    assert_eq!(
        u32::from_le_bytes(vm.read_bytes(p0, 4).unwrap().try_into().unwrap()),
        50
    );

    // 8. Guest trap rc == 1, missing export rc == 3, wtime_aot_drop succeeds cleanly.
    vm.write_bytes(sbuf, b"div_trap").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 8;
    vm.x[3] = 0;
    vm.x[4] = p0;
    vm.x[5] = p1;
    vm.run_until_ret(exp["wtime_aot_call_export"], 10_000_000)
        .unwrap();
    assert_eq!(vm.x[0], 1, "div_trap(0) must return rc=1");
    assert_ne!(vm.read_bytes(p1, 1).unwrap()[0], 0);

    vm.write_bytes(sbuf, b"nope").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = sbuf;
    vm.x[2] = 4;
    vm.x[3] = 0;
    vm.x[4] = p0;
    vm.x[5] = p1;
    vm.run_until_ret(exp["wtime_aot_call_export"], 10_000)
        .unwrap();
    assert_eq!(vm.x[0], 3, "missing export must return rc=3");

    vm.x[0] = ctx;
    vm.run_until_ret(exp["wtime_aot_drop"], 10_000).unwrap();
}

#[test]
fn aarch64_cdylib_guard_pages_oob_grow_zero_mem_dead_load_and_chaining() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
    };

    // 1. Module with 1..3 pages, pinned mut global g0 = 10, SIMD D8..D15 clobber before OOB,
    //    dead coalesced OOB load, `memory.grow`, and `load_max_off`.
    let f_load32 = vec![0x20, 0, 0x28, 0x02, 0x00];
    let mut f_load_max = vec![0x20, 0, 0x28, 0x02];
    leb_u32(&mut f_load_max, u32::MAX);
    let mut f_store32 = vec![0x20, 0, 0x41];
    leb_i32(&mut f_store32, 0x1234_5678);
    f_store32.extend_from_slice(&[0x36, 0x02, 0x00, 0x41, 1]);
    let mut f_dead_oob = vec![0x20, 0, 0x28, 0x02, 0x00, 0x20, 0, 0x28, 0x02];
    leb_u32(&mut f_dead_oob, 100_000);
    f_dead_oob.push(0x1a);
    let f_grow = vec![0x20, 0, 0x40, 0x00];
    // Mutate pinned global g0 = 999 and saturate 10 live f64 locals (forcing V8..V15 use) before OOB!
    let mut f_simd_oob = vec![0x41];
    leb_i32(&mut f_simd_oob, 999);
    f_simd_oob.extend_from_slice(&[0x24, 0]);
    for k in 0u8..10 {
        f_simd_oob.push(0x44);
        f_simd_oob.extend_from_slice(&((k as f64) + 1.5).to_bits().to_le_bytes());
        f_simd_oob.extend_from_slice(&[0x21, k + 1]);
    }
    f_simd_oob.extend_from_slice(&[0x20, 0, 0x28, 0x02, 0x00]); // OOB load!
    // Use the f64 locals after the load so they stay live across the faulting load (allocated to V8..V15)!
    f_simd_oob.extend_from_slice(&[0x20, 1]);
    for k in 1u8..10 {
        f_simd_oob.extend_from_slice(&[0x20, k + 1, 0xa0]); // f64.add
    }
    f_simd_oob.extend_from_slice(&[0xaa, 0x6a]); // i32.trunc_f64_s + load result

    let glob_sec = vec![1, 0x7f, 1, 0x41, 10, 0x0b];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0, 0, 0]),
        section(5, &[1, 0x01, 1, 3]), // min 1, max 3
        section(6, &glob_sec),
        export_sec(&[
            ("load32", 0, 0),
            ("load_max_off", 0, 1),
            ("store32", 0, 2),
            ("dead_oob", 0, 3),
            ("grow", 0, 4),
            ("simd_oob", 0, 5),
            ("g0", 3, 0),
        ]),
        code_sec(&[
            enc_body(&[], &f_load32),
            enc_body(&[], &f_load_max),
            enc_body(&[], &f_store32),
            enc_body(&[], &f_dead_oob),
            enc_body(&[], &f_grow),
            enc_body(&[(10, 0x7c)], &f_simd_oob),
        ]),
    ]);

    let img_def = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            guard_pages: false,
            ..Default::default()
        },
    )
    .unwrap();
    let img_gp = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            guard_pages: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_cdylib_guard_pages", &img_gp.elf);

    // Check DT_FLAGS_1 = DF_1_NODELETE presence only when `--guard-pages` is enabled.
    let has_nodelete = |elf: &[u8]| -> bool {
        let e_phoff = u64::from_le_bytes(elf[32..40].try_into().unwrap()) as usize;
        let e_phentsize = u16::from_le_bytes(elf[54..56].try_into().unwrap()) as usize;
        let e_phnum = u16::from_le_bytes(elf[56..58].try_into().unwrap()) as usize;
        for i in 0..e_phnum {
            let off = e_phoff + i * e_phentsize;
            let p_type = u32::from_le_bytes(elf[off..off + 4].try_into().unwrap());
            if p_type == 2 {
                let d_off = u64::from_le_bytes(elf[off + 8..off + 16].try_into().unwrap()) as usize;
                let d_sz = u64::from_le_bytes(elf[off + 32..off + 40].try_into().unwrap()) as usize;
                let mut cur = d_off;
                while cur + 16 <= d_off + d_sz {
                    let tag = u64::from_le_bytes(elf[cur..cur + 8].try_into().unwrap());
                    let val = u64::from_le_bytes(elf[cur + 8..cur + 16].try_into().unwrap());
                    if tag == 0 {
                        break;
                    }
                    if tag == 0x6fff_fffb && (val & 0x8) != 0 {
                        return true;
                    }
                    cur += 16;
                }
            }
        }
        false
    };
    assert!(!has_nodelete(&img_def.elf));
    assert!(has_nodelete(&img_gp.elf));

    // Execute in A64Vm with a pre-installed host handler sentinel to verify oldact capture & recovery!
    let mut vm = A64Vm::new(&img_gp);
    let mock_host_handler: u64 = 0x7777_8888_1234_5678;
    vm.sigsegv_action[0..8].copy_from_slice(&mock_host_handler.to_le_bytes());
    vm.sigsegv_handler = Some(mock_host_handler);
    let exp: std::collections::HashMap<&str, u64> = img_gp
        .export_vaddrs
        .iter()
        .map(|(n, a)| (n.as_str(), *a))
        .collect();
    let scratch = vm.alloc_seg(4096);
    let trap_ptr = scratch;
    let res_ptr = scratch + 16;
    let name_buf = scratch + 64;

    // wtime_aot_new(0, 0, 0, trap_ptr)
    vm.x[0] = 0;
    vm.x[1] = 0;
    vm.x[2] = 0;
    vm.x[3] = trap_ptr;
    vm.run_until_ret(exp["wtime_aot_new"], 200_000).unwrap();
    let ctx = vm.x[0];
    assert_ne!(ctx, 0, "aarch64 guard-pages wtime_aot_new must succeed");
    assert_ne!(
        vm.sigsegv_handler,
        Some(mock_host_handler),
        "wtime_aot_new must install its SIGSEGV handler"
    );
    // Verify GuardState saved `mock_host_handler` at `guard_state_vaddr + 8` and state == 2!
    let gs_seg = vm
        .segs
        .iter()
        .find(|(va, len, _)| *va > img_gp.text_vaddr && *len >= 176)
        .expect("RW PT_LOAD 2 GuardState segment mapped");
    let gs_state = u64::from_le_bytes(gs_seg.2[112..120].try_into().unwrap());
    let gs_prev = u64::from_le_bytes(gs_seg.2[120..128].try_into().unwrap());
    assert_eq!(gs_state, 2, "GuardState.install_state must be 2");
    assert_eq!(
        gs_prev, mock_host_handler,
        "GuardState.prev_sa.sa_handler must capture prior host handler"
    );

    let call = |vm: &mut A64Vm, name: &str, arg: u64| -> (u32, u64, u8) {
        vm.write_bytes(name_buf, name.as_bytes()).unwrap();
        vm.write_bytes(res_ptr, &0xdead_beef_cafe_babeu64.to_le_bytes())
            .unwrap();
        vm.write_bytes(trap_ptr, &[0u8]).unwrap();
        vm.x[0] = ctx;
        vm.x[1] = name_buf;
        vm.x[2] = name.len() as u64;
        vm.x[3] = arg;
        vm.x[4] = res_ptr;
        vm.x[5] = trap_ptr;
        vm.run_until_ret(exp["wtime_aot_call_export"], 500_000)
            .unwrap();
        let rc = vm.x[0] as u32;
        let res = vm.read_u64(res_ptr).unwrap();
        let tr = vm.read_bytes(trap_ptr, 1).unwrap()[0];
        (rc, res, tr)
    };

    // In-bounds store & load
    assert_eq!(call(&mut vm, "store32", 0), (0, 1, 0));
    assert_eq!(call(&mut vm, "load32", 0), (0, 0x1234_5678, 0));

    // Guard-page OOB at 65536, u32::MAX, load_max_off(u32::MAX), dead_oob(0) -> TRAP_OOB (2)!
    assert_eq!(call(&mut vm, "load32", 65536).2, 2);
    assert_eq!(call(&mut vm, "load32", u64::from(u32::MAX)).2, 2);
    assert_eq!(call(&mut vm, "load_max_off", u64::from(u32::MAX)).2, 2);
    assert_eq!(call(&mut vm, "dead_oob", 0).2, 2);

    // Seed AAPCS64 callee-saved D8..D15 sentinels and verify guard-page OOB preserves EVERY bit + syncs pinned global!
    let mut d_sentinels = [[0u8; 16]; 8];
    for (i, slot) in d_sentinels.iter_mut().enumerate() {
        let pat = 0x1122_3344_5566_7700u64 + (i as u64);
        slot[0..8].copy_from_slice(&pat.to_le_bytes());
        vm.v[8 + i] = *slot;
    }
    let (rc, _, tr) = call(&mut vm, "simd_oob", 65536);
    assert_eq!((rc, tr), (1, 2), "simd_oob(65536) must trap TRAP_OOB");
    for (i, sentinel) in d_sentinels.iter().enumerate() {
        assert_eq!(
            vm.v[8 + i][0..8],
            sentinel[0..8],
            "AAPCS64 callee-saved D{} clobbered across guard-page OOB unwind!",
            8 + i
        );
    }
    // Check pinned global g0 synced to 999!
    vm.write_bytes(name_buf, b"g0").unwrap();
    vm.x[0] = ctx;
    vm.x[1] = name_buf;
    vm.x[2] = 2;
    vm.x[3] = res_ptr;
    vm.x[4] = trap_ptr;
    vm.run_until_ret(exp["wtime_aot_get_global"], 100_000)
        .unwrap();
    assert_eq!(vm.x[0] as u32, 0);
    assert_eq!(vm.read_u64(res_ptr).unwrap(), 999);

    // memory.grow(1) -> 65536 succeeds, 131072 traps!
    assert_eq!(call(&mut vm, "grow", 1), (0, 1, 0));
    assert_eq!(call(&mut vm, "store32", 65536), (0, 1, 0));
    assert_eq!(call(&mut vm, "load32", 65536), (0, 0x1234_5678, 0));
    assert_eq!(call(&mut vm, "load32", 131072).2, 2);

    // wtime_aot_drop
    vm.x[0] = ctx;
    vm.run_until_ret(exp["wtime_aot_drop"], 200_000).unwrap();

    // 2. `(memory 0 0)` with `--guard-pages` on AArch64!
    let wasm_zero = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 0x01, 0, 0]),
        export_sec(&[("z_load", 0, 0)]),
        code_sec(&[enc_body(&[], &[0x20, 0, 0x28, 0x02, 0x00])]),
    ]);
    let img_z = compile_wasm_to_aarch64_for_test(
        &wasm_zero,
        &A64CompileOptions {
            guard_pages: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_cdylib_guard_pages_zero_mem", &img_z.elf);
    let mut vmz = A64Vm::new(&img_z);
    let expz: std::collections::HashMap<&str, u64> = img_z
        .export_vaddrs
        .iter()
        .map(|(n, a)| (n.as_str(), *a))
        .collect();
    let sz = vmz.alloc_seg(4096);
    vmz.x[0] = 0;
    vmz.x[1] = 0;
    vmz.x[2] = 0;
    vmz.x[3] = sz;
    vmz.run_until_ret(expz["wtime_aot_new"], 200_000).unwrap();
    let ctxz = vmz.x[0];
    assert_ne!(ctxz, 0);
    vmz.write_bytes(sz + 64, b"z_load").unwrap();
    vmz.x[0] = ctxz;
    vmz.x[1] = sz + 64;
    vmz.x[2] = 6;
    vmz.x[3] = 0;
    vmz.x[4] = sz + 16;
    vmz.x[5] = sz;
    vmz.run_until_ret(expz["wtime_aot_call_export"], 200_000)
        .unwrap();
    assert_eq!(vmz.x[0] as u32, 1);
    assert_eq!(vmz.read_bytes(sz, 1).unwrap()[0], 2);
}

#[test]
fn aarch64_pure_worker_export_disasm_and_symbols() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, section, type_sec, wasm_module,
    };
    let table_p = vec![1, 0x70, 0x01, 2, 2];
    let elem_p = vec![1, 0x00, 0x41, 0, 0x0b, 2, 0, 1];
    // f0: (i32×4)->i32 => a + b + c + d
    let f0 = vec![0x20, 0, 0x20, 1, 0x6a, 0x20, 2, 0x6a, 0x20, 3, 0x6a];
    // f1: (i64×4)->i64 => a + b + c + d
    let f1 = vec![0x20, 0, 0x20, 1, 0x7c, 0x20, 2, 0x7c, 0x20, 3, 0x7c];
    let wasm = wasm_module(&[
        type_sec(&[
            (&[0x7f, 0x7f, 0x7f, 0x7f], &[0x7f]),
            (&[0x7e, 0x7e, 0x7e, 0x7e], &[0x7e]),
        ]),
        func_sec(&[0, 1]),
        section(4, &table_p),
        section(5, &[1, 1, 1, 2]),
        export_sec(&[("memory", 2, 0)]),
        section(9, &elem_p),
        code_sec(&[enc_body(&[], &f0), enc_body(&[], &f1)]),
    ]);
    for guard_pages in [false, true] {
        let img = compile_wasm_to_aarch64_for_test(
            &wasm,
            &A64CompileOptions {
                target: X64Target::Cdylib,
                optimize: true,
                guard_pages,
                ..Default::default()
            },
        )
        .expect("aarch64 pure worker cdylib compile failed");
        assert!(
            img.export_vaddrs
                .iter()
                .any(|(name, _)| name == "wtime_aot_call_pure_worker"),
            "missing wtime_aot_call_pure_worker export (guard_pages={guard_pages})"
        );
        verify_disasm_aarch64(
            if guard_pages {
                "a64_pure_worker_guard"
            } else {
                "a64_pure_worker_noguard"
            },
            &img.elf,
        );
    }
}
