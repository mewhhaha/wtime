#![forbid(unsafe_code)]
//! Comprehensive integration tests for **wtime v0.7.0 Track 1**:
//!
//! 1. Pre-instantiated (`NativeComponentInstancePre`) + pooled (`PoolingAllocationConfig`)
//!    multi-worker HTTP server (`serve_wasi_http` / `serve_wasi_http_fallible`), upfront fail-fast
//!    validation (`max_fuel`, `epoch_timeout`, mismatched imports), `HttpRequestMetrics` telemetry,
//!    per-request fuel exhaustion & epoch preemption, graceful `shutdown` connection draining
//!    without blocking on idle Keep-Alive sockets, and `shutdown_timeout` enforcement.
//! 2. Official WASI Preview 3 (`wasi:http/handler@0.3.0` + SemVer `0.3.*`) HTTP server:
//!    - `run_wasi_p3_http_handler_async` & `run_wasi_p3_http_handler_with_config_async`
//!    - `serve_wasi_p3_http` / `serve_wasi_p3_http_fallible` with true post-`task.return` live
//!      chunked streaming + trailers + `done` completion future, streaming chunked incoming request
//!      body + trailers, Keep-Alive reuse, `HEAD` suppression, multi-worker concurrency + pooling,
//!      `HttpRequestMetrics`, and inbound TLS 1.3 (`--features tls`).
//! 3. Production `wtime-run` CLI auto-dispatch & operational hardening:
//!    - Auto-dispatching WASI Preview 3 CLI (`wasi:cli/run@0.3.0`)
//!    - Auto-dispatching Core Wasm `wasi:threads` (`env::memory` shared + `wasi::thread-spawn`)
//!    - `wtime-run serve` auto-dispatching WASI Preview 3 HTTP (`wasi:http/handler@0.3.0`) with
//!      `--pooling`, `--pooling-max-instances`, `--workers`, `--access-log`, and graceful `SIGTERM`
//!      draining via `ShutdownSignal` (`#[cfg(unix)]`).

use std::fs;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{Config, Engine, InstanceAllocationStrategy, PoolingAllocationConfig, Store};
use wtime_component_host::{
    AsyncComponentRuntime, COMPONENT_HEADER, CORE_WASM_HEADER, HttpRequest, HttpRequestMetrics,
    HttpServerConfig, NativeComponent, NativeComponentLinker, WASI_CLOCKS_MONOTONIC,
    WASI_HTTP_INCOMING_HANDLER, WASI_HTTP_TYPES, WASI_IO_POLL, WASI_IO_STREAMS, WASI_P3_CLI_RUN,
    WASI_P3_CLI_STDOUT, WASI_P3_CLOCKS_MONOTONIC, WASI_P3_HTTP_HANDLER, WASI_P3_HTTP_TYPES,
    WasiHostCtxBuilder, WasiP2Config, add_wasi_p3_to_linker, run_wasi_p3_http_handler_async,
    run_wasi_p3_http_handler_with_config_async, serve_wasi_http_fallible, serve_wasi_p3_http,
    serve_wasi_p3_http_fallible,
};

// =============================================================================
// Minimal Zero-Dep Binary Encoders (Core Wasm + Component Model + WASI 0.2/0.3)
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

fn push_i64(out: &mut Vec<u8>, mut v: i64) {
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

fn i32_const(b: &mut Vec<u8>, v: i32) {
    b.push(0x41);
    push_i32(b, v);
}

fn i64_const(b: &mut Vec<u8>, v: i64) {
    b.push(0x42);
    push_i64(b, v);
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

fn i32_store(b: &mut Vec<u8>, offset: u32) {
    b.extend_from_slice(&[0x36, 2]);
    push_u32(b, offset);
}

fn i32_store8(b: &mut Vec<u8>, offset: u32) {
    b.extend_from_slice(&[0x3a, 0]);
    push_u32(b, offset);
}

enum CoreImport {
    Func(u32),
    Memory {
        min: u32,
        max: Option<u32>,
        shared: bool,
    },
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
        self.imports.push((
            module.into(),
            name.into(),
            CoreImport::Memory {
                min: min_pages,
                max: None,
                shared: false,
            },
        ));
    }

    fn imp_shared_mem(&mut self, module: &str, name: &str, min_pages: u32, max_pages: u32) {
        self.imports.push((
            module.into(),
            name.into(),
            CoreImport::Memory {
                min: min_pages,
                max: Some(max_pages),
                shared: true,
            },
        ));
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

    fn add_bump_realloc(&mut self, name: &str, heap_start: i32) {
        let g_heap = self.global_i32_mut(heap_start);
        let ty = self.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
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
        let f = self.func(ty, &[(1, CORE_I32)], b);
        self.exp_fn(name, f);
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
                    CoreImport::Memory { min, max, shared } => {
                        s.push(0x02);
                        let flags = match (*shared, max.is_some()) {
                            (true, true) => 0x03,
                            (false, true) => 0x01,
                            (false, false) => 0x00,
                            (true, false) => 0x03,
                        };
                        s.push(flags);
                        push_u32(&mut s, *min);
                        if let Some(mx) = max {
                            push_u32(&mut s, *mx);
                        }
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
        if let Some(pages) = self.mem {
            let mut s = Vec::new();
            push_u32(&mut s, 1);
            s.push(0x00);
            push_u32(&mut s, pages);
            push_section(&mut out, 5, &s);
        }
        if !self.globals.is_empty() {
            let mut s = Vec::new();
            push_u32(&mut s, self.globals.len() as u32);
            for (vt, mutab, init) in &self.globals {
                s.push(*vt);
                s.push(u8::from(*mutab));
                s.extend_from_slice(init);
            }
            push_section(&mut out, 6, &s);
        }
        if !self.exports.is_empty() {
            let mut s = Vec::new();
            push_u32(&mut s, self.exports.len() as u32);
            for (name, kind, idx) in &self.exports {
                push_str(&mut s, name);
                s.push(*kind);
                push_u32(&mut s, *idx);
            }
            push_section(&mut out, 7, &s);
        }
        if !self.funcs.is_empty() {
            let mut s = Vec::new();
            push_u32(&mut s, self.funcs.len() as u32);
            for (_, locals, body) in &self.funcs {
                let mut fb = Vec::new();
                push_u32(&mut fb, locals.len() as u32);
                for &(cnt, vt) in locals {
                    push_u32(&mut fb, cnt);
                    fb.push(vt);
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

#[derive(Clone, Copy)]
enum Vt {
    Prim(u8),
    Idx(u32),
}

impl Vt {
    fn enc(self, out: &mut Vec<u8>) {
        match self {
            Self::Prim(b) => out.push(b),
            Self::Idx(i) => push_i64(out, i64::from(i)),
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

fn enc_http_header_error_variant(ib: &mut InstTypeBuilder) -> u32 {
    let opt_str = ib.ty(enc_option(Vt::Prim(COMP_STRING)));
    ib.ty(enc_variant(&[
        ("invalid-syntax", None),
        ("forbidden", None),
        ("immutable", None),
        ("size-exceeded", None),
        ("other", Some(Vt::Idx(opt_str))),
    ]))
}

fn enc_http_method_variant(ib: &mut InstTypeBuilder) -> u32 {
    ib.ty(enc_variant(&[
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
    ]))
}

#[derive(Clone, Copy)]
enum CanonOpt {
    Utf8,
    Memory(u32),
    Realloc(u32),
    Async,
}

impl CanonOpt {
    fn encode(self, out: &mut Vec<u8>) {
        match self {
            Self::Utf8 => out.push(0x00),
            Self::Memory(m) => {
                out.push(0x03);
                push_u32(out, m);
            }
            Self::Realloc(f) => {
                out.push(0x04);
                push_u32(out, f);
            }
            Self::Async => out.push(0x06),
        }
    }
}

struct CompBuilder {
    bytes: Vec<u8>,
    core_modules: u32,
    core_instances: u32,
    core_funcs: u32,
    core_mems: u32,
    comp_funcs: u32,
    comp_instances: u32,
    comp_types: u32,
}

impl CompBuilder {
    fn new() -> Self {
        Self {
            bytes: COMPONENT_HEADER.to_vec(),
            core_modules: 0,
            core_instances: 0,
            core_funcs: 0,
            core_mems: 0,
            comp_funcs: 0,
            comp_instances: 0,
            comp_types: 0,
        }
    }

    fn finish(self) -> Vec<u8> {
        self.bytes
    }

    fn core_module(&mut self, wasm: &[u8]) -> u32 {
        let idx = self.core_modules;
        self.core_modules += 1;
        push_section(&mut self.bytes, 1, wasm);
        idx
    }

    fn instantiate_core(&mut self, module_idx: u32, args: &[(&str, u32)]) -> u32 {
        let idx = self.core_instances;
        self.core_instances += 1;
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.push(0x00);
        push_u32(&mut p, module_idx);
        push_u32(&mut p, args.len() as u32);
        for &(name, inst_idx) in args {
            push_str(&mut p, name);
            p.push(0x12);
            push_u32(&mut p, inst_idx);
        }
        push_section(&mut self.bytes, 2, &p);
        idx
    }

    fn core_instance_from_exports(&mut self, items: &[(&str, u8, u32)]) -> u32 {
        let idx = self.core_instances;
        self.core_instances += 1;
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.push(0x01);
        push_u32(&mut p, items.len() as u32);
        for &(name, sort, item_idx) in items {
            push_str(&mut p, name);
            p.push(sort);
            push_u32(&mut p, item_idx);
        }
        push_section(&mut self.bytes, 2, &p);
        idx
    }

    fn instance_from_exports(&mut self, items: &[(&str, u8, u32)]) -> u32 {
        let idx = self.comp_instances;
        self.comp_instances += 1;
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.push(0x01);
        push_u32(&mut p, items.len() as u32);
        for &(name, sort, item_idx) in items {
            p.push(0x00);
            push_str(&mut p, name);
            p.push(sort);
            push_u32(&mut p, item_idx);
        }
        push_section(&mut self.bytes, 5, &p);
        idx
    }

    fn alias_core_func(&mut self, ci: u32, name: &str) -> u32 {
        let idx = self.core_funcs;
        self.core_funcs += 1;
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.extend_from_slice(&[0x00, 0x00, 0x01]);
        push_u32(&mut p, ci);
        push_str(&mut p, name);
        push_section(&mut self.bytes, 6, &p);
        idx
    }

    fn alias_core_memory(&mut self, ci: u32, name: &str) -> u32 {
        let idx = self.core_mems;
        self.core_mems += 1;
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.extend_from_slice(&[0x00, 0x02, 0x01]);
        push_u32(&mut p, ci);
        push_str(&mut p, name);
        push_section(&mut self.bytes, 6, &p);
        idx
    }

    fn alias_instance_func(&mut self, inst: u32, name: &str) -> u32 {
        let idx = self.comp_funcs;
        self.comp_funcs += 1;
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.extend_from_slice(&[0x01, 0x00]);
        push_u32(&mut p, inst);
        push_str(&mut p, name);
        push_section(&mut self.bytes, 6, &p);
        idx
    }

    fn alias_instance_type(&mut self, inst: u32, name: &str) -> u32 {
        let idx = self.comp_types;
        self.comp_types += 1;
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.extend_from_slice(&[0x03, 0x00]);
        push_u32(&mut p, inst);
        push_str(&mut p, name);
        push_section(&mut self.bytes, 6, &p);
        idx
    }

    fn add_type(&mut self, encoded: Vec<u8>) -> u32 {
        let idx = self.comp_types;
        self.comp_types += 1;
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.extend_from_slice(&encoded);
        push_section(&mut self.bytes, 7, &p);
        idx
    }

    fn empty_instance_type(&mut self) -> u32 {
        self.add_type(vec![0x42, 0x00])
    }

    fn instance_type_with_resources(&mut self, names: &[&str]) -> u32 {
        let mut ib = InstTypeBuilder::new();
        for &n in names {
            ib.export_resource(n);
        }
        self.add_type(ib.finish())
    }

    fn add_canon_core_func(&mut self, encoded: Vec<u8>) -> u32 {
        let idx = self.core_funcs;
        self.core_funcs += 1;
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.extend_from_slice(&encoded);
        push_section(&mut self.bytes, 8, &p);
        idx
    }

    fn canon_lower(&mut self, comp_fn: u32, opts: &[CanonOpt]) -> u32 {
        let mut c = vec![0x01, 0x00];
        push_u32(&mut c, comp_fn);
        push_u32(&mut c, opts.len() as u32);
        for opt in opts {
            opt.encode(&mut c);
        }
        self.add_canon_core_func(c)
    }

    fn lower_iface(&mut self, inst: u32, name: &str, opts: &[CanonOpt]) -> u32 {
        let f = self.alias_instance_func(inst, name);
        self.canon_lower(f, opts)
    }

    fn canon_lift(&mut self, core_fn: u32, opts: &[CanonOpt], ty_idx: u32) -> u32 {
        let idx = self.comp_funcs;
        self.comp_funcs += 1;
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.extend_from_slice(&[0x00, 0x00]);
        push_u32(&mut p, core_fn);
        push_u32(&mut p, opts.len() as u32);
        for opt in opts {
            opt.encode(&mut p);
        }
        push_u32(&mut p, ty_idx);
        push_section(&mut self.bytes, 8, &p);
        idx
    }

    fn canon_task_return(&mut self, result_ty: Vt, opts: &[CanonOpt]) -> u32 {
        let mut c = vec![0x09, 0x00];
        result_ty.enc(&mut c);
        push_u32(&mut c, opts.len() as u32);
        for opt in opts {
            opt.encode(&mut c);
        }
        self.add_canon_core_func(c)
    }

    fn canon_stream_new(&mut self, stream_ty: u32) -> u32 {
        let mut c = vec![0x0e];
        push_u32(&mut c, stream_ty);
        self.add_canon_core_func(c)
    }

    fn canon_stream_read(&mut self, stream_ty: u32, opts: &[CanonOpt]) -> u32 {
        let mut c = vec![0x0f];
        push_u32(&mut c, stream_ty);
        push_u32(&mut c, opts.len() as u32);
        for opt in opts {
            opt.encode(&mut c);
        }
        self.add_canon_core_func(c)
    }

    fn canon_stream_write(&mut self, stream_ty: u32, opts: &[CanonOpt]) -> u32 {
        let mut c = vec![0x10];
        push_u32(&mut c, stream_ty);
        push_u32(&mut c, opts.len() as u32);
        for opt in opts {
            opt.encode(&mut c);
        }
        self.add_canon_core_func(c)
    }

    fn canon_stream_drop_readable(&mut self, stream_ty: u32) -> u32 {
        let mut c = vec![0x13];
        push_u32(&mut c, stream_ty);
        self.add_canon_core_func(c)
    }

    fn canon_stream_drop_writable(&mut self, stream_ty: u32) -> u32 {
        let mut c = vec![0x14];
        push_u32(&mut c, stream_ty);
        self.add_canon_core_func(c)
    }

    fn canon_future_new(&mut self, fut_ty: u32) -> u32 {
        let mut c = vec![0x15];
        push_u32(&mut c, fut_ty);
        self.add_canon_core_func(c)
    }

    fn canon_future_read(&mut self, fut_ty: u32, opts: &[CanonOpt]) -> u32 {
        let mut c = vec![0x16];
        push_u32(&mut c, fut_ty);
        push_u32(&mut c, opts.len() as u32);
        for opt in opts {
            opt.encode(&mut c);
        }
        self.add_canon_core_func(c)
    }

    fn canon_future_write(&mut self, fut_ty: u32, opts: &[CanonOpt]) -> u32 {
        let mut c = vec![0x17];
        push_u32(&mut c, fut_ty);
        push_u32(&mut c, opts.len() as u32);
        for opt in opts {
            opt.encode(&mut c);
        }
        self.add_canon_core_func(c)
    }

    fn canon_future_drop_readable(&mut self, fut_ty: u32) -> u32 {
        let mut c = vec![0x1a];
        push_u32(&mut c, fut_ty);
        self.add_canon_core_func(c)
    }

    fn canon_future_drop_writable(&mut self, fut_ty: u32) -> u32 {
        let mut c = vec![0x1b];
        push_u32(&mut c, fut_ty);
        self.add_canon_core_func(c)
    }

    fn canon_waitable_set_new(&mut self) -> u32 {
        self.add_canon_core_func(vec![0x1f])
    }

    fn canon_waitable_set_wait(&mut self, mem: u32) -> u32 {
        let mut c = vec![0x20, 0x00];
        push_u32(&mut c, mem);
        self.add_canon_core_func(c)
    }

    fn canon_waitable_set_drop(&mut self) -> u32 {
        self.add_canon_core_func(vec![0x22])
    }

    fn canon_waitable_join(&mut self) -> u32 {
        self.add_canon_core_func(vec![0x23])
    }

    fn import_interface(&mut self, iface: &str, inst_ty: u32) -> u32 {
        let idx = self.comp_instances;
        self.comp_instances += 1;
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.push(0x01);
        push_str(&mut p, iface);
        p.push(0x05);
        push_u32(&mut p, inst_ty);
        push_section(&mut self.bytes, 10, &p);
        idx
    }

    fn export_interface(&mut self, iface: &str, inst_idx: u32) {
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.push(0x01);
        push_str(&mut p, iface);
        p.push(0x05);
        push_u32(&mut p, inst_idx);
        p.push(0x00);
        push_section(&mut self.bytes, 11, &p);
    }
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn fresh_temp_dir(label: &str) -> PathBuf {
    let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "wtime-v070-prod-{}-{}-{id}",
        std::process::id(),
        label
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// =============================================================================
// HTTP/1.1 Test Client Helpers
// =============================================================================

fn send_raw_http(addr: std::net::SocketAddr, req: &[u8]) -> String {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set_read_timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set_write_timeout");
    stream.write_all(req).expect("write request");
    stream.flush().expect("flush");
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn read_until_pattern<R: Read>(reader: &mut R, buf: &mut Vec<u8>, pattern: &[u8]) {
    let mut tmp = [0u8; 512];
    let deadline = Instant::now() + Duration::from_secs(5);
    while !buf.windows(pattern.len()).any(|w| w == pattern) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {:?} in {:?}",
            String::from_utf8_lossy(pattern),
            String::from_utf8_lossy(buf)
        );
        match reader.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => panic!("read failed: {e}"),
        }
    }
}

fn read_one_http_response<R: Read>(reader: &mut R, buf: &mut Vec<u8>, is_head: bool) -> String {
    read_until_pattern(reader, buf, b"\r\n\r\n");
    let hdr_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response header end")
        + 4;
    let headers = String::from_utf8_lossy(&buf[..hdr_end]).to_ascii_lowercase();
    let total_len = if is_head {
        hdr_end
    } else if headers.contains("transfer-encoding: chunked") {
        let mut cursor = hdr_end;
        loop {
            while !buf[cursor..].windows(2).any(|w| w == b"\r\n") {
                let mut tmp = [0u8; 512];
                let n = reader.read(&mut tmp).expect("read chunk size");
                assert!(n > 0, "unexpected EOF in chunked body");
                buf.extend_from_slice(&tmp[..n]);
            }
            let line_end = cursor
                + buf[cursor..]
                    .windows(2)
                    .position(|w| w == b"\r\n")
                    .expect("chunk size crlf");
            let size_str = std::str::from_utf8(&buf[cursor..line_end])
                .expect("utf8 chunk size")
                .trim();
            let size = usize::from_str_radix(size_str, 16).expect("hex chunk size");
            cursor = line_end + 2;
            if size == 0 {
                // Consume trailers up to terminating CRLF.
                loop {
                    if buf[cursor..].starts_with(b"\r\n") {
                        cursor += 2;
                        break;
                    }
                    while !buf[cursor..].windows(2).any(|w| w == b"\r\n") {
                        let mut tmp = [0u8; 512];
                        let n = reader.read(&mut tmp).expect("read trailer");
                        assert!(n > 0, "unexpected EOF in chunked trailers");
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let tr_end = cursor
                        + buf[cursor..]
                            .windows(2)
                            .position(|w| w == b"\r\n")
                            .expect("trailer crlf");
                    cursor = tr_end + 2;
                }
                break;
            }
            let need = cursor + size + 2;
            while buf.len() < need {
                let mut tmp = [0u8; 512];
                let n = reader.read(&mut tmp).expect("read chunk data");
                assert!(n > 0, "unexpected EOF in chunk data");
                buf.extend_from_slice(&tmp[..n]);
            }
            cursor = need;
        }
        cursor
    } else if let Some(cl_line) = headers.lines().find(|l| l.starts_with("content-length:")) {
        let cl: usize = cl_line["content-length:".len()..]
            .trim()
            .parse()
            .expect("parse content-length");
        let need = hdr_end + cl;
        while buf.len() < need {
            let mut tmp = [0u8; 512];
            let n = reader.read(&mut tmp).expect("read fixed body");
            assert!(n > 0, "unexpected EOF in fixed body");
            buf.extend_from_slice(&tmp[..n]);
        }
        need
    } else {
        hdr_end
    };

    let msg: Vec<u8> = buf.drain(..total_len).collect();
    String::from_utf8_lossy(&msg).into_owned()
}

// =============================================================================
// Component Builders
// =============================================================================

/// Builds a component importing a nonexistent interface so upfront `instantiate_pre` fails fast.
fn build_mismatched_import_component() -> Vec<u8> {
    let mut cb = CompBuilder::new();
    let empty = cb.empty_instance_type();
    let _ = cb.import_interface("nonexistent:pkg/missing@0.1.0", empty);
    cb.finish()
}

/// Builds a WASI 0.2 `wasi:http/incoming-handler@0.2.0` component supporting:
/// - `/fast` -> immediate `200 OK` `"fast-ok"`
/// - `/burn` -> tight CPU loop (`100_000` iterations) to exhaust `max_fuel`
/// - `/hang` -> infinite loop to test `epoch_timeout` preemption
/// - `/slow` -> sleeps `slow_ms` on `wasi:clocks/monotonic-clock@0.2.0` then returns `"slow-done"`
fn build_p2_http_test_component(slow_ms: u64) -> Vec<u8> {
    let mut m = CoreMod::new();
    m.imp_mem("env", "memory", 2);
    m.data(100, b"fast-ok");
    m.data(120, b"slow-done");

    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let ty_i32_void = m.ty(&[CORE_I32], &[]);
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let ty_i64_i32 = m.ty(&[CORE_I64], &[CORE_I32]);
    let ty_i32_i32_void = m.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_i32_i32_i32 = m.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_bwrite = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_out_fin = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_out_set = m.ty(
        &[
            CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I64, CORE_I32, CORE_I32, CORE_I32,
            CORE_I32,
        ],
        &[],
    );

    let imp_req_path = m.imp_fn("http", "req-path", ty_i32_i32_void);
    let imp_fields_new = m.imp_fn("http", "fields-new", ty_void_i32);
    let imp_resp_new = m.imp_fn("http", "resp-new", ty_i32_i32);
    let imp_resp_status = m.imp_fn("http", "resp-set-status", ty_i32_i32_i32);
    let imp_resp_body = m.imp_fn("http", "resp-body", ty_i32_i32_void);
    let imp_out_write = m.imp_fn("http", "out-body-write", ty_i32_i32_void);
    let imp_out_finish = m.imp_fn("http", "out-body-finish", ty_out_fin);
    let imp_out_set = m.imp_fn("http", "outparam-set", ty_out_set);
    let imp_bwrite = m.imp_fn("streams", "blocking-write", ty_bwrite);
    let imp_sub_dur = m.imp_fn("clock", "subscribe-duration", ty_i64_i32);
    let imp_poll_block = m.imp_fn("poll", "block", ty_i32_void);

    // handle(req: i32 [0], outparam: i32 [1])
    // locals: 2=path_ptr, 3=path_len, 4=c1, 5=counter, 6=body_ptr, 7=body_len,
    //         8=fields_h, 9=resp_h, 10=out_body_h, 11=out_stream_h, 12=poll_h
    let mut b = Vec::new();
    local_get(&mut b, 0);
    i32_const(&mut b, 1000);
    call(&mut b, imp_req_path);
    i32_const(&mut b, 1000);
    i32_load(&mut b, 4);
    local_set(&mut b, 2);
    i32_const(&mut b, 1000);
    i32_load(&mut b, 8);
    local_set(&mut b, 3);

    // Default response body: "fast-ok" (100, 7)
    i32_const(&mut b, 100);
    local_set(&mut b, 6);
    i32_const(&mut b, 7);
    local_set(&mut b, 7);

    // Read path[1] if len >= 2
    local_get(&mut b, 3);
    i32_const(&mut b, 2);
    b.push(0x4f); // i32.ge_u
    b.extend_from_slice(&[0x04, 0x40]); // if
    {
        local_get(&mut b, 2);
        i32_load8_u(&mut b, 1);
        local_set(&mut b, 4);

        // 'b' -> /burn (100_000 iterations)
        local_get(&mut b, 4);
        i32_const(&mut b, i32::from(b'b'));
        b.push(0x46);
        b.extend_from_slice(&[0x04, 0x40]);
        {
            i32_const(&mut b, 100_000);
            local_set(&mut b, 5);
            b.extend_from_slice(&[0x03, 0x40]); // loop
            local_get(&mut b, 5);
            i32_const(&mut b, 1);
            b.push(0x6b); // sub
            local_tee(&mut b, 5);
            b.extend_from_slice(&[0x0d, 0x00]); // br_if 0
            b.push(0x0b); // end loop
        }
        b.push(0x0b);

        // 'h' -> /hang (infinite loop)
        local_get(&mut b, 4);
        i32_const(&mut b, i32::from(b'h'));
        b.push(0x46);
        b.extend_from_slice(&[0x04, 0x40]);
        {
            b.extend_from_slice(&[0x03, 0x40, 0x0c, 0x00, 0x0b]); // loop { br 0 }
        }
        b.push(0x0b);

        // 's' -> /slow (sleep slow_ms, respond "slow-done")
        local_get(&mut b, 4);
        i32_const(&mut b, i32::from(b's'));
        b.push(0x46);
        b.extend_from_slice(&[0x04, 0x40]);
        {
            i64_const(&mut b, (slow_ms * 1_000_000) as i64);
            call(&mut b, imp_sub_dur);
            local_set(&mut b, 12);
            local_get(&mut b, 12);
            call(&mut b, imp_poll_block);
            i32_const(&mut b, 120);
            local_set(&mut b, 6);
            i32_const(&mut b, 9);
            local_set(&mut b, 7);
        }
        b.push(0x0b);
    }
    b.push(0x0b);

    // Build and send response
    call(&mut b, imp_fields_new);
    local_set(&mut b, 8);
    local_get(&mut b, 8);
    call(&mut b, imp_resp_new);
    local_set(&mut b, 9);
    local_get(&mut b, 9);
    i32_const(&mut b, 200);
    call(&mut b, imp_resp_status);
    b.push(0x1a);

    local_get(&mut b, 9);
    i32_const(&mut b, 1320);
    call(&mut b, imp_resp_body);
    i32_const(&mut b, 1320);
    i32_load(&mut b, 4);
    local_set(&mut b, 10);

    local_get(&mut b, 10);
    i32_const(&mut b, 1340);
    call(&mut b, imp_out_write);
    i32_const(&mut b, 1340);
    i32_load(&mut b, 4);
    local_set(&mut b, 11);

    local_get(&mut b, 11);
    local_get(&mut b, 6);
    local_get(&mut b, 7);
    i32_const(&mut b, 1360);
    call(&mut b, imp_bwrite);

    local_get(&mut b, 10);
    i32_const(&mut b, 0);
    i32_const(&mut b, 0);
    i32_const(&mut b, 1384);
    call(&mut b, imp_out_finish);

    local_get(&mut b, 1);
    i32_const(&mut b, 0);
    local_get(&mut b, 9);
    i32_const(&mut b, 0);
    i64_const(&mut b, 0);
    i32_const(&mut b, 0);
    i32_const(&mut b, 0);
    i32_const(&mut b, 0);
    i32_const(&mut b, 0);
    call(&mut b, imp_out_set);
    b.push(0x0b);

    let f_handle = m.func(ty_i32_i32_void, &[(11, CORE_I32)], b);
    m.exp_fn("handle", f_handle);

    let mut cb = CompBuilder::new();
    let empty = cb.empty_instance_type();
    let http_inst_ty = cb.instance_type_with_resources(&["incoming-request", "response-outparam"]);
    let i_http = cb.import_interface(WASI_HTTP_TYPES, http_inst_ty);
    let i_streams = cb.import_interface(WASI_IO_STREAMS, empty);
    let i_clock = cb.import_interface(WASI_CLOCKS_MONOTONIC, empty);
    let i_poll = cb.import_interface(WASI_IO_POLL, empty);
    let in_req_ty = cb.alias_instance_type(i_http, "incoming-request");
    let outparam_ty = cb.alias_instance_type(i_http, "response-outparam");
    let own_req = cb.add_type(enc_own(in_req_ty));
    let own_out = cb.add_type(enc_own(outparam_ty));

    let mut mem_mod = CoreMod::new();
    mem_mod.mem(2);
    mem_mod.exp_mem("memory");
    mem_mod.add_bump_realloc("cabi_realloc", 8192);
    let cm_mem = cb.core_module(&mem_mod.finish());
    let ci_mem = cb.instantiate_core(cm_mem, &[]);
    let mem = cb.alias_core_memory(ci_mem, "memory");
    let realloc = cb.alias_core_func(ci_mem, "cabi_realloc");
    let opts = [
        CanonOpt::Utf8,
        CanonOpt::Memory(mem),
        CanonOpt::Realloc(realloc),
    ];

    let c_rpath = cb.lower_iface(i_http, "[method]incoming-request.path-with-query", &opts);
    let c_fnew = cb.lower_iface(i_http, "[constructor]fields", &[]);
    let c_rnew = cb.lower_iface(i_http, "[constructor]outgoing-response", &[]);
    let c_rst = cb.lower_iface(i_http, "[method]outgoing-response.set-status-code", &[]);
    let c_rbod = cb.lower_iface(i_http, "[method]outgoing-response.body", &opts);
    let c_owr = cb.lower_iface(i_http, "[method]outgoing-body.write", &opts);
    let c_ofin = cb.lower_iface(i_http, "[static]outgoing-body.finish", &opts);
    let c_oset = cb.lower_iface(i_http, "[static]response-outparam.set", &opts);
    let c_bwrite = cb.lower_iface(
        i_streams,
        "[method]output-stream.blocking-write-and-flush",
        &opts,
    );
    let c_sub_dur = cb.lower_iface(i_clock, "subscribe-duration", &[]);
    let c_pblock = cb.lower_iface(i_poll, "[method]pollable.block", &[]);

    let bag_env = cb.core_instance_from_exports(&[("memory", 0x02, mem)]);
    let bag_http = cb.core_instance_from_exports(&[
        ("req-path", 0x00, c_rpath),
        ("fields-new", 0x00, c_fnew),
        ("resp-new", 0x00, c_rnew),
        ("resp-set-status", 0x00, c_rst),
        ("resp-body", 0x00, c_rbod),
        ("out-body-write", 0x00, c_owr),
        ("out-body-finish", 0x00, c_ofin),
        ("outparam-set", 0x00, c_oset),
    ]);
    let bag_streams = cb.core_instance_from_exports(&[("blocking-write", 0x00, c_bwrite)]);
    let bag_clock = cb.core_instance_from_exports(&[("subscribe-duration", 0x00, c_sub_dur)]);
    let bag_poll = cb.core_instance_from_exports(&[("block", 0x00, c_pblock)]);

    let cm_main = cb.core_module(&m.finish());
    let ci_main = cb.instantiate_core(
        cm_main,
        &[
            ("env", bag_env),
            ("http", bag_http),
            ("streams", bag_streams),
            ("clock", bag_clock),
            ("poll", bag_poll),
        ],
    );
    let cf_handle = cb.alias_core_func(ci_main, "handle");
    let t_handle = cb.add_type(enc_func_ty(
        false,
        &[
            ("request", Vt::Idx(own_req)),
            ("response-out", Vt::Idx(own_out)),
        ],
        None,
    ));
    let lf_handle = cb.canon_lift(cf_handle, &[], t_handle);
    let handler_inst = cb.instance_from_exports(&[("handle", 0x01, lf_handle)]);
    cb.export_interface(WASI_HTTP_INCOMING_HANDLER, handler_inst);
    cb.finish()
}

/// Builds a WASI Preview 3 (`wasi:http/handler@0.3.0` or custom SemVer `export_iface`) component:
/// - `/stream`: creates `fields` (`x-mode: live`), `stream<u8>`, `trailers` future, calls
///   `response.new`, calls `canon task.return(Ok(resp))` EARLY before writing chunks, then writes
///   `"chunk-1\n"`, sleeps `delay_ms` via `wasi:clocks/monotonic-clock@0.3.0::wait-for`, writes
///   `"chunk-2\n"`, closes stream, resolves trailers future with `x-p3-trailer: done`, and reads
///   the response completion future verifying `Ok(())`!
/// - `/echo`: calls `request.consume-body`, drains incoming `stream<u8>` + `trailers` future
///   (checking for `x-req-tr`), builds `201` response with headers `x-handler: wasi-p3` and
///   `x-req-trailer: yes|no`, writes the streamed request body to response `stream<u8>`, resolves
///   response trailers with `x-resp-tr: ok`, and calls `task.return(Ok(resp))`.
/// - all other paths (e.g. `/hello`): immediate `200 OK` `"hello-p3"` with `x-handler: wasi-p3`.
fn build_p3_http_handler_component(export_iface: &str, delay_ms: u64) -> Vec<u8> {
    let mut m = CoreMod::new();
    m.imp_mem("env", "memory", 4);

    // Static strings in linear memory:
    m.data(100, b"x-mode"); // 6
    m.data(112, b"live"); // 4
    m.data(120, b"chunk-1\n"); // 8
    m.data(132, b"chunk-2\n"); // 8
    m.data(144, b"x-p3-trailer"); // 12
    m.data(160, b"done"); // 4
    m.data(168, b"x-handler"); // 9
    m.data(180, b"wasi-p3"); // 7
    m.data(192, b"x-req-tr"); // 8
    m.data(204, b"x-req-trailer"); // 13
    m.data(220, b"yes"); // 3
    m.data(228, b"no"); // 2
    m.data(232, b"x-resp-tr"); // 9
    m.data(244, b"ok"); // 2
    m.data(248, b"hello-p3"); // 8

    let ty_v_i32 = m.ty(&[], &[CORE_I32]);
    let ty_v_i64 = m.ty(&[], &[CORE_I64]);
    let ty_i32_v = m.ty(&[CORE_I32], &[]);
    let ty_i64_i32 = m.ty(&[CORE_I64], &[CORE_I32]);
    let ty_2i32_v = m.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_2i32_i32 = m.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_3i32_v = m.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_3i32_i32 = m.ty(&[CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_5i32_v = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_6i32_v = m.ty(
        &[CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32],
        &[],
    );
    // task.return(result<own<response>, error-code>) flat params:
    // [i32 (res_disc), i32 (own<resp> / err_disc), i32, i64, i32, i32, i32, i32]
    let ty_task_ret = m.ty(
        &[
            CORE_I32, CORE_I32, CORE_I32, CORE_I64, CORE_I32, CORE_I32, CORE_I32, CORE_I32,
        ],
        &[],
    );

    let f_req_path = m.imp_fn("env", "req_path", ty_2i32_v);
    let f_req_consume = m.imp_fn("env", "req_consume", ty_3i32_v);
    let f_fields_new = m.imp_fn("env", "fields_new", ty_v_i32);
    let f_fields_append = m.imp_fn("env", "fields_append", ty_6i32_v);
    let f_fields_has = m.imp_fn("env", "fields_has", ty_3i32_i32);
    let f_resp_new = m.imp_fn("env", "resp_new", ty_5i32_v);
    let f_resp_status = m.imp_fn("env", "resp_status", ty_2i32_i32);
    let f_wait_for = m.imp_fn("env", "wait_for", ty_i64_i32);
    let f_s_new = m.imp_fn("env", "s_new", ty_v_i64);
    let f_s_read = m.imp_fn("env", "s_read", ty_3i32_i32);
    let f_s_write = m.imp_fn("env", "s_write", ty_3i32_i32);
    let f_s_drop_r = m.imp_fn("env", "s_drop_r", ty_i32_v);
    let f_s_drop_w = m.imp_fn("env", "s_drop_w", ty_i32_v);
    let f_ftr_new = m.imp_fn("env", "ftr_new", ty_v_i64);
    let f_ftr_read = m.imp_fn("env", "ftr_read", ty_2i32_i32);
    let f_ftr_write = m.imp_fn("env", "ftr_write", ty_2i32_i32);
    let f_ftr_drop_r = m.imp_fn("env", "ftr_drop_r", ty_i32_v);
    let f_ftr_drop_w = m.imp_fn("env", "ftr_drop_w", ty_i32_v);
    let f_fdone_new = m.imp_fn("env", "fdone_new", ty_v_i64);
    let f_fdone_read = m.imp_fn("env", "fdone_read", ty_2i32_i32);
    let f_fdone_write = m.imp_fn("env", "fdone_write", ty_2i32_i32);
    let f_fdone_drop_r = m.imp_fn("env", "fdone_drop_r", ty_i32_v);
    let f_fdone_drop_w = m.imp_fn("env", "fdone_drop_w", ty_i32_v);
    let f_ws_new = m.imp_fn("env", "ws_new", ty_v_i32);
    let f_ws_wait = m.imp_fn("env", "ws_wait", ty_2i32_i32);
    let f_ws_drop = m.imp_fn("env", "ws_drop", ty_i32_v);
    let f_ws_join = m.imp_fn("env", "ws_join", ty_2i32_v);
    let f_task_ret = m.imp_fn("env", "task_ret", ty_task_ret);

    // Helper: wait_one(waitable: i32 [0]) -> i32 (returns delivered AsyncResultCode payload)
    // local 1: set, local 2: payload
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let mut b_wait = Vec::new();
    call(&mut b_wait, f_ws_new);
    local_set(&mut b_wait, 1);
    local_get(&mut b_wait, 0);
    local_get(&mut b_wait, 1);
    call(&mut b_wait, f_ws_join);
    local_get(&mut b_wait, 1);
    i32_const(&mut b_wait, 1600);
    call(&mut b_wait, f_ws_wait);
    b_wait.push(0x1a); // drop event code
    i32_const(&mut b_wait, 1600);
    i32_load(&mut b_wait, 4);
    local_set(&mut b_wait, 2);
    local_get(&mut b_wait, 0);
    i32_const(&mut b_wait, 0);
    call(&mut b_wait, f_ws_join);
    local_get(&mut b_wait, 1);
    call(&mut b_wait, f_ws_drop);
    local_get(&mut b_wait, 2);
    b_wait.push(0x0b);
    let f_wait_one = m.func(ty_i32_i32, &[(2, CORE_I32)], b_wait);

    // Helper macro-style closure: emit task_ret(Ok(resp_local))
    let emit_task_ret_ok = |b: &mut Vec<u8>, resp_local: u32| {
        i32_const(b, 0); // Ok
        local_get(b, resp_local);
        i32_const(b, 0);
        i64_const(b, 0);
        i32_const(b, 0);
        i32_const(b, 0);
        i32_const(b, 0);
        i32_const(b, 0);
        call(b, f_task_ret);
    };

    // handle(req: i32 [0])
    // locals:
    //  1: path_ptr, 2: path_len, 3: c1
    //  4: pair(i64)
    //  5: hdrs_h, 6: body_r, 7: body_w, 8: tr_r, 9: tr_w, 10: resp_h, 11: done_r
    //  12: tr_fields_h, 13: in_sr, 14: in_tr_r, 15: total_len, 16: code, 17: has_tr
    //  18: res_r, 19: res_w
    let mut b = Vec::new();
    local_get(&mut b, 0);
    i32_const(&mut b, 1024);
    call(&mut b, f_req_path);
    i32_const(&mut b, 1024);
    i32_load(&mut b, 4);
    local_set(&mut b, 1);
    i32_const(&mut b, 1024);
    i32_load(&mut b, 8);
    local_set(&mut b, 2);

    // c1 = path_len >= 2 ? path[1] : 0
    i32_const(&mut b, 0);
    local_set(&mut b, 3);
    local_get(&mut b, 2);
    i32_const(&mut b, 2);
    b.push(0x4f); // ge_u
    b.extend_from_slice(&[0x04, 0x40]);
    local_get(&mut b, 1);
    i32_load8_u(&mut b, 1);
    local_set(&mut b, 3);
    b.push(0x0b);

    // ------------------------------------------------------------------
    // Branch 1: path starts with "/s" (`/stream`) — TRUE LIVE STREAMING
    // ------------------------------------------------------------------
    local_get(&mut b, 3);
    i32_const(&mut b, i32::from(b's'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        // headers: x-mode: live
        call(&mut b, f_fields_new);
        local_set(&mut b, 5);
        local_get(&mut b, 5);
        i32_const(&mut b, 100);
        i32_const(&mut b, 6);
        i32_const(&mut b, 112);
        i32_const(&mut b, 4);
        i32_const(&mut b, 1100);
        call(&mut b, f_fields_append);

        // (body_r, body_w) = stream.new()
        call(&mut b, f_s_new);
        local_tee(&mut b, 4);
        b.push(0xa7); // i32.wrap_i64
        local_set(&mut b, 6);
        local_get(&mut b, 4);
        i64_const(&mut b, 32);
        b.push(0x88); // i64.shr_u
        b.push(0xa7);
        local_set(&mut b, 7);

        // (tr_r, tr_w) = future_trailers.new()
        call(&mut b, f_ftr_new);
        local_tee(&mut b, 4);
        b.push(0xa7);
        local_set(&mut b, 8);
        local_get(&mut b, 4);
        i64_const(&mut b, 32);
        b.push(0x88);
        b.push(0xa7);
        local_set(&mut b, 9);

        // response.new(hdrs, Some(body_r), tr_r) -> [1200]=(resp_h, done_r)
        local_get(&mut b, 5);
        i32_const(&mut b, 1); // Some
        local_get(&mut b, 6);
        local_get(&mut b, 8);
        i32_const(&mut b, 1200);
        call(&mut b, f_resp_new);
        i32_const(&mut b, 1200);
        i32_load(&mut b, 0);
        local_set(&mut b, 10);
        i32_const(&mut b, 1200);
        i32_load(&mut b, 4);
        local_set(&mut b, 11);

        // EARLY task.return(Ok(resp_h)) BEFORE writing body chunks!
        emit_task_ret_ok(&mut b, 10);

        // Write chunk 1: "chunk-1\n" (8 bytes at 120)
        local_get(&mut b, 7);
        i32_const(&mut b, 120);
        i32_const(&mut b, 8);
        call(&mut b, f_s_write);
        b.push(0x1a);

        // Sleep `delay_ms` cooperatively on monotonic-clock::wait-for
        i64_const(&mut b, (delay_ms * 1_000_000) as i64);
        call(&mut b, f_wait_for);
        b.push(0x1a);

        // Write chunk 2: "chunk-2\n" (8 bytes at 132)
        local_get(&mut b, 7);
        i32_const(&mut b, 132);
        i32_const(&mut b, 8);
        call(&mut b, f_s_write);
        b.push(0x1a);

        // Close body stream writable end
        local_get(&mut b, 7);
        call(&mut b, f_s_drop_w);

        // Build trailer fields: x-p3-trailer: done
        call(&mut b, f_fields_new);
        local_set(&mut b, 12);
        local_get(&mut b, 12);
        i32_const(&mut b, 144);
        i32_const(&mut b, 12);
        i32_const(&mut b, 160);
        i32_const(&mut b, 4);
        i32_const(&mut b, 1100);
        call(&mut b, f_fields_append);

        // Write Ok(Some(tr_fields_h)) at 8-byte aligned addr 1280:
        // [1280] = 0 (Ok), [1288] = 1 (Some), [1292] = tr_fields_h
        i32_const(&mut b, 1280);
        i32_const(&mut b, 0);
        i32_store8(&mut b, 0);
        i32_const(&mut b, 1280);
        i32_const(&mut b, 1);
        i32_store8(&mut b, 8);
        i32_const(&mut b, 1280);
        local_get(&mut b, 12);
        i32_store(&mut b, 12);

        local_get(&mut b, 9);
        i32_const(&mut b, 1280);
        call(&mut b, f_ftr_write);
        b.push(0x1a);
        local_get(&mut b, 9);
        call(&mut b, f_ftr_drop_w);

        // Await response completion future `done_r` at 1360 (suspending via waitable-set if BLOCKED)
        local_get(&mut b, 11);
        i32_const(&mut b, 1360);
        call(&mut b, f_fdone_read);
        i32_const(&mut b, -1);
        b.push(0x46); // == BLOCKED
        b.extend_from_slice(&[0x04, 0x40]);
        local_get(&mut b, 11);
        call(&mut b, f_wait_one);
        b.push(0x1a);
        b.push(0x0b);
        local_get(&mut b, 11);
        call(&mut b, f_fdone_drop_r);
        i32_const(&mut b, 1360);
        i32_load8_u(&mut b, 0);
        b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]); // trap if Err

        b.push(0x0f); // return
    }
    b.push(0x0b);

    // ------------------------------------------------------------------
    // Branch 2: path starts with "/e" (`/echo`) — STREAMING REQUEST BODY + TRAILERS
    // ------------------------------------------------------------------
    local_get(&mut b, 3);
    i32_const(&mut b, i32::from(b'e'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        // Allocate completion future `(res_r, res_w)` for `request.consume-body`
        call(&mut b, f_fdone_new);
        local_tee(&mut b, 4);
        b.push(0xa7);
        local_set(&mut b, 18);
        local_get(&mut b, 4);
        i64_const(&mut b, 32);
        b.push(0x88);
        b.push(0xa7);
        local_set(&mut b, 19);

        // Call request.consume-body(req, res_r) -> [1200]=(in_sr, in_tr_r)
        local_get(&mut b, 0);
        local_get(&mut b, 18);
        i32_const(&mut b, 1200);
        call(&mut b, f_req_consume);
        i32_const(&mut b, 1200);
        i32_load(&mut b, 0);
        local_set(&mut b, 13);
        i32_const(&mut b, 1200);
        i32_load(&mut b, 4);
        local_set(&mut b, 14);

        // Loop reading incoming `stream<u8>` chunks into buffer starting at 4096 (max 8192 bytes)
        i32_const(&mut b, 0);
        local_set(&mut b, 15);
        b.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block { loop {
        {
            local_get(&mut b, 13);
            i32_const(&mut b, 4096);
            local_get(&mut b, 15);
            b.push(0x6a); // dst = 4096 + total_len
            i32_const(&mut b, 4096);
            call(&mut b, f_s_read);
            local_tee(&mut b, 16);
            i32_const(&mut b, -1);
            b.push(0x46); // == BLOCKED
            b.extend_from_slice(&[0x04, 0x40]);
            {
                local_get(&mut b, 13);
                call(&mut b, f_wait_one);
                local_set(&mut b, 16);
            }
            b.push(0x0b);
            local_get(&mut b, 16);
            i32_const(&mut b, 4);
            b.push(0x76); // count = code >> 4
            local_get(&mut b, 15);
            b.push(0x6a);
            local_set(&mut b, 15);
            // Break if (code & 0xf) == 1 (DROPPED) or 2 (CANCELLED)
            local_get(&mut b, 16);
            i32_const(&mut b, 0xf);
            b.push(0x71);
            b.extend_from_slice(&[0x0d, 0x01]); // br_if 1 (exit block if status != 0)
            b.extend_from_slice(&[0x0c, 0x00]); // br 0 (continue loop)
        }
        b.extend_from_slice(&[0x0b, 0x0b]); // end loop, end block
        local_get(&mut b, 13);
        call(&mut b, f_s_drop_r);

        // Read incoming trailers future at 1440 (suspending via waitable-set if BLOCKED):
        // [1440]=res_disc, [1448]=opt_disc, [1452]=fields_h
        i32_const(&mut b, 0);
        local_set(&mut b, 17); // has_tr = 0
        local_get(&mut b, 14);
        i32_const(&mut b, 1440);
        call(&mut b, f_ftr_read);
        i32_const(&mut b, -1);
        b.push(0x46);
        b.extend_from_slice(&[0x04, 0x40]);
        local_get(&mut b, 14);
        call(&mut b, f_wait_one);
        b.push(0x1a);
        b.push(0x0b);
        local_get(&mut b, 14);
        call(&mut b, f_ftr_drop_r);
        // Check res_disc == 0 && opt_disc == 1
        i32_const(&mut b, 1440);
        i32_load8_u(&mut b, 0);
        b.push(0x45); // eqz (Ok)
        i32_const(&mut b, 1440);
        i32_load8_u(&mut b, 8);
        i32_const(&mut b, 1);
        b.push(0x46); // Some
        b.push(0x71); // and
        b.extend_from_slice(&[0x04, 0x40]);
        {
            i32_const(&mut b, 1440);
            i32_load(&mut b, 12);
            i32_const(&mut b, 192); // "x-req-tr"
            i32_const(&mut b, 8);
            call(&mut b, f_fields_has);
            local_set(&mut b, 17);
        }
        b.push(0x0b);

        // Resolve res_w with Ok(()) and drop writable end
        i32_const(&mut b, 1520);
        i32_const(&mut b, 0);
        i32_store8(&mut b, 0);
        local_get(&mut b, 19);
        i32_const(&mut b, 1520);
        call(&mut b, f_fdone_write);
        b.push(0x1a);
        local_get(&mut b, 19);
        call(&mut b, f_fdone_drop_w);

        // Build response headers: x-handler: wasi-p3, x-req-trailer: yes|no
        call(&mut b, f_fields_new);
        local_set(&mut b, 5);
        local_get(&mut b, 5);
        i32_const(&mut b, 168);
        i32_const(&mut b, 9);
        i32_const(&mut b, 180);
        i32_const(&mut b, 7);
        i32_const(&mut b, 1100);
        call(&mut b, f_fields_append);

        local_get(&mut b, 17);
        b.extend_from_slice(&[0x04, 0x40]);
        {
            local_get(&mut b, 5);
            i32_const(&mut b, 204);
            i32_const(&mut b, 13);
            i32_const(&mut b, 220); // "yes"
            i32_const(&mut b, 3);
            i32_const(&mut b, 1100);
            call(&mut b, f_fields_append);
        }
        b.push(0x05);
        {
            local_get(&mut b, 5);
            i32_const(&mut b, 204);
            i32_const(&mut b, 13);
            i32_const(&mut b, 228); // "no"
            i32_const(&mut b, 2);
            i32_const(&mut b, 1100);
            call(&mut b, f_fields_append);
        }
        b.push(0x0b);

        // Create response body stream & trailers future
        call(&mut b, f_s_new);
        local_tee(&mut b, 4);
        b.push(0xa7);
        local_set(&mut b, 6);
        local_get(&mut b, 4);
        i64_const(&mut b, 32);
        b.push(0x88);
        b.push(0xa7);
        local_set(&mut b, 7);

        call(&mut b, f_ftr_new);
        local_tee(&mut b, 4);
        b.push(0xa7);
        local_set(&mut b, 8);
        local_get(&mut b, 4);
        i64_const(&mut b, 32);
        b.push(0x88);
        b.push(0xa7);
        local_set(&mut b, 9);

        // response.new(hdrs, Some(body_r), tr_r), set status = 201
        local_get(&mut b, 5);
        i32_const(&mut b, 1);
        local_get(&mut b, 6);
        local_get(&mut b, 8);
        i32_const(&mut b, 1200);
        call(&mut b, f_resp_new);
        i32_const(&mut b, 1200);
        i32_load(&mut b, 0);
        local_set(&mut b, 10);
        i32_const(&mut b, 1200);
        i32_load(&mut b, 4);
        local_set(&mut b, 11);

        local_get(&mut b, 10);
        i32_const(&mut b, 201);
        call(&mut b, f_resp_status);
        b.push(0x1a);

        // Call task.return(Ok(resp)) then write echoed body + response trailer `x-resp-tr: ok`
        emit_task_ret_ok(&mut b, 10);

        local_get(&mut b, 15);
        b.extend_from_slice(&[0x04, 0x40]);
        {
            local_get(&mut b, 7);
            i32_const(&mut b, 4096);
            local_get(&mut b, 15);
            call(&mut b, f_s_write);
            b.push(0x1a);
        }
        b.push(0x0b);
        local_get(&mut b, 7);
        call(&mut b, f_s_drop_w);

        call(&mut b, f_fields_new);
        local_set(&mut b, 12);
        local_get(&mut b, 12);
        i32_const(&mut b, 232); // "x-resp-tr"
        i32_const(&mut b, 9);
        i32_const(&mut b, 244); // "ok"
        i32_const(&mut b, 2);
        i32_const(&mut b, 1100);
        call(&mut b, f_fields_append);

        i32_const(&mut b, 1280);
        i32_const(&mut b, 0);
        i32_store8(&mut b, 0);
        i32_const(&mut b, 1280);
        i32_const(&mut b, 1);
        i32_store8(&mut b, 8);
        i32_const(&mut b, 1280);
        local_get(&mut b, 12);
        i32_store(&mut b, 12);
        local_get(&mut b, 9);
        i32_const(&mut b, 1280);
        call(&mut b, f_ftr_write);
        b.push(0x1a);
        local_get(&mut b, 9);
        call(&mut b, f_ftr_drop_w);

        local_get(&mut b, 11);
        call(&mut b, f_fdone_drop_r);
        b.push(0x0f);
    }
    b.push(0x0b);

    // ------------------------------------------------------------------
    // Default branch (`/hello`, etc.): immediate 200 OK "hello-p3"
    // ------------------------------------------------------------------
    call(&mut b, f_fields_new);
    local_set(&mut b, 5);
    local_get(&mut b, 5);
    i32_const(&mut b, 168);
    i32_const(&mut b, 9);
    i32_const(&mut b, 180);
    i32_const(&mut b, 7);
    i32_const(&mut b, 1100);
    call(&mut b, f_fields_append);

    call(&mut b, f_s_new);
    local_tee(&mut b, 4);
    b.push(0xa7);
    local_set(&mut b, 6);
    local_get(&mut b, 4);
    i64_const(&mut b, 32);
    b.push(0x88);
    b.push(0xa7);
    local_set(&mut b, 7);

    // Write "hello-p3" (8 bytes at 248) before closing writable end
    local_get(&mut b, 7);
    i32_const(&mut b, 248);
    i32_const(&mut b, 8);
    call(&mut b, f_s_write);
    b.push(0x1a);
    local_get(&mut b, 7);
    call(&mut b, f_s_drop_w);

    // Trailers future resolved to Ok(None)
    call(&mut b, f_ftr_new);
    local_tee(&mut b, 4);
    b.push(0xa7);
    local_set(&mut b, 8);
    local_get(&mut b, 4);
    i64_const(&mut b, 32);
    b.push(0x88);
    b.push(0xa7);
    local_set(&mut b, 9);
    i32_const(&mut b, 1280);
    i32_const(&mut b, 0);
    i32_store8(&mut b, 0);
    i32_const(&mut b, 1280);
    i32_const(&mut b, 0);
    i32_store8(&mut b, 8);
    local_get(&mut b, 9);
    i32_const(&mut b, 1280);
    call(&mut b, f_ftr_write);
    b.push(0x1a);
    local_get(&mut b, 9);
    call(&mut b, f_ftr_drop_w);

    local_get(&mut b, 5);
    i32_const(&mut b, 1);
    local_get(&mut b, 6);
    local_get(&mut b, 8);
    i32_const(&mut b, 1200);
    call(&mut b, f_resp_new);
    i32_const(&mut b, 1200);
    i32_load(&mut b, 0);
    local_set(&mut b, 10);
    i32_const(&mut b, 1200);
    i32_load(&mut b, 4);
    local_set(&mut b, 11);

    local_get(&mut b, 11);
    call(&mut b, f_fdone_drop_r);
    emit_task_ret_ok(&mut b, 10);
    b.push(0x0b);

    let f_handle = m.func(ty_i32_v, &[(3, CORE_I32), (1, CORE_I64), (15, CORE_I32)], b);
    m.exp_fn("handle", f_handle);

    // Wrap into Component Model binary importing `wasi:http/types@0.3.0` + `wasi:clocks/monotonic-clock@0.3.0`
    let mut cb = CompBuilder::new();

    // Top-level stream<u8> type
    let ty_stream_u8 = cb.add_type(enc_stream(Some(Vt::Prim(COMP_U8))));

    // `wasi:http/types@0.3.0` instance type
    let mut ib_http = InstTypeBuilder::new();
    let t_s_u8 = ib_http.alias_outer_ty(ty_stream_u8);
    let t_fields = ib_http.export_resource("fields");
    let t_req = ib_http.export_resource("request");
    let t_resp = ib_http.export_resource("response");
    let t_err_raw = enc_http_error_variant(&mut ib_http);
    let t_err = ib_http.export_eq_type("error-code", t_err_raw);
    let t_hdr_err = enc_http_header_error_variant(&mut ib_http);
    let _t_method = enc_http_method_variant(&mut ib_http);
    let t_own_fields = ib_http.ty(enc_own(t_fields));
    let t_borrow_fields = ib_http.ty(enc_borrow(t_fields));
    let t_own_req = ib_http.ty(enc_own(t_req));
    let t_borrow_req = ib_http.ty(enc_borrow(t_req));
    let t_own_resp = ib_http.ty(enc_own(t_resp));
    let t_borrow_resp = ib_http.ty(enc_borrow(t_resp));
    let t_list_u8 = ib_http.ty(enc_list(Vt::Prim(COMP_U8)));
    let t_opt_str = ib_http.ty(enc_option(Vt::Prim(COMP_STRING)));
    let t_opt_stream = ib_http.ty(enc_option(Vt::Idx(t_s_u8)));
    let t_opt_fields = ib_http.ty(enc_option(Vt::Idx(t_own_fields)));
    let t_res_tr = ib_http.ty(enc_result(
        Some(Vt::Idx(t_opt_fields)),
        Some(Vt::Idx(t_err)),
    ));
    let t_fut_tr = ib_http.ty(enc_future(Some(Vt::Idx(t_res_tr))));
    let t_res_done = ib_http.ty(enc_result(None, Some(Vt::Idx(t_err))));
    let t_fut_done = ib_http.ty(enc_future(Some(Vt::Idx(t_res_done))));
    let t_res_hdr_err = ib_http.ty(enc_result(None, Some(Vt::Idx(t_hdr_err))));
    let t_res_unit = ib_http.ty(enc_result(None, None));
    let t_consume_ret = ib_http.ty(enc_tuple(&[Vt::Idx(t_s_u8), Vt::Idx(t_fut_tr)]));
    let t_resp_new_ret = ib_http.ty(enc_tuple(&[Vt::Idx(t_own_resp), Vt::Idx(t_fut_done)]));

    let tf_fnew = ib_http.ty(enc_func_ty(false, &[], Some(Vt::Idx(t_own_fields))));
    let tf_fapp = ib_http.ty(enc_func_ty(
        false,
        &[
            ("self", Vt::Idx(t_borrow_fields)),
            ("name", Vt::Prim(COMP_STRING)),
            ("value", Vt::Idx(t_list_u8)),
        ],
        Some(Vt::Idx(t_res_hdr_err)),
    ));
    let tf_fhas = ib_http.ty(enc_func_ty(
        false,
        &[
            ("self", Vt::Idx(t_borrow_fields)),
            ("name", Vt::Prim(COMP_STRING)),
        ],
        Some(Vt::Prim(COMP_BOOL)),
    ));
    let tf_rpath = ib_http.ty(enc_func_ty(
        false,
        &[("self", Vt::Idx(t_borrow_req))],
        Some(Vt::Idx(t_opt_str)),
    ));
    let tf_rconsume = ib_http.ty(enc_func_ty(
        false,
        &[("this", Vt::Idx(t_own_req)), ("res", Vt::Idx(t_fut_done))],
        Some(Vt::Idx(t_consume_ret)),
    ));
    let tf_resp_new = ib_http.ty(enc_func_ty(
        false,
        &[
            ("headers", Vt::Idx(t_own_fields)),
            ("contents", Vt::Idx(t_opt_stream)),
            ("trailers", Vt::Idx(t_fut_tr)),
        ],
        Some(Vt::Idx(t_resp_new_ret)),
    ));
    let tf_resp_status = ib_http.ty(enc_func_ty(
        false,
        &[
            ("self", Vt::Idx(t_borrow_resp)),
            ("status-code", Vt::Prim(COMP_U16)),
        ],
        Some(Vt::Idx(t_res_unit)),
    ));

    ib_http.export_func("[constructor]fields", tf_fnew);
    ib_http.export_func("[method]fields.append", tf_fapp);
    ib_http.export_func("[method]fields.has", tf_fhas);
    ib_http.export_func("[method]request.get-path-with-query", tf_rpath);
    ib_http.export_func("[static]request.consume-body", tf_rconsume);
    ib_http.export_func("[static]response.new", tf_resp_new);
    ib_http.export_func("[method]response.set-status-code", tf_resp_status);
    let ty_http_inst = cb.add_type(ib_http.finish());

    // `wasi:clocks/monotonic-clock@0.3.0` instance type
    let mut ib_mono = InstTypeBuilder::new();
    let tf_wf = ib_mono.ty(enc_func_ty(true, &[("how-long", Vt::Prim(COMP_U64))], None));
    ib_mono.export_func("wait-for", tf_wf);
    let ty_mono_inst = cb.add_type(ib_mono.finish());

    let i_http = cb.import_interface(WASI_P3_HTTP_TYPES, ty_http_inst);
    let i_mono = cb.import_interface(WASI_P3_CLOCKS_MONOTONIC, ty_mono_inst);

    let ty_fields = cb.alias_instance_type(i_http, "fields");
    let ty_req = cb.alias_instance_type(i_http, "request");
    let ty_resp = cb.alias_instance_type(i_http, "response");
    let ty_err = cb.alias_instance_type(i_http, "error-code");
    let ty_own_fields = cb.add_type(enc_own(ty_fields));
    let ty_own_req = cb.add_type(enc_own(ty_req));
    let ty_own_resp = cb.add_type(enc_own(ty_resp));
    let ty_opt_fields = cb.add_type(enc_option(Vt::Idx(ty_own_fields)));
    let ty_res_tr = cb.add_type(enc_result(
        Some(Vt::Idx(ty_opt_fields)),
        Some(Vt::Idx(ty_err)),
    ));
    let ty_fut_tr = cb.add_type(enc_future(Some(Vt::Idx(ty_res_tr))));
    let ty_res_done = cb.add_type(enc_result(None, Some(Vt::Idx(ty_err))));
    let ty_fut_done = cb.add_type(enc_future(Some(Vt::Idx(ty_res_done))));
    let ty_handle_res = cb.add_type(enc_result(
        Some(Vt::Idx(ty_own_resp)),
        Some(Vt::Idx(ty_err)),
    ));
    let ty_handle_fn = cb.add_type(enc_func_ty(
        true,
        &[("request", Vt::Idx(ty_own_req))],
        Some(Vt::Idx(ty_handle_res)),
    ));

    let mut mem_mod = CoreMod::new();
    mem_mod.mem(4);
    mem_mod.exp_mem("memory");
    mem_mod.add_bump_realloc("realloc", 16_384);
    let cm_mem = cb.core_module(&mem_mod.finish());
    let ci_mem = cb.instantiate_core(cm_mem, &[]);
    let mem = cb.alias_core_memory(ci_mem, "memory");
    let realloc = cb.alias_core_func(ci_mem, "realloc");

    let c_rpath = cb.lower_iface(
        i_http,
        "[method]request.get-path-with-query",
        &[CanonOpt::Memory(mem), CanonOpt::Realloc(realloc)],
    );
    let c_rconsume = cb.lower_iface(
        i_http,
        "[static]request.consume-body",
        &[CanonOpt::Memory(mem)],
    );
    let c_fnew = cb.lower_iface(i_http, "[constructor]fields", &[]);
    let c_fapp = cb.lower_iface(
        i_http,
        "[method]fields.append",
        &[CanonOpt::Memory(mem), CanonOpt::Realloc(realloc)],
    );
    let c_fhas = cb.lower_iface(i_http, "[method]fields.has", &[CanonOpt::Memory(mem)]);
    let c_resp_new = cb.lower_iface(i_http, "[static]response.new", &[CanonOpt::Memory(mem)]);
    let c_resp_status = cb.lower_iface(i_http, "[method]response.set-status-code", &[]);
    let c_wait_for = cb.lower_iface(
        i_mono,
        "wait-for",
        &[CanonOpt::Memory(mem), CanonOpt::Async],
    );

    let c_s_new = cb.canon_stream_new(ty_stream_u8);
    let c_s_read = cb.canon_stream_read(ty_stream_u8, &[CanonOpt::Memory(mem)]);
    let c_s_write = cb.canon_stream_write(ty_stream_u8, &[CanonOpt::Memory(mem)]);
    let c_s_drop_r = cb.canon_stream_drop_readable(ty_stream_u8);
    let c_s_drop_w = cb.canon_stream_drop_writable(ty_stream_u8);

    let c_ftr_new = cb.canon_future_new(ty_fut_tr);
    let c_ftr_read = cb.canon_future_read(
        ty_fut_tr,
        &[CanonOpt::Memory(mem), CanonOpt::Realloc(realloc)],
    );
    let c_ftr_write = cb.canon_future_write(ty_fut_tr, &[CanonOpt::Memory(mem)]);
    let c_ftr_drop_r = cb.canon_future_drop_readable(ty_fut_tr);
    let c_ftr_drop_w = cb.canon_future_drop_writable(ty_fut_tr);

    let c_fdone_new = cb.canon_future_new(ty_fut_done);
    let c_fdone_read = cb.canon_future_read(
        ty_fut_done,
        &[CanonOpt::Memory(mem), CanonOpt::Realloc(realloc)],
    );
    let c_fdone_write = cb.canon_future_write(ty_fut_done, &[CanonOpt::Memory(mem)]);
    let c_fdone_drop_r = cb.canon_future_drop_readable(ty_fut_done);
    let c_fdone_drop_w = cb.canon_future_drop_writable(ty_fut_done);
    let c_ws_new = cb.canon_waitable_set_new();
    let c_ws_wait = cb.canon_waitable_set_wait(mem);
    let c_ws_drop = cb.canon_waitable_set_drop();
    let c_ws_join = cb.canon_waitable_join();

    let c_task_ret = cb.canon_task_return(Vt::Idx(ty_handle_res), &[CanonOpt::Memory(mem)]);

    let bag_env = cb.core_instance_from_exports(&[
        ("memory", 0x02, mem),
        ("req_path", 0x00, c_rpath),
        ("req_consume", 0x00, c_rconsume),
        ("fields_new", 0x00, c_fnew),
        ("fields_append", 0x00, c_fapp),
        ("fields_has", 0x00, c_fhas),
        ("resp_new", 0x00, c_resp_new),
        ("resp_status", 0x00, c_resp_status),
        ("wait_for", 0x00, c_wait_for),
        ("s_new", 0x00, c_s_new),
        ("s_read", 0x00, c_s_read),
        ("s_write", 0x00, c_s_write),
        ("s_drop_r", 0x00, c_s_drop_r),
        ("s_drop_w", 0x00, c_s_drop_w),
        ("ftr_new", 0x00, c_ftr_new),
        ("ftr_read", 0x00, c_ftr_read),
        ("ftr_write", 0x00, c_ftr_write),
        ("ftr_drop_r", 0x00, c_ftr_drop_r),
        ("ftr_drop_w", 0x00, c_ftr_drop_w),
        ("fdone_new", 0x00, c_fdone_new),
        ("fdone_read", 0x00, c_fdone_read),
        ("fdone_write", 0x00, c_fdone_write),
        ("fdone_drop_r", 0x00, c_fdone_drop_r),
        ("fdone_drop_w", 0x00, c_fdone_drop_w),
        ("ws_new", 0x00, c_ws_new),
        ("ws_wait", 0x00, c_ws_wait),
        ("ws_drop", 0x00, c_ws_drop),
        ("ws_join", 0x00, c_ws_join),
        ("task_ret", 0x00, c_task_ret),
    ]);

    let cm_main = cb.core_module(&m.finish());
    let ci_main = cb.instantiate_core(cm_main, &[("env", bag_env)]);
    let cf_handle = cb.alias_core_func(ci_main, "handle");
    let lf_handle = cb.canon_lift(
        cf_handle,
        &[
            CanonOpt::Memory(mem),
            CanonOpt::Realloc(realloc),
            CanonOpt::Async,
        ],
        ty_handle_fn,
    );
    let handler_inst = cb.instance_from_exports(&[("handle", 0x01, lf_handle)]);
    cb.export_interface(export_iface, handler_inst);
    cb.finish()
}

/// Builds a minimal WASI Preview 3 CLI (`wasi:cli/run@0.3.0`) component that writes `msg` to
/// `wasi:cli/stdout@0.3.0::write-via-stream` and calls `task.return(Ok(()))`.
fn build_p3_cli_hello_component(msg: &[u8]) -> Vec<u8> {
    let mut m = CoreMod::new();
    m.imp_mem("env", "memory", 1);
    m.data(1024, msg);

    let ty_v_i64 = m.ty(&[], &[CORE_I64]);
    let ty_i32_v = m.ty(&[CORE_I32], &[]);
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let ty_2i32_i32 = m.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_3i32_i32 = m.ty(&[CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_v_v = m.ty(&[], &[]);

    let f_stdout_write = m.imp_fn("env", "stdout_write", ty_i32_i32);
    let f_s_new = m.imp_fn("env", "s_new", ty_v_i64);
    let f_s_write = m.imp_fn("env", "s_write", ty_3i32_i32);
    let f_s_drop_w = m.imp_fn("env", "s_drop_w", ty_i32_v);
    let f_f_read = m.imp_fn("env", "f_read", ty_2i32_i32);
    let f_f_drop_r = m.imp_fn("env", "f_drop_r", ty_i32_v);
    let f_task_ret = m.imp_fn("env", "task_ret", ty_i32_v);

    // locals: 0=pair(i64), 1=sr(i32), 2=sw(i32), 3=fr(i32)
    let mut b = Vec::new();
    call(&mut b, f_s_new);
    local_tee(&mut b, 0);
    b.push(0xa7);
    local_set(&mut b, 1);
    local_get(&mut b, 0);
    i64_const(&mut b, 32);
    b.push(0x88);
    b.push(0xa7);
    local_set(&mut b, 2);

    local_get(&mut b, 2);
    i32_const(&mut b, 1024);
    i32_const(&mut b, msg.len() as i32);
    call(&mut b, f_s_write);
    b.push(0x1a);
    local_get(&mut b, 2);
    call(&mut b, f_s_drop_w);

    local_get(&mut b, 1);
    call(&mut b, f_stdout_write);
    local_tee(&mut b, 3);
    i32_const(&mut b, 64);
    call(&mut b, f_f_read);
    b.push(0x1a);
    local_get(&mut b, 3);
    call(&mut b, f_f_drop_r);

    i32_const(&mut b, 0); // Ok(())
    call(&mut b, f_task_ret);
    b.push(0x0b);

    let f_run = m.func(ty_v_v, &[(1, CORE_I64), (3, CORE_I32)], b);
    m.exp_fn("run", f_run);

    let mut cb = CompBuilder::new();
    let ty_cli_err = cb.add_type(enc_enum(&["io", "illegal-byte-sequence", "pipe"]));
    let ty_stream_u8 = cb.add_type(enc_stream(Some(Vt::Prim(COMP_U8))));
    let ty_res_cli = cb.add_type(enc_result(None, Some(Vt::Idx(ty_cli_err))));
    let ty_fut_cli = cb.add_type(enc_future(Some(Vt::Idx(ty_res_cli))));

    let mut ib_out = InstTypeBuilder::new();
    let to_s = ib_out.alias_outer_ty(ty_stream_u8);
    let to_f = ib_out.alias_outer_ty(ty_fut_cli);
    let to_fn = ib_out.ty(enc_func_ty(
        false,
        &[("contents", Vt::Idx(to_s))],
        Some(Vt::Idx(to_f)),
    ));
    ib_out.export_func("write-via-stream", to_fn);
    let ty_out_inst = cb.add_type(ib_out.finish());

    let ty_res_unit = cb.add_type(enc_result(None, None));
    let ty_run_fn = cb.add_type(enc_func_ty(true, &[], Some(Vt::Idx(ty_res_unit))));

    let i_stdout = cb.import_interface(WASI_P3_CLI_STDOUT, ty_out_inst);

    let mut mem_mod = CoreMod::new();
    mem_mod.mem(1);
    mem_mod.exp_mem("memory");
    mem_mod.add_bump_realloc("realloc", 4096);
    let cm_mem = cb.core_module(&mem_mod.finish());
    let ci_mem = cb.instantiate_core(cm_mem, &[]);
    let mem = cb.alias_core_memory(ci_mem, "memory");
    let realloc = cb.alias_core_func(ci_mem, "realloc");

    let c_stdout = cb.lower_iface(i_stdout, "write-via-stream", &[]);
    let c_s_new = cb.canon_stream_new(ty_stream_u8);
    let c_s_write = cb.canon_stream_write(ty_stream_u8, &[CanonOpt::Memory(mem)]);
    let c_s_drop_w = cb.canon_stream_drop_writable(ty_stream_u8);
    let c_f_read = cb.canon_future_read(ty_fut_cli, &[CanonOpt::Memory(mem)]);
    let c_f_drop_r = cb.canon_future_drop_readable(ty_fut_cli);
    let c_task_ret = cb.canon_task_return(Vt::Idx(ty_res_unit), &[]);

    let bag_env = cb.core_instance_from_exports(&[
        ("memory", 0x02, mem),
        ("stdout_write", 0x00, c_stdout),
        ("s_new", 0x00, c_s_new),
        ("s_write", 0x00, c_s_write),
        ("s_drop_w", 0x00, c_s_drop_w),
        ("f_read", 0x00, c_f_read),
        ("f_drop_r", 0x00, c_f_drop_r),
        ("task_ret", 0x00, c_task_ret),
    ]);

    let cm_main = cb.core_module(&m.finish());
    let ci_main = cb.instantiate_core(cm_main, &[("env", bag_env)]);
    let cf_run = cb.alias_core_func(ci_main, "run");
    let lf_run = cb.canon_lift(
        cf_run,
        &[
            CanonOpt::Memory(mem),
            CanonOpt::Realloc(realloc),
            CanonOpt::Async,
        ],
        ty_run_fn,
    );
    let run_inst = cb.instance_from_exports(&[("run", 0x01, lf_run)]);
    cb.export_interface(WASI_P3_CLI_RUN, run_inst);
    cb.finish()
}

/// Builds a Core Wasm `wasi:threads` module importing shared memory (`env::memory`),
/// `wasi::thread-spawn`, and `wasi_snapshot_preview1::fd_write`.
///
/// `_start` spawns two threads (`arg = 10` and `arg = 32`); each thread atomically adds `arg` into
/// shared memory `[4]`, increments completion counter `[0]`, and notifies waiters. `_start` waits
/// via `memory.atomic.wait32` until `[0] == 2`, formats the 2-digit decimal sum into
/// `"threads-sum=XX\n"`, and writes it to stdout via `fd_write`.
fn build_core_wasi_threads_module() -> Vec<u8> {
    let mut m = CoreMod::new();
    m.imp_shared_mem("env", "memory", 1, 2);

    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let ty_fd_write = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_v_v = m.ty(&[], &[]);
    let ty_2i32_v = m.ty(&[CORE_I32, CORE_I32], &[]);

    let f_spawn = m.imp_fn("wasi", "thread-spawn", ty_i32_i32);
    let f_fd_write = m.imp_fn("wasi_snapshot_preview1", "fd_write", ty_fd_write);

    // Static template at addr 128: "threads-sum=00\n" (15 bytes)
    m.data(128, b"threads-sum=00\n");

    // wasi_thread_start(tid: i32 [0], arg: i32 [1]):
    //   atomic.rmw.add(addr=4, arg)
    //   atomic.rmw.add(addr=0, 1)
    //   memory.atomic.notify(addr=0, 1)
    let mut b_child = Vec::new();
    i32_const(&mut b_child, 4);
    local_get(&mut b_child, 1);
    b_child.extend_from_slice(&[0xfe, 0x1e, 0x02, 0x00]); // i32.atomic.rmw.add align=2 off=0
    b_child.push(0x1a); // drop
    i32_const(&mut b_child, 0);
    i32_const(&mut b_child, 1);
    b_child.extend_from_slice(&[0xfe, 0x1e, 0x02, 0x00]); // i32.atomic.rmw.add
    b_child.push(0x1a);
    i32_const(&mut b_child, 0);
    i32_const(&mut b_child, 1);
    b_child.extend_from_slice(&[0xfe, 0x00, 0x02, 0x00]); // memory.atomic.notify
    b_child.push(0x1a);
    b_child.push(0x0b);
    let f_thread_start = m.func(ty_2i32_v, &[], b_child);

    // _start():
    //   spawn(10) -> trap if < 0
    //   spawn(32) -> trap if < 0
    //   loop: cur = atomic.load(0); if cur >= 2 break; memory.atomic.wait32(0, cur, -1); br loop
    //   sum = atomic.load(4)
    //   mem[140] = '0' + sum / 10
    //   mem[141] = '0' + sum % 10
    //   iov at 64: { ptr: 128, len: 15 }; fd_write(1, 64, 1, 80)
    let mut b_start = Vec::new();
    i32_const(&mut b_start, 10);
    call(&mut b_start, f_spawn);
    i32_const(&mut b_start, 0);
    b_start.push(0x48); // i32.lt_s
    b_start.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    i32_const(&mut b_start, 32);
    call(&mut b_start, f_spawn);
    i32_const(&mut b_start, 0);
    b_start.push(0x48);
    b_start.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

    // Wait until atomic[0] >= 2 (local 0 = cur, local 1 = sum)
    b_start.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block { loop {
    i32_const(&mut b_start, 0);
    b_start.extend_from_slice(&[0xfe, 0x10, 0x02, 0x00]); // i32.atomic.load
    local_tee(&mut b_start, 0);
    i32_const(&mut b_start, 2);
    b_start.push(0x4f); // i32.ge_u
    b_start.extend_from_slice(&[0x0d, 0x01]); // br_if 1
    i32_const(&mut b_start, 0);
    local_get(&mut b_start, 0);
    i64_const(&mut b_start, -1);
    b_start.extend_from_slice(&[0xfe, 0x01, 0x02, 0x00]); // memory.atomic.wait32
    b_start.push(0x1a);
    b_start.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b]); // br 0; end loop; end block

    // Load sum from [4] and format two ASCII digits at 140..142
    i32_const(&mut b_start, 4);
    b_start.extend_from_slice(&[0xfe, 0x10, 0x02, 0x00]);
    local_set(&mut b_start, 1);

    i32_const(&mut b_start, 140);
    i32_const(&mut b_start, i32::from(b'0'));
    local_get(&mut b_start, 1);
    i32_const(&mut b_start, 10);
    b_start.push(0x6e); // i32.div_u
    b_start.push(0x6a);
    i32_store8(&mut b_start, 0);

    i32_const(&mut b_start, 141);
    i32_const(&mut b_start, i32::from(b'0'));
    local_get(&mut b_start, 1);
    i32_const(&mut b_start, 10);
    b_start.push(0x70); // i32.rem_u
    b_start.push(0x6a);
    i32_store8(&mut b_start, 0);

    // iov = { ptr: 128, len: 15 } at 64
    i32_const(&mut b_start, 64);
    i32_const(&mut b_start, 128);
    i32_store(&mut b_start, 0);
    i32_const(&mut b_start, 64);
    i32_const(&mut b_start, 15);
    i32_store(&mut b_start, 4);

    // fd_write(1, 64, 1, 80)
    i32_const(&mut b_start, 1);
    i32_const(&mut b_start, 64);
    i32_const(&mut b_start, 1);
    i32_const(&mut b_start, 80);
    call(&mut b_start, f_fd_write);
    b_start.push(0x1a);
    b_start.push(0x0b);

    let f_start = m.func(ty_v_v, &[(2, CORE_I32)], b_start);
    m.exp_mem("memory");
    m.exp_fn("_start", f_start);
    m.exp_fn("wasi_thread_start", f_thread_start);
    m.finish()
}

// =============================================================================
// Test 1: Pooled Pre-instantiated WASI 0.2 HTTP Server, Limits, Telemetry & Drain
// =============================================================================

#[test]
fn pooled_wasi_p2_http_server_validation_limits_metrics_and_graceful_drain() {
    // 1. Fail-fast upfront validation before serving:
    //    (a) `max_fuel` without `consume_fuel(true)`
    {
        let engine = Engine::new(&Config::new()).unwrap();
        let comp =
            NativeComponent::from_binary(&engine, &build_p2_http_test_component(50)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = HttpServerConfig {
            max_fuel: Some(10_000),
            ..Default::default()
        };
        let err = serve_wasi_http_fallible(&engine, &comp, listener, cfg, || {
            Ok(WasiHostCtxBuilder::new().build())
        })
        .expect_err("max_fuel without consume_fuel must fail fast");
        assert!(
            err.to_string().contains("consume_fuel"),
            "expected consume_fuel error, got: {err}"
        );
    }

    //    (b) `epoch_timeout` without `epoch_interruption(true)`
    {
        let engine = Engine::new(&Config::new()).unwrap();
        let comp =
            NativeComponent::from_binary(&engine, &build_p2_http_test_component(50)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = HttpServerConfig {
            epoch_timeout: Some(Duration::from_millis(50)),
            ..Default::default()
        };
        let err = serve_wasi_http_fallible(&engine, &comp, listener, cfg, || {
            Ok(WasiHostCtxBuilder::new().build())
        })
        .expect_err("epoch_timeout without epoch_interruption must fail fast");
        assert!(
            err.to_string().contains("epoch_interruption"),
            "expected epoch_interruption error, got: {err}"
        );
    }

    //    (c) Mismatched component imports fail fast via upfront `instantiate_pre`
    {
        let engine = Engine::new(&Config::new()).unwrap();
        let comp =
            NativeComponent::from_binary(&engine, &build_mismatched_import_component()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let err = serve_wasi_http_fallible(
            &engine,
            &comp,
            listener,
            HttpServerConfig::default(),
            || Ok(WasiHostCtxBuilder::new().build()),
        )
        .expect_err("mismatched imports must fail fast before serving");
        assert!(
            err.to_string().contains("nonexistent:pkg/missing@0.1.0"),
            "expected missing import error, got: {err}"
        );
    }

    // Build pooled Engine with consume_fuel + epoch_interruption enabled.
    let mut eng_cfg = Config::new();
    eng_cfg.consume_fuel(true);
    eng_cfg.epoch_interruption(true);
    let mut pool = PoolingAllocationConfig::new();
    pool.total_core_instances(32);
    pool.total_memories(32);
    pool.total_tables(32);
    pool.total_stacks(32);
    pool.total_gc_heaps(32);
    pool.max_unused_warm_slots(16);
    eng_cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
    let engine = Engine::new(&eng_cfg).unwrap();

    // 2. Pooled multi-worker serving + HttpRequestMetrics accuracy:
    {
        let comp =
            NativeComponent::from_binary(&engine, &build_p2_http_test_component(200)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded: Arc<Mutex<Vec<HttpRequestMetrics>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_cb = Arc::clone(&recorded);
        let cfg = HttpServerConfig {
            workers: 2,
            max_requests: Some(8),
            max_fuel: Some(5_000_000),
            on_request: Some(Arc::new(move |m: &HttpRequestMetrics| {
                rec_cb.lock().unwrap().push(m.clone());
            })),
            ..Default::default()
        };

        let srv = thread::spawn({
            let engine = engine.clone();
            move || {
                serve_wasi_http_fallible(&engine, &comp, listener, cfg, || {
                    Ok(WasiHostCtxBuilder::new().build())
                })
            }
        });

        let clients: Vec<_> = (0..8)
            .map(|_| {
                thread::spawn(move || {
                    let resp = send_raw_http(
                        addr,
                        b"GET /fast HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    );
                    assert!(resp.starts_with("HTTP/1.1 200 OK"), "resp={resp:?}");
                    assert!(resp.ends_with("fast-ok"), "resp={resp:?}");
                })
            })
            .collect();
        for c in clients {
            c.join().unwrap();
        }
        srv.join().unwrap().expect("pooled server exited cleanly");

        let metrics = recorded.lock().unwrap();
        assert_eq!(metrics.len(), 8, "expected 8 recorded metrics");
        for m in metrics.iter() {
            assert_eq!(m.method, "GET");
            assert_eq!(m.path, "/fast");
            assert_eq!(m.status, 200);
            assert_eq!(m.protocol, "HTTP/1.1");
            assert!(m.duration > Duration::ZERO);
            assert!(m.bytes_in > 0);
            assert!(m.bytes_out > 0);
            assert!(m.worker_id < 2);
            assert!(m.error.is_none(), "unexpected error: {:?}", m.error);
        }
    }

    // 3. Per-request `max_fuel` exhaustion returns HTTP 500 + records error metric:
    {
        let comp =
            NativeComponent::from_binary(&engine, &build_p2_http_test_component(50)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded: Arc<Mutex<Vec<HttpRequestMetrics>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_cb = Arc::clone(&recorded);
        let cfg = HttpServerConfig {
            workers: 1,
            max_requests: Some(2),
            max_fuel: Some(5_000),
            on_request: Some(Arc::new(move |m: &HttpRequestMetrics| {
                rec_cb.lock().unwrap().push(m.clone());
            })),
            ..Default::default()
        };

        let srv = thread::spawn({
            let engine = engine.clone();
            move || {
                serve_wasi_http_fallible(&engine, &comp, listener, cfg, || {
                    Ok(WasiHostCtxBuilder::new().build())
                })
            }
        });

        let r_burn = send_raw_http(
            addr,
            b"GET /burn HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            r_burn.starts_with("HTTP/1.1 500"),
            "expected 500 on fuel exhaustion, got: {r_burn:?}"
        );
        // Subsequent cheap request on fresh store still gets its own full fuel budget!
        let r_fast = send_raw_http(
            addr,
            b"GET /fast HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            r_fast.starts_with("HTTP/1.1 200 OK") && r_fast.ends_with("fast-ok"),
            "expected 200 OK on /fast, got: {r_fast:?}"
        );
        srv.join().unwrap().unwrap();

        let metrics = recorded.lock().unwrap();
        assert_eq!(metrics.len(), 2);
        let burn_m = metrics.iter().find(|m| m.path == "/burn").unwrap();
        assert_eq!(burn_m.status, 500);
        assert!(burn_m.error.is_some());
        let fast_m = metrics.iter().find(|m| m.path == "/fast").unwrap();
        assert_eq!(fast_m.status, 200);
        assert!(fast_m.error.is_none());
    }

    // 4. Per-request `epoch_timeout` preemption on `/hang` returns HTTP 500 promptly without leak:
    //    Use an engine with ONLY `epoch_interruption(true)` (no fuel) to prove epoch preemption!
    let mut epoch_eng_cfg = Config::new();
    epoch_eng_cfg.epoch_interruption(true);
    let mut epoch_pool = PoolingAllocationConfig::new();
    epoch_pool.total_core_instances(32);
    epoch_pool.total_memories(32);
    epoch_pool.total_tables(32);
    epoch_pool.total_stacks(32);
    epoch_pool.total_gc_heaps(32);
    epoch_eng_cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(epoch_pool));
    let epoch_engine = Engine::new(&epoch_eng_cfg).unwrap();

    {
        let comp =
            NativeComponent::from_binary(&epoch_engine, &build_p2_http_test_component(50)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded: Arc<Mutex<Vec<HttpRequestMetrics>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_cb = Arc::clone(&recorded);
        let cfg = HttpServerConfig {
            workers: 1,
            max_requests: Some(2),
            epoch_timeout: Some(Duration::from_millis(80)),
            on_request: Some(Arc::new(move |m: &HttpRequestMetrics| {
                rec_cb.lock().unwrap().push(m.clone());
            })),
            ..Default::default()
        };

        let srv = thread::spawn({
            let engine = epoch_engine.clone();
            move || {
                serve_wasi_http_fallible(&engine, &comp, listener, cfg, || {
                    Ok(WasiHostCtxBuilder::new().build())
                })
            }
        });

        let t0 = Instant::now();
        let r_hang = send_raw_http(
            addr,
            b"GET /hang HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "epoch_timeout took too long: {:?}",
            t0.elapsed()
        );
        assert!(
            r_hang.starts_with("HTTP/1.1 500"),
            "expected 500 on epoch timeout, got: {r_hang:?}"
        );
        let r_fast = send_raw_http(
            addr,
            b"GET /fast HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            r_fast.starts_with("HTTP/1.1 200 OK") && r_fast.ends_with("fast-ok"),
            "worker must recover after epoch preemption, got: {r_fast:?}"
        );
        srv.join().unwrap().unwrap();

        let metrics = recorded.lock().unwrap();
        let hang_m = metrics.iter().find(|m| m.path == "/hang").unwrap();
        assert_eq!(hang_m.status, 500);
        assert!(
            hang_m.error.as_deref().is_some_and(|e| {
                let low = e.to_ascii_lowercase();
                low.contains("interrupt") || low.contains("epoch")
            }),
            "expected epoch preemption error, got: {:?}",
            hang_m.error
        );
    }

    // 5. Graceful shutdown draining: active `/slow` finishes 200 OK, idle Keep-Alive closes fast:
    {
        let comp = NativeComponent::from_binary(&epoch_engine, &build_p2_http_test_component(220))
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let cfg = HttpServerConfig {
            workers: 1,
            keep_alive_timeout: Duration::from_secs(30),
            shutdown_timeout: Duration::from_secs(5),
            shutdown: Some(Arc::clone(&shutdown)),
            ..Default::default()
        };

        let srv = thread::spawn({
            let engine = epoch_engine.clone();
            move || {
                serve_wasi_http_fallible(&engine, &comp, listener, cfg, || {
                    Ok(WasiHostCtxBuilder::new().build())
                })
            }
        });

        // Client 1: completes one Keep-Alive request, then stays open & IDLE.
        let mut idle_ka = TcpStream::connect(addr).expect("connect idle ka");
        idle_ka
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        idle_ka
            .write_all(b"GET /fast HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
            .unwrap();
        let mut ka_buf = Vec::new();
        let ka_r1 = read_one_http_response(&mut idle_ka, &mut ka_buf, false);
        assert!(ka_r1.starts_with("HTTP/1.1 200 OK") && ka_r1.ends_with("fast-ok"));

        // Client 2: starts `/slow` (220ms sleep inside Wasm).
        let slow_client = thread::spawn(move || {
            send_raw_http(
                addr,
                b"GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
        });
        thread::sleep(Duration::from_millis(50));

        // Signal graceful shutdown while `/slow` is active and `idle_ka` is sitting idle!
        let shut_t0 = Instant::now();
        shutdown.store(true, Ordering::Release);

        let slow_resp = slow_client.join().unwrap();
        assert!(
            slow_resp.starts_with("HTTP/1.1 200 OK") && slow_resp.ends_with("slow-done"),
            "in-flight slow request must complete during graceful drain, got: {slow_resp:?}"
        );
        srv.join().unwrap().unwrap();
        let shut_elapsed = shut_t0.elapsed();
        assert!(
            shut_elapsed < Duration::from_secs(2),
            "graceful shutdown hung on idle keep-alive socket: {shut_elapsed:?}"
        );

        // Idle keep-alive client sees clean EOF (or connection reset on shutdown).
        let mut eof_buf = [0u8; 16];
        let eof_res = idle_ka.read(&mut eof_buf);
        assert!(
            matches!(eof_res, Ok(0) | Err(_)),
            "expected closed idle keep-alive socket, got {eof_res:?}"
        );
    }

    // 6. `shutdown_timeout` cap when an active request exceeds the configured drain budget:
    {
        let comp =
            NativeComponent::from_binary(&epoch_engine, &build_p2_http_test_component(1_500))
                .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let cfg = HttpServerConfig {
            workers: 1,
            shutdown_timeout: Duration::from_millis(120),
            shutdown: Some(Arc::clone(&shutdown)),
            ..Default::default()
        };

        let srv = thread::spawn({
            let engine = epoch_engine.clone();
            move || {
                serve_wasi_http_fallible(&engine, &comp, listener, cfg, || {
                    Ok(WasiHostCtxBuilder::new().build())
                })
            }
        });

        let mut stuck_client = TcpStream::connect(addr).unwrap();
        stuck_client
            .write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        thread::sleep(Duration::from_millis(40));

        let shut_t0 = Instant::now();
        shutdown.store(true, Ordering::Release);
        srv.join().unwrap().unwrap();
        let shut_elapsed = shut_t0.elapsed();
        assert!(
            shut_elapsed < Duration::from_millis(900),
            "shutdown_timeout (120ms) was not enforced: exited in {shut_elapsed:?}"
        );
        drop(stuck_client);
    }
}

// =============================================================================
// Test 2: Single-Request `run_wasi_p3_http_handler_async` + SemVer `0.3.*`
// =============================================================================

#[test]
fn wasi_p3_http_handler_single_request_and_semver_lookup() {
    let engine = Engine::new(&Config::new()).unwrap();
    let rt = AsyncComponentRuntime::new();

    for export_iface in &[WASI_P3_HTTP_HANDLER, "wasi:http/handler@0.3.1"] {
        let wasm = build_p3_http_handler_component(export_iface, 50);
        let comp = NativeComponent::from_binary(&engine, &wasm).unwrap();
        let mut linker: NativeComponentLinker<wtime_component_host::WasiHostCtx> =
            NativeComponentLinker::new(&engine);
        let types = add_wasi_p3_to_linker(&mut linker, |ctx| ctx).unwrap();
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker.instantiate(&mut store, &comp).unwrap();

        // Direct `run_wasi_p3_http_handler_async` on `/hello`
        let req_hello = HttpRequest {
            method: "GET".into(),
            scheme: "http".into(),
            authority: "localhost".into(),
            path_with_query: "/hello".into(),
            headers: vec![],
            body: vec![],
        };
        let resp = rt
            .block_on(run_wasi_p3_http_handler_async(&mut store, &inst, req_hello))
            .unwrap_or_else(|e| panic!("handler ({export_iface}) failed: {e}"));
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello-p3");
        assert!(
            resp.headers
                .iter()
                .any(|(k, v)| k == "x-handler" && v == b"wasi-p3")
        );

        // Configurable variant with request body + request trailers -> response body + response trailers
        let req_echo = HttpRequest {
            method: "POST".into(),
            scheme: "http".into(),
            authority: "localhost".into(),
            path_with_query: "/echo".into(),
            headers: vec![("content-type".into(), b"text/plain".to_vec())],
            body: b"streamed-p3-payload".to_vec(),
        };
        let mut store2 = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst2 = linker.instantiate(&mut store2, &comp).unwrap();
        let (echo_resp, resp_trailers) = rt
            .block_on(run_wasi_p3_http_handler_with_config_async(
                &mut store2,
                &inst2,
                req_echo,
                Some(vec![("x-req-tr".into(), b"1".to_vec())]),
                Some(types),
                &WasiP2Config::default(),
            ))
            .unwrap_or_else(|e| panic!("echo handler ({export_iface}) failed: {e}"));
        assert_eq!(echo_resp.status, 201);
        assert_eq!(echo_resp.body, b"streamed-p3-payload");
        assert!(
            echo_resp
                .headers
                .iter()
                .any(|(k, v)| k == "x-req-trailer" && v == b"yes"),
            "headers={:?}",
            echo_resp.headers
        );
        let tr = resp_trailers.expect("expected response trailers");
        assert!(
            tr.iter().any(|(k, v)| k == "x-resp-tr" && v == b"ok"),
            "trailers={tr:?}"
        );
    }
}

// =============================================================================
// Test 3: `serve_wasi_p3_http` Bidirectional Streaming, Keep-Alive, HEAD, Pool
// =============================================================================

#[test]
fn wasi_p3_http_server_live_streaming_chunked_request_keepalive_head_pooling_and_metrics() {
    let mut eng_cfg = Config::new();
    let mut pool = PoolingAllocationConfig::new();
    pool.total_core_instances(64);
    pool.total_memories(64);
    pool.total_tables(64);
    pool.total_stacks(64);
    pool.total_gc_heaps(64);
    pool.max_unused_warm_slots(32);
    eng_cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
    let engine = Engine::new(&eng_cfg).unwrap();

    // Upfront fail-fast check on `serve_wasi_p3_http_fallible`
    {
        let bad =
            NativeComponent::from_binary(&engine, &build_mismatched_import_component()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let err = serve_wasi_p3_http_fallible(
            &engine,
            &bad,
            listener,
            HttpServerConfig::default(),
            || Ok(WasiHostCtxBuilder::new().build()),
        )
        .expect_err("P3 server must fail fast on mismatched imports");
        assert!(err.to_string().contains("nonexistent:pkg/missing@0.1.0"));
    }

    let comp = NativeComponent::from_binary(
        &engine,
        &build_p3_http_handler_component(WASI_P3_HTTP_HANDLER, 240),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let metrics: Arc<Mutex<Vec<HttpRequestMetrics>>> = Arc::new(Mutex::new(Vec::new()));
    let metrics_cb = Arc::clone(&metrics);

    let cfg = HttpServerConfig {
        workers: 4,
        shutdown: Some(Arc::clone(&shutdown)),
        on_request: Some(Arc::new(move |m: &HttpRequestMetrics| {
            metrics_cb.lock().unwrap().push(m.clone());
        })),
        ..Default::default()
    };

    let srv = thread::spawn({
        let engine = engine.clone();
        move || {
            serve_wasi_p3_http(&engine, &comp, listener, cfg, || {
                WasiHostCtxBuilder::new().build()
            })
        }
    });

    // 1. TRUE LIVE STREAMING PROOF: chunk 1 arrives BEFORE the 240ms guest sleep elapses,
    //    followed by chunk 2 + chunked trailer `x-p3-trailer: done`!
    {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let t0 = Instant::now();
        s.write_all(b"GET /stream HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut buf = Vec::new();
        read_until_pattern(&mut s, &mut buf, b"chunk-1\n");
        let first_chunk_latency = t0.elapsed();
        assert!(
            first_chunk_latency < Duration::from_millis(190),
            "chunk-1 arrived after {first_chunk_latency:?} (>= 190ms) — response was buffered instead of live-streamed!"
        );

        let mut rest = Vec::new();
        s.read_to_end(&mut rest).unwrap();
        buf.extend_from_slice(&rest);
        let total_elapsed = t0.elapsed();
        let full = String::from_utf8_lossy(&buf);
        let lower = full.to_ascii_lowercase();
        assert!(full.starts_with("HTTP/1.1 200 OK"), "full={full:?}");
        assert!(
            lower.contains("transfer-encoding: chunked"),
            "full={full:?}"
        );
        assert!(lower.contains("x-mode: live"), "full={full:?}");
        assert!(full.contains("chunk-1\n"), "full={full:?}");
        assert!(full.contains("chunk-2\n"), "full={full:?}");
        assert!(
            lower.contains("x-p3-trailer: done"),
            "missing chunked trailer in P3 streaming response: {full:?}"
        );
        assert!(
            total_elapsed >= Duration::from_millis(200),
            "expected >= 200ms total streaming duration, got {total_elapsed:?}"
        );
    }

    // 2. Streaming incoming chunked POST body + request trailers -> echoed with response trailers:
    {
        let req = concat!(
            "POST /echo HTTP/1.1\r\n",
            "Host: localhost\r\n",
            "Transfer-Encoding: chunked\r\n",
            "Connection: close\r\n",
            "\r\n",
            "6\r\nalpha-\r\n",
            "5\r\nbeta-\r\n",
            "5\r\ngamma\r\n",
            "0\r\n",
            "x-req-tr: present\r\n",
            "\r\n",
        );
        let resp = send_raw_http(addr, req.as_bytes());
        let lower = resp.to_ascii_lowercase();
        assert!(resp.starts_with("HTTP/1.1 201"), "resp={resp:?}");
        assert!(lower.contains("x-req-trailer: yes"), "resp={resp:?}");
        assert!(lower.contains("x-resp-tr: ok"), "resp={resp:?}");
        assert!(resp.contains("alpha-beta-gamma"), "resp={resp:?}");
    }

    // 3. Persistent Keep-Alive reuse + `HEAD` body suppression:
    {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = Vec::new();

        s.write_all(b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
            .unwrap();
        let r1 = read_one_http_response(&mut s, &mut buf, false);
        assert!(r1.starts_with("HTTP/1.1 200 OK") && r1.ends_with("hello-p3"));

        s.write_all(b"HEAD /hello HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
            .unwrap();
        let r2 = read_one_http_response(&mut s, &mut buf, true);
        let r2_lower = r2.to_ascii_lowercase();
        assert!(r2.starts_with("HTTP/1.1 200 OK"), "HEAD resp={r2:?}");
        assert!(r2_lower.contains("content-length: 8"), "HEAD resp={r2:?}");
        assert!(
            r2.ends_with("\r\n\r\n"),
            "HEAD must emit zero body bytes: {r2:?}"
        );

        s.write_all(b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let r3 = read_one_http_response(&mut s, &mut buf, false);
        assert!(r3.starts_with("HTTP/1.1 200 OK") && r3.ends_with("hello-p3"));
    }

    // 4. Multi-worker concurrency (24 concurrent clients across 4 workers with pooling):
    {
        let handles: Vec<_> = (0..24)
            .map(|_| {
                thread::spawn(move || {
                    let resp = send_raw_http(
                        addr,
                        b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    );
                    assert!(
                        resp.starts_with("HTTP/1.1 200 OK") && resp.ends_with("hello-p3"),
                        "concurrent resp={resp:?}"
                    );
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    shutdown.store(true, Ordering::Release);
    srv.join().unwrap().expect("P3 server shutdown cleanly");

    let recorded = metrics.lock().unwrap();
    // 1 (/stream) + 1 (/echo) + 3 (Keep-Alive GET/HEAD/GET) + 24 (concurrent) = 29
    assert_eq!(recorded.len(), 29, "expected 29 P3 request metrics");
    assert!(recorded.iter().all(|m| m.error.is_none()));
    assert!(recorded.iter().all(|m| m.worker_id < 4));
    assert!(
        recorded
            .iter()
            .any(|m| m.method == "HEAD" && m.status == 200)
    );
    assert!(
        recorded
            .iter()
            .any(|m| m.path == "/stream" && m.status == 200)
    );
    assert!(
        recorded
            .iter()
            .any(|m| m.path == "/echo" && m.status == 201)
    );
}

// =============================================================================
// Test 4: Inbound TLS 1.3 on `serve_wasi_p3_http` (`--features tls`)
// =============================================================================

#[cfg(feature = "tls")]
mod p3_tls_tests {
    use super::*;
    use rcgen::{CertificateParams, PublicKeyData, SignatureAlgorithm, SigningKey};
    use ring::rand::{SecureRandom, SystemRandom};
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
    use wtime_component_host::wasi_http::TlsServerConfig;

    struct RingP256Key {
        key_pair: EcdsaKeyPair,
        pkcs8_der: Vec<u8>,
    }

    impl RingP256Key {
        fn generate() -> Self {
            let rng = SystemRandom::new();
            let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
            let pkcs8_der = doc.as_ref().to_vec();
            let key_pair =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8_der, &rng)
                    .unwrap();
            Self {
                key_pair,
                pkcs8_der,
            }
        }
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
        fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
            let rng = SystemRandom::new();
            let sig = self
                .key_pair
                .sign(&rng, msg)
                .map_err(|_| rcgen::Error::RemoteKeyError)?;
            Ok(sig.as_ref().to_vec())
        }
    }

    fn encode_pem(label: &str, der: &[u8]) -> Vec<u8> {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut b64 = String::with_capacity((der.len() * 4) / 3 + 4);
        for chunk in der.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = if chunk.len() > 1 {
                u32::from(chunk[1])
            } else {
                0
            };
            let b2 = if chunk.len() > 2 {
                u32::from(chunk[2])
            } else {
                0
            };
            let triple = (b0 << 16) | (b1 << 8) | b2;
            b64.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
            b64.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
            if chunk.len() > 1 {
                b64.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
            } else {
                b64.push('=');
            }
            if chunk.len() > 2 {
                b64.push(TABLE[(triple & 0x3f) as usize] as char);
            } else {
                b64.push('=');
            }
        }
        let mut pem = format!("-----BEGIN {label}-----\n");
        for line in b64.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(line).unwrap());
            pem.push('\n');
        }
        pem.push_str(&format!("-----END {label}-----\n"));
        pem.into_bytes()
    }

    fn generate_self_signed_pem_pair(sans: Vec<String>) -> (Vec<u8>, Vec<u8>) {
        let key = RingP256Key::generate();
        let mut params = CertificateParams::new(sans).unwrap();
        let mut serial = [0u8; 8];
        SystemRandom::new().fill(&mut serial).unwrap();
        serial[0] &= 0x7f;
        if serial == [0u8; 8] {
            serial[7] = 1;
        }
        params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
        let cert = params.self_signed(&key).unwrap();
        (
            cert.pem().into_bytes(),
            encode_pem("PRIVATE KEY", &key.pkcs8_der),
        )
    }

    fn build_client_config(cert_pem: &[u8]) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        let mut cursor = io::Cursor::new(cert_pem);
        for cert in rustls_pemfile::certs(&mut cursor) {
            roots.add(cert.unwrap()).unwrap();
        }
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(cfg)
    }

    #[test]
    fn wasi_p3_http_server_inbound_tls13_streaming() {
        let engine = Engine::new(&Config::new()).unwrap();
        let comp = NativeComponent::from_binary(
            &engine,
            &build_p3_http_handler_component(WASI_P3_HTTP_HANDLER, 180),
        )
        .unwrap();
        let (cert_pem, key_pem) =
            generate_self_signed_pem_pair(vec!["localhost".into(), "127.0.0.1".into()]);
        let client_cfg = build_client_config(&cert_pem);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let cfg = HttpServerConfig {
            workers: 2,
            tls_server: Some(TlsServerConfig::from_pem(cert_pem, key_pem)),
            shutdown: Some(Arc::clone(&shutdown)),
            ..Default::default()
        };

        let srv = thread::spawn(move || {
            serve_wasi_p3_http(&engine, &comp, listener, cfg, || {
                WasiHostCtxBuilder::new().build()
            })
        });

        let tcp = TcpStream::connect(addr).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let conn =
            ClientConnection::new(client_cfg, ServerName::try_from("localhost").unwrap()).unwrap();
        let mut tls = StreamOwned::new(conn, tcp);
        tls.write_all(b"GET /stream HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        tls.flush().unwrap();

        let mut resp_bytes = Vec::new();
        let _ = tls.read_to_end(&mut resp_bytes);
        let resp = String::from_utf8_lossy(&resp_bytes);
        let lower = resp.to_ascii_lowercase();
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "TLS P3 resp={resp:?}");
        assert!(resp.contains("chunk-1\n") && resp.contains("chunk-2\n"));
        assert!(lower.contains("x-p3-trailer: done"));

        shutdown.store(true, Ordering::Release);
        srv.join().unwrap().expect("TLS P3 server exited cleanly");
    }
}

// =============================================================================
// Test 5: `wtime-run` CLI Auto-Dispatch (P3 CLI, wasi:threads, P3 HTTP serve)
// =============================================================================

#[test]
fn wtime_run_cli_auto_dispatch_p3_cli_wasi_threads_and_p3_serve_sigterm() {
    let bin = env!("CARGO_BIN_EXE_wtime-run");
    let dir = fresh_temp_dir("cli-auto-dispatch");

    // 1. Auto-dispatch WASI Preview 3 CLI (`wasi:cli/run@0.3.0`)
    {
        let p3_cli_path = dir.join("p3_hello.wasm");
        fs::write(
            &p3_cli_path,
            build_p3_cli_hello_component(b"hello-from-wasi-p3-cli\n"),
        )
        .unwrap();
        let out = Command::new(bin).arg(&p3_cli_path).output().unwrap();
        assert!(
            out.status.success(),
            "wtime-run P3 CLI failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "hello-from-wasi-p3-cli\n"
        );
    }

    // 2. Auto-dispatch Core Wasm `wasi:threads` (`env::memory` shared + `wasi::thread-spawn`)
    {
        let threads_path = dir.join("wasi_threads.wasm");
        fs::write(&threads_path, build_core_wasi_threads_module()).unwrap();
        let out = Command::new(bin)
            .args(["--max-threads", "8"])
            .arg(&threads_path)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "wtime-run wasi:threads failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "threads-sum=42\n");
    }

    // 3. `wtime-run serve` auto-dispatching WASI Preview 3 HTTP + `--pooling` + `--access-log`
    //    + graceful SIGTERM draining (`#[cfg(unix)]`):
    #[cfg(unix)]
    {
        let p3_http_path = dir.join("p3_http.wasm");
        fs::write(
            &p3_http_path,
            build_p3_http_handler_component(WASI_P3_HTTP_HANDLER, 50),
        )
        .unwrap();

        let mut child = Command::new(bin)
            .args([
                "serve",
                "--addr",
                "127.0.0.1:0",
                "--workers",
                "2",
                "--pooling",
                "--pooling-max-instances",
                "32",
                "--shutdown-timeout-ms",
                "3000",
                "--access-log",
            ])
            .arg(&p3_http_path)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn wtime-run serve");

        let stderr = child.stderr.take().expect("stderr piped");
        let mut reader = BufReader::new(stderr);
        let mut banner = String::new();
        reader.read_line(&mut banner).expect("read serving banner");
        assert!(
            banner.contains("(wasi:http@0.3)") && banner.contains("http://127.0.0.1:"),
            "unexpected serving banner: {banner:?}"
        );
        let addr_str = banner
            .split("http://")
            .nth(1)
            .expect("http:// in banner")
            .trim();
        let addr: std::net::SocketAddr = addr_str.parse().expect("parse bound addr");

        // Send a real HTTP request and verify 200 OK + structured access log line
        let resp = send_raw_http(
            addr,
            b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            resp.starts_with("HTTP/1.1 200 OK") && resp.ends_with("hello-p3"),
            "unexpected serve response: {resp:?}"
        );

        let mut access_line = String::new();
        reader.read_line(&mut access_line).expect("read access log");
        assert!(
            access_line.contains("wtime-run: access")
                && access_line.contains("method=GET")
                && access_line.contains("path=/hello")
                && access_line.contains("status=200"),
            "unexpected access log line: {access_line:?}"
        );

        // Send SIGTERM via `/bin/kill` (zero unsafe) and verify graceful exit 0!
        let kill_status = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .expect("send SIGTERM");
        assert!(kill_status.success(), "kill -TERM failed");

        let mut remaining_stderr = String::new();
        reader
            .read_to_string(&mut remaining_stderr)
            .expect("read remaining stderr");
        let exit_status = child.wait().expect("wait wtime-run serve");
        assert!(
            exit_status.success(),
            "wtime-run serve did not exit cleanly on SIGTERM: status={exit_status:?}, stderr={remaining_stderr:?}"
        );
        assert!(
            remaining_stderr.contains("shutdown signal received"),
            "expected graceful shutdown log, got: {remaining_stderr:?}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn remediation_p3_auto_types_shutdown_preempts_hang_and_multi_server_epoch_isolation() {
    // 1. `run_wasi_p3_http_handler_async` (no explicit `WasiP3Types`) automatically resolves
    //    `types.http_fields` so body-consuming handlers receiving trailers futures never trap.
    {
        let engine = Engine::default();
        let comp = NativeComponent::from_bytes(
            &engine,
            &build_p3_http_handler_component(WASI_P3_HTTP_HANDLER, 0),
        )
        .expect("compile P3 handler");
        let mut linker = NativeComponentLinker::new(&engine);
        let _types = add_wasi_p3_to_linker(&mut linker, |ctx| ctx).expect("link P3");
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker
            .instantiate(&mut store, &comp)
            .expect("instantiate P3");
        let req = HttpRequest {
            method: "POST".to_owned(),
            scheme: "http".to_owned(),
            authority: "localhost".to_owned(),
            path_with_query: "/echo".to_owned(),
            headers: vec![("content-type".to_owned(), b"text/plain".to_vec())],
            body: b"auto-resolved-fields".to_vec(),
        };
        let rt = AsyncComponentRuntime::new();
        let resp = rt
            .block_on(run_wasi_p3_http_handler_async(&mut store, &inst, req))
            .expect("run_wasi_p3_http_handler_async must auto-resolve fields type");
        assert_eq!(resp.status, 201);
        assert_eq!(resp.body, b"auto-resolved-fields");
    }

    // 2. `shutdown_timeout` preempts a CPU-bound non-yielding Wasm HTTP handler even when
    //    `max_fuel: None` and `epoch_timeout: None`.
    {
        let engine = Engine::default();
        let comp = NativeComponent::from_bytes(&engine, &build_p2_http_test_component(10))
            .expect("compile P2 hang component");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind shutdown preemption");
        let addr = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let cfg = HttpServerConfig {
            workers: 1,
            max_fuel: None,
            epoch_timeout: None,
            shutdown: Some(Arc::clone(&shutdown)),
            shutdown_timeout: Duration::from_millis(180),
            ..HttpServerConfig::default()
        };
        let srv_engine = engine.clone();
        let srv_comp = comp.clone();
        let srv = thread::spawn(move || {
            serve_wasi_http_fallible(&srv_engine, &srv_comp, listener, cfg, || {
                Ok(WasiHostCtxBuilder::new().build())
            })
        });

        let mut hang_client = TcpStream::connect(addr).expect("connect /hang");
        let _ = hang_client.set_read_timeout(Some(Duration::from_secs(3)));
        hang_client
            .write_all(b"GET /hang HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .expect("write /hang");
        hang_client.flush().unwrap();

        // Give the handler time to enter the infinite Wasm loop, then request graceful shutdown.
        thread::sleep(Duration::from_millis(40));
        let stop_started = Instant::now();
        shutdown.store(true, Ordering::Release);

        let srv_res = srv.join().expect("server thread must not panic");
        assert!(
            srv_res.is_ok(),
            "server must exit cleanly after preempting non-yielding guest: {srv_res:?}"
        );
        assert!(
            stop_started.elapsed() < Duration::from_secs(2),
            "shutdown_timeout watchdog failed to preempt spinning guest promptly ({:?})",
            stop_started.elapsed()
        );
        drop(hang_client);
    }

    // 3. Shared-Engine multi-server epoch isolation + async suspended guest cancellation:
    //    Server A (`epoch_timeout = 60ms`) cancels an async sleeping P3 handler (`wait-for 1500ms`)
    //    well before 1500ms WITHOUT shortening Server B's (`epoch_timeout = 2000ms`) 250ms sleep
    //    on the exact same `Engine`!
    {
        let mut ecfg = Config::new();
        ecfg.epoch_interruption(true);
        let engine = Engine::new(&ecfg).expect("epoch engine");

        let comp_a = NativeComponent::from_bytes(
            &engine,
            &build_p3_http_handler_component(WASI_P3_HTTP_HANDLER, 1500),
        )
        .expect("compile P3 slow stream");
        let comp_b = NativeComponent::from_bytes(&engine, &build_p2_http_test_component(250))
            .expect("compile P2 250ms sleep");

        let listener_a = TcpListener::bind("127.0.0.1:0").expect("bind server A");
        let addr_a = listener_a.local_addr().unwrap();
        let listener_b = TcpListener::bind("127.0.0.1:0").expect("bind server B");
        let addr_b = listener_b.local_addr().unwrap();

        let stop_a = Arc::new(AtomicBool::new(false));
        let stop_b = Arc::new(AtomicBool::new(false));
        let metrics_a: Arc<Mutex<Vec<HttpRequestMetrics>>> = Arc::new(Mutex::new(Vec::new()));
        let metrics_a_cb = Arc::clone(&metrics_a);

        let cfg_a = HttpServerConfig {
            workers: 1,
            epoch_timeout: Some(Duration::from_millis(60)),
            shutdown: Some(Arc::clone(&stop_a)),
            shutdown_timeout: Duration::from_secs(2),
            on_request: Some(Arc::new(move |m: &HttpRequestMetrics| {
                metrics_a_cb.lock().unwrap().push(m.clone());
            })),
            ..HttpServerConfig::default()
        };
        let cfg_b = HttpServerConfig {
            workers: 1,
            epoch_timeout: Some(Duration::from_millis(2000)),
            shutdown: Some(Arc::clone(&stop_b)),
            shutdown_timeout: Duration::from_secs(2),
            ..HttpServerConfig::default()
        };

        let eng_a = engine.clone();
        let srv_a = thread::spawn(move || {
            serve_wasi_p3_http_fallible(&eng_a, &comp_a, listener_a, cfg_a, || {
                Ok(WasiHostCtxBuilder::new().build())
            })
        });
        let eng_b = engine.clone();
        let srv_b = thread::spawn(move || {
            serve_wasi_http_fallible(&eng_b, &comp_b, listener_b, cfg_b, || {
                Ok(WasiHostCtxBuilder::new().build())
            })
        });

        // Drive both servers concurrently so Server A's 60ms epoch deadline ticks while Server B's
        // 250ms request is in flight on the shared Engine.
        let t_a = thread::spawn(move || {
            let started = Instant::now();
            let resp = send_raw_http(
                addr_a,
                b"GET /stream HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            );
            (started.elapsed(), resp)
        });
        let t_b = thread::spawn(move || {
            send_raw_http(
                addr_b,
                b"GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
        });

        let (elapsed_a, _resp_a) = t_a.join().expect("client A");
        let resp_b = t_b.join().expect("client B");

        stop_a.store(true, Ordering::Release);
        stop_b.store(true, Ordering::Release);
        srv_a.join().expect("srv_a thread").expect("srv_a ok");
        srv_b.join().expect("srv_b thread").expect("srv_b ok");

        assert!(
            elapsed_a < Duration::from_millis(900),
            "Server A epoch_timeout (60ms) did not cancel async-suspended guest promptly ({elapsed_a:?})"
        );
        let rec_a = metrics_a.lock().unwrap();
        assert_eq!(rec_a.len(), 1, "expected 1 metric on Server A: {rec_a:?}");
        assert!(
            rec_a[0].error.is_some(),
            "expected timeout error recorded on Server A: {:?}",
            rec_a[0]
        );

        assert!(
            resp_b.starts_with("HTTP/1.1 200 OK") && resp_b.ends_with("slow-done"),
            "Server B's 2000ms epoch budget was corrupted by Server A on shared Engine: {resp_b:?}"
        );
    }
}

#[test]
#[ignore = "opt-in release HTTP throughput benchmark; run with --release -- --ignored --nocapture"]
fn bench_p2_vs_p3_http_server_throughput() {
    fn read_h1_response(stream: &mut TcpStream, buf: &mut Vec<u8>) -> usize {
        buf.clear();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut tmp).expect("read http response header");
            assert!(n > 0, "unexpected EOF reading response header");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let head = std::str::from_utf8(&buf[..header_end]).expect("utf8 head");
        let mut content_len = None;
        let mut chunked = false;
        for line in head.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse::<usize>().ok();
                } else if k.eq_ignore_ascii_case("transfer-encoding")
                    && v.to_ascii_lowercase().contains("chunked")
                {
                    chunked = true;
                }
            }
        }
        if let Some(cl) = content_len {
            let target = header_end + cl;
            while buf.len() < target {
                let n = stream.read(&mut tmp).expect("read body");
                assert!(n > 0, "unexpected EOF reading body");
                buf.extend_from_slice(&tmp[..n]);
            }
            cl
        } else if chunked {
            let mut pos = header_end;
            let mut body_bytes = 0usize;
            loop {
                let line_end = loop {
                    if let Some(rel) = buf[pos..].windows(2).position(|w| w == b"\r\n") {
                        break pos + rel;
                    }
                    let n = stream.read(&mut tmp).expect("read chunk size");
                    assert!(n > 0, "unexpected EOF reading chunk size");
                    buf.extend_from_slice(&tmp[..n]);
                };
                let size_str = std::str::from_utf8(&buf[pos..line_end]).expect("chunk size utf8");
                let sz = usize::from_str_radix(size_str.trim(), 16).expect("chunk size hex");
                pos = line_end + 2;
                if sz == 0 {
                    // Consume trailing headers (if any) ending in empty `\r\n` line.
                    loop {
                        let tr_end = loop {
                            if let Some(rel) = buf[pos..].windows(2).position(|w| w == b"\r\n") {
                                break pos + rel;
                            }
                            let n = stream.read(&mut tmp).expect("read chunk trailer");
                            assert!(n > 0, "unexpected EOF reading chunk trailer");
                            buf.extend_from_slice(&tmp[..n]);
                        };
                        let is_empty = tr_end == pos;
                        pos = tr_end + 2;
                        if is_empty {
                            return body_bytes;
                        }
                    }
                }
                let need = pos + sz + 2;
                while buf.len() < need {
                    let n = stream.read(&mut tmp).expect("read chunk data");
                    assert!(n > 0, "unexpected EOF reading chunk data");
                    buf.extend_from_slice(&tmp[..n]);
                }
                body_bytes += sz;
                pos = need;
            }
        } else {
            0
        }
    }

    fn run_h1_keepalive_bench(
        addr: std::net::SocketAddr,
        req_bytes: &[u8],
        clients: usize,
        reqs_per_client: usize,
        rounds: usize,
    ) -> f64 {
        let mut rps_samples = Vec::with_capacity(rounds);
        for round in 0..=rounds {
            let t0 = Instant::now();
            thread::scope(|s| {
                for _ in 0..clients {
                    s.spawn(|| {
                        let mut stream = TcpStream::connect(addr).expect("connect");
                        stream.set_nodelay(true).ok();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(10)))
                            .expect("read timeout");
                        let mut buf = Vec::with_capacity(8192);
                        for _ in 0..reqs_per_client {
                            stream.write_all(req_bytes).expect("write req");
                            let _ = read_h1_response(&mut stream, &mut buf);
                        }
                    });
                }
            });
            let elapsed = t0.elapsed().as_secs_f64();
            if round > 0 {
                rps_samples.push((clients * reqs_per_client) as f64 / elapsed);
            }
        }
        rps_samples.sort_by(|a, b| a.total_cmp(b));
        rps_samples[rps_samples.len() / 2]
    }

    let mut eng_cfg = Config::new();
    let mut pool = PoolingAllocationConfig::new();
    pool.total_core_instances(128);
    pool.total_memories(128);
    pool.total_tables(128);
    pool.total_stacks(128);
    pool.total_gc_heaps(128);
    pool.max_unused_warm_slots(64);
    eng_cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
    let engine = Engine::new(&eng_cfg).unwrap();

    let p2_comp = NativeComponent::from_binary(&engine, &build_p2_http_test_component(0)).unwrap();
    let p3_comp = NativeComponent::from_binary(
        &engine,
        &build_p3_http_handler_component(WASI_P3_HTTP_HANDLER, 0),
    )
    .unwrap();

    // Direct phase breakdown (no TCP): compare P2 vs P3 instantiation and handler call latency.
    {
        use wtime_component_host::{
            AsyncComponentRuntime, NativeComponentLinker, add_wasi_p2_with_config_async_to_linker,
            add_wasi_p3_with_config_to_linker, run_wasi_http_incoming_handler_async,
            run_wasi_p3_http_handler_async,
        };
        use wtime_wasi_host::WasiHostCtx;
        let mut p2_linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
        add_wasi_p2_with_config_async_to_linker(&mut p2_linker, Default::default(), |c| c).unwrap();
        let p2_pre = p2_linker.instantiate_pre(&p2_comp).unwrap();

        let mut p3_linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
        add_wasi_p3_with_config_to_linker(&mut p3_linker, Default::default(), |c| c).unwrap();
        let p3_pre = p3_linker.instantiate_pre(&p3_comp).unwrap();

        let n = 500usize;
        let rt = AsyncComponentRuntime::new();
        let (p2_inst_ns, p2_call_ns) = rt.block_on(async {
            let mut inst_ns = 0u128;
            let mut call_ns = 0u128;
            for _ in 0..n {
                let t0 = Instant::now();
                let mut store =
                    wtime_aot_host::Store::try_new(&engine, WasiHostCtxBuilder::new().build())
                        .unwrap();
                let inst = p2_pre.instantiate(&mut store).unwrap();
                let t1 = Instant::now();
                let resp = run_wasi_http_incoming_handler_async(
                    &mut store,
                    &inst,
                    HttpRequest::get("/fast"),
                )
                .await
                .unwrap();
                assert_eq!(resp.status, 200);
                let t2 = Instant::now();
                inst_ns += (t1 - t0).as_nanos();
                call_ns += (t2 - t1).as_nanos();
            }
            (inst_ns as f64 / n as f64, call_ns as f64 / n as f64)
        });
        let (p3_inst_ns, p3_call_ns) = rt.block_on(async {
            let mut inst_ns = 0u128;
            let mut call_ns = 0u128;
            for _ in 0..n {
                let t0 = Instant::now();
                let mut store =
                    wtime_aot_host::Store::try_new(&engine, WasiHostCtxBuilder::new().build())
                        .unwrap();
                let inst = p3_pre.instantiate(&mut store).unwrap();
                let t1 = Instant::now();
                let resp =
                    run_wasi_p3_http_handler_async(&mut store, &inst, HttpRequest::get("/hello"))
                        .await
                        .unwrap();
                assert_eq!(resp.status, 200);
                let t2 = Instant::now();
                inst_ns += (t1 - t0).as_nanos();
                call_ns += (t2 - t1).as_nanos();
            }
            (inst_ns as f64 / n as f64, call_ns as f64 / n as f64)
        });
        eprintln!(
            "[bench] direct phases (no TCP): P2 inst={:.1}us call={:.1}us total={:.1}us | P3 inst={:.1}us call={:.1}us total={:.1}us",
            p2_inst_ns / 1e3,
            p2_call_ns / 1e3,
            (p2_inst_ns + p2_call_ns) / 1e3,
            p3_inst_ns / 1e3,
            p3_call_ns / 1e3,
            (p3_inst_ns + p3_call_ns) / 1e3,
        );
    }

    let p2_req = b"GET /fast HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n";
    let p3_get_req = b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n";
    let echo_body = vec![b'x'; 4096];
    let mut p3_echo_req = format!(
        "POST /echo HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
        echo_body.len()
    )
    .into_bytes();
    p3_echo_req.extend_from_slice(&echo_body);

    for &workers in &[1usize, 4usize] {
        // P2 baseline
        let p2_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let p2_addr = p2_listener.local_addr().unwrap();
        let p2_stop = Arc::new(AtomicBool::new(false));
        let p2_cfg = HttpServerConfig {
            workers,
            max_requests_per_connection: 10_000,
            shutdown: Some(Arc::clone(&p2_stop)),
            ..Default::default()
        };
        let p2_srv = thread::spawn({
            let engine = engine.clone();
            let comp = p2_comp.clone();
            move || {
                serve_wasi_http_fallible(&engine, &comp, p2_listener, p2_cfg, || {
                    Ok(WasiHostCtxBuilder::new().build())
                })
            }
        });
        let p2_rps = run_h1_keepalive_bench(p2_addr, p2_req, 8, 400, 3);
        p2_stop.store(true, Ordering::Release);
        p2_srv.join().unwrap().unwrap();

        // P3 GET + P3 4 KiB POST /echo
        let p3_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let p3_addr = p3_listener.local_addr().unwrap();
        let p3_stop = Arc::new(AtomicBool::new(false));
        let p3_cfg = HttpServerConfig {
            workers,
            max_requests_per_connection: 10_000,
            shutdown: Some(Arc::clone(&p3_stop)),
            ..Default::default()
        };
        let p3_srv = thread::spawn({
            let engine = engine.clone();
            let comp = p3_comp.clone();
            move || {
                serve_wasi_p3_http_fallible(&engine, &comp, p3_listener, p3_cfg, || {
                    Ok(WasiHostCtxBuilder::new().build())
                })
            }
        });
        let p3_get_rps = run_h1_keepalive_bench(p3_addr, p3_get_req, 8, 400, 3);
        let p3_echo_rps = run_h1_keepalive_bench(p3_addr, &p3_echo_req, 8, 100, 3);
        p3_stop.store(true, Ordering::Release);
        p3_srv.join().unwrap().unwrap();

        eprintln!(
            "[bench] workers={workers}: P2 GET={p2_rps:.1} req/s | P3 GET={p3_get_rps:.1} req/s ({:.1}% of P2) | P3 POST-4KiB={p3_echo_rps:.1} req/s",
            (p3_get_rps / p2_rps) * 100.0
        );
    }
}
