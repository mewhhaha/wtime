use std::path::PathBuf;
use wtime_runtime::Value;

use super::helpers::{
    assert_aarch64_image_matches_oracle, assert_aarch64_oracle, verify_disasm_aarch64,
};
use crate::aarch64::{A64CompileOptions, compile_wasm_to_aarch64_for_test};
use crate::x64::module::X64Target;

#[test]
fn aarch64_oracle_real_kernels_and_autovec_parity() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures");
    // 1. graph_bfs.wasm
    let bfs = std::fs::read(root.join("graph_bfs.wasm")).unwrap();
    assert_aarch64_oracle(
        "graph_bfs",
        &bfs,
        &[("prepare", Value::I32(128)), ("run", Value::I32(128))],
        1024,
    );
    // 2. parser_hash.wasm
    let ph = std::fs::read(root.join("parser_hash.wasm")).unwrap();
    assert_aarch64_oracle(
        "parser_hash",
        &ph,
        &[("prepare", Value::I32(256)), ("run", Value::I32(256))],
        512,
    );
    // 3. image_filter.wasm (exercises boundary-clamp peeling + NEON uaddlp byte-sum vectorizer!)
    let im = std::fs::read(root.join("image_filter.wasm")).unwrap();
    assert_aarch64_oracle(
        "image_filter",
        &im,
        &[
            ("prepare", Value::I32(256)),
            ("run", Value::I32(256)),
            ("run", Value::I32(17)),
            ("run", Value::I32(3)),
            ("run", Value::I32(1)),
        ],
        4352,
    );
}

#[test]
fn aarch64_oracle_all_236_simd_opcodes_madd_msub_and_parallel_determinism() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
    };

    fn push_simd_op(out: &mut Vec<u8>, op: u16) {
        assert_eq!(op >> 8, 0xfd);
        out.push(0xfd);
        leb_u32(out, u32::from(op & 0xff));
    }
    fn push_v128_const(out: &mut Vec<u8>, bytes: [u8; 16]) {
        out.push(0xfd);
        leb_u32(out, 12);
        out.extend_from_slice(&bytes);
    }

    let covered = std::cell::RefCell::new(std::collections::BTreeSet::<u16>::new());
    let emit_op = |out: &mut Vec<u8>, op: u16| {
        covered.borrow_mut().insert(op);
        push_simd_op(out, op);
    };

    // Rich edge-case seed identical to x64 `oracle_hill1_all_236_simd_opcodes`.
    let mut seed = [0u8; 256];
    seed[0..16].copy_from_slice(&[
        0x00, 0x01, 0x7f, 0x80, 0x81, 0xff, 0x10, 0x20, 0xfe, 0x02, 0x55, 0xaa, 0x0f, 0xf0, 0x33,
        0xcc,
    ]);
    seed[0..2].copy_from_slice(&(-32768i16).to_le_bytes());
    seed[16..32].copy_from_slice(&[
        0x00, 0x80, 0x7f, 0x80, 0xff, 0x01, 0x00, 0x7f, 0x03, 0x11, 0x10, 0x20, 0xff, 0x00, 0x07,
        0x08,
    ]);
    for (i, v) in [
        (-0.0f32).to_bits(),
        3.75f32.to_bits(),
        0x7fc0_1234u32,
        (-2147483904.0f32).to_bits(),
    ]
    .into_iter()
    .enumerate()
    {
        seed[32 + i * 4..36 + i * 4].copy_from_slice(&v.to_le_bytes());
    }
    for (i, v) in [
        0.0f32.to_bits(),
        (-3.75f32).to_bits(),
        2147483648.0f32.to_bits(),
        4294967296.0f32.to_bits(),
    ]
    .into_iter()
    .enumerate()
    {
        seed[48 + i * 4..52 + i * 4].copy_from_slice(&v.to_le_bytes());
    }
    for (i, v) in [
        f32::INFINITY.to_bits(),
        f32::NEG_INFINITY.to_bits(),
        3000000000.0f32.to_bits(),
        (-0.5f32).to_bits(),
    ]
    .into_iter()
    .enumerate()
    {
        seed[64 + i * 4..68 + i * 4].copy_from_slice(&v.to_le_bytes());
    }
    seed[80..88].copy_from_slice(&(-0.0f64).to_bits().to_le_bytes());
    seed[88..96].copy_from_slice(&3.75f64.to_bits().to_le_bytes());
    seed[96..104].copy_from_slice(&0.0f64.to_bits().to_le_bytes());
    seed[104..112].copy_from_slice(&0x7ff8_0000_0000_0042u64.to_le_bytes());
    seed[112..120].copy_from_slice(&(-3_000_000_000.0f64).to_bits().to_le_bytes());
    seed[120..128].copy_from_slice(&5_000_000_000.0f64.to_bits().to_le_bytes());
    seed[128..136].copy_from_slice(&f64::NEG_INFINITY.to_bits().to_le_bytes());
    seed[136..144].copy_from_slice(&3_000_000_000.5f64.to_bits().to_le_bytes());
    seed[144..152].copy_from_slice(&i64::MIN.to_le_bytes());
    seed[152..160].copy_from_slice(&i64::MAX.to_le_bytes());
    seed[160..168].copy_from_slice(&(-1i64).to_le_bytes());
    seed[168..176].copy_from_slice(&0x0123_4567_89ab_cdefi64.to_le_bytes());

    let mut out_off: i32 = 512;
    let store_v128 =
        |b: &mut Vec<u8>,
         cursor: &mut i32,
         cov: &std::cell::RefCell<std::collections::BTreeSet<u16>>| {
            b.extend_from_slice(&[0x21, 1]);
            b.push(0x41);
            leb_i32(b, *cursor);
            b.extend_from_slice(&[0x20, 1]);
            cov.borrow_mut().insert(0xfd0b);
            push_simd_op(b, 0xfd0b);
            b.extend_from_slice(&[0, 0]);
            *cursor += 16;
        };
    let load_at =
        |b: &mut Vec<u8>, off: i32, cov: &std::cell::RefCell<std::collections::BTreeSet<u16>>| {
            b.push(0x41);
            leb_i32(b, off);
            cov.borrow_mut().insert(0xfd00);
            push_simd_op(b, 0xfd00);
            b.extend_from_slice(&[0, 0]);
        };

    // f0: loads, lane loads/stores, shuffle, swizzle, splats, extract/replace, bitselect, to_i32
    let mut b0 = Vec::new();
    for op in [
        0xfd00, 0xfd01, 0xfd02, 0xfd03, 0xfd04, 0xfd05, 0xfd06, 0xfd07, 0xfd08, 0xfd09, 0xfd0a,
        0xfd5c, 0xfd5d,
    ] {
        b0.extend_from_slice(&[0x41, 0]);
        emit_op(&mut b0, op);
        b0.extend_from_slice(&[0, 0]);
        store_v128(&mut b0, &mut out_off, &covered);
    }
    covered.borrow_mut().insert(0xfd0c);
    push_v128_const(
        &mut b0,
        [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
    );
    store_v128(&mut b0, &mut out_off, &covered);
    for lanes in [
        [0, 16, 1, 17, 2, 18, 15, 31, 30, 14, 7, 23, 8, 24, 0, 31],
        [15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0],
        [
            16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31,
        ],
    ] {
        load_at(&mut b0, 0, &covered);
        load_at(&mut b0, 16, &covered);
        emit_op(&mut b0, 0xfd0d);
        b0.extend_from_slice(&lanes);
        store_v128(&mut b0, &mut out_off, &covered);
    }
    load_at(&mut b0, 0, &covered);
    load_at(&mut b0, 16, &covered);
    emit_op(&mut b0, 0xfd0e);
    store_v128(&mut b0, &mut out_off, &covered);
    for (op, push_arg) in [
        (0xfd0fu16, vec![0x20, 0]),
        (0xfd10, vec![0x20, 0]),
        (0xfd11, vec![0x20, 0]),
        (0xfd12, vec![0x20, 0, 0xac]),
        (0xfd13, vec![0x20, 0, 0xb2]),
        (0xfd14, vec![0x20, 0, 0xb7]),
    ] {
        b0.extend_from_slice(&push_arg);
        emit_op(&mut b0, op);
        store_v128(&mut b0, &mut out_off, &covered);
    }
    let mix_i32 = |b: &mut Vec<u8>| {
        b.extend_from_slice(&[0x20, 2, 0x41, 31, 0x6c, 0x73, 0x21, 2]);
    };
    for (op, lane, conv) in [
        (0xfd15u16, 3u8, vec![]),
        (0xfd16, 3, vec![]),
        (0xfd18, 1, vec![]),
        (0xfd19, 1, vec![]),
        (0xfd1b, 2, vec![]),
        (0xfd1d, 1, vec![0xa7]),
        (0xfd1f, 1, vec![0xbc]),
        (0xfd21, 1, vec![0xbd, 0xa7]),
    ] {
        load_at(&mut b0, if op >= 0xfd1f { 32 } else { 0 }, &covered);
        emit_op(&mut b0, op);
        b0.push(lane);
        b0.extend_from_slice(&conv);
        mix_i32(&mut b0);
    }
    for (op, lane, val_ops) in [
        (0xfd17u16, 5u8, vec![0x20, 0]),
        (0xfd1a, 3, vec![0x20, 0]),
        (0xfd1c, 2, vec![0x20, 0]),
        (0xfd1e, 1, vec![0x20, 0, 0xac]),
        (0xfd20, 2, vec![0x20, 0, 0xb2]),
        (0xfd22, 1, vec![0x20, 0, 0xb7]),
    ] {
        load_at(&mut b0, 0, &covered);
        b0.extend_from_slice(&val_ops);
        emit_op(&mut b0, op);
        b0.push(lane);
        store_v128(&mut b0, &mut out_off, &covered);
    }
    for (op, lane) in [(0xfd54u16, 7u8), (0xfd55, 5), (0xfd56, 3), (0xfd57, 1)] {
        b0.extend_from_slice(&[0x41, 4]);
        load_at(&mut b0, 0, &covered);
        emit_op(&mut b0, op);
        b0.extend_from_slice(&[0, 0, lane]);
        store_v128(&mut b0, &mut out_off, &covered);
    }
    for (op, lane) in [(0xfd58u16, 7u8), (0xfd59, 5), (0xfd5a, 3), (0xfd5b, 1)] {
        b0.push(0x41);
        leb_i32(&mut b0, out_off);
        load_at(&mut b0, 0, &covered);
        emit_op(&mut b0, op);
        b0.extend_from_slice(&[0, 0, lane]);
        out_off += 16;
    }
    for op in [
        0xfd53u16, 0xfd63, 0xfd83, 0xfda3, 0xfdc3, 0xfd64, 0xfd84, 0xfda4, 0xfdc4,
    ] {
        for off in [0, 16, 144] {
            load_at(&mut b0, off, &covered);
            emit_op(&mut b0, op);
            mix_i32(&mut b0);
        }
        push_v128_const(&mut b0, [0xff; 16]);
        emit_op(&mut b0, op);
        mix_i32(&mut b0);
    }
    load_at(&mut b0, 0, &covered);
    load_at(&mut b0, 16, &covered);
    load_at(&mut b0, 144, &covered);
    emit_op(&mut b0, 0xfd52);
    store_v128(&mut b0, &mut out_off, &covered);
    b0.extend_from_slice(&[0x20, 2]);

    // f1: ALL unary V128 ops + ALL 12 shifts
    let mut b1 = Vec::new();
    for &(op, offs) in &[
        (0xfd4du16, &[0i32][..]),
        (0xfd5e, &[80, 96, 112]),
        (0xfd5f, &[32, 48, 64]),
        (0xfd60, &[0, 16]),
        (0xfd61, &[0, 16]),
        (0xfd62, &[0, 16]),
        (0xfd67, &[32, 48, 64]),
        (0xfd68, &[32, 48, 64]),
        (0xfd69, &[32, 48, 64]),
        (0xfd6a, &[32, 48, 64]),
        (0xfd74, &[80, 96, 112, 128]),
        (0xfd75, &[80, 96, 112, 128]),
        (0xfd7a, &[80, 96, 112, 128]),
        (0xfd94, &[80, 96, 112, 128]),
        (0xfd7c, &[0, 16]),
        (0xfd7d, &[0, 16]),
        (0xfd7e, &[0, 16]),
        (0xfd7f, &[0, 16]),
        (0xfd80, &[0, 16]),
        (0xfd81, &[0, 16]),
        (0xfd87, &[0]),
        (0xfd88, &[0]),
        (0xfd89, &[0]),
        (0xfd8a, &[0]),
        (0xfda0, &[0, 144]),
        (0xfda1, &[0, 144]),
        (0xfda7, &[0]),
        (0xfda8, &[0]),
        (0xfda9, &[0]),
        (0xfdaa, &[0]),
        (0xfdc0, &[144, 160]),
        (0xfdc1, &[144, 160]),
        (0xfdc7, &[0, 144]),
        (0xfdc8, &[0, 144]),
        (0xfdc9, &[0, 144]),
        (0xfdca, &[0, 144]),
        (0xfde0, &[32, 48, 64]),
        (0xfde1, &[32, 48, 64]),
        (0xfde3, &[32, 48, 64]),
        (0xfdec, &[80, 96, 112]),
        (0xfded, &[80, 96, 112]),
        (0xfdef, &[80, 96, 112]),
        (0xfdf8, &[32, 48, 64]),
        (0xfdf9, &[32, 48, 64]),
        (0xfdfa, &[0, 144]),
        (0xfdfb, &[0, 144]),
        (0xfdfc, &[80, 96, 112, 128]),
        (0xfdfd, &[80, 96, 112, 128]),
        (0xfdfe, &[0, 144]),
        (0xfdff, &[0, 144]),
    ] {
        for &off in offs {
            load_at(&mut b1, off, &covered);
            emit_op(&mut b1, op);
            store_v128(&mut b1, &mut out_off, &covered);
        }
    }
    for op in [
        0xfd6bu16, 0xfd6c, 0xfd6d, 0xfd8b, 0xfd8c, 0xfd8d, 0xfdab, 0xfdac, 0xfdad, 0xfdcb, 0xfdcc,
        0xfdcd,
    ] {
        for off in [0, 144] {
            load_at(&mut b1, off, &covered);
            b1.extend_from_slice(&[0x20, 0]);
            emit_op(&mut b1, op);
            store_v128(&mut b1, &mut out_off, &covered);
        }
    }
    b1.push(0x41);
    leb_i32(&mut b1, out_off);

    // f2: ALL binary V128 ops
    let mut b2 = Vec::new();
    for &op in &[
        0xfd23u16, 0xfd24, 0xfd25, 0xfd26, 0xfd27, 0xfd28, 0xfd29, 0xfd2a, 0xfd2b, 0xfd2c, 0xfd2d,
        0xfd2e, 0xfd2f, 0xfd30, 0xfd31, 0xfd32, 0xfd33, 0xfd34, 0xfd35, 0xfd36, 0xfd37, 0xfd38,
        0xfd39, 0xfd3a, 0xfd3b, 0xfd3c, 0xfd3d, 0xfd3e, 0xfd3f, 0xfd40, 0xfd4e, 0xfd4f, 0xfd50,
        0xfd51, 0xfd65, 0xfd66, 0xfd85, 0xfd86, 0xfd6e, 0xfd6f, 0xfd70, 0xfd71, 0xfd72, 0xfd73,
        0xfd76, 0xfd77, 0xfd78, 0xfd79, 0xfd7b, 0xfd82, 0xfd8e, 0xfd8f, 0xfd90, 0xfd91, 0xfd92,
        0xfd93, 0xfd95, 0xfd96, 0xfd97, 0xfd98, 0xfd99, 0xfd9b, 0xfd9c, 0xfd9d, 0xfd9e, 0xfd9f,
        0xfdae, 0xfdb1, 0xfdb5, 0xfdb6, 0xfdb7, 0xfdb8, 0xfdb9, 0xfdba, 0xfdbc, 0xfdbd, 0xfdbe,
        0xfdbf, 0xfdce, 0xfdd1, 0xfdd5, 0xfdd6, 0xfdd7, 0xfdd8, 0xfdd9, 0xfdda, 0xfddb, 0xfddc,
        0xfddd, 0xfdde, 0xfddf,
    ] {
        let (a_off, b_off) = if op >= 0xfdce { (144, 160) } else { (0, 16) };
        load_at(&mut b2, a_off, &covered);
        load_at(&mut b2, b_off, &covered);
        emit_op(&mut b2, op);
        store_v128(&mut b2, &mut out_off, &covered);
    }
    for op in [
        0xfd41u16, 0xfd42, 0xfd43, 0xfd44, 0xfd45, 0xfd46, 0xfde4, 0xfde5, 0xfde6, 0xfde7, 0xfde8,
        0xfde9, 0xfdea, 0xfdeb,
    ] {
        for (a_off, b_off) in [(32, 48), (48, 32), (32, 64)] {
            load_at(&mut b2, a_off, &covered);
            load_at(&mut b2, b_off, &covered);
            emit_op(&mut b2, op);
            store_v128(&mut b2, &mut out_off, &covered);
        }
    }
    for op in [
        0xfd47u16, 0xfd48, 0xfd49, 0xfd4a, 0xfd4b, 0xfd4c, 0xfdf0, 0xfdf1, 0xfdf2, 0xfdf3, 0xfdf4,
        0xfdf5, 0xfdf6, 0xfdf7,
    ] {
        for (a_off, b_off) in [(80, 96), (96, 80), (112, 128)] {
            load_at(&mut b2, a_off, &covered);
            load_at(&mut b2, b_off, &covered);
            emit_op(&mut b2, op);
            store_v128(&mut b2, &mut out_off, &covered);
        }
    }
    b2.push(0x41);
    leb_i32(&mut b2, out_off);

    assert_eq!(covered.borrow().len(), 236);
    assert!(out_off < 65_536);

    // f3: exercises integer `madd`/`msub` fusion + wide overlapping `memory.copy` (1..=64 B) & `memory.fill`!
    // madd: (x * y) + z; msub: z - (x * y)
    let mut b3 = vec![
        // x = arg, y = arg + 7, z = arg ^ 0x55
        0x20, 0, 0x41, 7, 0x6a, 0x21, 1, // local 1 = y
        0x20, 0, 0x41, 0x55, 0x73, 0x21, 2, // local 2 = z
        // madd: (x * y) + z
        0x20, 0, 0x20, 1, 0x6c, 0x20, 2, 0x6a, // msub: z - (y * (x ^ 3))
        0x20, 2, 0x20, 1, 0x20, 0, 0x41, 3, 0x73, 0x6c, 0x6b, // combine
        0x73,
    ];
    // Wide overlapping memory.copy (sizes 17, 32, 49, 64, fwd & bwd) + memory.fill(64)
    for &(len, bwd_s, fwd_s) in &[(17i32, 5i32, 3i32), (32, 8, 7), (49, 13, 11), (64, 15, 19)] {
        b3.push(0x41);
        leb_i32(&mut b3, 256 + bwd_s);
        b3.push(0x41);
        leb_i32(&mut b3, 256);
        b3.push(0x41);
        leb_i32(&mut b3, len);
        b3.extend_from_slice(&[0xfc, 10, 0, 0]);
        b3.push(0x41);
        leb_i32(&mut b3, 256 - fwd_s);
        b3.push(0x41);
        leb_i32(&mut b3, 256);
        b3.push(0x41);
        leb_i32(&mut b3, len);
        b3.extend_from_slice(&[0xfc, 10, 0, 0]);
    }
    b3.push(0x41);
    leb_i32(&mut b3, 384);
    b3.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut b3, 64);
    b3.extend_from_slice(&[0xfc, 11, 0]);

    let mut data_sec = vec![1, 0x00, 0x41, 0, 0x0b];
    leb_u32(&mut data_sec, seed.len() as u32);
    data_sec.extend_from_slice(&seed);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("simd_misc", 0, 0),
            ("simd_un_shift", 0, 1),
            ("simd_bin", 0, 2),
            ("madd_copy", 0, 3),
        ]),
        code_sec(&[
            enc_body(&[(1, 0x7b), (1, 0x7f)], &b0),
            enc_body(&[(1, 0x7b)], &b1),
            enc_body(&[(1, 0x7b)], &b2),
            enc_body(&[(2, 0x7f)], &b3),
        ]),
        section(11, &data_sec),
    ]);

    assert_aarch64_oracle(
        "a64_simd_236",
        &wasm,
        &[
            ("simd_misc", Value::I32(-42)),
            ("simd_bin", Value::I32(0)),
            ("simd_un_shift", Value::I32(0)),
            ("simd_un_shift", Value::I32(1)),
            ("simd_un_shift", Value::I32(7)),
            ("simd_un_shift", Value::I32(15)),
            ("simd_un_shift", Value::I32(63)),
            ("simd_un_shift", Value::I32(-1)),
            ("madd_copy", Value::I32(12345)),
            ("madd_copy", Value::I32(-77)),
        ],
        out_off as usize,
    );

    // Parallel compilation determinism: `--jobs 1` vs `--jobs 8` MUST emit 100% byte-identical ELF!
    for (name, bytes) in [
        ("simd236", wasm.as_slice()),
        (
            "image_filter",
            &std::fs::read(
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/image_filter.wasm"),
            )
            .unwrap(),
        ),
        (
            "graph_bfs",
            &std::fs::read(
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/graph_bfs.wasm"),
            )
            .unwrap(),
        ),
    ] {
        let j1 = compile_wasm_to_aarch64_for_test(
            bytes,
            &A64CompileOptions {
                target: X64Target::Cdylib,
                optimize: true,
                jobs: 1,
                deadline: None,
                ..Default::default()
            },
        )
        .unwrap();
        let j8 = compile_wasm_to_aarch64_for_test(
            bytes,
            &A64CompileOptions {
                target: X64Target::Cdylib,
                optimize: true,
                jobs: 8,
                deadline: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            j1.elf, j8.elf,
            "aarch64 --jobs 1 vs --jobs 8 ELF must be byte-identical for {name}"
        );
    }
}

#[test]
fn aarch64_oracle_step3_blur3_magic_hoist_and_f64x4() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
    };
    // Seed 0..128 with [255, 255, 255, ...] and mixed bytes.
    let mut seed = vec![0u8; 128];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = if i < 6 {
            255
        } else {
            ((i.wrapping_mul(37).wrapping_add(11)) & 0xff) as u8
        };
    }
    let mut f64_seg = Vec::new();
    for v in [1.5f64, -0.0, 7.25, -4.5, 2.25, 0.0, -3.5, 4.0] {
        f64_seg.extend_from_slice(&v.to_le_bytes());
    }
    let mut data_sec = vec![2, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_sec, seed.len() as u32);
    data_sec.extend_from_slice(&seed);
    data_sec.extend_from_slice(&[0, 0x41]);
    leb_i32(&mut data_sec, 1024);
    data_sec.push(0x0b);
    leb_u32(&mut data_sec, f64_seg.len() as u32);
    data_sec.extend_from_slice(&f64_seg);

    // f0(n): 3-tap blur / 3 -> dst 512 (triggers Op::MemByteBlur3Div on AArch64 lowering!).
    let mut b0 = vec![
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        1, 0x6b, 0x41, 0, 0x20, 1, 0x1b, 0x21, 2, 0x20, 0, 0x41, 1, 0x6b, 0x20, 1, 0x41, 1, 0x6a,
        0x20, 1, 0x41, 1, 0x6a, 0x20, 0, 0x4f, 0x1b, 0x21, 3, 0x20, 1, 0x20, 2, 0x2d, 0, 0, 0x20,
        1, 0x2d, 0, 0, 0x6a, 0x20, 3, 0x2d, 0, 0, 0x6a, 0x41, 3, 0x6e, 0x3a, 0, 0x80, 0x04, 0x20,
        1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x02,
        0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 2, 0x41, 31, 0x6c, 0x20, 1, 0x2d,
        0, 0x80, 0x04, 0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20,
        2,
    ];
    let _ = &mut b0;

    // f1(mode): F64x4BinMem (mem rhs + splat rhs) returning low 32 bits of XOR of stored f64 bits.
    let mut b1 = Vec::new();
    b1.push(0x41);
    leb_i32(&mut b1, 1088);
    b1.extend_from_slice(&[0x21, 1, 0x41]);
    leb_i32(&mut b1, 1024);
    b1.extend_from_slice(&[0x21, 11, 0x41]);
    leb_i32(&mut b1, 1056);
    b1.extend_from_slice(&[0x21, 12]);
    for k in 0..4usize {
        b1.extend_from_slice(&[0x20, 11, 0x2b, 3, (k * 8) as u8, 0x21, (2 + k) as u8]);
    }
    for k in 0..4usize {
        b1.extend_from_slice(&[0x20, 12, 0x2b, 3, (k * 8) as u8, 0x21, (6 + k) as u8]);
    }
    for k in 0..4usize {
        b1.extend_from_slice(&[
            0x20,
            1,
            0x20,
            (2 + k) as u8,
            0x20,
            (6 + k) as u8,
            0xa0,
            0x39,
            3,
            (k * 8) as u8,
        ]);
    }
    // Scale 4 lanes in-place by f64::from(mode + 2) (splat rhs!)
    b1.extend_from_slice(&[0x20, 0, 0x41, 2, 0x6a, 0xb7, 0x21, 10]); // local 10 = f64(mode + 2)
    for k in 0..4usize {
        b1.extend_from_slice(&[
            0x20,
            1,
            0x20,
            1,
            0x2b,
            3,
            (k * 8) as u8,
            0x20,
            10,
            0xa2,
            0x39,
            3,
            (k * 8) as u8,
        ]);
    }
    b1.extend_from_slice(&[0x20, 1, 0x28, 2, 0]);
    for k in 1..8usize {
        b1.extend_from_slice(&[0x20, 1, 0x28, 2, (k * 4) as u8, 0x73]);
    }

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[("wtime:memory", 2, 0), ("blur3", 0, 0), ("f64x4", 0, 1)]),
        code_sec(&[
            enc_body(&[(3, 0x7f)], &b0),
            enc_body(&[(1, 0x7f), (9, 0x7c), (2, 0x7f)], &b1),
        ]),
        section(11, &data_sec),
    ]);

    assert_aarch64_oracle(
        "a64_step3_blur3_f64x4",
        &wasm,
        &[
            ("blur3", Value::I32(0)),
            ("blur3", Value::I32(3)),
            ("blur3", Value::I32(18)),
            ("blur3", Value::I32(67)),
            ("f64x4", Value::I32(1)),
            ("f64x4", Value::I32(-5)),
        ],
        1120,
    );
}

#[test]
fn aarch64_oracle_stage7_relaxed_simd_tail_call_axpy_mem64_and_mul_strength() {
    use crate::x64::tests_unit::{
        build_axpy_edge_test_wasm, build_mem64_1branch_test_wasm, build_relaxed_simd_test_wasm,
        build_tail_call_test_wasm, code_sec, enc_body, export_sec, func_sec, leb_i32, type_sec,
        wasm_module,
    };

    // 1. ALL 20 relaxed SIMD opcodes on AArch64 NEON.
    let relaxed_wasm = build_relaxed_simd_test_wasm();
    assert_aarch64_oracle(
        "a64_stage7_relaxed_simd_all20",
        &relaxed_wasm,
        &[
            ("test_relaxed", Value::I32(0)),
            ("test_relaxed", Value::I32(1)),
            ("test_relaxed", Value::I32(2)),
        ],
        384,
    );

    // 2. `tail_call` (`return_call` + `return_call_indirect`): deep O(1) mutual recursion
    //    (> 1024 default call depth!), high-arity stack args, overflow multi-value returns, traps.
    let tail_wasm = build_tail_call_test_wasm();
    assert_aarch64_oracle(
        "a64_stage7_tail_call",
        &tail_wasm,
        &[
            ("even", Value::I32(0)),
            ("even", Value::I32(1)),
            ("even", Value::I32(2_500)),
            ("even", Value::I32(2_501)),
            ("even_ind", Value::I32(1_500)),
            ("even_ind", Value::I32(1_501)),
            ("grow_arity", Value::I32(0)),
            ("grow_arity", Value::I32(5)),
            ("grow_arity", Value::I32(1_500)),
            ("check_multiret", Value::I64(100)),
            ("check_multiret", Value::I64(-42)),
            ("grow_multiret", Value::I32(0)),
            ("grow_multiret", Value::I32(500)),
            ("ind_trap", Value::I32(5)),
            ("ind_trap", Value::I32(4)),
            ("ind_trap", Value::I32(99)),
        ],
        0,
    );

    // 3. `Op::F64AxpyLoop` edge cases + `matmul_f64.wasm` + `heapsort_i32.wasm` on AArch64 NEON.
    let axpy_wasm = build_axpy_edge_test_wasm();
    let axpy_calls: Vec<(&str, Value)> = (0..=10)
        .chain([20, 21, 22, 23, 99])
        .map(|k| ("run_case", Value::I32(k)))
        .collect();
    assert_aarch64_oracle("a64_stage7_f64_axpy_edges", &axpy_wasm, &axpy_calls, 512);

    for (name, arg) in [("matmul_f64", 16), ("heapsort_i32", 128)] {
        let wasm = std::fs::read(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("fixtures/{name}.wasm")),
        )
        .unwrap();
        assert_aarch64_oracle(
            &format!("a64_stage7_{name}"),
            &wasm,
            &[
                ("run", Value::I32(0)),
                ("run", Value::I32(1)),
                ("run", Value::I32(arg)),
            ],
            256,
        );
    }

    // 4. Growable `memory64` 1-branch bounds check on AArch64.
    let mem64_wasm = build_mem64_1branch_test_wasm();
    assert_aarch64_oracle(
        "a64_stage7_mem64_1branch",
        &mem64_wasm,
        &[
            ("load_off0", Value::I64(0)),
            ("load_off0", Value::I64(65528)),
            ("load_off0", Value::I64(65529)),
            ("load_off0", Value::I64(-1)),
            ("store_load_off8", Value::I64(0)),
            ("store_load_off8", Value::I64(65520)),
            ("store_load_off8", Value::I64(65521)),
            ("load_off_big", Value::I64(0)),
            ("grow_store_load_off8", Value::I64(70000)),
            ("load_off_big", Value::I64(0)),
        ],
        64,
    );

    // 5. AArch64 small-const multiply strength reduction (shifted ADD/SUB) & `val_upper32_zero` elision.
    let consts = [
        0,
        1,
        -1,
        2,
        -2,
        3,
        -3,
        5,
        -5,
        6,
        7,
        -7,
        9,
        -9,
        10,
        12,
        15,
        -15,
        17,
        18,
        20,
        24,
        25,
        27,
        31,
        -31,
        33,
        36,
        40,
        45,
        48,
        63,
        -63,
        65,
        72,
        81,
        i32::MIN,
    ];
    let mut b32 = vec![0x41, 0, 0x21, 1]; // acc = 0
    for &k in &consts {
        b32.extend_from_slice(&[0x20, 1, 0x20, 0, 0x41]);
        leb_i32(&mut b32, k);
        b32.extend_from_slice(&[0x6c, 0x73, 0x21, 1]); // acc ^= x * k
    }
    b32.extend_from_slice(&[0x20, 1]);

    let mut b64 = vec![0x42, 0, 0x21, 1]; // acc = 0
    for &k in &consts {
        b64.extend_from_slice(&[0x20, 1, 0x20, 0, 0x42]);
        leb_i32(&mut b64, k);
        b64.extend_from_slice(&[0x7e, 0x85, 0x21, 1]);
    }
    // Exercise `val_upper32_zero`: (x as u32 -> i64.extend_i32_u -> i32.wrap_i64 -> i64.extend_i32_u) ^ (x >> 32)
    b64.extend_from_slice(&[
        0x20, 1, 0x20, 0, 0xa7, 0xad, 0xa7, 0xad, 0x85, 0x20, 0, 0x42, 33, 0x88, 0xa7, 0xad, 0x85,
    ]);
    let mul_wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7e], &[0x7e])]),
        func_sec(&[0, 1]),
        export_sec(&[("mul32", 0, 0), ("mul64_u32z", 0, 1)]),
        code_sec(&[enc_body(&[(1, 0x7f)], &b32), enc_body(&[(1, 0x7e)], &b64)]),
    ]);
    assert_aarch64_oracle(
        "a64_stage7_mul_strength_u32z",
        &mul_wasm,
        &[
            ("mul32", Value::I32(0)),
            ("mul32", Value::I32(1)),
            ("mul32", Value::I32(-1)),
            ("mul32", Value::I32(0x1234_5678)),
            ("mul32", Value::I32(i32::MIN)),
            ("mul64_u32z", Value::I64(0)),
            ("mul64_u32z", Value::I64(-1)),
            ("mul64_u32z", Value::I64(0x1234_5678_9abc_def0)),
            ("mul64_u32z", Value::I64(i64::MIN)),
        ],
        0,
    );
}

#[test]
fn aarch64_general_counted_loop_autovec_neon_parity_and_overlap_fallback() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, section, type_sec, wasm_module,
    };

    // Exercises VecElemLoop (i32 add, i32 xor scalar, f32 mul, f64 add, i64 sub, AND partial-overlap
    // loop-carried dependency c[i+1] = c[i] + 3 which MUST fall back to scalar!) + VecReduceLoop
    // (i32 dot, i32 sum, i64 sum, i64 xor) on AArch64 NEON + A64Vm vs wtime-runtime oracle.
    let mut b = Vec::new();
    // Init i32 a[0..n]@0, b[0..n]@4096, and i64 x[0..n]@16384, y[0..n]@24576
    b.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1,
        // a[i] = i*3 + 1 at 0 + (i<<2)
        0x20, 1, 0x41, 2, 0x74, 0x20, 1, 0x41, 3, 0x6c, 0x41, 1, 0x6a, 0x36, 2, 0,
        // b[i] = i*5 + 2 at 4096 (0x80 0x20) + (i<<2)
        0x20, 1, 0x41, 2, 0x74, 0x20, 1, 0x41, 5, 0x6c, 0x41, 2, 0x6a, 0x36, 2, 0x80, 0x20,
        // x[i] (i64) at 16384 (0x80 0x80 0x01) + (i<<3)
        0x20, 1, 0x41, 3, 0x74, 0x20, 1, 0xad, 0x42, 7, 0x7e, 0x42, 11, 0x7c, 0x37, 3, 0x80, 0x80,
        0x01, // y[i] (i64) at 24576 (0x80 0xc0 0x01) + (i<<3)
        0x20, 1, 0x41, 3, 0x74, 0x20, 1, 0xad, 0x42, 13, 0x7e, 0x42, 17, 0x7c, 0x37, 3, 0x80, 0xc0,
        0x01, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // 1. c[i]@8192 = a[i]@0 + b[i]@4096 (VecElemLoop I32Add)
    b.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        2, 0x74, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20,
        0x6a, 0x36, 2, 0x80, 0x40, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // 2. Partial overlap (MUST fall back to scalar!): c[i+1] = c[i] + 3 (dst_off=8196, src_off=8192)
    b.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        2, 0x74, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x40, 0x41, 3, 0x6a, 0x36, 2, 0x84, 0x40,
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // 3. z[i]@32768 (0x80 0x80 0x02) = x[i]@16384 - y[i]@24576 (VecElemLoop I64Sub)
    b.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        3, 0x74, 0x20, 1, 0x41, 3, 0x74, 0x29, 3, 0x80, 0x80, 0x01, 0x20, 1, 0x41, 3, 0x74, 0x29,
        3, 0x80, 0xc0, 0x01, 0x7d, 0x37, 3, 0x80, 0x80, 0x02, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1,
        0x0c, 0, 0x0b, 0x0b,
    ]);
    // 4. dot32 = sum(c[i] * b[i]) (VecReduceLoop I32Dot)
    b.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 2, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x40, 0x20, 1, 0x41, 2, 0x74, 0x28, 2,
        0x80, 0x20, 0x6c, 0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // 5. sum64 = sum(z[i]) (VecReduceLoop I64Sum, local 3 is i64)
    b.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x42, 0, 0x21, 3, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 3, 0x20, 1, 0x41, 3, 0x74, 0x29, 3, 0x80, 0x80, 0x02, 0x7c, 0x21, 3, 0x20, 1,
        0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // return dot32 ^ i32.wrap_i64(sum64)
    b.extend_from_slice(&[0x20, 2, 0x20, 3, 0xa7, 0x73]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("run", 0, 0), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[(2, 0x7f), (1, 0x7e)], &b)]),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            optimize: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_vec_autovec", &img.elf);
    let calls = [0, 1, 3, 4, 7, 17, 35].map(|n| ("run", Value::I32(n)));
    assert_aarch64_image_matches_oracle("aarch64 autovec", &wasm, &calls, 16, &img);
}

#[test]
fn aarch64_final_stretch_outer_simd_pmovzxbd_and_sift_down_parity() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_u32, section, type_sec, wasm_module,
    };

    let enc_f32 = |buf: &mut Vec<u8>, v: f32| {
        buf.push(0x43);
        buf.extend_from_slice(&v.to_bits().to_le_bytes());
    };
    let enc_simd_op = |buf: &mut Vec<u8>, op: u32| {
        buf.push(0xfd);
        leb_u32(buf, op);
    };

    // f0(mode: i32) -> i32: Op::SimdOuterLoop with NaN / +Inf / -0.0 and trip counts 0, 1, 3, 4, 5, 17!
    let mut b0 = Vec::new();
    b0.extend_from_slice(&[0x20, 0, 0x41, 0x7f, 0x46, 0x04, 0x40]); // arg == -1 -> NaN, end=9
    enc_f32(&mut b0, f32::NAN);
    b0.extend_from_slice(&[0x21, 5, 0x41, 9, 0x21, 1, 0x05]);
    b0.extend_from_slice(&[0x20, 0, 0x41, 0x7e, 0x46, 0x04, 0x40]); // arg == -2 -> +Inf, end=9
    enc_f32(&mut b0, f32::INFINITY);
    b0.extend_from_slice(&[0x21, 5, 0x41, 9, 0x21, 1, 0x05]);
    enc_f32(&mut b0, 0.05f32);
    b0.extend_from_slice(&[0x21, 5, 0x20, 0, 0x21, 1, 0x0b, 0x0b]);
    b0.extend_from_slice(&[
        0x41, 0, 0x21, 3, 0x20, 1, 0x45, 0x04, 0x40, 0x41, 0, 0x0f, 0x0b,
    ]);
    b0.extend_from_slice(&[0x41, 0, 0x21, 2, 0x03, 0x40]); // outer loop
    b0.extend_from_slice(&[0x20, 2, 0xb3]);
    enc_f32(&mut b0, 0.1f32);
    b0.push(0x94);
    enc_f32(&mut b0, -1.5f32);
    b0.extend_from_slice(&[0x92, 0x20, 5, 0x92, 0x21, 6]); // x0
    b0.extend_from_slice(&[0x41, 0, 0x21, 4, 0x20, 6, 0x21, 7]);
    b0.extend_from_slice(&[0x02, 0x7f, 0x03, 0x40, 0x20, 7]);
    enc_f32(&mut b0, 4.0);
    b0.extend_from_slice(&[0x5e, 0x04, 0x40, 0x20, 4, 0x0c, 2, 0x0b]); // if x > 4.0 break(it)
    b0.extend_from_slice(&[
        0x20, 7, 0x20, 7, 0x94, 0x20, 6, 0x92, 0x21, 7, 0x20, 4, 0x41, 1, 0x6a, 0x22, 4, 0x41, 16,
        0x47, 0x0d, 0, 0x0b, 0x41, 16, 0x0b, 0x20, 3, 0x6a, 0x21, 3, 0x20, 2, 0x41, 1, 0x6a, 0x22,
        2, 0x20, 1, 0x47, 0x0d, 0, 0x0b, 0x20, 3,
    ]);

    // f1(x: i32) -> i32: exercises `V128_UN_I32X4_EXTEND_LOW_I8X16_U` on AArch64 NEON (`2× uxtl`).
    let mut b1 = Vec::new();
    b1.extend_from_slice(&[0x41, 0, 0x20, 0, 0x36, 2, 0, 0x41, 0]);
    enc_simd_op(&mut b1, 0);
    b1.extend_from_slice(&[2, 0]);
    enc_simd_op(&mut b1, 137);
    enc_simd_op(&mut b1, 169);
    b1.extend_from_slice(&[0x21, 1, 0x20, 1]);
    enc_simd_op(&mut b1, 27);
    b1.push(0);
    for lane in 1u8..4 {
        b1.extend_from_slice(&[0x20, 1]);
        enc_simd_op(&mut b1, 27);
        b1.push(lane);
        b1.push(0x6a);
    }

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("outer_simd", 0, 0), ("zxbd", 0, 1), ("memory", 2, 0)]),
        code_sec(&[
            enc_body(&[(4, 0x7f), (3, 0x7d)], &b0),
            enc_body(&[(1, 0x7b)], &b1),
        ]),
    ]);
    // Verify Stage 2 IR actually emits `Op::SimdOuterLoop` on f0 and `V128_UN_I32X4_EXTEND_LOW_I8X16_U` on f1.
    let val = wtime_validate::validate(
        &wasm,
        &crate::x64::module::x64_validate_features(),
        &crate::x64::module::x64_validate_limits(),
    )
    .unwrap();
    let module = crate::x64::module::admit_x64_module(val.decoded()).unwrap();
    let mut irs: Vec<_> = (0..2)
        .map(|bi| crate::x64::ir::lower_wasm_to_ir(val.decoded(), &module, bi).unwrap())
        .collect();
    let eff = crate::x64::opt::compute_module_effects(&irs, &module, None).unwrap();
    for ir in &mut irs {
        crate::x64::opt::optimize_func_stage2(ir, &module, &eff, None).unwrap();
        crate::x64::verify::verify_ir(ir, &module).unwrap();
    }
    assert!(
        irs[0]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i.op, crate::x64::ir::Op::SimdOuterLoop { .. })),
        "AArch64 f0 must emit Op::SimdOuterLoop"
    );
    assert!(
        irs[1]
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(
                i.op,
                crate::x64::ir::Op::V128Un {
                    op: crate::x64::ir::V128_UN_I32X4_EXTEND_LOW_I8X16_U,
                    ..
                }
            )),
        "AArch64 f1 must emit V128_UN_I32X4_EXTEND_LOW_I8X16_U"
    );
    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            optimize: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_final_stretch", &img.elf);
    let calls = [
        ("outer_simd", Value::I32(0)),
        ("outer_simd", Value::I32(1)),
        ("outer_simd", Value::I32(3)),
        ("outer_simd", Value::I32(4)),
        ("outer_simd", Value::I32(5)),
        ("outer_simd", Value::I32(17)),
        ("outer_simd", Value::I32(-1)),
        ("outer_simd", Value::I32(-2)),
        ("zxbd", Value::I32(0x80ff_017fu32 as i32)),
        ("zxbd", Value::I32(0x1234_5678)),
    ];
    assert_aarch64_image_matches_oracle("aarch64 final stretch", &wasm, &calls, 16, &img);
}

#[test]
fn aarch64_wave_b_mul_wide_and_widen_reduce_neon_parity() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
    };

    let push_i64 = |v: &mut Vec<u8>, mut val: i64| {
        v.push(0x42);
        loop {
            let byte = (val & 0x7f) as u8;
            val >>= 7;
            let done = (val == 0 && (byte & 0x40) == 0) || (val == -1 && (byte & 0x40) != 0);
            if done {
                v.push(byte);
                break;
            }
            v.push(byte | 0x80);
        }
    };

    let emit_schoolbook_mul_wide = |out: &mut Vec<u8>,
                                    a: u8,
                                    b: u8,
                                    alo: u8,
                                    ahi: u8,
                                    blo: u8,
                                    bhi: u8,
                                    p1: u8,
                                    p2: u8,
                                    lo_out: u8,
                                    hi_out: u8| {
        out.extend_from_slice(&[0x20, a, 0x20, b, 0x7e, 0x21, lo_out]);
        out.extend_from_slice(&[0x20, b]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x21, blo, 0x20, b, 0x42, 32, 0x88, 0x21, bhi]);
        out.extend_from_slice(&[0x20, a]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x21, alo, 0x20, a, 0x42, 32, 0x88, 0x21, ahi]);
        out.extend_from_slice(&[
            0x20, alo, 0x20, bhi, 0x7e, 0x21, p1, 0x20, ahi, 0x20, blo, 0x7e, 0x21, p2,
        ]);
        out.extend_from_slice(&[0x20, alo, 0x20, blo, 0x7e, 0x42, 32, 0x88, 0x20, p1]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x7c, 0x20, p2]);
        push_i64(out, 0xffff_ffff);
        out.extend_from_slice(&[0x83, 0x7c]);
        out.extend_from_slice(&[
            0x42, 32, 0x88, 0x20, p1, 0x42, 32, 0x88, 0x7c, 0x20, p2, 0x42, 32, 0x88, 0x7c, 0x20,
            ahi, 0x20, bhi, 0x7e, 0x7c, 0x21, hi_out,
        ]);
    };

    // f0: `mul_wide(case_id: i32) -> i32` (runtime + const10 + add_carry Select(1,0))
    let mut b0 = Vec::new();
    b0.extend_from_slice(&[
        0x20, 0, 0x41, 4, 0x74, 0x29, 3, 0, 0x21, 1, 0x20, 0, 0x41, 4, 0x74, 0x29, 3, 8, 0x21, 2,
    ]);
    emit_schoolbook_mul_wide(&mut b0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    b0.extend_from_slice(&[
        0x20, 9, 0x20, 2, 0x7c, 0x21, 13, 0x42, 1, 0x42, 0, 0x20, 13, 0x20, 9, 0x54, 0x1b, 0x21,
        14, 0x20, 13, 0x21, 11, 0x20, 10, 0x20, 14, 0x7c, 0x21, 12,
    ]);
    b0.extend_from_slice(&[0x42, 10, 0x21, 2]);
    emit_schoolbook_mul_wide(&mut b0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    b0.extend_from_slice(&[
        0x20, 11, 0x20, 9, 0x85, 0x20, 12, 0x20, 10, 0x85, 0x42, 7, 0x89, 0x85, 0x21, 11, 0x20, 11,
        0x20, 11, 0x42, 32, 0x88, 0x85, 0xa7,
    ]);

    // f1: `widen_reduce(n: i32) -> i32` (U32ZextSum + U32XorZextSum on NEON `uaddlp`)
    let mut b1 = Vec::new();
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1, 0x41,
        2, 0x74, 0x20, 1, 0x41,
    ]);
    leb_i32(&mut b1, 0x7f4a_7c15u32 as i32);
    b1.extend_from_slice(&[0x6c, 0x41]);
    leb_i32(&mut b1, 0x8000_0005u32 as i32);
    b1.extend_from_slice(&[
        0x73, 0x36, 2, 0x80, 0x20, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    b1.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut b1, 0x9e37_79b1u32 as i32);
    b1.extend_from_slice(&[0x6c, 0x41]);
    leb_i32(&mut b1, 0x8000_0001u32 as i32);
    b1.extend_from_slice(&[0x72, 0x21, 2]);
    // U32ZextSum
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x42, 17, 0x21, 3, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 3, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20, 0xad, 0x7c, 0x21, 3, 0x20, 1,
        0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // U32XorZextSum
    b1.extend_from_slice(&[
        0x41, 0, 0x21, 1, 0x42, 29, 0x21, 4, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 4, 0x20, 1, 0x41, 2, 0x74, 0x28, 2, 0x80, 0x20, 0x20, 2, 0x73, 0xad, 0x7c, 0x21,
        4, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    b1.extend_from_slice(&[
        0x20, 3, 0x20, 4, 0x42, 5, 0x89, 0x85, 0x21, 3, 0x20, 3, 0x20, 3, 0x42, 32, 0x88, 0x85,
        0xa7,
    ]);

    let pairs: [(u64, u64); 4] = [
        (0, 0),
        (u64::MAX, u64::MAX),
        (0x8000_0000_ffff_ffff, 0xdead_beef_cafe_babe),
        (0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff01),
    ];
    let mut data_payload = vec![1, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_payload, (pairs.len() * 16) as u32);
    for (a, b) in pairs {
        data_payload.extend_from_slice(&a.to_le_bytes());
        data_payload.extend_from_slice(&b.to_le_bytes());
    }

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("mul_wide", 0, 0), ("widen_reduce", 0, 1), ("memory", 2, 0)]),
        code_sec(&[
            enc_body(&[(14, 0x7e)], &b0),
            enc_body(&[(2, 0x7f), (2, 0x7e)], &b1),
        ]),
        section(11, &data_payload),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            optimize: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_wave_b", &img.elf);
    let calls = [
        ("mul_wide", Value::I32(0)),
        ("mul_wide", Value::I32(1)),
        ("mul_wide", Value::I32(2)),
        ("mul_wide", Value::I32(3)),
        ("widen_reduce", Value::I32(0)),
        ("widen_reduce", Value::I32(1)),
        ("widen_reduce", Value::I32(3)),
        ("widen_reduce", Value::I32(4)),
        ("widen_reduce", Value::I32(5)),
        ("widen_reduce", Value::I32(15)),
        ("widen_reduce", Value::I32(16)),
        ("widen_reduce", Value::I32(17)),
        ("widen_reduce", Value::I32(33)),
    ];
    assert_aarch64_image_matches_oracle("aarch64 wave b", &wasm, &calls, 16, &img);
}

#[test]
fn aarch64_byte_mask32_neon_parity_and_squid_cold_tail() {
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_u32, section, type_sec, wasm_module,
    };
    let push_simd = |out: &mut Vec<u8>, op: u32| {
        out.push(0xfd);
        leb_u32(out, op);
    };
    let push_v128_load = |out: &mut Vec<u8>, off: u32| {
        out.push(0xfd);
        out.push(0x00);
        out.push(0x00);
        leb_u32(out, off);
    };
    // f0 (marked cold): x + 99
    let f0 = [0x20, 0, 0x41, 0xe3, 0x00, 0x6a];
    // f1 (hot 2-stream Avx2ByteMask32 lowered to NEON):
    //   param p: i32 -> scans [p..p+32] == b'A' min_u [p+3..p+35] == b'Z'
    let mut f1 = Vec::new();
    f1.extend_from_slice(&[0x41, b'A']);
    push_simd(&mut f1, 0x0f);
    f1.extend_from_slice(&[0x21, 1]);
    f1.extend_from_slice(&[0x41, b'Z']);
    push_simd(&mut f1, 0x0f);
    f1.extend_from_slice(&[0x21, 2]);
    // lo
    f1.extend_from_slice(&[0x20, 0]);
    push_v128_load(&mut f1, 0);
    f1.extend_from_slice(&[0x20, 1]);
    push_simd(&mut f1, 0x23);
    f1.extend_from_slice(&[0x20, 0]);
    push_v128_load(&mut f1, 3);
    f1.extend_from_slice(&[0x20, 2]);
    push_simd(&mut f1, 0x23);
    push_simd(&mut f1, 0x77);
    push_simd(&mut f1, 0x64);
    // hi
    f1.extend_from_slice(&[0x20, 0]);
    push_v128_load(&mut f1, 16);
    f1.extend_from_slice(&[0x20, 1]);
    push_simd(&mut f1, 0x23);
    f1.extend_from_slice(&[0x20, 0]);
    push_v128_load(&mut f1, 19);
    f1.extend_from_slice(&[0x20, 2]);
    push_simd(&mut f1, 0x23);
    push_simd(&mut f1, 0x77);
    push_simd(&mut f1, 0x64);
    f1.extend_from_slice(&[0x41, 16, 0x74, 0x72]);

    let mut mem_init = vec![b'x'; 80];
    for &i in &[0usize, 5, 15, 16, 22, 31, 33] {
        mem_init[i] = b'A';
    }
    for &i in &[3usize, 8, 18, 19, 25, 34, 36] {
        mem_init[i] = b'Z';
    }
    let mut data_payload = vec![1, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_payload, mem_init.len() as u32);
    data_payload.extend_from_slice(&mem_init);
    let mut cold_payload = Vec::new();
    let cname = b"squid:cold";
    leb_u32(&mut cold_payload, cname.len() as u32);
    cold_payload.extend_from_slice(cname);
    cold_payload.extend_from_slice(&[1, 1, 0]); // v1, 1 func: f0

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 1, 1, 2]),
        export_sec(&[("cold_fn", 0, 0), ("scan2", 0, 1), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[], &f0), enc_body(&[(2, 0x7b)], &f1)]),
        section(11, &data_payload),
        section(0, &cold_payload),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            optimize: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("aarch64_bytemask32_cold", &img.elf);
    let calls = [
        ("cold_fn", Value::I32(10)),
        ("scan2", Value::I32(0)),
        ("scan2", Value::I32(1)),
        ("scan2", Value::I32(2)),
        ("scan2", Value::I32(65501)), // exact boundary: 65501 + 3 + 32 == 65536
        ("scan2", Value::I32(65502)), // OOB trap: 65502 + 3 + 32 == 65537
    ];
    assert_aarch64_image_matches_oracle("aarch64 bytemask32 + cold", &wasm, &calls, 16, &img);
}

#[test]
fn aarch64_neon_blur3_axpy_and_bytesum_vectorized_encodings_and_parity() {
    use crate::aarch64::asm::{A64Asm, Reg, VReg};
    use crate::x64::OFF_SCRATCH_V128;
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
    };

    let enc = |f: fn(&mut A64Asm)| -> u32 {
        let mut a = A64Asm::new();
        f(&mut a);
        a.finish().unwrap();
        u32::from_le_bytes(a.code[0..4].try_into().unwrap())
    };
    let uaddl_w = enc(|a| a.uaddl_128(false, 0, VReg::V4, VReg::V0, VReg::V1));
    let uaddw_w = enc(|a| a.uaddw_128(false, 0, VReg::V4, VReg::V4, VReg::V2));
    let uadalp_h_w = enc(|a| a.uadalp_128(0, VReg::V1, VReg::V31));
    let uadalp_s_w = enc(|a| a.uadalp_128(1, VReg::V0, VReg::V1));
    let scratch_v0_str = enc(|a| a.str_q_uimm(VReg::V0, Reg::X28, OFF_SCRATCH_V128 as u32));

    // Build a module with:
    // - f0(n): MemByteSum over [0..n]
    // - f1(n): 3-tap blur / 3 (non-pow2) and / 4 (pow2) over [0..n] -> [512..] and [1024..]
    // - f2(n): f64 AXPY (`dst[i] += src[i] * -1.75`, `dst[i] -= src[i] * 0.625`)
    let mut seed = vec![0u8; 512];
    for (i, b) in seed.iter_mut().enumerate() {
        *b = if i < 64 {
            0xff
        } else {
            ((i.wrapping_mul(73).wrapping_add(19)) & 0xff) as u8
        };
    }
    let mut f64_a = Vec::new();
    let mut f64_b = Vec::new();
    for i in 0..16 {
        let x = (i as f64 - 5.25) * 1.125;
        let y = if i == 3 {
            -0.0f64
        } else {
            (i as f64 + 0.5) * -0.375
        };
        f64_a.extend_from_slice(&x.to_le_bytes());
        f64_b.extend_from_slice(&y.to_le_bytes());
    }
    let mut data_sec = vec![3, 0, 0x41, 0, 0x0b];
    leb_u32(&mut data_sec, seed.len() as u32);
    data_sec.extend_from_slice(&seed);
    data_sec.extend_from_slice(&[0, 0x41]);
    leb_i32(&mut data_sec, 2048);
    data_sec.push(0x0b);
    leb_u32(&mut data_sec, f64_a.len() as u32);
    data_sec.extend_from_slice(&f64_a);
    data_sec.extend_from_slice(&[0, 0x41]);
    leb_i32(&mut data_sec, 2560);
    data_sec.push(0x0b);
    leb_u32(&mut data_sec, f64_b.len() as u32);
    data_sec.extend_from_slice(&f64_b);

    // f0(n): sum bytes [0..n] -> triggers Op::MemByteSum
    let f0 = vec![
        0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d,
        1, 0x20, 2, 0x20, 1, 0x2d, 0, 0, 0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0,
        0x0b, 0x0b, 0x20, 2,
    ];
    // Helper for 3-tap blur / div from [0..n] -> [dst..dst+n], returning byte checksum.
    let make_blur = |dst: i32, div: i32| -> Vec<u8> {
        let mut b = vec![
            0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1, 0x20, 1,
            0x41,
        ];
        leb_i32(&mut b, dst);
        b.extend_from_slice(&[
            0x6a, 0x20, 1, 0x2d, 0, 0, 0x20, 1, 0x2d, 0, 1, 0x6a, 0x20, 1, 0x2d, 0, 2, 0x6a, 0x41,
        ]);
        leb_i32(&mut b, div);
        b.extend_from_slice(&[
            0x6e, 0x3a, 0, 0, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
        ]);
        // Sum dst[0..n]
        b.extend_from_slice(&[
            0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f,
            0x0d, 1, 0x20, 2, 0x20, 1, 0x41,
        ]);
        leb_i32(&mut b, dst);
        b.extend_from_slice(&[
            0x6a, 0x2d, 0, 0, 0x6a, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
            0x20, 2,
        ]);
        b
    };
    let f1 = make_blur(512, 3);
    let f2 = make_blur(1024, 4);
    // f3(n): f64 AXPY (`dst[2048+i*8] += src[2560+i*8] * -1.75`), returning bit-exact XOR hash of dst[0..n].
    let mut f3 = vec![
        0x41, 0, 0x21, 1, 0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x20, 0, 0x4f, 0x0d, 1,
    ];
    f3.extend_from_slice(&[0x20, 1, 0x41, 3, 0x74, 0x22, 2, 0x41]);
    leb_i32(&mut f3, 2048);
    f3.extend_from_slice(&[0x6a, 0x20, 2, 0x41]);
    leb_i32(&mut f3, 2048);
    f3.extend_from_slice(&[0x6a, 0x2b, 3, 0, 0x20, 2, 0x41]);
    leb_i32(&mut f3, 2560);
    f3.extend_from_slice(&[0x6a, 0x2b, 3, 0, 0x44]);
    f3.extend_from_slice(&(-1.75f64).to_le_bytes());
    f3.extend_from_slice(&[0xa2, 0xa0, 0x39, 3, 0]);
    f3.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b]);
    // Hash all 16 f64s at 2048..2176 into i32!
    f3.extend_from_slice(&[0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2, 0x03, 0x40]);
    f3.extend_from_slice(&[0x20, 2, 0x20, 1, 0x41, 3, 0x74, 0x41]);
    leb_i32(&mut f3, 2048);
    f3.extend_from_slice(&[0x6a, 0x29, 3, 0, 0xa7, 0x73, 0x20, 1, 0x41, 3, 0x74, 0x41]);
    leb_i32(&mut f3, 2048);
    f3.extend_from_slice(&[
        0x6a, 0x29, 3, 0, 0x42, 32, 0x88, 0xa7, 0x73, 0x21, 2, 0x20, 1, 0x41, 1, 0x6a, 0x22, 1,
        0x41, 16, 0x48, 0x0d, 0, 0x0b, 0x20, 2,
    ]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[
            ("bytesum", 0, 0),
            ("blur3", 0, 1),
            ("blur4", 0, 2),
            ("axpy", 0, 3),
            ("memory", 2, 0),
        ]),
        code_sec(&[
            enc_body(&[(2, 0x7f)], &f0),
            enc_body(&[(2, 0x7f)], &f1),
            enc_body(&[(2, 0x7f)], &f2),
            enc_body(&[(2, 0x7f)], &f3),
        ]),
        section(11, &data_sec),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            optimize: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("a64_neon_blur3_axpy_bytesum", &img.elf);
    let words: Vec<u32> = img
        .text
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .collect();
    assert!(
        words.contains(&uaddl_w),
        "MemByteBlur3Div must emit NEON uaddl"
    );
    assert!(
        words.contains(&uaddw_w),
        "MemByteBlur3Div must emit NEON uaddw"
    );
    assert!(
        words.contains(&uadalp_h_w) && words.contains(&uadalp_s_w),
        "MemByteSum must emit unrolled NEON uadalp"
    );
    assert!(
        !words.contains(&scratch_v0_str),
        "F64AxpyLoop must NOT spill V0 to [CTX + OFF_SCRATCH_V128]"
    );

    let calls = [
        ("bytesum", Value::I32(0)),
        ("bytesum", Value::I32(16)),
        ("bytesum", Value::I32(48)),
        ("bytesum", Value::I32(64)),
        ("bytesum", Value::I32(80)),
        ("bytesum", Value::I32(144)),
        ("bytesum", Value::I32(512)),
        ("blur3", Value::I32(0)),
        ("blur3", Value::I32(16)),
        ("blur3", Value::I32(32)),
        ("blur3", Value::I32(80)),
        ("blur3", Value::I32(256)),
        ("blur4", Value::I32(0)),
        ("blur4", Value::I32(16)),
        ("blur4", Value::I32(64)),
        ("blur4", Value::I32(256)),
        ("axpy", Value::I32(0)),
        ("axpy", Value::I32(1)),
        ("axpy", Value::I32(2)),
        ("axpy", Value::I32(3)),
        ("axpy", Value::I32(4)),
        ("axpy", Value::I32(5)),
        ("axpy", Value::I32(7)),
        ("axpy", Value::I32(13)),
        ("axpy", Value::I32(16)),
    ];
    assert_aarch64_image_matches_oracle("a64_neon_blur3_axpy_bytesum", &wasm, &calls, 0, &img);
}

#[test]
fn aarch64_expanded_neon_encodings_and_simd_relaxed_parity() {
    use crate::aarch64::asm::{A64Asm, Reg, VReg};
    use crate::x64::tests_unit::{
        code_sec, enc_body, export_sec, func_sec, leb_u32, section, type_sec, wasm_module,
    };

    // 1. Bit-exact ARMv8-A NEON encoding verification against ARMv8-A ARM bitfields.
    let mut a = A64Asm::new();
    a.stp_q_post(VReg::V30, VReg::V30, Reg::X9, 32); // 0xac81_793e
    a.ldp_q_pre(VReg::V30, VReg::V31, Reg::X1, -32); // 0xadff_7c3e
    a.tbl2_16b(VReg::V0, VReg::V1, VReg::V2); // 0x4e02_2020
    a.rev64_128(2, VReg::V0, VReg::V1); // 0x4ea0_0820
    a.rev32_128(0, VReg::V0, VReg::V1); // 0x6e20_0820
    a.rev16_128(VReg::V0, VReg::V1); // 0x4e20_1820
    a.shl_imm_v128(2, VReg::V0, VReg::V1, 3); // 0x4f23_5420
    a.uqxtn_128(false, 2, VReg::V0, VReg::V1); // 0x2ea1_4820
    a.sqxtn_128(false, 2, VReg::V0, VReg::V1); // 0x0ea1_4820
    a.xtn_128(false, 2, VReg::V0, VReg::V1); // 0x0ea1_2820
    a.shll_128(false, 2, VReg::V0, VReg::V1); // 0x2ea1_3820
    a.umlal_128(false, 2, VReg::V0, VReg::V1, VReg::V2); // 0x2ea2_8020
    a.addv_128(1, VReg::V30, VReg::V30); // 0x4e71_bbde
    a.addv_128(2, VReg::V30, VReg::V30); // 0x4eb1_bbde
    a.umaxv_128(2, VReg::V31, VReg::V0); // 0x6eb0_a81f
    a.cmeq_zero_v128(3, VReg::V31, VReg::V0); // 0x4ee0_981f
    a.movi_16b_imm(VReg::V0, 0xff); // 0x4f07_e7e0
    a.finish().unwrap();

    let expected: [u32; 17] = [
        0xac81_793e,
        0xadff_7c3e,
        0x4e02_2020,
        0x4ea0_0820,
        0x6e20_0820,
        0x4e20_1820,
        0x4f23_5420,
        0x2ea1_4820,
        0x0ea1_4820,
        0x0ea1_2820,
        0x2ea1_3820,
        0x2ea2_8020,
        0x4e71_bbde,
        0x4eb1_bbde,
        0x6eb0_a81f,
        0x4ee0_981f,
        0x4f07_e7e0,
    ];
    let got: Vec<u32> = a
        .code
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect();
    assert_eq!(got.as_slice(), &expected);

    // 2. End-to-end Wasm module exercising EVERY expanded NEON lowering:
    //    - 2-reg `tbl2_16b` arbitrary shuffle + `rev16`/`rev32`/`rev64` shuffles
    //    - Pure-NEON `i32x4.trunc_sat_f64x2_{s,u}_zero` (NaN, ±Inf, >i32::MAX, <i32::MIN, >u32::MAX, -0.5)
    //    - Pure-NEON `i64x2.mul` (full 64-bit corner values & self-square `a * a`)
    //    - Single-instruction constant shifts (`shl`/`shr_s`/`shr_u` across 8/16/32/64-bit lanes)
    //    - `umaxv`/`addv`/`cmeq #0` for `v128.any_true`, `i64x2.all_true`, `i16x8`/`i32x4.bitmask`
    //    - `movi_16b_imm` uniform-byte v128 constant (`[0xa5; 16]`)
    //    - Direct 3-insn `i32x4.dot_i16x8_s`
    let mut f = Vec::new();
    // Load two v128 inputs from mem[p0 * 32] and mem[p0 * 32 + 16] into locals 1, 2
    let load_pair = |b: &mut Vec<u8>| {
        b.extend_from_slice(&[0x20, 0, 0x41, 5, 0x74, 0xfd, 0x00, 0, 0, 0x21, 1]);
        b.extend_from_slice(&[0x20, 0, 0x41, 5, 0x74, 0xfd, 0x00, 0, 16, 0x21, 2]);
    };
    load_pair(&mut f);
    // (a) Arbitrary 2-input shuffle -> triggers `tbl2_16b`
    f.extend_from_slice(&[
        0x20, 1, 0x20, 2, 0xfd, 0x0d, 31, 0, 17, 2, 29, 5, 19, 7, 23, 11, 25, 13, 21, 3, 16, 15,
    ]);
    // (b) `rev16.16b`, `rev32.16b`, `rev64.16b`, `rev64.4s`
    f.extend_from_slice(&[
        0x20, 1, 0xfd, 0x0d, 1, 0, 3, 2, 5, 4, 7, 6, 9, 8, 11, 10, 13, 12, 15, 14,
    ]);
    f.extend_from_slice(&[
        0x20, 1, 0xfd, 0x0d, 3, 2, 1, 0, 7, 6, 5, 4, 11, 10, 9, 8, 15, 14, 13, 12,
    ]);
    f.extend_from_slice(&[
        0x20, 1, 0xfd, 0x0d, 7, 6, 5, 4, 3, 2, 1, 0, 15, 14, 13, 12, 11, 10, 9, 8,
    ]);
    f.extend_from_slice(&[
        0x20, 1, 0xfd, 0x0d, 4, 5, 6, 7, 0, 1, 2, 3, 12, 13, 14, 15, 8, 9, 10, 11,
    ]);
    // (c) `i64x2.mul(a, b)` + `i64x2.mul(a, a)` (self-square!) -> pure NEON rev64/mul/xtn/addp/shll/umlal
    f.extend_from_slice(&[0x20, 1, 0x20, 2, 0xfd, 0xd5, 0x01]);
    f.extend_from_slice(&[0xfd, 0x51]); // xor accumulate
    f.extend_from_slice(&[0x20, 1, 0x20, 1, 0xfd, 0xd5, 0x01]);
    f.extend_from_slice(&[0xfd, 0x51]);
    // (d) Constant shifts across all 4 lane widths -> single-insn `shl`/`sshr`/`ushr`
    f.extend_from_slice(&[0x41, 3, 0xfd, 0x6b]); // i8x16.shl #3
    f.extend_from_slice(&[0x41, 5, 0xfd, 0x8c, 0x01]); // i16x8.shr_s #5
    f.extend_from_slice(&[0x41, 7, 0xfd, 0xad, 0x01]); // i32x4.shr_u #7
    f.extend_from_slice(&[0x41, 11, 0xfd, 0xcb, 0x01]); // i64x2.shl #11
    f.extend_from_slice(&[0x41, 0, 0xfd, 0xcc, 0x01]); // i64x2.shr_s #0
    // (e) Uniform-byte v128.const `[0xa5; 16]` -> `movi v*.16b, #0xa5`
    f.extend_from_slice(&[0xfd, 0x0c]);
    f.extend_from_slice(&[0xa5u8; 16]);
    f.extend_from_slice(&[0xfd, 0x51]); // xor
    // (f) `i32x4.dot_i16x8_s`
    f.extend_from_slice(&[0x20, 1, 0x20, 2, 0xfd, 0xba, 0x01]);
    f.extend_from_slice(&[0xfd, 0x51]);
    // (g) `i32x4.trunc_sat_f64x2_s_zero` and `i32x4.trunc_sat_f64x2_u_zero`
    f.extend_from_slice(&[0x20, 1, 0xfd, 0xfc, 0x01]);
    f.extend_from_slice(&[0xfd, 0x51]);
    f.extend_from_slice(&[0x20, 2, 0xfd, 0xfd, 0x01]);
    f.extend_from_slice(&[0xfd, 0x51]);
    // Save final v128 into local 3 and combine with `any_true`, `i64x2.all_true`, `i16x8.bitmask`, `i32x4.bitmask`
    f.extend_from_slice(&[0x22, 3]);
    f.extend_from_slice(&[0xfd, 0x53]); // any_true
    f.extend_from_slice(&[0x20, 3, 0xfd, 0xc3, 0x01, 0x41, 1, 0x74, 0x72]); // | (i64x2.all_true << 1)
    f.extend_from_slice(&[0x20, 3, 0xfd, 0x84, 0x01, 0x41, 2, 0x74, 0x72]); // | (i16x8.bitmask << 2)
    f.extend_from_slice(&[0x20, 3, 0xfd, 0xa4, 0x01, 0x41, 10, 0x74, 0x72]); // | (i32x4.bitmask << 10)
    f.extend_from_slice(&[0x20, 3, 0xfd, 0x1b, 0, 0x73]); // ^ lane0
    f.extend_from_slice(&[0x20, 3, 0xfd, 0x1b, 1, 0x73]); // ^ lane1
    f.extend_from_slice(&[0x20, 3, 0xfd, 0x1b, 2, 0x73]); // ^ lane2
    f.extend_from_slice(&[0x20, 3, 0xfd, 0x1b, 3, 0x73]); // ^ lane3

    // Build data segment with rich edge-case vectors (including f64 NaN, ±Inf, ±2^31, 2^32, -0.5, 0, huge u64s)
    let mut init_data = Vec::new();
    let cases: [([u8; 16], [u8; 16]); 5] = [
        ([0u8; 16], [0u8; 16]),
        (
            [0xff; 16],
            [
                0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 1, 2, 3, 4, 5, 6, 7, 8,
            ],
        ),
        (
            {
                let mut b = [0u8; 16];
                b[0..8].copy_from_slice(&f64::NAN.to_le_bytes());
                b[8..16].copy_from_slice(&f64::INFINITY.to_le_bytes());
                b
            },
            {
                let mut b = [0u8; 16];
                b[0..8].copy_from_slice(&f64::NEG_INFINITY.to_le_bytes());
                b[8..16].copy_from_slice(&(-0.5f64).to_le_bytes());
                b
            },
        ),
        (
            {
                let mut b = [0u8; 16];
                b[0..8].copy_from_slice(&2_147_483_647.9f64.to_le_bytes());
                b[8..16].copy_from_slice(&(-2_147_483_648.9f64).to_le_bytes());
                b
            },
            {
                let mut b = [0u8; 16];
                b[0..8].copy_from_slice(&4_294_967_295.9f64.to_le_bytes());
                b[8..16].copy_from_slice(&4_294_967_296.0f64.to_le_bytes());
                b
            },
        ),
        (
            {
                let mut b = [0u8; 16];
                b[0..8].copy_from_slice(&1e20f64.to_le_bytes());
                b[8..16].copy_from_slice(&(-1e20f64).to_le_bytes());
                b
            },
            {
                let mut b = [0u8; 16];
                b[0..8].copy_from_slice(&0x8000_0001_ffff_ffffu64.to_le_bytes());
                b[8..16].copy_from_slice(&0xdead_beef_cafe_babeu64.to_le_bytes());
                b
            },
        ),
    ];
    for (v0, v1) in &cases {
        init_data.extend_from_slice(v0);
        init_data.extend_from_slice(v1);
    }
    let mut dsec = vec![1, 0, 0x41, 0, 0x0b];
    leb_u32(&mut dsec, init_data.len() as u32);
    dsec.extend_from_slice(&init_data);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        section(5, &[1, 1, 1, 1]),
        export_sec(&[("test_neon", 0, 0), ("memory", 2, 0)]),
        code_sec(&[enc_body(&[(3, 0x7b)], &f)]),
        section(11, &dsec),
    ]);

    let img = compile_wasm_to_aarch64_for_test(
        &wasm,
        &A64CompileOptions {
            optimize: true,
            ..Default::default()
        },
    )
    .unwrap();
    verify_disasm_aarch64("a64_expanded_neon_lowering", &img.elf);

    // Structurally verify key new NEON instructions are actually emitted in `.text`!
    let words: Vec<u32> = img
        .text
        .as_chunks::<4>()
        .0
        .iter()
        .map(|&c| u32::from_le_bytes(c))
        .collect();
    assert!(
        words.iter().any(|&w| (w & 0xffe0_fc00) == 0x4e00_2000),
        "expected 2-reg NEON `tbl` (`tbl2_16b`) in .text"
    );
    assert!(
        words.iter().any(|&w| (w & 0xff3f_fc00) == 0x4e20_1800),
        "expected NEON `rev16.16b` in .text"
    );
    assert!(
        words.iter().any(|&w| (w & 0xff3f_fc00) == 0x6e20_0800),
        "expected NEON `rev32` in .text"
    );
    assert!(
        words.iter().any(|&w| (w & 0xff3f_fc00) == 0x4e20_0800),
        "expected NEON `rev64` in .text"
    );
    assert!(
        words
            .iter()
            .any(|&w| (w & 0xff80_fc00) == 0x4f00_5400 && ((w >> 19) & 15) != 0),
        "expected NEON immediate `shl` in .text"
    );
    assert!(
        words.iter().any(|&w| (w & 0xffff_fc00) == 0x2ea1_4800),
        "expected NEON `uqxtn.2s, .2d` for trunc_sat_f64x2_u_zero"
    );
    assert!(
        words.iter().any(|&w| (w & 0xffff_fc00) == 0x0ea1_4800),
        "expected NEON `sqxtn.2s, .2d` for trunc_sat_f64x2_s_zero"
    );
    assert!(
        words.iter().any(|&w| (w & 0xfff8_fc00) == 0x4f00_e400),
        "expected NEON `movi v*.16b, #imm8` for uniform-byte v128.const"
    );
    assert!(
        words.iter().any(|&w| (w & 0xff3f_fc00) == 0x4e31_b800),
        "expected NEON `addv` for i16x8/i32x4.bitmask"
    );
    assert!(
        words.iter().any(|&w| (w & 0xff3f_fc00) == 0x6e30_a800),
        "expected NEON `umaxv` for v128.any_true / i64x2.all_true"
    );
    assert!(
        words.iter().any(|&w| (w & 0xff20_fc00) == 0x2e20_8000),
        "expected NEON `umlal.2d` for pure-NEON i64x2.mul"
    );

    let calls: Vec<(&str, Value)> = (0..cases.len() as i32)
        .map(|i| ("test_neon", Value::I32(i)))
        .collect();
    assert_aarch64_image_matches_oracle("a64_expanded_neon_lowering", &wasm, &calls, 0, &img);
}
