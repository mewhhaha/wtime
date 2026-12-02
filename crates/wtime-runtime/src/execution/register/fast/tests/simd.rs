use super::*;

#[test]
fn fast_register_all_236_simd_and_20_relaxed_simd_full_parity() {
    use std::collections::BTreeSet;

    fn push_sleb_i32(out: &mut Vec<u8>, mut v: i32) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0) {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }
    fn emit_simd_op(out: &mut Vec<u8>, op: u16, covered: &mut BTreeSet<u16>) {
        covered.insert(op);
        let sub = if op >= 0xfd00 {
            u32::from(op - 0xfd00)
        } else {
            u32::from(op - 0xfa00 + 0x100)
        };
        out.push(0xfd);
        leb_u32(out, sub);
    }
    fn push_v128(out: &mut Vec<u8>, bytes: [u8; 16], covered: &mut BTreeSet<u16>) {
        emit_simd_op(out, 0xfd0c, covered);
        out.extend_from_slice(&bytes);
    }
    fn load_v(out: &mut Vec<u8>, off: i32, covered: &mut BTreeSet<u16>) {
        out.push(0x41);
        push_sleb_i32(out, off);
        emit_simd_op(out, 0xfd00, covered);
        out.extend_from_slice(&[0, 0]);
    }
    fn store_v(out: &mut Vec<u8>, out_off: &mut i32, covered: &mut BTreeSet<u16>) {
        // Stack has [v128]; stash in local 1, store at *out_off, advance *out_off += 16.
        out.extend_from_slice(&[0x21, 1, 0x41]);
        push_sleb_i32(out, *out_off);
        out.extend_from_slice(&[0x20, 1]);
        emit_simd_op(out, 0xfd0b, covered);
        out.extend_from_slice(&[0, 0]);
        *out_off += 16;
    }

    let mut covered: BTreeSet<u16> = BTreeSet::new();
    let mut out_off: i32 = 512;

    // Types:
    // 0: (i32) -> (i32)
    // 1: (i32, v128) -> (v128, i32)
    // 2: (v128, i32) -> (v128)
    let types = vec![
        3, 0x60, 1, 0x7f, 1, 0x7f, // 0
        0x60, 2, 0x7f, 0x7b, 2, 0x7b, 0x7f, // 1
        0x60, 2, 0x7b, 0x7f, 1, 0x7b, // 2
    ];
    // Import 0: env::host_vec (v128, i32) -> (v128) (exercises live v128 bail + resume!)
    let mut imps = vec![1];
    for s in ["env", "host_vec"] {
        leb_u32(&mut imps, s.len() as u32);
        imps.extend_from_slice(s.as_bytes());
    }
    imps.extend_from_slice(&[0x00, 2]);

    // Defined functions (indices 1..=7):
    // 1 (type 0): f_mem_lanes_unary(seed) -> acc
    // 2 (type 0): f_bin_tern_relaxed(shift) -> end_off
    // 3 (type 1): vec_callee(tag, v) -> (v ^ const, tag + 1)
    // 4 (type 1): vec_tail_step(n, v) -> (v', n') (tail calls self & indirect!)
    // 5 (type 0): cfg_calls_globals_bail(x) -> i32 (v128 globals, select, multivalue block, call, return_call, host bail!)
    // 6 (type 0): simd_oob_trap(addr) -> i32
    // 7 (type 0): multi_mem64_simd(addr) -> i32
    let funcs = vec![7, 0, 0, 1, 1, 0, 0, 0];
    let tables = vec![1, 0x70, 0x00, 2]; // table 0: funcref min=2
    let elem = vec![1, 0x00, 0x41, 0x00, 0x0b, 2, 3, 4];
    // 3 memories: mem0 (32-bit, 2 pages), mem1 (32-bit, 1 page), mem2 (64-bit, 1 page)
    let mems = vec![3, 0x00, 2, 0x00, 1, 0x04, 1];
    // 1 mutable v128 global initialized to [1..=16]
    let mut globals = vec![1, 0x7b, 0x01, 0xfd, 0x0c];
    for i in 1u8..=16 {
        globals.push(i);
    }
    globals.push(0x0b);

    let mut exps = vec![6];
    for (name, kind, idx) in [
        ("memory", 2u8, 0u32),
        ("f_mem_lanes_unary", 0, 1),
        ("f_bin_tern_relaxed", 0, 2),
        ("cfg_calls_globals_bail", 0, 5),
        ("simd_oob_trap", 0, 6),
        ("multi_mem64_simd", 0, 7),
    ] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(kind);
        leb_u32(&mut exps, idx);
    }

    // Active data segment initializing mem0[0..256] with rich int/float/signed/NaN patterns.
    let mut init_bytes = Vec::new();
    // 0: 16 bytes mixed signs
    init_bytes.extend_from_slice(&[
        0x00, 0x01, 0x7f, 0x80, 0xff, 0xfe, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x42,
        0xa5,
    ]);
    // 16: second integer pattern
    init_bytes.extend_from_slice(&[
        0x01, 0xff, 0x80, 0x7f, 0x00, 0x02, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99,
        0xaa,
    ]);
    // 32: 4 f32 values [1.5, -2.25, 0.0, -0.0]
    for f in [1.5f32, -2.25, 0.0, -0.0] {
        init_bytes.extend_from_slice(&f.to_le_bytes());
    }
    // 48: 4 f32 values [3.25, 0.5, f32::INFINITY, 1e10]
    for f in [3.25f32, 0.5, f32::INFINITY, 1e10] {
        init_bytes.extend_from_slice(&f.to_le_bytes());
    }
    // 64: 2 f64 values [1.5, -3.75]
    for f in [1.5f64, -3.75] {
        init_bytes.extend_from_slice(&f.to_le_bytes());
    }
    // 80: 2 f64 values [0.25, -0.0]
    for f in [0.25f64, -0.0] {
        init_bytes.extend_from_slice(&f.to_le_bytes());
    }
    // 96: all-nonzero vector for all_true
    init_bytes.extend_from_slice(&[0x03; 16]);
    let mut data_sec = vec![1, 0x00, 0x41, 0x00, 0x0b];
    leb_u32(&mut data_sec, init_bytes.len() as u32);
    data_sec.extend_from_slice(&init_bytes);

    // ---- Body 1: f_mem_lanes_unary(seed: i32) -> i32 (locals: 1:v128, 2:i32 acc) ----
    let mut b1 = Vec::new();
    let mix_i32 = |out: &mut Vec<u8>| {
        out.extend_from_slice(&[0x20, 2, 0x41, 31, 0x6c, 0x6a, 0x21, 2]);
    };
    // All 10 non-lane SIMD loads: 0xfd00..=0xfd0a, 0xfd5c, 0xfd5d
    for op in [
        0xfd00u16, 0xfd01, 0xfd02, 0xfd03, 0xfd04, 0xfd05, 0xfd06, 0xfd07, 0xfd08, 0xfd09, 0xfd0a,
        0xfd5c, 0xfd5d,
    ] {
        b1.extend_from_slice(&[0x41, 0]);
        emit_simd_op(&mut b1, op, &mut covered);
        b1.extend_from_slice(&[0, 0]);
        store_v(&mut b1, &mut out_off, &mut covered);
    }
    // All 4 load*_lane (0xfd54..=0xfd57) and 4 store*_lane (0xfd58..=0xfd5b)
    for (op, lane) in [(0xfd54u16, 13u8), (0xfd55, 5), (0xfd56, 2), (0xfd57, 1)] {
        b1.extend_from_slice(&[0x41, 0]);
        load_v(&mut b1, 16, &mut covered);
        emit_simd_op(&mut b1, op, &mut covered);
        b1.extend_from_slice(&[0, 0, lane]);
        store_v(&mut b1, &mut out_off, &mut covered);
    }
    for (op, lane) in [(0xfd58u16, 7u8), (0xfd59, 3), (0xfd5a, 1), (0xfd5b, 0)] {
        b1.push(0x41);
        push_sleb_i32(&mut b1, out_off);
        load_v(&mut b1, 0, &mut covered);
        emit_simd_op(&mut b1, op, &mut covered);
        b1.extend_from_slice(&[0, 0, lane]);
        out_off += 16;
    }
    // Shuffle (0xfd0d) & Swizzle (0xfd0e)
    load_v(&mut b1, 0, &mut covered);
    load_v(&mut b1, 16, &mut covered);
    emit_simd_op(&mut b1, 0xfd0d, &mut covered);
    b1.extend_from_slice(&[0, 17, 2, 19, 4, 21, 6, 23, 8, 25, 10, 27, 12, 29, 14, 31]);
    store_v(&mut b1, &mut out_off, &mut covered);
    load_v(&mut b1, 0, &mut covered);
    load_v(&mut b1, 16, &mut covered);
    emit_simd_op(&mut b1, 0xfd0e, &mut covered);
    store_v(&mut b1, &mut out_off, &mut covered);
    // All 6 splats (0xfd0f..=0xfd14)
    for op in [0xfd0fu16, 0xfd10, 0xfd11] {
        b1.extend_from_slice(&[0x20, 0]);
        emit_simd_op(&mut b1, op, &mut covered);
        store_v(&mut b1, &mut out_off, &mut covered);
    }
    b1.extend_from_slice(&[0x20, 0, 0xac]); // i64.extend_i32_s
    emit_simd_op(&mut b1, 0xfd12, &mut covered);
    store_v(&mut b1, &mut out_off, &mut covered);
    b1.extend_from_slice(&[0x20, 0, 0xb2]); // f32.convert_i32_s
    emit_simd_op(&mut b1, 0xfd13, &mut covered);
    store_v(&mut b1, &mut out_off, &mut covered);
    b1.extend_from_slice(&[0x20, 0, 0xb7]); // f64.convert_i32_s
    emit_simd_op(&mut b1, 0xfd14, &mut covered);
    store_v(&mut b1, &mut out_off, &mut covered);
    // All 8 extract_lane (0xfd15,16,18,19,1b,1d,1f,21)
    for (op, lane, cast) in [
        (0xfd15u16, 3u8, 0u8),
        (0xfd16, 4, 0),
        (0xfd18, 2, 0),
        (0xfd19, 5, 0),
        (0xfd1b, 3, 0),
        (0xfd1d, 1, 1), // i64 -> i32.wrap_i64
        (0xfd1f, 2, 2), // f32 -> i32.reinterpret_f32
        (0xfd21, 0, 3), // f64 -> i64.reinterpret_f64 + wrap
    ] {
        load_v(&mut b1, 0, &mut covered);
        emit_simd_op(&mut b1, op, &mut covered);
        b1.push(lane);
        match cast {
            1 => b1.push(0xa7),
            2 => b1.push(0xbc),
            3 => b1.extend_from_slice(&[0xbd, 0xa7]),
            _ => {}
        }
        mix_i32(&mut b1);
    }
    // All 6 replace_lane (0xfd17,1a,1c,1e,20,22)
    for (op, lane, kind) in [
        (0xfd17u16, 9u8, 0u8),
        (0xfd1a, 4, 0),
        (0xfd1c, 2, 0),
        (0xfd1e, 1, 1),
        (0xfd20, 3, 2),
        (0xfd22, 0, 3),
    ] {
        load_v(&mut b1, 0, &mut covered);
        match kind {
            0 => b1.extend_from_slice(&[0x20, 0]),
            1 => b1.extend_from_slice(&[0x20, 0, 0xac]),
            2 => b1.extend_from_slice(&[0x20, 0, 0xb2]),
            _ => b1.extend_from_slice(&[0x20, 0, 0xb7]),
        }
        emit_simd_op(&mut b1, op, &mut covered);
        b1.push(lane);
        store_v(&mut b1, &mut out_off, &mut covered);
    }
    // All 9 V128 -> I32 ops
    for op in [
        0xfd53u16, 0xfd63, 0xfd64, 0xfd83, 0xfd84, 0xfda3, 0xfda4, 0xfdc3, 0xfdc4,
    ] {
        for off in [0, 96] {
            load_v(&mut b1, off, &mut covered);
            emit_simd_op(&mut b1, op, &mut covered);
            mix_i32(&mut b1);
        }
    }
    // All 50 unary V128 -> V128 + 4 relaxed unary (0xfa01..=0xfa04)
    let unary_ops: &[u16] = &[
        0xfd4d, 0xfd5e, 0xfd5f, 0xfd60, 0xfd61, 0xfd62, 0xfd67, 0xfd68, 0xfd69, 0xfd6a, 0xfd74,
        0xfd75, 0xfd7a, 0xfd7c, 0xfd7d, 0xfd7e, 0xfd7f, 0xfd80, 0xfd81, 0xfd87, 0xfd88, 0xfd89,
        0xfd8a, 0xfd94, 0xfda0, 0xfda1, 0xfda7, 0xfda8, 0xfda9, 0xfdaa, 0xfdc0, 0xfdc1, 0xfdc7,
        0xfdc8, 0xfdc9, 0xfdca, 0xfde0, 0xfde1, 0xfde3, 0xfdec, 0xfded, 0xfdef, 0xfdf8, 0xfdf9,
        0xfdfa, 0xfdfb, 0xfdfc, 0xfdfd, 0xfdfe, 0xfdff, 0xfa01, 0xfa02, 0xfa03, 0xfa04,
    ];
    for &op in unary_ops {
        let src_off_mem = match op {
            0xfd5e | 0xfd74 | 0xfd75 | 0xfd7a | 0xfd94 | 0xfdec | 0xfded | 0xfdef | 0xfdfc
            | 0xfdfd | 0xfa03 | 0xfa04 => 64,
            0xfd5f
            | 0xfd67..=0xfd6a
            | 0xfde0
            | 0xfde1
            | 0xfde3
            | 0xfdf8
            | 0xfdf9
            | 0xfa01
            | 0xfa02 => 32,
            _ => 0,
        };
        load_v(&mut b1, src_off_mem, &mut covered);
        emit_simd_op(&mut b1, op, &mut covered);
        store_v(&mut b1, &mut out_off, &mut covered);
    }
    b1.extend_from_slice(&[0x20, 2]);

    // ---- Body 2: f_bin_tern_relaxed(shift: i32) -> i32 (locals: 1:v128) ----
    let mut b2 = Vec::new();
    // All 12 shifts
    for op in [
        0xfd6bu16, 0xfd6c, 0xfd6d, 0xfd8b, 0xfd8c, 0xfd8d, 0xfdab, 0xfdac, 0xfdad, 0xfdcb, 0xfdcc,
        0xfdcd,
    ] {
        load_v(&mut b2, 0, &mut covered);
        b2.extend_from_slice(&[0x20, 0]);
        emit_simd_op(&mut b2, op, &mut covered);
        store_v(&mut b2, &mut out_off, &mut covered);
    }
    // All 119 binary V128xV128 + 7 relaxed binary (0xfa00, 0xfa0d..=0xfa12)
    let bin_ops: &[u16] = &[
        0xfd23, 0xfd24, 0xfd25, 0xfd26, 0xfd27, 0xfd28, 0xfd29, 0xfd2a, 0xfd2b, 0xfd2c, 0xfd2d,
        0xfd2e, 0xfd2f, 0xfd30, 0xfd31, 0xfd32, 0xfd33, 0xfd34, 0xfd35, 0xfd36, 0xfd37, 0xfd38,
        0xfd39, 0xfd3a, 0xfd3b, 0xfd3c, 0xfd3d, 0xfd3e, 0xfd3f, 0xfd40, 0xfd41, 0xfd42, 0xfd43,
        0xfd44, 0xfd45, 0xfd46, 0xfd47, 0xfd48, 0xfd49, 0xfd4a, 0xfd4b, 0xfd4c, 0xfd4e, 0xfd4f,
        0xfd50, 0xfd51, 0xfd65, 0xfd66, 0xfd6e, 0xfd6f, 0xfd70, 0xfd71, 0xfd72, 0xfd73, 0xfd76,
        0xfd77, 0xfd78, 0xfd79, 0xfd7b, 0xfd82, 0xfd85, 0xfd86, 0xfd8e, 0xfd8f, 0xfd90, 0xfd91,
        0xfd92, 0xfd93, 0xfd95, 0xfd96, 0xfd97, 0xfd98, 0xfd99, 0xfd9b, 0xfd9c, 0xfd9d, 0xfd9e,
        0xfd9f, 0xfdae, 0xfdb1, 0xfdb5, 0xfdb6, 0xfdb7, 0xfdb8, 0xfdb9, 0xfdba, 0xfdbc, 0xfdbd,
        0xfdbe, 0xfdbf, 0xfdce, 0xfdd1, 0xfdd5, 0xfdd6, 0xfdd7, 0xfdd8, 0xfdd9, 0xfdda, 0xfddb,
        0xfddc, 0xfddd, 0xfdde, 0xfddf, 0xfde4, 0xfde5, 0xfde6, 0xfde7, 0xfde8, 0xfde9, 0xfdea,
        0xfdeb, 0xfdf0, 0xfdf1, 0xfdf2, 0xfdf3, 0xfdf4, 0xfdf5, 0xfdf6, 0xfdf7, 0xfa00, 0xfa0d,
        0xfa0e, 0xfa0f, 0xfa10, 0xfa11, 0xfa12,
    ];
    for &op in bin_ops {
        let (a_off, b_off) = match op {
            0xfd41..=0xfd46 | 0xfde4..=0xfdeb | 0xfa0d | 0xfa0e => (32, 48),
            0xfd47..=0xfd4c | 0xfdf0..=0xfdf7 | 0xfa0f | 0xfa10 => (64, 80),
            _ => (0, 16),
        };
        load_v(&mut b2, a_off, &mut covered);
        load_v(&mut b2, b_off, &mut covered);
        emit_simd_op(&mut b2, op, &mut covered);
        store_v(&mut b2, &mut out_off, &mut covered);
    }
    // All 10 ternary ops: 0xfd52 + 0xfa05..=0xfa0c + 0xfa13
    for op in [
        0xfd52u16, 0xfa05, 0xfa06, 0xfa07, 0xfa08, 0xfa09, 0xfa0a, 0xfa0b, 0xfa0c, 0xfa13,
    ] {
        let (a_off, b_off, c_off) = match op {
            0xfa05 | 0xfa06 => (32, 48, 32),
            0xfa07 | 0xfa08 => (64, 80, 64),
            _ => (0, 16, 96),
        };
        load_v(&mut b2, a_off, &mut covered);
        load_v(&mut b2, b_off, &mut covered);
        load_v(&mut b2, c_off, &mut covered);
        emit_simd_op(&mut b2, op, &mut covered);
        store_v(&mut b2, &mut out_off, &mut covered);
    }
    b2.push(0x41);
    push_sleb_i32(&mut b2, out_off);

    // ---- Body 3 (idx 3): vec_callee(tag: i32, v: v128) -> (v128, i32) ----
    let mut b3 = Vec::new();
    b3.extend_from_slice(&[0x20, 1]); // v
    push_v128(&mut b3, [0x5a; 16], &mut covered);
    emit_simd_op(&mut b3, 0xfd51, &mut covered); // v128.xor
    b3.extend_from_slice(&[0x20, 0, 0x41, 1, 0x6a]); // tag + 1

    // Verify ALL 236 SIMD + 20 Relaxed SIMD opcodes = 256 total!
    assert_eq!(
        covered.len(),
        256,
        "expected all 236 SIMD + 20 relaxed SIMD opcodes covered, got {}",
        covered.len()
    );

    // ---- Body 4 (idx 4): vec_tail_step(n: i32, v: v128) -> (v128, i32) ----
    // if n == 0 { return (v, 77) } else { return_call vec_tail_step(n - 1, v + splat(n)) }
    let mut b4 = Vec::new();
    b4.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x40]);
    b4.extend_from_slice(&[0x20, 1, 0x41, 0xcd, 0x00, 0x0f, 0x0b]); // return (v, 77)
    b4.extend_from_slice(&[0x20, 0, 0x41, 1, 0x6b]); // n - 1
    b4.extend_from_slice(&[0x20, 1, 0x20, 0]);
    emit_simd_op(&mut b4, 0xfd11, &mut covered); // i32x4.splat(n)
    emit_simd_op(&mut b4, 0xfdae, &mut covered); // i32x4.add
    b4.extend_from_slice(&[0x12, 4]); // return_call vec_tail_step

    // ---- Body 5 (idx 5): cfg_calls_globals_bail(x: i32) -> i32 ----
    // Mixes v128 global.get/set, v128 select (0x1b & 0x1c), multivalue block (i32, v128)->(v128, i32),
    // direct call, call_indirect, tail-call callee, AND host_vec bail with live v128 local + live v128 stack value!
    let mut b5 = Vec::new();
    // local 1 (v128) = global.get 0
    b5.extend_from_slice(&[0x23, 0, 0x22, 1]);
    // push [x, v1] into multivalue block type 1: (i32, v128) -> (v128, i32)
    b5.extend_from_slice(&[0x20, 0, 0x20, 1, 0x02, 1]);
    // Inside block: call_indirect type 1 table 0 (slot 0 = vec_callee)
    b5.extend_from_slice(&[0x41, 0, 0x11, 1, 0]);
    b5.push(0x0b); // end block -> stack has [v1, v_out, tag_out]
    b5.extend_from_slice(&[0x21, 2, 0x21, 3]); // local2(i32)=tag_out, local3(v128)=v_out; stack still has [v1]!
    // Call vec_tail_step(4, v_out) -> (v_tail, 77)
    b5.extend_from_slice(&[0x41, 4, 0x20, 3, 0x10, 4]);
    b5.extend_from_slice(&[0x20, 2, 0x6a, 0x21, 2]); // local2 += 77; stack has [v1, v_tail]
    // Typed select (0x1c [v128]) choosing between v1 and v_tail based on (x & 1)
    b5.extend_from_slice(&[0x20, 0, 0x41, 1, 0x71, 0x1c, 1, 0x7b]);
    // Keep a live v128 on stack AND call host_vec(selected, x) -> forces bail with live v128 local + stack!
    b5.extend_from_slice(&[0x22, 3, 0x20, 3, 0x20, 0, 0x10, 0]); // stack: [selected, host_res]
    // Untyped select (0x1b) choosing with (x & 2)
    b5.extend_from_slice(&[0x20, 0, 0x41, 2, 0x71, 0x1b]);
    // Store back into global 0 and extract lane 0 + lane 3 + local2
    b5.extend_from_slice(&[0x22, 1, 0x24, 0]);
    b5.extend_from_slice(&[0x20, 1, 0xfd, 0x1b, 0]); // i32x4.extract_lane 0
    b5.extend_from_slice(&[0x20, 1, 0xfd, 0x1b, 3, 0x6a]); // + lane 3
    b5.extend_from_slice(&[0x20, 2, 0x6a]); // + local2

    // ---- Body 6 (idx 6): simd_oob_trap(addr: i32) -> i32 ----
    let mut b6 = Vec::new();
    // Write 1 word at mem0[0] before potentially trapping on v128.load(addr)
    b6.extend_from_slice(&[0x41, 0, 0x41, 42, 0x36, 2, 0]);
    b6.extend_from_slice(&[0x20, 0, 0xfd, 0x00, 0, 0, 0xfd, 0x1b, 0]);

    // ---- Body 7 (idx 7): multi_mem64_simd(addr: i32) -> i32 ----
    // Store v128 to mem1[addr], load back, store to mem2[addr as i64], load back!
    let mut b7 = Vec::new();
    b7.extend_from_slice(&[0x20, 0]);
    load_v(&mut b7, 0, &mut covered);
    // v128.store align=0 | 0x40 (has memidx), memidx=1, offset=0
    b7.extend_from_slice(&[0xfd, 0x0b, 0x40, 1, 0]);
    // mem2 (i64 addr): store what we load from mem1
    b7.extend_from_slice(&[0x20, 0, 0xad]); // i64.extend_i32_u
    b7.extend_from_slice(&[0x20, 0, 0xfd, 0x00, 0x40, 1, 0]);
    b7.extend_from_slice(&[0xfd, 0x0b, 0x40, 2, 0]);
    // Load back from mem2 and extract lane 2
    b7.extend_from_slice(&[0x20, 0, 0xad, 0xfd, 0x00, 0x40, 2, 0, 0xfd, 0x1b, 2]);

    let mut code = vec![7];
    code.extend_from_slice(&body(&[(1, 0x7b), (1, 0x7f)], &b1));
    code.extend_from_slice(&body(&[(1, 0x7b)], &b2));
    code.extend_from_slice(&body(&[], &b3));
    code.extend_from_slice(&body(&[], &b4));
    code.extend_from_slice(&body(&[(1, 0x7b), (1, 0x7f), (1, 0x7b)], &b5));
    code.extend_from_slice(&body(&[], &b6));
    code.extend_from_slice(&body(&[], &b7));

    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(2, &imps),
        sec(3, &funcs),
        sec(4, &tables),
        sec(5, &mems),
        sec(6, &globals),
        sec(7, &exps),
        sec(9, &elem),
        sec(10, &code),
        sec(11, &data_sec),
    ]);

    let make_inst = |policy: ExecutionPolicy, fuel: Option<u64>| {
        let mut features = FeatureSet::all_phase3_core();
        features.tail_call = true;
        features.relaxed_simd = true;
        features.multi_memory = true;
        features.memory64 = true;
        let mut cfg = Config {
            features,
            ..Config::default()
        };
        cfg.limits.fuel = fuel;
        let engine = Engine::with_execution_policy(cfg, policy).unwrap();
        let module = engine.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for bi in 0..7 {
                assert!(
                    is_admitted(&module, bi),
                    "SIMD body {bi} must be natively admitted by register-executor"
                );
            }
        }
        let mut store = Store::new(&engine);
        let mut linker = Linker::new(&engine);
        let host_fn = store
            .create_host_func(
                crate::FuncType {
                    params: vec![ValType::V128, ValType::I32],
                    results: vec![ValType::V128],
                },
                |args| {
                    let (Value::V128(mut v), Value::I32(k)) = (args[0], args[1]) else {
                        panic!()
                    };
                    for b in &mut v.0 {
                        *b = b.wrapping_add(k as u8);
                    }
                    Ok(vec![Value::V128(v)])
                },
            )
            .unwrap();
        linker
            .define("env", "host_vec", External::Func(host_fn))
            .unwrap();
        let inst = linker.instantiate(&mut store, &module).unwrap();
        (store, inst)
    };

    // 1. Run ALL 256 SIMD + relaxed SIMD ops, control flow, host bail, multi-memory, memory64, and OOB traps!
    let (mut sd, id) = make_inst(ExecutionPolicy::Decoded, None);
    let (mut sr, ir) = make_inst(ExecutionPolicy::Register, None);
    for (name, arg) in [
        ("f_mem_lanes_unary", 0x1234_5678i32),
        ("f_bin_tern_relaxed", 5),
        ("cfg_calls_globals_bail", 3),
        ("cfg_calls_globals_bail", 2),
        ("multi_mem64_simd", 64),
        ("simd_oob_trap", 16),
        ("simd_oob_trap", 2 * 65536 - 8), // traps OOB!
    ] {
        let External::Func(fd) = id.export(&sd, name).unwrap() else {
            panic!()
        };
        let External::Func(fr) = ir.export(&sr, name).unwrap() else {
            panic!()
        };
        let od = sd.invoke(fd, &[Value::I32(arg)]);
        let or = sr.invoke(fr, &[Value::I32(arg)]);
        match (&od, &or) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "{name}({arg}) mismatch"),
            (Err(a), Err(b)) => {
                assert_eq!(
                    (a.kind, a.trap_code, &a.message),
                    (b.kind, b.trap_code, &b.message)
                )
            }
            _ => panic!("{name}({arg}): Decoded={od:?} != Register={or:?}"),
        }
        assert_eq!(sr.active_local_slots, 0);
    }
    let External::Memory(md) = id.export(&sd, "memory").unwrap() else {
        panic!()
    };
    let External::Memory(mr) = ir.export(&sr, "memory").unwrap() else {
        panic!()
    };
    assert_eq!(
        sd.read_memory(md, 0, out_off as usize).unwrap(),
        sr.read_memory(mr, 0, out_off as usize).unwrap(),
        "all-256 SIMD output memory buffer must match Decoded byte-for-byte!"
    );

    // 2. Exact source-level fuel prefix sweep across cfg_calls_globals_bail & simd_oob_trap!
    for fuel in 0..=75u64 {
        let (mut sd, id) = make_inst(ExecutionPolicy::Decoded, Some(fuel));
        let (mut sr, ir) = make_inst(ExecutionPolicy::Register, Some(fuel));
        let External::Func(fd) = id.export(&sd, "cfg_calls_globals_bail").unwrap() else {
            panic!()
        };
        let External::Func(fr) = ir.export(&sr, "cfg_calls_globals_bail").unwrap() else {
            panic!()
        };
        let od = sd.invoke(fd, &[Value::I32(5)]);
        let or = sr.invoke(fr, &[Value::I32(5)]);
        match (&od, &or) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "simd fuel={fuel}"),
            (Err(a), Err(b)) => {
                assert_eq!(
                    (a.kind, &a.message),
                    (b.kind, &b.message),
                    "simd fuel={fuel}"
                )
            }
            _ => panic!("simd fuel={fuel}: Decoded={od:?} != Register={or:?}"),
        }
        assert_eq!(
            sd.current_fuel, sr.current_fuel,
            "simd fuel={fuel} rem mismatch"
        );
        assert_eq!(sr.active_local_slots, 0);
    }
    // OOB SIMD load mid-block trap must leave exact earlier memory write and exact fuel!
    {
        let (mut sd, id) = make_inst(ExecutionPolicy::Decoded, Some(40));
        let (mut sr, ir) = make_inst(ExecutionPolicy::Register, Some(40));
        let External::Func(fd) = id.export(&sd, "simd_oob_trap").unwrap() else {
            panic!()
        };
        let External::Func(fr) = ir.export(&sr, "simd_oob_trap").unwrap() else {
            panic!()
        };
        let External::Memory(md) = id.export(&sd, "memory").unwrap() else {
            panic!()
        };
        let External::Memory(mr) = ir.export(&sr, "memory").unwrap() else {
            panic!()
        };
        let ed = sd.invoke(fd, &[Value::I32(2 * 65536 - 4)]).unwrap_err();
        let er = sr.invoke(fr, &[Value::I32(2 * 65536 - 4)]).unwrap_err();
        assert_eq!(
            (ed.kind, ed.trap_code, ed.message),
            (er.kind, er.trap_code, er.message)
        );
        assert_eq!(sd.current_fuel, sr.current_fuel);
        assert_eq!(
            sd.read_memory(md, 0, 16).unwrap(),
            sr.read_memory(mr, 0, 16).unwrap()
        );
    }
}

fn emit_v128_const(code: &mut Vec<u8>, bytes: [u8; 16]) {
    code.extend_from_slice(&[0xfd, 0x0c]);
    code.extend_from_slice(&bytes);
}

fn v128_from_f32s(lanes: [u32; 4]) -> [u8; 16] {
    let mut out = [0u8; 16];
    for (i, bits) in lanes.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&bits.to_le_bytes());
    }
    out
}

fn v128_from_f64s(lanes: [u64; 2]) -> [u8; 16] {
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&lanes[0].to_le_bytes());
    out[8..16].copy_from_slice(&lanes[1].to_le_bytes());
    out
}

#[test]
fn fast_register_unboxed_v128_fast_ops_nan_oob_fuel_and_mixed_ref_parity() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    // Types:
    //  0: (i32) -> i32                  (host callback "gc")
    //  1: (v128, v128, i32) -> v128     ("simd_ops": exercises all new unboxed v128 RegOps + NaN)
    //  2: (i32, v128) -> v128           ("simd_mem": v128.store + v128.load, OOB traps + fuel)
    //  3: (externref, i32, v128) -> (v128, externref, i32) ("mixed_ref": scalar + v128 + GC ref)
    //  4: (v128, v128, v128) -> v128    ("simd_fma": f32x4.mul + f32x4.add -> F32x4MulAdd)
    let mut type_sec = vec![5];
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 0
    type_sec.extend_from_slice(&[0x60, 3, 0x7b, 0x7b, 0x7f, 1, 0x7b]); // 1
    type_sec.extend_from_slice(&[0x60, 2, 0x7f, 0x7b, 1, 0x7b]); // 2
    type_sec.extend_from_slice(&[0x60, 3, 0x6f, 0x7f, 0x7b, 3, 0x7b, 0x6f, 0x7f]); // 3
    type_sec.extend_from_slice(&[0x60, 3, 0x7b, 0x7b, 0x7b, 1, 0x7b]); // 4

    let imp_sec = vec![1, 3, b'e', b'n', b'v', 2, b'g', b'c', 0x00, 0];
    let func_sec = vec![4, 1, 2, 3, 4];
    let mem_sec = vec![1, 0x00, 1]; // 1 page (64 KiB)
    // Active data segment so mem0 starts with written storage and promotes dense!
    let mut data_sec = vec![1, 0x00, 0x41, 0x00, 0x0b, 4, 1, 2, 3, 4];
    let _ = &mut data_sec;

    let mut exp_sec = vec![4];
    for (idx, name) in ["simd_ops", "simd_mem", "mixed_ref", "simd_fma"]
        .iter()
        .enumerate()
    {
        exp_sec.push(name.len() as u8);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(0x00);
        exp_sec.push((idx + 1) as u8); // func 0 is import
    }

    // Body 0 ("simd_ops"): (a: v128, b: v128, mode: i32) -> v128
    // Dispatch by `mode` across every unboxed v128 fast op so each op's exact bit pattern
    // (including NaN canonicalization / sNaN payload preservation) is tested individually!
    let mut s_code = Vec::new();
    let mut emit_case = |mode: i32, f: &dyn Fn(&mut Vec<u8>)| {
        s_code.extend_from_slice(&[0x20, 0x02, 0x41]);
        leb_u32(&mut s_code, mode as u32);
        s_code.extend_from_slice(&[0x46, 0x04, 0x40]); // if local2 == mode
        f(&mut s_code);
        s_code.extend_from_slice(&[0x0f, 0x0b]); // return; end
    };
    // 0..=3: f32x4.{add, sub, mul, div}
    for (m, sub) in [(0, 228u32), (1, 229), (2, 230), (3, 231)] {
        emit_case(m, &|c| {
            c.extend_from_slice(&[0x20, 0x00, 0x20, 0x01]);
            simd_op(c, sub);
        });
    }
    // 4..=5: f32x4.{abs, neg}
    for (m, sub) in [(4, 224u32), (5, 225)] {
        emit_case(m, &|c| {
            c.extend_from_slice(&[0x20, 0x00]);
            simd_op(c, sub);
        });
    }
    // 6..=9: f32x4.{min, max, pmin, pmax}
    for (m, sub) in [(6, 232u32), (7, 233), (8, 234), (9, 235)] {
        emit_case(m, &|c| {
            c.extend_from_slice(&[0x20, 0x00, 0x20, 0x01]);
            simd_op(c, sub);
        });
    }
    // 10..=15: f32x4.{eq, ne, lt, gt, le, ge}
    for (m, sub) in [
        (10, 65u32),
        (11, 66),
        (12, 67),
        (13, 68),
        (14, 69),
        (15, 70),
    ] {
        emit_case(m, &|c| {
            c.extend_from_slice(&[0x20, 0x00, 0x20, 0x01]);
            simd_op(c, sub);
        });
    }
    // 16..=19: f64x2.{add, sub, mul, div}
    for (m, sub) in [(16, 240u32), (17, 241), (18, 242), (19, 243)] {
        emit_case(m, &|c| {
            c.extend_from_slice(&[0x20, 0x00, 0x20, 0x01]);
            simd_op(c, sub);
        });
    }
    // 20..=22: i32x4.{add, sub, mul}
    for (m, sub) in [(20, 174u32), (21, 177), (22, 181)] {
        emit_case(m, &|c| {
            c.extend_from_slice(&[0x20, 0x00, 0x20, 0x01]);
            simd_op(c, sub);
        });
    }
    // 23..=24: i64x2.{add, sub}
    for (m, sub) in [(23, 206u32), (24, 209)] {
        emit_case(m, &|c| {
            c.extend_from_slice(&[0x20, 0x00, 0x20, 0x01]);
            simd_op(c, sub);
        });
    }
    // 25..=29: v128.{not, and, andnot, or, xor}
    emit_case(25, &|c| {
        c.extend_from_slice(&[0x20, 0x00]);
        simd_op(c, 77);
    });
    for (m, sub) in [(26, 78u32), (27, 79), (28, 80), (29, 81)] {
        emit_case(m, &|c| {
            c.extend_from_slice(&[0x20, 0x00, 0x20, 0x01]);
            simd_op(c, sub);
        });
    }
    // 30: v128.bitselect(a, b, mask_const)
    emit_case(30, &|c| {
        c.extend_from_slice(&[0x20, 0x00, 0x20, 0x01]);
        emit_v128_const(
            c,
            [
                0xff, 0x00, 0xaa, 0x55, 0x0f, 0xf0, 0xcc, 0x33, 0xff, 0xff, 0x00, 0x00, 0x5a, 0xa5,
                0x81, 0x7e,
            ],
        );
        simd_op(c, 82);
    });
    // 31: i8x16.shuffle(a, b) crossing both vectors
    emit_case(31, &|c| {
        c.extend_from_slice(&[0x20, 0x00, 0x20, 0x01, 0xfd, 0x0d]);
        c.extend_from_slice(&[31, 0, 16, 15, 20, 3, 28, 7, 17, 14, 25, 2, 19, 11, 30, 8]);
    });
    // 32: i32x4.splat(i32.const 0x12345678)
    emit_case(32, &|c| {
        c.extend_from_slice(&[0x41, 0xf8, 0xac, 0xd1, 0x91, 0x01]);
        simd_op(c, 17);
    });
    // 33: f32x4.splat(f32.const sNaN 0x7f800007) -> must preserve exact sNaN bits!
    emit_case(33, &|c| {
        c.push(0x43);
        c.extend_from_slice(&0x7f80_0007_u32.to_le_bytes());
        simd_op(c, 19);
    });
    // 34: i64x2.splat(i64.const -0x123456789)
    emit_case(34, &|c| {
        c.extend_from_slice(&[0x42, 0xf7, 0xd4, 0xd6, 0x9b, 0x6d]);
        simd_op(c, 18);
    });
    // 35: f64x2.splat(f64.const sNaN 0x7ff0000000000009) -> must preserve exact sNaN bits!
    emit_case(35, &|c| {
        c.push(0x44);
        c.extend_from_slice(&0x7ff0_0000_0000_0009_u64.to_le_bytes());
        simd_op(c, 20);
    });
    // default fallback: v128.const
    emit_v128_const(&mut s_code, [0x42; 16]);
    let b0 = body(&[], &s_code);

    // Body 1 ("simd_mem"): (addr: i32, v: v128) -> v128
    // Stores `v` at `addr` (offset 0), loads `v128` at `addr` (offset 0), adds `i32x4.splat(1)`.
    let mut m_code = Vec::new();
    m_code.extend_from_slice(&[0x20, 0x00, 0x20, 0x01, 0xfd, 0x0b, 0x00, 0x00]); // v128.store
    m_code.extend_from_slice(&[0x20, 0x00, 0xfd, 0x00, 0x00, 0x00]); // v128.load
    m_code.extend_from_slice(&[0x41, 0x01]);
    simd_op(&mut m_code, 17); // i32x4.splat(1)
    simd_op(&mut m_code, 174); // i32x4.add
    let b1 = body(&[], &m_code);

    // Body 2 ("mixed_ref"): (r: externref, n: i32, v: v128) -> (v128, externref, i32)
    // Locals: local 3 = v128, local 4 = externref
    let mut r_code = Vec::new();
    // local 3 = v + (v * splat_f32(2.0)) -> exercises F32x4MulAdd alongside ref local!
    r_code.extend_from_slice(&[0x20, 0x02, 0x20, 0x02, 0x43]);
    r_code.extend_from_slice(&2.0_f32.to_bits().to_le_bytes());
    simd_op(&mut r_code, 19); // f32x4.splat
    simd_op(&mut r_code, 230); // f32x4.mul
    simd_op(&mut r_code, 228); // f32x4.add
    r_code.extend_from_slice(&[0x21, 0x03]); // local.set 3
    // local 4 = r; store local 3 to mem[64] (SLEB128 +64 = 0xc0, 0x00)
    r_code.extend_from_slice(&[0x20, 0x00, 0x21, 0x04]);
    r_code.extend_from_slice(&[0x41, 0xc0, 0x00, 0x20, 0x03, 0xfd, 0x0b, 0x00, 0x00]);
    // push r & local 3 onto operand stack across host GC call!
    r_code.extend_from_slice(&[0x41, 0xc0, 0x00, 0xfd, 0x00, 0x00, 0x00]); // v128 on stack
    r_code.extend_from_slice(&[0x20, 0x04]); // externref on stack
    r_code.extend_from_slice(&[0x20, 0x01, 0x10, 0x00]); // call host gc(n) -> n + 3
    let b2 = body(&[(1, 0x7b), (1, 0x6f)], &r_code);

    // Body 3 ("simd_fma"): (acc: v128, a: v128, b: v128) -> v128
    // acc + (a * b) -> compiles to F32x4MulAdd!
    let mut fma_code = vec![0x20, 0x00, 0x20, 0x01, 0x20, 0x02];
    simd_op(&mut fma_code, 230); // f32x4.mul
    simd_op(&mut fma_code, 228); // f32x4.add
    let b3 = body(&[], &fma_code);

    let mut code_sec = vec![4];
    for b in [&b0, &b1, &b2, &b3] {
        code_sec.extend_from_slice(b);
    }

    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(2, &imp_sec),
        sec(3, &func_sec),
        sec(5, &mem_sec),
        sec(7, &exp_sec),
        sec(10, &code_sec),
        sec(11, &data_sec),
    ]);

    // 1) Verify compilation emits dedicated unboxed v128 RegOps (not SimdUnary/Binary/Ternary)!
    let mut cfg = Config::default();
    cfg.features.simd = true;
    cfg.features.reference_types = true;
    cfg.features.gc = true;
    let reg_eng = Engine::with_execution_policy(cfg.clone(), ExecutionPolicy::Register).unwrap();
    let reg_mod = reg_eng.compile(&wasm).unwrap();
    let f0 = get_or_compile_ref(&reg_mod, 0).expect("simd_ops admitted");
    assert!(
        f0.ops.iter().all(|op| !matches!(
            op,
            RegOp::SimdUnary { .. } | RegOp::SimdBinary { .. } | RegOp::SimdTernary { .. }
        )),
        "all hot v128 ops in simd_ops must lower to dedicated unboxed RegOps"
    );
    assert!(
        f0.ops
            .iter()
            .any(|op| matches!(op, RegOp::V128Splat32 { .. }))
    );
    assert!(
        f0.ops
            .iter()
            .any(|op| matches!(op, RegOp::V128Splat64 { .. }))
    );
    assert!(f0.ops.iter().any(|op| matches!(op, RegOp::F32x4Min { .. })));
    assert!(f0.ops.iter().any(|op| matches!(op, RegOp::F32x4Cmp { .. })));
    assert!(
        f0.ops
            .iter()
            .any(|op| matches!(op, RegOp::V128Bitselect { .. }))
    );
    assert!(
        f0.ops
            .iter()
            .any(|op| matches!(op, RegOp::SimdShuffle { .. }))
    );
    let f1 = get_or_compile_ref(&reg_mod, 1).expect("simd_mem admitted");
    assert!(f1.ops.iter().any(|op| matches!(op, RegOp::LoadV128 { .. })));
    assert!(
        f1.ops
            .iter()
            .any(|op| matches!(op, RegOp::StoreV128 { .. }))
    );
    let f3 = get_or_compile_ref(&reg_mod, 3).expect("simd_fma admitted");
    assert!(
        f3.ops
            .iter()
            .any(|op| matches!(op, RegOp::F32x4MulAdd { .. }))
    );

    // 2) Bit-exact parity across ALL 36 modes with tricky NaN, -0.0, +0.0, inf, overflow payloads!
    let f32_a = v128_from_f32s([
        0x7f80_0001,          // +sNaN
        0xffc0_1234,          // -qNaN payload
        (-0.0_f32).to_bits(), // -0.0
        f32::INFINITY.to_bits(),
    ]);
    let f32_b = v128_from_f32s([
        0x7fc0_5678,       // +qNaN payload
        1.5_f32.to_bits(), // finite
        0.0_f32.to_bits(), // +0.0
        f32::NEG_INFINITY.to_bits(),
    ]);
    let f32_c = v128_from_f32s([
        (-3.25_f32).to_bits(),
        2.5_f32.to_bits(),
        0x0000_0001, // subnormal
        1.0_f32.to_bits(),
    ]);
    let f64_a = v128_from_f64s([0x7ff0_0000_0000_0001, (-0.0_f64).to_bits()]);
    let f64_b = v128_from_f64s([3.5_f64.to_bits(), f64::INFINITY.to_bits()]);
    let int_a = v128_from_f32s([0x7fff_ffff, 0x0000_0000, 0x0001_0001, 0xffff_ffff]);
    let int_b = v128_from_f32s([0x0000_0001, 0x0000_0001, 0x0001_0001, 0x8000_0000]);

    for (va, vb) in [
        (f32_a, f32_b),
        (f32_b, f32_c),
        (f64_a, f64_b),
        (int_a, int_b),
    ] {
        for mode in 0..=36 {
            let mut pair = Vec::with_capacity(2);
            for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
                let eng = Engine::with_execution_policy(cfg.clone(), policy).unwrap();
                let m = eng.compile(&wasm).unwrap();
                let mut st = Store::new(&eng);
                let h = st
                    .create_host_func_with_caller(
                        wtime_types::FuncType::new(vec![ValType::I32], vec![ValType::I32]),
                        |_c, a| Ok(vec![a[0]]),
                    )
                    .unwrap();
                let mut lnk = Linker::new(&eng);
                lnk.define("env", "gc", External::Func(h)).unwrap();
                let ins = lnk.instantiate(&mut st, &m).unwrap();
                let External::Func(f) = ins.export(&st, "simd_ops").unwrap() else {
                    panic!()
                };
                pair.push(
                    st.invoke(
                        f,
                        &[
                            Value::V128(V128(va)),
                            Value::V128(V128(vb)),
                            Value::I32(mode),
                        ],
                    )
                    .unwrap(),
                );
            }
            assert_eq!(
                pair[0], pair[1],
                "simd_ops bit-exact parity mismatch for mode={mode}"
            );
        }
    }

    // 3) F32x4MulAdd two-rounding IEEE-754 + dual-NaN payload parity!
    let f32_one_plus = f32::from_bits(1.0_f32.to_bits() + 1).to_bits();
    let f32_one_minus = f32::from_bits(1.0_f32.to_bits() - 1).to_bits();
    let fma_acc = v128_from_f32s([
        (-1.0_f32).to_bits(),
        0x7fc0_0001,
        (-0.0_f32).to_bits(),
        10.0_f32.to_bits(),
    ]);
    let fma_a = v128_from_f32s([
        f32_one_plus,
        0x7fc0_0002,
        (-0.0_f32).to_bits(),
        3.5_f32.to_bits(),
    ]);
    let fma_b = v128_from_f32s([
        f32_one_minus,
        1.0_f32.to_bits(),
        1.0_f32.to_bits(),
        2.0_f32.to_bits(),
    ]);
    {
        let mut pair = Vec::with_capacity(2);
        for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
            let eng = Engine::with_execution_policy(cfg.clone(), policy).unwrap();
            let m = eng.compile(&wasm).unwrap();
            let mut st = Store::new(&eng);
            let h = st
                .create_host_func_with_caller(
                    wtime_types::FuncType::new(vec![ValType::I32], vec![ValType::I32]),
                    |_c, a| Ok(vec![a[0]]),
                )
                .unwrap();
            let mut lnk = Linker::new(&eng);
            lnk.define("env", "gc", External::Func(h)).unwrap();
            let ins = lnk.instantiate(&mut st, &m).unwrap();
            let External::Func(f) = ins.export(&st, "simd_fma").unwrap() else {
                panic!()
            };
            pair.push(
                st.invoke(
                    f,
                    &[
                        Value::V128(V128(fma_acc)),
                        Value::V128(V128(fma_a)),
                        Value::V128(V128(fma_b)),
                    ],
                )
                .unwrap(),
            );
        }
        assert_eq!(pair[0], pair[1], "F32x4MulAdd bit-exact parity mismatch");
    }

    // 4) v128.load/v128.store valid + OOB traps + mid-block fuel exhaustion parity!
    for addr in [0i32, 65520i32, 65521i32, 65536i32, -1i32] {
        for fuel in 0u64..=12 {
            let mut pair = Vec::with_capacity(2);
            for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
                let mut fcfg = cfg.clone();
                fcfg.limits.fuel = Some(fuel);
                let eng = Engine::with_execution_policy(fcfg, policy).unwrap();
                let m = eng.compile(&wasm).unwrap();
                let mut st = Store::new(&eng);
                let h = st
                    .create_host_func_with_caller(
                        wtime_types::FuncType::new(vec![ValType::I32], vec![ValType::I32]),
                        |_c, a| Ok(vec![a[0]]),
                    )
                    .unwrap();
                let mut lnk = Linker::new(&eng);
                lnk.define("env", "gc", External::Func(h)).unwrap();
                let ins = lnk.instantiate(&mut st, &m).unwrap();
                let External::Func(f) = ins.export(&st, "simd_mem").unwrap() else {
                    panic!()
                };
                let res = st
                    .invoke(f, &[Value::I32(addr), Value::V128(V128(int_a))])
                    .map_err(|e| (e.kind, e.trap_code, e.message));
                pair.push((res, st.current_fuel));
            }
            assert_eq!(
                pair[0], pair[1],
                "simd_mem parity mismatch for addr={addr}, fuel={fuel}"
            );
        }
    }

    // 5) Mixed scalar + v128 + GC externref frame: GC root survival + parity!
    let dropped = Arc::new(AtomicBool::new(false));
    let mut st = Store::new(&reg_eng);
    let dropped_cb = Arc::clone(&dropped);
    let h_gc = st
        .create_host_func_with_caller(
            wtime_types::FuncType::new(vec![ValType::I32], vec![ValType::I32]),
            move |caller, a| {
                let Value::I32(x) = a[0] else {
                    return Err(trap("bad arg"));
                };
                caller.store.collect()?;
                assert!(
                    !dropped_cb.load(Ordering::SeqCst),
                    "externref in mixed scalar+v128+ref frame must survive GC"
                );
                Ok(vec![Value::I32(x + 3)])
            },
        )
        .unwrap();
    let mut lnk = Linker::new(&reg_eng);
    lnk.define("env", "gc", External::Func(h_gc)).unwrap();
    let ins = lnk.instantiate(&mut st, &reg_mod).unwrap();
    let External::Func(f_mix) = ins.export(&st, "mixed_ref").unwrap() else {
        panic!()
    };
    let owned = st
        .create_owned_extern_ref(42, DropFlag(Arc::clone(&dropped)))
        .unwrap();
    st.release_published(&[owned]);
    let in_v = v128_from_f32s([
        1.0_f32.to_bits(),
        2.0_f32.to_bits(),
        3.0_f32.to_bits(),
        4.0_f32.to_bits(),
    ]);
    let exp_v = v128_from_f32s([
        3.0_f32.to_bits(),
        6.0_f32.to_bits(),
        9.0_f32.to_bits(),
        12.0_f32.to_bits(),
    ]);
    let out = st
        .invoke(f_mix, &[owned, Value::I32(10), Value::V128(V128(in_v))])
        .unwrap();
    assert_eq!(
        out,
        RunOutcome::Returned(vec![Value::V128(V128(exp_v)), owned, Value::I32(13)])
    );
    st.release_published(&[owned]);
    st.collect().unwrap();
    assert!(dropped.load(Ordering::SeqCst));
}

#[test]
fn fast_register_unboxed_w3_relaxed_fma_and_hot_simd_parity() {
    fn push_sleb(out: &mut Vec<u8>, mut v: i32) {
        loop {
            let mut byte = (v & 0x7f) as u8;
            v >>= 7;
            let done = (v == 0 && (byte & 0x40) == 0) || (v == -1 && (byte & 0x40) != 0);
            if !done {
                byte |= 0x80;
            }
            out.push(byte);
            if done {
                break;
            }
        }
    }
    let emit_op = |code: &mut Vec<u8>, op: u16| {
        let sub = if op >= 0xfd00 {
            u32::from(op - 0xfd00)
        } else {
            u32::from(op - 0xfa00 + 0x100)
        };
        simd_op(code, sub);
    };
    let emit_case = |code: &mut Vec<u8>, mode_local: u8, mode: i32, f: &dyn Fn(&mut Vec<u8>)| {
        code.extend_from_slice(&[0x20, mode_local, 0x41]);
        push_sleb(code, mode);
        code.extend_from_slice(&[0x46, 0x04, 0x40]); // if local[mode_local] == mode
        f(code);
        code.extend_from_slice(&[0x0f, 0x0b]); // return; end
    };

    // Types:
    //  0: (v128, v128, v128, i32) -> v128 ("w3_fma": relaxed FMA + F64x2MulAdd + aliasing + guards)
    //  1: (v128, v128, i32, i32) -> v128  ("hot_simd": f32/f64/i8/i16/i32/i64 hot unboxed ops)
    //  2: (v128, i32) -> i32              ("masks_extract": any_true, bitmask, extract_lane)
    //  3: (i32, v128, v128, v128) -> v128 ("fma_loop": counted FMA+hot SIMD loop for fuel parity)
    let mut type_sec = vec![4];
    type_sec.extend_from_slice(&[0x60, 4, 0x7b, 0x7b, 0x7b, 0x7f, 1, 0x7b]); // 0
    type_sec.extend_from_slice(&[0x60, 4, 0x7b, 0x7b, 0x7f, 0x7f, 1, 0x7b]); // 1
    type_sec.extend_from_slice(&[0x60, 2, 0x7b, 0x7f, 1, 0x7f]); // 2
    type_sec.extend_from_slice(&[0x60, 4, 0x7f, 0x7b, 0x7b, 0x7b, 1, 0x7b]); // 3

    let func_sec = vec![4, 0, 1, 2, 3];
    let mut exp_sec = vec![4];
    for (idx, name) in ["w3_fma", "hot_simd", "masks_extract", "fma_loop"]
        .iter()
        .enumerate()
    {
        exp_sec.push(name.len() as u8);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(0x00);
        exp_sec.push(idx as u8);
    }

    // Body 0 ("w3_fma"): (a: v128, b: v128, c: v128, mode: i32) -> v128, local 4: v128
    let mut c0 = Vec::new();
    // Modes 0..=3: 0xfa05..=0xfa08 (f32x4/f64x2 relaxed madd/nmadd)
    for (m, op) in [(0, 0xfa05u16), (1, 0xfa06), (2, 0xfa07), (3, 0xfa08)] {
        emit_case(&mut c0, 3, m, &|c| {
            c.extend_from_slice(&[0x20, 0, 0x20, 1, 0x20, 2]);
            emit_op(c, op);
        });
    }
    // Modes 4..=7: Register aliasing dst == a / dst == b / dst == c / dst == a == b == c!
    emit_case(&mut c0, 3, 4, &|c| {
        c.extend_from_slice(&[0x20, 0, 0x20, 1, 0x20, 2]);
        emit_op(c, 0xfa05);
        c.extend_from_slice(&[0x22, 0]); // local.tee 0 (dst == a)
    });
    emit_case(&mut c0, 3, 5, &|c| {
        c.extend_from_slice(&[0x20, 0, 0x20, 1, 0x20, 2]);
        emit_op(c, 0xfa06);
        c.extend_from_slice(&[0x22, 1]); // local.tee 1 (dst == b)
    });
    emit_case(&mut c0, 3, 6, &|c| {
        c.extend_from_slice(&[0x20, 0, 0x20, 1, 0x20, 2]);
        emit_op(c, 0xfa07);
        c.extend_from_slice(&[0x22, 2]); // local.tee 2 (dst == c)
    });
    emit_case(&mut c0, 3, 7, &|c| {
        c.extend_from_slice(&[0x20, 0, 0x20, 0, 0x20, 0]);
        emit_op(c, 0xfa08);
        c.extend_from_slice(&[0x22, 0]); // local.tee 0 (dst == a == b == c)
    });
    // Mode 8: fused two-rounding F64x2MulAdd: c + (a * b)
    emit_case(&mut c0, 3, 8, &|c| {
        c.extend_from_slice(&[0x20, 2, 0x20, 0, 0x20, 1]);
        emit_op(c, 0xfdf2); // f64x2.mul
        emit_op(c, 0xfdf0); // f64x2.add -> F64x2MulAdd
    });
    // Mode 9: F64x2MulAdd with aliasing dst == a (`local.set 0`)
    emit_case(&mut c0, 3, 9, &|c| {
        c.extend_from_slice(&[0x20, 2, 0x20, 0, 0x20, 1]);
        emit_op(c, 0xfdf2);
        emit_op(c, 0xfdf0);
        c.extend_from_slice(&[0x22, 0]);
    });
    // Mode 10: `f64x2.mul; local.tee 4; f64x2.add` (must NOT fuse away local 4 write!)
    emit_case(&mut c0, 3, 10, &|c| {
        c.extend_from_slice(&[0x20, 2, 0x20, 0, 0x20, 1]);
        emit_op(c, 0xfdf2);
        c.extend_from_slice(&[0x22, 4]); // local.tee 4
        emit_op(c, 0xfdf0);
        c.extend_from_slice(&[0x20, 4]);
        emit_op(c, 0xfd51); // xor with local 4 so clobbering local 4 would fail
    });
    // Mode 11: `f64x2.mul` across block boundary before `f64x2.add` (block-boundary guard!)
    emit_case(&mut c0, 3, 11, &|c| {
        c.extend_from_slice(&[0x20, 2, 0x02, 0x7b, 0x20, 0, 0x20, 1]);
        emit_op(c, 0xfdf2);
        c.push(0x0b); // end block
        emit_op(c, 0xfdf0);
    });
    c0.extend_from_slice(&[0x20, 0]);
    let b0 = body(&[(1, 0x7b)], &c0);

    // Body 1 ("hot_simd"): (a: v128, b: v128, sh: i32, mode: i32) -> v128
    let mut c1 = Vec::new();
    let mut mode = 0i32;
    // Unary v128 -> v128 ops:
    for op in [
        0xfde3u16, // f32x4.sqrt
        0xfdec,    // f64x2.abs
        0xfded,    // f64x2.neg
        0xfdef,    // f64x2.sqrt
        0xfdfa,    // f32x4.convert_i32x4_s
        0xfdfb,    // f32x4.convert_i32x4_u
    ] {
        emit_case(&mut c1, 3, mode, &|c| {
            c.extend_from_slice(&[0x20, 0]);
            emit_op(c, op);
            c.extend_from_slice(&[0x22, 0]); // also exercises dst == src aliasing!
        });
        mode += 1;
    }
    // Splat8 & Splat16 from scalar `sh` (local 2):
    for op in [0xfd0fu16, 0xfd10] {
        emit_case(&mut c1, 3, mode, &|c| {
            c.extend_from_slice(&[0x20, 2]);
            emit_op(c, op);
        });
        mode += 1;
    }
    // Binary v128 x v128 -> v128 ops:
    let bin_ops: &[u16] = &[
        0xfdf4, 0xfa0f, 0xfdf5, 0xfa10, 0xfdf6, 0xfdf7, // f64x2 min/max/pmin/pmax
        0xfd47, 0xfd48, 0xfd49, 0xfd4a, 0xfd4b, 0xfd4c, // f64x2 cmp
        0xfd6e, 0xfd71, // i8x16 add/sub
        0xfd8e, 0xfd91, 0xfd95, // i16x8 add/sub/mul
        0xfdd5, // i64x2 mul
        0xfd37, 0xfd38, 0xfd39, 0xfd3a, 0xfd3b, 0xfd3c, 0xfd3d, 0xfd3e, 0xfd3f,
        0xfd40, // i32x4 cmp (all 10)
    ];
    for &op in bin_ops {
        emit_case(&mut c1, 3, mode, &|c| {
            c.extend_from_slice(&[0x20, 0, 0x20, 1]);
            emit_op(c, op);
            c.extend_from_slice(&[0x22, 0]); // exercises dst == a aliasing!
        });
        mode += 1;
    }
    // Binary v128 x i32 -> v128 shifts (i32x4.{shl, shr_s, shr_u}):
    for op in [0xfdabu16, 0xfdac, 0xfdad] {
        emit_case(&mut c1, 3, mode, &|c| {
            c.extend_from_slice(&[0x20, 0, 0x20, 2]);
            emit_op(c, op);
            c.extend_from_slice(&[0x22, 0]); // exercises dst == a aliasing!
        });
        mode += 1;
    }
    let hot_simd_modes = mode;
    c1.extend_from_slice(&[0x20, 0]);
    let b1 = body(&[], &c1);

    // Body 2 ("masks_extract"): (v: v128, mode: i32) -> i32
    let mut c2 = Vec::new();
    // Modes 0..=2: v128.any_true, i8x16.bitmask, i32x4.bitmask
    for (m, op) in [(0, 0xfd53u16), (1, 0xfd64), (2, 0xfda4)] {
        emit_case(&mut c2, 1, m, &|c| {
            c.extend_from_slice(&[0x20, 0]);
            emit_op(c, op);
        });
    }
    // Modes 3..=6: i32x4.extract_lane 0..=3
    for lane in 0u8..4 {
        emit_case(&mut c2, 1, 3 + i32::from(lane), &|c| {
            c.extend_from_slice(&[0x20, 0]);
            emit_op(c, 0xfd1b);
            c.push(lane);
        });
    }
    // Modes 7..=10: f32x4.extract_lane 0..=3 + i32.reinterpret_f32 (exact bit equality!)
    for lane in 0u8..4 {
        emit_case(&mut c2, 1, 7 + i32::from(lane), &|c| {
            c.extend_from_slice(&[0x20, 0]);
            emit_op(c, 0xfd1f);
            c.push(lane);
            c.push(0xbc); // i32.reinterpret_f32
        });
    }
    c2.extend_from_slice(&[0x41, 0x00]);
    let b2 = body(&[], &c2);

    // Body 3 ("fma_loop"): (n: i32, acc: v128, a: v128, b: v128) -> v128
    // Counted loop exercising relaxed FMA + F64x2MulAdd + cmp/bitmask/any_true/extract under fuel!
    let mut c3 = Vec::new();
    c3.extend_from_slice(&[0x03, 0x40]); // loop
    c3.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x40, 0x20, 1, 0x0f, 0x0b]); // if n == 0 return acc
    // acc = f32x4.relaxed_madd(a, b, acc)
    c3.extend_from_slice(&[0x20, 2, 0x20, 3, 0x20, 1]);
    emit_op(&mut c3, 0xfa05);
    c3.extend_from_slice(&[0x21, 1]);
    // acc = f64x2.relaxed_nmadd(acc, a, b)
    c3.extend_from_slice(&[0x20, 1, 0x20, 2, 0x20, 3]);
    emit_op(&mut c3, 0xfa08);
    c3.extend_from_slice(&[0x21, 1]);
    // acc = acc + (a * b) (f64x2 -> F64x2MulAdd)
    c3.extend_from_slice(&[0x20, 1, 0x20, 2, 0x20, 3]);
    emit_op(&mut c3, 0xfdf2);
    emit_op(&mut c3, 0xfdf0);
    c3.extend_from_slice(&[0x21, 1]);
    // mix in i32x4.cmp + i32x4.bitmask + v128.any_true + i32x4.extract_lane + i32x4.shl
    c3.extend_from_slice(&[0x20, 1, 0x20, 2]);
    emit_op(&mut c3, 0xfd39); // i32x4.lt_s
    emit_op(&mut c3, 0xfda4); // i32x4.bitmask
    c3.extend_from_slice(&[0x20, 1]);
    emit_op(&mut c3, 0xfd53); // v128.any_true
    c3.push(0x6a); // i32.add
    c3.extend_from_slice(&[0x20, 1]);
    emit_op(&mut c3, 0xfd1b);
    c3.push(2); // i32x4.extract_lane 2
    c3.push(0x73); // i32.xor
    emit_op(&mut c3, 0xfd0f); // i8x16.splat
    c3.extend_from_slice(&[0x20, 0]);
    emit_op(&mut c3, 0xfdab); // i32x4.shl
    c3.extend_from_slice(&[0x20, 1]);
    emit_op(&mut c3, 0xfd51); // v128.xor
    c3.extend_from_slice(&[0x21, 1]);
    // n -= 1; br 0
    c3.extend_from_slice(&[0x20, 0, 0x41, 1, 0x6b, 0x21, 0, 0x0c, 0x00, 0x0b]);
    c3.extend_from_slice(&[0x20, 1]);
    let b3 = body(&[], &c3);

    let mut code_sec = vec![4];
    for b in [&b0, &b1, &b2, &b3] {
        code_sec.extend_from_slice(b);
    }
    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(3, &func_sec),
        sec(7, &exp_sec),
        sec(10, &code_sec),
    ]);

    let mut cfg = Config::default();
    cfg.features.simd = true;
    cfg.features.relaxed_simd = true;

    // 1) Verify EVERY SINGLE ONE of the 30 new RegOp variants is emitted and NO boxing fallback!
    let reg_eng = Engine::with_execution_policy(cfg.clone(), ExecutionPolicy::Register).unwrap();
    let reg_mod = reg_eng.compile(&wasm).unwrap();
    let funcs: Vec<_> = (0..4)
        .map(|i| get_or_compile_ref(&reg_mod, i).expect("body admitted"))
        .collect();
    for (i, f) in funcs.iter().enumerate() {
        assert!(
            f.ops.iter().all(|op| !matches!(
                op,
                RegOp::SimdUnary { .. } | RegOp::SimdBinary { .. } | RegOp::SimdTernary { .. }
            )),
            "body {i} must not emit boxed SimdUnary/SimdBinary/SimdTernary"
        );
    }
    let all_ops: Vec<RegOp> = funcs.iter().flat_map(|f| f.ops.iter().copied()).collect();
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F32x4RelaxedMadd { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F32x4RelaxedNmadd { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F64x2RelaxedMadd { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F64x2RelaxedNmadd { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F32x4Sqrt { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F64x2Abs { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F64x2Neg { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F64x2Sqrt { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F64x2Min { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F64x2Max { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F64x2PMin { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F64x2PMax { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F64x2Cmp { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F64x2MulAdd { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F32x4ConvertI32x4S { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::F32x4ConvertI32x4U { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::V128Splat8 { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::V128Splat16 { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::I8x16Add { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::I8x16Sub { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::I16x8Add { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::I16x8Sub { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::I16x8Mul { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::I64x2Mul { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::I32x4Cmp { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::I32x4Shift { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::V128AnyTrue { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::I8x16Bitmask { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::I32x4Bitmask { .. }))
    );
    assert!(
        all_ops
            .iter()
            .any(|op| matches!(op, RegOp::SimdExtract32 { .. }))
    );

    // Instantiate both Decoded and Register once for fast parity loops.
    let dec_eng = Engine::with_execution_policy(cfg.clone(), ExecutionPolicy::Decoded).unwrap();
    let dec_mod = dec_eng.compile(&wasm).unwrap();
    let mut st_dec = Store::new(&dec_eng);
    let ins_dec = Linker::new(&dec_eng)
        .instantiate(&mut st_dec, &dec_mod)
        .unwrap();
    let mut st_reg = Store::new(&reg_eng);
    let ins_reg = Linker::new(&reg_eng)
        .instantiate(&mut st_reg, &reg_mod)
        .unwrap();

    let invoke_pair = |st_d: &mut Store,
                       st_r: &mut Store,
                       name: &str,
                       args: &[Value]|
     -> (RunOutcome, RunOutcome) {
        let External::Func(fd) = ins_dec.export(st_d, name).unwrap() else {
            panic!()
        };
        let External::Func(fr) = ins_reg.export(st_r, name).unwrap() else {
            panic!()
        };
        (
            st_d.invoke(fd, args).unwrap(),
            st_r.invoke(fr, args).unwrap(),
        )
    };

    // 2) Relaxed FMA (`0xfa05..=0xfa08`) + F64x2MulAdd + aliasing + NaN / -0.0 / single-vs-two-rounding parity!
    let f32_1p = 1.0_f32.to_bits() + 1;
    let f32_1m = 1.0_f32.to_bits() - 1;
    let f64_1p = 1.0_f64.to_bits() + 1;
    let f64_1m = 1.0_f64.to_bits() - 1;
    let fma_triples: [([u8; 16], [u8; 16], [u8; 16]); 4] = [
        // Single-rounding vs two-rounding f32 discriminator + -0.0 + subnormal + finite
        (
            v128_from_f32s([
                f32_1p,
                (-0.0_f32).to_bits(),
                0x0000_0001,
                (-3.25_f32).to_bits(),
            ]),
            v128_from_f32s([
                f32_1m,
                0.0_f32.to_bits(),
                1.5_f32.to_bits(),
                2.5_f32.to_bits(),
            ]),
            v128_from_f32s([
                (-1.0_f32).to_bits(),
                (-0.0_f32).to_bits(),
                0.0_f32.to_bits(),
                7.75_f32.to_bits(),
            ]),
        ),
        // f32 sNaN / +qNaN / -qNaN / ±inf
        (
            v128_from_f32s([
                0x7f80_0001,
                0xffc0_1234,
                f32::INFINITY.to_bits(),
                (-0.0_f32).to_bits(),
            ]),
            v128_from_f32s([
                0x7fc0_5678,
                2.0_f32.to_bits(),
                0.0_f32.to_bits(),
                f32::NEG_INFINITY.to_bits(),
            ]),
            v128_from_f32s([
                1.0_f32.to_bits(),
                0x7fc0_9999,
                (-1.0_f32).to_bits(),
                0.0_f32.to_bits(),
            ]),
        ),
        // Single-rounding vs two-rounding f64 discriminator + -0.0
        (
            v128_from_f64s([f64_1p, (-0.0_f64).to_bits()]),
            v128_from_f64s([f64_1m, 0.0_f64.to_bits()]),
            v128_from_f64s([(-1.0_f64).to_bits(), (-0.0_f64).to_bits()]),
        ),
        // f64 sNaN / -qNaN / dual-NaN payload ordering
        (
            v128_from_f64s([0x7ff0_0000_0000_0001, 0xfff8_0000_0000_1234]),
            v128_from_f64s([0x7ff8_0000_0000_5678, 3.5_f64.to_bits()]),
            v128_from_f64s([0x7ff8_0000_0000_0009, f64::INFINITY.to_bits()]),
        ),
    ];
    for (va, vb, vc) in fma_triples {
        for m in 0..=11 {
            let (d, r) = invoke_pair(
                &mut st_dec,
                &mut st_reg,
                "w3_fma",
                &[
                    Value::V128(V128(va)),
                    Value::V128(V128(vb)),
                    Value::V128(V128(vc)),
                    Value::I32(m),
                ],
            );
            assert_eq!(d, r, "w3_fma bit-exact parity mismatch for mode={m}");
        }
    }

    // 3) Hot f64x2 / f32x4 / i8x16 / i16x8 / i32x4 / i64x2 ops parity!
    let pairs: [([u8; 16], [u8; 16]); 5] = [
        (
            v128_from_f64s([0x7ff0_0000_0000_0001, (-0.0_f64).to_bits()]),
            v128_from_f64s([0xfff8_0000_0000_1234, 0.0_f64.to_bits()]),
        ),
        (
            v128_from_f64s([(-4.0_f64).to_bits(), 9.0_f64.to_bits()]),
            v128_from_f64s([f64::NEG_INFINITY.to_bits(), f64::INFINITY.to_bits()]),
        ),
        (
            v128_from_f32s([
                (-0.0_f32).to_bits(),
                (-1.0_f32).to_bits(),
                0x7f80_0003,
                16.0_f32.to_bits(),
            ]),
            v128_from_f32s([0x8000_0000, 0x7fff_ffff, 0xffff_ffff, 0x0000_0000]),
        ),
        // Byte/word wrapping boundaries (0xff+1, 0x00-1, 0x7f+1, 0x80-1, 0xffff*0xffff)
        (
            [
                0xff, 0x00, 0x7f, 0x80, 0x01, 0xfe, 0xaa, 0x55, 0xff, 0xff, 0x00, 0x00, 0xff, 0x7f,
                0x00, 0x80,
            ],
            [
                0x01, 0x01, 0x01, 0x01, 0xff, 0x03, 0x56, 0xab, 0x01, 0x00, 0x01, 0x00, 0x01, 0x00,
                0x01, 0x00,
            ],
        ),
        // i32x4 signed vs unsigned boundaries + i64x2 wrapping mul
        (
            v128_from_f32s([0x8000_0000, 0x7fff_ffff, 0xffff_ffff, 0x0000_0000]),
            v128_from_f32s([0x7fff_ffff, 0x8000_0000, 0x0000_0001, 0xffff_ffff]),
        ),
    ];
    let shifts = [0i32, 1, 7, 31, 32, 33, -1, 63, 0x1234_abcd_u32 as i32];
    for (va, vb) in pairs {
        for m in 0..hot_simd_modes {
            let sh_list: &[i32] = if m >= hot_simd_modes - 3 || m == 6 || m == 7 {
                &shifts
            } else {
                &[5]
            };
            for &sh in sh_list {
                let (d, r) = invoke_pair(
                    &mut st_dec,
                    &mut st_reg,
                    "hot_simd",
                    &[
                        Value::V128(V128(va)),
                        Value::V128(V128(vb)),
                        Value::I32(sh),
                        Value::I32(m),
                    ],
                );
                assert_eq!(d, r, "hot_simd parity mismatch for mode={m}, sh={sh}");
            }
        }
    }

    // 4) v128.any_true, i8x16.bitmask, i32x4.bitmask, i32x4/f32x4.extract_lane parity!
    let mut mask_vecs: Vec<[u8; 16]> = vec![
        [0u8; 16],
        [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
        [0x7f; 16],
        [0x80; 16],
        [
            0x80, 0x7f, 0xff, 0x00, 0x81, 0x01, 0x7e, 0xfe, 0x00, 0x80, 0x7f, 0xff, 0x01, 0x81,
            0xaa, 0x55,
        ],
        v128_from_f32s([
            0x7f80_0005,          // +sNaN
            (-0.0_f32).to_bits(), // -0.0
            0xffc0_4321,          // -qNaN
            0xffff_ffff,          // -1 / NaN
        ]),
    ];
    // Cover all 16 combinations of i32x4 lane sign bits (with non-zero low 31 bits!).
    for bits in 0u32..16 {
        mask_vecs.push(v128_from_f32s([
            ((bits & 1) << 31) | 0x1234_5678,
            (((bits >> 1) & 1) << 31) | 0x7fff_ffff,
            (((bits >> 2) & 1) << 31) | 0x0000_0001,
            (((bits >> 3) & 1) << 31),
        ]));
    }
    for v in mask_vecs {
        for m in 0..=10 {
            let (d, r) = invoke_pair(
                &mut st_dec,
                &mut st_reg,
                "masks_extract",
                &[Value::V128(V128(v)), Value::I32(m)],
            );
            assert_eq!(
                d, r,
                "masks_extract parity mismatch for mode={m}, v={v:02x?}"
            );
        }
    }

    // 5) Exact fuel exhaustion & remaining-fuel parity on counted FMA + hot SIMD loop!
    let acc0 = v128_from_f32s([
        1.0_f32.to_bits(),
        (-2.5_f32).to_bits(),
        0.25_f32.to_bits(),
        (-0.0_f32).to_bits(),
    ]);
    let a0 = v128_from_f32s([
        1.5_f32.to_bits(),
        0.5_f32.to_bits(),
        (-1.25_f32).to_bits(),
        3.0_f32.to_bits(),
    ]);
    let b0_v = v128_from_f32s([
        (-0.75_f32).to_bits(),
        2.0_f32.to_bits(),
        0.125_f32.to_bits(),
        1.25_f32.to_bits(),
    ]);
    for fuel in (0u64..=80).chain([250]) {
        let mut pair = Vec::with_capacity(2);
        for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
            let mut fcfg = cfg.clone();
            fcfg.limits.fuel = Some(fuel);
            let eng = Engine::with_execution_policy(fcfg, policy).unwrap();
            let m = eng.compile(&wasm).unwrap();
            let mut st = Store::new(&eng);
            let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
            let External::Func(f) = ins.export(&st, "fma_loop").unwrap() else {
                panic!()
            };
            let res = st
                .invoke(
                    f,
                    &[
                        Value::I32(4),
                        Value::V128(V128(acc0)),
                        Value::V128(V128(a0)),
                        Value::V128(V128(b0_v)),
                    ],
                )
                .map_err(|e| (e.kind, e.trap_code, e.message));
            pair.push((res, st.current_fuel));
        }
        assert_eq!(
            pair[0], pair[1],
            "fma_loop fuel parity mismatch for fuel={fuel}"
        );
    }
}
