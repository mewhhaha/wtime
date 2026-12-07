//! Automated C99 integration test compiling a real C99 program with `cc` against
//! `tools/wtime-c-api/include/wtime.h` and executing:
//! 1. Core WebAssembly module instantiation, `wtime_instance_call_i32_i32_to_i32`, generic
//!    `wtime_instance_call` (`i32`/`i64`/`f32`/`f64`), linear memory read/write, fuel metering,
//!    and structured error reporting.
//! 2. Core WASI Preview 1 `_start` execution with captured stdout/stderr and exit code.
//! 3. Component Model WASI Preview 2 command execution with captured stdout and exit code.

use std::ffi::{CStr, CString};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use wtime_component_host::{
    COMPONENT_HEADER, CORE_WASM_HEADER, WASI_CLI_EXIT, WASI_CLI_RUN, WASI_CLI_STDOUT,
    WASI_HTTP_INCOMING_HANDLER, WASI_HTTP_TYPES, WASI_IO_STREAMS, WASI_P3_CLI_RUN,
    WASI_P3_CLI_STDOUT,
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

/// Core Wasm module importing `("host", "mul_add"): (i32, i32) -> i32` and
/// `("host", "fail_fn"): () -> ()` and exporting `run_mul(i32, i32) -> i32` and `run_fail() -> ()`.
fn build_core_host_import_wasm() -> Vec<u8> {
    let mut out = CORE_WASM_HEADER.to_vec();
    let types = encode_vec(&[
        vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f], // 0: (i32, i32) -> i32
        vec![0x60, 0, 0],                   // 1: () -> ()
    ]);
    push_sec(&mut out, 1, &types);

    let mut imps = Vec::new();
    for &(name, ty) in &[("mul_add", 0u32), ("fail_fn", 1u32)] {
        let mut e = Vec::new();
        push_str(&mut e, "host");
        push_str(&mut e, name);
        e.push(0x00);
        push_u32(&mut e, ty);
        imps.push(e);
    }
    push_sec(&mut out, 2, &encode_vec(&imps));
    // func 2 = run_mul (type 0), func 3 = run_fail (type 1)
    push_sec(&mut out, 3, &encode_vec(&[vec![0], vec![1]]));

    let mut exps = Vec::new();
    for &(name, idx) in &[("run_mul", 2u32), ("run_fail", 3u32)] {
        let mut e = Vec::new();
        push_str(&mut e, name);
        e.push(0x00);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_sec(&mut out, 7, &encode_vec(&exps));

    // run_mul(a, b) => call host.mul_add(a, b)
    let b_mul = vec![0x00, 0x20, 0x00, 0x20, 0x01, 0x10, 0x00, 0x0b];
    // run_fail() => call host.fail_fn()
    let b_fail = vec![0x00, 0x10, 0x01, 0x0b];

    let mut code = Vec::new();
    push_u32(&mut code, 2);
    for body in [&b_mul, &b_fail] {
        push_u32(&mut code, body.len() as u32);
        code.extend_from_slice(body);
    }
    push_sec(&mut out, 10, &code);
    out
}

/// Minimal WASI Preview 2 `wasi:http/incoming-handler@0.2.0` component returning HTTP 200 OK
/// with `body_text`.
fn build_wasi_p2_http_hello_component(body_text: &str) -> Vec<u8> {
    // Core module 0: memory (2 pages) + bump cabi_realloc at 4096 + body_text at offset 64.
    let mut m_mem = CORE_WASM_HEADER.to_vec();
    push_sec(
        &mut m_mem,
        1,
        &encode_vec(&[vec![0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f]]),
    );
    push_sec(&mut m_mem, 3, &encode_vec(&[vec![0]]));
    push_sec(&mut m_mem, 5, &encode_vec(&[vec![0x00, 0x02]]));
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
    let b_realloc = vec![
        0x01, 0x01, 0x7f, // local 4: i32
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
    m0_code.extend_from_slice(&b_realloc);
    push_sec(&mut m_mem, 10, &m0_code);
    let mut m0_data = Vec::new();
    push_u32(&mut m0_data, 1);
    m0_data.push(0x00);
    m0_data.push(0x41);
    push_i32(&mut m0_data, 64);
    m0_data.push(0x0b);
    push_u32(&mut m0_data, body_text.len() as u32);
    m0_data.extend_from_slice(body_text.as_bytes());
    push_sec(&mut m_mem, 11, &m0_data);

    // Core module 1: imports memory + 7 WASI HTTP/streams functions, exports handle(req, outparam).
    let mut m_app = CORE_WASM_HEADER.to_vec();
    let app_types = encode_vec(&[
        vec![0x60, 0, 1, 0x7f],                   // 0: () -> i32
        vec![0x60, 1, 0x7f, 1, 0x7f],             // 1: (i32) -> i32
        vec![0x60, 2, 0x7f, 0x7f, 0],             // 2: (i32, i32) -> ()
        vec![0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 0], // 3: (4xi32) -> ()
        vec![
            0x60, 9, 0x7f, 0x7f, 0x7f, 0x7f, 0x7e, 0x7f, 0x7f, 0x7f, 0x7f, 0,
        ], // 4: outparam.set
    ]);
    push_sec(&mut m_app, 1, &app_types);

    let mut app_imps = Vec::new();
    let mut mem_imp = Vec::new();
    push_str(&mut mem_imp, "env");
    push_str(&mut mem_imp, "memory");
    mem_imp.extend_from_slice(&[0x02, 0x00, 0x02]);
    app_imps.push(mem_imp);
    for &(name, ty) in &[
        ("fields_new", 0u32),
        ("resp_new", 1),
        ("resp_body", 2),
        ("body_write", 2),
        ("stream_write", 3),
        ("body_finish", 3),
        ("outparam_set", 4),
    ] {
        let mut e = Vec::new();
        push_str(&mut e, "wasi");
        push_str(&mut e, name);
        e.push(0x00);
        push_u32(&mut e, ty);
        app_imps.push(e);
    }
    push_sec(&mut m_app, 2, &encode_vec(&app_imps));
    push_sec(&mut m_app, 3, &encode_vec(&[vec![2]])); // func 7 = handle(req, outparam)
    let mut e_handle = Vec::new();
    push_str(&mut e_handle, "handle");
    e_handle.extend_from_slice(&[0x00, 0x07]);
    push_sec(&mut m_app, 7, &encode_vec(&[e_handle]));

    // handle(local 0 = req, local 1 = outparam), locals 2=resp_h, 3=body_h, 4=stream_h
    let mut b = vec![0x01, 0x03, 0x7f];
    // resp_h = resp_new(fields_new())
    b.extend_from_slice(&[0x10, 0x00, 0x10, 0x01, 0x22, 0x02]);
    // resp_body(resp_h, 1024); body_h = i32.load[1024 + 4]
    b.push(0x41);
    push_i32(&mut b, 1024);
    b.extend_from_slice(&[0x10, 0x02]);
    b.push(0x41);
    push_i32(&mut b, 1024);
    b.extend_from_slice(&[0x28, 0x02, 0x04, 0x22, 0x03]);
    // body_write(body_h, 1056); stream_h = i32.load[1056 + 4]
    b.push(0x41);
    push_i32(&mut b, 1056);
    b.extend_from_slice(&[0x10, 0x03]);
    b.push(0x41);
    push_i32(&mut b, 1056);
    b.extend_from_slice(&[0x28, 0x02, 0x04, 0x22, 0x04]);
    // stream_write(stream_h, 64, body_text.len(), 1088)
    b.push(0x41);
    push_i32(&mut b, 64);
    b.push(0x41);
    push_i32(&mut b, body_text.len() as i32);
    b.push(0x41);
    push_i32(&mut b, 1088);
    b.extend_from_slice(&[0x10, 0x04]);
    // body_finish(body_h, 0, 0, 1120)
    b.extend_from_slice(&[0x20, 0x03, 0x41, 0x00, 0x41, 0x00, 0x41]);
    push_i32(&mut b, 1120);
    b.extend_from_slice(&[0x10, 0x05]);
    // outparam_set(outparam, 0, resp_h, 0, 0i64, 0, 0, 0, 0)
    b.extend_from_slice(&[
        0x20, 0x01, 0x41, 0x00, 0x20, 0x02, 0x41, 0x00, 0x42, 0x00, 0x41, 0x00, 0x41, 0x00, 0x41,
        0x00, 0x41, 0x00, 0x10, 0x06, 0x0b,
    ]);
    let mut app_code = Vec::new();
    push_u32(&mut app_code, 1);
    push_u32(&mut app_code, b.len() as u32);
    app_code.extend_from_slice(&b);
    push_sec(&mut m_app, 10, &app_code);

    // Component binary
    let mut comp = COMPONENT_HEADER.to_vec();

    // Types 0..1: empty instance type, http types instance type with incoming-request + response-outparam.
    let ty_empty = vec![0x42, 0x00];
    let mut http_decls = Vec::new();
    for res_name in ["incoming-request", "response-outparam"] {
        let mut d = vec![0x04, 0x00];
        push_str(&mut d, res_name);
        d.extend_from_slice(&[0x03, 0x01]);
        http_decls.push(d);
    }
    let mut ty_http = vec![0x42];
    ty_http.extend_from_slice(&encode_vec(&http_decls));
    push_sec(&mut comp, 7, &encode_vec(&[ty_empty, ty_http]));

    // Imports: inst 0 = WASI_HTTP_TYPES (type 1), inst 1 = WASI_IO_STREAMS (type 0)
    let mut comp_imps = Vec::new();
    for &(name, ty) in &[(WASI_HTTP_TYPES, 1u32), (WASI_IO_STREAMS, 0)] {
        let mut e = vec![0x00];
        push_str(&mut e, name);
        e.push(0x05);
        push_u32(&mut e, ty);
        comp_imps.push(e);
    }
    push_sec(&mut comp, 10, &encode_vec(&comp_imps));

    // Aliases: type 2 = incoming-request, type 3 = response-outparam, comp funcs 0..=6
    let mut aliases1 = Vec::new();
    for res_name in ["incoming-request", "response-outparam"] {
        let mut a = vec![0x03, 0x00, 0x00];
        push_str(&mut a, res_name);
        aliases1.push(a);
    }
    for &(inst_idx, name) in &[
        (0u32, "[constructor]fields"),
        (0, "[constructor]outgoing-response"),
        (0, "[method]outgoing-response.body"),
        (0, "[method]outgoing-body.write"),
        (1, "[method]output-stream.blocking-write-and-flush"),
        (0, "[static]outgoing-body.finish"),
        (0, "[static]response-outparam.set"),
    ] {
        let mut a = vec![0x01, 0x00];
        push_u32(&mut a, inst_idx);
        push_str(&mut a, name);
        aliases1.push(a);
    }
    push_sec(&mut comp, 6, &encode_vec(&aliases1));

    // Types 4..6: own<type 2>, own<type 3>, func(request: 4, response-out: 5) -> ()
    let ty_own_req = vec![0x69, 0x02];
    let ty_own_out = vec![0x69, 0x03];
    let mut ty_handle = vec![0x40, 0x02];
    push_str(&mut ty_handle, "request");
    ty_handle.push(0x04);
    push_str(&mut ty_handle, "response-out");
    ty_handle.push(0x05);
    ty_handle.extend_from_slice(&[0x01, 0x00]); // empty result list
    push_sec(
        &mut comp,
        7,
        &encode_vec(&[ty_own_req, ty_own_out, ty_handle]),
    );

    // Core modules 0 = m_mem, 1 = m_app
    push_sec(&mut comp, 1, &m_mem);
    push_sec(&mut comp, 1, &m_app);

    // Core instance 0 = instantiate module 0 ()
    push_sec(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));

    // Core aliases from core instance 0: core mem 0 = memory, core func 0 = cabi_realloc
    let mut a_mem = vec![0x00, 0x02, 0x01, 0x00];
    push_str(&mut a_mem, "memory");
    let mut a_realloc = vec![0x00, 0x00, 0x01, 0x00];
    push_str(&mut a_realloc, "cabi_realloc");
    push_sec(&mut comp, 6, &encode_vec(&[a_mem, a_realloc]));

    // Canons: lower comp funcs 0..=6 -> core funcs 1..=7
    let opts_mem = [0x03u8, 0x00, 0x03, 0x00, 0x04, 0x00]; // 3 opts: utf8, mem 0, realloc 0
    let mut canons = vec![
        vec![0x01, 0x00, 0x00, 0x00], // fields.new
        vec![0x01, 0x00, 0x01, 0x00], // outgoing-response.new
    ];
    for fidx in 2u8..=6 {
        let mut c = vec![0x01, 0x00, fidx];
        c.extend_from_slice(&opts_mem);
        canons.push(c);
    }
    push_sec(&mut comp, 8, &encode_vec(&canons));

    // Core instance 1 = env bag { memory: mem 0 }
    let mut env_item = Vec::new();
    push_str(&mut env_item, "memory");
    env_item.extend_from_slice(&[0x02, 0x00]);
    let mut ci_env = vec![0x01];
    ci_env.extend_from_slice(&encode_vec(&[env_item]));

    // Core instance 2 = wasi bag
    let mut wasi_items = Vec::new();
    for &(name, idx) in &[
        ("fields_new", 1u32),
        ("resp_new", 2),
        ("resp_body", 3),
        ("body_write", 4),
        ("stream_write", 5),
        ("body_finish", 6),
        ("outparam_set", 7),
    ] {
        let mut it = Vec::new();
        push_str(&mut it, name);
        it.push(0x00);
        push_u32(&mut it, idx);
        wasi_items.push(it);
    }
    let mut ci_wasi = vec![0x01];
    ci_wasi.extend_from_slice(&encode_vec(&wasi_items));

    // Core instance 3 = instantiate module 1 (env => 1, wasi => 2)
    let mut ci_app = vec![0x00, 0x01, 0x02];
    push_str(&mut ci_app, "env");
    ci_app.extend_from_slice(&[0x12, 0x01]);
    push_str(&mut ci_app, "wasi");
    ci_app.extend_from_slice(&[0x12, 0x02]);
    push_sec(&mut comp, 2, &encode_vec(&[ci_env, ci_wasi, ci_app]));

    // Core alias core func 8 = ci 3 "handle"
    let mut a_handle = vec![0x00, 0x00, 0x01, 0x03];
    push_str(&mut a_handle, "handle");
    push_sec(&mut comp, 6, &encode_vec(&[a_handle]));

    // Lift core func 8 as type 6 -> comp func 7
    push_sec(
        &mut comp,
        8,
        &encode_vec(&[vec![0x00, 0x00, 0x08, 0x00, 0x06]]),
    );

    // Component instance 2 = { handle: comp func 7 }
    let mut exp_item = vec![0x00];
    push_str(&mut exp_item, "handle");
    exp_item.extend_from_slice(&[0x01, 0x07]);
    let mut inst2 = vec![0x01];
    inst2.extend_from_slice(&encode_vec(&[exp_item]));
    push_sec(&mut comp, 5, &encode_vec(&[inst2]));

    // Component export `wasi:http/incoming-handler@0.2.0` => inst 2
    let mut ce = vec![0x00];
    push_str(&mut ce, WASI_HTTP_INCOMING_HANDLER);
    ce.extend_from_slice(&[0x05, 0x02, 0x00]);
    push_sec(&mut comp, 11, &encode_vec(&[ce]));

    comp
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

/// Minimal WebAssembly Component Model WASI Preview 3 (`0.3.0`) async command binary writing
/// `msg` to `wasi:cli/stdout@0.3.0::write-via-stream` and returning `Ok(())` via `task.return`.
fn build_wasi_p3_hello_component(msg: &str) -> Vec<u8> {
    // Core module 0: memory (1 page) + bump cabi_realloc at 4096.
    let mut m_mem = CORE_WASM_HEADER.to_vec();
    push_sec(
        &mut m_mem,
        1,
        &encode_vec(&[vec![0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f]]),
    );
    push_sec(&mut m_mem, 3, &encode_vec(&[vec![0]]));
    push_sec(&mut m_mem, 5, &encode_vec(&[vec![0x00, 0x01]]));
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
    let mut b_realloc = vec![
        0x01, 0x01, 0x7f, 0x23, 0x00, 0x20, 0x02, 0x41, 0x01, 0x6b, 0x6a, 0x20, 0x02, 0x41, 0x01,
        0x6b, 0x41, 0x7f, 0x73, 0x71, 0x22, 0x04, 0x20, 0x03, 0x6a, 0x24, 0x00, 0x20, 0x04, 0x0b,
    ];
    let mut m0_code = Vec::new();
    push_u32(&mut m0_code, 1);
    push_u32(&mut m0_code, b_realloc.len() as u32);
    m0_code.append(&mut b_realloc);
    push_sec(&mut m_mem, 10, &m0_code);

    // Core module 1: imports env.{memory, stdout_write, s_new, s_write, s_drop_w, f_read, f_drop_r, task_ret}
    let mut m_app = CORE_WASM_HEADER.to_vec();
    let app_types = encode_vec(&[
        vec![0x60, 0, 0],                         // 0: () -> ()
        vec![0x60, 0, 1, 0x7e],                   // 1: () -> i64
        vec![0x60, 1, 0x7f, 0],                   // 2: (i32) -> ()
        vec![0x60, 1, 0x7f, 1, 0x7f],             // 3: (i32) -> i32
        vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f],       // 4: (i32, i32) -> i32
        vec![0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f], // 5: (i32, i32, i32) -> i32
    ]);
    push_sec(&mut m_app, 1, &app_types);

    let mut imps = Vec::new();
    {
        let mut e = Vec::new();
        push_str(&mut e, "env");
        push_str(&mut e, "memory");
        e.extend_from_slice(&[0x02, 0x00, 0x01]);
        imps.push(e);
    }
    for &(name, ty) in &[
        ("stdout_write", 3u32), // func 0
        ("s_new", 1),           // func 1
        ("s_write", 5),         // func 2
        ("s_drop_w", 2),        // func 3
        ("f_read", 4),          // func 4
        ("f_drop_r", 2),        // func 5
        ("task_ret", 2),        // func 6
    ] {
        let mut e = Vec::new();
        push_str(&mut e, "env");
        push_str(&mut e, name);
        e.push(0x00);
        push_u32(&mut e, ty);
        imps.push(e);
    }
    push_sec(&mut m_app, 2, &encode_vec(&imps));
    push_sec(&mut m_app, 3, &encode_vec(&[vec![0]])); // func 7 = run
    let mut e_run = Vec::new();
    push_str(&mut e_run, "run");
    e_run.extend_from_slice(&[0x00, 0x07]);
    push_sec(&mut m_app, 7, &encode_vec(&[e_run]));

    // locals: 0=pair(i64), 1=sr(i32), 2=sw(i32), 3=fut_r(i32)
    let mut b_run = vec![
        0x02, 0x01, 0x7e, 0x03, 0x7f, // locals: 1x i64, 3x i32
        0x10, 0x01, // call s_new -> i64
        0x22, 0x00, // local.tee 0
        0xa7, // i32.wrap_i64
        0x21, 0x01, // local.set 1 (sr)
        0x20, 0x00, // local.get 0
        0x42, 0x20, // i64.const 32
        0x88, // i64.shr_u
        0xa7, // i32.wrap_i64
        0x21, 0x02, // local.set 2 (sw)
        0x20, 0x02, // local.get 2 (sw)
        0x41, // i32.const 1024
    ];
    push_i32(&mut b_run, 1024);
    b_run.push(0x41);
    push_i32(&mut b_run, msg.len() as i32);
    b_run.extend_from_slice(&[
        0x10, 0x02, 0x1a, // call s_write; drop
        0x20, 0x02, 0x10, 0x03, // call s_drop_w(sw)
        0x20, 0x01, 0x10, 0x00, // call stdout_write(sr) -> fut_r
        0x22, 0x03, // local.tee 3
        0x41, // i32.const 64
    ]);
    push_i32(&mut b_run, 64);
    b_run.extend_from_slice(&[
        0x10, 0x04, 0x1a, // call f_read(fut_r, 64); drop
        0x20, 0x03, 0x10, 0x05, // call f_drop_r(fut_r)
        0x41, 0x00, 0x10, 0x06, // call task_ret(Ok(()))
        0x0b,
    ]);
    let mut app_code = Vec::new();
    push_u32(&mut app_code, 1);
    push_u32(&mut app_code, b_run.len() as u32);
    app_code.extend_from_slice(&b_run);
    push_sec(&mut m_app, 10, &app_code);

    let mut app_data = Vec::new();
    push_u32(&mut app_data, 1);
    app_data.push(0x00);
    app_data.push(0x41);
    push_i32(&mut app_data, 1024);
    app_data.push(0x0b);
    push_u32(&mut app_data, msg.len() as u32);
    app_data.extend_from_slice(msg.as_bytes());
    push_sec(&mut m_app, 11, &app_data);

    // Component assembly:
    // Types:
    //  0: enum { "io", "illegal-byte-sequence", "pipe" }
    //  1: stream<u8>
    //  2: result<_, type 0>
    //  3: future<type 2>
    //  4: instance type for wasi:cli/stdout@0.3.0
    //  5: result<_, _>
    //  6: async func() -> type 5
    let mut comp = COMPONENT_HEADER.to_vec();
    let mut ty_enum = vec![0x6d];
    ty_enum.extend_from_slice(&encode_vec(
        &["io", "illegal-byte-sequence", "pipe"]
            .iter()
            .map(|s| {
                let mut b = Vec::new();
                push_str(&mut b, s);
                b
            })
            .collect::<Vec<_>>(),
    ));
    let ty_stream_u8 = vec![0x66, 0x01, 0x7d]; // stream<u8> (0x7d = u8)
    let ty_res_cli = vec![0x6a, 0x00, 0x01, 0x00]; // result<_, ty 0>
    let ty_fut_cli = vec![0x65, 0x01, 0x02]; // future<ty 2>
    // Instance type decls for stdout@0.3.0:
    //  local ty 0: alias outer 1 ty 1 (stream<u8>)
    //  local ty 1: alias outer 1 ty 3 (future<result<_, error-code>>)
    //  local ty 2: func(contents: ty 0) -> ty 1
    //  export "write-via-stream" (func (type 2))
    let mut inst_decls = Vec::new();
    inst_decls.push(vec![0x02, 0x03, 0x02, 0x01, 0x01]); // alias outer 1 ty 1
    inst_decls.push(vec![0x02, 0x03, 0x02, 0x01, 0x03]); // alias outer 1 ty 3
    let mut d_fn = vec![0x01, 0x40, 0x01]; // Type(Func(sync, 1 param))
    push_str(&mut d_fn, "contents");
    d_fn.extend_from_slice(&[0x00, 0x00, 0x01]); // param ty 0, result ty 1
    inst_decls.push(d_fn);
    let mut d_exp = vec![0x04, 0x00]; // Export(plain name)
    push_str(&mut d_exp, "write-via-stream");
    d_exp.extend_from_slice(&[0x01, 0x02]); // Func(ty 2)
    inst_decls.push(d_exp);
    let mut ty_stdout_inst = vec![0x42];
    ty_stdout_inst.extend_from_slice(&encode_vec(&inst_decls));
    let ty_res_unit = vec![0x6a, 0x00, 0x00];
    let ty_run_async = vec![0x43, 0x00, 0x00, 0x05]; // async func() -> ty 5
    push_sec(
        &mut comp,
        7,
        &encode_vec(&[
            ty_enum,
            ty_stream_u8,
            ty_res_cli,
            ty_fut_cli,
            ty_stdout_inst,
            ty_res_unit,
            ty_run_async,
        ]),
    );

    // Import inst 0: wasi:cli/stdout@0.3.0 (ty 4)
    let mut imp_out = vec![0x00];
    push_str(&mut imp_out, WASI_P3_CLI_STDOUT);
    imp_out.extend_from_slice(&[0x05, 0x04]);
    push_sec(&mut comp, 10, &encode_vec(&[imp_out]));

    // Alias comp func 0 = inst 0 "write-via-stream"
    let mut a_write = vec![0x01, 0x00, 0x00];
    push_str(&mut a_write, "write-via-stream");
    push_sec(&mut comp, 6, &encode_vec(&[a_write]));

    // Core modules 0 = m_mem, 1 = m_app
    push_sec(&mut comp, 1, &m_mem);
    push_sec(&mut comp, 1, &m_app);

    // Core instance 0 = instantiate mod 0 ()
    push_sec(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));

    // Core aliases: mem 0 = "memory", core func 0 = "cabi_realloc"
    let mut a_mem = vec![0x00, 0x02, 0x01, 0x00];
    push_str(&mut a_mem, "memory");
    let mut a_realloc = vec![0x00, 0x00, 0x01, 0x00];
    push_str(&mut a_realloc, "cabi_realloc");
    push_sec(&mut comp, 6, &encode_vec(&[a_mem, a_realloc]));

    // Canons:
    // core func 1: lower comp func 0 (write-via-stream)
    // core func 2: stream.new ty 1
    // core func 3: stream.write ty 1 (memory 0)
    // core func 4: stream.drop-writable ty 1
    // core func 5: future.read ty 3 (memory 0)
    // core func 6: future.drop-readable ty 3
    // core func 7: task.return ty 5
    push_sec(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x01, 0x00, 0x00, 0x00],       // lower func 0
            vec![0x0e, 0x01],                   // stream.new ty 1
            vec![0x10, 0x01, 0x01, 0x03, 0x00], // stream.write ty 1 (mem 0)
            vec![0x14, 0x01],                   // stream.drop-writable ty 1
            vec![0x16, 0x03, 0x01, 0x03, 0x00], // future.read ty 3 (mem 0)
            vec![0x1a, 0x03],                   // future.drop-readable ty 3
            vec![0x09, 0x00, 0x05, 0x00],       // task.return ty 5 (0 opts)
        ]),
    );

    // Core instance 1 = env bag, Core instance 2 = instantiate mod 1 (env => ci 1)
    let mut bag_items = Vec::new();
    {
        let mut it = Vec::new();
        push_str(&mut it, "memory");
        it.extend_from_slice(&[0x02, 0x00]);
        bag_items.push(it);
    }
    for &(name, idx) in &[
        ("stdout_write", 1u32),
        ("s_new", 2),
        ("s_write", 3),
        ("s_drop_w", 4),
        ("f_read", 5),
        ("f_drop_r", 6),
        ("task_ret", 7),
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
    push_str(&mut ci2, "env");
    ci2.extend_from_slice(&[0x12, 0x01]);
    push_sec(&mut comp, 2, &encode_vec(&[ci1, ci2]));

    // Core alias core func 8 = ci 2 "run"
    let mut a_run = vec![0x00, 0x00, 0x01, 0x02];
    push_str(&mut a_run, "run");
    push_sec(&mut comp, 6, &encode_vec(&[a_run]));

    // Lift core func 8 with [memory 0, realloc 0, async] as ty 6 -> comp func 1
    push_sec(
        &mut comp,
        8,
        &encode_vec(&[vec![
            0x00, 0x00, 0x08, 0x03, 0x03, 0x00, 0x04, 0x00, 0x06, 0x06,
        ]]),
    );

    // Component instance 1 = { run: comp func 1 }
    let mut exp_item = vec![0x00];
    push_str(&mut exp_item, "run");
    exp_item.extend_from_slice(&[0x01, 0x01]);
    let mut inst1 = vec![0x01];
    inst1.extend_from_slice(&encode_vec(&[exp_item]));
    push_sec(&mut comp, 5, &encode_vec(&[inst1]));

    // Component export `wasi:cli/run@0.3.0` => inst 1
    let mut ce = vec![0x00];
    push_str(&mut ce, WASI_P3_CLI_RUN);
    ce.extend_from_slice(&[0x05, 0x01, 0x00]);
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

typedef struct host_cb_state {
    int32_t mult;
    int calls;
    int *finalized_count;
} host_cb_state_t;

static wtime_error_t *host_mul_add(
    void *user_data,
    const wtime_val_t *params,
    size_t num_params,
    wtime_val_t *results,
    size_t num_results
) {
    host_cb_state_t *st = (host_cb_state_t *)user_data;
    assert(st != NULL);
    assert(num_params == 2 && num_results == 1);
    assert(params[0].kind == WTIME_I32 && params[1].kind == WTIME_I32);
    st->calls += 1;
    results[0].kind = WTIME_I32;
    results[0].of.i32 = st->mult * params[0].of.i32 + params[1].of.i32;
    return NULL;
}

static wtime_error_t *host_fail_cb(
    void *user_data,
    const wtime_val_t *params,
    size_t num_params,
    wtime_val_t *results,
    size_t num_results
) {
    (void)user_data;
    (void)params;
    (void)results;
    assert(num_params == 0 && num_results == 0);
    return wtime_error_new("custom-c-host-trap");
}

static void host_state_finalizer(void *user_data) {
    host_cb_state_t *st = (host_cb_state_t *)user_data;
    assert(st != NULL && st->finalized_count != NULL);
    *(st->finalized_count) += 1;
    free(st);
}

int main(int argc, char **argv) {
    assert(argc == 7);
    const char *core_path = argv[1];
    const char *p1_path = argv[2];
    const char *p2_path = argv[3];
    const char *p3_path = argv[4];
    const char *host_path = argv[5];
    const char *http_path = argv[6];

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
    wtime_config_cont_stack_size(cfg, 256 * 1024);
    wtime_config_async_stack_size(cfg, 1024 * 1024);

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

    /* 1b. StoreSnapshot capture -> serialize -> deserialize -> restore into fresh store */
    wtime_snapshot_t *snap = wtime_store_capture_snapshot(store, &err);
    assert(err == NULL && snap != NULL);
    (void)wtime_snapshot_heap_bytes(snap);

    wtime_bytes_t snap_bytes = { NULL, 0 };
    err = wtime_snapshot_to_bytes(snap, &snap_bytes);
    assert(err == NULL && snap_bytes.data != NULL && snap_bytes.len > 0);
    wtime_snapshot_delete(snap);

    wtime_snapshot_t *snap2 = wtime_snapshot_from_bytes(snap_bytes.data, snap_bytes.len, &err);
    assert(err == NULL && snap2 != NULL);
    wtime_bytes_delete(&snap_bytes);

    wtime_store_t *restored_store = wtime_store_new(engine, &err);
    assert(err == NULL && restored_store != NULL);
    err = wtime_store_set_fuel(restored_store, 10000);
    assert(err == NULL);
    wtime_instance_t *restored_inst = wtime_instance_new(restored_store, mod, &err);
    assert(err == NULL && restored_inst != NULL);
    err = wtime_store_restore_snapshot(restored_store, snap2);
    assert(err == NULL);
    wtime_snapshot_delete(snap2);

    uint8_t restored_mem[6] = { 0 };
    err = wtime_instance_memory_read(restored_store, restored_inst, "memory", 128, restored_mem, sizeof(restored_mem));
    assert(err == NULL);
    assert(memcmp(payload, restored_mem, sizeof(payload)) == 0);

    int32_t restored_sum = 0;
    err = wtime_instance_call_i32_i32_to_i32(restored_store, restored_inst, "add", 20, 22, &restored_sum);
    assert(err == NULL && restored_sum == 42);

    wtime_instance_delete(restored_inst);
    wtime_store_delete(restored_store);

    /* 1c. Core module .cwasm serialize -> deserialize into a compiler-disabled engine */
    wtime_bytes_t mod_cwasm = { NULL, 0 };
    err = wtime_module_serialize(mod, &mod_cwasm);
    assert(err == NULL && mod_cwasm.data != NULL && mod_cwasm.len > 0);

    wtime_config_t *load_cfg = wtime_config_new();
    assert(load_cfg != NULL);
    wtime_config_consume_fuel(load_cfg, true);
    wtime_config_epoch_interruption(load_cfg, true);
    wtime_config_enable_compiler(load_cfg, false);
    wtime_engine_t *load_engine = wtime_engine_new(load_cfg, &err);
    assert(err == NULL && load_engine != NULL);

    /* Compiler-disabled engine must reject compiling raw .wasm */
    size_t raw_core_len = 0;
    uint8_t *raw_core_bytes = read_file_all(core_path, &raw_core_len);
    wtime_module_t *rejected_mod = wtime_module_new(load_engine, raw_core_bytes, raw_core_len, &err);
    assert(rejected_mod == NULL && err != NULL);
    wtime_error_delete(err);
    err = NULL;
    free(raw_core_bytes);

    wtime_module_t *deser_mod = wtime_module_deserialize(load_engine, mod_cwasm.data, mod_cwasm.len, &err);
    assert(err == NULL && deser_mod != NULL);
    wtime_bytes_delete(&mod_cwasm);

    wtime_store_t *load_store = wtime_store_new(load_engine, &err);
    assert(err == NULL && load_store != NULL);
    err = wtime_store_set_fuel(load_store, 10000);
    assert(err == NULL);
    wtime_instance_t *load_inst = wtime_instance_new(load_store, deser_mod, &err);
    assert(err == NULL && load_inst != NULL);
    int32_t load_sum = 0;
    err = wtime_instance_call_i32_i32_to_i32(load_store, load_inst, "add", 100, 23, &load_sum);
    assert(err == NULL && load_sum == 123);

    wtime_instance_delete(load_inst);
    wtime_store_delete(load_store);
    wtime_module_delete(deser_mod);
    wtime_engine_delete(load_engine);
    wtime_config_delete(load_cfg);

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

    /* 5. Component .cwasm serialize/deserialize + WASI Preview 3 async command + net/epoch config */
    wtime_config_t *p3_eng_cfg = wtime_config_new();
    assert(p3_eng_cfg != NULL);
    wtime_config_epoch_interruption(p3_eng_cfg, true);
    wtime_engine_t *p3_engine = wtime_engine_new(p3_eng_cfg, &err);
    assert(err == NULL && p3_engine != NULL);

    size_t p3_len = 0;
    uint8_t *p3_bytes = read_file_all(p3_path, &p3_len);
    wtime_component_t *p3_comp = wtime_component_new(p3_engine, p3_bytes, p3_len, &err);
    assert(err == NULL && p3_comp != NULL);
    free(p3_bytes);

    wtime_bytes_t p3_cwasm = { NULL, 0 };
    err = wtime_component_serialize(p3_comp, &p3_cwasm);
    assert(err == NULL && p3_cwasm.data != NULL && p3_cwasm.len > 0);
    wtime_component_delete(p3_comp);

    wtime_config_t *p3_load_cfg = wtime_config_new();
    assert(p3_load_cfg != NULL);
    wtime_config_epoch_interruption(p3_load_cfg, true);
    wtime_config_enable_compiler(p3_load_cfg, false);
    wtime_engine_t *p3_load_engine = wtime_engine_new(p3_load_cfg, &err);
    assert(err == NULL && p3_load_engine != NULL);

    wtime_component_t *p3_deser = wtime_component_deserialize(p3_load_engine, p3_cwasm.data, p3_cwasm.len, &err);
    assert(err == NULL && p3_deser != NULL);
    wtime_bytes_delete(&p3_cwasm);

    wtime_wasi_config_t *p3_wasi = wtime_wasi_config_new();
    assert(p3_wasi != NULL);
    wtime_wasi_config_allow_loopback(p3_wasi, true);
    wtime_wasi_config_allow_all_hosts(p3_wasi, false);
    wtime_wasi_config_set_epoch_deadline(p3_wasi, 100);

    wtime_wasi_result_t p3_res;
    err = wtime_run_wasi_p3_command(p3_load_engine, p3_deser, p3_wasi, &p3_res);
    if (err != NULL) {
        fprintf(stderr, "wtime_run_wasi_p3_command failed: %s\n", wtime_error_message(err));
    }
    assert(err == NULL);
    assert(p3_res.exit_code == 0);
    assert(p3_res.stdout_bytes.len == strlen("hello-from-wasi-p3\n"));
    assert(memcmp(p3_res.stdout_bytes.data, "hello-from-wasi-p3\n", p3_res.stdout_bytes.len) == 0);
    wtime_wasi_result_delete(&p3_res);

    wtime_wasi_config_delete(p3_wasi);
    wtime_component_delete(p3_deser);
    wtime_engine_delete(p3_load_engine);
    wtime_config_delete(p3_load_cfg);
    wtime_engine_delete(p3_engine);
    wtime_config_delete(p3_eng_cfg);

    /* 6. Pooled engine + wtime_linker host callbacks, error propagation, and finalizer lifecycle */
    wtime_config_t *pool_cfg = wtime_config_new();
    assert(pool_cfg != NULL);
    wtime_config_pooling(pool_cfg, true, 16);
    wtime_engine_t *pool_engine = wtime_engine_new(pool_cfg, &err);
    assert(err == NULL && pool_engine != NULL);

    size_t host_len = 0;
    uint8_t *host_bytes = read_file_all(host_path, &host_len);
    wtime_module_t *host_mod = wtime_module_new(pool_engine, host_bytes, host_len, &err);
    assert(err == NULL && host_mod != NULL);
    free(host_bytes);

    wtime_linker_t *linker = wtime_linker_new(pool_engine, &err);
    assert(err == NULL && linker != NULL);

    int finalized_count = 0;
    host_cb_state_t *cb_state = (host_cb_state_t *)malloc(sizeof(host_cb_state_t));
    assert(cb_state != NULL);
    cb_state->mult = 10;
    cb_state->calls = 0;
    cb_state->finalized_count = &finalized_count;

    const uint8_t mul_params[2] = { WTIME_I32, WTIME_I32 };
    const uint8_t mul_results[1] = { WTIME_I32 };
    err = wtime_linker_define_func(
        linker,
        "host",
        "mul_add",
        mul_params,
        2,
        mul_results,
        1,
        host_mul_add,
        cb_state,
        host_state_finalizer
    );
    assert(err == NULL);

    err = wtime_linker_define_func(
        linker,
        "host",
        "fail_fn",
        NULL,
        0,
        NULL,
        0,
        host_fail_cb,
        NULL,
        NULL
    );
    assert(err == NULL);

    wtime_store_t *host_store = wtime_store_new(pool_engine, &err);
    assert(err == NULL && host_store != NULL);
    wtime_instance_t *host_inst = wtime_linker_instantiate(linker, host_store, host_mod, &err);
    assert(err == NULL && host_inst != NULL);

    /* Drop linker early; finalizer must NOT run while store still holds callback reference */
    wtime_linker_delete(linker);
    assert(finalized_count == 0);

    int32_t mul_out = 0;
    err = wtime_instance_call_i32_i32_to_i32(host_store, host_inst, "run_mul", 6, 7, &mul_out);
    assert(err == NULL && mul_out == 67 && cb_state->calls == 1);

    err = wtime_instance_call(host_store, host_inst, "run_fail", NULL, 0, NULL, 0);
    assert(err != NULL && strstr(wtime_error_message(err), "custom-c-host-trap") != NULL);
    wtime_error_delete(err);
    err = NULL;

    wtime_instance_delete(host_inst);
    wtime_store_delete(host_store);
    assert(finalized_count == 1);
    wtime_module_delete(host_mod);

    /* 7. Non-blocking WASI HTTP server start/port/shutdown lifecycle on ephemeral port */
    size_t http_len = 0;
    uint8_t *http_bytes = read_file_all(http_path, &http_len);
    wtime_component_t *http_comp = wtime_component_new(pool_engine, http_bytes, http_len, &err);
    assert(err == NULL && http_comp != NULL);
    free(http_bytes);

    wtime_http_config_t *http_cfg = wtime_http_config_new();
    assert(http_cfg != NULL);
    err = wtime_http_config_set_bind_addr(http_cfg, "127.0.0.1:0");
    assert(err == NULL);
    wtime_http_config_set_workers(http_cfg, 1);
    wtime_http_config_set_max_fuel(http_cfg, 0);
    wtime_http_config_set_epoch_timeout_ms(http_cfg, 0);
    wtime_http_config_set_shutdown_timeout_ms(http_cfg, 5000);
    wtime_http_config_set_enable_http2(http_cfg, true);
    err = wtime_http_config_set_wasi(http_cfg, NULL);
    assert(err == NULL);

    wtime_http_server_t *http_srv = wtime_http_server_start(pool_engine, http_comp, http_cfg, &err);
    assert(err == NULL && http_srv != NULL);
    uint16_t bound_port = wtime_http_server_port(http_srv);
    assert(bound_port > 0);
    err = wtime_http_server_shutdown(http_srv);
    assert(err == NULL);
    /* Second shutdown is idempotent */
    err = wtime_http_server_shutdown(http_srv);
    assert(err == NULL);
    wtime_http_server_delete(http_srv);
    wtime_http_config_delete(http_cfg);
    wtime_component_delete(http_comp);
    wtime_engine_delete(pool_engine);
    wtime_config_delete(pool_cfg);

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
    let p3_wasm = tmp.path().join("wasi_p3_hello.wasm");
    let host_wasm = tmp.path().join("core_host_import.wasm");
    let http_wasm = tmp.path().join("wasi_p2_http_hello.wasm");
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
    fs::write(
        &p3_wasm,
        build_wasi_p3_hello_component("hello-from-wasi-p3\n"),
    )
    .expect("write wasi_p3_hello.wasm");
    fs::write(&host_wasm, build_core_host_import_wasm()).expect("write core_host_import.wasm");
    fs::write(
        &http_wasm,
        build_wasi_p2_http_hello_component("hello-c-http"),
    )
    .expect("write wasi_p2_http_hello.wasm");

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
    run.arg(&core_wasm)
        .arg(&p1_wasm)
        .arg(&p2_wasm)
        .arg(&p3_wasm)
        .arg(&host_wasm)
        .arg(&http_wasm);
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

#[test]
fn c_api_http_server_serves_live_requests_and_shuts_down_cleanly() {
    use wtime_c_api::{
        wtime_component_delete, wtime_component_new, wtime_config_delete, wtime_config_new,
        wtime_config_pooling, wtime_engine_delete, wtime_engine_new, wtime_error_delete,
        wtime_error_message, wtime_error_t, wtime_http_config_delete, wtime_http_config_new,
        wtime_http_config_set_bind_addr, wtime_http_config_set_enable_http2,
        wtime_http_config_set_shutdown_timeout_ms, wtime_http_config_set_workers,
        wtime_http_server_delete, wtime_http_server_port, wtime_http_server_shutdown,
        wtime_http_server_start,
    };

    let comp_bytes = build_wasi_p2_http_hello_component("hello-c-http");
    // SAFETY: Drives the public C FFI surface with valid owned handles and checks every error.
    unsafe {
        let cfg = wtime_config_new();
        assert!(!cfg.is_null());
        wtime_config_pooling(cfg, true, 16);

        let mut err: *mut wtime_error_t = ptr::null_mut();
        let engine = wtime_engine_new(cfg, &mut err);
        assert!(err.is_null() && !engine.is_null());
        wtime_config_delete(cfg);

        let comp = wtime_component_new(engine, comp_bytes.as_ptr(), comp_bytes.len(), &mut err);
        assert!(
            err.is_null() && !comp.is_null(),
            "component compile failed: {}",
            if err.is_null() {
                String::new()
            } else {
                CStr::from_ptr(wtime_error_message(err))
                    .to_string_lossy()
                    .into_owned()
            }
        );

        let hcfg = wtime_http_config_new();
        assert!(!hcfg.is_null());
        let addr = CString::new("127.0.0.1:0").unwrap();
        let e_addr = wtime_http_config_set_bind_addr(hcfg, addr.as_ptr());
        assert!(e_addr.is_null());
        wtime_http_config_set_workers(hcfg, 1);
        wtime_http_config_set_enable_http2(hcfg, true);
        wtime_http_config_set_shutdown_timeout_ms(hcfg, 5_000);

        let srv = wtime_http_server_start(engine, comp, hcfg, &mut err);
        assert!(
            err.is_null() && !srv.is_null(),
            "wtime_http_server_start failed: {}",
            if err.is_null() {
                String::new()
            } else {
                CStr::from_ptr(wtime_error_message(err))
                    .to_string_lossy()
                    .into_owned()
            }
        );
        let port = wtime_http_server_port(srv);
        assert!(port > 0);

        let mut stream =
            TcpStream::connect(("127.0.0.1", port)).expect("connect to C API HTTP server");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        stream
            .write_all(b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .expect("write HTTP request");
        let mut resp = String::new();
        stream
            .read_to_string(&mut resp)
            .expect("read HTTP response");
        assert!(
            resp.starts_with("HTTP/1.1 200"),
            "unexpected HTTP status/response: {resp:?}"
        );
        assert!(
            resp.ends_with("hello-c-http"),
            "unexpected HTTP body: {resp:?}"
        );

        let e_sd = wtime_http_server_shutdown(srv);
        if !e_sd.is_null() {
            let msg = CStr::from_ptr(wtime_error_message(e_sd))
                .to_string_lossy()
                .into_owned();
            wtime_error_delete(e_sd);
            panic!("wtime_http_server_shutdown failed: {msg}");
        }
        wtime_http_server_delete(srv);
        wtime_http_config_delete(hcfg);
        wtime_component_delete(comp);
        wtime_engine_delete(engine);
    }
}
