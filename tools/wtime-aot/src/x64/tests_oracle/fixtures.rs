use crate::x64::tests_unit::{
    code_sec, enc_body, export_sec, func_sec, leb_i32, leb_i64, leb_u32, section, type_sec,
    wasm_module,
};

/// Shared Wasm 3.0 `wide-arithmetic` (`0xfc13..=0xfc16`) test module for x64 and AArch64 oracles.
pub(crate) fn build_wide_arithmetic_test_wasm() -> Vec<u8> {
    let mut b_add = Vec::new();
    // Mixes multiple i64.add128 cases: (arg, 0) + (arg, 1), (-1, arg) + (1, -1), (u64::MAX, -1) + (arg, 0)
    // local 0: arg, local 1: lo, local 2: hi, local 3: acc
    // Case 1: dynamic carry
    b_add.extend_from_slice(&[
        0x20, 0, // a_lo = arg
        0x20, 0, 0x42, 7, 0x7c, // a_hi = arg + 7
        0x42, 0x7f, // b_lo = -1 (0xffff...)
        0x42, 1, // b_hi = 1
        0xfc, 0x13, // i64.add128 -> (lo, hi)
        0x21, 2, 0x21, 1, // hi, lo
        0x20, 1, 0x20, 2, 0x42, 13, 0x89, 0x85, // lo ^ rotl(hi, 13)
        0x21, 3,
    ]);
    // Case 2: constant-folded carry cascade (-1, -1) + (1, 0) = (0, 0)
    b_add.extend_from_slice(&[
        0x42, 0x7f, 0x42, 0x7f, 0x42, 1, 0x42, 0, 0xfc, 0x13, 0x21, 2, 0x21, 1, 0x20, 3, 0x20, 1,
        0x85, 0x20, 2, 0x7c, 0x21, 3,
    ]);
    // Case 3: dynamic (arg, arg ^ -1) + (arg * 3, arg >> 1)
    b_add.extend_from_slice(&[
        0x20, 0, 0x20, 0, 0x42, 0x7f, 0x85, 0x20, 0, 0x42, 3, 0x7e, 0x20, 0, 0x42, 1, 0x87, 0xfc,
        0x13, 0x21, 2, 0x21, 1, 0x20, 3, 0x20, 1, 0x7c, 0x20, 2, 0x42, 7, 0x89, 0x85,
    ]);

    let mut b_sub = Vec::new();
    // Case 1: dynamic borrow (arg, 0) - (-1, 1)
    b_sub.extend_from_slice(&[
        0x20, 0, 0x42, 0, 0x42, 0x7f, 0x42, 1, 0xfc, 0x14, 0x21, 2, 0x21, 1, 0x20, 1, 0x20, 2,
        0x42, 17, 0x89, 0x85, 0x21, 3,
    ]);
    // Case 2: (0, 0) - (1, 0) = (-1, -1)
    b_sub.extend_from_slice(&[
        0x42, 0, 0x42, 0, 0x42, 1, 0x42, 0, 0xfc, 0x14, 0x21, 2, 0x21, 1, 0x20, 3, 0x20, 1, 0x85,
        0x20, 2, 0x7c, 0x21, 3,
    ]);
    // Case 3: (arg, arg) - (arg + 1, 0) -> borrows whenever arg != u64::MAX
    b_sub.extend_from_slice(&[
        0x20, 0, 0x20, 0, 0x20, 0, 0x42, 1, 0x7c, 0x42, 0, 0xfc, 0x14, 0x21, 2, 0x21, 1, 0x20, 3,
        0x20, 1, 0x7c, 0x20, 2, 0x42, 11, 0x89, 0x85,
    ]);

    // Loop stressing RAX/RDX clobber preservation across `i64.mul_wide_s` (0xfc15) and `i64.mul_wide_u` (0xfc16)
    let make_mul_wide = |sub_op: u8| -> Vec<u8> {
        // locals: 0=arg, 1=i(i32), 2=acc(i64), 3=a(i64), 4=b(i64), 5=lo(i64), 6=hi(i64)
        let mut b = vec![
            0x20, 0, 0x21, 3, // a = arg
            0x20, 0, 0x42, 0x7f, 0x85, 0x21, 4, // b = ~arg
            0x41, 0, 0x21, 1, // i = 0
            0x42, 0, 0x21, 2, // acc = 0
            0x03, 0x40, // loop
            0x20, 3, 0x20, 4, 0xfc, sub_op, // mul_wide -> (lo, hi)
            0x21, 6, 0x21, 5, // hi, lo
            0x20, 2, 0x20, 5, 0x7c, 0x20, 6, 0x42, 19, 0x89, 0x85, 0x21,
            2, // acc = (acc+lo) ^ rotl(hi, 19)
            // Keep a and b live across mul_wide and update them
            0x20, 3, 0x42, 0x93, 0x05, 0x7c, 0x21, 3, // a += 659
            0x20, 4, 0x42, 0x7f, 0x7e, 0x42, 5, 0x7c, 0x21, 4, // b = -b + 5
            0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x41, 8, 0x49, 0x0d,
            0,    // i += 1; br_if 0 (i <u 8)
            0x0b, // end loop
            // Also test exact i64::MIN * -1 constant & dynamic path
            0x20, 0, 0x42, 0x7f, 0xfc, sub_op, 0x21, 6, 0x21, 5, 0x20, 2, 0x20, 5, 0x85, 0x20, 6,
            0x42, 5, 0x89, 0x7c,
        ];
        // Constant-fold check: i64::MIN * -1
        b.push(0x42);
        leb_i64(&mut b, i64::MIN);
        b.extend_from_slice(&[0x42, 0x7f, 0xfc, sub_op, 0x21, 6, 0x21, 5]);
        b.extend_from_slice(&[0x20, 5, 0x85, 0x20, 6, 0x7c]);
        b
    };

    wasm_module(&[
        type_sec(&[(&[0x7e], &[0x7e])]),
        func_sec(&[0, 0, 0, 0]),
        export_sec(&[
            ("add128", 0, 0),
            ("sub128", 0, 1),
            ("mul_wide_s", 0, 2),
            ("mul_wide_u", 0, 3),
        ]),
        code_sec(&[
            enc_body(&[(3, 0x7e)], &b_add),
            enc_body(&[(3, 0x7e)], &b_sub),
            enc_body(&[(1, 0x7f), (5, 0x7e)], &make_mul_wide(0x15)),
            enc_body(&[(1, 0x7f), (5, 0x7e)], &make_mul_wide(0x16)),
        ]),
    ])
}

/// Shared Wasm 3.0 `multi-memory` (mem 0: mem32, mem 1: mem32, mem 2: mem64) test module.
pub(crate) fn build_multi_memory_test_wasm() -> Vec<u8> {
    // 3 memories:
    //   mem 0: i32, min=1, max=3 (flags=0x01)
    //   mem 1: i32, min=1, max=3 (flags=0x01)
    //   mem 2: i64, min=1, max=3 (flags=0x05)
    let mem_sec = section(5, &[3, 0x01, 1, 3, 0x01, 1, 3, 0x05, 1, 3]);

    // Active data segments for mem 0 (off 0), mem 1 (off 16), mem 2 (off 32, i64 offset!).
    let mut data_payload = vec![3];
    // seg 0: active mem 0 (flags=0), off=i32(0), "MEM0-INIT-DATA!!"
    let s0 = b"MEM0-INIT-DATA!!";
    data_payload.extend_from_slice(&[0x00, 0x41, 0, 0x0b, s0.len() as u8]);
    data_payload.extend_from_slice(s0);
    // seg 1: active mem 1 (flags=2, mem_idx=1), off=i32(16), "MEM1-HELLO-WORLD"
    let s1 = b"MEM1-HELLO-WORLD";
    data_payload.extend_from_slice(&[0x02, 1, 0x41, 16, 0x0b, s1.len() as u8]);
    data_payload.extend_from_slice(s1);
    // seg 2: active mem 2 (flags=2, mem_idx=2), off=i64(32), "MEM2-64BIT-WASM!"
    let s2 = b"MEM2-64BIT-WASM!";
    data_payload.extend_from_slice(&[0x02, 2, 0x42, 32, 0x0b, s2.len() as u8]);
    data_payload.extend_from_slice(s2);

    // f0: check_init(arg: i32) -> i64
    // Loads i64 from mem0[0], mem1[16], mem2[32] (memarg flags = 0x40 | align, mem_idx, offset)
    let f0 = vec![
        0x41, 0, 0x29, 0x03, 0, // i64.load mem0 off=0
        0x41, 16, 0x29, 0x43, 1, 0, // i64.load mem1 off=0
        0x85, 0x42, 32, 0x29, 0x43, 2, 0, // i64.load mem2 off=0
        0x7c, 0x20, 0, 0xad, 0x85,
    ];

    // f1: rw_and_simd(arg: i32) -> i64
    // Stores i32/i64/v128 and v128.load32_lane / store32_lane on mem 1 and mem 2; checks isolation from mem 0.
    let f1 = vec![
        // mem1[128] = arg (i32); mem1[136] = i64(arg)*7
        0x41, 128, 0x01, 0x20, 0, 0x36, 0x42, 1, 0, // i32.store mem1 addr=128
        0x41, 136, 0x01, 0x20, 0, 0xac, 0x42, 7, 0x7e, 0x37, 0x43, 1,
        0, // i64.store mem1 addr=136
        // mem2[256] = v128.splat(arg)
        0x42, 0x80, 0x02, 0x20, 0, 0xfd, 0x11, 0xfd, 0x0b, 0x40, 2,
        0, // v128.store mem2 addr=256
        // v128.load32_lane lane 2 from mem1[128] into mem2[256], then store32_lane lane 2 into mem2[288]
        0x42, 0x80, 0x02, 0xfd, 0x00, 0x40, 2, 0, // load v128 from mem2[256]
        0x21, 1, // local 1 (v128)
        0x41, 128, 0x01, 0x20, 1, 0xfd, 0x56, 0x42, 1, 0, 2, // v128.load32_lane mem1 lane=2
        0x21, 1, 0x42, 0xa0, 0x02, 0x20, 1, 0xfd, 0x5a, 0x42, 2, 0,
        2, // v128.store32_lane mem2 addr=288 lane=2
        // Read back mem1[136] ^ extend_u(mem2[288]) ^ mem0[0]
        0x41, 136, 0x01, 0x29, 0x43, 1, 0, 0x42, 0xa0, 0x02, 0x28, 0x42, 2, 0, 0xad, 0x85, 0x41, 0,
        0x29, 0x03, 0, 0x85,
    ];

    // f2: grow_and_bulk(arg: i32) -> i64
    // Tests memory.size 1/2, memory.grow 1/2 (ok & fail), memory.fill 1/2, cross-memory copy 1->0, 0->2, 2->1, overlap 1->1
    let f2 = vec![
        // old1 = memory.grow 1 (1) -> 1; size1 = memory.size 1 -> 2; fail1 = memory.grow 1 (5) -> -1
        0x41, 1, 0x40, 1, 0xad, // old1
        0x3f, 1, 0xad, 0x42, 4, 0x86, 0x84, // | (size1 << 4)
        0x41, 5, 0x40, 1, 0x41, 0x7f, 0x46, 0xad, 0x42, 8, 0x86,
        0x84, // | ((fail1 == -1) << 8)
        // old2 = memory.grow 2 (i64 1) -> 1; size2 = memory.size 2 -> 2; fail2 = memory.grow 2 (i64 5) -> -1
        0x42, 1, 0x40, 2, 0x42, 12, 0x86, 0x84, 0x3f, 2, 0x42, 16, 0x86, 0x84, 0x42, 5, 0x40, 2,
        0x42, 0x7f, 0x51, 0xad, 0x42, 20, 0x86, 0x84, 0x21, 1, // local 1 (i64 acc)
        // Fill mem1[65536..+64] with (arg & 0xff)
        0x41, 0x80, 0x80, 0x04, 0x20, 0, 0x41, 64, 0xfc, 0x0b, 1,
        // Copy mem1[65536..+32] -> mem0[256..+32] (dst=0, src=1)
        0x41, 0x80, 0x02, 0x41, 0x80, 0x80, 0x04, 0x41, 32, 0xfc, 0x0a, 0, 1,
        // Copy mem0[0..+16] -> mem2[65536..+16] (dst=2 [i64], src=0 [i32], len [i32])
        0x42, 0x80, 0x80, 0x04, 0x41, 0, 0x41, 16, 0xfc, 0x0a, 2, 0,
        // Copy mem2[65536..+16] -> mem1[65600..+16] (dst=1 [i32], src=2 [i64], len [i32])
        0x41, 0xc0, 0x80, 0x04, 0x42, 0x80, 0x80, 0x04, 0x41, 16, 0xfc, 0x0a, 1, 2,
        // Backward overlapping copy on mem1: mem1[65604..+12] <- mem1[65600..+12]
        0x41, 0xc4, 0x80, 0x04, 0x41, 0xc0, 0x80, 0x04, 0x41, 12, 0xfc, 0x0a, 1, 1,
        // Read back mem1[65604] and mem0[256] into acc
        0x20, 1, 0x41, 0xc4, 0x80, 0x04, 0x29, 0x43, 1, 0, 0x85, 0x41, 0x80, 0x02, 0x29, 0x03, 0,
        0x7c,
    ];

    // f3: oob_mem1(addr: i32) -> i32
    let f3 = vec![0x20, 0, 0x28, 0x42, 1, 0];

    // f4: oob_copy12(len: i32) -> i32 (copies from mem1[65530..+len] -> mem2[0..+len])
    let f4 = vec![
        0x42, 0, 0x41, 0xfa, 0xff, 0x03, 0x20, 0, 0xfc, 0x0a, 2, 1, 0x41, 1,
    ];

    wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7e]), (&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 1, 1]),
        mem_sec,
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("check_init", 0, 0),
            ("rw_and_simd", 0, 1),
            ("grow_and_bulk", 0, 2),
            ("oob_mem1", 0, 3),
            ("oob_copy12", 0, 4),
        ]),
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[(1, 0x7b)], &f1),
            enc_body(&[(1, 0x7e)], &f2),
            enc_body(&[], &f3),
            enc_body(&[], &f4),
        ]),
        section(11, &data_payload),
    ])
}

/// Shared Wasm 3.0 `exception_handling` (`try_table`, `throw`, `throw_ref`, `exnref`) test module.
pub(crate) fn build_exception_handling_test_wasm() -> Vec<u8> {
    // Types:
    //   0: () -> ()                   (tag 0)
    //   1: (i32) -> ()                (tag 1)
    //   2: (i32, i64, f64, v128) -> () (tag 2)
    //   3: (i32) -> (i32)             (callees)
    //   4: (i32) -> (i64)             (dispatch export)
    //   5: () -> (i32, i64, f64, v128) (block type for catch 2)
    //   6: () -> (i32, exnref)        (block type for catch_ref 1)
    //   7: () -> (exnref)             (block type for catch_all_ref)
    //   8: (i32) -> (i32)             (same as 3; reuse 3)
    let types = type_sec(&[
        (&[], &[]),
        (&[0x7f], &[]),
        (&[0x7f, 0x7e, 0x7c, 0x7b], &[]),
        (&[0x7f], &[0x7f]),
        (&[0x7f], &[0x7e]),
        (&[], &[0x7f, 0x7e, 0x7c, 0x7b]),
        (&[], &[0x7f, 0x69]),
        (&[], &[0x69]),
    ]);
    // Tag section (id=13): 3 tags referencing type 0, 1, 2
    let tag_sec = section(13, &[3, 0x00, 0, 0x00, 1, 0x00, 2]);
    // Table 0: funcref, min=2, max=2; elem [0, 1] -> [f0 (f_throw_tag1), f1 (f_throw_tag2)]
    let tbl_sec = section(4, &[1, 0x70, 0x01, 2, 2]);
    let elem_sec = section(9, &[1, 0x00, 0x41, 0, 0x0b, 2, 0, 1]);

    // f0: f_throw_tag1(x: i32) -> i32: if x < 0 { throw 1 (x * 10) } else { x + 1 }
    let f0 = vec![
        0x20, 0, 0x41, 0, 0x48, // x <s 0
        0x04, 0x40, 0x20, 0, 0x41, 10, 0x6c, 0x08, 1, // throw 1 (x * 10)
        0x0b, 0x20, 0, 0x41, 1, 0x6a,
    ];
    // f1: f_throw_tag2(x: i32) -> i32: throws tag 2 (x, i64(x)*1000, f64(x)+0.5, i32x4.splat(x^0x55))
    let mut f1 = vec![
        0x20, 0, // i32: x
        0x20, 0, 0xac, 0x42, 0xe8, 0x07, 0x7e, // i64: x * 1000
        0x20, 0, 0xb7, // f64.convert_i32_s(x)
        0x44,
    ];
    f1.extend_from_slice(&0.5f64.to_le_bytes());
    f1.extend_from_slice(&[
        0xa0, // f64.add
        0x20, 0, 0x41, 0xd5, 0x00, 0x73, 0xfd, 0x11, // i32x4.splat(x ^ 0x55)
        0x08, 2, // throw 2
    ]);
    // f2: f_tail_throw(x: i32) -> i32: inside try_table(catch_all -> returns 999), executes return_call f0(x)!
    // Per Wasm 3.0 spec, return_call pops try_table first -> f2 MUST NOT catch f0's throw!
    let f2 = vec![
        0x02, 0x40, // block $c
        0x1f, 0x7f, 1, 0x02, 0, // try_table (result i32) [catch_all $c]
        0x20, 0, 0x12, 0,    // return_call f0(x)
        0x0b, // end try_table
        0x0f, // return
        0x0b, // end $c
        0x41, 0xe7, 0x07, // 999 (must NOT be reached when f0 throws!)
    ];
    // f3: f_catch_to_fn(x: i32) -> i32: catch 1 targets function frame directly (label 0)!
    let f3 = vec![
        0x1f, 0x40, 1, 0x00, 1, 0, // try_table () [catch tag=1 label=0 (Function)]
        0x20, 0, 0x10, 0, 0x1a, // call f0(x); drop
        0x0b, 0x41, 77, // reached if f0 did not throw
    ];

    // f4: dispatch(case: i32) -> i64
    // Locals: 0=case(i32), 1=tmp(i32), 2=i64tmp(i64), 3=f64tmp(f64), 4=vtmp(v128), 5=exn(exnref)
    let mut f4 = Vec::new();
    let case_branch = |buf: &mut Vec<u8>, id: i32, body: &[u8]| {
        buf.extend_from_slice(&[0x20, 0, 0x41]);
        leb_i32(buf, id);
        buf.extend_from_slice(&[0x46, 0x04, 0x40]); // if case == id
        buf.extend_from_slice(body);
        buf.push(0x0f); // return
        buf.push(0x0b); // end if
    };
    // Case 0: direct throw 1 + local mutation preserved into catch
    case_branch(
        &mut f4,
        0,
        &[
            0x41, 10, 0x21, 1, // tmp = 10
            0x02, 0x7f, // block $b (result i32)
            0x1f, 0x40, 1, 0x00, 1, 0, // try_table () [catch 1 $b]
            0x41, 33, 0x21, 1, // tmp = 33
            0x41, 55, 0x08, 1, // throw 1 (55)
            0x0b, 0x41, 0, 0x0b, 0x20, 1, 0x6a, 0xac, // (55 + 33) as i64 = 88
        ],
    );
    // Case 1: cross-function direct call throw + local mutation preserved across call clobbers
    case_branch(
        &mut f4,
        1,
        &[
            0x41, 1, 0x21, 1, 0x02, 0x7f, // block $b (result i32)
            0x1f, 0x40, 1, 0x00, 1, 0, // try_table () [catch 1 $b]
            0x41, 99, 0x21, 1, // tmp = 99
            0x41, 0x79, 0x10, 0, 0x1a, // call f0(-7) -> throws -70
            0x0b, 0x41, 0, 0x0b, 0x20, 1, 0x6a, 0xac, // (-70 + 99) as i64 = 29
        ],
    );
    // Case 2: non-throwing call inside try_table
    case_branch(
        &mut f4,
        2,
        &[
            0x02, 0x7f, // block $b (result i32)
            0x1f, 0x7f, 1, 0x00, 1, 0, // try_table (result i32) [catch 1 $b]
            0x41, 10, 0x10, 0, // call f0(10) -> 11
            0x0b, 0x0b, 0xac,
        ],
    );
    // Case 3: call_indirect throwing inside try_table
    case_branch(
        &mut f4,
        3,
        &[
            0x02, 0x7f, 0x1f, 0x40, 1, 0x00, 1, 0, 0x41, 0x7b, 0x41, 0, 0x11, 3, 0,
            0x1a, // call_indirect type 3 tbl 0 (idx=0 -> f0(-5))
            0x0b, 0x41, 0, 0x0b, 0xac, // -50
        ],
    );
    // Case 4: multi-value tag 2 (i32, i64, f64, v128) across call_indirect
    case_branch(
        &mut f4,
        4,
        &[
            0x02, 5, // block $b (result i32 i64 f64 v128)
            0x1f, 0x40, 1, 0x00, 2, 0, // try_table () [catch 2 $b]
            0x41, 17, 0x41, 1, 0x11, 3, 0, 0x1a, // call_indirect idx=1 -> f1(17)
            0x0b, 0x00, // unreachable
            0x0b, // stack: [i32, i64, f64, v128]
            0x21, 4, // vtmp
            0x21, 3, // f64tmp
            0x21, 2, // i64tmp
            0x21, 1, // tmp
            0x20, 1, 0xac, 0x20, 2, 0x7c, 0x20, 3, 0xbd,
            0x85, // ^ i64.reinterpret_f64(f64tmp)
            0x20, 4, 0xfd, 0x1d, 1, 0x85, // ^ i64x2.extract_lane 1 (vtmp)
        ],
    );
    // Case 5: nested try_table (inner misses tag 1 -> outer catches tag 1, preserving inner local mutation)
    case_branch(
        &mut f4,
        5,
        &[
            0x41, 5, 0x21, 1, 0x02, 0x7f, // outer $b1 (result i32)
            0x1f, 0x40, 1, 0x00, 1, 0, // outer try_table [catch 1 $b1]
            0x02, 0x40, // inner $b0 ()
            0x1f, 0x40, 1, 0x00, 0, 0, // inner try_table [catch 0 $b0]
            0x41, 40, 0x21, 1, // tmp = 40
            0x41, 0x7c, 0x10, 0, 0x1a, // call f0(-4) -> throws tag 1 (-40)
            0x0b, // end inner try_table
            0x0b, // end $b0
            0x0b, // end outer try_table
            0x41, 0, 0x0b, // end $b1
            0x20, 1, 0x6a, 0xac, // (-40 + 40) = 0
        ],
    );
    // Case 6: catch_ref 1 -> ref.is_null == 0 -> rethrow via throw_ref -> outer catch 1
    case_branch(
        &mut f4,
        6,
        &[
            0x02, 0x7f, // outer $outer (result i32)
            0x1f, 0x40, 1, 0x00, 1, 0, // outer try_table [catch 1 $outer]
            0x02, 6, // inner $inner (result i32 exnref)
            0x1f, 0x40, 1, 0x01, 1, 0, // inner try_table [catch_ref 1 $inner]
            0x41, 0x77, 0x10, 0, 0x1a, // call f0(-9) -> throws -90
            0x0b, 0x00, 0x0b, // stack: [i32(-90), exnref]
            0x21, 5, // exn = exnref
            0x21, 1, // tmp = -90
            // check ref.is_null(exn) == 0; add 1 if null
            0x20, 5, 0xd1, 0x20, 1, 0x6a, 0x21, 1, 0x20, 5,
            0x0a, // throw_ref(exn) -> caught by outer!
            0x0b, 0x41, 0, 0x0b, // stack: [i32(-90)]
            0x20, 1, 0x6a, 0xac, // -90 + -90 = -180
        ],
    );
    // Case 7: catch_all_ref -> rethrow via throw_ref -> outer catch 0
    case_branch(
        &mut f4,
        7,
        &[
            0x02, 0x40, // $outer0
            0x1f, 0x40, 1, 0x00, 0, 0, // outer [catch 0 $outer0]
            0x02, 7, // $inner (result exnref)
            0x1f, 0x40, 1, 0x03, 0, // inner [catch_all_ref $inner]
            0x08, 0, // throw 0
            0x0b, 0x00, 0x0b, // stack: [exnref]
            0x0a, // throw_ref
            0x0b, 0x42, 0, 0x0f, // should not reach
            0x0b, 0x42, 0x9b, 0x01, // 155
        ],
    );
    // Case 8: catch targeting Function frame directly
    case_branch(
        &mut f4,
        8,
        &[
            0x41, 0x7d, 0x10, 3, // f3(-3) -> catches -30 and returns directly!
            0x41, 5, 0x10, 3, // f3(5) -> 77
            0x6a, 0xac, // 47
        ],
    );
    // Case 9: catch targeting enclosing loop (re-enters loop 5 times via throw!)
    case_branch(
        &mut f4,
        9,
        &[
            0x41, 0, 0x21, 1, // tmp = 0
            0x03, 0x40, // loop $L
            0x1f, 0x40, 1, 0x00, 0, 0, // try_table [catch 0 $L]
            0x20, 1, 0x41, 1, 0x6a, 0x22, 1, // tmp += 1
            0x41, 5, 0x48, // tmp <s 5
            0x04, 0x40, 0x08, 0, 0x0b, // if tmp < 5 { throw 0 } -> jumps to $L!
            0x0b, // end try_table
            0x0b, // end loop
            0x20, 1, 0xac, // 5
        ],
    );
    // Case 10: return_call inside f2's try_table escapes f2 and is caught here!
    case_branch(
        &mut f4,
        10,
        &[
            0x02, 0x7f, // $b (result i32)
            0x1f, 0x7f, 1, 0x00, 1, 0, // try_table (result i32) [catch 1 $b]
            0x41, 0x7a, 0x10, 2, // call f2(-6) -> return_call f0(-6) -> throws -60!
            0x0b, 0x0b, 0xac, // -60 (NOT 999!)
        ],
    );
    // Case 11: throw_ref(ref.null exn) inside try_table(catch_all) -> MUST TRAP (not caught!)
    case_branch(
        &mut f4,
        11,
        &[
            0x02, 0x40, 0x1f, 0x40, 1, 0x02, 0, // catch_all $b
            0xd0, 0x69, 0x0a, // ref.null exn; throw_ref
            0x0b, 0x0b, 0x42, 42,
        ],
    );
    // Case 12: regular trap (div by 0) inside try_table(catch_all) -> MUST TRAP (not caught!)
    case_branch(
        &mut f4,
        12,
        &[
            0x02, 0x40, 0x1f, 0x40, 1, 0x02, 0, // catch_all $b
            0x41, 1, 0x41, 0, 0x6d, 0x1a, // i32.div_s(1, 0)
            0x0b, 0x0b, 0x42, 42,
        ],
    );
    // Case 13: uncaught top-level throw -> traps cleanly
    case_branch(&mut f4, 13, &[0x41, 99, 0x08, 1]);
    f4.extend_from_slice(&[0x42, 0]);

    wasm_module(&[
        types,
        func_sec(&[3, 3, 3, 3, 4]),
        tbl_sec,
        tag_sec,
        export_sec(&[("dispatch", 0, 4)]),
        elem_sec,
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[], &f2),
            enc_body(&[], &f3),
            enc_body(
                &[(1, 0x7f), (1, 0x7e), (1, 0x7c), (1, 0x7b), (1, 0x69)],
                &f4,
            ),
        ]),
    ])
}

pub(crate) fn build_stage9_loop_opt_test_wasm() -> Vec<u8> {
    // f0(x: i32) -> i32: Euclidean mod 64 + mod 2 + mod 1 + bool-mask checks
    let mut f0 = vec![
        // r1 = euclid(x, 64) via select
        0x20, 0, 0x41, 0xc0, 0x00, 0x6f, 0x21, 1, 0x20, 1, 0x41, 0xc0, 0x00, 0x6a, 0x20, 1, 0x20, 1,
        0x41, 0, 0x48, 0x1b, 0x21, 2,
        // r2 = euclid(x, 2) via if/else (diamond -> CmpSelect -> And 1)
        0x20, 0, 0x41, 2, 0x6f, 0x22, 1, 0x41, 0, 0x48, 0x04, 0x7f, 0x20, 1, 0x41, 2, 0x6a, 0x05,
        0x20, 1, 0x0b, 0x21, 3, // b1 = (x == 7) & 0xff  (redundant mask -> elided)
        0x20, 0, 0x41, 7, 0x46, 0x41, 0xff, 0x01, 0x71,
        // b2 = (x != 0) & 2     (mask bit 0 is 0 -> MUST NOT be elided, always 0!)
        0x20, 0, 0x41, 0, 0x47, 0x41, 2, 0x71, 0x6a,
        // combine: (r1 << 8) ^ (r2 << 4) ^ (b1 + b2)
        0x20, 2, 0x41, 8, 0x74, 0x73, 0x20, 3, 0x41, 4, 0x74, 0x73,
    ];
    let _ = &mut f0;

    // f1(x: i64) -> i64: Euclidean mod 32 + mod 64 (reversed select arm order `r >= 0 ? r : r + 64`)
    let f1 = vec![
        0x20, 0, 0x42, 32, 0x81, 0x21, 1, 0x20, 1, 0x42, 32, 0x7c, 0x20, 1, 0x20, 1, 0x42, 0, 0x53,
        0x1b, 0x21, 2, // r1 = euclid64(x, 32)
        0x20, 0, 0x42, 0xc0, 0x00, 0x81, 0x21, 1, 0x20, 1, 0x20, 1, 0x42, 0xc0, 0x00, 0x7c, 0x20,
        1, 0x42, 0, 0x57, 0x1b, // r2 = (r >= 0) ? r : r + 64
        0x20, 2, 0x42, 16, 0x86, 0x85,
    ];

    // f2(seed: i32) -> i32: seeds a 32x64 grid in memory[0..2048] and runs a 2D 3x3 nested
    // constant-trip stencil loop (`dy in -1..=1`, `dx in -1..=1`) with Euclidean wraparound
    // `(y + dy) mod 32`, `(x + dx) mod 64` (identical shape to Conway's Game of Life!).
    let mut f2 = Vec::new();
    // Seed memory[0..2048]: for i in 0..2048: mem[i] = ((i * 13 + seed) >> 2) & 1
    f2.extend_from_slice(&[0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x41]);
    leb_i32(&mut f2, 2048);
    f2.extend_from_slice(&[
        0x4f, 0x0d, 1, 0x20, 1, 0x20, 1, 0x41, 13, 0x6c, 0x20, 0, 0x6a, 0x41, 2, 0x76, 0x41, 1,
        0x71, 0x3a, 0, 0, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Sum 3x3 stencil around (y = seed & 31, x = (seed >> 5) & 63):
    // local 2 = y, local 3 = x, local 4 = dy, local 5 = dx, local 6 = acc, local 7 = ny, local 8 = nx
    f2.extend_from_slice(&[
        0x20, 0, 0x41, 31, 0x71, 0x21, 2, // y
        0x20, 0, 0x41, 5, 0x76, 0x41, 63, 0x71, 0x21, 3, // x
        0x41, 0, 0x21, 6, // acc = 0
        0x41, 0x7f, 0x21, 4, // dy = -1
        0x03, 0x40, // loop dy
        // ny = euclid(y + dy, 32)
        0x20, 2, 0x20, 4, 0x6a, 0x41, 32, 0x6f, 0x21, 7, 0x20, 7, 0x41, 32, 0x6a, 0x20, 7, 0x20, 7,
        0x41, 0, 0x48, 0x1b, 0x21, 7, // dx = -1
        0x41, 0x7f, 0x21, 5, 0x03, 0x40, // loop dx
        // nx = euclid(x + dx, 64)
        0x20, 3, 0x20, 5, 0x6a, 0x41, 0xc0, 0x00, 0x6f, 0x21, 8, 0x20, 8, 0x41, 0xc0, 0x00, 0x6a,
        0x20, 8, 0x20, 8, 0x41, 0, 0x48, 0x1b, 0x21, 8,
        // acc = acc * 3 + mem[(ny << 6) + nx] + ((dy == 0 && dx == 0) & 0xff)
        0x20, 6, 0x41, 3, 0x6c, 0x20, 7, 0x41, 6, 0x74, 0x20, 8, 0x6a, 0x2d, 0, 0, 0x6a, 0x20, 4,
        0x45, 0x20, 5, 0x45, 0x71, 0x41, 0xff, 0x01, 0x71, 0x6a, 0x21,
        6, // dx += 1; while dx <= 1
        0x20, 5, 0x41, 1, 0x6a, 0x22, 5, 0x41, 1, 0x4c, 0x0d, 0, 0x0b, // end dx
        // dy += 1; while dy <= 1
        0x20, 4, 0x41, 1, 0x6a, 0x22, 4, 0x41, 1, 0x4c, 0x0d, 0, 0x0b, // end dy
        0x20, 6,
    ]);

    // f3(x: i32) -> i32: countdown 4-iter loop (`i = 4; do { ...; i -= 1; } while i > 0`)
    // PLUS a 4-iter loop with conditional early exit (`if x == i { break }`).
    let f3 = vec![
        0x41, 0, 0x21, 1, // acc = 0
        0x41, 4, 0x21, 2, // i = 4
        0x03, 0x40, // loop 1
        0x20, 1, 0x41, 5, 0x6c, 0x20, 0, 0x20, 2, 0x6a, 0x73, 0x21, 1, // acc = acc*5 ^ (x+i)
        0x20, 2, 0x41, 1, 0x6b, 0x22, 2, // i -= 1
        0x41, 0, 0x4a, 0x0d, 0, 0x0b, // while i >s 0
        // loop 2 with early exit
        0x41, 0, 0x21, 2, // i = 0
        0x02, 0x40, 0x03, 0x40, 0x20, 2, 0x20, 0, 0x46, 0x0d, 1, // if i == x break
        0x20, 1, 0x20, 2, 0x41, 17, 0x6c, 0x6a, 0x21, 1, // acc += i * 17
        0x20, 2, 0x41, 1, 0x6a, 0x22, 2, 0x41, 4, 0x48, 0x0d, 0, 0x0b, 0x0b, // while i <s 4
        0x20, 1,
    ];

    wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7e], &[0x7e])]),
        func_sec(&[0, 1, 0, 0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[
            ("euclid32", 0, 0),
            ("euclid64", 0, 1),
            ("stencil3x3", 0, 2),
            ("unroll_edge", 0, 3),
        ]),
        code_sec(&[
            enc_body(&[(3, 0x7f)], &f0),
            enc_body(&[(2, 0x7e)], &f1),
            enc_body(&[(8, 0x7f)], &f2),
            enc_body(&[(2, 0x7f)], &f3),
        ]),
    ])
}

pub(crate) fn build_bulk_memory_and_table_ops_test_wasm() -> Vec<u8> {
    // Types:
    //   0: (i32) -> (i32)
    //   1: (i32, i32) -> (i32)   (mismatched signature for call_indirect trap check)
    // Functions:
    //   f0 (type 0): x + 10
    //   f1 (type 0): x * 3
    //   f2 (type 0): x - 7
    //   f3 (type 1): a + b
    //   f4 (type 0): dispatch(case: i32) -> i32
    let f0 = vec![0x20, 0, 0x41, 10, 0x6a];
    let f1 = vec![0x20, 0, 0x41, 3, 0x6c];
    let f2 = vec![0x20, 0, 0x41, 7, 0x6b];
    let f3 = vec![0x20, 0, 0x20, 1, 0x6a];

    // Memories:
    //   mem 0: mem32 min=1 max=1
    //   mem 1: mem64 min=1 max=1
    let mem_sec = section(5, &[2, 0x01, 1, 1, 0x05, 1, 1]);
    // Tables:
    //   tbl 0: funcref min=2 max=8
    //   tbl 1: funcref min=3 max=6
    //   tbl 2: externref min=1 max=4
    let tbl_sec = section(
        4,
        &[
            3, 0x70, 0x01, 2, 8, // tbl 0
            0x70, 0x01, 3, 6, // tbl 1
            0x6f, 0x01, 1, 4, // tbl 2
        ],
    );
    // DataCount = 3 (data 0 = active on mem0, data 1 = passive [0x11..0x18], data 2 = passive [0x21..0x24])
    let datacount_sec = section(12, &[3]);
    let data_sec = section(
        11,
        &[
            3, // active seg 0 on mem0 @ 0: [0xaa, 0xbb]
            0x00, 0x41, 0, 0x0b, 2, 0xaa, 0xbb, // passive seg 1 (8 bytes)
            0x01, 8, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
            // passive seg 2 (4 bytes)
            0x01, 4, 0x21, 0x22, 0x23, 0x24,
        ],
    );
    // Element segments:
    //   elem 0: active tbl 0 @ 0 = [f0, f1]
    //   elem 1: passive funcref = [f2, f0, f3, f1] (using flags=0x05 with exprs so we can include ref.null!)
    //   elem 2: declarative funcref = [f0, f1, f2, f3]
    let elem_sec = section(
        9,
        &[
            3, // elem 0: active tbl 0 @ 0: [f0, f1]
            0x00, 0x41, 0, 0x0b, 2, 0, 1,
            // elem 1: passive (flags=5, elemtype=0x70, 5 exprs: f2, f0, null, f3, f1)
            0x05, 0x70, 5, 0xd2, 2, 0x0b, 0xd2, 0, 0x0b, 0xd0, 0x70, 0x0b, 0xd2, 3, 0x0b, 0xd2, 1,
            0x0b, // elem 2: declarative (flags=3, elemkind=0x00, [0, 1, 2, 3])
            0x03, 0x00, 4, 0, 1, 2, 3,
        ],
    );

    let mut f4 = Vec::new();
    let case_branch = |out: &mut Vec<u8>, k: i32, body: &[u8]| {
        out.extend_from_slice(&[0x20, 0, 0x41]);
        leb_i32(out, k);
        out.extend_from_slice(&[0x46, 0x04, 0x40]);
        out.extend_from_slice(body);
        out.extend_from_slice(&[0x0f, 0x0b]);
    };
    // Case 0: passive memory.init into mem0 & mem1 (mem64), check exact bytes + len==0 at exact end.
    case_branch(
        &mut f4,
        0,
        &[
            // memory.init data=1 mem=0 (dst=16, src=2, len=4) -> [0x33, 0x44, 0x55, 0x66]
            0x41, 16, 0x41, 2, 0x41, 4, 0xfc, 0x08, 1, 0,
            // memory.init data=1 mem=1 (mem64: dst=32i64, src=0, len=8)
            0x42, 32, 0x41, 0, 0x41, 8, 0xfc, 0x08, 1, 1,
            // zero-len at exact end of seg 1 (src=8, len=0) -> ok!
            0x41, 0, 0x41, 8, 0x41, 0, 0xfc, 0x08, 1, 0,
            // zero-len on active seg 0 (implicitly dropped!) at src=0 -> ok!
            0x41, 0, 0x41, 0, 0x41, 0, 0xfc, 0x08, 0, 0,
            // return i32.load[mem0:16] ^ i32.load[mem1:36] ^ i32.load8_u[mem0:0]
            0x41, 16, 0x28, 2, 0, 0x42, 36, 0x28, 0x42, 1, 0, 0x73, 0x41, 0, 0x2d, 0, 0, 0x73,
        ],
    );
    // Case 1: memory.init on active seg 0 with len=1 -> MUST TRAP OOB!
    case_branch(
        &mut f4,
        1,
        &[0x41, 0, 0x41, 0, 0x41, 1, 0xfc, 0x08, 0, 0, 0x41, 1],
    );
    // Case 2: data.drop 2 (twice, idempotent), then len==0 ok, return 42.
    case_branch(
        &mut f4,
        2,
        &[
            0xfc, 0x09, 2, 0xfc, 0x09, 2, 0x41, 0, 0x41, 0, 0x41, 0, 0xfc, 0x08, 2, 0, 0x41, 42,
        ],
    );
    // Case 3: memory.init on dropped seg 2 with len=1 -> MUST TRAP OOB!
    case_branch(
        &mut f4,
        3,
        &[0x41, 0, 0x41, 0, 0x41, 1, 0xfc, 0x08, 2, 0, 0x41, 1],
    );
    // Case 4: memory.init src OOB (src=9, len=0 on 8-byte seg 1) -> MUST TRAP OOB!
    case_branch(
        &mut f4,
        4,
        &[0x41, 0, 0x41, 9, 0x41, 0, 0xfc, 0x08, 1, 0, 0x41, 1],
    );
    // Case 5: table.size, table.grow (success + overflow -1), table.init, table.copy (overlap fwd & bwd),
    //         table.fill, table.get/set, ref.is_null, and dynamic call_indirect!
    case_branch(
        &mut f4,
        5,
        &[
            // local 1 = acc
            // Initial call_indirect on tbl 0 slots 0 (f0: 5+10=15) and 1 (f1: 5*3=15) + table.size 0 (=2)
            0x41, 5, 0x41, 0, 0x11, 0, 0, 0x41, 5, 0x41, 1, 0x11, 0, 0, 0x6a, 0xfc, 0x10, 0, 0x6a,
            0x21, 1, // grow tbl 0 by 4 with ref.func f2 -> old_len=2, new_len=6
            0xd2, 2, 0x41, 4, 0xfc, 0x0f, 0, 0x20, 1, 0x6a, 0x21, 1,
            // grow tbl 0 by 5 (exceeds max 8!) -> -1, size stays 6
            0xd0, 0x70, 0x41, 5, 0xfc, 0x0f, 0, 0x20, 1, 0x6a, 0xfc, 0x10, 0, 0x6a, 0x21, 1,
            // call_indirect tbl 0 slot 4 (f2: 20-7=13)
            0x41, 20, 0x41, 4, 0x11, 0, 0, 0x20, 1, 0x6a, 0x21, 1,
            // table.init elem=1 tbl=0 (dst=1, src=0, len=5): tbl0 = [f0, f2, f0, null, f3, f1]
            0x41, 1, 0x41, 0, 0x41, 5, 0xfc, 0x0c, 1, 0,
            // check ref.is_null(table.get 0 (3)) == 1 and ref.is_null(table.get 0 (1)) == 0
            0x41, 3, 0x25, 0, 0xd1, 0x41, 1, 0x25, 0, 0xd1, 0x6a, 0x20, 1, 0x6a, 0x21, 1,
            // table.copy tbl1 <- tbl0 (dst=0, src=0, len=3): tbl1 = [f0, f2, f0]
            0x41, 0, 0x41, 0, 0x41, 3, 0xfc, 0x0e, 1, 0,
            // overlapping backward copy on tbl0: dst=2, src=0, len=3 -> tbl0 = [f0, f2, f0, f2, f0, f1]
            0x41, 2, 0x41, 0, 0x41, 3, 0xfc, 0x0e, 0, 0,
            // overlapping forward copy on tbl0: dst=0, src=1, len=4 -> tbl0 = [f2, f0, f2, f0, f0, f1]
            0x41, 0, 0x41, 1, 0x41, 4, 0xfc, 0x0e, 0, 0,
            // call_indirect across tbl0[0..6] and tbl1[1]:
            0x41, 10, 0x41, 0, 0x11, 0, 0, // f2(10)=3
            0x41, 10, 0x41, 1, 0x11, 0, 0, 0x6a, // f0(10)=20
            0x41, 10, 0x41, 5, 0x11, 0, 0, 0x6a, // f1(10)=30
            0x41, 10, 0x41, 1, 0x11, 0, 1, 0x6a, // tbl1[1]=f2(10)=3
            0x20, 1, 0x6a, 0x21, 1, // table.fill tbl0 (dst=2, val=ref.func f1, len=2)
            0x41, 2, 0xd2, 1, 0x41, 2, 0xfc, 0x11, 0,
            // call_indirect tbl0[3] -> f1(7)=21
            0x41, 7, 0x41, 3, 0x11, 0, 0, 0x20, 1, 0x6a, 0x21, 1,
            // table.set tbl0[4] = ref.func f3 (type 1), call_indirect type 1 (11, 22) -> 33!
            0x41, 4, 0xd2, 3, 0x26, 0, 0x41, 11, 0x41, 22, 0x41, 4, 0x11, 1, 0, 0x20, 1, 0x6a, 0x21,
            1, // externref tbl 2: grow(null, 2) -> 1, size -> 3, grow(null, 5) -> -1, fill & copy
            0xd0, 0x6f, 0x41, 2, 0xfc, 0x0f, 2, 0xfc, 0x10, 2, 0x6a, 0xd0, 0x6f, 0x41, 5, 0xfc,
            0x0f, 2, 0x6a, 0x41, 0, 0xd0, 0x6f, 0x41, 3, 0xfc, 0x11, 2, 0x41, 1, 0x41, 0, 0x41, 2,
            0xfc, 0x0e, 2, 2, 0x41, 2, 0x25, 2, 0xd1, 0x6a, 0x20, 1, 0x6a,
        ],
    );
    // Case 6: call_indirect type mismatch on dynamic table (tbl0[4] = f3 (type 1), called as type 0) -> TRAP!
    case_branch(&mut f4, 6, &[0x41, 1, 0x41, 4, 0x11, 0, 0]);
    // Case 7: call_indirect on ref.null slot in dynamic table -> TRAP!
    case_branch(
        &mut f4,
        7,
        &[0x41, 0, 0xd0, 0x70, 0x26, 0, 0x41, 1, 0x41, 0, 0x11, 0, 0],
    );
    // Case 8: elem.drop 1 then table.init len=1 -> TRAP TABLE OOB!
    case_branch(
        &mut f4,
        8,
        &[
            0xfc, 0x0d, 1, 0x41, 0, 0x41, 0, 0x41, 1, 0xfc, 0x0c, 1, 0, 0x41, 1,
        ],
    );
    // Case 9: table.fill OOB -> TRAP TABLE OOB!
    case_branch(
        &mut f4,
        9,
        &[0x41, 5, 0xd0, 0x70, 0x41, 2, 0xfc, 0x11, 0, 0x41, 1],
    );
    // Case 10: table.copy OOB -> TRAP TABLE OOB!
    case_branch(
        &mut f4,
        10,
        &[0x41, 0, 0x41, 2, 0x41, 2, 0xfc, 0x0e, 0, 1, 0x41, 1],
    );
    f4.extend_from_slice(&[0x41, 0]);

    wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f, 0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 1, 0]),
        tbl_sec,
        mem_sec,
        export_sec(&[("wtime:memory", 2, 0), ("dispatch", 0, 4)]),
        elem_sec,
        datacount_sec,
        code_sec(&[
            enc_body(&[], &f0),
            enc_body(&[], &f1),
            enc_body(&[], &f2),
            enc_body(&[], &f3),
            enc_body(&[(1, 0x7f)], &f4),
        ]),
        data_sec,
    ])
}

/// Shared Wasm 3.0 `table64` + `function-references` test module (used by both x64 and AArch64 oracles).
pub(crate) fn build_table64_and_funcref_test_wasm() -> Vec<u8> {
    let push_i64 = |out: &mut Vec<u8>, v: i64| {
        out.push(0x42);
        leb_i64(out, v);
    };
    let enc_body_raw = |locals: &[(u32, &[u8])], body: &[u8]| -> Vec<u8> {
        let mut b = Vec::new();
        leb_u32(&mut b, locals.len() as u32);
        for &(cnt, ty) in locals {
            leb_u32(&mut b, cnt);
            b.extend_from_slice(ty);
        }
        b.extend_from_slice(body);
        b.push(0x0b);
        let mut out = Vec::new();
        leb_u32(&mut out, b.len() as u32);
        out.extend_from_slice(&b);
        out
    };

    // Types:
    //   0: (i32) -> (i32)
    //   1: (i32, i32) -> (i32)
    //   2: ((ref 0), i32) -> (i32)
    //   3: ((ref null 0), i32) -> (i32)
    //   4: (i32) -> ()                      [tag 0]
    //   5: () -> (i32, (ref 0))             [multi-result block for br_on_non_null]
    let types = section(
        1,
        &[
            6, // count
            0x60, 1, 0x7f, 1, 0x7f, // 0
            0x60, 2, 0x7f, 0x7f, 1, 0x7f, // 1
            0x60, 2, 0x64, 0x00, 0x7f, 1, 0x7f, // 2
            0x60, 2, 0x63, 0x00, 0x7f, 1, 0x7f, // 3
            0x60, 1, 0x7f, 0, // 4
            0x60, 0, 2, 0x7f, 0x64, 0x00, // 5
        ],
    );
    // Tables:
    //   0: dynamic table64 funcref (min=2, max=6), active elem 0 @ 0i64 = [f0, f1]
    //   1: static  table64 (ref 0) (min=3, max=3) explicit init = (ref.func 0)
    //   2: dynamic table64 (ref 0) (min=2, max=5) explicit init = (ref.func 1)
    //   3: dynamic table32 funcref (min=3, max=6)
    let tbl_sec = section(
        4,
        &[
            4, // table count
            0x70, 0x05, 2, 6, // tbl 0
            0x40, 0x00, 0x64, 0x00, 0x05, 3, 3, 0xd2, 0, 0x0b, // tbl 1
            0x40, 0x00, 0x64, 0x00, 0x05, 2, 5, 0xd2, 1, 0x0b, // tbl 2
            0x70, 0x01, 3, 6, // tbl 3
        ],
    );
    let tag_sec = section(13, &[1, 0x00, 4]);
    // Globals:
    //   0: mut (ref null 0) = (ref.func 0)
    //   1: const (ref 0)    = (ref.func 1)
    let global_sec = section(
        6,
        &[
            2, // count
            0x63, 0x00, 0x01, 0xd2, 0, 0x0b, // g0
            0x64, 0x00, 0x00, 0xd2, 1, 0x0b, // g1
        ],
    );
    // Elements:
    //   0: active tbl 0 @ i64.const 0: [f0, f1]
    //   1: passive funcref: [f1, f0, ref.null func]
    //   2: declarative: [f0, f1, f2, f3]
    let elem_sec = section(
        9,
        &[
            3, // count
            0x00, 0x42, 0, 0x0b, 2, 0, 1, // elem 0
            0x05, 0x70, 3, 0xd2, 1, 0x0b, 0xd2, 0, 0x0b, 0xd0, 0x70, 0x0b, // elem 1
            0x03, 0x00, 4, 0, 1, 2, 3, // elem 2
        ],
    );

    // f0(x): x + 10
    let f0 = vec![0x20, 0, 0x41, 10, 0x6a];
    // f1(x): x * 3
    let f1 = vec![0x20, 0, 0x41, 3, 0x6c];
    // f2(x): throw tag 0 (x + 5); 0
    let f2 = vec![0x20, 0, 0x41, 5, 0x6a, 0x08, 0, 0x41, 0];
    // f3(n, acc): if n == 0 { return acc } else { return_call_ref 1 (n - 1, acc + 3, ref.func 3) }
    let f3 = vec![
        0x20, 0, 0x45, 0x04, 0x40, 0x20, 1, 0x0f, 0x0b, 0x20, 0, 0x41, 1, 0x6b, 0x20, 1, 0x41, 3,
        0x6a, 0xd2, 3, 0x15, 1,
    ];
    // f4(r: (ref 0), x: i32) -> i32: call_ref 0 (x, r)
    let f4 = vec![0x20, 1, 0x20, 0, 0x14, 0];
    // f5(r: (ref null 0), x: i32) -> i32: exercises br_on_null (func target) & br_on_non_null (multi-result block)
    let mut f5 = Vec::new();
    // if x < 0: push 999, local.get 0, br_on_null 1 (returns 999 if null), call_ref 0, return
    f5.extend_from_slice(&[0x20, 1, 0x41, 0, 0x48, 0x04, 0x40, 0x41]);
    leb_i32(&mut f5, 999);
    f5.extend_from_slice(&[0x20, 0, 0xd5, 1, 0x14, 0, 0x0f, 0x0b]);
    // block (type 5 -> (i32, (ref 0))): x, r, br_on_non_null 0, x + 100, ref.func 0 end; call_ref 0
    f5.extend_from_slice(&[0x02, 5, 0x20, 1, 0x20, 0, 0xd6, 0, 0x41]);
    leb_i32(&mut f5, 100);
    f5.extend_from_slice(&[0x6a, 0xd2, 0, 0x0b, 0x14, 0]);

    // f6(case: i32) -> i32: local 1 = acc (i32), local 2 = tmp_ref ((ref null 0))
    let mut f6 = Vec::new();
    let case_branch = |out: &mut Vec<u8>, k: i32, body: &[u8]| {
        out.extend_from_slice(&[0x20, 0, 0x41]);
        leb_i32(out, k);
        out.extend_from_slice(&[0x46, 0x04, 0x40]);
        out.extend_from_slice(body);
        out.extend_from_slice(&[0x0f, 0x0b]);
    };

    // Case 0: static & dynamic table64 with explicit non-null (ref.func) initializers + table.grow (ok, max-fail, >u32::MAX fail)
    let mut c0 = Vec::new();
    // static tbl 1: call_indirect slot 0i64 (f0(7)=17) + slot 2i64 (f0(8)=18) + table.size 1 (3i64)
    c0.extend_from_slice(&[
        0x41, 7, 0x42, 0, 0x11, 0, 1, 0x41, 8, 0x42, 2, 0x11, 0, 1, 0x6a, 0xfc, 0x10, 1, 0xa7,
        0x6a, 0x21, 1,
    ]);
    // dynamic tbl 2 (init f1=mul3): table.get 2 (1i64) -> call_ref(9)=27
    c0.extend_from_slice(&[0x41, 9, 0x42, 1, 0x25, 2, 0x14, 0, 0x20, 1, 0x6a, 0x21, 1]);
    // table.grow 2 (ref.func 0, 2i64) -> old=2i64; new size=4i64; tbl2[3] is f0(11)=21
    c0.extend_from_slice(&[
        0xd2, 0, 0x42, 2, 0xfc, 0x0f, 2, 0xa7, 0xfc, 0x10, 2, 0xa7, 0x6a, 0x41, 11, 0x42, 3, 0x25,
        2, 0x14, 0, 0x6a, 0x20, 1, 0x6a, 0x21, 1,
    ]);
    // failed grow (>max 5): delta=5i64 -> -1i64 (check == -1i64 -> +100)
    c0.extend_from_slice(&[0xd2, 0, 0x42, 5, 0xfc, 0x0f, 2]);
    push_i64(&mut c0, -1);
    c0.extend_from_slice(&[0x51, 0x41]);
    leb_i32(&mut c0, 100);
    c0.extend_from_slice(&[0x6c, 0x20, 1, 0x6a, 0x21, 1]);
    // failed grow (delta = 0x1_0000_0001i64, low 32 bits == 1 would fit if truncated!) -> MUST return -1i64!
    c0.push(0xd2);
    c0.push(0);
    push_i64(&mut c0, 0x1_0000_0001);
    c0.extend_from_slice(&[0xfc, 0x0f, 2]);
    push_i64(&mut c0, -1);
    c0.extend_from_slice(&[0x51, 0x41]);
    leb_i32(&mut c0, 200);
    c0.extend_from_slice(&[0x6c, 0x20, 1, 0x6a]);
    case_branch(&mut f6, 0, &c0);

    // Case 1: table64 grow + init + fill + mixed copy (64->32, 32->64, 64->64) + set/get + call_indirect
    let mut c1 = Vec::new();
    // Initial tbl0 = [f0, f1]; grow by 3i64 with f1 -> old=2i64, tbl0 = [f0, f1, f1, f1, f1]
    c1.extend_from_slice(&[0xd2, 1, 0x42, 3, 0xfc, 0x0f, 0, 0xa7, 0x21, 1]);
    // table.init elem=1 tbl=0 (dst=2i64, src=0i32, len=3i32): tbl0 = [f0, f1, f1, f0, null]
    c1.extend_from_slice(&[0x42, 2, 0x41, 0, 0x41, 3, 0xfc, 0x0c, 1, 0]);
    // check tbl0[4] is null (1) and tbl0[3] is non-null (0)
    c1.extend_from_slice(&[
        0x42, 4, 0x25, 0, 0xd1, 0x42, 3, 0x25, 0, 0xd1, 0x6a, 0x20, 1, 0x6a, 0x21, 1,
    ]);
    // table.fill tbl=0 (dst=3i64, val=ref.func 1, len=2i64): tbl0 = [f0, f1, f1, f1, f1]
    c1.extend_from_slice(&[0x42, 3, 0xd2, 1, 0x42, 2, 0xfc, 0x11, 0]);
    // table.set tbl=0 (4i64, ref.func 0): tbl0 = [f0, f1, f1, f1, f0]
    c1.extend_from_slice(&[0x42, 4, 0xd2, 0, 0x26, 0]);
    // table.copy tbl3(32) <- tbl0(64) (dst=0i32, src=3i64, len=2i32): tbl3 = [f1, f0, null]
    c1.extend_from_slice(&[0x41, 0, 0x42, 3, 0x41, 2, 0xfc, 0x0e, 3, 0]);
    // table.copy tbl0(64) <- tbl3(32) (dst=0i64, src=0i32, len=2i32): tbl0 = [f1, f0, f1, f1, f0]
    c1.extend_from_slice(&[0x42, 0, 0x41, 0, 0x41, 2, 0xfc, 0x0e, 0, 3]);
    // overlapping table.copy tbl0(64) <- tbl0(64) (dst=1i64, src=0i64, len=3i64): tbl0 = [f1, f1, f0, f1, f0]
    c1.extend_from_slice(&[0x42, 1, 0x42, 0, 0x42, 3, 0xfc, 0x0e, 0, 0]);
    // call_indirect tbl0[1](5)=15 + tbl0[2](5)=15 + tbl3[1](6)=16 + tbl0[4](7)=17
    c1.extend_from_slice(&[
        0x41, 5, 0x42, 1, 0x11, 0, 0, 0x41, 5, 0x42, 2, 0x11, 0, 0, 0x6a, 0x41, 6, 0x41, 1, 0x11,
        0, 3, 0x6a, 0x41, 7, 0x42, 4, 0x11, 0, 0, 0x6a, 0x20, 1, 0x6a,
    ]);
    case_branch(&mut f6, 1, &c1);

    // Case 2: function-references (globals, ref.as_non_null, call_ref, br_on_null, br_on_non_null, 100k return_call_ref)
    let mut c2 = Vec::new();
    // g0 (f0) via ref.as_non_null -> f4(g0!, 5)=15; g1 (non-null f1) -> f4(g1, 6)=18
    c2.extend_from_slice(&[
        0x23, 0, 0xd4, 0x41, 5, 0x10, 4, 0x23, 1, 0x41, 6, 0x10, 4, 0x6a, 0x21, 1,
    ]);
    // mutate g0 = ref.null 0; test f5(g0, -1)=999, f5(g0, 7)=117, f5(g1, -1)=2997, f5(g1, 7)=21
    c2.extend_from_slice(&[
        0xd0, 0, 0x24, 0, 0x23, 0, 0x41, 0x7f, 0x10, 5, 0x23, 0, 0x41, 7, 0x10, 5, 0x6a, 0x23, 1,
        0x41, 0x7f, 0x10, 5, 0x6a, 0x23, 1, 0x41, 7, 0x10, 5, 0x6a, 0x20, 1, 0x6a, 0x21, 1,
    ]);
    // store ref in local 2, call_ref via local 2
    c2.extend_from_slice(&[
        0xd2, 0, 0x21, 2, 0x41, 20, 0x20, 2, 0x14, 0, 0x20, 1, 0x6a, 0x21, 1,
    ]);
    // 100,000-deep return_call_ref tail recursion: f3(100000, 7) = 300007
    c2.push(0x41);
    leb_i32(&mut c2, 100_000);
    c2.extend_from_slice(&[0x41, 7, 0x10, 3, 0x20, 1, 0x6a]);
    case_branch(&mut f6, 2, &c2);

    // Case 3: call_ref inside try_table catching callee throw (tag 0)!
    case_branch(
        &mut f6,
        3,
        &[
            0x02, 0x7f, // block (result i32)
            0x1f, 0x7f, 1, 0x00, 0, 0, // try_table (result i32) (catch 0 0)
            0x41, 37, 0xd2, 2, 0x14, 0, // call_ref 0 (37, ref.func 2) -> throws 42
            0x0b, 0x0b,
        ],
    );
    // Case 4: call_ref on ref.null 0 -> TRAP_INDIRECT_CALL (4)
    case_branch(&mut f6, 4, &[0x41, 1, 0xd0, 0, 0x14, 0]);
    // Case 5: call_ref on ref.null 0 inside try_table (catch_all) -> MUST STILL TRAP (not caught!)
    case_branch(
        &mut f6,
        5,
        &[
            0x02, 0x40, // block
            0x1f, 0x40, 1, 0x02, 0, // try_table (catch_all 0)
            0x41, 1, 0xd0, 0, 0x14, 0, 0x1a, 0x0b, 0x0b, 0x41, 77,
        ],
    );
    // Case 6: return_call_ref on ref.null 0 -> TRAP_INDIRECT_CALL (4)
    case_branch(&mut f6, 6, &[0x41, 1, 0xd0, 0, 0x15, 0]);
    // Case 7: ref.as_non_null on ref.null 0 -> TRAP_INDIRECT_CALL (4)
    case_branch(&mut f6, 7, &[0x41, 1, 0xd0, 0, 0xd4, 0x14, 0]);

    // Cases 8..=15: 64-bit high-word non-zero (0x1_0000_0000i64, low 32 bits == 0!) MUST TRAP OOB across all table64 ops!
    let mut c8 = vec![0x41, 1];
    push_i64(&mut c8, 0x1_0000_0000);
    c8.extend_from_slice(&[0x11, 0, 1]); // static table64 call_indirect
    case_branch(&mut f6, 8, &c8);

    let mut c9 = vec![0x41, 1];
    push_i64(&mut c9, 0x1_0000_0000);
    c9.extend_from_slice(&[0x11, 0, 0]); // dynamic table64 call_indirect
    case_branch(&mut f6, 9, &c9);

    let mut c10 = vec![0x41, 1];
    push_i64(&mut c10, 0x1_0000_0000);
    c10.extend_from_slice(&[0x13, 0, 1]); // static table64 return_call_indirect
    case_branch(&mut f6, 10, &c10);

    let mut c11 = Vec::new();
    push_i64(&mut c11, 0x1_0000_0000);
    c11.extend_from_slice(&[0x25, 0, 0xd1]); // table.get 0
    case_branch(&mut f6, 11, &c11);

    let mut c12 = Vec::new();
    push_i64(&mut c12, 0x1_0000_0000);
    c12.extend_from_slice(&[0xd0, 0x70, 0x26, 0, 0x41, 0]); // table.set 0
    case_branch(&mut f6, 12, &c12);

    let mut c13 = Vec::new();
    push_i64(&mut c13, 0x1_0000_0000);
    c13.extend_from_slice(&[0xd0, 0x70, 0x42, 1, 0xfc, 0x11, 0, 0x41, 0]); // table.fill 0
    case_branch(&mut f6, 13, &c13);

    let mut c14 = vec![0x42, 0, 0x42, 0];
    push_i64(&mut c14, 0x1_0000_0000);
    c14.extend_from_slice(&[0xfc, 0x0e, 0, 0, 0x41, 0]); // table.copy 0 <- 0 (len = 2^32)
    case_branch(&mut f6, 14, &c14);

    let mut c15 = Vec::new();
    push_i64(&mut c15, 0x1_0000_0000);
    c15.extend_from_slice(&[0x41, 0, 0x41, 1, 0xfc, 0x0c, 1, 0, 0x41, 0]); // table.init elem=1 tbl=0
    case_branch(&mut f6, 15, &c15);

    // Case 16: in-bounds table64 return_call_indirect on static tbl 1 (slot 1i64 -> f0(55) = 65)
    case_branch(&mut f6, 16, &[0x41, 55, 0x42, 1, 0x13, 0, 1]);

    f6.extend_from_slice(&[0x41, 0]);

    wasm_module(&[
        types,
        func_sec(&[0, 0, 0, 1, 2, 3, 0]),
        tbl_sec,
        tag_sec,
        global_sec,
        export_sec(&[("dispatch", 0, 6)]),
        elem_sec,
        code_sec(&[
            enc_body_raw(&[], &f0),
            enc_body_raw(&[], &f1),
            enc_body_raw(&[], &f2),
            enc_body_raw(&[], &f3),
            enc_body_raw(&[], &f4),
            enc_body_raw(&[], &f5),
            enc_body_raw(&[(1, &[0x7f]), (1, &[0x63, 0x00])], &f6),
        ]),
    ])
}

/// Builds a comprehensive Wasm `custom_descriptors` module exercising `struct.new_desc`,
/// `struct.new_default_desc`, `ref.get_desc`, `ref.cast_desc_eq[ null]`,
/// `br_on_cast_desc_eq[_fail]`, exact heap types (`exact $t`), descriptor const expressions,
/// GC relocation of descriptors, and exact null/type/identity traps.
pub(crate) fn build_custom_descriptors_test_wasm() -> Vec<u8> {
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
    fn push_i32(out: &mut Vec<u8>, v: i32) {
        out.push(0x41);
        push_sleb_i32(out, v);
    }
    fn push_gc(out: &mut Vec<u8>, sub: u32) {
        out.push(0xfb);
        leb_u32(out, sub);
    }
    fn enc_gc_body(locals: &[(u32, &[u8])], instrs: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        leb_u32(&mut body, locals.len() as u32);
        for &(cnt, vt) in locals {
            leb_u32(&mut body, cnt);
            body.extend_from_slice(vt);
        }
        body.extend_from_slice(instrs);
        body.push(0x0b);
        let mut out = Vec::new();
        leb_u32(&mut out, body.len() as u32);
        out.extend_from_slice(&body);
        out
    }

    let mut tsec = Vec::new();
    leb_u32(&mut tsec, 7);
    tsec.extend_from_slice(&[
        0x4e, 4, // rec 4
        0x50, 0, 0x4d, 1, 0x5f, 1, 0x7f, 1, // type 0
        0x50, 0, 0x4c, 0, 0x5f, 1, 0x7f, 0, // type 1
        0x50, 1, 0, 0x4d, 3, 0x5f, 2, 0x7f, 1, 0x7e, 0, // type 2
        0x50, 1, 1, 0x4c, 2, 0x5f, 2, 0x7f, 0, 0x7f, 0, // type 3
        0x60, 0, 1, 0x7f, // type 4
        0x60, 1, 0x7f, 1, 0x7f, // type 5
        0x60, 0, 1, 0x63, 0, // type 6
        0x60, 0, 1, 0x64, 0, // type 7
        0x60, 0, 1, 0x64, 0x62, 0, // type 8
        0x60, 0, 1, 0x6e, // type 9
    ]);

    let mut gsec = Vec::new();
    leb_u32(&mut gsec, 5);
    gsec.extend_from_slice(&[0x64, 0x62, 1, 0x00]);
    push_i32(&mut gsec, 101);
    push_gc(&mut gsec, 0);
    gsec.extend_from_slice(&[1, 0x0b]);
    gsec.extend_from_slice(&[0x64, 0x62, 1, 0x00]);
    push_i32(&mut gsec, 101);
    push_gc(&mut gsec, 0);
    gsec.extend_from_slice(&[1, 0x0b]);
    gsec.extend_from_slice(&[0x64, 0x62, 3, 0x00]);
    push_i32(&mut gsec, 202);
    push_i32(&mut gsec, 303);
    push_gc(&mut gsec, 0);
    gsec.extend_from_slice(&[3, 0x0b]);
    gsec.extend_from_slice(&[0x64, 0x62, 0, 0x00]);
    push_i32(&mut gsec, 77);
    gsec.extend_from_slice(&[0x23, 0]);
    push_gc(&mut gsec, 32);
    gsec.extend_from_slice(&[0, 0x0b]);
    gsec.extend_from_slice(&[0x64, 0x62, 0, 0x00]);
    gsec.extend_from_slice(&[0x23, 1]);
    push_gc(&mut gsec, 33);
    gsec.extend_from_slice(&[0, 0x0b]);

    let mut f0 = Vec::new();
    f0.extend_from_slice(&[0x23, 3]);
    push_gc(&mut f0, 2);
    f0.extend_from_slice(&[0, 0]);
    push_i32(&mut f0, 10_000);
    f0.push(0x6c);
    f0.extend_from_slice(&[0x23, 3]);
    push_gc(&mut f0, 34);
    f0.push(0);
    push_gc(&mut f0, 2);
    f0.extend_from_slice(&[1, 0]);
    push_i32(&mut f0, 10);
    f0.push(0x6c);
    f0.push(0x6a);
    f0.extend_from_slice(&[0x23, 3]);
    push_gc(&mut f0, 34);
    f0.push(0);
    f0.extend_from_slice(&[0x23, 0, 0xd3]);
    push_i32(&mut f0, 4);
    f0.push(0x6c);
    f0.push(0x6a);
    f0.extend_from_slice(&[0x23, 3]);
    push_gc(&mut f0, 34);
    f0.push(0);
    f0.extend_from_slice(&[0x23, 1, 0xd3]);
    push_i32(&mut f0, 2);
    f0.push(0x6c);
    f0.push(0x6a);
    f0.extend_from_slice(&[0x23, 4]);
    push_gc(&mut f0, 2);
    f0.extend_from_slice(&[0, 0]);
    push_i32(&mut f0, 100);
    f0.push(0x6c);
    f0.push(0x6a);
    f0.extend_from_slice(&[0x23, 4]);
    push_gc(&mut f0, 34);
    f0.push(0);
    f0.extend_from_slice(&[0x23, 1, 0xd3, 0x6a]);

    let mut f1 = Vec::new();
    f1.extend_from_slice(&[0x20, 0]);
    f1.extend_from_slice(&[0x20, 0, 0x41, 1, 0x71, 0x45]);
    f1.extend_from_slice(&[0x04, 0x64, 0x62, 1, 0x23, 0, 0x05, 0x23, 1, 0x0b]);
    push_gc(&mut f1, 32);
    f1.extend_from_slice(&[0, 0x21, 1]);
    f1.extend_from_slice(&[0x20, 1, 0x20, 0, 0x41, 10, 0x6a]);
    push_gc(&mut f1, 5);
    f1.extend_from_slice(&[0, 0]);
    f1.extend_from_slice(&[0x20, 1]);
    push_gc(&mut f1, 2);
    f1.extend_from_slice(&[0, 0]);
    push_i32(&mut f1, 1000);
    f1.push(0x6c);
    f1.extend_from_slice(&[0x20, 1]);
    push_gc(&mut f1, 34);
    f1.push(0);
    push_gc(&mut f1, 2);
    f1.extend_from_slice(&[1, 0]);
    push_i32(&mut f1, 2);
    f1.push(0x6c);
    f1.push(0x6a);
    f1.extend_from_slice(&[0x20, 1]);
    push_gc(&mut f1, 34);
    f1.push(0);
    f1.extend_from_slice(&[0x23, 0, 0xd3, 0x6a]);

    let mut f2 = Vec::new();
    f2.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x40]);
    f2.extend_from_slice(&[0x23, 0]);
    push_gc(&mut f2, 33);
    f2.extend_from_slice(&[0, 0x22, 1]);
    push_gc(&mut f2, 2);
    f2.extend_from_slice(&[0, 0]);
    push_i32(&mut f2, 1000);
    f2.push(0x6c);
    f2.extend_from_slice(&[0x20, 1]);
    push_gc(&mut f2, 34);
    f2.push(0);
    push_gc(&mut f2, 2);
    f2.extend_from_slice(&[1, 0, 0x6a, 0x0f, 0x0b]);
    f2.extend_from_slice(&[0x20, 0, 0x41, 1, 0x46, 0x04, 0x40]);
    f2.extend_from_slice(&[0xd0, 0x62, 1]);
    push_gc(&mut f2, 33);
    f2.extend_from_slice(&[0, 0x1a, 0x41, 1, 0x0f, 0x0b]);
    f2.extend_from_slice(&[0x20, 0, 0x41, 2, 0x46, 0x04, 0x40]);
    f2.extend_from_slice(&[0x41, 9, 0xd0, 0x62, 1]);
    push_gc(&mut f2, 32);
    f2.extend_from_slice(&[0, 0x1a, 0x41, 2, 0x0f, 0x0b]);
    f2.extend_from_slice(&[0x20, 0, 0x41, 3, 0x46, 0x04, 0x40]);
    f2.extend_from_slice(&[0xd0, 0]);
    push_gc(&mut f2, 34);
    f2.extend_from_slice(&[0, 0x1a, 0x41, 3, 0x0f, 0x0b]);
    push_i32(&mut f2, -99);

    let mut f3 = Vec::new();
    f3.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x40]);
    push_i32(&mut f3, 42);
    f3.extend_from_slice(&[0x23, 0]);
    push_gc(&mut f3, 32);
    f3.push(0);
    f3.extend_from_slice(&[0x23, 0]);
    push_gc(&mut f3, 35);
    f3.push(0);
    push_gc(&mut f3, 2);
    f3.extend_from_slice(&[0, 0, 0x0f, 0x0b]);
    f3.extend_from_slice(&[0x20, 0, 0x41, 1, 0x46, 0x04, 0x40]);
    push_i32(&mut f3, 42);
    f3.extend_from_slice(&[0x23, 0]);
    push_gc(&mut f3, 32);
    f3.push(0);
    f3.extend_from_slice(&[0x23, 1]);
    push_gc(&mut f3, 35);
    f3.push(0);
    push_gc(&mut f3, 2);
    f3.extend_from_slice(&[0, 0, 0x0f, 0x0b]);
    f3.extend_from_slice(&[0x20, 0, 0x41, 2, 0x46, 0x04, 0x40]);
    push_i32(&mut f3, 55);
    f3.extend_from_slice(&[0x42, 0xe7, 0x07, 0x23, 2]);
    push_gc(&mut f3, 32);
    f3.push(2);
    f3.extend_from_slice(&[0x23, 2]);
    push_gc(&mut f3, 35);
    f3.push(0);
    push_gc(&mut f3, 2);
    f3.extend_from_slice(&[0, 0, 0x0f, 0x0b]);
    f3.extend_from_slice(&[0x20, 0, 0x41, 3, 0x46, 0x04, 0x40]);
    f3.extend_from_slice(&[0xd0, 0x6e, 0x23, 0]);
    push_gc(&mut f3, 36);
    f3.extend_from_slice(&[0, 0xd1, 0x0f, 0x0b]);
    f3.extend_from_slice(&[0x20, 0, 0x41, 4, 0x46, 0x04, 0x40]);
    f3.extend_from_slice(&[0xd0, 0x6e, 0x23, 0]);
    push_gc(&mut f3, 35);
    f3.extend_from_slice(&[0, 0x1a, 0x41, 4, 0x0f, 0x0b]);
    f3.extend_from_slice(&[0x20, 0, 0x41, 5, 0x46, 0x04, 0x40]);
    f3.extend_from_slice(&[0xd0, 0x6e, 0xd0, 1]);
    push_gc(&mut f3, 36);
    f3.extend_from_slice(&[0, 0xd1, 0x0f, 0x0b]);
    f3.extend_from_slice(&[0x20, 0, 0x41, 6, 0x46, 0x04, 0x40]);
    f3.push(0x41);
    f3.push(5);
    push_gc(&mut f3, 28);
    f3.extend_from_slice(&[0x23, 0]);
    push_gc(&mut f3, 36);
    f3.extend_from_slice(&[0, 0xd1, 0x0f, 0x0b]);
    f3.extend_from_slice(&[0x20, 0, 0x41, 7, 0x46, 0x04, 0x40]);
    push_i32(&mut f3, 55);
    f3.extend_from_slice(&[0x42, 0xe7, 0x07, 0x23, 2]);
    push_gc(&mut f3, 32);
    f3.push(2);
    f3.extend_from_slice(&[0x23, 0]);
    push_gc(&mut f3, 35);
    f3.extend_from_slice(&[0x62, 0, 0x1a, 0x41, 7, 0x0f, 0x0b]);
    push_i32(&mut f3, -1);

    let mut f4 = Vec::new();
    f4.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x40, 0x02, 7]);
    push_i32(&mut f4, 33);
    f4.extend_from_slice(&[0x23, 0]);
    push_gc(&mut f4, 32);
    f4.extend_from_slice(&[0, 0x23, 0]);
    push_gc(&mut f4, 37);
    f4.extend_from_slice(&[0x01, 0, 0x6e, 0, 0x1a]);
    push_i32(&mut f4, 9999);
    f4.extend_from_slice(&[0x0f, 0x0b]);
    push_gc(&mut f4, 2);
    f4.extend_from_slice(&[0, 0]);
    push_i32(&mut f4, 1000);
    f4.extend_from_slice(&[0x6a, 0x0f, 0x0b]);

    f4.extend_from_slice(&[0x20, 0, 0x41, 1, 0x46, 0x04, 0x40, 0x02, 7]);
    push_i32(&mut f4, 33);
    f4.extend_from_slice(&[0x23, 0]);
    push_gc(&mut f4, 32);
    f4.extend_from_slice(&[0, 0x23, 1]);
    push_gc(&mut f4, 37);
    f4.extend_from_slice(&[0x01, 0, 0x6e, 0, 0x1a]);
    push_i32(&mut f4, 2000);
    f4.extend_from_slice(&[0x0f, 0x0b, 0x1a]);
    push_i32(&mut f4, 9999);
    f4.extend_from_slice(&[0x0f, 0x0b]);

    f4.extend_from_slice(&[
        0x20, 0, 0x41, 2, 0x46, 0x04, 0x40, 0x02, 6, 0xd0, 0x6e, 0x23, 0,
    ]);
    push_gc(&mut f4, 37);
    f4.extend_from_slice(&[0x03, 0, 0x6e, 0, 0x1a]);
    push_i32(&mut f4, 9999);
    f4.extend_from_slice(&[0x0f, 0x0b, 0xd1]);
    push_i32(&mut f4, 3000);
    f4.extend_from_slice(&[0x6a, 0x0f, 0x0b]);

    f4.extend_from_slice(&[
        0x20, 0, 0x41, 3, 0x46, 0x04, 0x40, 0x02, 7, 0xd0, 0x6e, 0x23, 0,
    ]);
    push_gc(&mut f4, 37);
    f4.extend_from_slice(&[0x01, 0, 0x6e, 0, 0x1a]);
    push_i32(&mut f4, 4000);
    f4.extend_from_slice(&[0x0f, 0x0b, 0x1a]);
    push_i32(&mut f4, 9999);
    f4.extend_from_slice(&[0x0f, 0x0b]);

    f4.extend_from_slice(&[
        0x20, 0, 0x41, 4, 0x46, 0x04, 0x40, 0x02, 6, 0xd0, 0x6e, 0xd0, 1,
    ]);
    push_gc(&mut f4, 37);
    f4.extend_from_slice(&[
        0x03, 0, 0x6e, 0, 0x1a, 0x41, 0, 0x0f, 0x0b, 0x1a, 0x41, 1, 0x0f, 0x0b,
    ]);

    f4.extend_from_slice(&[0x20, 0, 0x41, 5, 0x46, 0x04, 0x40, 0x02, 6, 0x41, 9]);
    push_gc(&mut f4, 28);
    f4.extend_from_slice(&[0x23, 0]);
    push_gc(&mut f4, 37);
    f4.extend_from_slice(&[0x03, 0, 0x6e, 0, 0x1a]);
    push_i32(&mut f4, 5000);
    f4.extend_from_slice(&[0x0f, 0x0b, 0x1a]);
    push_i32(&mut f4, 9999);
    f4.extend_from_slice(&[0x0f, 0x0b]);

    f4.extend_from_slice(&[0x20, 0, 0x41, 6, 0x46, 0x04, 0x40, 0x02, 9]);
    push_i32(&mut f4, 44);
    f4.extend_from_slice(&[0x23, 0]);
    push_gc(&mut f4, 32);
    f4.extend_from_slice(&[0, 0x23, 0]);
    push_gc(&mut f4, 38);
    f4.extend_from_slice(&[0x01, 0, 0x6e, 0]);
    push_gc(&mut f4, 2);
    f4.extend_from_slice(&[0, 0]);
    push_i32(&mut f4, 6000);
    f4.extend_from_slice(&[0x6a, 0x0f, 0x0b, 0x1a]);
    push_i32(&mut f4, 9999);
    f4.extend_from_slice(&[0x0f, 0x0b]);

    f4.extend_from_slice(&[0x20, 0, 0x41, 7, 0x46, 0x04, 0x40, 0x02, 9]);
    push_i32(&mut f4, 44);
    f4.extend_from_slice(&[0x23, 0]);
    push_gc(&mut f4, 32);
    f4.extend_from_slice(&[0, 0x23, 1]);
    push_gc(&mut f4, 38);
    f4.extend_from_slice(&[0x01, 0, 0x6e, 0, 0x1a]);
    push_i32(&mut f4, 9999);
    f4.extend_from_slice(&[0x0f, 0x0b, 0x1a]);
    push_i32(&mut f4, 7000);
    f4.extend_from_slice(&[0x0f, 0x0b]);

    f4.extend_from_slice(&[
        0x20, 0, 0x41, 8, 0x46, 0x04, 0x40, 0x02, 9, 0xd0, 0x6e, 0xd0, 1,
    ]);
    push_gc(&mut f4, 38);
    f4.extend_from_slice(&[
        0x03, 0, 0x6e, 0, 0x1a, 0x41, 0, 0x0f, 0x0b, 0x1a, 0x41, 1, 0x0f, 0x0b,
    ]);
    push_i32(&mut f4, -2);

    let mut f5 = Vec::new();
    push_i32(&mut f5, 11);
    f5.extend_from_slice(&[0x23, 0]);
    push_gc(&mut f5, 32);
    f5.extend_from_slice(&[0, 0x21, 1]);
    push_i32(&mut f5, 22);
    f5.extend_from_slice(&[0x42, 0xd8, 0x00, 0x23, 2]);
    push_gc(&mut f5, 32);
    f5.extend_from_slice(&[2, 0x21, 2]);
    f5.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x40, 0x20, 1]);
    push_gc(&mut f5, 20);
    f5.extend_from_slice(&[0x62, 0, 0x20, 2]);
    push_gc(&mut f5, 20);
    f5.extend_from_slice(&[0x62, 0, 0x41, 1, 0x74, 0x72, 0x20, 2]);
    push_gc(&mut f5, 20);
    f5.extend_from_slice(&[0, 0x41, 2, 0x74, 0x72, 0x20, 2]);
    push_gc(&mut f5, 20);
    f5.extend_from_slice(&[0x62, 2, 0x41, 3, 0x74, 0x72, 0x20, 1]);
    push_gc(&mut f5, 20);
    f5.extend_from_slice(&[0x62, 2, 0x41, 4, 0x74, 0x72, 0xd0, 0x6e]);
    push_gc(&mut f5, 21);
    f5.extend_from_slice(&[0x62, 0, 0x41, 5, 0x74, 0x72, 0xd0, 0x6e]);
    push_gc(&mut f5, 20);
    f5.extend_from_slice(&[0x62, 0, 0x41, 6, 0x74, 0x72, 0x0f, 0x0b]);
    f5.extend_from_slice(&[0x20, 0, 0x41, 1, 0x46, 0x04, 0x40, 0x20, 1]);
    push_gc(&mut f5, 22);
    f5.extend_from_slice(&[0x62, 0]);
    push_gc(&mut f5, 2);
    f5.extend_from_slice(&[0, 0, 0x0f, 0x0b]);
    f5.extend_from_slice(&[0x20, 0, 0x41, 2, 0x46, 0x04, 0x40, 0x20, 2]);
    push_gc(&mut f5, 22);
    f5.extend_from_slice(&[0x62, 0]);
    push_gc(&mut f5, 2);
    f5.extend_from_slice(&[0, 0, 0x0f, 0x0b]);
    f5.extend_from_slice(&[0x20, 0, 0x41, 3, 0x46, 0x04, 0x40, 0x02, 8, 0x20, 1]);
    push_gc(&mut f5, 24);
    f5.extend_from_slice(&[0x01, 0, 0x6e, 0x62, 0, 0x1a]);
    push_i32(&mut f5, 999);
    f5.extend_from_slice(&[0x0f, 0x0b]);
    push_gc(&mut f5, 2);
    f5.extend_from_slice(&[0, 0]);
    push_i32(&mut f5, 100);
    f5.extend_from_slice(&[0x6a, 0x0f, 0x0b]);
    f5.extend_from_slice(&[0x20, 0, 0x41, 4, 0x46, 0x04, 0x40, 0x02, 8, 0x20, 2]);
    push_gc(&mut f5, 24);
    f5.extend_from_slice(&[0x01, 0, 0x6e, 0x62, 0, 0x1a]);
    push_i32(&mut f5, 200);
    f5.extend_from_slice(&[0x0f, 0x0b, 0x1a]);
    push_i32(&mut f5, 999);
    f5.extend_from_slice(&[0x0f, 0x0b]);
    push_i32(&mut f5, -3);

    let mut f6 = Vec::new();
    push_i32(&mut f6, 777);
    push_gc(&mut f6, 0);
    f6.extend_from_slice(&[1, 0x21, 1]);
    push_i32(&mut f6, 888);
    f6.extend_from_slice(&[0x20, 1]);
    push_gc(&mut f6, 32);
    f6.extend_from_slice(&[0, 0x21, 2]);
    f6.extend_from_slice(&[0x02, 0x40, 0x03, 0x40, 0x20, 3, 0x20, 0, 0x4e, 0x0d, 1]);
    f6.extend_from_slice(&[0x20, 3, 0x42, 42, 0x20, 3, 0x20, 3]);
    push_gc(&mut f6, 0);
    f6.push(3);
    push_gc(&mut f6, 32);
    f6.extend_from_slice(&[
        2, 0x1a, 0x20, 3, 0x41, 1, 0x6a, 0x21, 3, 0x0c, 0, 0x0b, 0x0b,
    ]);
    f6.extend_from_slice(&[0x20, 2]);
    push_gc(&mut f6, 34);
    f6.extend_from_slice(&[0, 0x20, 1, 0xd3]);
    push_i32(&mut f6, 1_000_000);
    f6.push(0x6c);
    f6.extend_from_slice(&[0x20, 2, 0x20, 1]);
    push_gc(&mut f6, 35);
    f6.push(0);
    push_gc(&mut f6, 2);
    f6.extend_from_slice(&[0, 0]);
    push_i32(&mut f6, 1000);
    f6.extend_from_slice(&[0x6c, 0x6a, 0x20, 2]);
    push_gc(&mut f6, 34);
    f6.push(0);
    push_gc(&mut f6, 2);
    f6.extend_from_slice(&[1, 0, 0x6a]);

    wasm_module(&[
        section(1, &tsec),
        func_sec(&[4, 5, 5, 5, 5, 5, 5]),
        section(6, &gsec),
        export_sec(&[
            ("const_desc_check", 0, 0),
            ("new_and_get", 0, 1),
            ("default_desc_and_traps", 0, 2),
            ("cast_desc_eq_matrix", 0, 3),
            ("br_on_cast_desc_eq_matrix", 0, 4),
            ("exact_heap_cast_matrix", 0, 5),
            ("gc_relocate_desc_stress", 0, 6),
        ]),
        code_sec(&[
            enc_gc_body(&[], &f0),
            enc_gc_body(&[(1, &[0x63, 0x62, 0])], &f1),
            enc_gc_body(&[(1, &[0x63, 0x62, 0])], &f2),
            enc_gc_body(&[(1, &[0x6e])], &f3),
            enc_gc_body(&[], &f4),
            enc_gc_body(&[(2, &[0x6e])], &f5),
            enc_gc_body(
                &[(1, &[0x63, 0x62, 1]), (1, &[0x63, 0x62, 0]), (1, &[0x7f])],
                &f6,
            ),
        ]),
    ])
}
