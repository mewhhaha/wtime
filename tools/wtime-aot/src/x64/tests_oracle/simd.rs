use super::helpers::{ArgSpec, OracleCall, RetMode, assert_oracle_matrix, c};
use super::simd_opcodes::push_simd_op;
use crate::x64::lower::TargetIsa;
use crate::x64::tests_unit::{
    code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
};
use crate::x64::{X64CompileOptions, compile_wasm_to_x64_so};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_vector_stack_across_call_branch_and_unaligned_store() {
    let mut body = vec![
        0x20, 0, // address
        0x41, 7, 0xfd, 0x11, 0x22, 1, // save a splat in a v128 local
        0x02, 0x40, 0x20, 1, 0x0c, 0, 0x0b, // discard only the second vector
        0x20, 0, 0x10, 0, 0xfd, 0x1c, 2, // replace lane 2 with call result
        0x20, 1, 0xfd, 0xae, 1, // i32x4.add
        0xfd, 0x0b, 0, 0, // v128.store
        0x20, 0, 0xfd, 0, 0, 0, 0xfd, 0x1b, 2, // reload and extract
    ];
    // Both frames have enough locals to use the second stack base. Keep
    // the outer vector live while the inner function borrows that register.
    let mut inner = Vec::new();
    for i in 1..=40 {
        inner.extend([0x20, 0, 0x21, i]);
        body.extend([0x20, 0, 0x21, i + 1]);
    }
    inner.extend([0x20, 40, 0x41, 3, 0x6a]);
    body.extend([0x20, 41, 0x6a]);
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("wtime:memory", 2, 0), ("run", 0, 1)]),
        code_sec(&[
            enc_body(&[(72, 0x7f)], &inner),
            enc_body(&[(1, 0x7b), (72, 0x7f)], &body),
        ]),
    ]);
    assert_oracle_matrix(
        "vector_stack",
        &wasm,
        &[
            c("run", ArgSpec::I32(1)),
            c("run", ArgSpec::I32(65520)),
            c("run", ArgSpec::I32(65521)),
        ],
        &[],
        &[(1, 16), (65520, 16)],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_adjacent_f32_loads_keep_lane_bits_and_trap_before_store() {
    let mut body = Vec::new();
    for lane in 0..4 {
        body.extend_from_slice(&[0x20, 0, 0x2a, 2, lane * 4, 0x21, lane + 1]);
    }

    // Store the packed results at byte 128. A failed last load must not
    // partially update the result of the previous successful call.
    body.push(0x41);
    leb_i32(&mut body, 128);
    for lane in 0..4 {
        body.extend_from_slice(&[0x20, lane + 1, 0x43]);
        body.extend_from_slice(&2.0f32.to_le_bytes());
        body.push(0x94); // f32.mul
        if lane == 0 {
            push_simd_op(&mut body, 0xfd13);
        } else {
            push_simd_op(&mut body, 0xfd20);
            body.push(lane);
        }
    }
    push_simd_op(&mut body, 0xfd0b);
    body.extend_from_slice(&[0, 0, 0x41, 0]);

    let mut data = vec![1, 0, 0x41];
    leb_i32(&mut data, 65_520);
    data.extend_from_slice(&[0x0b, 16]);
    for value in [1.0f32, -0.0, -2.5, f32::INFINITY] {
        data.extend_from_slice(&value.to_le_bytes());
    }
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("wtime:memory", 2, 0), ("pack", 0, 0)]),
        code_sec(&[enc_body(&[(4, 0x7d)], &body)]),
        section(11, &data),
    ]);
    assert_oracle_matrix(
        "adjacent_f32_edge",
        &wasm,
        &[
            c("pack", ArgSpec::I32(65_520)),
            c("pack", ArgSpec::I32(65_521)),
        ],
        &[],
        &[(128, 16)],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_hill3_autovec_psadbw_slp_f64x2_and_boundary_peel() {
    // 1. Byte-sum reduction (`psadbw` + scalar tail) with non-zero init, non-zero offset,
    //    exact mod-2^32 wrap, and `do-while` edge cases (`limit = 0, 1, 15, 16, 17, 31, 32, 33, 64`).
    // 2. Boundary-clamped 1D 3-tap stencil (`i == 0` and `i + 1 >= n` clamps) across `n = 0, 1, 2, 3, 4, 17, 64`.
    // 3. `f64x2` SLP (paired loads, arithmetic, clamp(-100, 100), loop-carried accumulators, paired stores)
    //    including NaN, -0.0, +0.0, +/-inf, and an aliasing store test.
    let mut mem_init = vec![0u8; 512];
    for (i, b) in mem_init.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(37).wrapping_add(13)) & 0xff) as u8;
    }
    let mut data_sec = vec![1, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_sec, mem_init.len() as u32);
    data_sec.extend_from_slice(&mem_init);

    // f0(n: i32) -> i32: byte sum over [0..n) at offset 16, starting acc = 0xffff_ff00 (tests mod-2^32 wrap!)
    let mut b0 = vec![
        0x41, 0, 0x21, 1, // i = 0
        0x41, 0x80, 0x7e, 0x21, 2, // acc = -256 (0xffff_ff00)
        0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, // if i >=u n break
        0x20, 2, 0x20, 1, 0x2d, 0, 16, 0x6a, 0x21, 2, // acc += mem.u8[i + 16]
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, // i += 1
        0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ];
    let _ = &mut b0;

    // f1(n: i32) -> i32: boundary-clamped 3-tap stencil [0..n) -> out at +256, then byte sum of out[0..n)
    let b1 = vec![
        0x41, 0, 0x21, 1, // i = 0
        0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, // if i >=u n break
        // left = i == 0 ? 0 : i - 1
        0x41, 0, 0x20, 1, 0x41, 1, 0x6b, 0x20, 1, 0x45, 0x1b, 0x21, 2,
        // right = i + 1 >=u n ? n - 1 : i + 1
        0x20, 0, 0x41, 1, 0x6b, 0x20, 1, 0x41, 1, 0x6a, 0x20, 1, 0x41, 1, 0x6a, 0x20, 0, 0x4f, 0x1b,
        0x21, 3, // out[i + 256] = (in[left] + in[i] + in[right]) /u 3
        0x20, 1, 0x20, 2, 0x2d, 0, 0, 0x20, 1, 0x2d, 0, 0, 0x6a, 0x20, 3, 0x2d, 0, 0, 0x6a, 0x41,
        3, 0x6e, 0x3a, 0, 0x80, 0x02, // i32.store8 offset=256
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, // sum out[256..256+n)
        0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 2, 0x20, 1, 0x2d, 0, 0x80, 0x02, 0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1,
        0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ];

    // f2(mode: i32) -> i64: writes special IEEE-754 f64 pairs (NaN, -0.0, +0.0, +/-inf, finite)
    // into memory at +1024, runs an f64x2 SLP-eligible loop with clamp(-100.0, 100.0), paired stores,
    // and loop-carried accumulators, and returns raw f64 bits as i64!
    let mut b2: Vec<u8> = Vec::new();
    let pairs: [(f64, f64, f64, f64); 4] = [
        (0.0, -0.0, 1.5, -2.5),
        (f64::NAN, 99.5, 10.0, 5.0),
        (f64::INFINITY, f64::NEG_INFINITY, 0.0, -0.0),
        (-100.0, 100.0, -0.5, 0.5),
    ];
    for (idx, &(x, y, vx, vy)) in pairs.iter().enumerate() {
        let base = 1024 + (idx as u32) * 32;
        for (k, val) in [x, y, vx, vy].iter().enumerate() {
            b2.push(0x41);
            leb_i32(&mut b2, (base + (k as u32) * 8) as i32);
            b2.push(0x44);
            b2.extend_from_slice(&val.to_le_bytes());
            b2.extend_from_slice(&[0x39, 3, 0]);
        }
    }
    // Loop i = 0..mode (clamped to 4):
    // locals: 0=n(i32), 1=i(i32), 2=ptr(i32), 3=ax(f64), 4=ay(f64), 5=x(f64), 6=y(f64), 7=vx(f64), 8=vy(f64)
    b2.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        5, 0x74, 0x41, 0x80, 0x08, 0x6a, 0x22, 2, // ptr = 1024 + (i << 5)
        0x2b, 3, 0, 0x21, 5, 0x20, 2, 0x2b, 3, 8, 0x21, 6, 0x20, 2, 0x2b, 3, 16, 0x21, 7, 0x20, 2,
        0x2b, 3, 24, 0x21, 8,
    ]);
    // x' = clamp(x + vx * 0.5, -100.0, 100.0)
    b2.extend_from_slice(&[0x20, 5, 0x20, 7, 0x44]);
    b2.extend_from_slice(&0.5f64.to_le_bytes());
    b2.extend_from_slice(&[0xa2, 0xa0, 0x22, 5]);
    b2.push(0x44);
    b2.extend_from_slice(&(-100.0f64).to_le_bytes());
    b2.extend_from_slice(&[0x20, 5, 0x44]);
    b2.extend_from_slice(&(-100.0f64).to_le_bytes());
    b2.extend_from_slice(&[0x66, 0x1b, 0x22, 5]);
    b2.push(0x44);
    b2.extend_from_slice(&100.0f64.to_le_bytes());
    b2.extend_from_slice(&[0x20, 5, 0x44]);
    b2.extend_from_slice(&100.0f64.to_le_bytes());
    b2.extend_from_slice(&[0x65, 0x1b, 0x21, 5]);
    // y' = clamp(y + vy * 0.5, -100.0, 100.0)
    b2.extend_from_slice(&[0x20, 6, 0x20, 8, 0x44]);
    b2.extend_from_slice(&0.5f64.to_le_bytes());
    b2.extend_from_slice(&[0xa2, 0xa0, 0x22, 6]);
    b2.push(0x44);
    b2.extend_from_slice(&(-100.0f64).to_le_bytes());
    b2.extend_from_slice(&[0x20, 6, 0x44]);
    b2.extend_from_slice(&(-100.0f64).to_le_bytes());
    b2.extend_from_slice(&[0x66, 0x1b, 0x22, 6]);
    b2.push(0x44);
    b2.extend_from_slice(&100.0f64.to_le_bytes());
    b2.extend_from_slice(&[0x20, 6, 0x44]);
    b2.extend_from_slice(&100.0f64.to_le_bytes());
    b2.extend_from_slice(&[0x65, 0x1b, 0x21, 6]);
    // acc_x += x', acc_y += y', store x', y' back
    b2.extend_from_slice(&[
        0x20, 3, 0x20, 5, 0xa0, 0x21, 3, 0x20, 4, 0x20, 6, 0xa0, 0x21, 4, 0x20, 2, 0x20, 5, 0x39,
        3, 0, 0x20, 2, 0x20, 6, 0x39, 3, 8, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
        0x20, 3, 0xbd, 0x20, 4, 0xbd, 0x85, // i64.reinterpret(ax) ^ i64.reinterpret(ay)
    ]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f], &[0x7e])]),
        func_sec(&[0, 0, 1]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("bytesum", 0, 0),
            ("stencil", 0, 1),
            ("slp_f64", 0, 2),
        ]),
        code_sec(&[
            enc_body(&[(2, 0x7f)], &b0),
            enc_body(&[(3, 0x7f)], &b1),
            enc_body(&[(2, 0x7f), (6, 0x7c)], &b2),
        ]),
        section(11, &data_sec),
    ]);

    let calls = vec![
        c("bytesum", ArgSpec::I32(0)),
        c("bytesum", ArgSpec::I32(1)),
        c("bytesum", ArgSpec::I32(15)),
        c("bytesum", ArgSpec::I32(16)),
        c("bytesum", ArgSpec::I32(17)),
        c("bytesum", ArgSpec::I32(31)),
        c("bytesum", ArgSpec::I32(32)),
        c("bytesum", ArgSpec::I32(33)),
        c("bytesum", ArgSpec::I32(64)),
        c("bytesum", ArgSpec::I32(255)),
        c("stencil", ArgSpec::I32(0)),
        c("stencil", ArgSpec::I32(1)),
        c("stencil", ArgSpec::I32(2)),
        c("stencil", ArgSpec::I32(3)),
        c("stencil", ArgSpec::I32(4)),
        c("stencil", ArgSpec::I32(17)),
        c("stencil", ArgSpec::I32(64)),
        c("slp_f64", ArgSpec::I32(0)),
        c("slp_f64", ArgSpec::I32(1)),
        c("slp_f64", ArgSpec::I32(2)),
        c("slp_f64", ArgSpec::I32(3)),
        c("slp_f64", ArgSpec::I32(4)),
    ];
    assert_oracle_matrix(
        "hill3_autovec",
        &wasm,
        &calls,
        &[],
        &[(256, 320), (1024, 1152)],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_step3_avx2_blur3_magic_hoist_and_f64x4() {
    // Seed 0..256 with bytes including [255, 255, 255] extremes, plus f64 test vectors at
    // 4096 (vals_a), 4128 (vals_b), and 4224 (vals_splat) via active data segments so
    // store-to-load forwarding does not constant-fold away the memory loads we want SLP-fused!
    let mut seed = vec![0u8; 256];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = if i < 6 {
            255
        } else {
            ((i.wrapping_mul(37).wrapping_add(11)) & 0xff) as u8
        };
    }
    let vals_a: [f64; 4] = [1.5, -0.0, f64::INFINITY, f64::NAN];
    let vals_b: [f64; 4] = [2.25, 0.0, -3.5, 4.0];
    let vals_splat: [f64; 4] = [1.25, -2.5, 0.0, -0.0];
    let mut f64_seg = Vec::new();
    for v in vals_a.iter().chain(vals_b.iter()) {
        f64_seg.extend_from_slice(&v.to_le_bytes());
    }
    let mut splat_seg = Vec::new();
    for v in &vals_splat {
        splat_seg.extend_from_slice(&v.to_le_bytes());
    }
    let mut data_sec = vec![3]; // 3 active segments
    // seg 0: @0
    data_sec.extend_from_slice(&[0, 0x41, 0, 0x0b]);
    leb_u32(&mut data_sec, seed.len() as u32);
    data_sec.extend_from_slice(&seed);
    // seg 1: @4096 (vals_a @4096, vals_b @4128)
    data_sec.extend_from_slice(&[0, 0x41]);
    leb_i32(&mut data_sec, 4096);
    data_sec.push(0x0b);
    leb_u32(&mut data_sec, f64_seg.len() as u32);
    data_sec.extend_from_slice(&f64_seg);
    // seg 2: @4224 (vals_splat @4224)
    data_sec.extend_from_slice(&[0, 0x41]);
    leb_i32(&mut data_sec, 4224);
    data_sec.push(0x0b);
    leb_u32(&mut data_sec, splat_seg.len() as u32);
    data_sec.extend_from_slice(&splat_seg);

    // Helper: emit a boundary-clamped 3-tap stencil loop `[0..n)` writing to `dst_off`
    // with `(b0 + b1 + b2)` divided by `div_op` (`0x6e` DivU / `0x76` ShrU) and `div_imm`,
    // then returning a rolling hash of `dst[0..n)`.
    let make_blur3 = |dst_off: u32, div_op: u8, div_imm: i32| -> Vec<u8> {
        let mut b = vec![
            0x41, 0, 0x21, 1, // i = 0
            0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, // if i >=u n break
            // left = select(i - 1, 0, i)  (direct Op::Select on iv!)
            0x20, 1, 0x41, 1, 0x6b, 0x41, 0, 0x20, 1, 0x1b, 0x21, 2,
            // right = select(n - 1, i + 1, i + 1 >=u n)
            0x20, 0, 0x41, 1, 0x6b, 0x20, 1, 0x41, 1, 0x6a, 0x20, 1, 0x41, 1, 0x6a, 0x20, 0, 0x4f,
            0x1b, 0x21, 3,
            // dst[i + dst_off] = (src[left] + src[i] + src[right]) <div_op> <div_imm>
            0x20, 1, 0x20, 2, 0x2d, 0, 0, 0x20, 1, 0x2d, 0, 0, 0x6a, 0x20, 3, 0x2d, 0, 0, 0x6a,
            0x41,
        ];
        leb_i32(&mut b, div_imm);
        b.extend_from_slice(&[div_op, 0x3a, 0]);
        leb_u32(&mut b, dst_off);
        b.extend_from_slice(&[
            0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
            // rolling hash h = h * 31 + dst[i + dst_off]
            0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f,
            0x0d, 1, 0x20, 2, 0x41, 31, 0x6c, 0x20, 1, 0x2d, 0,
        ]);
        leb_u32(&mut b, dst_off);
        b.extend_from_slice(&[
            0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
        ]);
        b
    };

    let b_blur3_d3 = make_blur3(512, 0x6e, 3); // triggers MemByteBlur3Div (d=3)
    let b_blur3_shr2 = make_blur3(1024, 0x76, 2); // triggers MemByteBlur3Div (pow2 d=4 via ShrU 2)
    let b_blur3_d2 = make_blur3(1536, 0x6e, 2); // MUST stay scalar (765/2 = 382 -> 126, NOT 255!)
    let b_blur3_overlap = make_blur3(10, 0x6e, 3); // overlapping dst=10 (disjoint for n<=10, scalar for n>10)

    // f4(n: i32) -> i32: loop exercising hoisted magic DivU & RemU for d = 3, 5, 7, 10, 13
    // across edge values (0, 1, d-1, d, 0x7fffffff, 0x80000000, 0xffffffff).
    let mut b_magic = vec![
        0x41, 0, 0x21, 1, // i = 0
        0x41, 0, 0x21, 2, // acc = 0
        0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, // if i >=u n break
        // x = i * 0x1234567 + 0x7ffffffc (hits wrap around 0x80000000 and 0xffffffff!)
        0x20, 1, 0x41,
    ];
    leb_i32(&mut b_magic, 0x0123_4567);
    b_magic.extend_from_slice(&[0x6c, 0x41]);
    leb_i32(&mut b_magic, 0x7fff_fffc);
    b_magic.extend_from_slice(&[0x6a, 0x21, 3]); // local 3 = x
    for &(op, d) in &[
        (0x6e, 3),
        (0x70, 3),
        (0x6e, 5),
        (0x70, 5),
        (0x6e, 7),
        (0x70, 7),
        (0x6e, 10),
        (0x70, 10),
        (0x6e, 13),
        (0x70, 13),
    ] {
        b_magic.extend_from_slice(&[0x20, 2, 0x41, 31, 0x6c, 0x20, 3, 0x41]);
        leb_i32(&mut b_magic, d);
        b_magic.extend_from_slice(&[op, 0x73, 0x21, 2]);
    }
    b_magic.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ]);

    // f5(mode: i32) -> i64: exercises 256-bit `Op::F64x4BinMem` (memory rhs, both overlapping
    // `dst = 4104 = lhs + 8` when mode==0 and disjoint `dst = 4168` when mode==1, with NaN/-0.0/+0.0/+Inf)
    // and returns XOR of 4 result f64 bits.
    let mut b_f64x4_mem = Vec::new();
    // `dst = ((mode & 1) << 6) + 4104`: proven in-bounds (`<= 4168 + 32 <= 65536`) by dominator BCE!
    b_f64x4_mem.extend_from_slice(&[0x20, 0, 0x41, 1, 0x71, 0x41, 6, 0x74, 0x41]);
    leb_i32(&mut b_f64x4_mem, 4104);
    b_f64x4_mem.extend_from_slice(&[0x6a, 0x21, 1]); // local 1 = dst
    // Load all 4 from A (local 10 = 4096) and all 4 from B (local 11 = 4128), add, store 4 to dst.
    b_f64x4_mem.push(0x41);
    leb_i32(&mut b_f64x4_mem, 4096);
    b_f64x4_mem.extend_from_slice(&[0x21, 10, 0x41]);
    leb_i32(&mut b_f64x4_mem, 4128);
    b_f64x4_mem.extend_from_slice(&[0x21, 11]);
    for k in 0..4usize {
        b_f64x4_mem.extend_from_slice(&[0x20, 10, 0x2b, 3, (k * 8) as u8, 0x21, (2 + k) as u8]);
    }
    for k in 0..4usize {
        b_f64x4_mem.extend_from_slice(&[0x20, 11, 0x2b, 3, (k * 8) as u8, 0x21, (6 + k) as u8]);
    }
    for k in 0..4usize {
        b_f64x4_mem.extend_from_slice(&[
            0x20,
            1,
            0x20,
            (2 + k) as u8,
            0x20,
            (6 + k) as u8,
            0xa0, // f64.add
            0x39,
            3,
            (k * 8) as u8,
        ]);
    }
    // Return XOR of all 4 stored f64 bit patterns.
    b_f64x4_mem.extend_from_slice(&[0x20, 1, 0x29, 3, 0]);
    for k in 1..4usize {
        b_f64x4_mem.extend_from_slice(&[0x20, 1, 0x29, 3, (k * 8) as u8, 0x85]);
    }

    // f6(scale: f64) -> i64: `scale` enters in `Xmm0`! In-place interleaved 4-wide `a[0..4] *= scale`,
    // exercising `Op::F64x4BinMem { rhs_is_splat: true }` and verifying `Xmm0` preservation on SSE2!
    let mut b_f64x4_splat = Vec::new();
    // Interleaved in-place `a[k] = a[k] * scale` (k = 0..4) using local 1 = base (4224).
    b_f64x4_splat.push(0x41);
    leb_i32(&mut b_f64x4_splat, 4224);
    b_f64x4_splat.extend_from_slice(&[0x21, 1]);
    for k in 0..4usize {
        b_f64x4_splat.extend_from_slice(&[
            0x20,
            1,
            0x20,
            1,
            0x2b,
            3,
            (k * 8) as u8,
            0x20,
            0,    // scale (in Xmm0!)
            0xa2, // f64.mul
            0x39,
            3,
            (k * 8) as u8,
        ]);
    }
    // Also use `scale` AFTER the F64x4BinMem to verify Xmm0 was restored intact!
    b_f64x4_splat.extend_from_slice(&[0x20, 0, 0xbd]); // i64.reinterpret(scale)
    for k in 0..4usize {
        b_f64x4_splat.extend_from_slice(&[0x20, 1, 0x29, 3, (k * 8) as u8, 0x85]);
    }

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f], &[0x7e]), (&[0x7c], &[0x7e])]),
        func_sec(&[0, 0, 0, 0, 0, 1, 2]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("blur3_d3", 0, 0),
            ("blur3_shr2", 0, 1),
            ("blur3_d2", 0, 2),
            ("blur3_overlap", 0, 3),
            ("magic_div_loop", 0, 4),
            ("f64x4_mem", 0, 5),
            ("f64x4_splat", 0, 6),
        ]),
        code_sec(&[
            enc_body(&[(3, 0x7f)], &b_blur3_d3),
            enc_body(&[(3, 0x7f)], &b_blur3_shr2),
            enc_body(&[(3, 0x7f)], &b_blur3_d2),
            enc_body(&[(3, 0x7f)], &b_blur3_overlap),
            enc_body(&[(3, 0x7f)], &b_magic),
            enc_body(&[(1, 0x7f), (8, 0x7c), (2, 0x7f)], &b_f64x4_mem),
            enc_body(&[(1, 0x7f)], &b_f64x4_splat),
        ]),
        section(11, &data_sec),
    ]);

    // Verify IR passes actually emitted `MemByteBlur3Div` (for d=3 & shr2, NOT d=2) and `F64x4BinMem`!
    {
        let validated = wtime_validate::validate(
            &wasm,
            &super::module::x64_validate_features(),
            &super::module::x64_validate_limits(),
        )
        .unwrap();
        let decoded = validated.decoded();
        let module = super::module::admit_x64_module(decoded).unwrap();
        let mut irs = Vec::new();
        for di in 0..decoded.code.len() {
            irs.push(super::ir::lower_wasm_to_ir(decoded, &module, di).unwrap());
        }
        let effects = super::opt::compute_module_effects(&irs, &module, None).unwrap();
        for ir in &mut irs {
            super::opt::optimize_func_stage2(ir, &module, &effects, None).unwrap();
            super::verify::verify_ir(ir, &module).unwrap();
        }
        let has_blur = |fi: usize| {
            irs[fi].blocks.iter().any(|bb| {
                bb.insts
                    .iter()
                    .any(|ins| matches!(ins.op, super::ir::Op::MemByteBlur3Div { .. }))
            })
        };
        let has_f64x4 = |fi: usize| {
            irs[fi].blocks.iter().any(|bb| {
                bb.insts
                    .iter()
                    .any(|ins| matches!(ins.op, super::ir::Op::F64x4BinMem { .. }))
            })
        };
        assert!(has_blur(0), "blur3_d3 should emit Op::MemByteBlur3Div");
        assert!(has_blur(1), "blur3_shr2 should emit Op::MemByteBlur3Div");
        assert!(
            !has_blur(2),
            "blur3_d2 must NOT emit Op::MemByteBlur3Div (saturation hazard)"
        );
        let fmt_ops = |fi: usize| {
            irs[fi]
                .blocks
                .iter()
                .map(|b| b.insts.iter().map(|i| (i.res, i.op)).collect::<Vec<_>>())
                .collect::<Vec<_>>()
        };
        assert!(
            has_f64x4(5),
            "f64x4_mem should emit Op::F64x4BinMem; ir={:?}",
            fmt_ops(5)
        );
        assert!(
            has_f64x4(6),
            "f64x4_splat should emit Op::F64x4BinMem; ir={:?}",
            fmt_ops(6)
        );
    }

    let calls = vec![
        c("blur3_d3", ArgSpec::I32(0)),
        c("blur3_d3", ArgSpec::I32(1)),
        c("blur3_d3", ArgSpec::I32(2)),
        c("blur3_d3", ArgSpec::I32(3)),
        c("blur3_d3", ArgSpec::I32(16)),
        c("blur3_d3", ArgSpec::I32(17)),
        c("blur3_d3", ArgSpec::I32(18)),
        c("blur3_d3", ArgSpec::I32(31)),
        c("blur3_d3", ArgSpec::I32(32)),
        c("blur3_d3", ArgSpec::I32(67)),
        c("blur3_d3", ArgSpec::I32(130)),
        c("blur3_shr2", ArgSpec::I32(67)),
        c("blur3_d2", ArgSpec::I32(64)),
        c("blur3_overlap", ArgSpec::I32(8)),
        c("blur3_overlap", ArgSpec::I32(40)),
        c("magic_div_loop", ArgSpec::I32(0)),
        c("magic_div_loop", ArgSpec::I32(64)),
        c("f64x4_mem", ArgSpec::I32(0)),
        c("f64x4_mem", ArgSpec::I32(1)),
        c("f64x4_splat", ArgSpec::F64((-3.5f64).to_bits())),
        c("f64x4_splat", ArgSpec::F64((-0.0f64).to_bits())),
    ];
    assert_oracle_matrix(
        "step3_avx2_blur3_magic_f64x4",
        &wasm,
        &calls,
        &[],
        &[(512, 130), (1024, 67), (1536, 64), (4096, 160)],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_stage7_relaxed_simd_tail_call_axpy_mem64_and_fixtures() {
    use super::tests_unit::{
        build_axpy_edge_test_wasm, build_mem64_1branch_test_wasm, build_relaxed_simd_test_wasm,
        build_tail_call_test_wasm,
    };

    // 1. ALL 20 relaxed SIMD opcodes (`0xfd 0x100..=0x113`) bit-exact across all 4 cells.
    let relaxed_wasm = build_relaxed_simd_test_wasm();
    assert_oracle_matrix(
        "stage7_relaxed_simd_all20",
        &relaxed_wasm,
        &[
            c("test_relaxed", ArgSpec::I32(0)),
            c("test_relaxed", ArgSpec::I32(1)),
            c("test_relaxed", ArgSpec::I32(2)),
        ],
        &[],
        &[(64, 320)],
    );

    // 2. `tail_call` (`return_call` + `return_call_indirect`): deep O(1) mutual recursion (200k
    //    steps proves constant stack space vs 8 MiB guest stack!), high-arity stack args (same
    //    and growing), overflow multi-value return buffers, and indirect traps.
    let tail_wasm = build_tail_call_test_wasm();
    assert_oracle_matrix(
        "stage7_tail_call",
        &tail_wasm,
        &[
            c("even", ArgSpec::I32(0)),
            c("even", ArgSpec::I32(1)),
            c("even", ArgSpec::I32(200_000)),
            c("even", ArgSpec::I32(200_001)),
            c("even_ind", ArgSpec::I32(0)),
            c("even_ind", ArgSpec::I32(50_000)),
            c("even_ind", ArgSpec::I32(50_001)),
            c("grow_arity", ArgSpec::I32(0)),
            c("grow_arity", ArgSpec::I32(5)),
            c("grow_arity", ArgSpec::I32(20_000)),
            c("check_multiret", ArgSpec::I64(100)),
            c("check_multiret", ArgSpec::I64(-42)),
            c("grow_multiret", ArgSpec::I32(0)),
            c("grow_multiret", ArgSpec::I32(10_000)),
            c("ind_trap", ArgSpec::I32(5)),  // null slot
            c("ind_trap", ArgSpec::I32(4)),  // bad signature
            c("ind_trap", ArgSpec::I32(99)), // table OOB
        ],
        &[],
        &[],
    );

    // 3. `Op::F64AxpyLoop` edge cases (add/sub, counts 0..17, dst==src, forward/backward overlap, OOB partial store trap).
    let axpy_wasm = build_axpy_edge_test_wasm();
    let mut axpy_calls: Vec<OracleCall> = (0..=10)
        .chain([20, 21, 22, 23, 99])
        .map(|k| c("run_case", ArgSpec::I32(k)))
        .collect();
    assert_oracle_matrix(
        "stage7_f64_axpy_edges",
        &axpy_wasm,
        &axpy_calls,
        &[],
        &[(0, 512), (65520, 16)],
    );
    axpy_calls.clear();

    // 4. Growable `memory64` 1-branch bounds checks (`mem_min_bytes >= end_off`) + 2-branch fallback + wrap traps.
    let mem64_wasm = build_mem64_1branch_test_wasm();
    assert_oracle_matrix(
        "stage7_mem64_1branch",
        &mem64_wasm,
        &[
            c("load_off0", ArgSpec::I64(0)),
            c("load_off0", ArgSpec::I64(65528)),
            c("load_off0", ArgSpec::I64(65529)),
            c("load_off0", ArgSpec::I64(-1)),
            c("store_load_off8", ArgSpec::I64(0)),
            c("store_load_off8", ArgSpec::I64(65520)),
            c("store_load_off8", ArgSpec::I64(65521)),
            c("store_load_off8", ArgSpec::I64(-8)),
            c("load_off_big", ArgSpec::I64(0)),
            c("grow_store_load_off8", ArgSpec::I64(70000)),
            c("grow_store_load_off8", ArgSpec::I64(131056)),
            c("load_off_big", ArgSpec::I64(0)),
            c("load_off_big", ArgSpec::I64(-1)),
        ],
        &[],
        &[(0, 64)],
    );

    // 5. New execution benchmark fixtures (`matmul_f64.wasm`, `heapsort_i32.wasm`) bit-exact parity.
    for (name, arg) in [("matmul_f64", 32), ("heapsort_i32", 256)] {
        let wasm = std::fs::read(
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join(format!("fixtures/{name}.wasm")),
        )
        .unwrap_or_else(|e| panic!("read fixtures/{name}.wasm: {e}"));
        assert_oracle_matrix(
            &format!("stage7_fixture_{name}"),
            &wasm,
            &[
                c("run", ArgSpec::I32(0)),
                c("run", ArgSpec::I32(1)),
                c("run", ArgSpec::I32(arg)),
            ],
            &[],
            &[],
        );
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_x64_simd_spill_swap_and_self_alias_hardening() {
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
    fn push_simd(code: &mut Vec<u8>, sub: u8) {
        code.push(0xfd);
        if sub < 0x80 {
            code.push(sub);
        } else {
            code.push((sub & 0x7f) | 0x80);
            code.push(sub >> 7);
        }
    }
    fn push_v128_const(code: &mut Vec<u8>, bytes: [u8; 16]) {
        push_simd(code, 0x0c);
        code.extend_from_slice(&bytes);
    }
    fn push_fold_v128_to_i32(code: &mut Vec<u8>, v_local: u8) {
        // Fold all 4 i32 lanes of `v_local` via prime multipliers so every byte matters.
        for (lane, mult) in [(0u8, 1i32), (1, 31), (2, 131), (3, 521)] {
            code.extend_from_slice(&[0x20, v_local]);
            push_simd(code, 0x1b); // i32x4.extract_lane
            code.push(lane);
            if mult != 1 {
                code.push(0x41);
                push_sleb_i32(code, mult);
                code.push(0x6c); // i32.mul
            }
            if lane > 0 {
                code.push(0x6a); // i32.add
            }
        }
    }

    // Export 0 (`simd_spill_ops(arg: i32) -> i32`):
    // Keeps 22 live `v128` locals (`local 1..=22`) across the function so regalloc spills many
    // of them (forcing `b == SFP2` with `dst == a == SFP1` and `dst == a` reg + `b == SFP2`).
    // Exercises every swapped/unsigned-compare/andnot/pmin/pmax binary SIMD op category.
    let mut spill_body = Vec::new();
    // Initialize locals 1..=22 from `arg` so nothing constant-folds.
    for i in 1u8..=22 {
        spill_body.extend_from_slice(&[0x20, 0, 0x41]);
        push_sleb_i32(&mut spill_body, i32::from(i) * 17 - 9);
        spill_body.push(0x6a); // arg + (i*17 - 9)
        push_simd(&mut spill_body, 0x11); // i32x4.splat
        let mut pat = [0u8; 16];
        for (k, slot) in pat.iter_mut().enumerate() {
            *slot = i.wrapping_mul(29).wrapping_add((k as u8).wrapping_mul(13));
        }
        push_v128_const(&mut spill_body, pat);
        push_simd(&mut spill_body, 0x51); // v128.xor
        // Clamp exponent bits so every lane is simultaneously a finite non-NaN f32 & f64 AND
        // diverse signed/unsigned i8/i16/i32/i64 bytes (preserving sign bit 31/63).
        push_v128_const(
            &mut spill_body,
            [
                0xff, 0xff, 0xff, 0xbf, 0xff, 0xff, 0xff, 0xbf, 0xff, 0xff, 0xff, 0xbf, 0xff, 0xff,
                0xff, 0xbf,
            ],
        );
        push_simd(&mut spill_body, 0x4e); // v128.and
        push_v128_const(
            &mut spill_body,
            [
                0x00, 0x00, 0x80, 0x3e, 0x00, 0x00, 0x80, 0x3e, 0x00, 0x00, 0x80, 0x3e, 0x00, 0x00,
                0x80, 0x3e,
            ],
        );
        push_simd(&mut spill_body, 0x50); // v128.or
        spill_body.extend_from_slice(&[0x21, i]); // local.set i
    }
    // `local 23` = accumulator v128 = local 1
    spill_body.extend_from_slice(&[0x20, 1, 0x21, 23]);

    // All 29 swapped/ucmp/andnot/pmin/pmax opcodes, run with BOTH `(spilled_a, spilled_b)` and
    // `(early_a, spilled_b)` into a live accumulator so every `(dst, a, b)` spill combination hits.
    let swap_ops: &[u8] = &[
        0x25, 0x26, 0x28, 0x2a, 0x2b, 0x2c, // i8x16: lt_s, lt_u, gt_u, le_u, ge_s, ge_u
        0x2f, 0x30, 0x32, 0x34, 0x35, 0x36, // i16x8: lt_s, lt_u, gt_u, le_u, ge_s, ge_u
        0x39, 0x3a, 0x3c, 0x3e, 0x3f, 0x40, // i32x4: lt_s, lt_u, gt_u, le_u, ge_s, ge_u
        0x44, 0x46, // f32x4: gt, ge
        0x4a, 0x4c, // f64x2: gt, ge
        0x4f, // v128.andnot
        0xd8, 0xdb, // i64x2: lt_s, ge_s
        0xea, 0xeb, // f32x4: pmin, pmax
        0xf6, 0xf7, // f64x2: pmin, pmax
    ];
    for (idx, &sub) in swap_ops.iter().enumerate() {
        let a_loc = 18u8 + ((idx as u8) % 5); // high locals -> spilled (SFP1)
        let b_loc = 17u8 - ((idx as u8) % 4); // distinct high locals -> spilled (SFP2)
        // Result feeds straight into `local 24` (spilled) then XOR-folded into `local 23`!
        spill_body.extend_from_slice(&[0x20, a_loc, 0x20, b_loc]);
        push_simd(&mut spill_body, sub);
        spill_body.extend_from_slice(&[0x21, 24]);
        spill_body.extend_from_slice(&[0x20, 23, 0x20, 24]);
        push_simd(&mut spill_body, 0xae); // i32x4.add
        spill_body.extend_from_slice(&[0x21, 23]);

        // Also test early (likely-register) `a` with spilled `b` where `dst` can reuse `a`'s reg!
        let reg_loc = 1u8 + ((idx as u8) % 4);
        spill_body.extend_from_slice(&[0x20, reg_loc, 0x20, a_loc]);
        push_simd(&mut spill_body, sub);
        spill_body.extend_from_slice(&[0x20, 23]);
        push_simd(&mut spill_body, 0x51); // v128.xor
        spill_body.extend_from_slice(&[0x21, 23]);
    }
    // Keep ALL 22 locals live until the end of the function so regalloc cannot free them early!
    for i in 1u8..=22 {
        spill_body.extend_from_slice(&[0x20, 23, 0x20, i]);
        push_simd(&mut spill_body, 0x51); // v128.xor
        spill_body.extend_from_slice(&[0x21, 23]);
    }
    push_fold_v128_to_i32(&mut spill_body, 23);

    // Export 1 (`simd_self_alias(arg: i32) -> i32`):
    // Exercises in-place squaring `op(x, x)` with zero register pressure (single live `v128`
    // dead immediately at `op`, forcing `dst == a == b` in regalloc) for all 12 `extmul` ops
    // AND `i64x2.mul`!
    let self_alias_ops: &[u8] = &[
        0x9c, 0x9d, 0x9e, 0x9f, // i16x8.extmul_{low,high}_i8x16_{s,u}
        0xbc, 0xbd, 0xbe, 0xbf, // i32x4.extmul_{low,high}_i16x8_{s,u}
        0xdc, 0xdd, 0xde, 0xdf, // i64x2.extmul_{low,high}_i32x4_{s,u}
        0xd5, // i64x2.mul
    ];
    let mut self_body = Vec::new();
    // local 1 (i32) = acc, local 2 (v128) = tmp
    self_body.extend_from_slice(&[0x41, 0, 0x21, 1]);
    for (idx, &sub) in self_alias_ops.iter().enumerate() {
        // Compute a fresh `x` from `arg` so `x`'s live range starts here and ends at `op(x, x)`.
        self_body.extend_from_slice(&[0x20, 0, 0x41]);
        push_sleb_i32(&mut self_body, (idx as i32) * 37 + 5);
        self_body.push(0x6a);
        push_simd(&mut self_body, 0x11); // i32x4.splat
        let mut pat = [0u8; 16];
        for (k, slot) in pat.iter_mut().enumerate() {
            *slot = ((idx as u8).wrapping_mul(19))
                .wrapping_add((k as u8).wrapping_mul(23))
                .wrapping_add(0x81);
        }
        push_v128_const(&mut self_body, pat);
        push_simd(&mut self_body, 0x51); // v128.xor
        self_body.extend_from_slice(&[0x22, 2, 0x20, 2]); // local.tee 2; local.get 2
        push_simd(&mut self_body, sub); // op(x, x) -> dst aliases x!
        self_body.extend_from_slice(&[0x21, 2]);
        // Fold result into `acc` (`local 1`): `acc = acc * 131 + fold(local 2)`
        self_body.extend_from_slice(&[0x20, 1, 0x41]);
        push_sleb_i32(&mut self_body, 131);
        self_body.push(0x6c);
        push_fold_v128_to_i32(&mut self_body, 2);
        self_body.extend_from_slice(&[0x6a, 0x21, 1]);
    }
    self_body.extend_from_slice(&[0x20, 1]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        export_sec(&[("simd_spill_ops", 0, 0), ("simd_self_alias", 0, 1)]),
        code_sec(&[
            enc_body(&[(24, 0x7b)], &spill_body),
            enc_body(&[(1, 0x7f), (1, 0x7b)], &self_body),
        ]),
    ]);
    let c = |export: &str, arg: ArgSpec| OracleCall {
        export: export.into(),
        arg,
        ret_mode: RetMode::Exact,
    };
    assert_oracle_matrix(
        "x64_simd_spill_swap_and_self_alias",
        &wasm,
        &[
            c("simd_spill_ops", ArgSpec::I32(0)),
            c("simd_spill_ops", ArgSpec::I32(1234567)),
            c("simd_spill_ops", ArgSpec::I32(-9876543)),
            c("simd_self_alias", ArgSpec::I32(0)),
            c("simd_self_alias", ArgSpec::I32(42)),
            c("simd_self_alias", ArgSpec::I32(-777777)),
        ],
        &[],
        &[],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_paired_f64_roots_and_word_carry() {
    // roots(x) writes sqrt([x,-0]), sqrt([16,x]), then sqrt(sqrt([x,-0])).
    // Each 128-bit result stays live until all three are in registers.
    let mut roots = vec![0x20, 0];
    push_simd_op(&mut roots, 0xfd14); // f64x2.splat
    roots.push(0x44);
    roots.extend_from_slice(&(-0.0f64).to_le_bytes());
    push_simd_op(&mut roots, 0xfd22); // f64x2.replace_lane
    roots.push(1);
    push_simd_op(&mut roots, 0xfdef);
    roots.extend_from_slice(&[0x21, 1, 0x44]);
    roots.extend_from_slice(&16.0f64.to_le_bytes());
    push_simd_op(&mut roots, 0xfd14);
    roots.extend_from_slice(&[0x20, 0]);
    push_simd_op(&mut roots, 0xfd22);
    roots.push(1);
    push_simd_op(&mut roots, 0xfdef);
    roots.extend_from_slice(&[0x21, 2, 0x20, 1]);
    push_simd_op(&mut roots, 0xfdef);
    roots.extend_from_slice(&[0x21, 3]);
    for local in 1..=3 {
        roots.extend_from_slice(&[0x41, 0, 0x20, local]);
        push_simd_op(&mut roots, 0xfd0b); // v128.store
        roots.extend_from_slice(&[4, (local - 1) * 16]);
    }
    roots.extend_from_slice(&[0x41, 0]);

    // Return the wrapped sum XOR its carry bit. The second addend varies with x.
    let add = [
        0x20, 0, 0x20, 0, 0x42, 13, 0x89, 0x7c, 0x22, 1, // s = x + rotl(x,13)
        0x20, 0, 0x54, 0xad, 0x20, 1, 0x85, // u64(s < x) XOR s
    ];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7c], &[0x7f]), (&[0x7e], &[0x7e])]),
        func_sec(&[0, 1]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("roots", 0, 0), ("add", 0, 1), ("wtime:memory", 2, 0)]),
        code_sec(&[enc_body(&[(3, 0x7b)], &roots), enc_body(&[(1, 0x7e)], &add)]),
    ]);
    let mut calls = vec![OracleCall {
        export: "roots".into(),
        arg: ArgSpec::F64(81.0f64.to_bits()),
        ret_mode: RetMode::Exact,
    }];
    for x in [0, 1, -1, i64::MIN, i64::MAX, 0x1234_5678_1234_5678] {
        calls.push(OracleCall {
            export: "add".into(),
            arg: ArgSpec::I64(x),
            ret_mode: RetMode::Exact,
        });
    }
    assert_oracle_matrix("paired_roots_word_carry", &wasm, &calls, &[], &[(0, 48)]);

    // Check code generation as well as parity: identical answers can also come
    // from silently taking the 128-bit fallback on a capable target.
    for has_avx2 in [false, true] {
        let opts = X64CompileOptions {
            isa: TargetIsa {
                has_avx2,
                ..Default::default()
            },
            opt: true,
            verify: true,
            ..Default::default()
        };
        let image = compile_wasm_to_x64_so(&wasm, &opts).unwrap();
        let wide_root = image.windows(5).any(|w| {
            w[0] == 0xc4
                && w[1] & 0x1f == 1
                && w[2] & 0x7f == 0x7d
                && w[3] == 0x51
                && w[4] & 0xc0 == 0xc0
        });
        assert_eq!(wide_root, has_avx2, "VEX.256.66.0F 51 /r (vsqrtpd)");
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_x64_mixed_fp_and_simd_loop_pressure() {
    let mut body = Vec::new();
    for local in 1..=21 {
        body.push(0x41);
        leb_i32(&mut body, 16 * i32::from(local));
        match local {
            1..=7 => body.extend([0x2a, 2, 0]),  // f32.load
            8..=14 => body.extend([0x2b, 3, 0]), // f64.load
            _ => body.extend([0xfd, 0, 4, 0]),   // v128.load
        }
        body.extend([0x21, local]);
    }
    body.extend([0x02, 0x40, 0x03, 0x40]); // block; loop
    body.extend([0x20, 0, 0x41, 0, 0x4c, 0x0d, 1]); // exit if count <= 0
    for local in 1..=21 {
        body.extend([0x20, local, 0x20, 0, 0x41, local, 0x6a]);
        match local {
            1..=7 => body.extend([0xb2, 0x92]),  // f32.convert_i32_s; f32.add
            8..=14 => body.extend([0xb7, 0xa1]), // f64.convert_i32_s; f64.sub
            _ => {
                push_simd_op(&mut body, 0xfd11); // i32x4.splat
                push_simd_op(&mut body, 0xfdae); // i32x4.add
            }
        }
        body.extend([0x21, local]);
    }
    body.extend([0x20, 0, 0x41, 1, 0x6b, 0x21, 0, 0x0c, 0, 0x0b, 0x0b]);
    body.extend([0x41, 0]);
    for local in 1..=21 {
        // Hash every carried value into the scalar result, using the high f64 bits.
        body.extend([0x41, 31, 0x6c, 0x20, local]);
        match local {
            1..=7 => body.push(0xbc),
            8..=14 => body.extend([0xbd, 0x42, 32, 0x88, 0xa7]),
            _ => body.extend([0xfd, 27, local % 4]),
        }
        body.push(0x73);
    }
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("run", 0, 0)]),
        code_sec(&[enc_body(&[(7, 0x7d), (7, 0x7c), (7, 0x7b)], &body)]),
    ]);
    let calls = [-1, 0, 1, 2, 9, 37].map(|arg| c("run", ArgSpec::I32(arg)));
    assert_oracle_matrix("mixed_fp_simd", &wasm, &calls, &[], &[]);
}
