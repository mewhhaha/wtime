//! Exercise the public native ABI with real C and x64 modules.
use super::*;

const COPY_DIRS: [(u8, u8); 7] = [(0, 0), (0, 1), (0, 2), (2, 0), (2, 1), (2, 2), (3, 2)];

fn bindings_module() -> Vec<u8> {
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
    for (dst, src) in COPY_DIRS {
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
    let mut types = vec![0; bodies.len()];
    types[0] = 1;
    let exports: Vec<_> = exports
        .iter()
        .map(|(n, k, i)| (n.as_str(), *k, *i))
        .collect();
    wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f; 4], &[0x7f])]),
        section(2, &imports),
        func_sec(&types),
        section(4, &[1, 0x70, 1, 1, 1]),
        section(5, &[5, 1, 1, 3, 1, 0, 1, 1, 0, 1, 1, 0, 1, 1, 0, 1]),
        export_sec(&exports),
        section(9, &[1, 0, 0x41, 0, 0x0b, 1, 2]),
        code_sec(&bodies),
    ])
}

#[test]
fn host_rw_native_binding_copy_and_dispatch() {
    let root = crate::build::create_fresh_test_root("host-rw");
    let Some(driver) = compile_c_test_bin(
        &root.0,
        "driver",
        include_str!("host_rw_driver.c"),
        &["-ldl"],
    ) else {
        return;
    };
    let wasm = bindings_module();
    for mode in ["c", "x64", "x64-hardened", "x64-guard"] {
        let path = root.0.join(format!("{mode}.so"));
        if mode == "c" {
            crate::cgen::build_c_blot_cdylib(
                &wasm,
                &root.0.join("cache"),
                "native",
                Some(1),
                crate::cgen::COpt::O2,
                Some(Duration::from_secs(60)),
                &path,
            )
            .unwrap();
        } else {
            let opts = X64CompileOptions {
                verify: true,
                guard_pages: mode == "x64-guard",
                spectre_mitigations: mode == "x64-hardened",
                ..Default::default()
            };
            fs::write(&path, compile_wasm_to_x64_so(&wasm, &opts).unwrap()).unwrap();
        }
        let status = Command::new(&driver).arg(path).arg(mode).status().unwrap();
        assert!(status.success(), "{mode}: {status}");
    }
}

// Keep several unchanged bodies so the second compilation can take the selective
// validation-index path after just one body changes.
fn admission_module(
    roles: &[(&str, u8, u32)],
    memory: &[u8],
    op: &[u8],
    data: Option<&[u8]>,
) -> Vec<u8> {
    let mut sections = vec![
        type_sec(&[(&[], &[])]),
        func_sec(&[0; 8]),
        section(5, memory),
        export_sec(roles),
    ];
    if data.is_some() {
        sections.push(section(12, &[1]));
    }
    let mut bodies = vec![enc_body(&[], &[]); 8];
    bodies[0] = enc_body(&[], op);
    sections.push(code_sec(&bodies));
    if let Some(data) = data {
        sections.push(section(11, data));
    }
    wasm_module(&sections)
}

#[test]
fn host_rw_admission_cold_and_warm() {
    let root = crate::build::create_fresh_test_root("host-rw-admit");
    let roles = [("squid:host_ro", 2, 1), ("squid:host_rw_dst", 2, 2)];
    let memories = [3, 1, 1, 3, 1, 0, 1, 1, 0, 1];
    let cold = X64CompileOptions::default();
    let warm = X64CompileOptions {
        inc_cache_dir: Some(root.0.join("inc")),
        cache_key_salt: Some([37; 32]),
        opt: true,
        ..cold.clone()
    };
    let passive: &[u8] = &[1, 1, 1, 42];
    let ok = admission_module(&roles, &memories, &[], Some(passive));
    compile_wasm_to_x64_so(&ok, &warm).unwrap();
    let reject = |bad: Vec<u8>, reason: &str| {
        for opts in [&cold, &warm] {
            let e = compile_wasm_to_x64_so(&bad, opts).unwrap_err();
            assert!(e.to_string().contains(reason), "{e} (wanted {reason})");
        }
        let e = crate::cgen::build_c_blot_cdylib(
            &bad,
            &root.0.join("c"),
            "native",
            Some(1),
            crate::cgen::COpt::O1,
            Some(Duration::from_secs(30)),
            &root.0.join("bad.so"),
        )
        .unwrap_err();
        assert!(e.contains(reason), "{e} (wanted {reason})");
    };
    for mem in [1, 2] {
        let reason = if mem == 1 {
            "mutated"
        } else {
            "grow or initialize"
        };
        reject(
            admission_module(
                &roles,
                &memories,
                &[0x41, 0, 0x40, mem, 0x1a],
                Some(passive),
            ),
            reason,
        );
        reject(
            admission_module(
                &roles,
                &memories,
                &[0x41, 0, 0x41, 0, 0x41, 0, 0xfc, 8, 0, mem],
                Some(passive),
            ),
            reason,
        );
        reject(
            admission_module(
                &roles,
                &memories,
                &[],
                Some(&[1, 2, mem, 0x41, 0, 0x0b, 1, 42]),
            ),
            "initialize",
        );
    }
    let mut vector = vec![0x41, 0, 0xfd, 12];
    vector.extend([0; 16]);
    for op in [vec![0xfd, 11, 0x40, 1, 0], vec![0xfd, 0x58, 0x40, 1, 0, 0]] {
        let mut code = vector.clone();
        code.extend(op);
        reject(
            admission_module(&roles, &memories, &code, Some(passive)),
            "mutated",
        );
    }
    for op in [
        vec![0x41, 0, 0x41, 0, 0x36, 0x42, 1, 0],
        vec![0x41, 0, 0x41, 0, 0x41, 0, 0xfc, 11, 1],
        vec![0x41, 0, 0x41, 0, 0x41, 0, 0xfc, 10, 1, 2],
    ] {
        reject(
            admission_module(&roles, &memories, &op, Some(passive)),
            "mutated",
        );
    }
    for aliases in [
        [roles[0], roles[1], ("squid:host_ro_alias", 2, 2)],
        [roles[1], roles[0], ("squid:host_rw_alias", 2, 1)],
    ] {
        reject(
            admission_module(&aliases, &memories, &[], None),
            "conflicting",
        );
    }
    for spec in [&[0, 0][..], &[1, 1, 1], &[5, 0, 1], &[3, 0, 1]] {
        let mut mem = vec![2, 1, 1, 3];
        mem.extend(spec);
        reject(
            admission_module(&[("squid:host_rw", 2, 1)], &mem, &[], None),
            "memory",
        );
    }
    let store = X64CompileOptions {
        target: crate::x64::X64Target::StoreCdylib,
        ..cold
    };
    assert!(
        compile_wasm_to_x64_so(&ok, &store)
            .unwrap_err()
            .to_string()
            .contains("host_rw")
    );
    let a64_store = crate::aarch64::A64CompileOptions {
        target: crate::x64::X64Target::StoreCdylib,
        ..Default::default()
    };
    assert!(
        crate::aarch64::compile_wasm_to_aarch64_so(&ok, &Default::default()).is_ok(),
        "aarch64 BlotCdylib should compile valid squid:host_rw modules"
    );
    assert!(
        crate::aarch64::compile_wasm_to_aarch64_so(&ok, &a64_store)
            .unwrap_err()
            .to_string()
            .contains("host_rw")
    );
    let rust_out = root.0.join("rust_rw_blot");
    assert!(
        crate::codegen::generate_target(
            &bindings_module(),
            &rust_out,
            "rw",
            &root.0,
            "rw",
            false,
            crate::codegen::Target::BlotCdylib
        )
        .is_ok(),
        "Rust BlotCdylib backend should generate valid squid:host_rw modules"
    );
    let rust_goose = root.0.join("rust_rw_goose");
    assert!(
        crate::codegen::generate_target(
            &bindings_module(),
            &rust_goose,
            "rw",
            &root.0,
            "rw",
            false,
            crate::codegen::Target::GooseBin
        )
        .is_err(),
        "Rust non-Blot targets must reject squid:host_rw modules"
    );
}
