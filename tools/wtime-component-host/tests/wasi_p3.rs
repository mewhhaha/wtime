#![forbid(unsafe_code)]
//! End-to-end native AOT integration and security tests for WASI Preview 3 (`0.3.0`) host
//! interfaces in `wtime-component-host`:
//!
//! 1. `wasi:clocks/{types,monotonic-clock,wall-clock}@0.3.0` — cooperative `wait-for` / `wait-until`
//!    multiplexing multiple concurrent AOT components on a single `AsyncComponentRuntime` thread's
//!    `BinaryHeap` timer wheel without spawning threads or blocking.
//! 2. `wasi:cli/{types,environment,exit,stdin,stdout,stderr}@0.3.0` — native WASI 0.3 `stream<u8>`
//!    stdin/stdout/stderr streaming, env/args/cwd queries, and `exit`/`exit-with-code` via
//!    `run_wasi_p3_command_async`.
//! 3. `wasi:random/{random,insecure,insecure-seed}@0.3.0` — bounded random bytes/u64 and strict
//!    per-Store isolation of insecure random streams and seeds.
//! 4. `wasi:filesystem/{types,preopens}@0.3.0` — OS-confined `get-directories`, `open-at`,
//!    `write-via-stream`, `read-via-stream`, `stat`, `create-directory-at`, `read-directory`
//!    (`stream<directory-entry>`), `unlink-file-at`, `remove-directory-at`, and `../` sandbox
//!    escape rejection.
//! 5. `wasi:sockets/{types,ip-name-lookup}@0.3.0` — default-deny `WasiNetPolicy::DenyAll`
//!    rejection, async loopback TCP `connect`/`send`/`receive`/`local-address`/`remote-address`/
//!    `shutdown` over `OsReactor`, `bind`/`listen` (`stream<own<tcp-socket>>`), and async DNS
//!    `resolve-addresses`.
//! 6. `wasi:http/{types,client}@0.3.0` — default-deny policy enforcement, async loopback HTTP
//!    `client::send` streaming request & response bodies via native WASI 0.3 `stream<u8>` (plus
//!    optional `--features tls` loopback HTTPS test).

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{Config, Engine, Store};
use wtime_component_host::{
    AsyncComponentRuntime, COMPONENT_HEADER, CORE_WASM_HEADER, ComponentVal, DirPerms, FilePerms,
    NativeComponent, NativeComponentLinker, WASI_P3_CLI_ENVIRONMENT, WASI_P3_CLI_EXIT,
    WASI_P3_CLI_RUN, WASI_P3_CLI_STDERR, WASI_P3_CLI_STDIN, WASI_P3_CLI_STDOUT,
    WASI_P3_CLOCKS_MONOTONIC, WASI_P3_CLOCKS_WALL, WASI_P3_FILESYSTEM_PREOPENS,
    WASI_P3_FILESYSTEM_TYPES, WASI_P3_HTTP_CLIENT, WASI_P3_HTTP_TYPES, WASI_P3_RANDOM,
    WASI_P3_RANDOM_INSECURE, WASI_P3_RANDOM_INSECURE_SEED, WASI_P3_SOCKETS_IP_NAME_LOOKUP,
    WASI_P3_SOCKETS_TYPES, WasiHostCtx, WasiHostCtxBuilder, WasiNetPolicy, WasiP2Config,
    add_wasi_p3_to_linker, add_wasi_p3_with_config_to_linker, run_wasi_p3_command_async,
};

// =============================================================================
// Minimal Zero-Dep Component & Core Wasm Binary Encoders
// =============================================================================

const CORE_I32: u8 = 0x7f;
const CORE_I64: u8 = 0x7e;

const COMP_BOOL: u8 = 0x7f;
const COMP_U8: u8 = 0x7d;
const COMP_U16: u8 = 0x7b;
const COMP_U32: u8 = 0x79;
const COMP_U64: u8 = 0x77;
const COMP_STRING: u8 = 0x73;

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
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0);
        if done {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

fn push_s33(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        let done = (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0);
        if done {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    push_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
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

#[derive(Clone, Copy)]
enum Vt {
    Prim(u8),
    Idx(u32),
}

impl Vt {
    fn enc(self, out: &mut Vec<u8>) {
        match self {
            Self::Prim(b) => out.push(b),
            Self::Idx(i) => push_s33(out, i64::from(i)),
        }
    }
}

fn enc_opt_vt(out: &mut Vec<u8>, vt: Option<Vt>) {
    match vt {
        None => out.push(0x00),
        Some(t) => {
            out.push(0x01);
            t.enc(out);
        }
    }
}

fn enc_func_ty(is_async: bool, params: &[(&str, Vt)], result: Option<Vt>) -> Vec<u8> {
    let mut out = vec![if is_async { 0x43 } else { 0x40 }];
    push_u32(&mut out, params.len() as u32);
    for &(n, vt) in params {
        push_str(&mut out, n);
        vt.enc(&mut out);
    }
    match result {
        Some(r) => {
            out.push(0x00);
            r.enc(&mut out);
        }
        None => out.extend_from_slice(&[0x01, 0x00]),
    }
    out
}

fn enc_record(fields: &[(&str, Vt)]) -> Vec<u8> {
    let mut out = vec![0x72];
    push_u32(&mut out, fields.len() as u32);
    for &(n, vt) in fields {
        push_str(&mut out, n);
        vt.enc(&mut out);
    }
    out
}

fn enc_variant(cases: &[(&str, Option<Vt>)]) -> Vec<u8> {
    let mut out = vec![0x71];
    push_u32(&mut out, cases.len() as u32);
    for &(n, vt) in cases {
        push_str(&mut out, n);
        enc_opt_vt(&mut out, vt);
        out.push(0x00);
    }
    out
}

fn enc_enum(cases: &[&str]) -> Vec<u8> {
    let mut out = vec![0x6d];
    push_u32(&mut out, cases.len() as u32);
    for &c in cases {
        push_str(&mut out, c);
    }
    out
}

fn enc_flags(labels: &[&str]) -> Vec<u8> {
    let mut out = vec![0x6e];
    push_u32(&mut out, labels.len() as u32);
    for &l in labels {
        push_str(&mut out, l);
    }
    out
}

fn enc_tuple(elems: &[Vt]) -> Vec<u8> {
    let mut out = vec![0x6f];
    push_u32(&mut out, elems.len() as u32);
    for &e in elems {
        e.enc(&mut out);
    }
    out
}

fn enc_list(elem: Vt) -> Vec<u8> {
    let mut out = vec![0x70];
    elem.enc(&mut out);
    out
}

fn enc_option(elem: Vt) -> Vec<u8> {
    let mut out = vec![0x6b];
    elem.enc(&mut out);
    out
}

fn enc_result(ok: Option<Vt>, err: Option<Vt>) -> Vec<u8> {
    let mut out = vec![0x6a];
    enc_opt_vt(&mut out, ok);
    enc_opt_vt(&mut out, err);
    out
}

fn enc_own(ty_idx: u32) -> Vec<u8> {
    let mut out = vec![0x69];
    push_u32(&mut out, ty_idx);
    out
}

fn enc_borrow(ty_idx: u32) -> Vec<u8> {
    let mut out = vec![0x68];
    push_u32(&mut out, ty_idx);
    out
}

fn enc_stream(elem: Option<Vt>) -> Vec<u8> {
    let mut out = vec![0x66];
    enc_opt_vt(&mut out, elem);
    out
}

fn enc_future(elem: Option<Vt>) -> Vec<u8> {
    let mut out = vec![0x65];
    enc_opt_vt(&mut out, elem);
    out
}

struct InstTypeBuilder {
    decls: Vec<Vec<u8>>,
    next_ty: u32,
}

impl InstTypeBuilder {
    fn new() -> Self {
        Self {
            decls: Vec::new(),
            next_ty: 0,
        }
    }

    fn ty(&mut self, encoded: Vec<u8>) -> u32 {
        let idx = self.next_ty;
        self.next_ty += 1;
        let mut d = vec![0x01];
        d.extend_from_slice(&encoded);
        self.decls.push(d);
        idx
    }

    fn alias_outer_ty(&mut self, outer_idx: u32) -> u32 {
        let idx = self.next_ty;
        self.next_ty += 1;
        let mut d = vec![0x02, 0x03, 0x02, 0x01];
        push_u32(&mut d, outer_idx);
        self.decls.push(d);
        idx
    }

    fn export_resource(&mut self, name: &str) -> u32 {
        let idx = self.next_ty;
        self.next_ty += 1;
        let mut d = vec![0x04, 0x00];
        push_str(&mut d, name);
        d.extend_from_slice(&[0x03, 0x01]);
        self.decls.push(d);
        idx
    }

    fn export_eq_type(&mut self, name: &str, ty_idx: u32) -> u32 {
        let idx = self.next_ty;
        self.next_ty += 1;
        let mut d = vec![0x04, 0x00];
        push_str(&mut d, name);
        d.extend_from_slice(&[0x03, 0x00]);
        push_u32(&mut d, ty_idx);
        self.decls.push(d);
        idx
    }

    fn export_func(&mut self, name: &str, func_ty_idx: u32) {
        let mut d = vec![0x04, 0x00];
        push_str(&mut d, name);
        d.push(0x01);
        push_u32(&mut d, func_ty_idx);
        self.decls.push(d);
    }

    fn finish(self) -> Vec<u8> {
        let mut out = vec![0x42];
        out.extend_from_slice(&encode_vec(&self.decls));
        out
    }
}

enum CoreImport {
    Func(u32),
    Memory(u32),
}

type CoreFuncDef = (u32, Vec<(u32, u8)>, Vec<u8>);

#[derive(Default)]
struct CoreMod {
    types: Vec<(Vec<u8>, Vec<u8>)>,
    imports: Vec<(String, String, CoreImport)>,
    funcs: Vec<CoreFuncDef>,
    mem: Option<u32>,
    globals: Vec<(u8, bool, Vec<u8>)>,
    exports: Vec<(String, u8, u32)>,
    data: Vec<(u32, Vec<u8>)>,
}

impl CoreMod {
    fn new() -> Self {
        Self::default()
    }

    fn ty(&mut self, params: &[u8], results: &[u8]) -> u32 {
        let idx = self.types.len() as u32;
        self.types.push((params.to_vec(), results.to_vec()));
        idx
    }

    fn imp_mem(&mut self, module: &str, name: &str, min_pages: u32) {
        self.imports
            .push((module.into(), name.into(), CoreImport::Memory(min_pages)));
    }

    fn imp_fn(&mut self, module: &str, name: &str, ty: u32) -> u32 {
        let idx = self
            .imports
            .iter()
            .filter(|(_, _, k)| matches!(k, CoreImport::Func(_)))
            .count() as u32;
        self.imports
            .push((module.into(), name.into(), CoreImport::Func(ty)));
        idx
    }

    fn func(&mut self, ty: u32, locals: &[(u32, u8)], body: Vec<u8>) -> u32 {
        let imp_cnt = self
            .imports
            .iter()
            .filter(|(_, _, k)| matches!(k, CoreImport::Func(_)))
            .count() as u32;
        let idx = imp_cnt + self.funcs.len() as u32;
        self.funcs.push((ty, locals.to_vec(), body));
        idx
    }

    fn mem(&mut self, pages: u32) {
        self.mem = Some(pages);
    }

    fn global_i32_mut(&mut self, init: i32) -> u32 {
        let idx = self.globals.len() as u32;
        let mut e = vec![0x41];
        push_i32(&mut e, init);
        e.push(0x0b);
        self.globals.push((CORE_I32, true, e));
        idx
    }

    fn exp_fn(&mut self, name: &str, idx: u32) {
        self.exports.push((name.into(), 0x00, idx));
    }

    fn exp_mem(&mut self, name: &str) {
        self.exports.push((name.into(), 0x02, 0));
    }

    fn data(&mut self, off: u32, bytes: &[u8]) {
        self.data.push((off, bytes.to_vec()));
    }

    fn finish(self) -> Vec<u8> {
        let mut out = CORE_WASM_HEADER.to_vec();
        if !self.types.is_empty() {
            let mut s = Vec::new();
            push_u32(&mut s, self.types.len() as u32);
            for (p, r) in &self.types {
                s.push(0x60);
                push_u32(&mut s, p.len() as u32);
                s.extend_from_slice(p);
                push_u32(&mut s, r.len() as u32);
                s.extend_from_slice(r);
            }
            push_section(&mut out, 1, &s);
        }
        if !self.imports.is_empty() {
            let mut s = Vec::new();
            push_u32(&mut s, self.imports.len() as u32);
            for (m, n, k) in &self.imports {
                push_str(&mut s, m);
                push_str(&mut s, n);
                match k {
                    CoreImport::Func(ti) => {
                        s.push(0x00);
                        push_u32(&mut s, *ti);
                    }
                    CoreImport::Memory(p) => {
                        s.extend_from_slice(&[0x02, 0x00]);
                        push_u32(&mut s, *p);
                    }
                }
            }
            push_section(&mut out, 2, &s);
        }
        if !self.funcs.is_empty() {
            let mut s = Vec::new();
            push_u32(&mut s, self.funcs.len() as u32);
            for (ti, _, _) in &self.funcs {
                push_u32(&mut s, *ti);
            }
            push_section(&mut out, 3, &s);
        }
        if let Some(p) = self.mem {
            let mut s = vec![0x01, 0x00];
            push_u32(&mut s, p);
            push_section(&mut out, 5, &s);
        }
        if !self.globals.is_empty() {
            let mut s = Vec::new();
            push_u32(&mut s, self.globals.len() as u32);
            for (vt, m, init) in &self.globals {
                s.push(*vt);
                s.push(u8::from(*m));
                s.extend_from_slice(init);
            }
            push_section(&mut out, 6, &s);
        }
        if !self.exports.is_empty() {
            let mut s = Vec::new();
            push_u32(&mut s, self.exports.len() as u32);
            for (n, k, i) in &self.exports {
                push_str(&mut s, n);
                s.push(*k);
                push_u32(&mut s, *i);
            }
            push_section(&mut out, 7, &s);
        }
        if !self.funcs.is_empty() {
            let mut s = Vec::new();
            push_u32(&mut s, self.funcs.len() as u32);
            for (_, locals, body) in &self.funcs {
                let mut fb = Vec::new();
                push_u32(&mut fb, locals.len() as u32);
                for (cnt, vt) in locals {
                    push_u32(&mut fb, *cnt);
                    fb.push(*vt);
                }
                fb.extend_from_slice(body);
                push_u32(&mut s, fb.len() as u32);
                s.extend_from_slice(&fb);
            }
            push_section(&mut out, 10, &s);
        }
        if !self.data.is_empty() {
            let mut s = Vec::new();
            push_u32(&mut s, self.data.len() as u32);
            for (off, bytes) in &self.data {
                s.push(0x00);
                s.push(0x41);
                push_i32(&mut s, *off as i32);
                s.push(0x0b);
                push_u32(&mut s, bytes.len() as u32);
                s.extend_from_slice(bytes);
            }
            push_section(&mut out, 11, &s);
        }
        out
    }
}

/// Builds a standard core memory + aligned bump-pointer `realloc` module (`pages` pages, heap at
/// `heap_start`).
fn build_mem_realloc_module(pages: u32, heap_start: i32) -> Vec<u8> {
    let mut m = CoreMod::new();
    m.mem(pages);
    let g_heap = m.global_i32_mut(heap_start);
    let ty = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    // realloc(old_ptr, old_size, align, new_size) -> ptr:
    // aligned = (heap + (align - 1)) & !(align - 1); heap = aligned + new_size; return aligned
    let mut b = Vec::new();
    b.push(0x23);
    push_u32(&mut b, g_heap);
    b.extend_from_slice(&[
        0x20, 2, 0x41, 1, 0x6b, 0x6a, // heap + (align - 1)
        0x20, 2, 0x41, 1, 0x6b, 0x41, 0x7f, 0x73, 0x71, // & !(align - 1)
        0x22, 4, // local.tee 4 = aligned
        0x20, 3, 0x6a, // aligned + new_size
        0x24,
    ]);
    push_u32(&mut b, g_heap);
    b.extend_from_slice(&[0x20, 4, 0x0b]);
    let f = m.func(ty, &[(1, CORE_I32)], b);
    m.exp_mem("memory");
    m.exp_fn("realloc", f);
    m.finish()
}

fn i32_const(b: &mut Vec<u8>, v: i32) {
    b.push(0x41);
    push_i32(b, v);
}

fn i64_const(b: &mut Vec<u8>, v: i64) {
    b.push(0x42);
    push_s33(b, v);
}

fn local_get(b: &mut Vec<u8>, idx: u32) {
    b.push(0x20);
    push_u32(b, idx);
}

fn local_set(b: &mut Vec<u8>, idx: u32) {
    b.push(0x21);
    push_u32(b, idx);
}

fn local_tee(b: &mut Vec<u8>, idx: u32) {
    b.push(0x22);
    push_u32(b, idx);
}

fn call(b: &mut Vec<u8>, idx: u32) {
    b.push(0x10);
    push_u32(b, idx);
}

fn i32_load(b: &mut Vec<u8>, offset: u32) {
    b.extend_from_slice(&[0x28, 2]);
    push_u32(b, offset);
}

fn i32_load8_u(b: &mut Vec<u8>, offset: u32) {
    b.extend_from_slice(&[0x2d, 0]);
    push_u32(b, offset);
}

fn i32_load16_u(b: &mut Vec<u8>, offset: u32) {
    b.extend_from_slice(&[0x2f, 1]);
    push_u32(b, offset);
}

fn i64_load(b: &mut Vec<u8>, offset: u32) {
    b.extend_from_slice(&[0x29, 3]);
    push_u32(b, offset);
}

fn i32_store(b: &mut Vec<u8>, offset: u32) {
    b.extend_from_slice(&[0x36, 2]);
    push_u32(b, offset);
}

fn i32_store8(b: &mut Vec<u8>, offset: u32) {
    b.extend_from_slice(&[0x3a, 0]);
    push_u32(b, offset);
}

fn i32_store16(b: &mut Vec<u8>, offset: u32) {
    b.extend_from_slice(&[0x3b, 1]);
    push_u32(b, offset);
}

fn alias_core_mem(inst: u32, name: &str) -> Vec<u8> {
    let mut a = vec![0x00, 0x02, 0x01];
    push_u32(&mut a, inst);
    push_str(&mut a, name);
    a
}

fn alias_core_fn(inst: u32, name: &str) -> Vec<u8> {
    let mut a = vec![0x00, 0x00, 0x01];
    push_u32(&mut a, inst);
    push_str(&mut a, name);
    a
}

fn alias_comp_fn(inst: u32, name: &str) -> Vec<u8> {
    let mut a = vec![0x01, 0x00];
    push_u32(&mut a, inst);
    push_str(&mut a, name);
    a
}

fn alias_comp_ty(inst: u32, name: &str) -> Vec<u8> {
    let mut a = vec![0x03, 0x00];
    push_u32(&mut a, inst);
    push_str(&mut a, name);
    a
}

fn import_inst(name: &str, ty_idx: u32) -> Vec<u8> {
    let mut imp = vec![0x00];
    push_str(&mut imp, name);
    imp.push(0x05);
    push_u32(&mut imp, ty_idx);
    imp
}

fn core_bag_env(mem_idx: Option<u32>, funcs: &[(&str, u32)]) -> Vec<u8> {
    let mut items = Vec::new();
    if let Some(m) = mem_idx {
        let mut mi = Vec::new();
        push_str(&mut mi, "memory");
        mi.push(0x02);
        push_u32(&mut mi, m);
        items.push(mi);
    }
    for &(name, idx) in funcs {
        let mut fi = Vec::new();
        push_str(&mut fi, name);
        fi.push(0x00);
        push_u32(&mut fi, idx);
        items.push(fi);
    }
    let mut out = vec![0x01];
    out.extend_from_slice(&encode_vec(&items));
    out
}

fn core_inst_mod_with_env(mod_idx: u32, env_core_inst: u32) -> Vec<u8> {
    let mut out = vec![0x00];
    push_u32(&mut out, mod_idx);
    out.push(0x01);
    push_str(&mut out, "env");
    out.push(0x12);
    push_u32(&mut out, env_core_inst);
    out
}

fn canon_lower(comp_fn: u32, opts: &[Vec<u8>]) -> Vec<u8> {
    let mut c = vec![0x01, 0x00];
    push_u32(&mut c, comp_fn);
    c.extend_from_slice(&encode_vec(opts));
    c
}

fn canon_lift(core_fn: u32, opts: &[Vec<u8>], comp_ty: u32) -> Vec<u8> {
    let mut c = vec![0x00, 0x00];
    push_u32(&mut c, core_fn);
    c.extend_from_slice(&encode_vec(opts));
    push_u32(&mut c, comp_ty);
    c
}

fn opt_mem(m: u32) -> Vec<u8> {
    let mut o = vec![0x03];
    push_u32(&mut o, m);
    o
}

fn opt_realloc(f: u32) -> Vec<u8> {
    let mut o = vec![0x04];
    push_u32(&mut o, f);
    o
}

fn opt_async() -> Vec<u8> {
    vec![0x06]
}

fn enc_fs_error_enum() -> Vec<u8> {
    enc_enum(&[
        "access",
        "would-block",
        "already",
        "bad-descriptor",
        "busy",
        "deadlock",
        "quota",
        "exist",
        "file-too-large",
        "illegal-byte-sequence",
        "in-progress",
        "interrupted",
        "invalid",
        "io",
        "is-directory",
        "loop",
        "too-many-links",
        "message-size",
        "name-too-long",
        "no-device",
        "no-entry",
        "no-lock",
        "insufficient-memory",
        "insufficient-space",
        "not-directory",
        "not-empty",
        "not-recoverable",
        "unsupported",
        "no-tty",
        "no-such-device",
        "overflow",
        "not-permitted",
        "pipe",
        "read-only",
        "invalid-seek",
        "text-file-busy",
        "cross-device",
    ])
}

fn enc_net_error_enum() -> Vec<u8> {
    enc_enum(&[
        "unknown",
        "access-denied",
        "not-supported",
        "invalid-argument",
        "out-of-memory",
        "timeout",
        "concurrency-conflict",
        "not-in-progress",
        "would-block",
        "invalid-state",
        "new-socket-limit",
        "address-not-bindable",
        "address-in-use",
        "remote-unreachable",
        "connection-refused",
        "connection-reset",
        "connection-aborted",
        "datagram-too-large",
        "name-unresolvable",
        "temporary-resolver-failure",
        "permanent-resolver-failure",
    ])
}

fn enc_http_error_variant(ib: &mut InstTypeBuilder) -> u32 {
    let opt_str = ib.ty(enc_option(Vt::Prim(COMP_STRING)));
    let opt_u16 = ib.ty(enc_option(Vt::Prim(COMP_U16)));
    let opt_u8 = ib.ty(enc_option(Vt::Prim(COMP_U8)));
    let opt_u32 = ib.ty(enc_option(Vt::Prim(COMP_U32)));
    let opt_u64 = ib.ty(enc_option(Vt::Prim(COMP_U64)));
    let dns_payload = ib.ty(enc_record(&[
        ("rcode", Vt::Idx(opt_str)),
        ("info-code", Vt::Idx(opt_u16)),
    ]));
    let tls_payload = ib.ty(enc_record(&[
        ("alert-id", Vt::Idx(opt_u8)),
        ("alert-message", Vt::Idx(opt_str)),
    ]));
    let field_size = ib.ty(enc_record(&[
        ("field-name", Vt::Idx(opt_str)),
        ("field-size", Vt::Idx(opt_u32)),
    ]));
    let opt_field_size = ib.ty(enc_option(Vt::Idx(field_size)));

    ib.ty(enc_variant(&[
        ("DNS-timeout", None),
        ("DNS-error", Some(Vt::Idx(dns_payload))),
        ("destination-not-found", None),
        ("destination-unavailable", None),
        ("destination-IP-prohibited", None),
        ("destination-IP-unroutable", None),
        ("connection-refused", None),
        ("connection-terminated", None),
        ("connection-timeout", None),
        ("connection-read-timeout", None),
        ("connection-write-timeout", None),
        ("connection-limit-reached", None),
        ("TLS-protocol-error", None),
        ("TLS-certificate-error", None),
        ("TLS-alert-received", Some(Vt::Idx(tls_payload))),
        ("HTTP-request-denied", None),
        ("HTTP-request-length-required", None),
        ("HTTP-request-body-size", Some(Vt::Idx(opt_u64))),
        ("HTTP-request-method-invalid", None),
        ("HTTP-request-URI-invalid", None),
        ("HTTP-request-URI-too-long", None),
        ("HTTP-request-header-section-size", Some(Vt::Idx(opt_u32))),
        ("HTTP-request-header-size", Some(Vt::Idx(opt_field_size))),
        ("HTTP-request-trailer-section-size", Some(Vt::Idx(opt_u32))),
        ("HTTP-request-trailer-size", Some(Vt::Idx(field_size))),
        ("HTTP-response-incomplete", None),
        ("HTTP-response-header-section-size", Some(Vt::Idx(opt_u32))),
        ("HTTP-response-header-size", Some(Vt::Idx(field_size))),
        ("HTTP-response-body-size", Some(Vt::Idx(opt_u64))),
        ("HTTP-response-trailer-section-size", Some(Vt::Idx(opt_u32))),
        ("HTTP-response-trailer-size", Some(Vt::Idx(field_size))),
        ("HTTP-response-transfer-coding", Some(Vt::Idx(opt_str))),
        ("HTTP-response-content-coding", Some(Vt::Idx(opt_str))),
        ("HTTP-response-timeout", None),
        ("HTTP-upgrade-failed", None),
        ("HTTP-protocol-error", None),
        ("loop-detected", None),
        ("configuration-error", None),
        ("internal-error", Some(Vt::Idx(opt_str))),
    ]))
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn fresh_temp_dir(label: &str) -> PathBuf {
    let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "wtime-wasi-p3-test-{}-{}-{id}",
        std::process::id(),
        label
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// =============================================================================
// 1. WASI 0.3 Clocks (`monotonic-clock` & `wall-clock`) — Concurrent Multiplexing
// =============================================================================

fn build_clocks_p3_component() -> Vec<u8> {
    let mem_mod = build_mem_realloc_module(1, 4096);

    let mut core = CoreMod::new();
    core.imp_mem("env", "memory", 1);
    let ty_void_i64 = core.ty(&[], &[CORE_I64]);
    let ty_i64_i32 = core.ty(&[CORE_I64], &[CORE_I32]);
    let ty_i32_void = core.ty(&[CORE_I32], &[]);
    let ty_i64_void = core.ty(&[CORE_I64], &[]);

    let f_mono_now = core.imp_fn("env", "mono_now", ty_void_i64);
    let f_mono_res = core.imp_fn("env", "mono_res", ty_void_i64);
    let f_wait_for = core.imp_fn("env", "wait_for", ty_i64_i32);
    let f_wait_until = core.imp_fn("env", "wait_until", ty_i64_i32);
    let f_wall_now = core.imp_fn("env", "wall_now", ty_i32_void);
    let f_wall_res = core.imp_fn("env", "wall_res", ty_i32_void);
    let f_task_ret = core.imp_fn("env", "task_ret_u64", ty_i64_void);

    // sleep_and_check(how_long: i64) -> task.return(elapsed_ns)
    // Also queries wall-clock::now, wall-clock::get-resolution, and monotonic::get-resolution
    // (trapping if any are nonsensical).
    let mut b_for = Vec::new();
    // Call mono_res -> drop (ensure > 0)
    call(&mut b_for, f_mono_res);
    i64_const(&mut b_for, 0);
    b_for.push(0x51); // i64.eq
    b_for.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]); // if == 0 { unreachable }
    // Call wall_now(retptr=64) -> verify seconds > 0 and nanos < 1_000_000_000
    i32_const(&mut b_for, 64);
    call(&mut b_for, f_wall_now);
    i32_const(&mut b_for, 64);
    i64_load(&mut b_for, 0);
    i64_const(&mut b_for, 0);
    b_for.push(0x51);
    b_for.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    i32_const(&mut b_for, 64);
    i32_load(&mut b_for, 8);
    i32_const(&mut b_for, 1_000_000_000);
    b_for.push(0x4f); // i32.ge_u
    b_for.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    // Call wall_res(retptr=80)
    i32_const(&mut b_for, 80);
    call(&mut b_for, f_wall_res);
    // t0 = mono_now()
    call(&mut b_for, f_mono_now);
    local_set(&mut b_for, 1);
    // wait_for(how_long)
    local_get(&mut b_for, 0);
    call(&mut b_for, f_wait_for);
    b_for.push(0x1a); // drop subtask status
    // t1 = mono_now(); task_ret_u64(t1 - t0)
    call(&mut b_for, f_mono_now);
    local_get(&mut b_for, 1);
    b_for.push(0x7d); // i64.sub
    call(&mut b_for, f_task_ret);
    b_for.push(0x0b);
    let f_run_for = core.func(ty_i64_void, &[(1, CORE_I64)], b_for);
    core.exp_fn("run_wait_for", f_run_for);

    // run_wait_until(delta_ns: i64) -> task.return(elapsed_ns)
    let mut b_until = Vec::new();
    call(&mut b_until, f_mono_now);
    local_tee(&mut b_until, 1); // t0
    local_get(&mut b_until, 0); // delta
    b_until.push(0x7c); // i64.add -> deadline
    call(&mut b_until, f_wait_until);
    b_until.push(0x1a);
    call(&mut b_until, f_mono_now);
    local_get(&mut b_until, 1);
    b_until.push(0x7d);
    call(&mut b_until, f_task_ret);
    b_until.push(0x0b);
    let f_run_until = core.func(ty_i64_void, &[(1, CORE_I64)], b_until);
    core.exp_fn("run_wait_until", f_run_until);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod);
    push_section(&mut comp, 1, &core.finish());
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));
    push_section(
        &mut comp,
        6,
        &encode_vec(&[alias_core_mem(0, "memory"), alias_core_fn(0, "realloc")]),
    );

    // Types:
    // 0: monotonic-clock instance
    let mut ib_mono = InstTypeBuilder::new();
    let t_now = ib_mono.ty(enc_func_ty(false, &[], Some(Vt::Prim(COMP_U64))));
    let t_wf = ib_mono.ty(enc_func_ty(true, &[("how-long", Vt::Prim(COMP_U64))], None));
    let t_wu = ib_mono.ty(enc_func_ty(true, &[("when", Vt::Prim(COMP_U64))], None));
    ib_mono.export_func("now", t_now);
    ib_mono.export_func("get-resolution", t_now);
    ib_mono.export_func("wait-for", t_wf);
    ib_mono.export_func("wait-until", t_wu);
    let ty_mono_inst = ib_mono.finish();

    // 1: wall-clock instance
    let mut ib_wall = InstTypeBuilder::new();
    let t_dt = ib_wall.ty(enc_record(&[
        ("seconds", Vt::Prim(COMP_U64)),
        ("nanoseconds", Vt::Prim(COMP_U32)),
    ]));
    let t_dt_exp = ib_wall.export_eq_type("datetime", t_dt);
    let t_wall_fn = ib_wall.ty(enc_func_ty(false, &[], Some(Vt::Idx(t_dt_exp))));
    ib_wall.export_func("now", t_wall_fn);
    ib_wall.export_func("get-resolution", t_wall_fn);
    let ty_wall_inst = ib_wall.finish();

    // 2: exported async func(ns: u64) -> u64
    let ty_exp = enc_func_ty(
        true,
        &[("ns", Vt::Prim(COMP_U64))],
        Some(Vt::Prim(COMP_U64)),
    );

    push_section(
        &mut comp,
        7,
        &encode_vec(&[ty_mono_inst, ty_wall_inst, ty_exp]),
    );

    push_section(
        &mut comp,
        10,
        &encode_vec(&[
            import_inst(WASI_P3_CLOCKS_MONOTONIC, 0),
            import_inst(WASI_P3_CLOCKS_WALL, 1),
        ]),
    );

    push_section(
        &mut comp,
        6,
        &encode_vec(&[
            alias_comp_fn(0, "now"),
            alias_comp_fn(0, "get-resolution"),
            alias_comp_fn(0, "wait-for"),
            alias_comp_fn(0, "wait-until"),
            alias_comp_fn(1, "now"),
            alias_comp_fn(1, "get-resolution"),
        ]),
    );

    // Core funcs: 0=realloc, 1..=6=lowered imports, 7=task.return u64
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            canon_lower(0, &[]),
            canon_lower(1, &[]),
            canon_lower(2, &[opt_mem(0), opt_async()]),
            canon_lower(3, &[opt_mem(0), opt_async()]),
            canon_lower(4, &[opt_mem(0)]),
            canon_lower(5, &[opt_mem(0)]),
            vec![0x09, 0x00, COMP_U64, 0x00],
        ]),
    );

    let env = core_bag_env(
        Some(0),
        &[
            ("mono_now", 1),
            ("mono_res", 2),
            ("wait_for", 3),
            ("wait_until", 4),
            ("wall_now", 5),
            ("wall_res", 6),
            ("task_ret_u64", 7),
        ],
    );
    push_section(
        &mut comp,
        2,
        &encode_vec(&[env, core_inst_mod_with_env(1, 1)]),
    );

    push_section(
        &mut comp,
        6,
        &encode_vec(&[
            alias_core_fn(2, "run_wait_for"),
            alias_core_fn(2, "run_wait_until"),
        ]),
    );

    // Lift core funcs 8, 9 as type 2 -> comp funcs 6, 7
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            canon_lift(8, &[opt_mem(0), opt_async()], 2),
            canon_lift(9, &[opt_mem(0), opt_async()], 2),
        ]),
    );

    let mut exps = Vec::new();
    for &(n, idx) in &[("run-wait-for", 6u32), ("run-wait-until", 7u32)] {
        let mut e = vec![0x00];
        push_str(&mut e, n);
        e.push(0x01);
        push_u32(&mut e, idx);
        e.push(0x00);
        exps.push(e);
    }
    push_section(&mut comp, 11, &encode_vec(&exps));
    comp
}

#[test]
fn wasi_p3_clocks_multiplex_concurrent_async_timers_on_single_reactor_thread() {
    let engine = Engine::new(&Config::new()).expect("engine");
    let comp_bytes = build_clocks_p3_component();
    let component = NativeComponent::from_binary(&engine, &comp_bytes).expect("compile clocks");

    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p3_to_linker(&mut linker, |ctx| ctx).expect("add wasi p3");

    let mut stores: Vec<Store<WasiHostCtx>> = (0..6)
        .map(|_| Store::new(&engine, WasiHostCtxBuilder::new().build()))
        .collect();
    let insts: Vec<_> = stores
        .iter_mut()
        .map(|s| {
            linker
                .instantiate(&mut *s, &component)
                .expect("instantiate")
        })
        .collect();

    let sleep_ns = 40_000_000u64; // 40ms each -> 240ms sequential, ~40-80ms concurrent
    let start = Instant::now();
    let rt = AsyncComponentRuntime::new();
    let futs: Vec<_> = stores
        .iter_mut()
        .zip(insts.iter())
        .enumerate()
        .map(|(i, (store, inst))| {
            let fn_name = if i == 5 {
                "run-wait-until"
            } else {
                "run-wait-for"
            };
            Box::pin(inst.call_async(store, fn_name, &[ComponentVal::U64(sleep_ns)]))
                as std::pin::Pin<
                    Box<
                        dyn std::future::Future<
                                Output = wtime_component_host::Result<Option<ComponentVal>>,
                            >,
                    >,
                >
        })
        .collect();
    let results = rt.run_concurrent(futs);
    let wall = start.elapsed();

    for (i, res) in results.into_iter().enumerate() {
        let Some(ComponentVal::U64(elapsed_ns)) = res.expect("clock call succeeded") else {
            panic!("expected u64 elapsed for task {i}");
        };
        assert!(
            elapsed_ns >= 30_000_000,
            "task {i} slept only {elapsed_ns}ns (< 30ms)"
        );
    }
    assert!(
        wall < Duration::from_millis(210),
        "6x 40ms timers took {wall:?} — did not multiplex concurrently on single OsReactor thread!"
    );
}

// =============================================================================
// 2. WASI 0.3 CLI (`stdin`/`stdout`/`stderr` streams, `environment`, `exit`)
// =============================================================================

fn build_cli_p3_component() -> Vec<u8> {
    let mem_mod = build_mem_realloc_module(2, 8192);
    let mut core = CoreMod::new();
    core.imp_mem("env", "memory", 1);

    let ty_v_i64 = core.ty(&[], &[CORE_I64]);
    let ty_i32_v = core.ty(&[CORE_I32], &[]);
    let ty_i32_i32 = core.ty(&[CORE_I32], &[CORE_I32]);
    let ty_2i32_i32 = core.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_3i32_i32 = core.ty(&[CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_v_v = core.ty(&[], &[]);

    let f_stdin_read = core.imp_fn("env", "stdin_read", ty_i32_v);
    let f_stdout_write = core.imp_fn("env", "stdout_write", ty_2i32_i32);
    let f_stderr_write = core.imp_fn("env", "stderr_write", ty_2i32_i32);
    let f_get_env = core.imp_fn("env", "get_env", ty_i32_v);
    let f_get_args = core.imp_fn("env", "get_args", ty_i32_v);
    let f_get_cwd = core.imp_fn("env", "get_cwd", ty_i32_v);
    let f_exit_code = core.imp_fn("env", "exit_code", ty_i32_v);
    let f_s_new = core.imp_fn("env", "s_new", ty_v_i64);
    let f_s_read = core.imp_fn("env", "s_read", ty_3i32_i32);
    let f_s_write = core.imp_fn("env", "s_write", ty_3i32_i32);
    let f_s_drop_r = core.imp_fn("env", "s_drop_r", ty_i32_v);
    let f_s_drop_w = core.imp_fn("env", "s_drop_w", ty_i32_v);
    let f_f_read = core.imp_fn("env", "f_read", ty_2i32_i32);
    let f_f_drop_r = core.imp_fn("env", "f_drop_r", ty_i32_v);
    let f_task_ret_u32 = core.imp_fn("env", "task_ret_u32", ty_i32_v);
    let f_task_ret_res = core.imp_fn("env", "task_ret_res", ty_i32_v);

    // Static prefixes in linear memory:
    // 1024: "ECHO:" (5 bytes, followed by up to 64 stdin bytes at 1029..1093)
    // 1200: "ERR:ok" (6 bytes)
    core.data(1024, b"ECHO:");
    core.data(1200, b"ERR:ok");

    // echo_cli() -> task.return(args_len * 100 + env_len * 10 + cwd_is_none)
    // locals: 0=sr(i32), 1=fr(i32), 2=n(i32), 3=pair(i64), 4=out_r(i32), 5=out_w(i32), 6=code(i32)
    let mut b = Vec::new();
    // stdin_read(retptr=64) -> [64]=sr, [68]=fr
    i32_const(&mut b, 64);
    call(&mut b, f_stdin_read);
    i32_const(&mut b, 64);
    i32_load(&mut b, 0);
    local_set(&mut b, 0);
    i32_const(&mut b, 64);
    i32_load(&mut b, 4);
    local_set(&mut b, 1);

    // Read stdin bytes into 1029 (right after "ECHO:" at 1024..1029), max 64 bytes
    local_get(&mut b, 0);
    i32_const(&mut b, 1029);
    i32_const(&mut b, 64);
    call(&mut b, f_s_read);
    i32_const(&mut b, 4);
    b.push(0x76); // i32.shr_u -> count
    local_set(&mut b, 2);
    // Drop stdin readable stream
    local_get(&mut b, 0);
    call(&mut b, f_s_drop_r);
    // Read completion future into [80] and verify Ok (discriminant 0)
    local_get(&mut b, 1);
    i32_const(&mut b, 80);
    call(&mut b, f_f_read);
    b.push(0x1a);
    local_get(&mut b, 1);
    call(&mut b, f_f_drop_r);
    i32_const(&mut b, 80);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]); // trap if Err

    // Create stdout stream<u8>, write 5 + n bytes starting at 1024, drop writable, call stdout.write-via-stream
    call(&mut b, f_s_new);
    local_tee(&mut b, 3);
    b.push(0xa7);
    local_set(&mut b, 4);
    local_get(&mut b, 3);
    i64_const(&mut b, 32);
    b.push(0x88);
    b.push(0xa7);
    local_set(&mut b, 5);
    local_get(&mut b, 5);
    i32_const(&mut b, 1024);
    local_get(&mut b, 2);
    i32_const(&mut b, 5);
    b.push(0x6a);
    call(&mut b, f_s_write);
    b.push(0x1a);
    local_get(&mut b, 5);
    call(&mut b, f_s_drop_w);
    local_get(&mut b, 4);
    i32_const(&mut b, 96);
    call(&mut b, f_stdout_write);
    b.push(0x1a);
    i32_const(&mut b, 96);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // Create stderr stream<u8>, write "ERR:ok" (6 bytes at 1200), drop writable, call stderr.write-via-stream
    call(&mut b, f_s_new);
    local_tee(&mut b, 3);
    b.push(0xa7);
    local_set(&mut b, 4);
    local_get(&mut b, 3);
    i64_const(&mut b, 32);
    b.push(0x88);
    b.push(0xa7);
    local_set(&mut b, 5);
    local_get(&mut b, 5);
    i32_const(&mut b, 1200);
    i32_const(&mut b, 6);
    call(&mut b, f_s_write);
    b.push(0x1a);
    local_get(&mut b, 5);
    call(&mut b, f_s_drop_w);
    local_get(&mut b, 4);
    i32_const(&mut b, 112);
    call(&mut b, f_stderr_write);
    b.push(0x1a);

    // Query args -> [128]=(ptr, len), env -> [144]=(ptr, len), cwd -> [160]=(tag, ...)
    i32_const(&mut b, 128);
    call(&mut b, f_get_args);
    i32_const(&mut b, 144);
    call(&mut b, f_get_env);
    i32_const(&mut b, 160);
    call(&mut b, f_get_cwd);

    // score = args_len * 100 + env_len * 10 + (cwd_tag == 0 ? 1 : 0)
    i32_const(&mut b, 128);
    i32_load(&mut b, 4);
    i32_const(&mut b, 100);
    b.push(0x6c);
    i32_const(&mut b, 144);
    i32_load(&mut b, 4);
    i32_const(&mut b, 10);
    b.push(0x6c);
    b.push(0x6a);
    i32_const(&mut b, 160);
    i32_load8_u(&mut b, 0);
    b.push(0x45); // i32.eqz
    b.push(0x6a);
    call(&mut b, f_task_ret_u32);
    b.push(0x0b);

    let f_echo = core.func(ty_v_v, &[(3, CORE_I32), (1, CORE_I64), (3, CORE_I32)], b);
    core.exp_fn("echo_cli", f_echo);

    // run_exit() -> calls exit_with_code(42); never returns normally (falls back to task_ret_res(0))
    let mut b_exit = Vec::new();
    i32_const(&mut b_exit, 42);
    call(&mut b_exit, f_exit_code);
    i32_const(&mut b_exit, 0);
    call(&mut b_exit, f_task_ret_res);
    b_exit.push(0x0b);
    let f_run_exit = core.func(ty_v_v, &[], b_exit);
    core.exp_fn("run_exit", f_run_exit);

    let _ = ty_i32_i32;

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod);
    push_section(&mut comp, 1, &core.finish());
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));
    push_section(
        &mut comp,
        6,
        &encode_vec(&[alias_core_mem(0, "memory"), alias_core_fn(0, "realloc")]),
    );

    // Top-level component types:
    // 0: cli error-code enum
    let ty_cli_err = enc_enum(&["io", "illegal-byte-sequence", "pipe"]);
    // 1: stream<u8>
    let ty_stream_u8 = enc_stream(Some(Vt::Prim(COMP_U8)));
    // 2: result<_, cli_err>
    let ty_res_cli = enc_result(None, Some(Vt::Idx(0)));
    // 3: future<result<_, cli_err>>
    let ty_fut_cli = enc_future(Some(Vt::Idx(2)));

    // 4: stdin instance
    let mut ib_in = InstTypeBuilder::new();
    let ti_s = ib_in.alias_outer_ty(1);
    let ti_f = ib_in.alias_outer_ty(3);
    let ti_tup = ib_in.ty(enc_tuple(&[Vt::Idx(ti_s), Vt::Idx(ti_f)]));
    let ti_fn = ib_in.ty(enc_func_ty(false, &[], Some(Vt::Idx(ti_tup))));
    ib_in.export_func("read-via-stream", ti_fn);
    let ty_stdin_inst = ib_in.finish();

    // 5: stdout/stderr instance
    let mut ib_out = InstTypeBuilder::new();
    let to_s = ib_out.alias_outer_ty(1);
    let to_r = ib_out.alias_outer_ty(2);
    let to_fn = ib_out.ty(enc_func_ty(
        true,
        &[("data", Vt::Idx(to_s))],
        Some(Vt::Idx(to_r)),
    ));
    ib_out.export_func("write-via-stream", to_fn);
    let ty_out_inst = ib_out.finish();

    // 6: environment instance
    let mut ib_env = InstTypeBuilder::new();
    let te_pair = ib_env.ty(enc_tuple(&[Vt::Prim(COMP_STRING), Vt::Prim(COMP_STRING)]));
    let te_lpair = ib_env.ty(enc_list(Vt::Idx(te_pair)));
    let te_lstr = ib_env.ty(enc_list(Vt::Prim(COMP_STRING)));
    let te_ostr = ib_env.ty(enc_option(Vt::Prim(COMP_STRING)));
    let te_f_env = ib_env.ty(enc_func_ty(false, &[], Some(Vt::Idx(te_lpair))));
    let te_f_args = ib_env.ty(enc_func_ty(false, &[], Some(Vt::Idx(te_lstr))));
    let te_f_cwd = ib_env.ty(enc_func_ty(false, &[], Some(Vt::Idx(te_ostr))));
    ib_env.export_func("get-environment", te_f_env);
    ib_env.export_func("get-arguments", te_f_args);
    ib_env.export_func("get-initial-cwd", te_f_cwd);
    let ty_env_inst = ib_env.finish();

    // 7: exit instance
    let mut ib_exit = InstTypeBuilder::new();
    let tx_fn = ib_exit.ty(enc_func_ty(
        false,
        &[("status-code", Vt::Prim(COMP_U8))],
        None,
    ));
    ib_exit.export_func("exit-with-code", tx_fn);
    let ty_exit_inst = ib_exit.finish();

    // 8: async func() -> u32
    let ty_echo_exp = enc_func_ty(true, &[], Some(Vt::Prim(COMP_U32)));
    // 9: result<_, _>
    let ty_res_unit = enc_result(None, None);
    // 10: async func() -> result<_, _>
    let ty_run_exp = enc_func_ty(true, &[], Some(Vt::Idx(9)));

    push_section(
        &mut comp,
        7,
        &encode_vec(&[
            ty_cli_err,
            ty_stream_u8,
            ty_res_cli,
            ty_fut_cli,
            ty_stdin_inst,
            ty_out_inst.clone(),
            ty_env_inst,
            ty_exit_inst,
            ty_echo_exp,
            ty_res_unit,
            ty_run_exp,
        ]),
    );

    // Import instances 0..=4
    push_section(
        &mut comp,
        10,
        &encode_vec(&[
            import_inst(WASI_P3_CLI_STDIN, 4),
            import_inst(WASI_P3_CLI_STDOUT, 5),
            import_inst(WASI_P3_CLI_STDERR, 5),
            import_inst(WASI_P3_CLI_ENVIRONMENT, 6),
            import_inst(WASI_P3_CLI_EXIT, 7),
        ]),
    );

    // Alias comp funcs 0..=6
    push_section(
        &mut comp,
        6,
        &encode_vec(&[
            alias_comp_fn(0, "read-via-stream"),
            alias_comp_fn(1, "write-via-stream"),
            alias_comp_fn(2, "write-via-stream"),
            alias_comp_fn(3, "get-environment"),
            alias_comp_fn(3, "get-arguments"),
            alias_comp_fn(3, "get-initial-cwd"),
            alias_comp_fn(4, "exit-with-code"),
        ]),
    );

    // Core funcs: 0=realloc, 1..=7=lowered imports, 8..=14=async builtins, 15..=16=task.return
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            canon_lower(0, &[opt_mem(0)]),
            canon_lower(1, &[opt_mem(0), opt_async()]),
            canon_lower(2, &[opt_mem(0), opt_async()]),
            canon_lower(3, &[opt_mem(0), opt_realloc(0)]),
            canon_lower(4, &[opt_mem(0), opt_realloc(0)]),
            canon_lower(5, &[opt_mem(0), opt_realloc(0)]),
            canon_lower(6, &[]),
            vec![0x0e, 0x01],                   // 8: stream.new (type 1)
            vec![0x0f, 0x01, 0x01, 0x03, 0x00], // 9: stream.read (type 1, mem 0)
            vec![0x10, 0x01, 0x01, 0x03, 0x00], // 10: stream.write (type 1, mem 0)
            vec![0x13, 0x01],                   // 11: stream.drop-readable (type 1)
            vec![0x14, 0x01],                   // 12: stream.drop-writable (type 1)
            vec![0x16, 0x03, 0x01, 0x03, 0x00], // 13: future.read (type 3, mem 0)
            vec![0x1a, 0x03],                   // 14: future.drop-readable (type 3)
            vec![0x09, 0x00, COMP_U32, 0x00],   // 15: task.return u32
            vec![0x09, 0x00, 0x09, 0x00],       // 16: task.return result<_, _> (type 9)
        ]),
    );

    let env = core_bag_env(
        Some(0),
        &[
            ("stdin_read", 1),
            ("stdout_write", 2),
            ("stderr_write", 3),
            ("get_env", 4),
            ("get_args", 5),
            ("get_cwd", 6),
            ("exit_code", 7),
            ("s_new", 8),
            ("s_read", 9),
            ("s_write", 10),
            ("s_drop_r", 11),
            ("s_drop_w", 12),
            ("f_read", 13),
            ("f_drop_r", 14),
            ("task_ret_u32", 15),
            ("task_ret_res", 16),
        ],
    );
    push_section(
        &mut comp,
        2,
        &encode_vec(&[env, core_inst_mod_with_env(1, 1)]),
    );

    push_section(
        &mut comp,
        6,
        &encode_vec(&[alias_core_fn(2, "echo_cli"), alias_core_fn(2, "run_exit")]),
    );

    // Lift core funcs 17, 18 -> comp funcs 7, 8
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            canon_lift(17, &[opt_mem(0), opt_async()], 8),
            canon_lift(18, &[opt_mem(0), opt_async()], 10),
        ]),
    );

    // Component instance 5 (FromExports): wasi:cli/run@0.3.0 { run -> comp func 8 }
    let mut run_item = vec![0x00];
    push_str(&mut run_item, "run");
    run_item.extend_from_slice(&[0x01, 0x08]);
    let mut run_inst = vec![0x01];
    run_inst.extend_from_slice(&encode_vec(&[run_item]));
    push_section(&mut comp, 5, &encode_vec(&[run_inst]));

    let mut exp0 = vec![0x00];
    push_str(&mut exp0, "echo-cli");
    exp0.extend_from_slice(&[0x01, 0x07, 0x00]);
    let mut exp1 = vec![0x00];
    push_str(&mut exp1, WASI_P3_CLI_RUN);
    exp1.extend_from_slice(&[0x05, 0x05, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[exp0, exp1]));
    comp
}

#[test]
fn wasi_p3_cli_streams_env_args_and_exit_end_to_end() {
    let engine = Engine::new(&Config::new()).expect("engine");
    let component =
        NativeComponent::from_binary(&engine, &build_cli_p3_component()).expect("compile cli");
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p3_to_linker(&mut linker, |ctx| ctx).expect("add wasi p3");

    let mut builder = WasiHostCtxBuilder::new();
    builder
        .args(["prog", "--v3", "go"])
        .envs([("MODE", "p3"), ("TRACE", "1")])
        .stdin_bytes(b"hello-p3-stdin".to_vec());
    let mut store = Store::new(&engine, builder.build());
    let inst = linker
        .instantiate(&mut store, &component)
        .expect("instantiate cli");

    let rt = AsyncComponentRuntime::new();
    let score = rt
        .block_on(inst.call_async(&mut store, "echo-cli", &[]))
        .expect("echo-cli");
    // 3 args * 100 + 2 envs * 10 + 1 (cwd is None) = 321
    assert_eq!(score, Some(ComponentVal::U32(321)));
    assert_eq!(store.data().stdout_string(), "ECHO:hello-p3-stdin");
    assert_eq!(store.data().stderr_string(), "ERR:ok");
    assert_eq!(inst.async_state().lock().unwrap().live_handles(), 0);
    assert_eq!(inst.async_state().lock().unwrap().buffered_items(), 0);

    // Exercise `wasi:cli/exit@0.3.0::exit-with-code(42)` through `run_wasi_p3_command_async`
    let code = rt
        .block_on(run_wasi_p3_command_async(&mut store, &inst, |ctx| ctx))
        .expect("run_wasi_p3_command_async");
    assert_eq!(code, 42);
}

// =============================================================================
// 3. WASI 0.3 Random (`random`, `insecure`, `insecure-seed`) & Store Isolation
// =============================================================================

fn build_random_p3_component() -> Vec<u8> {
    let mem_mod = build_mem_realloc_module(1, 4096);
    let mut core = CoreMod::new();
    core.imp_mem("env", "memory", 1);

    let ty_i64_i32_v = core.ty(&[CORE_I64, CORE_I32], &[]);
    let ty_v_i64 = core.ty(&[], &[CORE_I64]);
    let ty_i32_v = core.ty(&[CORE_I32], &[]);
    let ty_v_i64_exp = core.ty(&[], &[CORE_I64]);

    let f_rand_bytes = core.imp_fn("env", "rand_bytes", ty_i64_i32_v);
    let f_rand_u64 = core.imp_fn("env", "rand_u64", ty_v_i64);
    let f_insec_bytes = core.imp_fn("env", "insec_bytes", ty_i64_i32_v);
    let f_insec_u64 = core.imp_fn("env", "insec_u64", ty_v_i64);
    let f_insec_seed = core.imp_fn("env", "insec_seed", ty_i32_v);

    // check_random() -> i64 (returns xor of seed0, seed1, rand_u64, insec_u64; traps if seed changes)
    let mut b = Vec::new();
    // rand_bytes(16, retptr=64) -> verify len == 16
    i64_const(&mut b, 16);
    i32_const(&mut b, 64);
    call(&mut b, f_rand_bytes);
    i32_const(&mut b, 64);
    i32_load(&mut b, 4);
    i32_const(&mut b, 16);
    b.push(0x47); // i32.ne
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // insec_bytes(32, retptr=80) -> verify len == 32
    i64_const(&mut b, 32);
    i32_const(&mut b, 80);
    call(&mut b, f_insec_bytes);
    i32_const(&mut b, 80);
    i32_load(&mut b, 4);
    i32_const(&mut b, 32);
    b.push(0x47);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // Call insec_seed twice: [96..112] and [112..128], assert identical!
    i32_const(&mut b, 96);
    call(&mut b, f_insec_seed);
    i32_const(&mut b, 112);
    call(&mut b, f_insec_seed);
    i32_const(&mut b, 96);
    i64_load(&mut b, 0);
    i32_const(&mut b, 112);
    i64_load(&mut b, 0);
    b.push(0x52); // i64.ne
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    i32_const(&mut b, 96);
    i64_load(&mut b, 8);
    i32_const(&mut b, 112);
    i64_load(&mut b, 8);
    b.push(0x52);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // Return seed0 ^ rand_u64() ^ insec_u64()
    i32_const(&mut b, 96);
    i64_load(&mut b, 0);
    call(&mut b, f_rand_u64);
    b.push(0x85); // i64.xor
    call(&mut b, f_insec_u64);
    b.push(0x85);
    b.push(0x0b);
    let f_check = core.func(ty_v_i64_exp, &[], b);
    core.exp_fn("check_random", f_check);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod);
    push_section(&mut comp, 1, &core.finish());
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));
    push_section(
        &mut comp,
        6,
        &encode_vec(&[alias_core_mem(0, "memory"), alias_core_fn(0, "realloc")]),
    );

    let mut ib_r = InstTypeBuilder::new();
    let tr_list = ib_r.ty(enc_list(Vt::Prim(COMP_U8)));
    let tr_bytes = ib_r.ty(enc_func_ty(
        false,
        &[("len", Vt::Prim(COMP_U64))],
        Some(Vt::Idx(tr_list)),
    ));
    let tr_u64 = ib_r.ty(enc_func_ty(false, &[], Some(Vt::Prim(COMP_U64))));
    ib_r.export_func("get-random-bytes", tr_bytes);
    ib_r.export_func("get-random-u64", tr_u64);

    let mut ib_i = InstTypeBuilder::new();
    let ti_list = ib_i.ty(enc_list(Vt::Prim(COMP_U8)));
    let ti_bytes = ib_i.ty(enc_func_ty(
        false,
        &[("len", Vt::Prim(COMP_U64))],
        Some(Vt::Idx(ti_list)),
    ));
    let ti_u64 = ib_i.ty(enc_func_ty(false, &[], Some(Vt::Prim(COMP_U64))));
    ib_i.export_func("get-insecure-random-bytes", ti_bytes);
    ib_i.export_func("get-insecure-random-u64", ti_u64);

    let mut ib_s = InstTypeBuilder::new();
    let ts_pair = ib_s.ty(enc_tuple(&[Vt::Prim(COMP_U64), Vt::Prim(COMP_U64)]));
    let ts_fn = ib_s.ty(enc_func_ty(false, &[], Some(Vt::Idx(ts_pair))));
    ib_s.export_func("get-insecure-seed", ts_fn);

    let ty_exp = enc_func_ty(false, &[], Some(Vt::Prim(COMP_U64)));
    push_section(
        &mut comp,
        7,
        &encode_vec(&[ib_r.finish(), ib_i.finish(), ib_s.finish(), ty_exp]),
    );

    push_section(
        &mut comp,
        10,
        &encode_vec(&[
            import_inst(WASI_P3_RANDOM, 0),
            import_inst(WASI_P3_RANDOM_INSECURE, 1),
            import_inst(WASI_P3_RANDOM_INSECURE_SEED, 2),
        ]),
    );

    push_section(
        &mut comp,
        6,
        &encode_vec(&[
            alias_comp_fn(0, "get-random-bytes"),
            alias_comp_fn(0, "get-random-u64"),
            alias_comp_fn(1, "get-insecure-random-bytes"),
            alias_comp_fn(1, "get-insecure-random-u64"),
            alias_comp_fn(2, "get-insecure-seed"),
        ]),
    );

    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            canon_lower(0, &[opt_mem(0), opt_realloc(0)]),
            canon_lower(1, &[]),
            canon_lower(2, &[opt_mem(0), opt_realloc(0)]),
            canon_lower(3, &[]),
            canon_lower(4, &[opt_mem(0)]),
        ]),
    );

    let env = core_bag_env(
        Some(0),
        &[
            ("rand_bytes", 1),
            ("rand_u64", 2),
            ("insec_bytes", 3),
            ("insec_u64", 4),
            ("insec_seed", 5),
        ],
    );
    push_section(
        &mut comp,
        2,
        &encode_vec(&[env, core_inst_mod_with_env(1, 1)]),
    );
    push_section(
        &mut comp,
        6,
        &encode_vec(&[alias_core_fn(2, "check_random")]),
    );
    push_section(&mut comp, 8, &encode_vec(&[canon_lift(6, &[], 3)]));

    let mut exp = vec![0x00];
    push_str(&mut exp, "check-random");
    exp.extend_from_slice(&[0x01, 0x05, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[exp]));
    comp
}

#[test]
fn wasi_p3_random_and_per_store_insecure_isolation() {
    let engine = Engine::new(&Config::new()).expect("engine");
    let component = NativeComponent::from_binary(&engine, &build_random_p3_component())
        .expect("compile random");
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p3_to_linker(&mut linker, |ctx| ctx).expect("add wasi p3");

    let mut b1 = WasiHostCtxBuilder::new();
    b1.deterministic_random(0x1111_2222_3333_4444);
    let mut s1 = Store::new(&engine, b1.build());
    let i1 = linker.instantiate(&mut s1, &component).expect("inst 1");

    let mut b2 = WasiHostCtxBuilder::new();
    b2.deterministic_random(0x9999_aaaa_bbbb_cccc);
    let mut s2 = Store::new(&engine, b2.build());
    let i2 = linker.instantiate(&mut s2, &component).expect("inst 2");

    let v1 = i1.call(&mut s1, "check-random", &[]).expect("store 1");
    let v2 = i2.call(&mut s2, "check-random", &[]).expect("store 2");
    assert_ne!(
        v1, v2,
        "independent Stores sharing one linker must have isolated random/insecure seeds"
    );
}

// =============================================================================
// 4. WASI 0.3 Filesystem (Confined Streams, Directory Stream, Escape Rejection)
// =============================================================================

fn build_filesystem_p3_component() -> Vec<u8> {
    let mem_mod = build_mem_realloc_module(2, 16_384);
    let mut core = CoreMod::new();
    core.imp_mem("env", "memory", 1);

    let ty_v_i64 = core.ty(&[], &[CORE_I64]);
    let ty_i32_v = core.ty(&[CORE_I32], &[]);
    let ty_2i32_i32 = core.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_i32_i64_i32_v = core.ty(&[CORE_I32, CORE_I64, CORE_I32], &[]);
    let ty_2i32_i64_i32_i32 = core.ty(&[CORE_I32, CORE_I32, CORE_I64, CORE_I32], &[CORE_I32]);
    let ty_4i32_i32 = core.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_3i32_i32 = core.ty(&[CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_2i32_v = core.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_v_v = core.ty(&[], &[]);

    let f_get_dirs = core.imp_fn("env", "get_dirs", ty_i32_v);
    let f_open_at = core.imp_fn("env", "open_at", ty_2i32_i32); // spilled params (> 4) + retptr -> i32
    let f_stat = core.imp_fn("env", "stat", ty_2i32_i32);
    let f_mkdir = core.imp_fn("env", "mkdir", ty_4i32_i32);
    let f_unlink = core.imp_fn("env", "unlink", ty_4i32_i32);
    let f_rmdir = core.imp_fn("env", "rmdir", ty_4i32_i32);
    let f_write_stream = core.imp_fn("env", "write_stream", ty_2i32_i64_i32_i32);
    let f_read_stream = core.imp_fn("env", "read_stream", ty_i32_i64_i32_v);
    let f_read_dir = core.imp_fn("env", "read_dir", ty_2i32_v);
    let f_desc_drop = core.imp_fn("env", "desc_drop", ty_i32_v);
    let f_su8_new = core.imp_fn("env", "su8_new", ty_v_i64);
    let f_su8_write = core.imp_fn("env", "su8_write", ty_3i32_i32);
    let f_su8_read = core.imp_fn("env", "su8_read", ty_3i32_i32);
    let f_su8_drop_r = core.imp_fn("env", "su8_drop_r", ty_i32_v);
    let f_su8_drop_w = core.imp_fn("env", "su8_drop_w", ty_i32_v);
    let f_sdir_read = core.imp_fn("env", "sdir_read", ty_3i32_i32);
    let f_sdir_drop_r = core.imp_fn("env", "sdir_drop_r", ty_i32_v);
    let f_f_read = core.imp_fn("env", "f_read", ty_2i32_i32);
    let f_f_drop_r = core.imp_fn("env", "f_drop_r", ty_i32_v);
    let f_task_ret_str = core.imp_fn("env", "task_ret_str", ty_2i32_v);

    // Static strings in linear memory:
    // 1024: "sub" (3)
    // 1040: "sub/hello.txt" (13)
    // 1064: "hello-wasi-0.3" (14)
    // 1096: "../outside.txt" (14)
    core.data(1024, b"sub");
    core.data(1040, b"sub/hello.txt");
    core.data(1064, b"hello-wasi-0.3");
    core.data(1096, b"../outside.txt");

    // run_fs() -> task.return(read_back_string)
    // locals: 0=root_desc, 1=file_desc, 2=r, 3=w, 4=fut, 5=n, 6=pair(i64)
    let mut b = Vec::new();
    // 1. get_dirs(retptr=64) -> [64]=(list_ptr, list_len); list[0] = (desc: u32, path_ptr, path_len)
    i32_const(&mut b, 64);
    call(&mut b, f_get_dirs);
    i32_const(&mut b, 64);
    i32_load(&mut b, 4);
    i32_const(&mut b, 1);
    b.push(0x47);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]); // require 1 preopen
    i32_const(&mut b, 64);
    i32_load(&mut b, 0);
    i32_load(&mut b, 0);
    local_set(&mut b, 0); // root_desc

    // 2. mkdir(root_desc, "sub", 3, retptr=80) -> assert Ok
    local_get(&mut b, 0);
    i32_const(&mut b, 1024);
    i32_const(&mut b, 3);
    i32_const(&mut b, 80);
    call(&mut b, f_mkdir);
    b.push(0x1a);
    i32_const(&mut b, 80);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // 3. Sandbox escape check: open_at(root_desc, 0, "../outside.txt", 0, read=1)
    // Spilled param tuple at 200:
    //   +0: self (u32, align 4, size 4)
    //   +4: path-flags (flags1 -> u8, align 1, size 1)
    //   +8: path (string -> ptr u32, len u32, align 4, size 8)
    //   +16: open-flags (flags4 -> u8, align 1, size 1)
    //   +17: flags (flags6 -> u8, align 1, size 1)
    i32_const(&mut b, 200);
    local_get(&mut b, 0);
    i32_store(&mut b, 0);
    i32_const(&mut b, 200);
    i32_const(&mut b, 0);
    i32_store8(&mut b, 4);
    i32_const(&mut b, 200);
    i32_const(&mut b, 1096);
    i32_store(&mut b, 8);
    i32_const(&mut b, 200);
    i32_const(&mut b, 14);
    i32_store(&mut b, 12);
    i32_const(&mut b, 200);
    i32_const(&mut b, 0);
    i32_store8(&mut b, 16);
    i32_const(&mut b, 200);
    i32_const(&mut b, 1); // read
    i32_store8(&mut b, 17);
    i32_const(&mut b, 200);
    i32_const(&mut b, 240);
    call(&mut b, f_open_at);
    b.push(0x1a);
    // MUST be Err (discriminant == 1)! Trap if Ok (0)
    i32_const(&mut b, 240);
    i32_load8_u(&mut b, 0);
    b.push(0x45); // i32.eqz
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // 4. Open "sub/hello.txt" with open-flags = create|truncate (1|8=9), flags = read|write (1|2=3)
    i32_const(&mut b, 200);
    local_get(&mut b, 0);
    i32_store(&mut b, 0);
    i32_const(&mut b, 200);
    i32_const(&mut b, 0);
    i32_store8(&mut b, 4);
    i32_const(&mut b, 200);
    i32_const(&mut b, 1040);
    i32_store(&mut b, 8);
    i32_const(&mut b, 200);
    i32_const(&mut b, 13);
    i32_store(&mut b, 12);
    i32_const(&mut b, 200);
    i32_const(&mut b, 9);
    i32_store8(&mut b, 16);
    i32_const(&mut b, 200);
    i32_const(&mut b, 3);
    i32_store8(&mut b, 17);
    i32_const(&mut b, 200);
    i32_const(&mut b, 240);
    call(&mut b, f_open_at);
    b.push(0x1a);
    i32_const(&mut b, 240);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]); // assert Ok
    i32_const(&mut b, 240);
    i32_load(&mut b, 4);
    local_set(&mut b, 1); // file_desc

    // 5. Write "hello-wasi-0.3" (14 bytes at 1064) via stream<u8>
    call(&mut b, f_su8_new);
    local_tee(&mut b, 6);
    b.push(0xa7);
    local_set(&mut b, 2);
    local_get(&mut b, 6);
    i64_const(&mut b, 32);
    b.push(0x88);
    b.push(0xa7);
    local_set(&mut b, 3);
    local_get(&mut b, 3);
    i32_const(&mut b, 1064);
    i32_const(&mut b, 14);
    call(&mut b, f_su8_write);
    b.push(0x1a);
    local_get(&mut b, 3);
    call(&mut b, f_su8_drop_w);
    local_get(&mut b, 1);
    local_get(&mut b, 2);
    i64_const(&mut b, 0);
    i32_const(&mut b, 260);
    call(&mut b, f_write_stream);
    b.push(0x1a);
    i32_const(&mut b, 260);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // 6. stat(file_desc, retptr=320) -> result<descriptor-stat, error-code>
    // descriptor-stat align=8 -> payload at +8:
    //   +8: type (u8 == 6 regular-file)
    //   +16: link-count (u64)
    //   +24: size (u64 == 14)
    local_get(&mut b, 1);
    i32_const(&mut b, 320);
    call(&mut b, f_stat);
    b.push(0x1a);
    i32_const(&mut b, 320);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    i32_const(&mut b, 320);
    i32_load8_u(&mut b, 8);
    i32_const(&mut b, 6); // regular-file
    b.push(0x47);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    i32_const(&mut b, 320);
    i64_load(&mut b, 24);
    i64_const(&mut b, 14);
    b.push(0x52);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // 7. read-via-stream(file_desc, 0, retptr=448) -> [448]=sr, [452]=fr
    local_get(&mut b, 1);
    i64_const(&mut b, 0);
    i32_const(&mut b, 448);
    call(&mut b, f_read_stream);
    i32_const(&mut b, 448);
    i32_load(&mut b, 0);
    local_set(&mut b, 2);
    i32_const(&mut b, 448);
    i32_load(&mut b, 4);
    local_set(&mut b, 4);
    // Read bytes into 2048 (up to 64 bytes)
    local_get(&mut b, 2);
    i32_const(&mut b, 2048);
    i32_const(&mut b, 64);
    call(&mut b, f_su8_read);
    i32_const(&mut b, 4);
    b.push(0x76);
    local_set(&mut b, 5); // n
    local_get(&mut b, 2);
    call(&mut b, f_su8_drop_r);
    local_get(&mut b, 4);
    i32_const(&mut b, 464);
    call(&mut b, f_f_read);
    b.push(0x1a);
    local_get(&mut b, 4);
    call(&mut b, f_f_drop_r);
    i32_const(&mut b, 464);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // 8. read-directory(root_desc, retptr=480) -> verify >= 1 directory entry ("sub")
    local_get(&mut b, 0);
    i32_const(&mut b, 480);
    call(&mut b, f_read_dir);
    i32_const(&mut b, 480);
    i32_load(&mut b, 0);
    local_set(&mut b, 2);
    i32_const(&mut b, 480);
    i32_load(&mut b, 4);
    local_set(&mut b, 4);
    // Read up to 4 directory-entry structs (size 12 each, align 4) into 512
    local_get(&mut b, 2);
    i32_const(&mut b, 512);
    i32_const(&mut b, 4);
    call(&mut b, f_sdir_read);
    i32_const(&mut b, 4);
    b.push(0x76);
    b.push(0x45); // trap if 0 entries
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    // Verify entry 0 type == directory (3)
    i32_const(&mut b, 512);
    i32_load8_u(&mut b, 0);
    i32_const(&mut b, 3);
    b.push(0x47);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    local_get(&mut b, 2);
    call(&mut b, f_sdir_drop_r);
    local_get(&mut b, 4);
    i32_const(&mut b, 496);
    call(&mut b, f_f_read);
    b.push(0x1a);
    local_get(&mut b, 4);
    call(&mut b, f_f_drop_r);

    // 9. Drop file_desc, unlink "sub/hello.txt", remove-directory "sub", drop root_desc
    local_get(&mut b, 1);
    call(&mut b, f_desc_drop);
    local_get(&mut b, 0);
    i32_const(&mut b, 1040);
    i32_const(&mut b, 13);
    i32_const(&mut b, 600);
    call(&mut b, f_unlink);
    b.push(0x1a);
    i32_const(&mut b, 600);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    local_get(&mut b, 0);
    i32_const(&mut b, 1024);
    i32_const(&mut b, 3);
    i32_const(&mut b, 616);
    call(&mut b, f_rmdir);
    b.push(0x1a);
    i32_const(&mut b, 616);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    local_get(&mut b, 0);
    call(&mut b, f_desc_drop);

    // task.return(string(2048, n))
    i32_const(&mut b, 2048);
    local_get(&mut b, 5);
    call(&mut b, f_task_ret_str);
    b.push(0x0b);

    let f_run = core.func(ty_v_v, &[(6, CORE_I32), (1, CORE_I64)], b);
    core.exp_fn("run_fs", f_run);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod);
    push_section(&mut comp, 1, &core.finish());
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));
    push_section(
        &mut comp,
        6,
        &encode_vec(&[alias_core_mem(0, "memory"), alias_core_fn(0, "realloc")]),
    );

    // Top-level component types:
    // 0: fs error-code
    let t_err = enc_fs_error_enum();
    // 1: stream<u8>
    let t_su8 = enc_stream(Some(Vt::Prim(COMP_U8)));
    // 2: result<_, fs_err>
    let t_res_err = enc_result(None, Some(Vt::Idx(0)));
    // 3: future<result<_, fs_err>>
    let t_fut_err = enc_future(Some(Vt::Idx(2)));
    // 4: descriptor-type enum
    let t_dtype = enc_enum(&[
        "unknown",
        "block-device",
        "character-device",
        "directory",
        "fifo",
        "symbolic-link",
        "regular-file",
        "socket",
    ]);
    // 5: directory-entry record
    let t_dirent = enc_record(&[("type", Vt::Idx(4)), ("name", Vt::Prim(COMP_STRING))]);
    // 6: stream<directory-entry>
    let t_sdir = enc_stream(Some(Vt::Idx(5)));
    // 7: datetime
    let t_dt = enc_record(&[
        ("seconds", Vt::Prim(COMP_U64)),
        ("nanoseconds", Vt::Prim(COMP_U32)),
    ]);
    // 8: option<datetime>
    let t_odt = enc_option(Vt::Idx(7));
    // 9: descriptor-stat
    let t_stat = enc_record(&[
        ("type", Vt::Idx(4)),
        ("link-count", Vt::Prim(COMP_U64)),
        ("size", Vt::Prim(COMP_U64)),
        ("data-access-timestamp", Vt::Idx(8)),
        ("data-modification-timestamp", Vt::Idx(8)),
        ("status-change-timestamp", Vt::Idx(8)),
    ]);
    // 10: path-flags
    let t_pflags = enc_flags(&["symlink-follow"]);
    // 11: open-flags
    let t_oflags = enc_flags(&["create", "directory", "exclusive", "truncate"]);
    // 12: descriptor-flags
    let t_dflags = enc_flags(&[
        "read",
        "write",
        "file-integrity-sync",
        "data-integrity-sync",
        "requested-write-sync",
        "mutate-directory",
    ]);

    // 13: wasi:filesystem/types@0.3.0 instance type
    let mut ib_ft = InstTypeBuilder::new();
    let r_desc = ib_ft.export_resource("descriptor");
    let b_desc = ib_ft.ty(enc_borrow(r_desc));
    let o_desc = ib_ft.ty(enc_own(r_desc));
    let i_err = ib_ft.alias_outer_ty(0);
    let i_su8 = ib_ft.alias_outer_ty(1);
    let i_res_err = ib_ft.alias_outer_ty(2);
    let i_fut_err = ib_ft.alias_outer_ty(3);
    let i_sdir = ib_ft.alias_outer_ty(6);
    let i_stat = ib_ft.alias_outer_ty(9);
    let i_pf = ib_ft.alias_outer_ty(10);
    let i_of = ib_ft.alias_outer_ty(11);
    let i_df = ib_ft.alias_outer_ty(12);
    let i_res_desc = ib_ft.ty(enc_result(Some(Vt::Idx(o_desc)), Some(Vt::Idx(i_err))));
    let i_res_stat = ib_ft.ty(enc_result(Some(Vt::Idx(i_stat)), Some(Vt::Idx(i_err))));
    let i_tup_ru8 = ib_ft.ty(enc_tuple(&[Vt::Idx(i_su8), Vt::Idx(i_fut_err)]));
    let i_tup_rdir = ib_ft.ty(enc_tuple(&[Vt::Idx(i_sdir), Vt::Idx(i_fut_err)]));

    let tf_open = ib_ft.ty(enc_func_ty(
        true,
        &[
            ("self", Vt::Idx(b_desc)),
            ("path-flags", Vt::Idx(i_pf)),
            ("path", Vt::Prim(COMP_STRING)),
            ("open-flags", Vt::Idx(i_of)),
            ("flags", Vt::Idx(i_df)),
        ],
        Some(Vt::Idx(i_res_desc)),
    ));
    let tf_stat = ib_ft.ty(enc_func_ty(
        true,
        &[("self", Vt::Idx(b_desc))],
        Some(Vt::Idx(i_res_stat)),
    ));
    let tf_path_op = ib_ft.ty(enc_func_ty(
        true,
        &[("self", Vt::Idx(b_desc)), ("path", Vt::Prim(COMP_STRING))],
        Some(Vt::Idx(i_res_err)),
    ));
    let tf_wvs = ib_ft.ty(enc_func_ty(
        true,
        &[
            ("self", Vt::Idx(b_desc)),
            ("data", Vt::Idx(i_su8)),
            ("offset", Vt::Prim(COMP_U64)),
        ],
        Some(Vt::Idx(i_res_err)),
    ));
    let tf_rvs = ib_ft.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_desc)), ("offset", Vt::Prim(COMP_U64))],
        Some(Vt::Idx(i_tup_ru8)),
    ));
    let tf_rdir = ib_ft.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_desc))],
        Some(Vt::Idx(i_tup_rdir)),
    ));
    ib_ft.export_func("[method]descriptor.open-at", tf_open);
    ib_ft.export_func("[method]descriptor.stat", tf_stat);
    ib_ft.export_func("[method]descriptor.create-directory-at", tf_path_op);
    ib_ft.export_func("[method]descriptor.unlink-file-at", tf_path_op);
    ib_ft.export_func("[method]descriptor.remove-directory-at", tf_path_op);
    ib_ft.export_func("[method]descriptor.write-via-stream", tf_wvs);
    ib_ft.export_func("[method]descriptor.read-via-stream", tf_rvs);
    ib_ft.export_func("[method]descriptor.read-directory", tf_rdir);
    let ty_fs_types = ib_ft.finish();

    push_section(
        &mut comp,
        7,
        &encode_vec(&[
            t_err,
            t_su8,
            t_res_err,
            t_fut_err,
            t_dtype,
            t_dirent,
            t_sdir,
            t_dt,
            t_odt,
            t_stat,
            t_pflags,
            t_oflags,
            t_dflags,
            ty_fs_types,
        ]),
    );

    // Import instance 0: wasi:filesystem/types@0.3.0
    push_section(
        &mut comp,
        10,
        &encode_vec(&[import_inst(WASI_P3_FILESYSTEM_TYPES, 13)]),
    );

    // Alias resource type 14 = descriptor from instance 0
    push_section(&mut comp, 6, &encode_vec(&[alias_comp_ty(0, "descriptor")]));

    // Type 15: wasi:filesystem/preopens@0.3.0 instance, Type 16: async func() -> string
    let mut ib_pre = InstTypeBuilder::new();
    let p_desc = ib_pre.alias_outer_ty(14);
    let p_own = ib_pre.ty(enc_own(p_desc));
    let p_tup = ib_pre.ty(enc_tuple(&[Vt::Idx(p_own), Vt::Prim(COMP_STRING)]));
    let p_list = ib_pre.ty(enc_list(Vt::Idx(p_tup)));
    let p_fn = ib_pre.ty(enc_func_ty(false, &[], Some(Vt::Idx(p_list))));
    ib_pre.export_func("get-directories", p_fn);
    let ty_preopens = ib_pre.finish();
    let ty_run_fs = enc_func_ty(true, &[], Some(Vt::Prim(COMP_STRING)));
    push_section(&mut comp, 7, &encode_vec(&[ty_preopens, ty_run_fs]));

    // Import instance 1: wasi:filesystem/preopens@0.3.0
    push_section(
        &mut comp,
        10,
        &encode_vec(&[import_inst(WASI_P3_FILESYSTEM_PREOPENS, 15)]),
    );

    // Alias comp funcs 0..=8
    push_section(
        &mut comp,
        6,
        &encode_vec(&[
            alias_comp_fn(1, "get-directories"),
            alias_comp_fn(0, "[method]descriptor.open-at"),
            alias_comp_fn(0, "[method]descriptor.stat"),
            alias_comp_fn(0, "[method]descriptor.create-directory-at"),
            alias_comp_fn(0, "[method]descriptor.unlink-file-at"),
            alias_comp_fn(0, "[method]descriptor.remove-directory-at"),
            alias_comp_fn(0, "[method]descriptor.write-via-stream"),
            alias_comp_fn(0, "[method]descriptor.read-via-stream"),
            alias_comp_fn(0, "[method]descriptor.read-directory"),
        ]),
    );

    // Core funcs: 0=realloc, 1..=9=lowered imports, 10=resource.drop(14), 11..=19=async builtins, 20=task.return string
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            canon_lower(0, &[opt_mem(0), opt_realloc(0)]),
            canon_lower(1, &[opt_mem(0), opt_async()]),
            canon_lower(2, &[opt_mem(0), opt_async()]),
            canon_lower(3, &[opt_mem(0), opt_async()]),
            canon_lower(4, &[opt_mem(0), opt_async()]),
            canon_lower(5, &[opt_mem(0), opt_async()]),
            canon_lower(6, &[opt_mem(0), opt_async()]),
            canon_lower(7, &[opt_mem(0)]),
            canon_lower(8, &[opt_mem(0)]),
            vec![0x03, 14],                     // 10: resource.drop descriptor
            vec![0x0e, 0x01],                   // 11: stream.new u8
            vec![0x10, 0x01, 0x01, 0x03, 0x00], // 12: stream.write u8
            vec![0x0f, 0x01, 0x01, 0x03, 0x00], // 13: stream.read u8
            vec![0x13, 0x01],                   // 14: stream.drop-readable u8
            vec![0x14, 0x01],                   // 15: stream.drop-writable u8
            vec![0x0f, 0x06, 0x02, 0x03, 0x00, 0x04, 0x00], // 16: stream.read dirent (mem 0, realloc 0)
            vec![0x13, 0x06],                               // 17: stream.drop-readable dirent
            vec![0x16, 0x03, 0x01, 0x03, 0x00],             // 18: future.read
            vec![0x1a, 0x03],                               // 19: future.drop-readable
            vec![0x09, 0x00, COMP_STRING, 0x01, 0x03, 0x00], // 20: task.return string (mem 0)
        ]),
    );

    let env = core_bag_env(
        Some(0),
        &[
            ("get_dirs", 1),
            ("open_at", 2),
            ("stat", 3),
            ("mkdir", 4),
            ("unlink", 5),
            ("rmdir", 6),
            ("write_stream", 7),
            ("read_stream", 8),
            ("read_dir", 9),
            ("desc_drop", 10),
            ("su8_new", 11),
            ("su8_write", 12),
            ("su8_read", 13),
            ("su8_drop_r", 14),
            ("su8_drop_w", 15),
            ("sdir_read", 16),
            ("sdir_drop_r", 17),
            ("f_read", 18),
            ("f_drop_r", 19),
            ("task_ret_str", 20),
        ],
    );
    push_section(
        &mut comp,
        2,
        &encode_vec(&[env, core_inst_mod_with_env(1, 1)]),
    );
    push_section(&mut comp, 6, &encode_vec(&[alias_core_fn(2, "run_fs")]));
    push_section(
        &mut comp,
        8,
        &encode_vec(&[canon_lift(21, &[opt_mem(0), opt_async()], 16)]),
    );

    let mut exp = vec![0x00];
    push_str(&mut exp, "run-fs");
    exp.extend_from_slice(&[0x01, 0x09, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[exp]));
    comp
}

#[test]
fn wasi_p3_filesystem_confined_streams_directory_and_sandbox_escape_rejection() {
    let root = fresh_temp_dir("fs");
    let work = root.join("work");
    fs::create_dir_all(&work).expect("create work dir");
    fs::write(root.join("outside.txt"), b"top-secret").expect("write outside secret");

    let engine = Engine::new(&Config::new()).expect("engine");
    let component = NativeComponent::from_binary(&engine, &build_filesystem_p3_component())
        .expect("compile fs component");
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p3_to_linker(&mut linker, |ctx| ctx).expect("add wasi p3");

    let mut builder = WasiHostCtxBuilder::new();
    builder
        .preopened_dir(&work, "/work", DirPerms::all(), FilePerms::all())
        .expect("preopen");
    let mut store = Store::new(&engine, builder.build());
    let inst = linker
        .instantiate(&mut store, &component)
        .expect("instantiate fs");

    let rt = AsyncComponentRuntime::new();
    let out = rt
        .block_on(inst.call_async(&mut store, "run-fs", &[]))
        .expect("run-fs succeeded");
    assert_eq!(out, Some(ComponentVal::String("hello-wasi-0.3".into())));
    assert!(!work.join("sub").exists(), "sub directory was removed");
    assert_eq!(inst.async_state().lock().unwrap().live_handles(), 0);
    assert_eq!(inst.async_state().lock().unwrap().buffered_items(), 0);

    let _ = fs::remove_dir_all(&root);
}

// =============================================================================
// 5. WASI 0.3 Sockets (Default-Deny, Loopback TCP Echo & Listen, Async DNS)
// =============================================================================

/// Clean WASI 0.3 sockets client + DNS test component (exact canonical flat & spilled signatures).
fn build_sockets_p3_client_component() -> Vec<u8> {
    let mem_mod = build_mem_realloc_module(2, 16_384);
    let mut core = CoreMod::new();
    core.imp_mem("env", "memory", 1);
    let ty_v_i64 = core.ty(&[], &[CORE_I64]);
    let ty_v_i32 = core.ty(&[], &[CORE_I32]);
    let ty_i32_v = core.ty(&[CORE_I32], &[]);
    let ty_2i32_v = core.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_2i32_i32 = core.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_3i32_i32 = core.ty(&[CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_3i32_v = core.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_bind = core.ty(&[CORE_I32; 14], &[]);

    let f_create = core.imp_fn("env", "tcp_create", ty_2i32_v);
    let f_connect = core.imp_fn("env", "tcp_connect", ty_2i32_i32);
    let f_send = core.imp_fn("env", "tcp_send", ty_3i32_i32);
    let f_receive = core.imp_fn("env", "tcp_receive", ty_2i32_v);
    let f_local_addr = core.imp_fn("env", "tcp_local", ty_2i32_v);
    let f_remote_addr = core.imp_fn("env", "tcp_remote", ty_2i32_v);
    let f_shutdown = core.imp_fn("env", "tcp_shutdown", ty_3i32_v);
    let f_bind = core.imp_fn("env", "tcp_bind", ty_bind);
    let f_listen = core.imp_fn("env", "tcp_listen", ty_2i32_v);
    let f_resolve = core.imp_fn("env", "resolve", ty_3i32_i32); // (ptr, len, retptr) -> i32
    let f_sock_drop = core.imp_fn("env", "sock_drop", ty_i32_v);
    let f_su8_new = core.imp_fn("env", "su8_new", ty_v_i64);
    let f_su8_write = core.imp_fn("env", "su8_write", ty_3i32_i32);
    let f_su8_read = core.imp_fn("env", "su8_read", ty_3i32_i32);
    let f_su8_drop_r = core.imp_fn("env", "su8_drop_r", ty_i32_v);
    let f_su8_drop_w = core.imp_fn("env", "su8_drop_w", ty_i32_v);
    let f_stcp_read = core.imp_fn("env", "stcp_read", ty_3i32_i32);
    let f_stcp_drop_r = core.imp_fn("env", "stcp_drop_r", ty_i32_v);
    let f_f_read = core.imp_fn("env", "f_read", ty_2i32_i32);
    let f_f_drop_r = core.imp_fn("env", "f_drop_r", ty_i32_v);
    let f_wset_new = core.imp_fn("env", "wset_new", ty_v_i32);
    let f_wjoin = core.imp_fn("env", "wjoin", ty_2i32_v);
    let f_wwait = core.imp_fn("env", "wwait", ty_2i32_i32);
    let f_wset_drop = core.imp_fn("env", "wset_drop", ty_i32_v);
    let f_task_ret_str = core.imp_fn("env", "task_ret_str", ty_2i32_v);
    let f_task_ret_u32 = core.imp_fn("env", "task_ret_u32", ty_i32_v);

    core.data(1024, b"ping-p3");
    core.data(1040, b"localhost");

    // Function 1: `tcp_echo(port: u16)` -> async returns echoed string
    let mut b = Vec::new();
    i32_const(&mut b, 0);
    i32_const(&mut b, 64);
    call(&mut b, f_create);
    i32_const(&mut b, 64);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    i32_const(&mut b, 64);
    i32_load(&mut b, 4);
    local_set(&mut b, 1);

    // connect(sock, 127.0.0.1:port)
    i32_const(&mut b, 200);
    local_get(&mut b, 1);
    i32_store(&mut b, 0);
    i32_const(&mut b, 200);
    i32_const(&mut b, 0);
    i32_store8(&mut b, 4);
    i32_const(&mut b, 200);
    local_get(&mut b, 0);
    i32_store16(&mut b, 8);
    i32_const(&mut b, 200);
    i32_const(&mut b, 127);
    i32_store8(&mut b, 10);
    i32_const(&mut b, 200);
    i32_const(&mut b, 0);
    i32_store8(&mut b, 11);
    i32_const(&mut b, 200);
    i32_const(&mut b, 0);
    i32_store8(&mut b, 12);
    i32_const(&mut b, 200);
    i32_const(&mut b, 1);
    i32_store8(&mut b, 13);
    i32_const(&mut b, 200);
    i32_const(&mut b, 240);
    call(&mut b, f_connect);
    b.push(0x1a);
    i32_const(&mut b, 240);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    local_get(&mut b, 1);
    i32_const(&mut b, 256);
    call(&mut b, f_local_addr);
    i32_const(&mut b, 256);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    local_get(&mut b, 1);
    i32_const(&mut b, 304);
    call(&mut b, f_remote_addr);
    i32_const(&mut b, 304);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    // result<ip-socket-address, err>: tag(0), pad(3), variant disc(4), pad(3), ipv4.port(8)
    i32_const(&mut b, 304);
    i32_load16_u(&mut b, 8);
    local_get(&mut b, 0);
    b.push(0x47);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // send("ping-p3")
    call(&mut b, f_su8_new);
    local_tee(&mut b, 8);
    b.push(0xa7);
    local_set(&mut b, 2);
    local_get(&mut b, 8);
    i64_const(&mut b, 32);
    b.push(0x88);
    b.push(0xa7);
    local_set(&mut b, 3);
    local_get(&mut b, 3);
    i32_const(&mut b, 1024);
    i32_const(&mut b, 7);
    call(&mut b, f_su8_write);
    b.push(0x1a);
    local_get(&mut b, 3);
    call(&mut b, f_su8_drop_w);
    local_get(&mut b, 1);
    local_get(&mut b, 2);
    i32_const(&mut b, 352);
    call(&mut b, f_send);
    b.push(0x1a);
    i32_const(&mut b, 352);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    local_get(&mut b, 1);
    i32_const(&mut b, 1);
    i32_const(&mut b, 368);
    call(&mut b, f_shutdown);

    // receive()
    local_get(&mut b, 1);
    i32_const(&mut b, 384);
    call(&mut b, f_receive);
    i32_const(&mut b, 384);
    i32_load(&mut b, 0);
    local_set(&mut b, 2);
    i32_const(&mut b, 384);
    i32_load(&mut b, 4);
    local_set(&mut b, 4);

    call(&mut b, f_wset_new);
    local_set(&mut b, 5);
    local_get(&mut b, 2);
    local_get(&mut b, 5);
    call(&mut b, f_wjoin);
    i32_const(&mut b, 0);
    local_set(&mut b, 6);

    b.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    local_get(&mut b, 2);
    i32_const(&mut b, 2048);
    local_get(&mut b, 6);
    b.push(0x6a);
    i32_const(&mut b, 64);
    call(&mut b, f_su8_read);
    local_tee(&mut b, 7);
    i32_const(&mut b, -1);
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    local_get(&mut b, 5);
    i32_const(&mut b, 400);
    call(&mut b, f_wwait);
    b.push(0x1a);
    i32_const(&mut b, 400);
    i32_load(&mut b, 4);
    local_set(&mut b, 7);
    b.push(0x0b);
    local_get(&mut b, 6);
    local_get(&mut b, 7);
    i32_const(&mut b, 4);
    b.push(0x76);
    b.push(0x6a);
    local_set(&mut b, 6);
    local_get(&mut b, 7);
    i32_const(&mut b, 15);
    b.push(0x71);
    i32_const(&mut b, 1);
    b.push(0x46);
    b.extend_from_slice(&[0x0d, 1]);
    b.extend_from_slice(&[0x0c, 0]);
    b.extend_from_slice(&[0x0b, 0x0b]);

    local_get(&mut b, 2);
    i32_const(&mut b, 0);
    call(&mut b, f_wjoin);
    local_get(&mut b, 2);
    call(&mut b, f_su8_drop_r);
    local_get(&mut b, 4);
    local_get(&mut b, 5);
    call(&mut b, f_wjoin);
    local_get(&mut b, 4);
    i32_const(&mut b, 416);
    call(&mut b, f_f_read);
    i32_const(&mut b, -1);
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    local_get(&mut b, 5);
    i32_const(&mut b, 400);
    call(&mut b, f_wwait);
    b.push(0x1a);
    b.push(0x0b);
    local_get(&mut b, 4);
    i32_const(&mut b, 0);
    call(&mut b, f_wjoin);
    local_get(&mut b, 4);
    call(&mut b, f_f_drop_r);
    local_get(&mut b, 5);
    call(&mut b, f_wset_drop);
    local_get(&mut b, 1);
    call(&mut b, f_sock_drop);

    i32_const(&mut b, 416);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // resolve-addresses("localhost")
    i32_const(&mut b, 1040);
    i32_const(&mut b, 9);
    i32_const(&mut b, 432);
    call(&mut b, f_resolve);
    b.push(0x1a);
    i32_const(&mut b, 432);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    i32_const(&mut b, 432);
    i32_load(&mut b, 8);
    b.push(0x45);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    i32_const(&mut b, 2048);
    local_get(&mut b, 6);
    call(&mut b, f_task_ret_str);
    b.push(0x0b);
    let f_echo = core.func(ty_i32_v, &[(7, CORE_I32), (1, CORE_I64)], b);
    core.exp_fn("tcp_echo", f_echo);

    // Function 2: `check_denied(port: u16)` -> async returns bitmask 7
    let mut bd = Vec::new();
    i32_const(&mut bd, 0);
    i32_const(&mut bd, 64);
    call(&mut bd, f_create);
    i32_const(&mut bd, 64);
    i32_load(&mut bd, 4);
    local_set(&mut bd, 1);

    // connect denied
    i32_const(&mut bd, 200);
    local_get(&mut bd, 1);
    i32_store(&mut bd, 0);
    i32_const(&mut bd, 200);
    i32_const(&mut bd, 0);
    i32_store8(&mut bd, 4);
    i32_const(&mut bd, 200);
    local_get(&mut bd, 0);
    i32_store16(&mut bd, 8);
    i32_const(&mut bd, 200);
    i32_const(&mut bd, 127);
    i32_store8(&mut bd, 10);
    i32_const(&mut bd, 200);
    i32_const(&mut bd, 0);
    i32_store8(&mut bd, 11);
    i32_const(&mut bd, 200);
    i32_const(&mut bd, 0);
    i32_store8(&mut bd, 12);
    i32_const(&mut bd, 200);
    i32_const(&mut bd, 1);
    i32_store8(&mut bd, 13);
    i32_const(&mut bd, 200);
    i32_const(&mut bd, 240);
    call(&mut bd, f_connect);
    bd.push(0x1a);
    i32_const(&mut bd, 240);
    i32_load8_u(&mut bd, 0);
    i32_const(&mut bd, 1);
    bd.push(0x46);
    i32_const(&mut bd, 240);
    i32_load8_u(&mut bd, 1);
    i32_const(&mut bd, 1);
    bd.push(0x46);
    bd.push(0x71);
    local_set(&mut bd, 2);
    local_get(&mut bd, 1);
    call(&mut bd, f_sock_drop);

    // bind(127.0.0.1:0) denied -> 14 flat args: self, disc=0, port=0, 127, 0, 0, 1, 0,0,0,0,0,0, retptr=248
    i32_const(&mut bd, 0);
    i32_const(&mut bd, 64);
    call(&mut bd, f_create);
    i32_const(&mut bd, 64);
    i32_load(&mut bd, 4);
    local_tee(&mut bd, 1);
    i32_const(&mut bd, 0); // disc = ipv4
    i32_const(&mut bd, 0); // port = 0
    i32_const(&mut bd, 127);
    i32_const(&mut bd, 0);
    i32_const(&mut bd, 0);
    i32_const(&mut bd, 1);
    for _ in 0..6 {
        i32_const(&mut bd, 0);
    }
    i32_const(&mut bd, 248);
    call(&mut bd, f_bind);
    i32_const(&mut bd, 248);
    i32_load8_u(&mut bd, 0);
    i32_const(&mut bd, 1);
    bd.push(0x46);
    i32_const(&mut bd, 248);
    i32_load8_u(&mut bd, 1);
    i32_const(&mut bd, 1);
    bd.push(0x46);
    bd.push(0x71);
    i32_const(&mut bd, 2);
    bd.push(0x6c);
    local_get(&mut bd, 2);
    bd.push(0x72);
    local_set(&mut bd, 2);
    local_get(&mut bd, 1);
    call(&mut bd, f_sock_drop);

    // resolve("localhost") denied
    i32_const(&mut bd, 1040);
    i32_const(&mut bd, 9);
    i32_const(&mut bd, 260);
    call(&mut bd, f_resolve);
    bd.push(0x1a);
    i32_const(&mut bd, 260);
    i32_load8_u(&mut bd, 0);
    i32_const(&mut bd, 1);
    bd.push(0x46);
    i32_const(&mut bd, 260);
    i32_load8_u(&mut bd, 4);
    i32_const(&mut bd, 1);
    bd.push(0x46);
    bd.push(0x71);
    i32_const(&mut bd, 4);
    bd.push(0x6c);
    local_get(&mut bd, 2);
    bd.push(0x72);
    call(&mut bd, f_task_ret_u32);
    bd.push(0x0b);
    let f_denied = core.func(ty_i32_v, &[(2, CORE_I32)], bd);
    core.exp_fn("check_denied", f_denied);

    // Function 3: `tcp_listen_accept()` -> binds 127.0.0.1:0, listens (stream<own<tcp-socket>>),
    // connects a client socket to itself, accepts 1 own<tcp-socket> from stream, checks peer addr,
    // drops all handles, returns bound port > 0!
    // locals: 0=srv, 1=port, 2=acc_sr, 3=cli, 4=acc_sock, 5=set, 6=code
    let ty_v_v = core.ty(&[], &[]);
    let mut bl = Vec::new();
    i32_const(&mut bl, 0);
    i32_const(&mut bl, 64);
    call(&mut bl, f_create);
    i32_const(&mut bl, 64);
    i32_load(&mut bl, 4);
    local_tee(&mut bl, 0); // srv
    i32_const(&mut bl, 0);
    i32_const(&mut bl, 0);
    i32_const(&mut bl, 127);
    i32_const(&mut bl, 0);
    i32_const(&mut bl, 0);
    i32_const(&mut bl, 1);
    for _ in 0..6 {
        i32_const(&mut bl, 0);
    }
    i32_const(&mut bl, 80);
    call(&mut bl, f_bind);
    i32_const(&mut bl, 80);
    i32_load8_u(&mut bl, 0);
    bl.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // Get bound ephemeral port via local_address
    local_get(&mut bl, 0);
    i32_const(&mut bl, 96);
    call(&mut bl, f_local_addr);
    i32_const(&mut bl, 96);
    i32_load8_u(&mut bl, 0);
    bl.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    i32_const(&mut bl, 96);
    i32_load16_u(&mut bl, 8);
    local_set(&mut bl, 1); // port

    // listen(srv, retptr=144) -> result<stream<own<tcp-socket>>, err>
    local_get(&mut bl, 0);
    i32_const(&mut bl, 144);
    call(&mut bl, f_listen);
    i32_const(&mut bl, 144);
    i32_load8_u(&mut bl, 0);
    bl.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    i32_const(&mut bl, 144);
    i32_load(&mut bl, 4);
    local_set(&mut bl, 2); // acc_sr

    // Create client socket and connect to 127.0.0.1:port
    i32_const(&mut bl, 0);
    i32_const(&mut bl, 64);
    call(&mut bl, f_create);
    i32_const(&mut bl, 64);
    i32_load(&mut bl, 4);
    local_set(&mut bl, 3);
    i32_const(&mut bl, 200);
    local_get(&mut bl, 3);
    i32_store(&mut bl, 0);
    i32_const(&mut bl, 200);
    i32_const(&mut bl, 0);
    i32_store8(&mut bl, 4);
    i32_const(&mut bl, 200);
    local_get(&mut bl, 1);
    i32_store16(&mut bl, 8);
    i32_const(&mut bl, 200);
    i32_const(&mut bl, 127);
    i32_store8(&mut bl, 10);
    i32_const(&mut bl, 200);
    i32_const(&mut bl, 0);
    i32_store8(&mut bl, 11);
    i32_const(&mut bl, 200);
    i32_const(&mut bl, 0);
    i32_store8(&mut bl, 12);
    i32_const(&mut bl, 200);
    i32_const(&mut bl, 1);
    i32_store8(&mut bl, 13);
    i32_const(&mut bl, 200);
    i32_const(&mut bl, 240);
    call(&mut bl, f_connect);
    bl.push(0x1a);
    i32_const(&mut bl, 240);
    i32_load8_u(&mut bl, 0);
    bl.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // Read 1 accepted own<tcp-socket> from acc_sr (block+wait if not yet ready)
    call(&mut bl, f_wset_new);
    local_set(&mut bl, 5);
    local_get(&mut bl, 2);
    local_get(&mut bl, 5);
    call(&mut bl, f_wjoin);
    local_get(&mut bl, 2);
    i32_const(&mut bl, 260);
    i32_const(&mut bl, 1);
    call(&mut bl, f_stcp_read);
    local_tee(&mut bl, 6);
    i32_const(&mut bl, -1);
    bl.push(0x46);
    bl.extend_from_slice(&[0x04, 0x40]);
    local_get(&mut bl, 5);
    i32_const(&mut bl, 272);
    call(&mut bl, f_wwait);
    bl.push(0x1a);
    bl.push(0x0b);
    i32_const(&mut bl, 260);
    i32_load(&mut bl, 0);
    local_set(&mut bl, 4); // acc_sock

    // Verify accepted socket has valid remote-address
    local_get(&mut bl, 4);
    i32_const(&mut bl, 304);
    call(&mut bl, f_remote_addr);
    i32_const(&mut bl, 304);
    i32_load8_u(&mut bl, 0);
    bl.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // Clean up all handles
    local_get(&mut bl, 2);
    i32_const(&mut bl, 0);
    call(&mut bl, f_wjoin);
    local_get(&mut bl, 2);
    call(&mut bl, f_stcp_drop_r);
    local_get(&mut bl, 5);
    call(&mut bl, f_wset_drop);
    local_get(&mut bl, 4);
    call(&mut bl, f_sock_drop);
    local_get(&mut bl, 3);
    call(&mut bl, f_sock_drop);
    local_get(&mut bl, 0);
    call(&mut bl, f_sock_drop);

    local_get(&mut bl, 1);
    call(&mut bl, f_task_ret_u32);
    bl.push(0x0b);
    let f_listen_test = core.func(ty_v_v, &[(7, CORE_I32)], bl);
    core.exp_fn("tcp_listen_accept", f_listen_test);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod);
    push_section(&mut comp, 1, &core.finish());
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));
    push_section(
        &mut comp,
        6,
        &encode_vec(&[alias_core_mem(0, "memory"), alias_core_fn(0, "realloc")]),
    );

    let t_nerr = enc_net_error_enum(); // 0
    let t_su8 = enc_stream(Some(Vt::Prim(COMP_U8))); // 1
    let t_res_nerr = enc_result(None, Some(Vt::Idx(0))); // 2
    let t_fut_nerr = enc_future(Some(Vt::Idx(2))); // 3
    let t_fam = enc_enum(&["ipv4", "ipv6"]); // 4
    let t_v4 = enc_tuple(&[
        Vt::Prim(COMP_U8),
        Vt::Prim(COMP_U8),
        Vt::Prim(COMP_U8),
        Vt::Prim(COMP_U8),
    ]); // 5
    let t_v6 = enc_tuple(&[
        Vt::Prim(COMP_U16),
        Vt::Prim(COMP_U16),
        Vt::Prim(COMP_U16),
        Vt::Prim(COMP_U16),
        Vt::Prim(COMP_U16),
        Vt::Prim(COMP_U16),
        Vt::Prim(COMP_U16),
        Vt::Prim(COMP_U16),
    ]); // 6
    let t_ip = enc_variant(&[("ipv4", Some(Vt::Idx(5))), ("ipv6", Some(Vt::Idx(6)))]); // 7
    let t_v4s = enc_record(&[("port", Vt::Prim(COMP_U16)), ("address", Vt::Idx(5))]); // 8
    let t_v6s = enc_record(&[
        ("port", Vt::Prim(COMP_U16)),
        ("flow-info", Vt::Prim(COMP_U32)),
        ("address", Vt::Idx(6)),
        ("scope-id", Vt::Prim(COMP_U32)),
    ]); // 9
    let t_sa = enc_variant(&[("ipv4", Some(Vt::Idx(8))), ("ipv6", Some(Vt::Idx(9)))]); // 10
    let t_shut = enc_enum(&["receive", "send", "both"]); // 11

    let mut ib_st = InstTypeBuilder::new();
    let r_tcp = ib_st.export_resource("tcp-socket");
    let o_tcp = ib_st.ty(enc_own(r_tcp));
    let b_tcp = ib_st.ty(enc_borrow(r_tcp));
    let i_nerr = ib_st.alias_outer_ty(0);
    let i_su8 = ib_st.alias_outer_ty(1);
    let i_res_nerr = ib_st.alias_outer_ty(2);
    let i_fut_nerr = ib_st.alias_outer_ty(3);
    let i_fam = ib_st.alias_outer_ty(4);
    let i_sa = ib_st.alias_outer_ty(10);
    let i_shut = ib_st.alias_outer_ty(11);
    let i_res_tcp = ib_st.ty(enc_result(Some(Vt::Idx(o_tcp)), Some(Vt::Idx(i_nerr))));
    let i_res_sa = ib_st.ty(enc_result(Some(Vt::Idx(i_sa)), Some(Vt::Idx(i_nerr))));
    let i_s_tcp = ib_st.ty(enc_stream(Some(Vt::Idx(o_tcp))));
    let i_res_stcp = ib_st.ty(enc_result(Some(Vt::Idx(i_s_tcp)), Some(Vt::Idx(i_nerr))));
    let i_rx_tup = ib_st.ty(enc_tuple(&[Vt::Idx(i_su8), Vt::Idx(i_fut_nerr)]));

    let tf_create = ib_st.ty(enc_func_ty(
        false,
        &[("address-family", Vt::Idx(i_fam))],
        Some(Vt::Idx(i_res_tcp)),
    ));
    let tf_bind = ib_st.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_tcp)), ("local-address", Vt::Idx(i_sa))],
        Some(Vt::Idx(i_res_nerr)),
    ));
    let tf_listen = ib_st.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_tcp))],
        Some(Vt::Idx(i_res_stcp)),
    ));
    let tf_connect = ib_st.ty(enc_func_ty(
        true,
        &[("self", Vt::Idx(b_tcp)), ("remote-address", Vt::Idx(i_sa))],
        Some(Vt::Idx(i_res_nerr)),
    ));
    let tf_send = ib_st.ty(enc_func_ty(
        true,
        &[("self", Vt::Idx(b_tcp)), ("data", Vt::Idx(i_su8))],
        Some(Vt::Idx(i_res_nerr)),
    ));
    let tf_recv = ib_st.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_tcp))],
        Some(Vt::Idx(i_rx_tup)),
    ));
    let tf_addr = ib_st.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_tcp))],
        Some(Vt::Idx(i_res_sa)),
    ));
    let tf_shut = ib_st.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_tcp)), ("shutdown-type", Vt::Idx(i_shut))],
        Some(Vt::Idx(i_res_nerr)),
    ));
    ib_st.export_func("[static]tcp-socket.create", tf_create);
    ib_st.export_func("[method]tcp-socket.bind", tf_bind);
    ib_st.export_func("[method]tcp-socket.listen", tf_listen);
    ib_st.export_func("[method]tcp-socket.connect", tf_connect);
    ib_st.export_func("[method]tcp-socket.send", tf_send);
    ib_st.export_func("[method]tcp-socket.receive", tf_recv);
    ib_st.export_func("[method]tcp-socket.local-address", tf_addr);
    ib_st.export_func("[method]tcp-socket.remote-address", tf_addr);
    ib_st.export_func("[method]tcp-socket.shutdown", tf_shut);
    let ty_sock_types = ib_st.finish(); // 12

    let mut ib_dns = InstTypeBuilder::new();
    let d_err = ib_dns.alias_outer_ty(0);
    let d_ip = ib_dns.alias_outer_ty(7);
    let d_lip = ib_dns.ty(enc_list(Vt::Idx(d_ip)));
    let d_res = ib_dns.ty(enc_result(Some(Vt::Idx(d_lip)), Some(Vt::Idx(d_err))));
    let d_fn = ib_dns.ty(enc_func_ty(
        true,
        &[("name", Vt::Prim(COMP_STRING))],
        Some(Vt::Idx(d_res)),
    ));
    ib_dns.export_func("resolve-addresses", d_fn);
    let ty_dns = ib_dns.finish(); // 13

    let ty_echo_exp = enc_func_ty(
        true,
        &[("port", Vt::Prim(COMP_U16))],
        Some(Vt::Prim(COMP_STRING)),
    ); // 14
    let ty_denied_exp = enc_func_ty(
        true,
        &[("port", Vt::Prim(COMP_U16))],
        Some(Vt::Prim(COMP_U32)),
    ); // 15
    let ty_listen_exp = enc_func_ty(true, &[], Some(Vt::Prim(COMP_U32))); // 16

    push_section(
        &mut comp,
        7,
        &encode_vec(&[
            t_nerr,
            t_su8,
            t_res_nerr,
            t_fut_nerr,
            t_fam,
            t_v4,
            t_v6,
            t_ip,
            t_v4s,
            t_v6s,
            t_sa,
            t_shut,
            ty_sock_types,
            ty_dns,
            ty_echo_exp,
            ty_denied_exp,
            ty_listen_exp,
        ]),
    );

    push_section(
        &mut comp,
        10,
        &encode_vec(&[
            import_inst(WASI_P3_SOCKETS_TYPES, 12),
            import_inst(WASI_P3_SOCKETS_IP_NAME_LOOKUP, 13),
        ]),
    );

    // Alias tcp-socket resource -> type 17, and comp funcs 0..=9
    push_section(
        &mut comp,
        6,
        &encode_vec(&[
            alias_comp_ty(0, "tcp-socket"),
            alias_comp_fn(0, "[static]tcp-socket.create"),
            alias_comp_fn(0, "[method]tcp-socket.connect"),
            alias_comp_fn(0, "[method]tcp-socket.send"),
            alias_comp_fn(0, "[method]tcp-socket.receive"),
            alias_comp_fn(0, "[method]tcp-socket.local-address"),
            alias_comp_fn(0, "[method]tcp-socket.remote-address"),
            alias_comp_fn(0, "[method]tcp-socket.shutdown"),
            alias_comp_fn(0, "[method]tcp-socket.bind"),
            alias_comp_fn(0, "[method]tcp-socket.listen"),
            alias_comp_fn(1, "resolve-addresses"),
        ]),
    );

    // Types 18=own<tcp-socket>, 19=stream<own<tcp-socket>>
    push_section(
        &mut comp,
        7,
        &encode_vec(&[enc_own(17), enc_stream(Some(Vt::Idx(18)))]),
    );

    // Core funcs: 0=realloc, 1..=10=lowered imports, 11=resource.drop(17), 12..=24=async builtins, 25..=26=task.return
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            canon_lower(0, &[opt_mem(0)]),
            canon_lower(1, &[opt_mem(0), opt_async()]),
            canon_lower(2, &[opt_mem(0), opt_async()]),
            canon_lower(3, &[opt_mem(0)]),
            canon_lower(4, &[opt_mem(0)]),
            canon_lower(5, &[opt_mem(0)]),
            canon_lower(6, &[opt_mem(0)]),
            canon_lower(7, &[opt_mem(0)]),
            canon_lower(8, &[opt_mem(0)]),
            canon_lower(9, &[opt_mem(0), opt_realloc(0), opt_async()]),
            vec![0x03, 17],                     // 11: resource.drop tcp-socket
            vec![0x0e, 0x01],                   // 12: stream.new u8
            vec![0x10, 0x01, 0x01, 0x03, 0x00], // 13: stream.write u8
            vec![0x0f, 0x01, 0x01, 0x03, 0x00], // 14: stream.read u8
            vec![0x13, 0x01],                   // 15: stream.drop-readable u8
            vec![0x14, 0x01],                   // 16: stream.drop-writable u8
            vec![0x0f, 19, 0x01, 0x03, 0x00],   // 17: stream.read own<tcp-socket>
            vec![0x13, 19],                     // 18: stream.drop-readable own<tcp-socket>
            vec![0x16, 0x03, 0x01, 0x03, 0x00], // 19: future.read
            vec![0x1a, 0x03],                   // 20: future.drop-readable
            vec![0x1f],                         // 21: waitable-set.new
            vec![0x23],                         // 22: waitable.join
            vec![0x20, 0x00, 0x00],             // 23: waitable-set.wait
            vec![0x22],                         // 24: waitable-set.drop
            vec![0x09, 0x00, COMP_STRING, 0x01, 0x03, 0x00], // 25: task.return string
            vec![0x09, 0x00, COMP_U32, 0x00],   // 26: task.return u32
        ]),
    );

    let env = core_bag_env(
        Some(0),
        &[
            ("tcp_create", 1),
            ("tcp_connect", 2),
            ("tcp_send", 3),
            ("tcp_receive", 4),
            ("tcp_local", 5),
            ("tcp_remote", 6),
            ("tcp_shutdown", 7),
            ("tcp_bind", 8),
            ("tcp_listen", 9),
            ("resolve", 10),
            ("sock_drop", 11),
            ("su8_new", 12),
            ("su8_write", 13),
            ("su8_read", 14),
            ("su8_drop_r", 15),
            ("su8_drop_w", 16),
            ("stcp_read", 17),
            ("stcp_drop_r", 18),
            ("f_read", 19),
            ("f_drop_r", 20),
            ("wset_new", 21),
            ("wjoin", 22),
            ("wwait", 23),
            ("wset_drop", 24),
            ("task_ret_str", 25),
            ("task_ret_u32", 26),
        ],
    );
    push_section(
        &mut comp,
        2,
        &encode_vec(&[env, core_inst_mod_with_env(1, 1)]),
    );

    push_section(
        &mut comp,
        6,
        &encode_vec(&[
            alias_core_fn(2, "tcp_echo"),
            alias_core_fn(2, "check_denied"),
            alias_core_fn(2, "tcp_listen_accept"),
        ]),
    );

    // Lift core funcs 27, 28, 29 -> comp funcs 10, 11, 12
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            canon_lift(27, &[opt_mem(0), opt_async()], 14),
            canon_lift(28, &[opt_mem(0), opt_async()], 15),
            canon_lift(29, &[opt_mem(0), opt_async()], 16),
        ]),
    );

    let mut exps = Vec::new();
    for &(n, idx) in &[
        ("tcp-echo", 10u32),
        ("check-denied", 11u32),
        ("tcp-listen-accept", 12u32),
    ] {
        let mut e = vec![0x00];
        push_str(&mut e, n);
        e.push(0x01);
        push_u32(&mut e, idx);
        e.push(0x00);
        exps.push(e);
    }
    push_section(&mut comp, 11, &encode_vec(&exps));
    comp
}

#[test]
fn wasi_p3_sockets_default_deny_and_async_loopback_tcp_over_reactor() {
    let engine = Engine::new(&Config::new()).expect("engine");
    let component = NativeComponent::from_binary(&engine, &build_sockets_p3_client_component())
        .expect("compile sockets component");

    // 1) Default-deny policy rejects connect, bind, and resolve-addresses with `access-denied`!
    let mut deny_linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p3_to_linker(&mut deny_linker, |ctx| ctx).expect("add wasi p3 default-deny");
    let mut deny_store = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let deny_inst = deny_linker
        .instantiate(&mut deny_store, &component)
        .expect("instantiate deny");
    let rt = AsyncComponentRuntime::new();
    let denied_mask = rt
        .block_on(deny_inst.call_async(&mut deny_store, "check-denied", &[ComponentVal::U16(8080)]))
        .expect("check-denied");
    assert_eq!(
        denied_mask,
        Some(ComponentVal::U32(7)),
        "connect, bind, and resolve-addresses must all return access-denied under DenyAll"
    );

    // 2) Loopback echo server with delayed reply forcing OsReactor suspension on receive()!
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind echo server");
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut conn, _) = listener.accept().expect("accept");
        let mut req = Vec::new();
        conn.read_to_end(&mut req).expect("read req");
        assert_eq!(&req, b"ping-p3");
        thread::sleep(Duration::from_millis(20));
        conn.write_all(b"pong-p3").expect("write pong");
        conn.flush().expect("flush");
    });

    let mut allow_linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p3_with_config_to_linker(
        &mut allow_linker,
        WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly),
        |ctx| ctx,
    )
    .expect("add wasi p3 loopback");
    let mut allow_store = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let allow_inst = allow_linker
        .instantiate(&mut allow_store, &component)
        .expect("instantiate allow");

    let reply = rt
        .block_on(allow_inst.call_async(&mut allow_store, "tcp-echo", &[ComponentVal::U16(port)]))
        .expect("tcp-echo");
    server.join().expect("server thread");
    assert_eq!(reply, Some(ComponentVal::String("pong-p3".into())));

    // 3) TCP bind + listen returning `stream<own<tcp-socket>>` + self-connect accept!
    let bound_port = rt
        .block_on(allow_inst.call_async(&mut allow_store, "tcp-listen-accept", &[]))
        .expect("tcp-listen-accept");
    let Some(ComponentVal::U32(p)) = bound_port else {
        panic!("expected bound port u32");
    };
    assert!(p > 0, "ephemeral bound port must be non-zero");
}

// =============================================================================
// 6. WASI 0.3 HTTP (`fields`, `request`, `response`, `client::send` via stream<u8>)
// =============================================================================

#[test]
fn wasi_p3_http_default_deny_and_async_loopback_client_send_via_stream() {
    run_wasi_p3_http_plain_test();
}

fn build_http_p3_component_exact(use_https: bool) -> Vec<u8> {
    let mem_mod = build_mem_realloc_module(2, 16_384);
    let mut core = CoreMod::new();
    core.imp_mem("env", "memory", 1);

    let ty_v_i32 = core.ty(&[], &[CORE_I32]);
    let ty_v_i64 = core.ty(&[], &[CORE_I64]);
    let ty_i32_v = core.ty(&[CORE_I32], &[]);
    let ty_i32_i32 = core.ty(&[CORE_I32], &[CORE_I32]);
    let ty_2i32_v = core.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_2i32_i32 = core.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_3i32_i32 = core.ty(&[CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_3i32_v = core.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_4i32_i32 = core.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_5i32_i32 = core.ty(
        &[CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32],
        &[CORE_I32],
    );
    let ty_6i32_v = core.ty(&[CORE_I32; 6], &[]);
    let ty_7i32_v = core.ty(&[CORE_I32; 7], &[]);

    let f_fields_new = core.imp_fn("env", "fields_new", ty_v_i32);
    let f_fields_append = core.imp_fn("env", "fields_append", ty_6i32_v);
    let f_fields_has = core.imp_fn("env", "fields_has", ty_3i32_i32);
    let f_fields_drop = core.imp_fn("env", "fields_drop", ty_i32_v);
    let f_req_new = core.imp_fn("env", "req_new", ty_7i32_v);
    let f_req_set_method = core.imp_fn("env", "req_set_method", ty_4i32_i32);
    let f_req_set_scheme = core.imp_fn("env", "req_set_scheme", ty_5i32_i32); // self, is_some, disc, ptr, len -> i32
    let f_req_set_auth = core.imp_fn("env", "req_set_auth", ty_4i32_i32);
    let f_req_set_path = core.imp_fn("env", "req_set_path", ty_4i32_i32);
    let f_resp_status = core.imp_fn("env", "resp_status", ty_i32_i32);
    let f_resp_headers = core.imp_fn("env", "resp_headers", ty_i32_i32);
    let f_resp_consume = core.imp_fn("env", "resp_consume", ty_3i32_v);
    let f_client_send = core.imp_fn("env", "client_send", ty_2i32_i32);
    let f_su8_new = core.imp_fn("env", "su8_new", ty_v_i64);
    let f_su8_write = core.imp_fn("env", "su8_write", ty_3i32_i32);
    let f_su8_read = core.imp_fn("env", "su8_read", ty_3i32_i32);
    let f_su8_drop_r = core.imp_fn("env", "su8_drop_r", ty_i32_v);
    let f_su8_drop_w = core.imp_fn("env", "su8_drop_w", ty_i32_v);
    let f_ftr_new = core.imp_fn("env", "ftr_new", ty_v_i64);
    let f_ftr_read = core.imp_fn("env", "ftr_read", ty_2i32_i32);
    let f_ftr_drop_r = core.imp_fn("env", "ftr_drop_r", ty_i32_v);
    let f_ftr_drop_w = core.imp_fn("env", "ftr_drop_w", ty_i32_v);
    let f_fdone_new = core.imp_fn("env", "fdone_new", ty_v_i64);
    let f_fdone_drop_r = core.imp_fn("env", "fdone_drop_r", ty_i32_v);
    let f_fdone_drop_w = core.imp_fn("env", "fdone_drop_w", ty_i32_v);
    let f_task_ret_str = core.imp_fn("env", "task_ret_str", ty_2i32_v);
    let f_task_ret_u32 = core.imp_fn("env", "task_ret_u32", ty_i32_v);

    core.data(1024, b"x-test");
    core.data(1032, b"wasi-p3");
    core.data(1048, b"req-body-03");
    core.data(1064, b"/v3/echo");
    core.data(1080, b"x-reply");

    let mut b = Vec::new();
    call(&mut b, f_fields_new);
    local_tee(&mut b, 2);
    i32_const(&mut b, 1024);
    i32_const(&mut b, 6);
    i32_const(&mut b, 1032);
    i32_const(&mut b, 7);
    i32_const(&mut b, 64);
    call(&mut b, f_fields_append);

    call(&mut b, f_su8_new);
    local_tee(&mut b, 14);
    b.push(0xa7);
    local_set(&mut b, 3);
    local_get(&mut b, 14);
    i64_const(&mut b, 32);
    b.push(0x88);
    b.push(0xa7);
    local_set(&mut b, 4);
    local_get(&mut b, 4);
    i32_const(&mut b, 1048);
    i32_const(&mut b, 11);
    call(&mut b, f_su8_write);
    b.push(0x1a);
    local_get(&mut b, 4);
    call(&mut b, f_su8_drop_w);

    call(&mut b, f_ftr_new);
    local_tee(&mut b, 14);
    b.push(0xa7);
    local_set(&mut b, 5);
    local_get(&mut b, 14);
    i64_const(&mut b, 32);
    b.push(0x88);
    b.push(0xa7);
    local_set(&mut b, 6);
    local_get(&mut b, 6);
    call(&mut b, f_ftr_drop_w);

    local_get(&mut b, 2);
    i32_const(&mut b, 1);
    local_get(&mut b, 3);
    local_get(&mut b, 5);
    i32_const(&mut b, 0);
    i32_const(&mut b, 0);
    i32_const(&mut b, 96);
    call(&mut b, f_req_new);
    i32_const(&mut b, 96);
    i32_load(&mut b, 0);
    local_set(&mut b, 7);
    i32_const(&mut b, 96);
    i32_load(&mut b, 4);
    local_set(&mut b, 8);

    // set-method(POST = 2)
    local_get(&mut b, 7);
    i32_const(&mut b, 2);
    i32_const(&mut b, 0);
    i32_const(&mut b, 0);
    call(&mut b, f_req_set_method);
    b.push(0x1a);

    // set-scheme(Some(HTTP=0 or HTTPS=1))
    local_get(&mut b, 7);
    i32_const(&mut b, 1);
    i32_const(&mut b, i32::from(use_https));
    i32_const(&mut b, 0);
    i32_const(&mut b, 0);
    call(&mut b, f_req_set_scheme);
    b.push(0x1a);

    // set-authority(Some(auth))
    local_get(&mut b, 7);
    i32_const(&mut b, 1);
    local_get(&mut b, 0);
    local_get(&mut b, 1);
    call(&mut b, f_req_set_auth);
    b.push(0x1a);

    // set-path-with-query(Some("/v3/echo"))
    local_get(&mut b, 7);
    i32_const(&mut b, 1);
    i32_const(&mut b, 1064);
    i32_const(&mut b, 8);
    call(&mut b, f_req_set_path);
    b.push(0x1a);

    // client::send(req, retptr=128)
    local_get(&mut b, 7);
    i32_const(&mut b, 128);
    call(&mut b, f_client_send);
    b.push(0x1a);
    local_get(&mut b, 8);
    call(&mut b, f_fdone_drop_r);

    i32_const(&mut b, 128);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    i32_const(&mut b, 128);
    i32_load(&mut b, 8);
    local_set(&mut b, 9);

    // status == 201
    local_get(&mut b, 9);
    call(&mut b, f_resp_status);
    i32_const(&mut b, 201);
    b.push(0x47);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // headers has "x-reply"
    local_get(&mut b, 9);
    call(&mut b, f_resp_headers);
    local_tee(&mut b, 10);
    i32_const(&mut b, 1080);
    i32_const(&mut b, 7);
    call(&mut b, f_fields_has);
    b.push(0x45);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    local_get(&mut b, 10);
    call(&mut b, f_fields_drop);

    call(&mut b, f_fdone_new);
    local_tee(&mut b, 14);
    b.push(0xa7);
    local_set(&mut b, 8);
    local_get(&mut b, 14);
    i64_const(&mut b, 32);
    b.push(0x88);
    b.push(0xa7);
    call(&mut b, f_fdone_drop_w);

    // response.consume-body(resp, done_r, retptr=256)
    local_get(&mut b, 9);
    local_get(&mut b, 8);
    i32_const(&mut b, 256);
    call(&mut b, f_resp_consume);
    i32_const(&mut b, 256);
    i32_load(&mut b, 0);
    local_set(&mut b, 11);
    i32_const(&mut b, 256);
    i32_load(&mut b, 4);
    local_set(&mut b, 12);

    // Drain body from native WASI 0.3 stream<u8> into 2048
    local_get(&mut b, 11);
    i32_const(&mut b, 2048);
    i32_const(&mut b, 128);
    call(&mut b, f_su8_read);
    i32_const(&mut b, 4);
    b.push(0x76);
    local_set(&mut b, 13);
    local_get(&mut b, 11);
    call(&mut b, f_su8_drop_r);

    // Read & drop trailers future -> verify Ok
    local_get(&mut b, 12);
    i32_const(&mut b, 320);
    call(&mut b, f_ftr_read);
    b.push(0x1a);
    local_get(&mut b, 12);
    call(&mut b, f_ftr_drop_r);
    i32_const(&mut b, 320);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    i32_const(&mut b, 2048);
    local_get(&mut b, 13);
    call(&mut b, f_task_ret_str);
    b.push(0x0b);
    let f_fetch = core.func(ty_2i32_v, &[(12, CORE_I32), (1, CORE_I64)], b);
    core.exp_fn("fetch", f_fetch);

    // check_denied(auth_ptr, auth_len) -> returns error-code discriminant (15 = HTTP-request-denied)
    let mut bd = Vec::new();
    call(&mut bd, f_fields_new);
    local_set(&mut bd, 2);
    call(&mut bd, f_ftr_new);
    local_tee(&mut bd, 6);
    bd.push(0xa7);
    local_set(&mut bd, 3);
    local_get(&mut bd, 6);
    i64_const(&mut bd, 32);
    bd.push(0x88);
    bd.push(0xa7);
    call(&mut bd, f_ftr_drop_w);
    local_get(&mut bd, 2);
    i32_const(&mut bd, 0);
    i32_const(&mut bd, 0);
    local_get(&mut bd, 3);
    i32_const(&mut bd, 0);
    i32_const(&mut bd, 0);
    i32_const(&mut bd, 96);
    call(&mut bd, f_req_new);
    i32_const(&mut bd, 96);
    i32_load(&mut bd, 0);
    local_set(&mut bd, 4);
    i32_const(&mut bd, 96);
    i32_load(&mut bd, 4);
    local_set(&mut bd, 5);
    local_get(&mut bd, 4);
    i32_const(&mut bd, 1);
    local_get(&mut bd, 0);
    local_get(&mut bd, 1);
    call(&mut bd, f_req_set_auth);
    bd.push(0x1a);
    local_get(&mut bd, 4);
    i32_const(&mut bd, 128);
    call(&mut bd, f_client_send);
    bd.push(0x1a);
    local_get(&mut bd, 5);
    call(&mut bd, f_fdone_drop_r);
    i32_const(&mut bd, 128);
    i32_load8_u(&mut bd, 0);
    i32_const(&mut bd, 1);
    bd.push(0x47);
    bd.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);
    i32_const(&mut bd, 128);
    i32_load8_u(&mut bd, 8);
    call(&mut bd, f_task_ret_u32);
    bd.push(0x0b);
    let f_denied = core.func(ty_2i32_v, &[(4, CORE_I32), (1, CORE_I64)], bd);
    core.exp_fn("check_denied", f_denied);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod);
    push_section(&mut comp, 1, &core.finish());
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));
    push_section(
        &mut comp,
        6,
        &encode_vec(&[alias_core_mem(0, "memory"), alias_core_fn(0, "realloc")]),
    );

    let t_su8 = enc_stream(Some(Vt::Prim(COMP_U8)));

    let mut ib_ht = InstTypeBuilder::new();
    let r_fields = ib_ht.export_resource("fields");
    let r_opts = ib_ht.export_resource("request-options");
    let r_req = ib_ht.export_resource("request");
    let r_resp = ib_ht.export_resource("response");
    let o_fields = ib_ht.ty(enc_own(r_fields));
    let b_fields = ib_ht.ty(enc_borrow(r_fields));
    let o_opts = ib_ht.ty(enc_own(r_opts));
    let o_req = ib_ht.ty(enc_own(r_req));
    let b_req = ib_ht.ty(enc_borrow(r_req));
    let o_resp = ib_ht.ty(enc_own(r_resp));
    let b_resp = ib_ht.ty(enc_borrow(r_resp));
    let i_su8 = ib_ht.alias_outer_ty(0);
    let i_osu8 = ib_ht.ty(enc_option(Vt::Idx(i_su8)));
    let i_oopts = ib_ht.ty(enc_option(Vt::Idx(o_opts)));
    let i_ostr = ib_ht.ty(enc_option(Vt::Prim(COMP_STRING)));
    let i_lu8 = ib_ht.ty(enc_list(Vt::Prim(COMP_U8)));
    let i_herr = ib_ht.ty(enc_variant(&[
        ("invalid-syntax", None),
        ("forbidden", None),
        ("immutable", None),
        ("size-exceeded", None),
        ("other", Some(Vt::Idx(i_ostr))),
    ]));
    let i_res_herr = ib_ht.ty(enc_result(None, Some(Vt::Idx(i_herr))));
    let i_res_unit = ib_ht.ty(enc_result(None, None));
    let i_http_err = enc_http_error_variant(&mut ib_ht);
    let i_http_err_exp = ib_ht.export_eq_type("error-code", i_http_err);
    let i_res_done = ib_ht.ty(enc_result(None, Some(Vt::Idx(i_http_err_exp))));
    let i_fdone = ib_ht.ty(enc_future(Some(Vt::Idx(i_res_done))));
    let i_of = ib_ht.ty(enc_option(Vt::Idx(o_fields)));
    let i_res_tr = ib_ht.ty(enc_result(
        Some(Vt::Idx(i_of)),
        Some(Vt::Idx(i_http_err_exp)),
    ));
    let i_ftr = ib_ht.ty(enc_future(Some(Vt::Idx(i_res_tr))));
    let i_method = ib_ht.ty(enc_variant(&[
        ("get", None),
        ("head", None),
        ("post", None),
        ("put", None),
        ("delete", None),
        ("connect", None),
        ("options", None),
        ("trace", None),
        ("patch", None),
        ("other", Some(Vt::Prim(COMP_STRING))),
    ]));
    let i_scheme = ib_ht.ty(enc_variant(&[
        ("HTTP", None),
        ("HTTPS", None),
        ("other", Some(Vt::Prim(COMP_STRING))),
    ]));
    let i_oscheme = ib_ht.ty(enc_option(Vt::Idx(i_scheme)));
    let i_req_tup = ib_ht.ty(enc_tuple(&[Vt::Idx(o_req), Vt::Idx(i_fdone)]));
    let i_consume_tup = ib_ht.ty(enc_tuple(&[Vt::Idx(i_su8), Vt::Idx(i_ftr)]));

    let tf_f_new = ib_ht.ty(enc_func_ty(false, &[], Some(Vt::Idx(o_fields))));
    let tf_f_app = ib_ht.ty(enc_func_ty(
        false,
        &[
            ("self", Vt::Idx(b_fields)),
            ("name", Vt::Prim(COMP_STRING)),
            ("value", Vt::Idx(i_lu8)),
        ],
        Some(Vt::Idx(i_res_herr)),
    ));
    let tf_f_has = ib_ht.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_fields)), ("name", Vt::Prim(COMP_STRING))],
        Some(Vt::Prim(COMP_BOOL)),
    ));
    let tf_r_new = ib_ht.ty(enc_func_ty(
        false,
        &[
            ("headers", Vt::Idx(o_fields)),
            ("contents", Vt::Idx(i_osu8)),
            ("trailers", Vt::Idx(i_ftr)),
            ("options", Vt::Idx(i_oopts)),
        ],
        Some(Vt::Idx(i_req_tup)),
    ));
    let tf_r_sm = ib_ht.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_req)), ("method", Vt::Idx(i_method))],
        Some(Vt::Idx(i_res_unit)),
    ));
    let tf_r_ss = ib_ht.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_req)), ("scheme", Vt::Idx(i_oscheme))],
        Some(Vt::Idx(i_res_unit)),
    ));
    let tf_r_sa = ib_ht.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_req)), ("authority", Vt::Idx(i_ostr))],
        Some(Vt::Idx(i_res_unit)),
    ));
    let tf_r_sp = ib_ht.ty(enc_func_ty(
        false,
        &[
            ("self", Vt::Idx(b_req)),
            ("path-with-query", Vt::Idx(i_ostr)),
        ],
        Some(Vt::Idx(i_res_unit)),
    ));
    let tf_rp_st = ib_ht.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_resp))],
        Some(Vt::Prim(COMP_U16)),
    ));
    let tf_rp_hd = ib_ht.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(b_resp))],
        Some(Vt::Idx(o_fields)),
    ));
    let tf_rp_cb = ib_ht.ty(enc_func_ty(
        false,
        &[("this", Vt::Idx(o_resp)), ("res", Vt::Idx(i_fdone))],
        Some(Vt::Idx(i_consume_tup)),
    ));

    ib_ht.export_func("[constructor]fields", tf_f_new);
    ib_ht.export_func("[method]fields.append", tf_f_app);
    ib_ht.export_func("[method]fields.has", tf_f_has);
    ib_ht.export_func("[static]request.new", tf_r_new);
    ib_ht.export_func("[method]request.set-method", tf_r_sm);
    ib_ht.export_func("[method]request.set-scheme", tf_r_ss);
    ib_ht.export_func("[method]request.set-authority", tf_r_sa);
    ib_ht.export_func("[method]request.set-path-with-query", tf_r_sp);
    ib_ht.export_func("[method]response.get-status-code", tf_rp_st);
    ib_ht.export_func("[method]response.get-headers", tf_rp_hd);
    ib_ht.export_func("[static]response.consume-body", tf_rp_cb);
    let ty_http_types = ib_ht.finish();

    push_section(&mut comp, 7, &encode_vec(&[t_su8, ty_http_types]));
    push_section(
        &mut comp,
        10,
        &encode_vec(&[import_inst(WASI_P3_HTTP_TYPES, 1)]),
    );

    // Alias types 2=fields, 3=request, 4=response, 5=error-code
    push_section(
        &mut comp,
        6,
        &encode_vec(&[
            alias_comp_ty(0, "fields"),
            alias_comp_ty(0, "request"),
            alias_comp_ty(0, "response"),
            alias_comp_ty(0, "error-code"),
        ]),
    );

    let mut ib_cli = InstTypeBuilder::new();
    let c_req = ib_cli.alias_outer_ty(3);
    let c_resp = ib_cli.alias_outer_ty(4);
    let c_err = ib_cli.alias_outer_ty(5);
    let c_oreq = ib_cli.ty(enc_own(c_req));
    let c_oresp = ib_cli.ty(enc_own(c_resp));
    let c_res = ib_cli.ty(enc_result(Some(Vt::Idx(c_oresp)), Some(Vt::Idx(c_err))));
    let c_fn = ib_cli.ty(enc_func_ty(
        true,
        &[("request", Vt::Idx(c_oreq))],
        Some(Vt::Idx(c_res)),
    ));
    ib_cli.export_func("send", c_fn);
    let ty_client = ib_cli.finish(); // 6

    let t_own_f = enc_own(2); // 7
    let t_opt_f = enc_option(Vt::Idx(7)); // 8
    let t_res_tr = enc_result(Some(Vt::Idx(8)), Some(Vt::Idx(5))); // 9
    let t_fut_tr = enc_future(Some(Vt::Idx(9))); // 10
    let t_res_done = enc_result(None, Some(Vt::Idx(5))); // 11
    let t_fut_done = enc_future(Some(Vt::Idx(11))); // 12
    let ty_fetch_exp = enc_func_ty(
        true,
        &[("authority", Vt::Prim(COMP_STRING))],
        Some(Vt::Prim(COMP_STRING)),
    ); // 13
    let ty_denied_exp = enc_func_ty(
        true,
        &[("authority", Vt::Prim(COMP_STRING))],
        Some(Vt::Prim(COMP_U32)),
    ); // 14

    push_section(
        &mut comp,
        7,
        &encode_vec(&[
            ty_client,
            t_own_f,
            t_opt_f,
            t_res_tr,
            t_fut_tr,
            t_res_done,
            t_fut_done,
            ty_fetch_exp,
            ty_denied_exp,
        ]),
    );

    push_section(
        &mut comp,
        10,
        &encode_vec(&[import_inst(WASI_P3_HTTP_CLIENT, 6)]),
    );

    push_section(
        &mut comp,
        6,
        &encode_vec(&[
            alias_comp_fn(0, "[constructor]fields"),
            alias_comp_fn(0, "[method]fields.append"),
            alias_comp_fn(0, "[method]fields.has"),
            alias_comp_fn(0, "[static]request.new"),
            alias_comp_fn(0, "[method]request.set-method"),
            alias_comp_fn(0, "[method]request.set-scheme"),
            alias_comp_fn(0, "[method]request.set-authority"),
            alias_comp_fn(0, "[method]request.set-path-with-query"),
            alias_comp_fn(0, "[method]response.get-status-code"),
            alias_comp_fn(0, "[method]response.get-headers"),
            alias_comp_fn(0, "[static]response.consume-body"),
            alias_comp_fn(1, "send"),
        ]),
    );

    // Core funcs: 0=realloc, 1..=12=lowered imports, 13=fields.drop, 14..=25=async builtins, 26..=27=task.return
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            canon_lower(0, &[]),
            canon_lower(1, &[opt_mem(0), opt_realloc(0)]),
            canon_lower(2, &[opt_mem(0)]),
            canon_lower(3, &[opt_mem(0)]),
            canon_lower(4, &[opt_mem(0)]),
            canon_lower(5, &[opt_mem(0)]),
            canon_lower(6, &[opt_mem(0)]),
            canon_lower(7, &[opt_mem(0)]),
            canon_lower(8, &[]),
            canon_lower(9, &[]),
            canon_lower(10, &[opt_mem(0)]),
            canon_lower(11, &[opt_mem(0), opt_realloc(0), opt_async()]),
            vec![0x03, 0x02],                             // 13: resource.drop fields
            vec![0x0e, 0x00],                             // 14: stream.new u8
            vec![0x10, 0x00, 0x01, 0x03, 0x00],           // 15: stream.write u8
            vec![0x0f, 0x00, 0x01, 0x03, 0x00],           // 16: stream.read u8
            vec![0x13, 0x00],                             // 17: stream.drop-readable u8
            vec![0x14, 0x00],                             // 18: stream.drop-writable u8
            vec![0x15, 10],                               // 19: future.new trailers
            vec![0x16, 10, 0x02, 0x03, 0x00, 0x04, 0x00], // 20: future.read trailers
            vec![0x1a, 10],                               // 21: future.drop-readable trailers
            vec![0x1b, 10],                               // 22: future.drop-writable trailers
            vec![0x15, 12],                               // 23: future.new done
            vec![0x1a, 12],                               // 24: future.drop-readable done
            vec![0x1b, 12],                               // 25: future.drop-writable done
            vec![0x09, 0x00, COMP_STRING, 0x01, 0x03, 0x00], // 26: task.return string
            vec![0x09, 0x00, COMP_U32, 0x00],             // 27: task.return u32
        ]),
    );

    let env = core_bag_env(
        Some(0),
        &[
            ("fields_new", 1),
            ("fields_append", 2),
            ("fields_has", 3),
            ("req_new", 4),
            ("req_set_method", 5),
            ("req_set_scheme", 6),
            ("req_set_auth", 7),
            ("req_set_path", 8),
            ("resp_status", 9),
            ("resp_headers", 10),
            ("resp_consume", 11),
            ("client_send", 12),
            ("fields_drop", 13),
            ("su8_new", 14),
            ("su8_write", 15),
            ("su8_read", 16),
            ("su8_drop_r", 17),
            ("su8_drop_w", 18),
            ("ftr_new", 19),
            ("ftr_read", 20),
            ("ftr_drop_r", 21),
            ("ftr_drop_w", 22),
            ("fdone_new", 23),
            ("fdone_drop_r", 24),
            ("fdone_drop_w", 25),
            ("task_ret_str", 26),
            ("task_ret_u32", 27),
        ],
    );
    push_section(
        &mut comp,
        2,
        &encode_vec(&[env, core_inst_mod_with_env(1, 1)]),
    );

    push_section(
        &mut comp,
        6,
        &encode_vec(&[alias_core_fn(2, "fetch"), alias_core_fn(2, "check_denied")]),
    );

    // Lift core funcs 28, 29 -> comp funcs 12, 13
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            canon_lift(28, &[opt_mem(0), opt_realloc(0), opt_async()], 13),
            canon_lift(29, &[opt_mem(0), opt_realloc(0), opt_async()], 14),
        ]),
    );

    let mut exps = Vec::new();
    for &(n, idx) in &[("fetch", 12u32), ("check-denied", 13u32)] {
        let mut e = vec![0x00];
        push_str(&mut e, n);
        e.push(0x01);
        push_u32(&mut e, idx);
        e.push(0x00);
        exps.push(e);
    }
    push_section(&mut comp, 11, &encode_vec(&exps));
    comp
}

fn run_wasi_p3_http_plain_test() {
    let engine = Engine::new(&Config::new()).expect("engine");
    let component = NativeComponent::from_binary(&engine, &build_http_p3_component_exact(false))
        .expect("compile http component");
    let rt = AsyncComponentRuntime::new();

    // 1) Default-deny policy rejects outbound HTTP with HTTP-request-denied (discriminant 15)!
    let mut deny_linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p3_to_linker(&mut deny_linker, |ctx| ctx).expect("add wasi p3 default-deny");
    let mut deny_store = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let deny_inst = deny_linker
        .instantiate(&mut deny_store, &component)
        .expect("instantiate deny http");
    let err_disc = rt
        .block_on(deny_inst.call_async(
            &mut deny_store,
            "check-denied",
            &[ComponentVal::String("127.0.0.1:8080".into())],
        ))
        .expect("check-denied");
    assert_eq!(
        err_disc,
        Some(ComponentVal::U32(15)),
        "expected HTTP-request-denied (15) under default-deny WasiNetPolicy"
    );
    assert_eq!(deny_inst.async_state().lock().unwrap().live_handles(), 0);

    // 2) Live loopback HTTP/1.1 POST server + native WASI 0.3 stream<u8> request/response body!
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind http server");
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept http");
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = stream.read(&mut tmp).expect("read http req");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(11).any(|w| w == b"req-body-03") {
                break;
            }
        }
        let req_str = String::from_utf8_lossy(&buf);
        assert!(
            req_str.starts_with("POST /v3/echo HTTP/1.1\r\n"),
            "req: {req_str}"
        );
        assert!(
            req_str.to_ascii_lowercase().contains("x-test: wasi-p3"),
            "req: {req_str}"
        );
        assert!(req_str.ends_with("req-body-03"), "req: {req_str}");

        let body = b"hello-from-wasi-http-0.3";
        let resp = format!(
            "HTTP/1.1 201 Created\r\nx-reply: ok-p3\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(resp.as_bytes()).expect("write resp head");
        stream.write_all(body).expect("write resp body");
        stream.flush().expect("flush");
    });

    let mut allow_linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p3_with_config_to_linker(
        &mut allow_linker,
        WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly),
        |ctx| ctx,
    )
    .expect("add wasi p3 http loopback");
    let mut allow_store = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let allow_inst = allow_linker
        .instantiate(&mut allow_store, &component)
        .expect("instantiate http");

    let authority = format!("127.0.0.1:{port}");
    let body = rt
        .block_on(allow_inst.call_async(
            &mut allow_store,
            "fetch",
            &[ComponentVal::String(authority)],
        ))
        .expect("http fetch");
    server.join().expect("http server");
    assert_eq!(
        body,
        Some(ComponentVal::String("hello-from-wasi-http-0.3".into()))
    );
    assert_eq!(allow_inst.async_state().lock().unwrap().live_handles(), 0);
    assert_eq!(allow_inst.async_state().lock().unwrap().buffered_items(), 0);
}

#[cfg(feature = "tls")]
#[test]
fn wasi_p3_http_client_send_over_https_tls_with_custom_ca() {
    use rcgen::{CertificateParams, PublicKeyData, SignatureAlgorithm, SigningKey};
    use ring::rand::{SecureRandom, SystemRandom};
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use std::sync::Arc;

    struct RingP256Key {
        key_pair: EcdsaKeyPair,
        pkcs8_der: Vec<u8>,
    }

    impl PublicKeyData for RingP256Key {
        fn der_bytes(&self) -> &[u8] {
            self.key_pair.public_key().as_ref()
        }

        fn algorithm(&self) -> &'static SignatureAlgorithm {
            &rcgen::PKCS_ECDSA_P256_SHA256
        }
    }

    impl SigningKey for RingP256Key {
        fn sign(&self, msg: &[u8]) -> std::result::Result<Vec<u8>, rcgen::Error> {
            let rng = SystemRandom::new();
            let sig = self
                .key_pair
                .sign(&rng, msg)
                .map_err(|_| rcgen::Error::RemoteKeyError)?;
            Ok(sig.as_ref().to_vec())
        }
    }

    let rng = SystemRandom::new();
    let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).expect("pkcs8");
    let pkcs8_der = doc.as_ref().to_vec();
    let key_pair =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8_der, &rng).expect("kp");
    let key = RingP256Key {
        key_pair,
        pkcs8_der,
    };

    let mut params = CertificateParams::new(vec!["localhost".to_owned()]).expect("cert params");
    let mut serial = [0u8; 8];
    rng.fill(&mut serial).expect("serial");
    serial[0] &= 0x7f;
    if serial == [0u8; 8] {
        serial[7] = 1;
    }
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
    let cert = params.self_signed(&key).expect("self_signed");
    let cert_pem = cert.pem().into_bytes();
    let cert_der = cert.der().clone();
    let priv_key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.pkcs8_der));

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_cfg = Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], priv_key)
            .expect("server cert"),
    );

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind https");
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (tcp, _) = listener.accept().expect("accept https");
        let conn = rustls::ServerConnection::new(server_cfg).expect("server conn");
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = tls.read(&mut tmp).expect("read https req");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(11).any(|w| w == b"req-body-03") {
                break;
            }
        }
        let body = b"hello-https-p3";
        let resp = format!(
            "HTTP/1.1 201 Created\r\nx-reply: tls-ok\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        tls.write_all(resp.as_bytes()).expect("write https head");
        tls.write_all(body).expect("write https body");
        tls.flush().expect("flush https");
    });

    let engine = Engine::new(&Config::new()).expect("engine");
    let component = NativeComponent::from_binary(&engine, &build_http_p3_component_exact(true))
        .expect("compile https component");
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    let cfg = WasiP2Config::new()
        .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
        .with_tls_use_webpki_roots(false)
        .with_tls_root_ca_pem(cert_pem);
    add_wasi_p3_with_config_to_linker(&mut linker, cfg, |ctx| ctx).expect("add wasi p3 https");

    let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let inst = linker
        .instantiate(&mut store, &component)
        .expect("instantiate https");
    let rt = AsyncComponentRuntime::new();
    let body = rt
        .block_on(inst.call_async(
            &mut store,
            "fetch",
            &[ComponentVal::String(format!("localhost:{port}"))],
        ))
        .expect("https fetch");
    server.join().expect("https server");
    assert_eq!(body, Some(ComponentVal::String("hello-https-p3".into())));
    assert_eq!(inst.async_state().lock().unwrap().live_handles(), 0);
}
