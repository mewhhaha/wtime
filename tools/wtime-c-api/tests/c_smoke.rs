//! Automated C99 integration test compiling a real C99 program with `cc` against
//! `tools/wtime-c-api/include/wtime.h` and executing:
//! 1. Core WebAssembly module instantiation, `wtime_instance_call_i32_i32_to_i32`, generic
//!    `wtime_instance_call` (`i32`/`i64`/`f32`/`f64`), linear memory read/write, fuel metering,
//!    and structured error reporting.
//! 2. Core WASI Preview 1 `_start` execution with captured stdout/stderr and exit code.
//! 3. Component Model WASI Preview 2 command execution with captured stdout and exit code.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use wtime_component_host::{
    COMPONENT_HEADER, CORE_WASM_HEADER, WASI_CLI_EXIT, WASI_CLI_RUN, WASI_CLI_STDOUT,
    WASI_IO_STREAMS,
};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "wtime_c_api_smoke_{label}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// -----------------------------------------------------------------------------
// Minimal Wasm & Component Model binary builders (zero external deps)
// -----------------------------------------------------------------------------

fn push_u32(out: &mut Vec<u8>, mut v: u32) {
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

fn push_i32(out: &mut Vec<u8>, mut v: i32) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && (byte & 0x40) == 0) || (v == -1 && (byte & 0x40) != 0);
        if done {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    push_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn push_sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_u32(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

fn encode_vec(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    push_u32(&mut out, items.len() as u32);
    for it in items {
        out.extend_from_slice(it);
    }
    out
}

/// Core Wasm module exporting:
/// - `memory` (1 page)
/// - `add(i32, i32) -> i32`
/// - `mix(i32, i64, f32, f64) -> f64` (`f64(a) + f64(b) + f64(c) + d`)
/// - `burn(i32) -> i32` (loop counting down `n` iterations to consume fuel)
fn build_core_math_wasm() -> Vec<u8> {
    let mut out = CORE_WASM_HEADER.to_vec();

    // Type section:
    // 0: (i32, i32) -> i32
    // 1: (i32, i64, f32, f64) -> f64
    // 2: (i32) -> i32
    let types = encode_vec(&[
        vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f],
        vec![0x60, 4, 0x7f, 0x7e, 0x7d, 0x7c, 1, 0x7c],
        vec![0x60, 1, 0x7f, 1, 0x7f],
    ]);
    push_sec(&mut out, 1, &types);
    push_sec(&mut out, 3, &encode_vec(&[vec![0], vec![1], vec![2]]));
    push_sec(&mut out, 5, &encode_vec(&[vec![0x00, 0x01]]));

    // Exports: memory, add, mix, burn
    let mut exps = Vec::new();
    for &(name, kind, idx) in &[
        ("memory", 0x02u8, 0u32),
        ("add", 0x00, 0),
        ("mix", 0x00, 1),
        ("burn", 0x00, 2),
    ] {
        let mut e = Vec::new();
        push_str(&mut e, name);
        e.push(kind);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_sec(&mut out, 7, &encode_vec(&exps));

    // add(a, b) = a + b
    let b_add = vec![0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b];

    // mix(a: i32, b: i64, c: f32, d: f64) -> f64
    // f64.convert_i32_s(a) + f64.convert_i64_s(b) + f64.promote_f32(c) + d
    let b_mix = vec![
        0x00, // 0 locals
        0x20, 0x00, 0xb7, // local.get 0; f64.convert_i32_s
        0x20, 0x01, 0xb9, // local.get 1; f64.convert_i64_s
        0xa0, // f64.add
        0x20, 0x02, 0xbb, // local.get 2; f64.promote_f32
        0xa0, // f64.add
        0x20, 0x03, // local.get 3
        0xa0, // f64.add
        0x0b, // end
    ];

    // burn(n: i32) -> i32: loop while local 0 > 0 { acc += 1; n -= 1; } return acc
    let b_burn = vec![
        0x01, 0x01, 0x7f, // 1 local (local 1: i32 = acc)
        0x02, 0x40, // block
        0x03, 0x40, // loop
        0x20, 0x00, 0x45, 0x0d, 0x01, // local.get 0; i32.eqz; br_if 1 (break)
        0x20, 0x01, 0x41, 0x01, 0x6a, 0x21, 0x01, // acc += 1
        0x20, 0x00, 0x41, 0x01, 0x6b, 0x21, 0x00, // n -= 1
        0x0c, 0x00, // br 0 (continue)
        0x0b, // end loop
        0x0b, // end block
        0x20, 0x01, // local.get acc
        0x0b, // end
    ];

    let mut code = Vec::new();
    push_u32(&mut code, 3);
    for body in [&b_add, &b_mix, &b_burn] {
        push_u32(&mut code, body.len() as u32);
        code.extend_from_slice(body);
    }
    push_sec(&mut out, 10, &code);
    out
}

/// Core WASI Preview 1 module writing `msg` to stdout (fd 1) and calling `proc_exit(exit_code)`.
fn build_wasi_p1_hello_wasm(msg: &str, exit_code: i32) -> Vec<u8> {
    let mut out = CORE_WASM_HEADER.to_vec();

    // Types:
    // 0: fd_write(i32, i32, i32, i32) -> i32
    // 1: proc_exit(i32) -> ()
    // 2: _start() -> ()
    let types = encode_vec(&[
        vec![0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f],
        vec![0x60, 1, 0x7f, 0],
        vec![0x60, 0, 0],
    ]);
    push_sec(&mut out, 1, &types);

    let mut imps = Vec::new();
    for &(name, ty) in &[("fd_write", 0u32), ("proc_exit", 1u32)] {
        let mut e = Vec::new();
        push_str(&mut e, "wasi_snapshot_preview1");
        push_str(&mut e, name);
        e.push(0x00);
        push_u32(&mut e, ty);
        imps.push(e);
    }
    push_sec(&mut out, 2, &encode_vec(&imps));
    push_sec(&mut out, 3, &encode_vec(&[vec![2]])); // func 2 = _start
    push_sec(&mut out, 5, &encode_vec(&[vec![0x00, 0x01]]));

    let mut exps = Vec::new();
    for &(name, kind, idx) in &[("memory", 0x02u8, 0u32), ("_start", 0x00, 2)] {
        let mut e = Vec::new();
        push_str(&mut e, name);
        e.push(kind);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_sec(&mut out, 7, &encode_vec(&exps));

    // _start():
    //   mem[0..4] = 64 (iov_base), mem[4..8] = msg.len() (iov_len)
    //   drop(fd_write(1, 0, 1, 16))
    //   proc_exit(exit_code)
    let mut body = vec![0x00];
    // i32.store 0 <- 64
    body.extend_from_slice(&[0x41, 0x00, 0x41]);
    push_i32(&mut body, 64);
    body.extend_from_slice(&[0x36, 0x02, 0x00]);
    // i32.store 4 <- msg.len()
    body.extend_from_slice(&[0x41, 0x04, 0x41]);
    push_i32(&mut body, msg.len() as i32);
    body.extend_from_slice(&[0x36, 0x02, 0x00]);
    // fd_write(1, 0, 1, 16)
    body.extend_from_slice(&[
        0x41, 0x01, 0x41, 0x00, 0x41, 0x01, 0x41, 0x10, 0x10, 0x00, 0x1a,
    ]);
    // proc_exit(exit_code)
    body.push(0x41);
    push_i32(&mut body, exit_code);
    body.extend_from_slice(&[0x10, 0x01, 0x0b]);

    let mut code = Vec::new();
    push_u32(&mut code, 1);
    push_u32(&mut code, body.len() as u32);
    code.extend_from_slice(&body);
    push_sec(&mut out, 10, &code);

    // Data segment at offset 64: message bytes
    let mut data = Vec::new();
    push_u32(&mut data, 1);
    data.push(0x00);
    data.push(0x41);
    push_i32(&mut data, 64);
    data.push(0x0b);
    push_u32(&mut data, msg.len() as u32);
    data.extend_from_slice(msg.as_bytes());
    push_sec(&mut out, 11, &data);

    out
}

/// Minimal WebAssembly Component Model WASI Preview 2 command binary writing `msg` to stdout
/// and returning `Ok(())` from `wasi:cli/run@0.2.0#run`.
fn build_wasi_p2_hello_component(msg: &str) -> Vec<u8> {
    // Core module 0: memory (2 pages) + data at 64 + bump cabi_realloc at 4096.
    let mut m_mem = CORE_WASM_HEADER.to_vec();
    push_sec(
        &mut m_mem,
        1,
        &encode_vec(&[vec![0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f]]),
    );
    push_sec(&mut m_mem, 3, &encode_vec(&[vec![0]]));
    push_sec(&mut m_mem, 5, &encode_vec(&[vec![0x00, 0x02]]));
    // global 0: mut i32 = 4096
    let mut g0 = vec![0x7f, 0x01, 0x41];
    push_i32(&mut g0, 4096);
    g0.push(0x0b);
    push_sec(&mut m_mem, 6, &encode_vec(&[g0]));
    let mut m0_exps = Vec::new();
    for &(name, kind, idx) in &[("memory", 0x02u8, 0u32), ("cabi_realloc", 0x00, 0)] {
        let mut e = Vec::new();
        push_str(&mut e, name);
        e.push(kind);
        push_u32(&mut e, idx);
        m0_exps.push(e);
    }
    push_sec(&mut m_mem, 7, &encode_vec(&m0_exps));
    // bump realloc(old_ptr, old_size, align, new_size) -> ptr
    let mut b_realloc = vec![
        0x01, 0x01, 0x7f, // 1 local (local 4: i32)
        0x23, 0x00, // global.get 0
        0x20, 0x02, 0x41, 0x01, 0x6b, 0x6a, // + (align - 1)
        0x20, 0x02, 0x41, 0x01, 0x6b, 0x41, 0x7f, 0x73, 0x71, // & !(align - 1)
        0x22, 0x04, // local.tee 4
        0x20, 0x03, 0x6a, // + new_size
        0x24, 0x00, // global.set 0
        0x20, 0x04, // local.get 4
        0x0b,
    ];
    let mut m0_code = Vec::new();
    push_u32(&mut m0_code, 1);
    push_u32(&mut m0_code, b_realloc.len() as u32);
    m0_code.append(&mut b_realloc);
    push_sec(&mut m_mem, 10, &m0_code);
    let mut m0_data = Vec::new();
    push_u32(&mut m0_data, 1);
    m0_data.push(0x00);
    m0_data.push(0x41);
    push_i32(&mut m0_data, 64);
    m0_data.push(0x0b);
    push_u32(&mut m0_data, msg.len() as u32);
    m0_data.extend_from_slice(msg.as_bytes());
    push_sec(&mut m_mem, 11, &m0_data);

    // Core module 1: imports get_stdout, write, drop_out, exit; exports run() -> i32.
    let mut m_app = CORE_WASM_HEADER.to_vec();
    let app_types = encode_vec(&[
        vec![0x60, 0, 1, 0x7f],                   // 0: () -> i32
        vec![0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 0], // 1: (i32, i32, i32, i32) -> ()
        vec![0x60, 1, 0x7f, 0],                   // 2: (i32) -> ()
    ]);
    push_sec(&mut m_app, 1, &app_types);
    let mut app_imps = Vec::new();
    for &(name, ty) in &[
        ("get_stdout", 0u32),
        ("write", 1),
        ("drop_out", 2),
        ("exit", 2),
    ] {
        let mut e = Vec::new();
        push_str(&mut e, "wasi");
        push_str(&mut e, name);
        e.push(0x00);
        push_u32(&mut e, ty);
        app_imps.push(e);
    }
    push_sec(&mut m_app, 2, &encode_vec(&app_imps));
    push_sec(&mut m_app, 3, &encode_vec(&[vec![0]])); // func 4 = run
    let mut e_run = Vec::new();
    push_str(&mut e_run, "run");
    e_run.extend_from_slice(&[0x00, 0x04]);
    push_sec(&mut m_app, 7, &encode_vec(&[e_run]));

    let mut b_run = vec![
        0x01, 0x01, 0x7f, // local 0 = out_handle
        0x10, 0x00, 0x22, 0x00, // local.tee 0 (get_stdout())
    ];
    b_run.push(0x41);
    push_i32(&mut b_run, 64);
    b_run.push(0x41);
    push_i32(&mut b_run, msg.len() as i32);
    b_run.push(0x41);
    push_i32(&mut b_run, 2048);
    b_run.extend_from_slice(&[
        0x10, 0x01, // write(h, 64, len, 2048)
        0x20, 0x00, 0x10, 0x02, // drop_out(h)
        0x41, 0x00, 0x0b, // return Ok(())
    ]);
    let mut app_code = Vec::new();
    push_u32(&mut app_code, 1);
    push_u32(&mut app_code, b_run.len() as u32);
    app_code.extend_from_slice(&b_run);
    push_sec(&mut m_app, 10, &app_code);

    // Assemble Component Model binary
    let mut comp = COMPONENT_HEADER.to_vec();

    // Types:
    // 0: empty instance type
    // 1: stdout instance type with `export "output-stream" (type (sub resource))`
    // 2: result<_, _>
    // 3: func() -> result
    let ty_empty = vec![0x42, 0x00];
    let mut exp_out_res = vec![0x04, 0x00];
    push_str(&mut exp_out_res, "output-stream");
    exp_out_res.extend_from_slice(&[0x03, 0x01]);
    let mut ty_stdout = vec![0x42];
    ty_stdout.extend_from_slice(&encode_vec(&[exp_out_res]));
    let ty_res_unit = vec![0x6a, 0x00, 0x00];
    let ty_run = vec![0x40, 0x00, 0x00, 0x02]; // () -> type 2 (result)
    push_sec(
        &mut comp,
        7,
        &encode_vec(&[ty_empty, ty_stdout, ty_res_unit, ty_run]),
    );

    // Imports:
    // inst 0: wasi:cli/stdout@0.2.0 (type 1)
    // inst 1: wasi:io/streams@0.2.0 (type 0)
    // inst 2: wasi:cli/exit@0.2.0 (type 0)
    let mut comp_imps = Vec::new();
    for &(name, ty) in &[
        (WASI_CLI_STDOUT, 1u32),
        (WASI_IO_STREAMS, 0),
        (WASI_CLI_EXIT, 0),
    ] {
        let mut e = vec![0x00];
        push_str(&mut e, name);
        e.push(0x05);
        push_u32(&mut e, ty);
        comp_imps.push(e);
    }
    push_sec(&mut comp, 10, &encode_vec(&comp_imps));

    // Aliases from imported instances:
    // type 4 = inst 0 "output-stream"
    // comp func 0 = inst 0 "get-stdout"
    // comp func 1 = inst 1 "[method]output-stream.blocking-write-and-flush"
    // comp func 2 = inst 2 "exit"
    let mut aliases1 = Vec::new();
    let mut a_res = vec![0x03, 0x00, 0x00]; // Sort::Type, InstanceExport, inst 0
    push_str(&mut a_res, "output-stream");
    aliases1.push(a_res);
    for &(inst_idx, name) in &[
        (0u32, "get-stdout"),
        (1, "[method]output-stream.blocking-write-and-flush"),
        (2, "exit"),
    ] {
        let mut a = vec![0x01, 0x00];
        push_u32(&mut a, inst_idx);
        push_str(&mut a, name);
        aliases1.push(a);
    }
    push_sec(&mut comp, 6, &encode_vec(&aliases1));

    // Core modules: 0 = m_mem, 1 = m_app
    push_sec(&mut comp, 1, &m_mem);
    push_sec(&mut comp, 1, &m_app);

    // Core instance 0 = instantiate module 0 ()
    push_sec(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));

    // Core aliases from core instance 0:
    // core mem 0 = "memory", core func 0 = "cabi_realloc"
    let mut a_mem = vec![0x00, 0x02, 0x01, 0x00];
    push_str(&mut a_mem, "memory");
    let mut a_realloc = vec![0x00, 0x00, 0x01, 0x00];
    push_str(&mut a_realloc, "cabi_realloc");
    push_sec(&mut comp, 6, &encode_vec(&[a_mem, a_realloc]));

    // Canons:
    // core func 1: lower comp func 0 (get-stdout)
    // core func 2: lower comp func 1 (write, utf8, mem 0, realloc 0)
    // core func 3: resource.drop type 4
    // core func 4: lower comp func 2 (exit)
    push_sec(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x01, 0x00, 0x00, 0x00],
            vec![0x01, 0x00, 0x01, 0x03, 0x00, 0x03, 0x00, 0x04, 0x00],
            vec![0x03, 0x04],
            vec![0x01, 0x00, 0x02, 0x00],
        ]),
    );

    // Core instance 1 = wasi bag, Core instance 2 = instantiate module 1 (wasi => ci 1)
    let mut bag_items = Vec::new();
    for &(name, idx) in &[
        ("get_stdout", 1u32),
        ("write", 2),
        ("drop_out", 3),
        ("exit", 4),
    ] {
        let mut it = Vec::new();
        push_str(&mut it, name);
        it.push(0x00);
        push_u32(&mut it, idx);
        bag_items.push(it);
    }
    let mut ci1 = vec![0x01];
    ci1.extend_from_slice(&encode_vec(&bag_items));
    let mut ci2 = vec![0x00, 0x01, 0x01];
    push_str(&mut ci2, "wasi");
    ci2.extend_from_slice(&[0x12, 0x01]);
    push_sec(&mut comp, 2, &encode_vec(&[ci1, ci2]));

    // Core alias core func 5 = ci 2 "run"
    let mut a_run = vec![0x00, 0x00, 0x01, 0x02];
    push_str(&mut a_run, "run");
    push_sec(&mut comp, 6, &encode_vec(&[a_run]));

    // Lift core func 5 as type 3 -> comp func 3
    push_sec(
        &mut comp,
        8,
        &encode_vec(&[vec![0x00, 0x00, 0x05, 0x00, 0x03]]),
    );

    // Component instance 3 = { run: comp func 3 }
    let mut exp_item = vec![0x00];
    push_str(&mut exp_item, "run");
    exp_item.extend_from_slice(&[0x01, 0x03]);
    let mut inst3 = vec![0x01];
    inst3.extend_from_slice(&encode_vec(&[exp_item]));
    push_sec(&mut comp, 5, &encode_vec(&[inst3]));

    // Component export `wasi:cli/run@0.2.0` => inst 3
    let mut ce = vec![0x00];
    push_str(&mut ce, WASI_CLI_RUN);
    ce.extend_from_slice(&[0x05, 0x03, 0x00]);
    push_sec(&mut comp, 11, &encode_vec(&[ce]));

    comp
}

// -----------------------------------------------------------------------------
// C Compiler & Library Location Helpers
// -----------------------------------------------------------------------------

fn is_msvc_cl(cc: &str) -> bool {
    Path::new(cc)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("cl"))
}

fn find_c_compiler() -> Option<String> {
    if let Ok(cc) = std::env::var("CC")
        && !cc.trim().is_empty()
    {
        return Some(cc);
    }
    #[cfg(all(windows, target_env = "msvc"))]
    {
        if let Ok(out) = Command::new("clang").arg("-dumpmachine").output()
            && out.status.success()
            && String::from_utf8_lossy(&out.stdout)
                .to_ascii_lowercase()
                .contains("msvc")
        {
            return Some("clang".to_owned());
        }
        if Command::new("cl")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return Some("cl".to_owned());
        }
        None
    }
    #[cfg(not(all(windows, target_env = "msvc")))]
    {
        for candidate in ["cc", "clang", "gcc"] {
            if Command::new(candidate)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
            {
                return Some(candidate.to_owned());
            }
        }
        None
    }
}

fn require_c_api_tests() -> bool {
    std::env::var("WTIME_REQUIRE_C_API_TESTS")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

fn locate_or_build_cdylib(temp_dir: &Path) -> PathBuf {
    let lib_name = if cfg!(target_os = "macos") {
        "libwtime_c_api.dylib"
    } else if cfg!(windows) {
        "wtime_c_api.dll.lib"
    } else {
        "libwtime_c_api.so"
    };

    if let Ok(exe) = std::env::current_exe()
        && let Some(deps_dir) = exe.parent()
    {
        let in_deps = deps_dir.join(lib_name);
        let in_profile = deps_dir.parent().map(|p| p.join(lib_name));
        let candidate = match (in_deps.is_file(), in_profile.filter(|p| p.is_file())) {
            (true, Some(direct)) => {
                let deps_mtime = fs::metadata(&in_deps).and_then(|m| m.modified()).ok();
                let direct_mtime = fs::metadata(&direct).and_then(|m| m.modified()).ok();
                if direct_mtime > deps_mtime {
                    Some(direct)
                } else {
                    Some(in_deps)
                }
            }
            (true, None) => Some(in_deps),
            (false, Some(direct)) => Some(direct),
            (false, None) => None,
        };
        if let Some(found) = candidate {
            let src_mtime = fs::metadata(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lib.rs"))
                .and_then(|m| m.modified())
                .ok();
            let lib_mtime = fs::metadata(&found).and_then(|m| m.modified()).ok();
            if src_mtime.is_none() || lib_mtime >= src_mtime {
                return found;
            }
        }
    }

    // Build cdylib into an isolated target directory to avoid cargo lock contention.
    let isolated_target = temp_dir.join("cargo_target");
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let status = Command::new("cargo")
        .env("CARGO_BUILD_JOBS", "1")
        .env("CARGO_INCREMENTAL", "0")
        .arg("build")
        .arg("--locked")
        .arg("--lib")
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&isolated_target)
        .status()
        .expect("spawn cargo build --lib for wtime-c-api");
    assert!(status.success(), "cargo build --lib failed for wtime-c-api");
    let built = isolated_target.join("debug").join(lib_name);
    assert!(
        built.is_file(),
        "expected built library at {}",
        built.display()
    );
    built
}

// -----------------------------------------------------------------------------
// Real C99 Smoke Test Program
// -----------------------------------------------------------------------------

const C_SMOKE_PROGRAM: &str = r#"
#include <assert.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "wtime.h"

static uint8_t *read_file_all(const char *path, size_t *out_len) {
    FILE *f = fopen(path, "rb");
    assert(f != NULL);
    assert(fseek(f, 0, SEEK_END) == 0);
    long sz = ftell(f);
    assert(sz > 0);
    rewind(f);
    uint8_t *buf = (uint8_t *)malloc((size_t)sz);
    assert(buf != NULL);
    assert(fread(buf, 1, (size_t)sz, f) == (size_t)sz);
    fclose(f);
    *out_len = (size_t)sz;
    return buf;
}

int main(int argc, char **argv) {
    assert(argc == 4);
    const char *core_path = argv[1];
    const char *p1_path = argv[2];
    const char *p2_path = argv[3];

    /* 0. Version & NULL safety checks */
    const char *ver = wtime_version();
    assert(ver != NULL && strlen(ver) > 0);
    assert(strcmp(wtime_error_message(NULL), "") == 0);
    wtime_error_delete(NULL);

    /* 1. Core module instantiation + calls + memory R/W + fuel metering + errors */
    wtime_config_t *cfg = wtime_config_new();
    assert(cfg != NULL);
    wtime_config_consume_fuel(cfg, true);
    wtime_config_epoch_interruption(cfg, true);

    wtime_error_t *err = NULL;
    wtime_engine_t *engine = wtime_engine_new(cfg, &err);
    assert(err == NULL && engine != NULL);
    wtime_engine_increment_epoch(engine);

    size_t core_len = 0;
    uint8_t *core_bytes = read_file_all(core_path, &core_len);
    wtime_module_t *mod = wtime_module_new(engine, core_bytes, core_len, &err);
    assert(err == NULL && mod != NULL);
    free(core_bytes);

    wtime_store_t *store = wtime_store_new(engine, &err);
    assert(err == NULL && store != NULL);
    err = wtime_store_set_fuel(store, 10000);
    assert(err == NULL);

    uint64_t fuel_before = 0;
    err = wtime_store_get_fuel(store, &fuel_before);
    assert(err == NULL && fuel_before == 10000);

    wtime_instance_t *inst = wtime_instance_new(store, mod, &err);
    assert(err == NULL && inst != NULL);

    /* Typed convenience call: add(19, 23) == 42 */
    int32_t sum = 0;
    err = wtime_instance_call_i32_i32_to_i32(store, inst, "add", 19, 23, &sum);
    assert(err == NULL && sum == 42);

    /* Generic multi-type call: mix(3, 40, 0.5f, 0.25) == 43.75 */
    wtime_val_t params[4];
    params[0].kind = WTIME_I32;
    params[0].of.i32 = 3;
    params[1].kind = WTIME_I64;
    params[1].of.i64 = 40;
    params[2].kind = WTIME_F32;
    params[2].of.f32 = 0.5f;
    params[3].kind = WTIME_F64;
    params[3].of.f64 = 0.25;

    wtime_val_t results[1];
    err = wtime_instance_call(store, inst, "mix", params, 4, results, 1);
    assert(err == NULL);
    assert(results[0].kind == WTIME_F64);
    assert(fabs(results[0].of.f64 - 43.75) < 1e-9);

    /* Memory write + read roundtrip into uninitialized C stack buffer */
    const uint8_t payload[6] = { 'w', 't', 'i', 'm', 'e', '!' };
    uint8_t readback[6];
    err = wtime_instance_memory_write(store, inst, "memory", 128, payload, sizeof(payload));
    assert(err == NULL);
    err = wtime_instance_memory_read(store, inst, NULL, 128, readback, sizeof(readback));
    assert(err == NULL);
    assert(memcmp(payload, readback, sizeof(payload)) == 0);

    /* Fuel consumption check */
    wtime_val_t burn_param[1];
    wtime_val_t burn_res[1];
    burn_param[0].kind = WTIME_I32;
    burn_param[0].of.i32 = 25;
    err = wtime_instance_call(store, inst, "burn", burn_param, 1, burn_res, 1);
    assert(err == NULL && burn_res[0].kind == WTIME_I32 && burn_res[0].of.i32 == 25);

    uint64_t fuel_after = 0;
    err = wtime_store_get_fuel(store, &fuel_after);
    assert(err == NULL && fuel_after < fuel_before);

    /* Exhaust fuel and verify clean trap error message */
    err = wtime_store_set_fuel(store, 5);
    assert(err == NULL);
    burn_param[0].of.i32 = 100000;
    err = wtime_instance_call(store, inst, "burn", burn_param, 1, burn_res, 1);
    assert(err != NULL);
    assert(strlen(wtime_error_message(err)) > 0);
    wtime_error_delete(err);
    err = NULL;

    /* Missing export produces clean error */
    err = wtime_instance_call(store, inst, "no_such_export", NULL, 0, NULL, 0);
    assert(err != NULL);
    assert(strstr(wtime_error_message(err), "no_such_export") != NULL);
    wtime_error_delete(err);
    err = NULL;

    wtime_instance_delete(inst);
    wtime_store_delete(store);
    wtime_module_delete(mod);
    wtime_engine_delete(engine);
    wtime_config_delete(cfg);

    /* 2. WASI Preview 1 execution with captured stdout + exit code */
    wtime_engine_t *wasi_engine = wtime_engine_new(NULL, &err);
    assert(err == NULL && wasi_engine != NULL);

    size_t p1_len = 0;
    uint8_t *p1_bytes = read_file_all(p1_path, &p1_len);
    wtime_module_t *p1_mod = wtime_module_new(wasi_engine, p1_bytes, p1_len, &err);
    assert(err == NULL && p1_mod != NULL);
    free(p1_bytes);

    wtime_wasi_config_t *wasi_cfg = wtime_wasi_config_new();
    assert(wasi_cfg != NULL);
    const char *args[2] = { "c_smoke.wasm", "--ok" };
    err = wtime_wasi_config_set_args(wasi_cfg, args, 2);
    assert(err == NULL);
    const char *env_k[1] = { "WTIME_C_API" };
    const char *env_v[1] = { "1" };
    err = wtime_wasi_config_set_env(wasi_cfg, env_k, env_v, 1);
    assert(err == NULL);
    wtime_wasi_config_capture_stdout(wasi_cfg, true);
    wtime_wasi_config_capture_stderr(wasi_cfg, true);

    wtime_wasi_result_t p1_res;
    err = wtime_run_wasi_p1(wasi_engine, p1_mod, wasi_cfg, &p1_res);
    assert(err == NULL);
    assert(p1_res.exit_code == 7);
    assert(p1_res.stdout_bytes.len == strlen("hello-from-wasi-p1\n"));
    assert(memcmp(p1_res.stdout_bytes.data, "hello-from-wasi-p1\n", p1_res.stdout_bytes.len) == 0);
    wtime_wasi_result_delete(&p1_res);
    wtime_module_delete(p1_mod);

    /* 3. Component Model WASI Preview 2 command execution with captured stdout */
    size_t p2_len = 0;
    uint8_t *p2_bytes = read_file_all(p2_path, &p2_len);
    wtime_component_t *comp = wtime_component_new(wasi_engine, p2_bytes, p2_len, &err);
    assert(err == NULL && comp != NULL);
    free(p2_bytes);

    wtime_wasi_result_t p2_res;
    err = wtime_run_wasi_p2_command(wasi_engine, comp, wasi_cfg, &p2_res);
    assert(err == NULL);
    assert(p2_res.exit_code == 0);
    assert(p2_res.stdout_bytes.len == strlen("hello-from-wasi-p2\n"));
    assert(memcmp(p2_res.stdout_bytes.data, "hello-from-wasi-p2\n", p2_res.stdout_bytes.len) == 0);
    wtime_wasi_result_delete(&p2_res);

    wtime_component_delete(comp);
    wtime_wasi_config_delete(wasi_cfg);
    wtime_engine_delete(wasi_engine);

    /* 4. Fuel-metered WASI Preview 1 and Preview 2 execution via wtime_wasi_config_set_fuel */
    wtime_config_t *metered_cfg = wtime_config_new();
    assert(metered_cfg != NULL);
    wtime_config_consume_fuel(metered_cfg, true);
    wtime_engine_t *metered_engine = wtime_engine_new(metered_cfg, &err);
    assert(err == NULL && metered_engine != NULL);

    p1_bytes = read_file_all(p1_path, &p1_len);
    wtime_module_t *metered_p1 = wtime_module_new(metered_engine, p1_bytes, p1_len, &err);
    assert(err == NULL && metered_p1 != NULL);
    free(p1_bytes);

    p2_bytes = read_file_all(p2_path, &p2_len);
    wtime_component_t *metered_p2 = wtime_component_new(metered_engine, p2_bytes, p2_len, &err);
    assert(err == NULL && metered_p2 != NULL);
    free(p2_bytes);

    wtime_wasi_config_t *fuel_wasi = wtime_wasi_config_new();
    assert(fuel_wasi != NULL);
    wtime_wasi_config_set_fuel(fuel_wasi, 100000);

    wtime_wasi_result_t mp1_res;
    err = wtime_run_wasi_p1(metered_engine, metered_p1, fuel_wasi, &mp1_res);
    assert(err == NULL);
    assert(mp1_res.exit_code == 7);
    assert(mp1_res.stdout_bytes.len == strlen("hello-from-wasi-p1\n"));
    wtime_wasi_result_delete(&mp1_res);

    wtime_wasi_result_t mp2_res;
    err = wtime_run_wasi_p2_command(metered_engine, metered_p2, fuel_wasi, &mp2_res);
    assert(err == NULL);
    assert(mp2_res.exit_code == 0);
    assert(mp2_res.stdout_bytes.len == strlen("hello-from-wasi-p2\n"));
    wtime_wasi_result_delete(&mp2_res);

    /* Exhausting fuel budget traps cleanly for both WASI P1 and P2 commands */
    wtime_wasi_config_set_fuel(fuel_wasi, 1);
    err = wtime_run_wasi_p1(metered_engine, metered_p1, fuel_wasi, &mp1_res);
    assert(err != NULL && strlen(wtime_error_message(err)) > 0);
    wtime_error_delete(err);
    wtime_wasi_result_delete(&mp1_res);

    err = wtime_run_wasi_p2_command(metered_engine, metered_p2, fuel_wasi, &mp2_res);
    assert(err != NULL && strlen(wtime_error_message(err)) > 0);
    wtime_error_delete(err);
    wtime_wasi_result_delete(&mp2_res);

    wtime_wasi_config_delete(fuel_wasi);
    wtime_component_delete(metered_p2);
    wtime_module_delete(metered_p1);
    wtime_engine_delete(metered_engine);
    wtime_config_delete(metered_cfg);

    printf("C_API_SMOKE_OK:%s\n", ver);
    return 0;
}
"#;

#[test]
fn c99_smoke_program_compiles_links_and_executes_core_wasip1_and_wasip2() {
    let Some(cc) = find_c_compiler() else {
        if require_c_api_tests() {
            panic!("WTIME_REQUIRE_C_API_TESTS=1 is set, but no C compiler (cc/clang/gcc) found");
        }
        eprintln!("skipping C99 smoke test: no C compiler available");
        return;
    };

    let tmp = TempDir::new("c99");
    let lib_path = locate_or_build_cdylib(tmp.path());
    let lib_dir = lib_path.parent().expect("lib parent dir");
    let include_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("include");

    let core_wasm = tmp.path().join("core_math.wasm");
    let p1_wasm = tmp.path().join("wasi_p1_hello.wasm");
    let p2_wasm = tmp.path().join("wasi_p2_hello.wasm");
    fs::write(&core_wasm, build_core_math_wasm()).expect("write core_math.wasm");
    fs::write(
        &p1_wasm,
        build_wasi_p1_hello_wasm("hello-from-wasi-p1\n", 7),
    )
    .expect("write wasi_p1_hello.wasm");
    fs::write(
        &p2_wasm,
        build_wasi_p2_hello_component("hello-from-wasi-p2\n"),
    )
    .expect("write wasi_p2_hello.wasm");

    let c_src = tmp.path().join("smoke.c");
    let c_bin = tmp
        .path()
        .join(if cfg!(windows) { "smoke.exe" } else { "smoke" });
    fs::write(&c_src, C_SMOKE_PROGRAM).expect("write smoke.c");

    let mut compile = Command::new(&cc);
    compile.current_dir(tmp.path());
    if is_msvc_cl(&cc) {
        compile
            .arg("/nologo")
            .arg("/TC")
            .arg("/W3")
            .arg("/D_CRT_SECURE_NO_WARNINGS")
            .arg("/I")
            .arg(&include_dir)
            .arg(&c_src)
            .arg(format!("/Fe:{}", c_bin.display()))
            .arg("/link")
            .arg(&lib_path);
    } else {
        compile
            .arg("-std=c99")
            .arg("-Wall")
            .arg("-Wextra")
            .arg("-Werror");
        #[cfg(windows)]
        compile.arg("-D_CRT_SECURE_NO_WARNINGS");
        compile.arg("-I").arg(&include_dir).arg(&c_src);
        #[cfg(windows)]
        {
            compile.arg(&lib_path);
        }
        #[cfg(unix)]
        {
            compile
                .arg("-L")
                .arg(lib_dir)
                .arg("-lwtime_c_api")
                .arg(format!("-Wl,-rpath,{}", lib_dir.display()))
                .arg("-lm");
        }
        compile.arg("-o").arg(&c_bin);
    }

    let out = compile.output().expect("invoke C compiler");
    assert!(
        out.status.success(),
        "C99 smoke compilation failed ({cc}):\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    #[cfg(windows)]
    {
        let dll_src = lib_dir.join("wtime_c_api.dll");
        if dll_src.is_file() {
            fs::copy(&dll_src, tmp.path().join("wtime_c_api.dll"))
                .expect("copy wtime_c_api.dll next to smoke.exe");
        }
    }

    let mut run = Command::new(&c_bin);
    run.arg(&core_wasm).arg(&p1_wasm).arg(&p2_wasm);
    #[cfg(target_os = "linux")]
    run.env("LD_LIBRARY_PATH", lib_dir);
    #[cfg(target_os = "macos")]
    run.env("DYLD_LIBRARY_PATH", lib_dir);
    #[cfg(windows)]
    {
        let existing = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![lib_dir.to_path_buf()];
        paths.extend(std::env::split_paths(&existing));
        if let Ok(joined) = std::env::join_paths(paths) {
            run.env("PATH", joined);
        }
    }

    let run_out = run.output().expect("execute C99 smoke binary");
    let stdout = String::from_utf8_lossy(&run_out.stdout);
    let stderr = String::from_utf8_lossy(&run_out.stderr);
    assert!(
        run_out.status.success(),
        "C99 smoke binary failed (status={}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        run_out.status
    );
    assert!(
        stdout.contains(concat!("C_API_SMOKE_OK:", env!("CARGO_PKG_VERSION"))),
        "unexpected C99 smoke stdout: {stdout}"
    );
}
