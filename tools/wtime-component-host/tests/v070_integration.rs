#![forbid(unsafe_code)]
//! End-to-end integration tests for **wtime v0.7.0 Step 6a**:
//!
//! 1. Real WASI Preview 2 (`wasi:http/incoming-handler@0.2.0`) served over:
//!    - Plaintext `h2c` prior-knowledge (concurrent multiplexed streams, live streaming chunks +
//!      trailers, request streaming body + trailers, `HEAD` suppression, HTTP/1.1 coexistence,
//!      `enable_http2: false`, `HttpRequestMetrics.protocol == "HTTP/2"`, graceful shutdown).
//!    - Inbound TLS 1.3 ALPN `h2` (`#[cfg(feature = "tls")]`), verifying multiplexed `h2` streams
//!      AND an HTTP/1.1 client negotiating ALPN `http/1.1` on the exact same server.
//! 2. Real WASI Preview 3 (`wasi:http/handler@0.3.0`) served over `h2c` AND inbound TLS 1.3 ALPN
//!    `h2` (`#[cfg(feature = "tls")]`) with live streaming response + request/response trailers +
//!    `HttpRequestMetrics.protocol == "HTTP/2"` + HTTP/1.1 coexistence.
//! 3. Outbound WASI Preview 2 (`outgoing-handler@0.2.0`) & WASI Preview 3
//!    (`wasi:http/client@0.3.0`) HTTPS clients negotiating ALPN `h2` against a real `H2ServerConn`
//!    TLS 1.3 server (`#[cfg(feature = "tls")]`), verifying pooled HTTP/2 connection reuse across
//!    multiple requests and custom-CA isolation across linkers.
//! 4. `wtime-run` CLI subprocess E2E (`compile`, `--allow-precompiled`, `--pooling`, `--no-http2`):
//!    - Core WASI Preview 1 module + Component WASI Preview 2 CLI `.cwasm` compilation, refusal
//!      without `--allow-precompiled`, and execution with `--allow-precompiled` (plus `--fuel`).
//!    - WASI HTTP component `.cwasm` compilation + `wtime-run serve --allow-precompiled --pooling`
//!      serving live HTTP/1.1 and `h2c` requests and shutting down cleanly.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{Config, Engine};
use wtime_component_host::{
    AsyncComponentRuntime, COMPONENT_HEADER, CORE_WASM_HEADER, H2ClientConn, H2Config, H2Header,
    H2RequestHead, H2Transport, HttpRequestMetrics, HttpServerConfig, NativeComponent,
    PrecompiledKind, WASI_CLI_EXIT, WASI_CLI_RUN, WASI_CLI_STDOUT, WASI_CLOCKS_MONOTONIC,
    WASI_HTTP_INCOMING_HANDLER, WASI_HTTP_TYPES, WASI_IO_POLL, WASI_IO_STREAMS,
    WASI_P3_CLOCKS_MONOTONIC, WASI_P3_HTTP_HANDLER, WASI_P3_HTTP_TYPES, WasiHostCtxBuilder,
    detect_precompiled_kind, serve_wasi_http_fallible, serve_wasi_p3_http_fallible,
};

type BoxFut<T> = Pin<Box<dyn std::future::Future<Output = T>>>;

// =============================================================================
// Minimal Zero-Dep Core Wasm & Component Model Binary Encoders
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
                    CoreImport::Memory(min) => {
                        s.extend_from_slice(&[0x02, 0x00]);
                        push_u32(&mut s, *min);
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

    #[cfg(feature = "tls")]
    fn canon_resource_drop(&mut self, res_ty: u32) -> u32 {
        let mut c = vec![0x03];
        push_u32(&mut c, res_ty);
        self.add_canon_core_func(c)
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
        self.comp_instances += 1;
    }

    #[cfg(feature = "tls")]
    fn export_func(&mut self, name: &str, func_idx: u32) {
        let mut p = Vec::new();
        push_u32(&mut p, 1);
        p.push(0x00);
        push_str(&mut p, name);
        p.push(0x01);
        push_u32(&mut p, func_idx);
        p.push(0x00);
        push_section(&mut self.bytes, 11, &p);
    }
}

// =============================================================================
// Component Builders: P2 HTTP Server, P3 HTTP Server, P1/P2 CLI
// =============================================================================

/// WASI Preview 2 `incoming-handler@0.2.0` component:
/// - `/sse*`: sets `content-type: text/event-stream`, calls `response-outparam.set` immediately,
///   flushes `data: tick-1\n\n`, sleeps `delay_ms`, flushes `data: tick-2\n\n`, and finishes with
///   response trailer `x-stream-done: yes`.
/// - All other paths: drains incoming request body + checks request trailers and responds `200 OK`
///   with `"<http|https>|<path>|<body>|tr=<0|1>"`.
fn build_p2_streaming_and_echo_component(delay_ms: u64) -> Vec<u8> {
    let mut m = CoreMod::new();
    m.imp_mem("env", "memory", 4);

    m.data(100, b"content-type");
    m.data(120, b"text/event-stream");
    m.data(144, b"data: tick-1\n\n");
    m.data(164, b"data: tick-2\n\n");
    m.data(184, b"x-stream-done");
    m.data(200, b"yes");
    m.data(208, b"http|");
    m.data(216, b"https|");
    m.data(228, b"|tr=");

    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let ty_i32_void = m.ty(&[CORE_I32], &[]);
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let ty_i64_i32 = m.ty(&[CORE_I64], &[CORE_I32]);
    let ty_i32_i32_void = m.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_i32_i32_i32 = m.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_i32_i64_i32_void = m.ty(&[CORE_I32, CORE_I64, CORE_I32], &[]);
    let ty_bwrite = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_fields_app = m.ty(
        &[CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32],
        &[],
    );
    let ty_out_fin = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_out_set = m.ty(
        &[
            CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I64, CORE_I32, CORE_I32, CORE_I32,
            CORE_I32,
        ],
        &[],
    );

    let imp_req_path = m.imp_fn("http", "req-path", ty_i32_i32_void);
    let imp_req_scheme = m.imp_fn("http", "req-scheme", ty_i32_i32_void);
    let imp_req_consume = m.imp_fn("http", "req-consume", ty_i32_i32_void);
    let imp_in_stream = m.imp_fn("http", "in-stream", ty_i32_i32_void);
    let imp_in_finish = m.imp_fn("http", "in-finish", ty_i32_i32);
    let imp_tr_get = m.imp_fn("http", "tr-get", ty_i32_i32_void);
    let imp_fields_new = m.imp_fn("http", "fields-new", ty_void_i32);
    let imp_fields_append = m.imp_fn("http", "fields-append", ty_fields_app);
    let imp_resp_new = m.imp_fn("http", "resp-new", ty_i32_i32);
    let imp_resp_status = m.imp_fn("http", "resp-set-status", ty_i32_i32_i32);
    let imp_resp_body = m.imp_fn("http", "resp-body", ty_i32_i32_void);
    let imp_out_write = m.imp_fn("http", "out-body-write", ty_i32_i32_void);
    let imp_out_finish = m.imp_fn("http", "out-body-finish", ty_out_fin);
    let imp_out_set = m.imp_fn("http", "outparam-set", ty_out_set);
    let imp_bread = m.imp_fn("streams", "blocking-read", ty_i32_i64_i32_void);
    let imp_bwrite = m.imp_fn("streams", "blocking-write", ty_bwrite);
    let imp_sub_dur = m.imp_fn("clock", "subscribe-duration", ty_i64_i32);
    let imp_poll_block = m.imp_fn("poll", "block", ty_i32_void);

    // Helper: memcpy(dst: i32, src: i32, len: i32)
    let ty_copy = m.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let mut cb_copy = Vec::new();
    i32_const(&mut cb_copy, 0);
    local_set(&mut cb_copy, 3);
    cb_copy.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    local_get(&mut cb_copy, 3);
    local_get(&mut cb_copy, 2);
    cb_copy.extend_from_slice(&[0x4f, 0x0d, 0x01]);
    local_get(&mut cb_copy, 0);
    local_get(&mut cb_copy, 3);
    cb_copy.push(0x6a);
    local_get(&mut cb_copy, 1);
    local_get(&mut cb_copy, 3);
    cb_copy.push(0x6a);
    i32_load8_u(&mut cb_copy, 0);
    i32_store8(&mut cb_copy, 0);
    local_get(&mut cb_copy, 3);
    i32_const(&mut cb_copy, 1);
    cb_copy.push(0x6a);
    local_set(&mut cb_copy, 3);
    cb_copy.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b, 0x0b]);
    let f_copy = m.func(ty_copy, &[(1, CORE_I32)], cb_copy);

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

    // Check if path starts with "/sse"
    local_get(&mut b, 3);
    i32_const(&mut b, 4);
    b.push(0x4f);
    b.extend_from_slice(&[0x04, 0x40]);
    local_get(&mut b, 2);
    i32_load8_u(&mut b, 1);
    i32_const(&mut b, i32::from(b's'));
    b.push(0x46);
    local_get(&mut b, 2);
    i32_load8_u(&mut b, 2);
    i32_const(&mut b, i32::from(b's'));
    b.push(0x46);
    b.push(0x71);
    local_get(&mut b, 2);
    i32_load8_u(&mut b, 3);
    i32_const(&mut b, i32::from(b'e'));
    b.push(0x46);
    b.push(0x71);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        call(&mut b, imp_fields_new);
        local_set(&mut b, 8);
        local_get(&mut b, 8);
        i32_const(&mut b, 100);
        i32_const(&mut b, 12);
        i32_const(&mut b, 120);
        i32_const(&mut b, 17);
        i32_const(&mut b, 1300);
        call(&mut b, imp_fields_append);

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

        // Commit headers immediately before writing body chunks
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

        // Chunk 1
        local_get(&mut b, 11);
        i32_const(&mut b, 144);
        i32_const(&mut b, 14);
        i32_const(&mut b, 1360);
        call(&mut b, imp_bwrite);

        // Cooperative delay
        i64_const(&mut b, (delay_ms * 1_000_000) as i64);
        call(&mut b, imp_sub_dur);
        local_set(&mut b, 13);
        local_get(&mut b, 13);
        call(&mut b, imp_poll_block);

        // Chunk 2
        local_get(&mut b, 11);
        i32_const(&mut b, 164);
        i32_const(&mut b, 14);
        i32_const(&mut b, 1360);
        call(&mut b, imp_bwrite);

        // Trailer x-stream-done: yes
        call(&mut b, imp_fields_new);
        local_set(&mut b, 12);
        local_get(&mut b, 12);
        i32_const(&mut b, 184);
        i32_const(&mut b, 13);
        i32_const(&mut b, 200);
        i32_const(&mut b, 3);
        i32_const(&mut b, 1400);
        call(&mut b, imp_fields_append);

        local_get(&mut b, 10);
        i32_const(&mut b, 1);
        local_get(&mut b, 12);
        i32_const(&mut b, 1384);
        call(&mut b, imp_out_finish);
        b.push(0x0f);
    }
    b.push(0x0b);
    b.push(0x0b);

    // Echo branch: "<http|https>|<path>|<body>|tr=<0|1>"
    i32_const(&mut b, 4096);
    local_set(&mut b, 6);

    local_get(&mut b, 0);
    i32_const(&mut b, 1040);
    call(&mut b, imp_req_scheme);
    i32_const(&mut b, 1040);
    i32_load8_u(&mut b, 4);
    i32_const(&mut b, 1);
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    local_get(&mut b, 6);
    i32_const(&mut b, 216);
    i32_const(&mut b, 6);
    call(&mut b, f_copy);
    local_get(&mut b, 6);
    i32_const(&mut b, 6);
    b.push(0x6a);
    local_set(&mut b, 6);
    b.push(0x05);
    local_get(&mut b, 6);
    i32_const(&mut b, 208);
    i32_const(&mut b, 5);
    call(&mut b, f_copy);
    local_get(&mut b, 6);
    i32_const(&mut b, 5);
    b.push(0x6a);
    local_set(&mut b, 6);
    b.push(0x0b);

    local_get(&mut b, 6);
    local_get(&mut b, 2);
    local_get(&mut b, 3);
    call(&mut b, f_copy);
    local_get(&mut b, 6);
    local_get(&mut b, 3);
    b.push(0x6a);
    local_set(&mut b, 6);

    local_get(&mut b, 6);
    i32_const(&mut b, 124);
    i32_store8(&mut b, 0);
    local_get(&mut b, 6);
    i32_const(&mut b, 1);
    b.push(0x6a);
    local_set(&mut b, 6);

    local_get(&mut b, 0);
    i32_const(&mut b, 1100);
    call(&mut b, imp_req_consume);
    i32_const(&mut b, 1100);
    i32_load(&mut b, 4);
    local_set(&mut b, 4);

    local_get(&mut b, 4);
    i32_const(&mut b, 1120);
    call(&mut b, imp_in_stream);
    i32_const(&mut b, 1120);
    i32_load(&mut b, 4);
    local_set(&mut b, 5);

    b.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    local_get(&mut b, 5);
    i64_const(&mut b, 4096);
    i32_const(&mut b, 1140);
    call(&mut b, imp_bread);
    i32_const(&mut b, 1140);
    i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x0d, 0x01]);
    local_get(&mut b, 6);
    i32_const(&mut b, 1140);
    i32_load(&mut b, 4);
    i32_const(&mut b, 1140);
    i32_load(&mut b, 8);
    call(&mut b, f_copy);
    local_get(&mut b, 6);
    i32_const(&mut b, 1140);
    i32_load(&mut b, 8);
    b.push(0x6a);
    local_set(&mut b, 6);
    b.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b]);

    local_get(&mut b, 4);
    call(&mut b, imp_in_finish);
    i32_const(&mut b, 1200);
    call(&mut b, imp_tr_get);
    i32_const(&mut b, 1200);
    i32_load8_u(&mut b, 24);
    local_set(&mut b, 7);

    local_get(&mut b, 6);
    i32_const(&mut b, 228);
    i32_const(&mut b, 4);
    call(&mut b, f_copy);
    local_get(&mut b, 6);
    i32_const(&mut b, 4);
    b.push(0x6a);
    local_set(&mut b, 6);

    local_get(&mut b, 6);
    i32_const(&mut b, 48);
    local_get(&mut b, 7);
    b.push(0x6a);
    i32_store8(&mut b, 0);
    local_get(&mut b, 6);
    i32_const(&mut b, 1);
    b.push(0x6a);
    local_set(&mut b, 6);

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
    i32_const(&mut b, 4096);
    local_get(&mut b, 6);
    i32_const(&mut b, 4096);
    b.push(0x6b);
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

    let f_handle = m.func(ty_i32_i32_void, &[(12, CORE_I32)], b);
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
    mem_mod.mem(4);
    mem_mod.exp_mem("memory");
    mem_mod.add_bump_realloc("cabi_realloc", 16_384);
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
    let c_rscheme = cb.lower_iface(i_http, "[method]incoming-request.scheme", &opts);
    let c_rcons = cb.lower_iface(i_http, "[method]incoming-request.consume", &opts);
    let c_istr = cb.lower_iface(i_http, "[method]incoming-body.stream", &opts);
    let c_ifin = cb.lower_iface(i_http, "[static]incoming-body.finish", &[]);
    let c_tget = cb.lower_iface(i_http, "[method]future-trailers.get", &opts);
    let c_fnew = cb.lower_iface(i_http, "[constructor]fields", &[]);
    let c_fapp = cb.lower_iface(i_http, "[method]fields.append", &opts);
    let c_rnew = cb.lower_iface(i_http, "[constructor]outgoing-response", &[]);
    let c_rst = cb.lower_iface(i_http, "[method]outgoing-response.set-status-code", &[]);
    let c_rbod = cb.lower_iface(i_http, "[method]outgoing-response.body", &opts);
    let c_owr = cb.lower_iface(i_http, "[method]outgoing-body.write", &opts);
    let c_ofin = cb.lower_iface(i_http, "[static]outgoing-body.finish", &opts);
    let c_oset = cb.lower_iface(i_http, "[static]response-outparam.set", &opts);
    let c_bread = cb.lower_iface(i_streams, "[method]input-stream.blocking-read", &opts);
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
        ("req-scheme", 0x00, c_rscheme),
        ("req-consume", 0x00, c_rcons),
        ("in-stream", 0x00, c_istr),
        ("in-finish", 0x00, c_ifin),
        ("tr-get", 0x00, c_tget),
        ("fields-new", 0x00, c_fnew),
        ("fields-append", 0x00, c_fapp),
        ("resp-new", 0x00, c_rnew),
        ("resp-set-status", 0x00, c_rst),
        ("resp-body", 0x00, c_rbod),
        ("out-body-write", 0x00, c_owr),
        ("out-body-finish", 0x00, c_ofin),
        ("outparam-set", 0x00, c_oset),
    ]);
    let bag_streams = cb.core_instance_from_exports(&[
        ("blocking-read", 0x00, c_bread),
        ("blocking-write", 0x00, c_bwrite),
    ]);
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

/// WASI Preview 3 `wasi:http/handler@0.3.0` component:
/// - `/stream`: returns `200` with `x-mode: live`, live-streams `"chunk-1\n"` + delay +
///   `"chunk-2\n"`, resolves trailer `x-p3-trailer: done`, and awaits `done_r`.
/// - `/echo`: consumes incoming `stream<u8>` + request trailer `x-req-tr`, responds `201` with
///   `x-handler: wasi-p3`, `x-req-trailer: yes|no`, echoes body, emits trailer `x-resp-tr: ok`.
/// - other paths (`/hello`): immediate `200 OK` `"hello-p3"` with `x-handler: wasi-p3`.
fn build_p3_http_handler_component(delay_ms: u64) -> Vec<u8> {
    let mut m = CoreMod::new();
    m.imp_mem("env", "memory", 4);

    m.data(100, b"x-mode");
    m.data(112, b"live");
    m.data(120, b"chunk-1\n");
    m.data(132, b"chunk-2\n");
    m.data(144, b"x-p3-trailer");
    m.data(160, b"done");
    m.data(168, b"x-handler");
    m.data(180, b"wasi-p3");
    m.data(192, b"x-req-tr");
    m.data(204, b"x-req-trailer");
    m.data(220, b"yes");
    m.data(228, b"no");
    m.data(232, b"x-resp-tr");
    m.data(244, b"ok");
    m.data(248, b"hello-p3");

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
    b_wait.push(0x1a);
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

    let emit_task_ret_ok = |b: &mut Vec<u8>, resp_local: u32| {
        i32_const(b, 0);
        local_get(b, resp_local);
        i32_const(b, 0);
        i64_const(b, 0);
        i32_const(b, 0);
        i32_const(b, 0);
        i32_const(b, 0);
        i32_const(b, 0);
        call(b, f_task_ret);
    };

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

    i32_const(&mut b, 0);
    local_set(&mut b, 3);
    local_get(&mut b, 2);
    i32_const(&mut b, 2);
    b.push(0x4f);
    b.extend_from_slice(&[0x04, 0x40]);
    local_get(&mut b, 1);
    i32_load8_u(&mut b, 1);
    local_set(&mut b, 3);
    b.push(0x0b);

    // Branch 1: `/stream`
    local_get(&mut b, 3);
    i32_const(&mut b, i32::from(b's'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        call(&mut b, f_fields_new);
        local_set(&mut b, 5);
        local_get(&mut b, 5);
        i32_const(&mut b, 100);
        i32_const(&mut b, 6);
        i32_const(&mut b, 112);
        i32_const(&mut b, 4);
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

        call(&mut b, f_ftr_new);
        local_tee(&mut b, 4);
        b.push(0xa7);
        local_set(&mut b, 8);
        local_get(&mut b, 4);
        i64_const(&mut b, 32);
        b.push(0x88);
        b.push(0xa7);
        local_set(&mut b, 9);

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

        emit_task_ret_ok(&mut b, 10);

        local_get(&mut b, 7);
        i32_const(&mut b, 120);
        i32_const(&mut b, 8);
        call(&mut b, f_s_write);
        b.push(0x1a);

        i64_const(&mut b, (delay_ms * 1_000_000) as i64);
        call(&mut b, f_wait_for);
        b.push(0x1a);

        local_get(&mut b, 7);
        i32_const(&mut b, 132);
        i32_const(&mut b, 8);
        call(&mut b, f_s_write);
        b.push(0x1a);

        local_get(&mut b, 7);
        call(&mut b, f_s_drop_w);

        call(&mut b, f_fields_new);
        local_set(&mut b, 12);
        local_get(&mut b, 12);
        i32_const(&mut b, 144);
        i32_const(&mut b, 12);
        i32_const(&mut b, 160);
        i32_const(&mut b, 4);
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
        i32_const(&mut b, 1360);
        call(&mut b, f_fdone_read);
        i32_const(&mut b, -1);
        b.push(0x46);
        b.extend_from_slice(&[0x04, 0x40]);
        local_get(&mut b, 11);
        call(&mut b, f_wait_one);
        b.push(0x1a);
        b.push(0x0b);
        local_get(&mut b, 11);
        call(&mut b, f_fdone_drop_r);
        i32_const(&mut b, 1360);
        i32_load8_u(&mut b, 0);
        b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]);

        b.push(0x0f);
    }
    b.push(0x0b);

    // Branch 2: `/echo`
    local_get(&mut b, 3);
    i32_const(&mut b, i32::from(b'e'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        call(&mut b, f_fdone_new);
        local_tee(&mut b, 4);
        b.push(0xa7);
        local_set(&mut b, 18);
        local_get(&mut b, 4);
        i64_const(&mut b, 32);
        b.push(0x88);
        b.push(0xa7);
        local_set(&mut b, 19);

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

        i32_const(&mut b, 0);
        local_set(&mut b, 15);
        b.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
        {
            local_get(&mut b, 13);
            i32_const(&mut b, 4096);
            local_get(&mut b, 15);
            b.push(0x6a);
            i32_const(&mut b, 4096);
            call(&mut b, f_s_read);
            local_tee(&mut b, 16);
            i32_const(&mut b, -1);
            b.push(0x46);
            b.extend_from_slice(&[0x04, 0x40]);
            {
                local_get(&mut b, 13);
                call(&mut b, f_wait_one);
                local_set(&mut b, 16);
            }
            b.push(0x0b);
            local_get(&mut b, 16);
            i32_const(&mut b, 4);
            b.push(0x76);
            local_get(&mut b, 15);
            b.push(0x6a);
            local_set(&mut b, 15);
            local_get(&mut b, 16);
            i32_const(&mut b, 0xf);
            b.push(0x71);
            b.extend_from_slice(&[0x0d, 0x01]);
            b.extend_from_slice(&[0x0c, 0x00]);
        }
        b.extend_from_slice(&[0x0b, 0x0b]);
        local_get(&mut b, 13);
        call(&mut b, f_s_drop_r);

        i32_const(&mut b, 0);
        local_set(&mut b, 17);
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
        i32_const(&mut b, 1440);
        i32_load8_u(&mut b, 0);
        b.push(0x45);
        i32_const(&mut b, 1440);
        i32_load8_u(&mut b, 8);
        i32_const(&mut b, 1);
        b.push(0x46);
        b.push(0x71);
        b.extend_from_slice(&[0x04, 0x40]);
        {
            i32_const(&mut b, 1440);
            i32_load(&mut b, 12);
            i32_const(&mut b, 192);
            i32_const(&mut b, 8);
            call(&mut b, f_fields_has);
            local_set(&mut b, 17);
        }
        b.push(0x0b);

        i32_const(&mut b, 1520);
        i32_const(&mut b, 0);
        i32_store8(&mut b, 0);
        local_get(&mut b, 19);
        i32_const(&mut b, 1520);
        call(&mut b, f_fdone_write);
        b.push(0x1a);
        local_get(&mut b, 19);
        call(&mut b, f_fdone_drop_w);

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
            i32_const(&mut b, 220);
            i32_const(&mut b, 3);
            i32_const(&mut b, 1100);
            call(&mut b, f_fields_append);
        }
        b.push(0x05);
        {
            local_get(&mut b, 5);
            i32_const(&mut b, 204);
            i32_const(&mut b, 13);
            i32_const(&mut b, 228);
            i32_const(&mut b, 2);
            i32_const(&mut b, 1100);
            call(&mut b, f_fields_append);
        }
        b.push(0x0b);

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
        i32_const(&mut b, 232);
        i32_const(&mut b, 9);
        i32_const(&mut b, 244);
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

    // Default branch (`/hello`)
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

    local_get(&mut b, 7);
    i32_const(&mut b, 248);
    i32_const(&mut b, 8);
    call(&mut b, f_s_write);
    b.push(0x1a);
    local_get(&mut b, 7);
    call(&mut b, f_s_drop_w);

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

    let mut cb = CompBuilder::new();
    let ty_stream_u8 = cb.add_type(enc_stream(Some(Vt::Prim(COMP_U8))));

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
    cb.export_interface(WASI_P3_HTTP_HANDLER, handler_inst);
    cb.finish()
}

/// Core WASI Preview 1 module writing `msg` to stdout (fd 1) and calling `proc_exit(exit_code)`.
fn build_wasi_p1_hello_wasm(msg: &str, exit_code: i32) -> Vec<u8> {
    let mut m = CoreMod::new();
    let ty_fd_write = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_proc_exit = m.ty(&[CORE_I32], &[]);
    let ty_start = m.ty(&[], &[]);
    let f_fd_write = m.imp_fn("wasi_snapshot_preview1", "fd_write", ty_fd_write);
    let f_proc_exit = m.imp_fn("wasi_snapshot_preview1", "proc_exit", ty_proc_exit);
    m.mem(1);
    m.exp_mem("memory");
    m.data(64, msg.as_bytes());

    let mut b = Vec::new();
    i32_const(&mut b, 0);
    i32_const(&mut b, 64);
    i32_store(&mut b, 0);
    i32_const(&mut b, 4);
    i32_const(&mut b, msg.len() as i32);
    i32_store(&mut b, 0);
    i32_const(&mut b, 1);
    i32_const(&mut b, 0);
    i32_const(&mut b, 1);
    i32_const(&mut b, 16);
    call(&mut b, f_fd_write);
    b.push(0x1a);
    i32_const(&mut b, exit_code);
    call(&mut b, f_proc_exit);
    b.push(0x0b);

    let f_start = m.func(ty_start, &[], b);
    m.exp_fn("_start", f_start);
    m.finish()
}

/// Minimal WASI Preview 2 CLI command component writing `msg` to stdout and returning `Ok(())`.
fn build_wasi_p2_hello_component(msg: &str) -> Vec<u8> {
    let mut mem_mod = CoreMod::new();
    mem_mod.mem(2);
    mem_mod.exp_mem("memory");
    mem_mod.add_bump_realloc("cabi_realloc", 4096);
    mem_mod.data(64, msg.as_bytes());

    let mut m = CoreMod::new();
    m.imp_mem("env", "memory", 1);
    let ty_v_i32 = m.ty(&[], &[CORE_I32]);
    let ty_bwrite = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_exit = m.ty(&[CORE_I32], &[]);
    let f_stdout = m.imp_fn("cli", "get-stdout", ty_v_i32);
    let f_bwrite = m.imp_fn("streams", "blocking-write", ty_bwrite);
    let _f_exit = m.imp_fn("cli", "exit", ty_exit);

    let mut b = Vec::new();
    call(&mut b, f_stdout);
    i32_const(&mut b, 64);
    i32_const(&mut b, msg.len() as i32);
    i32_const(&mut b, 512);
    call(&mut b, f_bwrite);
    i32_const(&mut b, 0); // Ok(())
    b.push(0x0b);
    let f_run = m.func(ty_v_i32, &[], b);
    m.exp_fn("run", f_run);

    let mut cb = CompBuilder::new();
    let empty = cb.empty_instance_type();
    let i_stdout = cb.import_interface(WASI_CLI_STDOUT, empty);
    let i_streams = cb.import_interface(WASI_IO_STREAMS, empty);
    let i_exit = cb.import_interface(WASI_CLI_EXIT, empty);

    let cm_mem = cb.core_module(&mem_mod.finish());
    let ci_mem = cb.instantiate_core(cm_mem, &[]);
    let mem = cb.alias_core_memory(ci_mem, "memory");
    let realloc = cb.alias_core_func(ci_mem, "cabi_realloc");
    let opts = [
        CanonOpt::Utf8,
        CanonOpt::Memory(mem),
        CanonOpt::Realloc(realloc),
    ];

    let c_stdout = cb.lower_iface(i_stdout, "get-stdout", &[]);
    let c_bwrite = cb.lower_iface(
        i_streams,
        "[method]output-stream.blocking-write-and-flush",
        &opts,
    );
    let c_exit = cb.lower_iface(i_exit, "exit", &[]);

    let bag_env = cb.core_instance_from_exports(&[("memory", 0x02, mem)]);
    let bag_cli =
        cb.core_instance_from_exports(&[("get-stdout", 0x00, c_stdout), ("exit", 0x00, c_exit)]);
    let bag_streams = cb.core_instance_from_exports(&[("blocking-write", 0x00, c_bwrite)]);
    let cm_main = cb.core_module(&m.finish());
    let ci_main = cb.instantiate_core(
        cm_main,
        &[("env", bag_env), ("cli", bag_cli), ("streams", bag_streams)],
    );
    let cf_run = cb.alias_core_func(ci_main, "run");
    let t_res = cb.add_type(enc_result(None, None));
    let t_run = cb.add_type(enc_func_ty(false, &[], Some(Vt::Idx(t_res))));
    let lf_run = cb.canon_lift(cf_run, &[], t_run);
    let run_inst = cb.instance_from_exports(&[("run", 0x01, lf_run)]);
    cb.export_interface(WASI_CLI_RUN, run_inst);
    cb.finish()
}

// =============================================================================
// Generic Helpers (TempDir, HTTP/1.1 raw request, H2 header lookups)
// =============================================================================

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "wtime-v070-int-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn send_raw_http1(addr: SocketAddr, req: &[u8]) -> String {
    let mut tcp = TcpStream::connect(addr).expect("connect http/1.1");
    tcp.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    tcp.set_write_timeout(Some(Duration::from_secs(5)))
        .expect("write timeout");
    tcp.write_all(req).expect("write http/1.1 request");
    tcp.flush().expect("flush");
    let mut out = Vec::new();
    let _ = tcp.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

fn find_header<'a>(headers: &'a [H2Header], name: &str) -> Option<&'a [u8]> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.as_slice())
}

// =============================================================================
// 1. WASI Preview 2 HTTP Server over Plaintext `h2c`
// =============================================================================

#[test]
fn p2_http_server_h2c_multiplexed_streaming_trailers_and_metrics() {
    let engine = Engine::new(&Config::new()).expect("engine");
    let component =
        NativeComponent::from_binary(&engine, &build_p2_streaming_and_echo_component(30))
            .expect("compile P2 HTTP component");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let shutdown = Arc::new(AtomicBool::new(false));
    let metrics: Arc<Mutex<Vec<HttpRequestMetrics>>> = Arc::new(Mutex::new(Vec::new()));

    let srv_engine = engine.clone();
    let srv_comp = component.clone();
    let srv_shutdown = Arc::clone(&shutdown);
    let srv_metrics = Arc::clone(&metrics);
    let srv = thread::spawn(move || {
        let cfg = HttpServerConfig {
            workers: 2,
            enable_http2: true,
            shutdown: Some(srv_shutdown),
            shutdown_timeout: Duration::from_secs(5),
            on_request: Some(Arc::new(move |m: &HttpRequestMetrics| {
                srv_metrics.lock().unwrap().push(m.clone());
            })),
            ..HttpServerConfig::default()
        };
        serve_wasi_http_fallible(&srv_engine, &srv_comp, listener, cfg, || {
            Ok(WasiHostCtxBuilder::new().build())
        })
        .expect("serve_wasi_http_fallible");
    });

    // Connect a single plaintext `h2c` client and multiplex 4 concurrent streams!
    let tcp = TcpStream::connect(addr).expect("connect h2c");
    let transport = H2Transport::plain(tcp).expect("plain H2Transport");
    let client = H2ClientConn::from_transport(transport, H2Config::default());
    let rt = AsyncComponentRuntime::new();

    let authority = format!("127.0.0.1:{}", addr.port());
    let c1 = client.clone();
    let a1 = authority.clone();
    let f_sse: BoxFut<()> = Box::pin(async move {
        let req = H2RequestHead::get("http", a1, "/sse");
        let (head, mut body) = c1.send_request(req, Vec::new()).await.expect("sse req");
        assert_eq!(head.status, 200);
        assert_eq!(
            find_header(&head.headers, "content-type"),
            Some(b"text/event-stream".as_slice())
        );
        let (data, trailers) = body.collect_all().await.expect("sse body");
        assert_eq!(data, b"data: tick-1\n\ndata: tick-2\n\n");
        let tr = trailers.expect("expected SSE trailers");
        assert_eq!(find_header(&tr, "x-stream-done"), Some(b"yes".as_slice()));
    });

    let c2 = client.clone();
    let a2 = authority.clone();
    let f_post_a: BoxFut<()> = Box::pin(async move {
        let req = H2RequestHead::post("http", a2, "/echo-a");
        let (mut sender, resp_fut) = c2.start_request(req).expect("start echo-a");
        sender
            .send_data(b"hello-a-1".to_vec())
            .await
            .expect("chunk 1");
        sender
            .send_data(b"hello-a-2".to_vec())
            .await
            .expect("chunk 2");
        sender
            .send_trailers(vec![H2Header::new("x-client-tr", b"ok".to_vec())])
            .await
            .expect("finish with trailer");
        let (head, mut body) = resp_fut.await.expect("echo-a resp");
        assert_eq!(head.status, 200);
        let (data, _) = body.collect_all().await.expect("echo-a body");
        assert_eq!(data, b"http|/echo-a|hello-a-1hello-a-2|tr=1");
    });

    let c3 = client.clone();
    let a3 = authority.clone();
    let f_post_b: BoxFut<()> = Box::pin(async move {
        let req = H2RequestHead::post("http", a3, "/echo-b");
        let (mut sender, resp_fut) = c3.start_request(req).expect("start echo-b");
        sender.send_data(b"hello-b".to_vec()).await.expect("chunk");
        sender
            .send_trailers(vec![H2Header::new("x-client-tr", b"yes".to_vec())])
            .await
            .expect("finish");
        let (head, mut body) = resp_fut.await.expect("echo-b resp");
        assert_eq!(head.status, 200);
        let (data, _) = body.collect_all().await.expect("echo-b body");
        assert_eq!(data, b"http|/echo-b|hello-b|tr=1");
    });

    let c4 = client.clone();
    let a4 = authority.clone();
    let f_head: BoxFut<()> = Box::pin(async move {
        let req = H2RequestHead {
            method: "HEAD".to_owned(),
            scheme: "http".to_owned(),
            authority: a4,
            path: "/head-check".to_owned(),
            headers: Vec::new(),
            end_stream: true,
        };
        let (head, mut body) = c4.send_request(req, Vec::new()).await.expect("HEAD req");
        assert_eq!(head.status, 200);
        let (data, _) = body.collect_all().await.expect("HEAD body");
        assert!(data.is_empty(), "HEAD response body must be suppressed");
    });

    let _ = rt.run_concurrent(vec![f_sse, f_post_a, f_post_b, f_head]);

    // Verify HTTP/1.1 still works seamlessly on the exact same server!
    let h1_resp = send_raw_http1(
        addr,
        b"GET /h1-check HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert!(
        h1_resp.starts_with("HTTP/1.1 200 OK") && h1_resp.ends_with("http|/h1-check||tr=0"),
        "unexpected HTTP/1.1 response: {h1_resp:?}"
    );

    drop(client);
    shutdown.store(true, Ordering::Release);
    srv.join().expect("join server");

    let recorded = metrics.lock().unwrap();
    let h2_count = recorded.iter().filter(|m| m.protocol == "HTTP/2").count();
    let h1_count = recorded.iter().filter(|m| m.protocol == "HTTP/1.1").count();
    assert_eq!(
        h2_count, 4,
        "expected 4 HTTP/2 metric entries, got {recorded:?}"
    );
    assert_eq!(
        h1_count, 1,
        "expected 1 HTTP/1.1 metric entry, got {recorded:?}"
    );

    // Also confirm `enable_http2: false` disables `h2c` while preserving HTTP/1.1.
    let listener2 = TcpListener::bind("127.0.0.1:0").expect("bind no-h2");
    let addr2 = listener2.local_addr().expect("local addr2");
    let shutdown2 = Arc::new(AtomicBool::new(false));
    let srv2_shutdown = Arc::clone(&shutdown2);
    let srv2 = thread::spawn(move || {
        let cfg = HttpServerConfig {
            workers: 1,
            enable_http2: false,
            shutdown: Some(srv2_shutdown),
            shutdown_timeout: Duration::from_secs(3),
            ..HttpServerConfig::default()
        };
        serve_wasi_http_fallible(&engine, &component, listener2, cfg, || {
            Ok(WasiHostCtxBuilder::new().build())
        })
        .expect("serve_wasi_http_fallible no-h2");
    });

    // Sending HTTP/2 prior-knowledge preface should NOT be handled as HTTP/2.
    let h2_rejected = send_raw_http1(addr2, wtime_component_host::HTTP2_PREFACE);
    assert!(
        h2_rejected.starts_with("HTTP/1.1 400") || h2_rejected.is_empty(),
        "expected HTTP/2 preface rejected when enable_http2=false, got {h2_rejected:?}"
    );

    let h1_ok = send_raw_http1(
        addr2,
        b"GET /only-h1 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert!(
        h1_ok.starts_with("HTTP/1.1 200 OK") && h1_ok.ends_with("http|/only-h1||tr=0"),
        "unexpected HTTP/1.1 response when enable_http2=false: {h1_ok:?}"
    );

    shutdown2.store(true, Ordering::Release);
    srv2.join().expect("join server 2");
}

// =============================================================================
// 2. WASI Preview 3 HTTP Server over Plaintext `h2c`
// =============================================================================

#[test]
fn p3_http_server_h2c_multiplexed_streaming_and_trailers() {
    let engine = Engine::new(&Config::new()).expect("engine");
    let component = NativeComponent::from_binary(&engine, &build_p3_http_handler_component(30))
        .expect("compile P3 HTTP component");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let shutdown = Arc::new(AtomicBool::new(false));
    let metrics: Arc<Mutex<Vec<HttpRequestMetrics>>> = Arc::new(Mutex::new(Vec::new()));

    let srv_shutdown = Arc::clone(&shutdown);
    let srv_metrics = Arc::clone(&metrics);
    let srv = thread::spawn(move || {
        let cfg = HttpServerConfig {
            workers: 2,
            enable_http2: true,
            shutdown: Some(srv_shutdown),
            shutdown_timeout: Duration::from_secs(5),
            on_request: Some(Arc::new(move |m: &HttpRequestMetrics| {
                srv_metrics.lock().unwrap().push(m.clone());
            })),
            ..HttpServerConfig::default()
        };
        serve_wasi_p3_http_fallible(&engine, &component, listener, cfg, || {
            Ok(WasiHostCtxBuilder::new().build())
        })
        .expect("serve_wasi_p3_http_fallible");
    });

    let tcp = TcpStream::connect(addr).expect("connect p3 h2c");
    let transport = H2Transport::plain(tcp).expect("plain H2Transport");
    let client = H2ClientConn::from_transport(transport, H2Config::default());
    let rt = AsyncComponentRuntime::new();
    let authority = format!("127.0.0.1:{}", addr.port());

    let c1 = client.clone();
    let a1 = authority.clone();
    let f_stream: BoxFut<()> = Box::pin(async move {
        let req = H2RequestHead::get("http", a1, "/stream");
        let (head, mut body) = c1.send_request(req, Vec::new()).await.expect("p3 stream");
        assert_eq!(head.status, 200);
        assert_eq!(
            find_header(&head.headers, "x-mode"),
            Some(b"live".as_slice())
        );
        let (data, trailers) = body.collect_all().await.expect("p3 stream body");
        assert_eq!(data, b"chunk-1\nchunk-2\n");
        let tr = trailers.expect("expected P3 stream trailers");
        assert_eq!(find_header(&tr, "x-p3-trailer"), Some(b"done".as_slice()));
    });

    let c2 = client.clone();
    let a2 = authority.clone();
    let f_echo: BoxFut<()> = Box::pin(async move {
        let req = H2RequestHead::post("http", a2, "/echo");
        let (mut sender, resp_fut) = c2.start_request(req).expect("start p3 echo");
        sender
            .send_data(b"p3-h2c-".to_vec())
            .await
            .expect("chunk 1");
        sender
            .send_data(b"payload".to_vec())
            .await
            .expect("chunk 2");
        sender
            .send_trailers(vec![H2Header::new("x-req-tr", b"present".to_vec())])
            .await
            .expect("finish echo req");
        let (head, mut body) = resp_fut.await.expect("p3 echo resp");
        assert_eq!(head.status, 201);
        assert_eq!(
            find_header(&head.headers, "x-handler"),
            Some(b"wasi-p3".as_slice())
        );
        assert_eq!(
            find_header(&head.headers, "x-req-trailer"),
            Some(b"yes".as_slice())
        );
        let (data, trailers) = body.collect_all().await.expect("p3 echo body");
        assert_eq!(data, b"p3-h2c-payload");
        let tr = trailers.expect("expected P3 echo response trailers");
        assert_eq!(find_header(&tr, "x-resp-tr"), Some(b"ok".as_slice()));
    });

    let c3 = client.clone();
    let a3 = authority.clone();
    let f_hello: BoxFut<()> = Box::pin(async move {
        let req = H2RequestHead::get("http", a3, "/hello");
        let (head, mut body) = c3.send_request(req, Vec::new()).await.expect("p3 hello");
        assert_eq!(head.status, 200);
        assert_eq!(
            find_header(&head.headers, "x-handler"),
            Some(b"wasi-p3".as_slice())
        );
        let (data, _) = body.collect_all().await.expect("p3 hello body");
        assert_eq!(data, b"hello-p3");
    });

    let _ = rt.run_concurrent(vec![f_stream, f_echo, f_hello]);

    // Verify HTTP/1.1 coexistence on the exact same P3 server!
    let h1 = send_raw_http1(
        addr,
        b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    );
    assert!(
        h1.starts_with("HTTP/1.1 200 OK") && h1.ends_with("hello-p3"),
        "unexpected P3 HTTP/1.1 response: {h1:?}"
    );

    drop(client);
    shutdown.store(true, Ordering::Release);
    srv.join().expect("join P3 server");

    let recorded = metrics.lock().unwrap();
    assert_eq!(
        recorded.iter().filter(|m| m.protocol == "HTTP/2").count(),
        3,
        "expected 3 P3 HTTP/2 metrics, got {recorded:?}"
    );
    assert_eq!(
        recorded.iter().filter(|m| m.protocol == "HTTP/1.1").count(),
        1,
        "expected 1 P3 HTTP/1.1 metric, got {recorded:?}"
    );
}

// =============================================================================
// 3 & 4 & 5. TLS 1.3 ALPN `h2` Inbound Servers (P2 + P3) & Outbound Clients (P2 + P3)
// =============================================================================

#[cfg(feature = "tls")]
mod tls_tests {
    use super::*;
    use rcgen::{CertificateParams, PublicKeyData, SignatureAlgorithm, SigningKey};
    use ring::rand::{SecureRandom, SystemRandom};
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
    use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, StreamOwned};
    use std::sync::atomic::AtomicUsize;
    use wtime_aot_host::Store;
    use wtime_component_host::wasi_http::TlsServerConfig;
    use wtime_component_host::{
        ComponentVal, H2ResponseHead, H2ServerConn, NativeComponentInstance, NativeComponentLinker,
        WASI_HTTP_OUTGOING_HANDLER, WASI_P3_HTTP_CLIENT, WasiHostCtx, WasiNetPolicy, WasiP2Config,
        add_wasi_p2_with_config_to_linker, add_wasi_p3_with_config_to_linker,
        alpn_protocols_with_h2,
    };

    struct EphemeralP256Key {
        key_pair: EcdsaKeyPair,
    }

    impl PublicKeyData for EphemeralP256Key {
        fn der_bytes(&self) -> &[u8] {
            self.key_pair.public_key().as_ref()
        }

        fn algorithm(&self) -> &'static SignatureAlgorithm {
            &rcgen::PKCS_ECDSA_P256_SHA256
        }
    }

    impl SigningKey for EphemeralP256Key {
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
            b64.push(if chunk.len() > 1 {
                TABLE[((triple >> 6) & 0x3f) as usize] as char
            } else {
                '='
            });
            b64.push(if chunk.len() > 2 {
                TABLE[(triple & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        let mut pem = format!("-----BEGIN {label}-----\n");
        for line in b64.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(line).unwrap());
            pem.push('\n');
        }
        pem.push_str(&format!("-----END {label}-----\n"));
        pem.into_bytes()
    }

    struct SelfSignedCert {
        cert_pem: Vec<u8>,
        key_pem: Vec<u8>,
        cert_der: CertificateDer<'static>,
        key_der: PrivateKeyDer<'static>,
    }

    fn generate_self_signed(sans: Vec<String>) -> SelfSignedCert {
        let rng = SystemRandom::new();
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).expect("pkcs8");
        let pkcs8_der = pkcs8.as_ref().to_vec();
        let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &pkcs8_der, &rng)
            .expect("key pair");
        let key = EphemeralP256Key { key_pair };
        let mut params = CertificateParams::new(sans).expect("cert params");
        let mut serial = [0u8; 8];
        rng.fill(&mut serial).expect("serial");
        serial[0] &= 0x7f;
        serial[7] |= 1;
        params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
        let cert = params.self_signed(&key).expect("self_signed");
        SelfSignedCert {
            cert_pem: cert.pem().into_bytes(),
            key_pem: encode_pem("PRIVATE KEY", &pkcs8_der),
            cert_der: cert.der().clone(),
            key_der: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8_der)),
        }
    }

    fn build_client_tls_config(
        cert_der: CertificateDer<'static>,
        alpn: Vec<Vec<u8>>,
    ) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots.add(cert_der).expect("add root cert");
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut cfg = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = alpn;
        Arc::new(cfg)
    }

    fn send_tls_http11(
        addr: SocketAddr,
        client_tls: Arc<ClientConfig>,
        req: &[u8],
    ) -> (Option<Vec<u8>>, String) {
        let tcp = TcpStream::connect(addr).expect("connect tls http/1.1");
        tcp.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        tcp.set_write_timeout(Some(Duration::from_secs(5)))
            .expect("write timeout");
        let conn =
            ClientConnection::new(client_tls, ServerName::try_from("localhost").unwrap()).unwrap();
        let mut tls = StreamOwned::new(conn, tcp);
        tls.write_all(req).expect("write tls http/1.1");
        tls.flush().expect("flush tls http/1.1");
        let alpn = tls.conn.alpn_protocol().map(|p| p.to_vec());
        let mut buf = Vec::new();
        let _ = tls.read_to_end(&mut buf);
        (alpn, String::from_utf8_lossy(&buf).into_owned())
    }

    #[test]
    fn p2_http_server_tls_alpn_h2_multiplexed_and_http11_fallback() {
        let cert = generate_self_signed(vec!["localhost".into(), "127.0.0.1".into()]);
        let engine = Engine::new(&Config::new()).expect("engine");
        let component =
            NativeComponent::from_binary(&engine, &build_p2_streaming_and_echo_component(25))
                .expect("compile P2 HTTP component");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let shutdown = Arc::new(AtomicBool::new(false));
        let metrics: Arc<Mutex<Vec<HttpRequestMetrics>>> = Arc::new(Mutex::new(Vec::new()));

        let tls_server = TlsServerConfig::from_pem(cert.cert_pem.clone(), cert.key_pem.clone());
        let srv_shutdown = Arc::clone(&shutdown);
        let srv_metrics = Arc::clone(&metrics);
        let srv = thread::spawn(move || {
            let cfg = HttpServerConfig {
                workers: 2,
                tls_server: Some(tls_server),
                enable_http2: true,
                shutdown: Some(srv_shutdown),
                shutdown_timeout: Duration::from_secs(5),
                on_request: Some(Arc::new(move |m: &HttpRequestMetrics| {
                    srv_metrics.lock().unwrap().push(m.clone());
                })),
                ..HttpServerConfig::default()
            };
            serve_wasi_http_fallible(&engine, &component, listener, cfg, || {
                Ok(WasiHostCtxBuilder::new().build())
            })
            .expect("serve_wasi_http_fallible TLS");
        });

        // Client 1: TLS 1.3 ALPN `h2` with 3 concurrent multiplexed streams!
        let h2_tls_cfg = build_client_tls_config(cert.cert_der.clone(), alpn_protocols_with_h2());
        let rt = AsyncComponentRuntime::new();
        let client = rt.block_on(async {
            let tcp = TcpStream::connect(addr).expect("connect tls h2");
            let mut transport = H2Transport::tls_client(
                tcp,
                h2_tls_cfg,
                ServerName::try_from("localhost").unwrap(),
            )
            .expect("tls_client");
            transport
                .handshake(Duration::from_secs(5))
                .await
                .expect("tls h2 handshake");
            assert_eq!(transport.negotiated_alpn(), Some(b"h2".as_slice()));
            H2ClientConn::from_transport(transport, H2Config::default())
        });

        let authority = format!("localhost:{}", addr.port());
        let c1 = client.clone();
        let a1 = authority.clone();
        let f_sse: BoxFut<()> = Box::pin(async move {
            let req = H2RequestHead::get("https", a1, "/sse");
            let (head, mut body) = c1.send_request(req, Vec::new()).await.expect("tls sse");
            assert_eq!(head.status, 200);
            let (data, tr) = body.collect_all().await.expect("tls sse body");
            assert_eq!(data, b"data: tick-1\n\ndata: tick-2\n\n");
            assert_eq!(
                find_header(&tr.expect("tls sse trailers"), "x-stream-done"),
                Some(b"yes".as_slice())
            );
        });

        let c2 = client.clone();
        let a2 = authority.clone();
        let f_echo1: BoxFut<()> = Box::pin(async move {
            let req = H2RequestHead::post("https", a2, "/tls-a");
            let (mut sender, resp_fut) = c2.start_request(req).expect("start tls-a");
            sender.send_data(b"tls-one".to_vec()).await.expect("chunk");
            sender
                .send_trailers(vec![H2Header::new("x-tr", b"1".to_vec())])
                .await
                .expect("finish");
            let (head, mut body) = resp_fut.await.expect("tls-a resp");
            assert_eq!(head.status, 200);
            let (data, _) = body.collect_all().await.expect("tls-a body");
            assert_eq!(data, b"https|/tls-a|tls-one|tr=1");
        });

        let c3 = client.clone();
        let a3 = authority.clone();
        let f_echo2: BoxFut<()> = Box::pin(async move {
            let req = H2RequestHead::post("https", a3, "/tls-b");
            let (head, mut body) = c3
                .send_request(req, b"tls-two".to_vec())
                .await
                .expect("tls-b");
            assert_eq!(head.status, 200);
            let (data, _) = body.collect_all().await.expect("tls-b body");
            assert_eq!(data, b"https|/tls-b|tls-two|tr=0");
        });

        let _ = rt.run_concurrent(vec![f_sse, f_echo1, f_echo2]);

        // Client 2: TLS 1.3 ALPN `http/1.1` on the EXACT SAME server!
        let h1_tls_cfg = build_client_tls_config(cert.cert_der, vec![b"http/1.1".to_vec()]);
        let (alpn, h1_resp) = send_tls_http11(
            addr,
            h1_tls_cfg,
            b"GET /h1-tls HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(alpn.as_deref(), Some(b"http/1.1".as_slice()));
        assert!(
            h1_resp.starts_with("HTTP/1.1 200 OK") && h1_resp.ends_with("https|/h1-tls||tr=0"),
            "unexpected TLS HTTP/1.1 response: {h1_resp:?}"
        );

        drop(client);
        shutdown.store(true, Ordering::Release);
        srv.join().expect("join P2 TLS server");

        let recorded = metrics.lock().unwrap();
        assert_eq!(
            recorded.iter().filter(|m| m.protocol == "HTTP/2").count(),
            3,
            "expected 3 P2 TLS HTTP/2 metrics, got {recorded:?}"
        );
        assert_eq!(
            recorded.iter().filter(|m| m.protocol == "HTTP/1.1").count(),
            1,
            "expected 1 P2 TLS HTTP/1.1 metric, got {recorded:?}"
        );
    }

    #[test]
    fn p3_http_server_tls_alpn_h2_and_http11_fallback() {
        let cert = generate_self_signed(vec!["localhost".into(), "127.0.0.1".into()]);
        let engine = Engine::new(&Config::new()).expect("engine");
        let component = NativeComponent::from_binary(&engine, &build_p3_http_handler_component(25))
            .expect("compile P3 HTTP component");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let shutdown = Arc::new(AtomicBool::new(false));
        let metrics: Arc<Mutex<Vec<HttpRequestMetrics>>> = Arc::new(Mutex::new(Vec::new()));

        let tls_server = TlsServerConfig::from_pem(cert.cert_pem.clone(), cert.key_pem.clone());
        let srv_shutdown = Arc::clone(&shutdown);
        let srv_metrics = Arc::clone(&metrics);
        let srv = thread::spawn(move || {
            let cfg = HttpServerConfig {
                workers: 2,
                tls_server: Some(tls_server),
                enable_http2: true,
                shutdown: Some(srv_shutdown),
                shutdown_timeout: Duration::from_secs(5),
                on_request: Some(Arc::new(move |m: &HttpRequestMetrics| {
                    srv_metrics.lock().unwrap().push(m.clone());
                })),
                ..HttpServerConfig::default()
            };
            serve_wasi_p3_http_fallible(&engine, &component, listener, cfg, || {
                Ok(WasiHostCtxBuilder::new().build())
            })
            .expect("serve_wasi_p3_http_fallible TLS");
        });

        let h2_tls_cfg = build_client_tls_config(cert.cert_der.clone(), alpn_protocols_with_h2());
        let rt = AsyncComponentRuntime::new();
        let client = rt.block_on(async {
            let tcp = TcpStream::connect(addr).expect("connect P3 TLS h2");
            let mut transport = H2Transport::tls_client(
                tcp,
                h2_tls_cfg,
                ServerName::try_from("localhost").unwrap(),
            )
            .expect("tls_client");
            transport
                .handshake(Duration::from_secs(5))
                .await
                .expect("P3 TLS h2 handshake");
            assert_eq!(transport.negotiated_alpn(), Some(b"h2".as_slice()));
            H2ClientConn::from_transport(transport, H2Config::default())
        });

        let authority = format!("localhost:{}", addr.port());
        let c1 = client.clone();
        let a1 = authority.clone();
        let f_stream: BoxFut<()> = Box::pin(async move {
            let req = H2RequestHead::get("https", a1, "/stream");
            let (head, mut body) = c1
                .send_request(req, Vec::new())
                .await
                .expect("p3 tls stream");
            assert_eq!(head.status, 200);
            assert_eq!(
                find_header(&head.headers, "x-mode"),
                Some(b"live".as_slice())
            );
            let (data, tr) = body.collect_all().await.expect("p3 tls stream body");
            assert_eq!(data, b"chunk-1\nchunk-2\n");
            assert_eq!(
                find_header(&tr.expect("p3 tls trailers"), "x-p3-trailer"),
                Some(b"done".as_slice())
            );
        });

        let c2 = client.clone();
        let a2 = authority.clone();
        let f_echo: BoxFut<()> = Box::pin(async move {
            let req = H2RequestHead::post("https", a2, "/echo");
            let (mut sender, resp_fut) = c2.start_request(req).expect("start p3 tls echo");
            sender
                .send_data(b"p3-tls-h2".to_vec())
                .await
                .expect("chunk");
            sender
                .send_trailers(vec![H2Header::new("x-req-tr", b"yes".to_vec())])
                .await
                .expect("finish");
            let (head, mut body) = resp_fut.await.expect("p3 tls echo resp");
            assert_eq!(head.status, 201);
            assert_eq!(
                find_header(&head.headers, "x-req-trailer"),
                Some(b"yes".as_slice())
            );
            let (data, tr) = body.collect_all().await.expect("p3 tls echo body");
            assert_eq!(data, b"p3-tls-h2");
            assert_eq!(
                find_header(&tr.expect("p3 tls echo trailers"), "x-resp-tr"),
                Some(b"ok".as_slice())
            );
        });

        let _ = rt.run_concurrent(vec![f_stream, f_echo]);

        // Verify ALPN `http/1.1` fallback on the exact same P3 TLS server!
        let h1_tls_cfg = build_client_tls_config(cert.cert_der, vec![b"http/1.1".to_vec()]);
        let (alpn, h1_resp) = send_tls_http11(
            addr,
            h1_tls_cfg,
            b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert_eq!(alpn.as_deref(), Some(b"http/1.1".as_slice()));
        assert!(
            h1_resp.starts_with("HTTP/1.1 200 OK") && h1_resp.ends_with("hello-p3"),
            "unexpected P3 TLS HTTP/1.1 response: {h1_resp:?}"
        );

        drop(client);
        shutdown.store(true, Ordering::Release);
        srv.join().expect("join P3 TLS server");

        let recorded = metrics.lock().unwrap();
        assert_eq!(
            recorded.iter().filter(|m| m.protocol == "HTTP/2").count(),
            2,
            "expected 2 P3 TLS HTTP/2 metrics, got {recorded:?}"
        );
        assert_eq!(
            recorded.iter().filter(|m| m.protocol == "HTTP/1.1").count(),
            1,
            "expected 1 P3 TLS HTTP/1.1 metric, got {recorded:?}"
        );
    }

    fn build_wasi_p2_passthrough_component(interfaces: &[&str]) -> Vec<u8> {
        let mut cb = CompBuilder::new();
        let empty = cb.empty_instance_type();
        for &iface in interfaces {
            let inst = cb.import_interface(iface, empty);
            cb.export_interface(iface, inst);
        }
        cb.finish()
    }

    #[allow(clippy::type_complexity)]
    fn invoke_wasi_p2_outbound(
        store: &mut Store<WasiHostCtx>,
        inst: &NativeComponentInstance<WasiHostCtx>,
        method: &str,
        authority: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<(u16, Vec<u8>, Vec<(String, Vec<u8>)>), (u32, String)> {
        let Some(ComponentVal::Own(hdrs)) = inst
            .call_interface(&mut *store, WASI_HTTP_TYPES, "[constructor]fields", &[])
            .unwrap()
        else {
            panic!("fields ctor failed");
        };
        let Some(ComponentVal::Own(req_h)) = inst
            .call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[constructor]outgoing-request",
                &[ComponentVal::Own(hdrs)],
            )
            .unwrap()
        else {
            panic!("outgoing-request ctor failed");
        };
        let method_val = match method {
            "GET" => ComponentVal::variant(0, "get", None),
            "POST" => ComponentVal::variant(2, "post", None),
            other => ComponentVal::variant(9, "other", Some(ComponentVal::String(other.into()))),
        };
        inst.call_interface(
            &mut *store,
            WASI_HTTP_TYPES,
            "[method]outgoing-request.set-method",
            &[ComponentVal::Borrow(req_h), method_val],
        )
        .unwrap();
        inst.call_interface(
            &mut *store,
            WASI_HTTP_TYPES,
            "[method]outgoing-request.set-scheme",
            &[
                ComponentVal::Borrow(req_h),
                ComponentVal::some(ComponentVal::variant(1, "HTTPS", None)),
            ],
        )
        .unwrap();
        inst.call_interface(
            &mut *store,
            WASI_HTTP_TYPES,
            "[method]outgoing-request.set-authority",
            &[
                ComponentVal::Borrow(req_h),
                ComponentVal::some(ComponentVal::String(authority.to_owned())),
            ],
        )
        .unwrap();
        inst.call_interface(
            &mut *store,
            WASI_HTTP_TYPES,
            "[method]outgoing-request.set-path-with-query",
            &[
                ComponentVal::Borrow(req_h),
                ComponentVal::some(ComponentVal::String(path.to_owned())),
            ],
        )
        .unwrap();

        if let Some(payload) = body {
            let Some(ComponentVal::Result(Ok(Some(ob_v)))) = inst
                .call_interface(
                    &mut *store,
                    WASI_HTTP_TYPES,
                    "[method]outgoing-request.body",
                    &[ComponentVal::Borrow(req_h)],
                )
                .unwrap()
            else {
                panic!("outgoing-request.body failed");
            };
            let ComponentVal::Own(ob_h) = *ob_v else {
                panic!("expected outgoing-body");
            };
            let Some(ComponentVal::Result(Ok(Some(os_v)))) = inst
                .call_interface(
                    &mut *store,
                    WASI_HTTP_TYPES,
                    "[method]outgoing-body.write",
                    &[ComponentVal::Borrow(ob_h)],
                )
                .unwrap()
            else {
                panic!("outgoing-body.write failed");
            };
            let ComponentVal::Own(os_h) = *os_v else {
                panic!("expected output-stream");
            };
            inst.call_interface(
                &mut *store,
                WASI_IO_STREAMS,
                "[method]output-stream.blocking-write-and-flush",
                &[ComponentVal::Borrow(os_h), ComponentVal::bytes(payload)],
            )
            .unwrap();
            inst.drop_resource(&mut *store, os_h).unwrap();
            inst.call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[static]outgoing-body.finish",
                &[ComponentVal::Own(ob_h), ComponentVal::none()],
            )
            .unwrap();
        }

        let handle_res = inst
            .call_interface(
                &mut *store,
                WASI_HTTP_OUTGOING_HANDLER,
                "handle",
                &[ComponentVal::Own(req_h), ComponentVal::none()],
            )
            .unwrap()
            .unwrap();
        let fut_h = match handle_res {
            ComponentVal::Result(Ok(Some(v))) => match *v {
                ComponentVal::Own(h) => h,
                other => panic!("expected future handle, got {other:?}"),
            },
            ComponentVal::Result(Err(Some(e))) => match *e {
                ComponentVal::Variant {
                    discriminant, name, ..
                } => return Err((discriminant, name)),
                other => panic!("unexpected handle error: {other:?}"),
            },
            other => panic!("unexpected handle result: {other:?}"),
        };

        let Some(ComponentVal::Own(poll_h)) = inst
            .call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[method]future-incoming-response.subscribe",
                &[ComponentVal::Borrow(fut_h)],
            )
            .unwrap()
        else {
            panic!("subscribe failed");
        };
        inst.call_interface(
            &mut *store,
            WASI_IO_POLL,
            "[method]pollable.block",
            &[ComponentVal::Borrow(poll_h)],
        )
        .unwrap();
        inst.drop_resource(&mut *store, poll_h).unwrap();

        let get_val = inst
            .call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[method]future-incoming-response.get",
                &[ComponentVal::Borrow(fut_h)],
            )
            .unwrap()
            .unwrap();
        inst.drop_resource(&mut *store, fut_h).unwrap();

        let ComponentVal::Option(Some(outer)) = get_val else {
            panic!("expected Some from future-incoming-response.get");
        };
        let ComponentVal::Result(Ok(Some(inner))) = *outer else {
            panic!("expected Ok from future-incoming-response.get");
        };
        let resp_h = match *inner {
            ComponentVal::Result(Ok(Some(v))) => match *v {
                ComponentVal::Own(h) => h,
                other => panic!("expected incoming-response, got {other:?}"),
            },
            ComponentVal::Result(Err(Some(e))) => match *e {
                ComponentVal::Variant {
                    discriminant, name, ..
                } => return Err((discriminant, name)),
                other => panic!("unexpected response error: {other:?}"),
            },
            other => panic!("unexpected inner result: {other:?}"),
        };

        let Some(ComponentVal::U16(status)) = inst
            .call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[method]incoming-response.status",
                &[ComponentVal::Borrow(resp_h)],
            )
            .unwrap()
        else {
            panic!("status failed");
        };
        let Some(ComponentVal::Result(Ok(Some(body_v)))) = inst
            .call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[method]incoming-response.consume",
                &[ComponentVal::Borrow(resp_h)],
            )
            .unwrap()
        else {
            panic!("consume failed");
        };
        let ComponentVal::Own(body_h) = *body_v else {
            panic!("expected incoming-body");
        };
        let Some(ComponentVal::Result(Ok(Some(st_v)))) = inst
            .call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[method]incoming-body.stream",
                &[ComponentVal::Borrow(body_h)],
            )
            .unwrap()
        else {
            panic!("incoming-body.stream failed");
        };
        let ComponentVal::Own(st_h) = *st_v else {
            panic!("expected input-stream");
        };

        let mut resp_body = Vec::new();
        loop {
            let r = inst
                .call_interface(
                    &mut *store,
                    WASI_IO_STREAMS,
                    "[method]input-stream.blocking-read",
                    &[ComponentVal::Borrow(st_h), ComponentVal::U64(4096)],
                )
                .unwrap()
                .unwrap();
            match r {
                ComponentVal::Result(Ok(Some(v))) => {
                    if let ComponentVal::List(items) = *v {
                        for b in items {
                            if let ComponentVal::U8(byte) = b {
                                resp_body.push(byte);
                            }
                        }
                    }
                }
                ComponentVal::Result(Err(_)) => break,
                other => panic!("unexpected read result: {other:?}"),
            }
        }
        inst.drop_resource(&mut *store, st_h).unwrap();

        let Some(ComponentVal::Own(tr_fut_h)) = inst
            .call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[static]incoming-body.finish",
                &[ComponentVal::Own(body_h)],
            )
            .unwrap()
        else {
            panic!("incoming-body.finish failed");
        };
        let tr_val = inst
            .call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[method]future-trailers.get",
                &[ComponentVal::Borrow(tr_fut_h)],
            )
            .unwrap()
            .unwrap();
        inst.drop_resource(&mut *store, tr_fut_h).unwrap();
        inst.drop_resource(&mut *store, resp_h).unwrap();

        let mut trailers = Vec::new();
        if let ComponentVal::Option(Some(outer_tr)) = tr_val
            && let ComponentVal::Result(Ok(Some(inner_tr))) = *outer_tr
            && let ComponentVal::Result(Ok(Some(opt_fields))) = *inner_tr
            && let ComponentVal::Option(Some(fh_val)) = *opt_fields
            && let ComponentVal::Own(fh) = *fh_val
        {
            if let Some(ComponentVal::List(entries)) = inst
                .call_interface(
                    &mut *store,
                    WASI_HTTP_TYPES,
                    "[method]fields.entries",
                    &[ComponentVal::Borrow(fh)],
                )
                .unwrap()
            {
                for entry in entries {
                    if let ComponentVal::Tuple(mut pair) = entry
                        && pair.len() == 2
                    {
                        let v_val = pair.pop().unwrap();
                        let k_val = pair.pop().unwrap();
                        if let (ComponentVal::String(k), ComponentVal::List(vs)) = (k_val, v_val) {
                            let vb: Vec<u8> = vs
                                .into_iter()
                                .filter_map(|x| match x {
                                    ComponentVal::U8(b) => Some(b),
                                    _ => None,
                                })
                                .collect();
                            trailers.push((k, vb));
                        }
                    }
                }
            }
            inst.drop_resource(&mut *store, fh).unwrap();
        }
        Ok((status, resp_body, trailers))
    }

    /// WASI Preview 3 outbound HTTPS client component calling `wasi:http/client@0.3.0::send`:
    /// sends `POST https://<authority>/v3/h2` with header `x-test: wasi-p3` and body `req-body-03`,
    /// verifies status `201`, response header `x-reply`, response trailer `x-h2-tr`, and returns
    /// the response body string.
    fn build_p3_https_client_component() -> Vec<u8> {
        let mut mem_mod = CoreMod::new();
        mem_mod.mem(2);
        mem_mod.exp_mem("memory");
        mem_mod.add_bump_realloc("realloc", 16_384);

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
        let f_req_set_scheme = core.imp_fn("env", "req_set_scheme", ty_5i32_i32);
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

        core.data(1024, b"x-test"); // 6
        core.data(1032, b"wasi-p3"); // 7
        core.data(1048, b"req-body-03"); // 11
        core.data(1064, b"/v3/h2"); // 6
        core.data(1080, b"x-reply"); // 7
        core.data(1096, b"x-h2-tr"); // 7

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

        // POST
        local_get(&mut b, 7);
        i32_const(&mut b, 2);
        i32_const(&mut b, 0);
        i32_const(&mut b, 0);
        call(&mut b, f_req_set_method);
        b.push(0x1a);

        // HTTPS (discriminant 1)
        local_get(&mut b, 7);
        i32_const(&mut b, 1);
        i32_const(&mut b, 1);
        i32_const(&mut b, 0);
        i32_const(&mut b, 0);
        call(&mut b, f_req_set_scheme);
        b.push(0x1a);

        // authority = param 0..1
        local_get(&mut b, 7);
        i32_const(&mut b, 1);
        local_get(&mut b, 0);
        local_get(&mut b, 1);
        call(&mut b, f_req_set_auth);
        b.push(0x1a);

        // path = "/v3/h2"
        local_get(&mut b, 7);
        i32_const(&mut b, 1);
        i32_const(&mut b, 1064);
        i32_const(&mut b, 6);
        call(&mut b, f_req_set_path);
        b.push(0x1a);

        // send(req) -> [128]
        local_get(&mut b, 7);
        i32_const(&mut b, 128);
        call(&mut b, f_client_send);
        b.push(0x1a);
        local_get(&mut b, 8);
        call(&mut b, f_fdone_drop_r);

        // trap if Err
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

        local_get(&mut b, 11);
        i32_const(&mut b, 2048);
        i32_const(&mut b, 128);
        call(&mut b, f_su8_read);
        i32_const(&mut b, 4);
        b.push(0x76);
        local_set(&mut b, 13);
        local_get(&mut b, 11);
        call(&mut b, f_su8_drop_r);

        // Read trailers future at 320 -> assert Ok(Some(fields_h)) with `x-h2-tr` and drop fields_h!
        local_get(&mut b, 12);
        i32_const(&mut b, 320);
        call(&mut b, f_ftr_read);
        b.push(0x1a);
        local_get(&mut b, 12);
        call(&mut b, f_ftr_drop_r);
        i32_const(&mut b, 320);
        i32_load8_u(&mut b, 0);
        b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]); // trap if Err
        i32_const(&mut b, 320);
        i32_load8_u(&mut b, 8);
        i32_const(&mut b, 1);
        b.push(0x47);
        b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]); // trap if None
        i32_const(&mut b, 320);
        i32_load(&mut b, 12);
        local_tee(&mut b, 10);
        i32_const(&mut b, 1096); // "x-h2-tr"
        i32_const(&mut b, 7);
        call(&mut b, f_fields_has);
        b.push(0x45);
        b.extend_from_slice(&[0x04, 0x40, 0x00, 0x0b]); // trap if missing trailer
        local_get(&mut b, 10);
        call(&mut b, f_fields_drop);

        i32_const(&mut b, 2048);
        local_get(&mut b, 13);
        call(&mut b, f_task_ret_str);
        b.push(0x0b);

        let f_fetch = core.func(ty_2i32_v, &[(12, CORE_I32), (1, CORE_I64)], b);
        core.exp_fn("fetch", f_fetch);

        let mut cb = CompBuilder::new();
        let ty_stream_u8 = cb.add_type(enc_stream(Some(Vt::Prim(COMP_U8))));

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
        let i_su8 = ib_ht.alias_outer_ty(ty_stream_u8);
        let i_osu8 = ib_ht.ty(enc_option(Vt::Idx(i_su8)));
        let i_oopts = ib_ht.ty(enc_option(Vt::Idx(o_opts)));
        let i_ostr = ib_ht.ty(enc_option(Vt::Prim(COMP_STRING)));
        let i_lu8 = ib_ht.ty(enc_list(Vt::Prim(COMP_U8)));
        let i_herr = enc_http_header_error_variant(&mut ib_ht);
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
        let i_method = enc_http_method_variant(&mut ib_ht);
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
        let ty_http_types = cb.add_type(ib_ht.finish());
        let i_http = cb.import_interface(WASI_P3_HTTP_TYPES, ty_http_types);

        let ty_fields = cb.alias_instance_type(i_http, "fields");
        let ty_req = cb.alias_instance_type(i_http, "request");
        let ty_resp = cb.alias_instance_type(i_http, "response");
        let ty_err = cb.alias_instance_type(i_http, "error-code");

        let mut ib_cli = InstTypeBuilder::new();
        let c_req = ib_cli.alias_outer_ty(ty_req);
        let c_resp = ib_cli.alias_outer_ty(ty_resp);
        let c_err = ib_cli.alias_outer_ty(ty_err);
        let c_oreq = ib_cli.ty(enc_own(c_req));
        let c_oresp = ib_cli.ty(enc_own(c_resp));
        let c_res = ib_cli.ty(enc_result(Some(Vt::Idx(c_oresp)), Some(Vt::Idx(c_err))));
        let c_fn = ib_cli.ty(enc_func_ty(
            true,
            &[("request", Vt::Idx(c_oreq))],
            Some(Vt::Idx(c_res)),
        ));
        ib_cli.export_func("send", c_fn);
        let ty_client = cb.add_type(ib_cli.finish());
        let i_client = cb.import_interface(WASI_P3_HTTP_CLIENT, ty_client);

        let ty_own_f = cb.add_type(enc_own(ty_fields));
        let ty_opt_f = cb.add_type(enc_option(Vt::Idx(ty_own_f)));
        let ty_res_tr = cb.add_type(enc_result(Some(Vt::Idx(ty_opt_f)), Some(Vt::Idx(ty_err))));
        let ty_fut_tr = cb.add_type(enc_future(Some(Vt::Idx(ty_res_tr))));
        let ty_res_done = cb.add_type(enc_result(None, Some(Vt::Idx(ty_err))));
        let ty_fut_done = cb.add_type(enc_future(Some(Vt::Idx(ty_res_done))));
        let ty_fetch = cb.add_type(enc_func_ty(
            true,
            &[("authority", Vt::Prim(COMP_STRING))],
            Some(Vt::Prim(COMP_STRING)),
        ));

        let cm_mem = cb.core_module(&mem_mod.finish());
        let ci_mem = cb.instantiate_core(cm_mem, &[]);
        let mem = cb.alias_core_memory(ci_mem, "memory");
        let realloc = cb.alias_core_func(ci_mem, "realloc");

        let c_fnew = cb.lower_iface(i_http, "[constructor]fields", &[]);
        let c_fapp = cb.lower_iface(
            i_http,
            "[method]fields.append",
            &[CanonOpt::Memory(mem), CanonOpt::Realloc(realloc)],
        );
        let c_fhas = cb.lower_iface(i_http, "[method]fields.has", &[CanonOpt::Memory(mem)]);
        let c_rnew = cb.lower_iface(i_http, "[static]request.new", &[CanonOpt::Memory(mem)]);
        let c_rsm = cb.lower_iface(
            i_http,
            "[method]request.set-method",
            &[CanonOpt::Memory(mem)],
        );
        let c_rss = cb.lower_iface(
            i_http,
            "[method]request.set-scheme",
            &[CanonOpt::Memory(mem)],
        );
        let c_rsa = cb.lower_iface(
            i_http,
            "[method]request.set-authority",
            &[CanonOpt::Memory(mem)],
        );
        let c_rsp = cb.lower_iface(
            i_http,
            "[method]request.set-path-with-query",
            &[CanonOpt::Memory(mem)],
        );
        let c_rpst = cb.lower_iface(i_http, "[method]response.get-status-code", &[]);
        let c_rphd = cb.lower_iface(i_http, "[method]response.get-headers", &[]);
        let c_rpcb = cb.lower_iface(
            i_http,
            "[static]response.consume-body",
            &[CanonOpt::Memory(mem)],
        );
        let c_send = cb.lower_iface(
            i_client,
            "send",
            &[
                CanonOpt::Memory(mem),
                CanonOpt::Realloc(realloc),
                CanonOpt::Async,
            ],
        );
        let c_fdrop = cb.canon_resource_drop(ty_fields);
        let c_su8_new = cb.canon_stream_new(ty_stream_u8);
        let c_su8_write = cb.canon_stream_write(ty_stream_u8, &[CanonOpt::Memory(mem)]);
        let c_su8_read = cb.canon_stream_read(ty_stream_u8, &[CanonOpt::Memory(mem)]);
        let c_su8_drop_r = cb.canon_stream_drop_readable(ty_stream_u8);
        let c_su8_drop_w = cb.canon_stream_drop_writable(ty_stream_u8);
        let c_ftr_new = cb.canon_future_new(ty_fut_tr);
        let c_ftr_read = cb.canon_future_read(
            ty_fut_tr,
            &[CanonOpt::Memory(mem), CanonOpt::Realloc(realloc)],
        );
        let c_ftr_drop_r = cb.canon_future_drop_readable(ty_fut_tr);
        let c_ftr_drop_w = cb.canon_future_drop_writable(ty_fut_tr);
        let c_fdone_new = cb.canon_future_new(ty_fut_done);
        let c_fdone_drop_r = cb.canon_future_drop_readable(ty_fut_done);
        let c_fdone_drop_w = cb.canon_future_drop_writable(ty_fut_done);
        let c_ret_str = cb.canon_task_return(Vt::Prim(COMP_STRING), &[CanonOpt::Memory(mem)]);

        let bag_env = cb.core_instance_from_exports(&[
            ("memory", 0x02, mem),
            ("fields_new", 0x00, c_fnew),
            ("fields_append", 0x00, c_fapp),
            ("fields_has", 0x00, c_fhas),
            ("fields_drop", 0x00, c_fdrop),
            ("req_new", 0x00, c_rnew),
            ("req_set_method", 0x00, c_rsm),
            ("req_set_scheme", 0x00, c_rss),
            ("req_set_auth", 0x00, c_rsa),
            ("req_set_path", 0x00, c_rsp),
            ("resp_status", 0x00, c_rpst),
            ("resp_headers", 0x00, c_rphd),
            ("resp_consume", 0x00, c_rpcb),
            ("client_send", 0x00, c_send),
            ("su8_new", 0x00, c_su8_new),
            ("su8_write", 0x00, c_su8_write),
            ("su8_read", 0x00, c_su8_read),
            ("su8_drop_r", 0x00, c_su8_drop_r),
            ("su8_drop_w", 0x00, c_su8_drop_w),
            ("ftr_new", 0x00, c_ftr_new),
            ("ftr_read", 0x00, c_ftr_read),
            ("ftr_drop_r", 0x00, c_ftr_drop_r),
            ("ftr_drop_w", 0x00, c_ftr_drop_w),
            ("fdone_new", 0x00, c_fdone_new),
            ("fdone_drop_r", 0x00, c_fdone_drop_r),
            ("fdone_drop_w", 0x00, c_fdone_drop_w),
            ("task_ret_str", 0x00, c_ret_str),
        ]);
        let cm_main = cb.core_module(&core.finish());
        let ci_main = cb.instantiate_core(cm_main, &[("env", bag_env)]);
        let cf_fetch = cb.alias_core_func(ci_main, "fetch");
        let lf_fetch = cb.canon_lift(
            cf_fetch,
            &[
                CanonOpt::Memory(mem),
                CanonOpt::Realloc(realloc),
                CanonOpt::Async,
            ],
            ty_fetch,
        );
        cb.export_func("fetch", lf_fetch);
        cb.finish()
    }

    #[test]
    fn outbound_wasi_p2_and_p3_https_clients_negotiate_alpn_h2_and_reuse_pooled_connection() {
        let cert = generate_self_signed(vec!["localhost".into(), "127.0.0.1".into()]);

        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut srv_tls = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("TLS 1.3")
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert_der.clone()], cert.key_der)
            .expect("server cert");
        srv_tls.alpn_protocols = vec![b"h2".to_vec()];
        let srv_tls = Arc::new(srv_tls);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind h2 server");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("local addr");

        let accept_count = Arc::new(AtomicUsize::new(0));
        let request_count = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let srv_accept = Arc::clone(&accept_count);
        let srv_req = Arc::clone(&request_count);
        let srv_stop = Arc::clone(&stop);
        let server_thread = thread::spawn(move || {
            let mut conn_threads = Vec::new();
            while !srv_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        let tls_cfg = Arc::clone(&srv_tls);
                        let req_cnt = Arc::clone(&srv_req);
                        let acc_cnt = Arc::clone(&srv_accept);
                        conn_threads.push(thread::spawn(move || {
                            let rt = AsyncComponentRuntime::new();
                            rt.block_on(async {
                                let mut transport = match H2Transport::tls_server(tcp, tls_cfg) {
                                    Ok(t) => t,
                                    Err(_) => return,
                                };
                                if transport.handshake(Duration::from_secs(5)).await.is_err() {
                                    return;
                                }
                                // Only count handshaked ALPN `h2` connections (untrusted client
                                // aborts during handshake).
                                assert_eq!(transport.negotiated_alpn(), Some(b"h2".as_slice()));
                                acc_cnt.fetch_add(1, Ordering::SeqCst);

                                let conn = H2ServerConn::new(transport, H2Config::default());
                                let _ = conn
                                    .serve(|req, mut req_body, resp| {
                                        let req_cnt = Arc::clone(&req_cnt);
                                        async move {
                                            let (in_bytes, _) =
                                                req_body.collect_all().await.unwrap();
                                            let seq = req_cnt.fetch_add(1, Ordering::SeqCst) + 1;
                                            let status = if req.path.starts_with("/v3/") {
                                                201
                                            } else {
                                                200
                                            };
                                            let mut head = H2ResponseHead::new(status, false);
                                            head.headers.push(H2Header::new(
                                                "x-reply",
                                                b"h2-pooled".to_vec(),
                                            ));
                                            let body = format!(
                                                "h2#{seq}:{}:{}:{}",
                                                req.method,
                                                req.path,
                                                String::from_utf8_lossy(&in_bytes)
                                            )
                                            .into_bytes();
                                            let trailers = vec![H2Header::new(
                                                "x-h2-tr",
                                                format!("seq-{seq}").into_bytes(),
                                            )];
                                            let _ = resp
                                                .send_full_response(head, body, Some(trailers))
                                                .await;
                                        }
                                    })
                                    .await;
                            });
                        }));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for t in conn_threads {
                let _ = t.join();
            }
        });

        let engine = Engine::new(&Config::new()).expect("engine");
        let authority = format!("localhost:{}", addr.port());

        // Part A: WASI Preview 2 outbound HTTPS client negotiating ALPN `h2` + pooling!
        {
            let p2_comp = NativeComponent::from_binary(
                &engine,
                &build_wasi_p2_passthrough_component(&[
                    WASI_IO_POLL,
                    WASI_IO_STREAMS,
                    WASI_HTTP_TYPES,
                    WASI_HTTP_OUTGOING_HANDLER,
                ]),
            )
            .expect("compile P2 passthrough");
            let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
            let mut cfg = WasiP2Config::new()
                .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
                .with_tls_use_webpki_roots(false);
            cfg.allow_tls_root_ca_pem(cert.cert_pem.clone());
            add_wasi_p2_with_config_to_linker(&mut linker, cfg, |c| c).expect("link P2");
            let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
            let inst = linker.instantiate(&mut store, &p2_comp).expect("inst P2");

            let (s1, b1, tr1) =
                invoke_wasi_p2_outbound(&mut store, &inst, "GET", &authority, "/p2/one", None)
                    .expect("p2 req 1");
            assert_eq!(s1, 200);
            assert_eq!(b1, b"h2#1:GET:/p2/one:");
            assert_eq!(tr1, vec![("x-h2-tr".to_owned(), b"seq-1".to_vec())]);

            let (s2, b2, tr2) = invoke_wasi_p2_outbound(
                &mut store,
                &inst,
                "POST",
                &authority,
                "/p2/two",
                Some(b"p2-body"),
            )
            .expect("p2 req 2");
            assert_eq!(s2, 200);
            assert_eq!(b2, b"h2#2:POST:/p2/two:p2-body");
            assert_eq!(tr2, vec![("x-h2-tr".to_owned(), b"seq-2".to_vec())]);

            let (s3, b3, tr3) =
                invoke_wasi_p2_outbound(&mut store, &inst, "GET", &authority, "/p2/three", None)
                    .expect("p2 req 3");
            assert_eq!(s3, 200);
            assert_eq!(b3, b"h2#3:GET:/p2/three:");
            assert_eq!(tr3, vec![("x-h2-tr".to_owned(), b"seq-3".to_vec())]);

            assert_eq!(
                accept_count.load(Ordering::SeqCst),
                1,
                "WASI P2 outbound HTTPS requests must reuse 1 pooled HTTP/2 connection"
            );
            assert_eq!(request_count.load(Ordering::SeqCst), 3);

            // Separate linker WITHOUT the custom CA must NOT reuse the pool and must fail TLS!
            let mut untrusted_linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
            let untrusted_cfg = WasiP2Config::new()
                .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
                .with_tls_use_webpki_roots(false);
            add_wasi_p2_with_config_to_linker(&mut untrusted_linker, untrusted_cfg, |c| c)
                .expect("link untrusted P2");
            let mut untrusted_store = Store::new(&engine, WasiHostCtxBuilder::new().build());
            let untrusted_inst = untrusted_linker
                .instantiate(&mut untrusted_store, &p2_comp)
                .expect("inst untrusted");
            let (disc, name) = invoke_wasi_p2_outbound(
                &mut untrusted_store,
                &untrusted_inst,
                "GET",
                &authority,
                "/p2/untrusted",
                None,
            )
            .expect_err("untrusted CA must fail");
            assert_eq!(disc, 13, "expected TLS-certificate-error, got {name}");
        }

        // Part B: WASI Preview 3 outbound HTTPS client negotiating ALPN `h2` + pooling!
        {
            let p3_comp = NativeComponent::from_binary(&engine, &build_p3_https_client_component())
                .expect("compile P3 client");
            let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
            let cfg = WasiP2Config::new()
                .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
                .with_tls_use_webpki_roots(false)
                .with_tls_root_ca_pem(cert.cert_pem);
            add_wasi_p3_with_config_to_linker(&mut linker, cfg, |c| c).expect("link P3");
            let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
            let inst = linker.instantiate(&mut store, &p3_comp).expect("inst P3");
            let rt = AsyncComponentRuntime::new();

            for expected_seq in 4..=6usize {
                let res = rt
                    .block_on(inst.call_async(
                        &mut store,
                        "fetch",
                        &[ComponentVal::String(authority.clone())],
                    ))
                    .expect("P3 HTTPS h2 fetch");
                assert_eq!(
                    res,
                    Some(ComponentVal::String(format!(
                        "h2#{expected_seq}:POST:/v3/h2:req-body-03"
                    )))
                );
            }
            assert_eq!(inst.async_state().lock().unwrap().live_handles(), 0);
            assert_eq!(
                accept_count.load(Ordering::SeqCst),
                2,
                "WASI P3 outbound HTTPS requests must reuse 1 pooled HTTP/2 connection (total 2 across P2 + P3)"
            );
            assert_eq!(request_count.load(Ordering::SeqCst), 6);
        }

        stop.store(true, Ordering::Release);
        server_thread.join().expect("join H2 TLS server");
    }
}

// =============================================================================
// 6. `wtime-run compile` + `--allow-precompiled` + `--pooling` + `--no-http2` E2E
// =============================================================================

#[test]
fn wtime_run_compile_and_allow_precompiled_e2e_core_component_and_serve() {
    let bin = env!("CARGO_BIN_EXE_wtime-run");
    let tmp = TempDir::new("cli-cwasm");

    // -------------------------------------------------------------------------
    // A. Core WASI Preview 1 module: compile -> refuse without flag -> run with flag (+ --fuel)
    // -------------------------------------------------------------------------
    {
        let p1_wasm = tmp.path().join("hello_p1.wasm");
        let p1_cwasm = tmp.path().join("hello_p1.cwasm");
        let p1_fuel_cwasm = tmp.path().join("hello_p1_fuel.cwasm");
        fs::write(&p1_wasm, build_wasi_p1_hello_wasm("hello-cwasm-p1\n", 7))
            .expect("write p1 wasm");

        let comp_out = Command::new(bin)
            .arg("compile")
            .arg(&p1_wasm)
            .arg("-o")
            .arg(&p1_cwasm)
            .output()
            .expect("run wtime-run compile p1");
        assert!(
            comp_out.status.success(),
            "wtime-run compile p1 failed: stderr={}",
            String::from_utf8_lossy(&comp_out.stderr)
        );
        let cwasm_bytes = fs::read(&p1_cwasm).expect("read p1.cwasm");
        assert_eq!(
            detect_precompiled_kind(&cwasm_bytes),
            Some(PrecompiledKind::CoreModule)
        );

        // Must refuse running `.cwasm` without `--allow-precompiled`!
        let denied = Command::new(bin)
            .arg(&p1_cwasm)
            .output()
            .expect("run p1.cwasm without flag");
        assert!(
            !denied.status.success(),
            "expected refusal without --allow-precompiled"
        );
        let denied_stderr = String::from_utf8_lossy(&denied.stderr);
        assert!(
            denied_stderr.contains("--allow-precompiled"),
            "expected clear --allow-precompiled guidance, got: {denied_stderr}"
        );

        // Must execute cleanly WITH `--allow-precompiled`!
        let allowed = Command::new(bin)
            .arg("--allow-precompiled")
            .arg(&p1_cwasm)
            .output()
            .expect("run p1.cwasm with flag");
        assert_eq!(allowed.status.code(), Some(7));
        assert_eq!(String::from_utf8_lossy(&allowed.stdout), "hello-cwasm-p1\n");

        // Compile with `--fuel` and run with `--allow-precompiled --fuel 100000`
        let fuel_comp = Command::new(bin)
            .args(["compile", "--fuel"])
            .arg(&p1_wasm)
            .arg("--output")
            .arg(&p1_fuel_cwasm)
            .output()
            .expect("compile p1 with --fuel");
        assert!(
            fuel_comp.status.success(),
            "compile --fuel failed: {}",
            String::from_utf8_lossy(&fuel_comp.stderr)
        );
        let fuel_run = Command::new(bin)
            .args(["--allow-precompiled", "--fuel", "100000"])
            .arg(&p1_fuel_cwasm)
            .output()
            .expect("run p1 fuel cwasm");
        assert_eq!(fuel_run.status.code(), Some(7));
        assert_eq!(
            String::from_utf8_lossy(&fuel_run.stdout),
            "hello-cwasm-p1\n"
        );
    }

    // -------------------------------------------------------------------------
    // B. Component WASI Preview 2 CLI: compile -> refuse without flag -> run with flag
    // -------------------------------------------------------------------------
    {
        let p2_wasm = tmp.path().join("hello_p2.wasm");
        let p2_cwasm = tmp.path().join("hello_p2.cwasm");
        fs::write(&p2_wasm, build_wasi_p2_hello_component("hello-cwasm-p2\n"))
            .expect("write p2 wasm");

        let comp_out = Command::new(bin)
            .arg("compile")
            .arg(&p2_wasm)
            .arg("-o")
            .arg(&p2_cwasm)
            .output()
            .expect("compile p2");
        assert!(
            comp_out.status.success(),
            "wtime-run compile p2 failed: {}",
            String::from_utf8_lossy(&comp_out.stderr)
        );
        let cwasm_bytes = fs::read(&p2_cwasm).expect("read p2.cwasm");
        assert_eq!(
            detect_precompiled_kind(&cwasm_bytes),
            Some(PrecompiledKind::Component)
        );

        let denied = Command::new(bin)
            .arg(&p2_cwasm)
            .output()
            .expect("run p2.cwasm without flag");
        assert!(!denied.status.success());
        assert!(
            String::from_utf8_lossy(&denied.stderr).contains("--allow-precompiled"),
            "expected --allow-precompiled error, got: {}",
            String::from_utf8_lossy(&denied.stderr)
        );

        let allowed = Command::new(bin)
            .arg("--allow-precompiled")
            .arg(&p2_cwasm)
            .output()
            .expect("run p2.cwasm with flag");
        assert!(
            allowed.status.success(),
            "p2.cwasm failed: {}",
            String::from_utf8_lossy(&allowed.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&allowed.stdout), "hello-cwasm-p2\n");
    }

    // -------------------------------------------------------------------------
    // C. WASI HTTP component: compile -> refuse serve without flag -> serve --allow-precompiled --pooling
    // -------------------------------------------------------------------------
    {
        let http_wasm = tmp.path().join("http_handler.wasm");
        let http_cwasm = tmp.path().join("http_handler.cwasm");
        fs::write(&http_wasm, build_p3_http_handler_component(10)).expect("write http wasm");

        let comp_out = Command::new(bin)
            .arg("compile")
            .arg(&http_wasm)
            .arg("-o")
            .arg(&http_cwasm)
            .output()
            .expect("compile http component");
        assert!(
            comp_out.status.success(),
            "compile http component failed: {}",
            String::from_utf8_lossy(&comp_out.stderr)
        );

        // `wtime-run serve` WITHOUT `--allow-precompiled` must refuse cleanly upfront.
        let serve_denied = Command::new(bin)
            .args(["serve", "--addr", "127.0.0.1:0"])
            .arg(&http_cwasm)
            .output()
            .expect("serve without --allow-precompiled");
        assert!(!serve_denied.status.success());
        assert!(
            String::from_utf8_lossy(&serve_denied.stderr).contains("--allow-precompiled"),
            "expected --allow-precompiled error on serve, got: {}",
            String::from_utf8_lossy(&serve_denied.stderr)
        );

        // Spawn `wtime-run serve --allow-precompiled --pooling --access-log`
        let mut child = Command::new(bin)
            .args([
                "serve",
                "--allow-precompiled",
                "--pooling",
                "--pooling-max-instances",
                "16",
                "--addr",
                "127.0.0.1:0",
                "--workers",
                "2",
                "--shutdown-timeout-ms",
                "3000",
                "--access-log",
            ])
            .arg(&http_cwasm)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn wtime-run serve .cwasm");

        let stderr = child.stderr.take().expect("stderr piped");
        let mut reader = BufReader::new(stderr);
        let mut banner = String::new();
        reader.read_line(&mut banner).expect("read banner");
        assert!(
            banner.contains("(wasi:http@0.3)")
                && banner.contains("[HTTP/1.1 + HTTP/2]")
                && banner.contains("http://127.0.0.1:"),
            "unexpected serving banner: {banner:?}"
        );
        let addr: SocketAddr = banner
            .split("http://")
            .nth(1)
            .expect("http:// in banner")
            .trim()
            .parse()
            .expect("parse bound addr");

        // 1. Live HTTP/1.1 request against `.cwasm` server
        let h1_resp = send_raw_http1(
            addr,
            b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(
            h1_resp.starts_with("HTTP/1.1 200 OK") && h1_resp.ends_with("hello-p3"),
            "unexpected HTTP/1.1 response from .cwasm server: {h1_resp:?}"
        );

        // 2. Live HTTP/2 (`h2c`) request against the exact same `.cwasm` server
        let tcp = TcpStream::connect(addr).expect("connect h2c to .cwasm server");
        let client = H2ClientConn::from_transport(
            H2Transport::plain(tcp).expect("plain"),
            H2Config::default(),
        );
        let rt = AsyncComponentRuntime::new();
        rt.block_on(async {
            let req = H2RequestHead::get("http", format!("127.0.0.1:{}", addr.port()), "/stream");
            let (head, mut body) = client.send_request(req, Vec::new()).await.expect("h2c req");
            assert_eq!(head.status, 200);
            let (data, tr) = body.collect_all().await.expect("h2c body");
            assert_eq!(data, b"chunk-1\nchunk-2\n");
            assert_eq!(
                find_header(&tr.expect("h2c trailers"), "x-p3-trailer"),
                Some(b"done".as_slice())
            );
        });
        drop(client);

        let mut log1 = String::new();
        let mut log2 = String::new();
        reader.read_line(&mut log1).expect("read access log 1");
        reader.read_line(&mut log2).expect("read access log 2");
        let combined_logs = format!("{log1}{log2}");
        assert!(
            combined_logs.contains("proto=HTTP/1.1") && combined_logs.contains("proto=HTTP/2"),
            "expected both HTTP/1.1 and HTTP/2 in access logs, got: {combined_logs:?}"
        );

        #[cfg(unix)]
        {
            let kill_status = Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status()
                .expect("send SIGTERM");
            assert!(kill_status.success());
            let mut rem = String::new();
            reader
                .read_to_string(&mut rem)
                .expect("read remaining stderr");
            let status = child.wait().expect("wait serve");
            assert!(
                status.success(),
                "wtime-run serve .cwasm did not exit 0 on SIGTERM: {status:?}, stderr={rem:?}"
            );
        }
        #[cfg(not(unix))]
        {
            let _ = child.kill();
            let _ = child.wait();
        }

        // Verify `--no-http2` banner & HTTP/1.1 serving
        let mut child_h1 = Command::new(bin)
            .args([
                "serve",
                "--allow-precompiled",
                "--no-http2",
                "--addr",
                "127.0.0.1:0",
            ])
            .arg(&http_cwasm)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn wtime-run serve --no-http2");
        let mut reader_h1 = BufReader::new(child_h1.stderr.take().expect("stderr"));
        let mut banner_h1 = String::new();
        reader_h1.read_line(&mut banner_h1).expect("read h1 banner");
        assert!(
            banner_h1.contains("[HTTP/1.1]") && !banner_h1.contains("HTTP/2"),
            "expected HTTP/1.1-only banner with --no-http2, got: {banner_h1:?}"
        );
        let addr_h1: SocketAddr = banner_h1
            .split("http://")
            .nth(1)
            .expect("http://")
            .trim()
            .parse()
            .expect("addr_h1");
        let resp_h1 = send_raw_http1(
            addr_h1,
            b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        );
        assert!(resp_h1.starts_with("HTTP/1.1 200 OK") && resp_h1.ends_with("hello-p3"));

        let deadline = Instant::now() + Duration::from_secs(5);
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-TERM", &child_h1.id().to_string()])
                .status();
            let status = child_h1.wait().expect("wait child_h1");
            assert!(status.success() && Instant::now() < deadline);
        }
        #[cfg(not(unix))]
        {
            let _ = deadline;
            let _ = child_h1.kill();
            let _ = child_h1.wait();
        }
    }
}

#[test]
fn h2_expect_100_continue_413_417_and_cancelled_request_metrics() {
    use wtime_component_host::http2::{
        DataFrame, Frame, H2ErrorCode, HTTP2_PREFACE, HeadersFrame, HpackDecoder, HpackEncoder,
        RstStreamFrame, SettingsFrame, encode_frame, parse_frame,
    };

    let engine = Engine::default();
    let comp = NativeComponent::from_bytes(&engine, &build_p2_streaming_and_echo_component(300))
        .expect("compile P2 streaming component");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind h2c expect server");
    let addr = listener.local_addr().unwrap();
    let shutdown = Arc::new(AtomicBool::new(false));
    let metrics: Arc<Mutex<Vec<HttpRequestMetrics>>> = Arc::new(Mutex::new(Vec::new()));
    let metrics_cb = Arc::clone(&metrics);

    let mut cfg = HttpServerConfig {
        workers: 1,
        shutdown: Some(Arc::clone(&shutdown)),
        shutdown_timeout: Duration::from_secs(2),
        on_request: Some(Arc::new(move |m: &HttpRequestMetrics| {
            metrics_cb.lock().unwrap().push(m.clone());
        })),
        ..HttpServerConfig::default()
    };
    cfg.wasi_config.max_http_body_bytes = 32;

    let srv_engine = engine.clone();
    let srv_comp = comp.clone();
    let srv = thread::spawn(move || {
        serve_wasi_http_fallible(&srv_engine, &srv_comp, listener, cfg, || {
            Ok(WasiHostCtxBuilder::new().build())
        })
    });

    let write_frame = |tcp: &mut TcpStream, frame: &Frame| {
        let mut buf = Vec::new();
        encode_frame(frame, &mut buf);
        tcp.write_all(&buf).unwrap();
    };
    let find_raw = |hdrs: &[(Vec<u8>, Vec<u8>)], name: &[u8]| -> Option<Vec<u8>> {
        hdrs.iter()
            .find(|(k, _)| k.as_slice() == name)
            .map(|(_, v)| v.clone())
    };

    // 1. Raw h2c client: verify `Expect: 100-continue` elicits an interim `:status = 100`
    //    HEADERS frame BEFORE sending request DATA, then send DATA and verify final `200`,
    //    plus verify `RST_STREAM(CANCEL)` still records metrics via `RequestMetricsGuard`.
    {
        let mut tcp = TcpStream::connect(addr).expect("connect raw h2c");
        tcp.set_nodelay(true).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        tcp.write_all(HTTP2_PREFACE).unwrap();
        write_frame(
            &mut tcp,
            &Frame::Settings(SettingsFrame {
                ack: false,
                entries: Vec::new(),
            }),
        );

        let mut enc = HpackEncoder::new(4096);
        let mut dec = HpackDecoder::new(4096, 16_384);
        let auth = format!("127.0.0.1:{}", addr.port());

        // Stream 1: POST /echo with `expect: 100-continue` and `content-length: 5` (no DATA yet!)
        let block1 = enc.encode(&[
            (b":method", b"POST"),
            (b":scheme", b"http"),
            (b":authority", auth.as_bytes()),
            (b":path", b"/echo"),
            (b"expect", b"100-continue"),
            (b"content-length", b"5"),
        ]);
        write_frame(
            &mut tcp,
            &Frame::Headers(HeadersFrame {
                stream_id: 1,
                end_stream: false,
                end_headers: true,
                priority: None,
                header_block_fragment: block1,
            }),
        );
        tcp.flush().unwrap();

        let mut rx_buf = Vec::new();
        let mut got_100 = false;
        let mut tmp = [0u8; 4096];
        while !got_100 {
            let n = tcp.read(&mut tmp).expect("read 100 continue");
            assert!(n > 0, "unexpected EOF waiting for 100 Continue");
            rx_buf.extend_from_slice(&tmp[..n]);
            while let Some((frame, consumed)) = parse_frame(&rx_buf, 16_384).expect("parse frame") {
                rx_buf.drain(..consumed);
                if let Frame::Settings(ref s) = frame
                    && !s.ack
                {
                    write_frame(
                        &mut tcp,
                        &Frame::Settings(SettingsFrame {
                            ack: true,
                            entries: Vec::new(),
                        }),
                    );
                    tcp.flush().unwrap();
                } else if let Frame::Headers(hf) = frame
                    && hf.stream_id == 1
                {
                    let hdrs = dec
                        .decode_block(&hf.header_block_fragment)
                        .expect("decode 100 headers");
                    assert_eq!(
                        find_raw(&hdrs, b":status").as_deref(),
                        Some(b"100".as_slice())
                    );
                    assert!(!hf.end_stream, "100 Continue must not set END_STREAM");
                    got_100 = true;
                }
            }
        }

        // Now send the request body DATA(END_STREAM) on stream 1 and also open stream 3
        // (`GET /stream`) and immediately cancel it with `RST_STREAM(CANCEL)` to verify
        // `RequestMetricsGuard` still records metrics for cancelled requests!
        write_frame(
            &mut tcp,
            &Frame::Data(DataFrame {
                stream_id: 1,
                end_stream: true,
                data: b"hello".to_vec(),
                flow_controlled_len: 5,
            }),
        );

        let block3 = enc.encode(&[
            (b":method", b"GET"),
            (b":scheme", b"http"),
            (b":authority", auth.as_bytes()),
            (b":path", b"/sse"),
        ]);
        write_frame(
            &mut tcp,
            &Frame::Headers(HeadersFrame {
                stream_id: 3,
                end_stream: true,
                end_headers: true,
                priority: None,
                header_block_fragment: block3,
            }),
        );
        tcp.flush().unwrap();

        // Wait briefly so stream 3 enters its 300ms async sleep, then cancel stream 3!
        thread::sleep(Duration::from_millis(40));
        write_frame(
            &mut tcp,
            &Frame::RstStream(RstStreamFrame {
                stream_id: 3,
                error_code: H2ErrorCode::Cancel,
            }),
        );

        // Also send stream 5 (`GET /instant-cancel`) + `RST_STREAM(CANCEL)` back-to-back in a
        // single write so even an unpolled cancelled stream emits metrics via `RequestMetricsGuard`.
        let block5 = enc.encode(&[
            (b":method", b"GET"),
            (b":scheme", b"http"),
            (b":authority", auth.as_bytes()),
            (b":path", b"/instant-cancel"),
        ]);
        let mut burst = Vec::new();
        encode_frame(
            &Frame::Headers(HeadersFrame {
                stream_id: 5,
                end_stream: true,
                end_headers: true,
                priority: None,
                header_block_fragment: block5,
            }),
            &mut burst,
        );
        encode_frame(
            &Frame::RstStream(RstStreamFrame {
                stream_id: 5,
                error_code: H2ErrorCode::Cancel,
            }),
            &mut burst,
        );
        tcp.write_all(&burst).unwrap();
        tcp.flush().unwrap();

        // Drain stream 1's final 200 response + body.
        let mut s1_status = None;
        let mut s1_body = Vec::new();
        let mut s1_done = false;
        while !s1_done {
            let n = tcp.read(&mut tmp).expect("read stream 1 response");
            assert!(n > 0, "unexpected EOF waiting for stream 1 final response");
            rx_buf.extend_from_slice(&tmp[..n]);
            while let Some((frame, consumed)) = parse_frame(&rx_buf, 16_384).expect("parse frame") {
                rx_buf.drain(..consumed);
                match frame {
                    Frame::Headers(hf) if hf.stream_id == 1 => {
                        let hdrs = dec
                            .decode_block(&hf.header_block_fragment)
                            .expect("decode 200 headers");
                        s1_status = find_raw(&hdrs, b":status");
                        if hf.end_stream {
                            s1_done = true;
                        }
                    }
                    Frame::Data(df) if df.stream_id == 1 => {
                        s1_body.extend_from_slice(&df.data);
                        if df.end_stream {
                            s1_done = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(s1_status.as_deref(), Some(b"200".as_slice()));
        assert_eq!(s1_body, b"http|/echo|hello|tr=0");
    }

    // 2. Verify `413` on oversized `content-length` with `expect: 100-continue` AND `417` on
    //    unsupported `expect` token via `H2ClientConn`.
    {
        let tcp = TcpStream::connect(addr).expect("connect h2 client");
        let client = H2ClientConn::from_transport(
            H2Transport::plain(tcp).expect("plain"),
            H2Config::default(),
        );
        let rt = AsyncComponentRuntime::new();
        rt.block_on(async {
            let mut req_413 =
                H2RequestHead::post("http", format!("127.0.0.1:{}", addr.port()), "/echo");
            req_413.headers = vec![
                H2Header::new("expect", b"100-continue".to_vec()),
                H2Header::new("content-length", b"128".to_vec()),
            ];
            let (head_413, mut body_413) = client
                .send_request(req_413, vec![b'x'; 128])
                .await
                .expect("413 response");
            assert_eq!(head_413.status, 413);
            let _ = body_413.collect_all().await;

            let mut req_417 =
                H2RequestHead::post("http", format!("127.0.0.1:{}", addr.port()), "/echo");
            req_417.headers = vec![H2Header::new("expect", b"bogus-expect".to_vec())];
            let (head_417, mut body_417) = client
                .send_request(req_417, Vec::new())
                .await
                .expect("417 response");
            assert_eq!(head_417.status, 417);
            let _ = body_417.collect_all().await;
        });
    }

    shutdown.store(true, Ordering::Release);
    srv.join().expect("server join").expect("server ok");

    // Verify all requests — including both mid-flight cancelled `/sse` and same-packet cancelled
    // `/instant-cancel` — emitted metrics!
    let rec = metrics.lock().unwrap();
    assert!(
        rec.iter()
            .any(|m| m.path == "/sse" && m.protocol == "HTTP/2" && m.error.is_some()),
        "expected RequestMetricsGuard to emit metric for cancelled HTTP/2 /sse request; got: {rec:?}"
    );
    assert!(
        rec.iter()
            .any(|m| m.path == "/instant-cancel" && m.protocol == "HTTP/2" && m.error.is_some()),
        "expected RequestMetricsGuard to emit metric for back-to-back cancelled /instant-cancel; got: {rec:?}"
    );
    assert!(
        rec.iter()
            .any(|m| m.status == 413 && m.protocol == "HTTP/2"),
        "expected 413 metric; got: {rec:?}"
    );
    assert!(
        rec.iter()
            .any(|m| m.status == 417 && m.protocol == "HTTP/2"),
        "expected 417 metric; got: {rec:?}"
    );
}
