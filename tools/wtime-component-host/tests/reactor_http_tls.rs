#![forbid(unsafe_code)]
//! Integration tests for:
//! 1. High-concurrency `OsReactor` + binary-heap timer wheel multiplexing 64+ WASI P2 timer and
//!    TCP loopback echo components on a single `AsyncComponentRuntime` thread in sub-50ms.
//! 2. Non-blocking reactor-driven `serve_wasi_http` with HTTP/1.1 Keep-Alive (sequential GET,
//!    POST with body, chunked POST with trailers, `Connection: close`, concurrent clients, and
//!    `max_requests_per_connection`) plus outbound HTTP/1.1 Keep-Alive connection pool reuse and
//!    stale-connection retry.
//! 3. End-to-end opt-in TLS 1.3 HTTPS (`--features tls`) over in-process `rustls::ServerConnection`
//!    with dynamic `rcgen` X.509 certificates, TLS Keep-Alive reuse, custom CA trust, untrusted CA
//!    rejection, hostname mismatch rejection, and plaintext-on-HTTPS protocol error mapping.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{Config, Engine, Store};
use wtime_component_host::{
    AsyncComponentRuntime, COMPONENT_HEADER, CORE_WASM_HEADER, ComponentVal, HttpServerConfig,
    NativeComponent, NativeComponentLinker, WASI_CLOCKS_MONOTONIC, WASI_HTTP_INCOMING_HANDLER,
    WASI_HTTP_OUTGOING_HANDLER, WASI_HTTP_TYPES, WASI_IO_POLL, WASI_IO_STREAMS,
    WASI_SOCKETS_INSTANCE_NETWORK, WASI_SOCKETS_TCP, WASI_SOCKETS_TCP_CREATE_SOCKET,
    WASI_SOCKETS_UDP, WASI_SOCKETS_UDP_CREATE_SOCKET, WasiHostCtx, WasiHostCtxBuilder,
    WasiNetPolicy, WasiP2Config, add_wasi_p2_with_config_async_to_linker,
    add_wasi_p2_with_config_to_linker, serve_wasi_http,
};
use wtime_wasi_host::{OsReactor, ReactorInterest, ReactorToken};

// =============================================================================
// Minimal Zero-Dep Component & Core Wasm Builders
// =============================================================================

const CORE_I32: u8 = 0x7f;
const CORE_I64: u8 = 0x7e;

fn push_leb_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

fn push_leb_i32(out: &mut Vec<u8>, mut v: i32) {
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
    push_leb_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_leb_u32(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

fn push_i32_const(b: &mut Vec<u8>, v: i32) {
    b.push(0x41);
    push_leb_i32(b, v);
}

fn push_i64_const(b: &mut Vec<u8>, v: i64) {
    b.push(0x42);
    push_s33(b, v);
}

fn push_local_get(b: &mut Vec<u8>, idx: u32) {
    b.push(0x20);
    push_leb_u32(b, idx);
}

fn push_local_set(b: &mut Vec<u8>, idx: u32) {
    b.push(0x21);
    push_leb_u32(b, idx);
}

fn push_global_get(b: &mut Vec<u8>, idx: u32) {
    b.push(0x23);
    push_leb_u32(b, idx);
}

fn push_global_set(b: &mut Vec<u8>, idx: u32) {
    b.push(0x24);
    push_leb_u32(b, idx);
}

fn push_call(b: &mut Vec<u8>, idx: u32) {
    b.push(0x10);
    push_leb_u32(b, idx);
}

fn push_i32_load(b: &mut Vec<u8>, offset: u32) {
    b.push(0x28);
    b.push(2);
    push_leb_u32(b, offset);
}

fn push_i32_load8_u(b: &mut Vec<u8>, offset: u32) {
    b.push(0x2d);
    b.push(0);
    push_leb_u32(b, offset);
}

fn push_i32_store8(b: &mut Vec<u8>, offset: u32) {
    b.push(0x3a);
    b.push(0);
    push_leb_u32(b, offset);
}

#[derive(Clone, Copy)]
enum CoreImportKind {
    Func(u32),
    Memory(u32),
}

type CoreFuncDef = (u32, Vec<(u32, u8)>, Vec<u8>);

struct CoreMod {
    types: Vec<(Vec<u8>, Vec<u8>)>,
    imports: Vec<(String, String, CoreImportKind)>,
    funcs: Vec<CoreFuncDef>,
    memories: Vec<u32>,
    globals: Vec<(u8, bool, i32)>,
    exports: Vec<(String, u8, u32)>,
    data: Vec<(u32, Vec<u8>)>,
}

impl CoreMod {
    fn new() -> Self {
        Self {
            types: Vec::new(),
            imports: Vec::new(),
            funcs: Vec::new(),
            memories: Vec::new(),
            globals: Vec::new(),
            exports: Vec::new(),
            data: Vec::new(),
        }
    }

    fn ty(&mut self, params: &[u8], results: &[u8]) -> u32 {
        let idx = self.types.len() as u32;
        self.types.push((params.to_vec(), results.to_vec()));
        idx
    }

    fn import_func(&mut self, module: &str, name: &str, ty_idx: u32) -> u32 {
        let idx = self
            .imports
            .iter()
            .filter(|(_, _, k)| matches!(k, CoreImportKind::Func(_)))
            .count() as u32;
        self.imports
            .push((module.into(), name.into(), CoreImportKind::Func(ty_idx)));
        idx
    }

    fn import_memory(&mut self, module: &str, name: &str, min_pages: u32) {
        self.imports.push((
            module.into(),
            name.into(),
            CoreImportKind::Memory(min_pages),
        ));
    }

    fn memory(&mut self, min_pages: u32) {
        self.memories.push(min_pages);
    }

    fn global_i32(&mut self, mutable: bool, init: i32) -> u32 {
        let idx = self.globals.len() as u32;
        self.globals.push((CORE_I32, mutable, init));
        idx
    }

    fn func(&mut self, ty_idx: u32, locals: &[(u32, u8)], body: Vec<u8>) -> u32 {
        let num_imp = self
            .imports
            .iter()
            .filter(|(_, _, k)| matches!(k, CoreImportKind::Func(_)))
            .count() as u32;
        let idx = num_imp + self.funcs.len() as u32;
        self.funcs.push((ty_idx, locals.to_vec(), body));
        idx
    }

    fn export_func(&mut self, name: &str, idx: u32) {
        self.exports.push((name.into(), 0x00, idx));
    }

    fn export_memory(&mut self, name: &str) {
        self.exports.push((name.into(), 0x02, 0));
    }

    fn data(&mut self, offset: u32, bytes: &[u8]) {
        self.data.push((offset, bytes.to_vec()));
    }

    fn add_bump_realloc(&mut self, start_offset: i32) {
        let g = self.global_i32(true, start_offset);
        let ty = self.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
        let mut b = Vec::new();
        push_global_get(&mut b, g);
        push_local_get(&mut b, 2);
        push_i32_const(&mut b, 1);
        b.push(0x6b); // i32.sub
        b.push(0x6a); // i32.add
        push_i32_const(&mut b, 0);
        push_local_get(&mut b, 2);
        b.push(0x6b); // i32.sub
        b.push(0x71); // i32.and
        push_local_set(&mut b, 4);
        push_local_get(&mut b, 4);
        push_local_get(&mut b, 3);
        b.push(0x6a); // i32.add
        push_global_set(&mut b, g);
        push_local_get(&mut b, 4);
        b.push(0x0b);
        let f = self.func(ty, &[(1, CORE_I32)], b);
        self.export_func("cabi_realloc", f);
    }

    fn finish(&self) -> Vec<u8> {
        let mut out = CORE_WASM_HEADER.to_vec();
        if !self.types.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.types.len() as u32);
            for (p, r) in &self.types {
                s.push(0x60);
                push_leb_u32(&mut s, p.len() as u32);
                s.extend_from_slice(p);
                push_leb_u32(&mut s, r.len() as u32);
                s.extend_from_slice(r);
            }
            push_section(&mut out, 1, &s);
        }
        if !self.imports.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.imports.len() as u32);
            for (m, n, kind) in &self.imports {
                push_str(&mut s, m);
                push_str(&mut s, n);
                match *kind {
                    CoreImportKind::Func(t) => {
                        s.push(0x00);
                        push_leb_u32(&mut s, t);
                    }
                    CoreImportKind::Memory(min_pages) => {
                        s.push(0x02);
                        s.push(0x00);
                        push_leb_u32(&mut s, min_pages);
                    }
                }
            }
            push_section(&mut out, 2, &s);
        }
        if !self.funcs.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.funcs.len() as u32);
            for (ty_idx, _, _) in &self.funcs {
                push_leb_u32(&mut s, *ty_idx);
            }
            push_section(&mut out, 3, &s);
        }
        if !self.memories.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.memories.len() as u32);
            for &min_pages in &self.memories {
                s.push(0x00);
                push_leb_u32(&mut s, min_pages);
            }
            push_section(&mut out, 5, &s);
        }
        if !self.globals.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.globals.len() as u32);
            for &(vt, mut_, init) in &self.globals {
                s.push(vt);
                s.push(u8::from(mut_));
                push_i32_const(&mut s, init);
                s.push(0x0b);
            }
            push_section(&mut out, 6, &s);
        }
        if !self.exports.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.exports.len() as u32);
            for (name, kind, idx) in &self.exports {
                push_str(&mut s, name);
                s.push(*kind);
                push_leb_u32(&mut s, *idx);
            }
            push_section(&mut out, 7, &s);
        }
        if !self.funcs.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.funcs.len() as u32);
            for (_, locals, body) in &self.funcs {
                let mut fb = Vec::new();
                push_leb_u32(&mut fb, locals.len() as u32);
                for &(cnt, vt) in locals {
                    push_leb_u32(&mut fb, cnt);
                    fb.push(vt);
                }
                fb.extend_from_slice(body);
                push_leb_u32(&mut s, fb.len() as u32);
                s.extend_from_slice(&fb);
            }
            push_section(&mut out, 10, &s);
        }
        if !self.data.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.data.len() as u32);
            for (offset, bytes) in &self.data {
                s.push(0x00);
                push_i32_const(&mut s, *offset as i32);
                s.push(0x0b);
                push_leb_u32(&mut s, bytes.len() as u32);
                s.extend_from_slice(bytes);
            }
            push_section(&mut out, 11, &s);
        }
        out
    }
}

#[derive(Clone, Copy)]
enum ValTypeEnc {
    Idx(u32),
}

impl ValTypeEnc {
    fn encode(&self, out: &mut Vec<u8>) {
        match *self {
            Self::Idx(i) => push_s33(out, i as i64),
        }
    }
}

#[derive(Clone, Copy)]
enum CanonOptEnc {
    Utf8,
    Memory(u32),
    Realloc(u32),
}

impl CanonOptEnc {
    fn encode(&self, out: &mut Vec<u8>) {
        match *self {
            Self::Utf8 => out.push(0x00),
            Self::Memory(m) => {
                out.push(0x03);
                push_leb_u32(out, m);
            }
            Self::Realloc(r) => {
                out.push(0x04);
                push_leb_u32(out, r);
            }
        }
    }
}

struct CompBuilder {
    bytes: Vec<u8>,
    core_modules: u32,
    core_instances: u32,
    core_funcs: u32,
    core_mems: u32,
    instances: u32,
    types: u32,
    funcs: u32,
}

impl CompBuilder {
    fn new() -> Self {
        Self {
            bytes: COMPONENT_HEADER.to_vec(),
            core_modules: 0,
            core_instances: 0,
            core_funcs: 0,
            core_mems: 0,
            instances: 0,
            types: 0,
            funcs: 0,
        }
    }

    fn finish(self) -> Vec<u8> {
        self.bytes
    }

    fn core_module(&mut self, wasm: &[u8]) -> u32 {
        push_section(&mut self.bytes, 1, wasm);
        let idx = self.core_modules;
        self.core_modules += 1;
        idx
    }

    fn instantiate_core(&mut self, module_idx: u32, args: &[(&str, u32)]) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        push_leb_u32(&mut s, module_idx);
        push_leb_u32(&mut s, args.len() as u32);
        for (name, inst_idx) in args {
            push_str(&mut s, name);
            s.push(0x12);
            push_leb_u32(&mut s, *inst_idx);
        }
        push_section(&mut self.bytes, 2, &s);
        let idx = self.core_instances;
        self.core_instances += 1;
        idx
    }

    fn core_instance_from_exports(&mut self, items: &[(&str, u8, u32)]) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x01);
        push_leb_u32(&mut s, items.len() as u32);
        for (name, sort, idx) in items {
            push_str(&mut s, name);
            s.push(*sort);
            push_leb_u32(&mut s, *idx);
        }
        push_section(&mut self.bytes, 2, &s);
        let idx = self.core_instances;
        self.core_instances += 1;
        idx
    }

    fn instance_from_exports(&mut self, items: &[(&str, u8, u32)]) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x01);
        push_leb_u32(&mut s, items.len() as u32);
        for (name, sort, idx) in items {
            s.push(0x00);
            push_str(&mut s, name);
            s.push(*sort);
            push_leb_u32(&mut s, *idx);
        }
        push_section(&mut self.bytes, 5, &s);
        let idx = self.instances;
        self.instances += 1;
        idx
    }

    fn alias_core_func(&mut self, ci: u32, name: &str) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        s.push(0x00);
        s.push(0x01);
        push_leb_u32(&mut s, ci);
        push_str(&mut s, name);
        push_section(&mut self.bytes, 6, &s);
        let idx = self.core_funcs;
        self.core_funcs += 1;
        idx
    }

    fn alias_core_memory(&mut self, ci: u32, name: &str) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        s.push(0x02);
        s.push(0x01);
        push_leb_u32(&mut s, ci);
        push_str(&mut s, name);
        push_section(&mut self.bytes, 6, &s);
        let idx = self.core_mems;
        self.core_mems += 1;
        idx
    }

    fn alias_instance_func(&mut self, inst: u32, name: &str) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x01);
        s.push(0x00);
        push_leb_u32(&mut s, inst);
        push_str(&mut s, name);
        push_section(&mut self.bytes, 6, &s);
        let idx = self.funcs;
        self.funcs += 1;
        idx
    }

    fn alias_instance_type(&mut self, inst: u32, name: &str) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x03);
        s.push(0x00);
        push_leb_u32(&mut s, inst);
        push_str(&mut s, name);
        push_section(&mut self.bytes, 6, &s);
        let idx = self.types;
        self.types += 1;
        idx
    }

    fn empty_instance_type(&mut self) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x42);
        push_leb_u32(&mut s, 0);
        push_section(&mut self.bytes, 7, &s);
        let idx = self.types;
        self.types += 1;
        idx
    }

    fn instance_type_with_resources(&mut self, resource_names: &[&str]) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x42);
        push_leb_u32(&mut s, resource_names.len() as u32);
        for name in resource_names {
            s.push(0x04);
            s.push(0x00);
            push_str(&mut s, name);
            s.push(0x03);
            s.push(0x01);
        }
        push_section(&mut self.bytes, 7, &s);
        let idx = self.types;
        self.types += 1;
        idx
    }

    fn own_type(&mut self, resource_ty: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x69);
        push_leb_u32(&mut s, resource_ty);
        push_section(&mut self.bytes, 7, &s);
        let idx = self.types;
        self.types += 1;
        idx
    }

    fn func_type(&mut self, params: &[(&str, ValTypeEnc)], result: Option<ValTypeEnc>) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x40);
        push_leb_u32(&mut s, params.len() as u32);
        for (name, ty) in params {
            push_str(&mut s, name);
            ty.encode(&mut s);
        }
        match result {
            Some(r) => {
                s.push(0x00);
                r.encode(&mut s);
            }
            None => {
                s.push(0x01);
                s.push(0x00);
            }
        }
        push_section(&mut self.bytes, 7, &s);
        let idx = self.types;
        self.types += 1;
        idx
    }

    fn canon_lift(&mut self, core_func: u32, opts: &[CanonOptEnc], ty_idx: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        s.push(0x00);
        push_leb_u32(&mut s, core_func);
        push_leb_u32(&mut s, opts.len() as u32);
        for o in opts {
            o.encode(&mut s);
        }
        push_leb_u32(&mut s, ty_idx);
        push_section(&mut self.bytes, 8, &s);
        let idx = self.funcs;
        self.funcs += 1;
        idx
    }

    fn canon_lower(&mut self, comp_func: u32, opts: &[CanonOptEnc]) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x01);
        s.push(0x00);
        push_leb_u32(&mut s, comp_func);
        push_leb_u32(&mut s, opts.len() as u32);
        for o in opts {
            o.encode(&mut s);
        }
        push_section(&mut self.bytes, 8, &s);
        let idx = self.core_funcs;
        self.core_funcs += 1;
        idx
    }

    fn lower_iface(&mut self, inst: u32, name: &str, opts: &[CanonOptEnc]) -> u32 {
        let f = self.alias_instance_func(inst, name);
        self.canon_lower(f, opts)
    }

    fn import_interface(&mut self, iface: &str, inst_ty: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x01);
        push_str(&mut s, iface);
        s.push(0x05);
        push_leb_u32(&mut s, inst_ty);
        push_section(&mut self.bytes, 10, &s);
        let idx = self.instances;
        self.instances += 1;
        idx
    }

    fn export_interface(&mut self, iface: &str, inst_idx: u32) {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x01);
        push_str(&mut s, iface);
        s.push(0x05);
        push_leb_u32(&mut s, inst_idx);
        s.push(0x00);
        push_section(&mut self.bytes, 11, &s);
        self.instances += 1;
    }
}

fn build_wasi_passthrough_component(interfaces: &[&str]) -> Vec<u8> {
    let mut cb = CompBuilder::new();
    let empty = cb.empty_instance_type();
    for &iface in interfaces {
        let inst = cb.import_interface(iface, empty);
        cb.export_interface(iface, inst);
    }
    cb.finish()
}

fn ipv4_val(a: u8, b: u8, c: u8, d: u8, port: u16) -> ComponentVal {
    ComponentVal::variant(
        0,
        "ipv4",
        Some(ComponentVal::Record(vec![
            ("port".into(), ComponentVal::U16(port)),
            (
                "address".into(),
                ComponentVal::Tuple(vec![
                    ComponentVal::U8(a),
                    ComponentVal::U8(b),
                    ComponentVal::U8(c),
                    ComponentVal::U8(d),
                ]),
            ),
        ])),
    )
}

/// Builds a real AOT `wasi:http/incoming-handler@0.2.0` component that:
/// - Reads `incoming-request.path-with-query`
/// - Consumes the full incoming request body via `incoming-body.stream` + `blocking-read`
/// - Finishes `incoming-body` and inspects `future-trailers.get` (`tr=1` if trailers present, else `tr=0`)
/// - Responds `200 OK` with header `x-keep-alive: yes` and body `<path>|<body>|tr=<0|1>`
fn build_keep_alive_echo_handler_component() -> Vec<u8> {
    let mut m = CoreMod::new();
    m.import_memory("env", "memory", 4);

    // Static strings in low memory:
    // 100: "x-keep-alive" (12)
    // 120: "yes" (3)
    // 140: "|tr=" (4)
    m.data(100, b"x-keep-alive");
    m.data(120, b"yes");
    m.data(140, b"|tr=");

    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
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

    let imp_req_path = m.import_func("http", "req-path", ty_i32_i32_void);
    let imp_req_consume = m.import_func("http", "req-consume", ty_i32_i32_void);
    let imp_in_stream = m.import_func("http", "in-stream", ty_i32_i32_void);
    let imp_in_finish = m.import_func("http", "in-finish", ty_i32_i32);
    let imp_tr_get = m.import_func("http", "tr-get", ty_i32_i32_void);
    let imp_fields_new = m.import_func("http", "fields-new", ty_void_i32);
    let imp_fields_append = m.import_func("http", "fields-append", ty_fields_app);
    let imp_resp_new = m.import_func("http", "resp-new", ty_i32_i32);
    let imp_resp_status = m.import_func("http", "resp-set-status", ty_i32_i32_i32);
    let imp_resp_body = m.import_func("http", "resp-body", ty_i32_i32_void);
    let imp_out_write = m.import_func("http", "out-body-write", ty_i32_i32_void);
    let imp_out_finish = m.import_func("http", "out-body-finish", ty_out_fin);
    let imp_out_set = m.import_func("http", "outparam-set", ty_out_set);
    let imp_bread = m.import_func("streams", "blocking-read", ty_i32_i64_i32_void);
    let imp_bwrite = m.import_func("streams", "blocking-write", ty_bwrite);

    // Helper: memcpy(dst: i32, src: i32, len: i32)
    let ty_copy = m.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let mut cb_copy = Vec::new();
    // local 3 = i
    push_i32_const(&mut cb_copy, 0);
    push_local_set(&mut cb_copy, 3);
    cb_copy.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block { loop {
    push_local_get(&mut cb_copy, 3);
    push_local_get(&mut cb_copy, 2);
    cb_copy.extend_from_slice(&[0x4f, 0x0d, 0x01]); // i32.ge_u; br_if 1 (break)
    push_local_get(&mut cb_copy, 0);
    push_local_get(&mut cb_copy, 3);
    cb_copy.push(0x6a); // dst + i
    push_local_get(&mut cb_copy, 1);
    push_local_get(&mut cb_copy, 3);
    cb_copy.push(0x6a); // src + i
    push_i32_load8_u(&mut cb_copy, 0);
    push_i32_store8(&mut cb_copy, 0);
    push_local_get(&mut cb_copy, 3);
    push_i32_const(&mut cb_copy, 1);
    cb_copy.push(0x6a);
    push_local_set(&mut cb_copy, 3);
    cb_copy.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b, 0x0b]); // br 0 } } end
    let f_copy = m.func(ty_copy, &[(1, CORE_I32)], cb_copy);

    // handle(req: i32 [0], outparam: i32 [1])
    // locals:
    // 2: path_ptr, 3: path_len
    // 4: in_body_h, 5: in_stream_h
    // 6: out_pos (cursor in output scratch buffer at 4096)
    // 7: has_tr (0 or 1)
    // 8: fields_h, 9: resp_h, 10: out_body_h, 11: out_stream_h
    let mut b = Vec::new();
    push_i32_const(&mut b, 4096);
    push_local_set(&mut b, 6);

    // 1. path-with-query(req, 1000) -> ptr @ 1004, len @ 1008
    push_local_get(&mut b, 0);
    push_i32_const(&mut b, 1000);
    push_call(&mut b, imp_req_path);
    push_i32_const(&mut b, 1000);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 2);
    push_i32_const(&mut b, 1000);
    push_i32_load(&mut b, 8);
    push_local_set(&mut b, 3);

    // Copy path into output buffer at out_pos
    push_local_get(&mut b, 6);
    push_local_get(&mut b, 2);
    push_local_get(&mut b, 3);
    push_call(&mut b, f_copy);
    push_local_get(&mut b, 6);
    push_local_get(&mut b, 3);
    b.push(0x6a);
    push_local_set(&mut b, 6);

    // Append '|' (124)
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 124);
    push_i32_store8(&mut b, 0);
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 1);
    b.push(0x6a);
    push_local_set(&mut b, 6);

    // 2. incoming-request.consume(req, 1100) -> in_body_h @ 1104
    push_local_get(&mut b, 0);
    push_i32_const(&mut b, 1100);
    push_call(&mut b, imp_req_consume);
    push_i32_const(&mut b, 1100);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 4);

    // 3. incoming-body.stream(in_body_h, 1120) -> in_stream_h @ 1124
    push_local_get(&mut b, 4);
    push_i32_const(&mut b, 1120);
    push_call(&mut b, imp_in_stream);
    push_i32_const(&mut b, 1120);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 5);

    // 4. Loop blocking-read(in_stream_h, 4096, 1140) until Err (tag != 0)
    b.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block { loop {
    push_local_get(&mut b, 5);
    push_i64_const(&mut b, 4096);
    push_i32_const(&mut b, 1140);
    push_call(&mut b, imp_bread);
    push_i32_const(&mut b, 1140);
    push_i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x0d, 0x01]); // br_if 1 (EOF/closed)
    // Copy chunk (ptr @ 1144, len @ 1148) into output buffer
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 1140);
    push_i32_load(&mut b, 4);
    push_i32_const(&mut b, 1140);
    push_i32_load(&mut b, 8);
    push_call(&mut b, f_copy);
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 1140);
    push_i32_load(&mut b, 8);
    b.push(0x6a);
    push_local_set(&mut b, 6);
    b.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b]); // br 0 } }

    // 5. incoming-body.finish(in_body_h) -> future-trailers -> get(ft, 1200)
    push_local_get(&mut b, 4);
    push_call(&mut b, imp_in_finish);
    push_i32_const(&mut b, 1200);
    push_call(&mut b, imp_tr_get);
    // Trailers presence tag @ 1224 (option<fields> disc: 1=Some, 0=None)
    push_i32_const(&mut b, 1200);
    push_i32_load8_u(&mut b, 24);
    push_local_set(&mut b, 7);

    // Append "|tr=" + ('0' + has_tr)
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 140);
    push_i32_const(&mut b, 4);
    push_call(&mut b, f_copy);
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 4);
    b.push(0x6a);
    push_local_set(&mut b, 6);

    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 48); // '0'
    push_local_get(&mut b, 7);
    b.push(0x6a);
    push_i32_store8(&mut b, 0);
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 1);
    b.push(0x6a);
    push_local_set(&mut b, 6);

    // 6. Construct response headers: fields.new() + append("x-keep-alive", "yes")
    push_call(&mut b, imp_fields_new);
    push_local_set(&mut b, 8);
    push_local_get(&mut b, 8);
    push_i32_const(&mut b, 100);
    push_i32_const(&mut b, 12);
    push_i32_const(&mut b, 120);
    push_i32_const(&mut b, 3);
    push_i32_const(&mut b, 1300);
    push_call(&mut b, imp_fields_append);

    // 7. outgoing-response(fields_h), status = 200
    push_local_get(&mut b, 8);
    push_call(&mut b, imp_resp_new);
    push_local_set(&mut b, 9);
    push_local_get(&mut b, 9);
    push_i32_const(&mut b, 200);
    push_call(&mut b, imp_resp_status);
    b.push(0x1a);

    // 8. outgoing-response.body -> write -> blocking-write-and-flush -> finish(None)
    push_local_get(&mut b, 9);
    push_i32_const(&mut b, 1320);
    push_call(&mut b, imp_resp_body);
    push_i32_const(&mut b, 1320);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 10);

    push_local_get(&mut b, 10);
    push_i32_const(&mut b, 1340);
    push_call(&mut b, imp_out_write);
    push_i32_const(&mut b, 1340);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 11);

    push_local_get(&mut b, 11);
    push_i32_const(&mut b, 4096);
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 4096);
    b.push(0x6b); // out_len = out_pos - 4096
    push_i32_const(&mut b, 1360);
    push_call(&mut b, imp_bwrite);

    push_local_get(&mut b, 10);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 1384);
    push_call(&mut b, imp_out_finish);

    // 9. response-outparam.set(outparam, Ok(resp_h))
    push_local_get(&mut b, 1);
    push_i32_const(&mut b, 0);
    push_local_get(&mut b, 9);
    push_i32_const(&mut b, 0);
    push_i64_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_call(&mut b, imp_out_set);
    b.push(0x0b);

    let f_handle = m.func(ty_i32_i32_void, &[(10, CORE_I32)], b);
    m.export_func("handle", f_handle);

    let mut cb = CompBuilder::new();
    let empty = cb.empty_instance_type();
    let http_inst_ty = cb.instance_type_with_resources(&["incoming-request", "response-outparam"]);
    let i_http = cb.import_interface(WASI_HTTP_TYPES, http_inst_ty);
    let i_streams = cb.import_interface(WASI_IO_STREAMS, empty);
    let in_req_ty = cb.alias_instance_type(i_http, "incoming-request");
    let outparam_ty = cb.alias_instance_type(i_http, "response-outparam");
    let own_req = cb.own_type(in_req_ty);
    let own_out = cb.own_type(outparam_ty);

    let mut mem_mod = CoreMod::new();
    mem_mod.memory(4);
    mem_mod.export_memory("memory");
    mem_mod.add_bump_realloc(16_384);
    let cm_mem = cb.core_module(&mem_mod.finish());
    let ci_mem = cb.instantiate_core(cm_mem, &[]);
    let mem = cb.alias_core_memory(ci_mem, "memory");
    let realloc = cb.alias_core_func(ci_mem, "cabi_realloc");
    let opts = [
        CanonOptEnc::Utf8,
        CanonOptEnc::Memory(mem),
        CanonOptEnc::Realloc(realloc),
    ];

    let c_rpath = cb.lower_iface(i_http, "[method]incoming-request.path-with-query", &opts);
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

    let bag_env = cb.core_instance_from_exports(&[("memory", 0x02, mem)]);
    let bag_http = cb.core_instance_from_exports(&[
        ("req-path", 0x00, c_rpath),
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
    let cm_main = cb.core_module(&m.finish());
    let ci_main = cb.instantiate_core(
        cm_main,
        &[
            ("env", bag_env),
            ("http", bag_http),
            ("streams", bag_streams),
        ],
    );
    let cf_handle = cb.alias_core_func(ci_main, "handle");
    let t_handle = cb.func_type(
        &[
            ("request", ValTypeEnc::Idx(own_req)),
            ("response-out", ValTypeEnc::Idx(own_out)),
        ],
        None,
    );
    let lf_handle = cb.canon_lift(cf_handle, &[], t_handle);
    let handler_inst = cb.instance_from_exports(&[("handle", 0x01, lf_handle)]);
    cb.export_interface(WASI_HTTP_INCOMING_HANDLER, handler_inst);
    cb.finish()
}

type HttpCallOutcome = std::result::Result<(u16, Vec<u8>, Vec<(String, Vec<u8>)>), (u32, String)>;

/// Helper invoking an outbound HTTP/HTTPS request through a WASI P2 component instance.
fn invoke_wasi_http_request(
    store: &mut Store<WasiHostCtx>,
    inst: &wtime_component_host::NativeComponentInstance<WasiHostCtx>,
    method: &str,
    scheme: &str,
    authority: &str,
    path: &str,
    body: Option<&[u8]>,
) -> HttpCallOutcome {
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
        "HEAD" => ComponentVal::variant(1, "head", None),
        "POST" => ComponentVal::variant(2, "post", None),
        "PUT" => ComponentVal::variant(3, "put", None),
        "DELETE" => ComponentVal::variant(4, "delete", None),
        "CONNECT" => ComponentVal::variant(5, "connect", None),
        "OPTIONS" => ComponentVal::variant(6, "options", None),
        "TRACE" => ComponentVal::variant(7, "trace", None),
        "PATCH" => ComponentVal::variant(8, "patch", None),
        other => ComponentVal::variant(9, "other", Some(ComponentVal::String(other.to_owned()))),
    };
    inst.call_interface(
        &mut *store,
        WASI_HTTP_TYPES,
        "[method]outgoing-request.set-method",
        &[ComponentVal::Borrow(req_h), method_val],
    )
    .unwrap();
    let scheme_val = if scheme.eq_ignore_ascii_case("https") {
        ComponentVal::variant(1, "HTTPS", None)
    } else {
        ComponentVal::variant(0, "HTTP", None)
    };
    inst.call_interface(
        &mut *store,
        WASI_HTTP_TYPES,
        "[method]outgoing-request.set-scheme",
        &[ComponentVal::Borrow(req_h), ComponentVal::some(scheme_val)],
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
            other => panic!("expected incoming-response handle, got {other:?}"),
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
        panic!("expected incoming-body handle");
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
        panic!("expected input-stream handle");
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
            .unwrap();
        match r {
            Some(ComponentVal::Result(Ok(Some(b)))) => {
                resp_body.extend_from_slice(&b.as_bytes().unwrap());
            }
            _ => break,
        }
    }
    inst.drop_resource(&mut *store, st_h).unwrap();

    // Collect trailers via incoming-body.finish -> future-trailers.get
    let Some(ComponentVal::Own(ft_h)) = inst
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
    let ft_get = inst
        .call_interface(
            &mut *store,
            WASI_HTTP_TYPES,
            "[method]future-trailers.get",
            &[ComponentVal::Borrow(ft_h)],
        )
        .unwrap()
        .unwrap();
    inst.drop_resource(&mut *store, ft_h).unwrap();
    inst.drop_resource(&mut *store, resp_h).unwrap();

    let mut trailers = Vec::new();
    if let ComponentVal::Option(Some(o1)) = ft_get
        && let ComponentVal::Result(Ok(Some(o2))) = *o1
        && let ComponentVal::Result(Ok(Some(o3))) = *o2
        && let ComponentVal::Option(Some(fh_val)) = *o3
        && let ComponentVal::Own(tr_fields_h) = *fh_val
    {
        if let Some(ComponentVal::List(entries)) = inst
            .call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[method]fields.entries",
                &[ComponentVal::Borrow(tr_fields_h)],
            )
            .unwrap()
        {
            for e in entries {
                if let ComponentVal::Tuple(t) = e
                    && t.len() == 2
                    && let ComponentVal::String(k) = &t[0]
                    && let Ok(v) = t[1].as_bytes()
                {
                    trailers.push((k.clone(), v));
                }
            }
        }
        inst.drop_resource(&mut *store, tr_fields_h).unwrap();
    }

    Ok((status, resp_body, trailers))
}

/// Reads exactly one HTTP/1.1 response (headers + Content-Length body) from a persistent TCP
/// stream without closing or consuming bytes belonging to subsequent responses.
struct TestHttpClientConn {
    stream: TcpStream,
    buf: Vec<u8>,
    pos: usize,
}

impl TestHttpClientConn {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            buf: Vec::new(),
            pos: 0,
        }
    }

    fn avail(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    fn consume(&mut self, n: usize) {
        self.pos += n;
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
    }

    fn read_response(&mut self) -> (String, Vec<u8>) {
        let mut tmp = [0u8; 4096];
        let head = loop {
            if let Some(idx) = self.avail().windows(4).position(|w| w == b"\r\n\r\n") {
                let end = idx + 4;
                let h = String::from_utf8(self.avail()[..end].to_vec()).unwrap();
                self.consume(end);
                break h;
            }
            let n = self.stream.read(&mut tmp).unwrap();
            assert!(n > 0, "unexpected EOF while reading response headers");
            self.buf.extend_from_slice(&tmp[..n]);
        };

        let cl: usize = head
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse().ok()
                } else {
                    None
                }
            })
            .expect("expected content-length header in response");

        let mut body = Vec::with_capacity(cl);
        while body.len() < cl {
            let av = self.avail();
            if !av.is_empty() {
                let take = av.len().min(cl - body.len());
                body.extend_from_slice(&av[..take]);
                self.consume(take);
                continue;
            }
            let n = self.stream.read(&mut tmp).unwrap();
            assert!(n > 0, "unexpected EOF while reading response body");
            self.buf.extend_from_slice(&tmp[..n]);
        }

        (head, body)
    }
}

// =============================================================================
// 1. High-Concurrency `OsReactor` Async Runtime (64+ Components, Sub-50ms)
// =============================================================================

#[test]
fn os_reactor_multiplexes_64_concurrent_timer_and_tcp_echo_components_sub_50ms() {
    const NUM_COMPONENTS: usize = 64;

    // Spin up a single-threaded OsReactor-driven non-blocking loopback TCP echo server so the test
    // creates ZERO per-connection OS threads on either client or server side.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let echo_addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();

    let stop_srv = Arc::new(AtomicBool::new(false));
    let stop_srv_bg = Arc::clone(&stop_srv);
    let echo_thread = thread::spawn(move || {
        let reactor = OsReactor::new().unwrap();
        let listen_tok = ReactorToken(1);
        reactor
            .register_tcp_listener(&listener, listen_tok, ReactorInterest::READABLE)
            .unwrap();
        let mut conns: HashMap<ReactorToken, TcpStream> = HashMap::new();
        let mut next_tok = 2u64;
        let mut events = Vec::with_capacity(128);
        let mut buf = [0u8; 256];

        while !stop_srv_bg.load(Ordering::Acquire) {
            let _ = reactor.poll(&mut events, Some(Duration::from_millis(5)));
            for ev in &events {
                if ev.token == listen_tok {
                    while let Ok((stream, _)) = listener.accept() {
                        let _ = stream.set_nonblocking(true);
                        let _ = stream.set_nodelay(true);
                        let tok = ReactorToken(next_tok);
                        next_tok += 1;
                        let _ =
                            reactor.register_tcp_stream(&stream, tok, ReactorInterest::READABLE);
                        conns.insert(tok, stream);
                    }
                } else if let Some(stream) = conns.get_mut(&ev.token) {
                    let mut remove = false;
                    loop {
                        match stream.read(&mut buf) {
                            Ok(0) => {
                                remove = true;
                                break;
                            }
                            Ok(n) => {
                                let _ = stream.write_all(&buf[..n]);
                            }
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                            Err(_) => {
                                remove = true;
                                break;
                            }
                        }
                    }
                    if remove {
                        let _ = reactor.deregister_token(ev.token);
                        conns.remove(&ev.token);
                    }
                }
            }
        }
        let _ = reactor.deregister_token(listen_tok);
    });

    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(
        &engine,
        &build_wasi_passthrough_component(&[
            WASI_CLOCKS_MONOTONIC,
            WASI_IO_POLL,
            WASI_IO_STREAMS,
            WASI_SOCKETS_INSTANCE_NETWORK,
            WASI_SOCKETS_TCP_CREATE_SOCKET,
            WASI_SOCKETS_TCP,
        ]),
    )
    .unwrap();

    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    let cfg = WasiP2Config::new()
        .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
        .with_max_sockets(NUM_COMPONENTS * 2)
        .with_async_io(true);
    add_wasi_p2_with_config_async_to_linker(&mut linker, cfg, |c| c).unwrap();

    // Instantiate 64 independent WASI P2 component Stores ahead of timing so we measure pure
    // concurrent OsReactor execution latency across all 64 async components.
    let mut pairs = Vec::with_capacity(NUM_COMPONENTS);
    for idx in 0..NUM_COMPONENTS {
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker.instantiate(&mut store, &comp).unwrap();
        pairs.push((idx, store, inst));
    }

    let port = echo_addr.port();
    let rt = AsyncComponentRuntime::new();
    let start = Instant::now();

    let futures: Vec<Pin<Box<dyn std::future::Future<Output = String> + '_>>> = pairs
        .iter_mut()
        .map(|(idx, store, inst)| {
            let idx = *idx;
            Box::pin(async move {
                // 1. Start a 10ms monotonic timer pollable (multiplexed in binary-heap timer wheel).
                let Some(ComponentVal::Own(timer_poll)) = inst
                    .call_interface(
                        &mut *store,
                        WASI_CLOCKS_MONOTONIC,
                        "subscribe-duration",
                        &[ComponentVal::U64(10_000_000)],
                    )
                    .unwrap()
                else {
                    panic!("subscribe-duration failed");
                };

                // 2. Open a WASI P2 TCP socket to the loopback echo server.
                let Some(ComponentVal::Own(net_h)) = inst
                    .call_interface(
                        &mut *store,
                        WASI_SOCKETS_INSTANCE_NETWORK,
                        "instance-network",
                        &[],
                    )
                    .unwrap()
                else {
                    panic!("instance-network failed");
                };
                let Some(ComponentVal::Result(Ok(Some(sock_v)))) = inst
                    .call_interface(
                        &mut *store,
                        WASI_SOCKETS_TCP_CREATE_SOCKET,
                        "create-tcp-socket",
                        &[ComponentVal::enum_val(0, "ipv4")],
                    )
                    .unwrap()
                else {
                    panic!("create-tcp-socket failed");
                };
                let ComponentVal::Own(sock_h) = *sock_v else {
                    panic!("expected tcp socket handle");
                };
                inst.call_interface(
                    &mut *store,
                    WASI_SOCKETS_TCP,
                    "[method]tcp-socket.start-connect",
                    &[
                        ComponentVal::Borrow(sock_h),
                        ComponentVal::Borrow(net_h),
                        ipv4_val(127, 0, 0, 1, port),
                    ],
                )
                .unwrap();
                let Some(ComponentVal::Own(sock_poll)) = inst
                    .call_interface(
                        &mut *store,
                        WASI_SOCKETS_TCP,
                        "[method]tcp-socket.subscribe",
                        &[ComponentVal::Borrow(sock_h)],
                    )
                    .unwrap()
                else {
                    panic!("tcp-socket.subscribe failed");
                };

                // Cooperatively wait for connect completion on the single-threaded OsReactor.
                inst.call_interface_async(
                    &mut *store,
                    WASI_IO_POLL,
                    "[method]pollable.block",
                    &[ComponentVal::Borrow(sock_poll)],
                )
                .await
                .unwrap();
                inst.drop_resource(&mut *store, sock_poll).unwrap();

                let Some(ComponentVal::Result(Ok(Some(pair_v)))) = inst
                    .call_interface(
                        &mut *store,
                        WASI_SOCKETS_TCP,
                        "[method]tcp-socket.finish-connect",
                        &[ComponentVal::Borrow(sock_h)],
                    )
                    .unwrap()
                else {
                    panic!("finish-connect failed");
                };
                let ComponentVal::Tuple(mut streams) = *pair_v else {
                    panic!("expected (input-stream, output-stream)");
                };
                let ComponentVal::Own(out_h) = streams.pop().unwrap() else {
                    panic!("expected output-stream");
                };
                let ComponentVal::Own(in_h) = streams.pop().unwrap() else {
                    panic!("expected input-stream");
                };

                // 3. Send payload over TCP and await echoed bytes via OsReactor `blocking-read`.
                let payload = format!("echo-{idx:02}");
                inst.call_interface_async(
                    &mut *store,
                    WASI_IO_STREAMS,
                    "[method]output-stream.blocking-write-and-flush",
                    &[
                        ComponentVal::Borrow(out_h),
                        ComponentVal::bytes(payload.as_bytes()),
                    ],
                )
                .await
                .unwrap();

                let mut received = Vec::with_capacity(payload.len());
                while received.len() < payload.len() {
                    let read_res = inst
                        .call_interface_async(
                            &mut *store,
                            WASI_IO_STREAMS,
                            "[method]input-stream.blocking-read",
                            &[
                                ComponentVal::Borrow(in_h),
                                ComponentVal::U64((payload.len() - received.len()) as u64),
                            ],
                        )
                        .await
                        .unwrap();
                    let Some(ComponentVal::Result(Ok(Some(bytes_v)))) = read_res else {
                        panic!("tcp blocking-read failed: {read_res:?}");
                    };
                    received.extend_from_slice(&bytes_v.as_bytes().unwrap());
                }

                // 4. Also await the 10ms monotonic timer cooperatively on the binary-heap wheel.
                inst.call_interface_async(
                    &mut *store,
                    WASI_IO_POLL,
                    "[method]pollable.block",
                    &[ComponentVal::Borrow(timer_poll)],
                )
                .await
                .unwrap();

                // Cleanly drop all handles.
                inst.drop_resource(&mut *store, timer_poll).unwrap();
                inst.drop_resource(&mut *store, in_h).unwrap();
                inst.drop_resource(&mut *store, out_h).unwrap();
                inst.drop_resource(&mut *store, sock_h).unwrap();
                inst.drop_resource(&mut *store, net_h).unwrap();

                String::from_utf8(received).unwrap()
            }) as Pin<Box<dyn std::future::Future<Output = String> + '_>>
        })
        .collect();

    let outputs = rt.run_concurrent(futures);
    let elapsed = start.elapsed();

    stop_srv.store(true, Ordering::Release);
    let _ = echo_thread.join();

    assert_eq!(outputs.len(), NUM_COMPONENTS);
    for (idx, out) in outputs.iter().enumerate() {
        assert_eq!(out, &format!("echo-{idx:02}"));
    }
    assert!(
        elapsed < Duration::from_millis(50),
        "64 concurrent WASI P2 timer (10ms) + TCP echo components must complete in < 50ms on single OsReactor thread, took {elapsed:?}"
    );
}

// =============================================================================
// 2. HTTP/1.1 Keep-Alive Server & Outbound Client Connection Pool
// =============================================================================

#[test]
fn http_server_keep_alive_sequential_requests_trailers_and_concurrent_clients() {
    let engine = Engine::new(&Config::new()).unwrap();
    let handler_comp =
        NativeComponent::from_binary(&engine, &build_keep_alive_echo_handler_component()).unwrap();

    // (A) Single persistent TCP connection: GET -> POST -> Chunked POST + trailers -> Connection: close.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_engine = engine.clone();
        let srv_comp = handler_comp.clone();
        let srv_thread = thread::spawn(move || {
            let cfg = HttpServerConfig {
                max_requests: Some(4),
                keep_alive_timeout: Duration::from_secs(5),
                max_requests_per_connection: 10,
                ..HttpServerConfig::default()
            };
            serve_wasi_http(&srv_engine, &srv_comp, listener, cfg, || {
                WasiHostCtxBuilder::new().build()
            })
            .unwrap();
        });

        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut conn = TestHttpClientConn::new(stream);

        // 1. GET /first (HTTP/1.1 default keep-alive)
        conn.stream
            .write_all(b"GET /first HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let (h1, b1) = conn.read_response();
        assert!(h1.starts_with("HTTP/1.1 200 OK\r\n"), "h1: {h1}");
        assert!(
            h1.to_ascii_lowercase()
                .contains("connection: keep-alive\r\n"),
            "expected keep-alive on req 1, got: {h1}"
        );
        assert!(
            h1.to_ascii_lowercase().contains("x-keep-alive: yes\r\n"),
            "h1: {h1}"
        );
        assert_eq!(b1, b"/first||tr=0");

        // 2. POST /second with Content-Length body on SAME TCP connection
        conn.stream
            .write_all(
                b"POST /second HTTP/1.1\r\nHost: localhost\r\nContent-Length: 11\r\n\r\nhello-world",
            )
            .unwrap();
        let (h2, b2) = conn.read_response();
        assert!(h2.starts_with("HTTP/1.1 200 OK\r\n"), "h2: {h2}");
        assert!(
            h2.to_ascii_lowercase()
                .contains("connection: keep-alive\r\n"),
            "expected keep-alive on req 2, got: {h2}"
        );
        assert_eq!(b2, b"/second|hello-world|tr=0");

        // 3. Chunked POST /chunked with trailers on SAME TCP connection
        conn.stream
            .write_all(
                b"POST /chunked HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nchunk\r\n0\r\nX-Req-Trailer: verified\r\n\r\n",
            )
            .unwrap();
        let (h3, b3) = conn.read_response();
        assert!(h3.starts_with("HTTP/1.1 200 OK\r\n"), "h3: {h3}");
        assert!(
            h3.to_ascii_lowercase()
                .contains("connection: keep-alive\r\n"),
            "expected keep-alive on req 3, got: {h3}"
        );
        assert_eq!(b3, b"/chunked|chunk|tr=1");

        // 4. Final GET /close with `Connection: close` -> closes cleanly immediately
        conn.stream
            .write_all(b"GET /close HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let (h4, b4) = conn.read_response();
        assert!(h4.starts_with("HTTP/1.1 200 OK\r\n"), "h4: {h4}");
        assert!(
            h4.to_ascii_lowercase().contains("connection: close\r\n"),
            "expected connection: close on req 4, got: {h4}"
        );
        assert_eq!(b4, b"/close||tr=0");

        // Verify server closed the TCP stream cleanly (EOF).
        let mut eof_probe = [0u8; 8];
        let n = conn.stream.read(&mut eof_probe).unwrap();
        assert_eq!(n, 0, "expected clean EOF after Connection: close");

        srv_thread.join().unwrap();
    }

    // (B) Concurrent clients + `max_requests_per_connection` cap on non-blocking OsReactor server.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_engine = engine.clone();
        let srv_comp = handler_comp;
        let srv_thread = thread::spawn(move || {
            let cfg = HttpServerConfig {
                max_requests: Some(8),
                max_concurrent_connections: 16,
                max_requests_per_connection: 2,
                keep_alive_timeout: Duration::from_secs(5),
                ..HttpServerConfig::default()
            };
            serve_wasi_http(&srv_engine, &srv_comp, listener, cfg, || {
                WasiHostCtxBuilder::new().build()
            })
            .unwrap();
        });

        let mut client_handles = Vec::new();
        for cid in 0..4usize {
            client_handles.push(thread::spawn(move || {
                let stream = TcpStream::connect(addr).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut conn = TestHttpClientConn::new(stream);

                // Req 1 on this connection -> keep-alive
                let r1 = format!("GET /c{cid}-1 HTTP/1.1\r\nHost: localhost\r\n\r\n");
                conn.stream.write_all(r1.as_bytes()).unwrap();
                let (h1, b1) = conn.read_response();
                assert!(
                    h1.to_ascii_lowercase()
                        .contains("connection: keep-alive\r\n")
                );
                assert_eq!(b1, format!("/c{cid}-1||tr=0").as_bytes());

                // Req 2 hits `max_requests_per_connection = 2` -> server forces `connection: close`
                let r2 = format!("GET /c{cid}-2 HTTP/1.1\r\nHost: localhost\r\n\r\n");
                conn.stream.write_all(r2.as_bytes()).unwrap();
                let (h2, b2) = conn.read_response();
                assert!(h2.to_ascii_lowercase().contains("connection: close\r\n"));
                assert_eq!(b2, format!("/c{cid}-2||tr=0").as_bytes());

                let mut eof = [0u8; 8];
                assert_eq!(conn.stream.read(&mut eof).unwrap(), 0);
            }));
        }
        for h in client_handles {
            h.join().unwrap();
        }
        srv_thread.join().unwrap();
    }
}

#[test]
fn outbound_http_client_keep_alive_pool_reuses_single_connection_and_retries_stale() {
    // (A) 5 sequential outbound HTTP/1.1 requests -> assert `accept_count == 1`!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let srv_addr = listener.local_addr().unwrap();
    let authority = format!("127.0.0.1:{}", srv_addr.port());

    let accept_count = Arc::new(AtomicUsize::new(0));
    let accept_count_srv = Arc::clone(&accept_count);
    let stop_srv = Arc::new(AtomicBool::new(false));
    let stop_srv_bg = Arc::clone(&stop_srv);

    let srv_thread = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let reactor = OsReactor::new().unwrap();
        let tok = ReactorToken(1);
        reactor
            .register_tcp_listener(&listener, tok, ReactorInterest::READABLE)
            .unwrap();
        let mut events = Vec::new();
        while !stop_srv_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    accept_count_srv.fetch_add(1, Ordering::SeqCst);
                    let _ = conn.set_nonblocking(false);
                    let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                    // Keep-Alive loop on the single accepted connection!
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let head_end = loop {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                            match conn.read(&mut tmp) {
                                Ok(0) | Err(_) => break None,
                                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                            }
                        };
                        let Some(end) = head_end else {
                            break;
                        };
                        let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                        buf.drain(..end);
                        let req_line = head.lines().next().unwrap_or("");
                        let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                        let body = format!("reused:{path}");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                            body.len()
                        );
                        if conn.write_all(resp.as_bytes()).is_err() {
                            break;
                        }
                        let _ = conn.flush();
                        if path == "/close-after-send" {
                            // Deliberately drop the socket after sending keep-alive to test
                            // stale pooled connection detection & retry!
                            break;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let _ = reactor.poll(&mut events, Some(Duration::from_millis(20)));
                }
                Err(_) => break,
            }
        }
        let _ = reactor.deregister_token(tok);
    });

    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(
        &engine,
        &build_wasi_passthrough_component(&[
            WASI_IO_POLL,
            WASI_IO_STREAMS,
            WASI_HTTP_TYPES,
            WASI_HTTP_OUTGOING_HANDLER,
        ]),
    )
    .unwrap();

    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    let cfg = WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly);
    add_wasi_p2_with_config_to_linker(&mut linker, cfg, |c| c).unwrap();
    let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    // 5 sequential requests MUST reuse the exact same TCP connection (`accept_count == 1`).
    for i in 0..5 {
        let path = format!("/req-{i}");
        let (status, body, _) =
            invoke_wasi_http_request(&mut store, &inst, "GET", "http", &authority, &path, None)
                .unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, format!("reused:{path}").as_bytes());
    }
    assert_eq!(
        accept_count.load(Ordering::SeqCst),
        1,
        "expected all 5 sequential HTTP/1.1 Keep-Alive requests to reuse 1 TCP connection"
    );

    // Trigger server-side close right after a keep-alive response, wait briefly for FIN, then
    // verify the client cleanly detects/retries on a fresh connection (`accept_count == 2`).
    let (st_close, body_close, _) = invoke_wasi_http_request(
        &mut store,
        &inst,
        "GET",
        "http",
        &authority,
        "/close-after-send",
        None,
    )
    .unwrap();
    assert_eq!(st_close, 200);
    assert_eq!(body_close, b"reused:/close-after-send");
    assert_eq!(accept_count.load(Ordering::SeqCst), 1);

    thread::sleep(Duration::from_millis(20));

    let (st_retry, body_retry, _) = invoke_wasi_http_request(
        &mut store,
        &inst,
        "GET",
        "http",
        &authority,
        "/after-stale",
        None,
    )
    .unwrap();
    assert_eq!(st_retry, 200);
    assert_eq!(body_retry, b"reused:/after-stale");
    assert_eq!(
        accept_count.load(Ordering::SeqCst),
        2,
        "expected fresh reconnect after stale pooled connection closed by peer"
    );

    stop_srv.store(true, Ordering::Release);
    drop(inst);
    drop(linker);
    let _ = srv_thread.join();
}

// =============================================================================
// 3. Opt-In Real End-to-End TLS 1.3 HTTPS (`--features tls`) & Non-TLS Fallback
// =============================================================================

#[cfg(not(feature = "tls"))]
#[test]
fn https_without_tls_feature_returns_tls_protocol_error() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(
        &engine,
        &build_wasi_passthrough_component(&[
            WASI_IO_POLL,
            WASI_IO_STREAMS,
            WASI_HTTP_TYPES,
            WASI_HTTP_OUTGOING_HANDLER,
        ]),
    )
    .unwrap();
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    let cfg = WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly);
    add_wasi_p2_with_config_to_linker(&mut linker, cfg, |c| c).unwrap();
    let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    let (disc, name) = invoke_wasi_http_request(
        &mut store,
        &inst,
        "GET",
        "https",
        "127.0.0.1:443",
        "/",
        None,
    )
    .unwrap_err();
    assert_eq!(disc, 12);
    assert_eq!(name, "TLS-protocol-error");
}

#[cfg(feature = "tls")]
mod tls_e2e {
    use super::*;
    use rcgen::{CertificateParams, PublicKeyData, SignatureAlgorithm, SigningKey};
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{ServerConfig, ServerConnection, StreamOwned};
    use wtime_component_host::encode_http_chunked;

    /// Pure-safe `rcgen::SigningKey` backed directly by `ring`'s ECDSA P-256 keypair so `rcgen`
    /// requires zero C compilation when default features are checked on cross-targets.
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

    fn generate_self_signed_cert(
        sans: Vec<String>,
    ) -> (Vec<u8>, CertificateDer<'static>, PrivateKeyDer<'static>) {
        use ring::rand::SecureRandom;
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
        let pem = cert.pem().into_bytes();
        let cert_der = cert.der().clone();
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.pkcs8_der));
        (pem, cert_der, key_der)
    }

    fn spawn_https_keep_alive_server(
        cert_der: CertificateDer<'static>,
        key_der: PrivateKeyDer<'static>,
    ) -> (
        std::net::SocketAddr,
        Arc<AtomicUsize>,
        Arc<AtomicBool>,
        thread::JoinHandle<()>,
    ) {
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut server_cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap();
        server_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let server_cfg = Arc::new(server_cfg);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let accept_count_bg = Arc::clone(&accept_count);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let reactor = OsReactor::new().unwrap();
            let tok = ReactorToken(1);
            reactor
                .register_tcp_listener(&listener, tok, ReactorInterest::READABLE)
                .unwrap();
            let mut events = Vec::new();

            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        accept_count_bg.fetch_add(1, Ordering::SeqCst);
                        let _ = tcp.set_nonblocking(false);
                        let _ = tcp.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = tcp.set_write_timeout(Some(Duration::from_secs(2)));
                        let conn = ServerConnection::new(Arc::clone(&server_cfg)).unwrap();
                        let mut tls = StreamOwned::new(conn, tcp);

                        // Serve multiple HTTP/1.1 Keep-Alive requests on this TLS 1.3 connection.
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        loop {
                            let head_end = loop {
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break Some(pos + 4);
                                }
                                match tls.read(&mut tmp) {
                                    Ok(0) | Err(_) => break None,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            };
                            let Some(end) = head_end else {
                                break;
                            };
                            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                            buf.drain(..end);

                            let req_line = head.lines().next().unwrap_or("");
                            let mut parts = req_line.split_whitespace();
                            let method = parts.next().unwrap_or("GET");
                            let path = parts.next().unwrap_or("/");
                            let content_len: usize = head
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);

                            while buf.len() < content_len {
                                match tls.read(&mut tmp) {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                                }
                            }
                            let req_body =
                                buf.drain(..content_len.min(buf.len())).collect::<Vec<_>>();

                            let wire = if path == "/chunked" {
                                let mut chunked = encode_http_chunked(b"tls-chunked-body");
                                chunked.truncate(chunked.len() - 2);
                                chunked.extend_from_slice(b"x-tls-trailer: verified\r\n\r\n");
                                let mut resp = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n".to_vec();
                                resp.extend_from_slice(&chunked);
                                resp
                            } else {
                                let body_text = format!(
                                    "{method}:{path}:{}",
                                    String::from_utf8_lossy(&req_body)
                                );
                                format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body_text}",
                                    body_text.len()
                                )
                                .into_bytes()
                            };
                            if tls.write_all(&wire).is_err() || tls.flush().is_err() {
                                break;
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        let _ = reactor.poll(&mut events, Some(Duration::from_millis(20)));
                    }
                    Err(_) => break,
                }
            }
            let _ = reactor.deregister_token(tok);
        });

        (addr, accept_count, stop, handle)
    }

    #[test]
    fn https_tls13_end_to_end_keep_alive_and_error_classification() {
        let engine = Engine::new(&Config::new()).unwrap();
        let comp = NativeComponent::from_binary(
            &engine,
            &build_wasi_passthrough_component(&[
                WASI_IO_POLL,
                WASI_IO_STREAMS,
                WASI_HTTP_TYPES,
                WASI_HTTP_OUTGOING_HANDLER,
            ]),
        )
        .unwrap();

        // 1. Valid self-signed cert for `localhost` & `127.0.0.1` -> GET, POST, chunked + trailers,
        //    and live TLS 1.3 Keep-Alive reuse (`accept_count == 1`).
        let (cert_pem, cert_der, key_der) =
            generate_self_signed_cert(vec!["localhost".to_owned(), "127.0.0.1".to_owned()]);
        let (https_addr, accept_count, stop_https, https_thread) =
            spawn_https_keep_alive_server(cert_der, key_der);
        let authority = format!("127.0.0.1:{}", https_addr.port());

        {
            let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
            let mut cfg = WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly);
            cfg.allow_tls_root_ca_pem(cert_pem.clone());
            add_wasi_p2_with_config_to_linker(&mut linker, cfg, |c| c).unwrap();
            let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
            let inst = linker.instantiate(&mut store, &comp).unwrap();

            let (st1, b1, tr1) = invoke_wasi_http_request(
                &mut store, &inst, "GET", "https", &authority, "/echo", None,
            )
            .unwrap();
            assert_eq!(st1, 200);
            assert_eq!(b1, b"GET:/echo:");
            assert!(tr1.is_empty());

            let (st2, b2, _) = invoke_wasi_http_request(
                &mut store,
                &inst,
                "POST",
                "https",
                &authority,
                "/echo",
                Some(b"tls-post-payload"),
            )
            .unwrap();
            assert_eq!(st2, 200);
            assert_eq!(b2, b"POST:/echo:tls-post-payload");

            let (st3, b3, tr3) = invoke_wasi_http_request(
                &mut store, &inst, "GET", "https", &authority, "/chunked", None,
            )
            .unwrap();
            assert_eq!(st3, 200);
            assert_eq!(b3, b"tls-chunked-body");
            assert_eq!(
                tr3,
                vec![("x-tls-trailer".to_owned(), b"verified".to_vec())]
            );

            assert_eq!(
                accept_count.load(Ordering::SeqCst),
                1,
                "expected all 3 sequential HTTPS requests to reuse 1 TLS 1.3 Keep-Alive connection"
            );
        }

        // 2. Untrusted CA (without `allow_tls_root_ca_pem`) -> `TLS-certificate-error` (13).
        {
            let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
            let cfg = WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly);
            add_wasi_p2_with_config_to_linker(&mut linker, cfg, |c| c).unwrap();
            let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
            let inst = linker.instantiate(&mut store, &comp).unwrap();

            let (disc, name) = invoke_wasi_http_request(
                &mut store, &inst, "GET", "https", &authority, "/echo", None,
            )
            .unwrap_err();
            assert_eq!(
                disc, 13,
                "expected TLS-certificate-error for untrusted CA, got {name}"
            );
            assert_eq!(name, "TLS-certificate-error");
        }

        stop_https.store(true, Ordering::Release);
        let _ = https_thread.join();

        // 3. Hostname mismatch (trusted CA cert issued only for `wrong-host.example`, connecting
        //    to `127.0.0.1`) -> `TLS-certificate-error` (13).
        let (wrong_pem, wrong_der, wrong_key) =
            generate_self_signed_cert(vec!["wrong-host.example".to_owned()]);
        let (mismatch_addr, _, stop_mismatch, mismatch_thread) =
            spawn_https_keep_alive_server(wrong_der, wrong_key);
        let mismatch_auth = format!("127.0.0.1:{}", mismatch_addr.port());
        {
            let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
            let mut cfg = WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly);
            cfg.allow_tls_root_ca_pem(wrong_pem)
                .tls_use_webpki_roots(false);
            add_wasi_p2_with_config_to_linker(&mut linker, cfg, |c| c).unwrap();
            let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
            let inst = linker.instantiate(&mut store, &comp).unwrap();

            let (disc, name) = invoke_wasi_http_request(
                &mut store,
                &inst,
                "GET",
                "https",
                &mismatch_auth,
                "/echo",
                None,
            )
            .unwrap_err();
            assert_eq!(
                disc, 13,
                "expected TLS-certificate-error for hostname mismatch, got {name}"
            );
            assert_eq!(name, "TLS-certificate-error");
        }
        stop_mismatch.store(true, Ordering::Release);
        let _ = mismatch_thread.join();

        // 4. Plaintext non-TLS server on an `https://` URL -> `TLS-protocol-error` (12).
        let plain_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let plain_addr = plain_listener.local_addr().unwrap();
        let plain_thread = thread::spawn(move || {
            if let Ok((mut s, _)) = plain_listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nplain",
                );
                let _ = s.flush();
            }
        });
        {
            let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
            let cfg = WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly);
            add_wasi_p2_with_config_to_linker(&mut linker, cfg, |c| c).unwrap();
            let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
            let inst = linker.instantiate(&mut store, &comp).unwrap();

            let plain_auth = format!("127.0.0.1:{}", plain_addr.port());
            let (disc, name) =
                invoke_wasi_http_request(&mut store, &inst, "GET", "https", &plain_auth, "/", None)
                    .unwrap_err();
            assert_eq!(
                disc, 12,
                "expected TLS-protocol-error for plaintext server on https://, got {name}"
            );
            assert_eq!(name, "TLS-protocol-error");
        }
        let _ = plain_thread.join();

        // 5. Real TLS alert received from server (mTLS server rejects client without client cert
        //    with `CertificateRequired` alert) -> `TLS-alert-received` (14).
        let (mtls_pem, mtls_der, mtls_key) =
            generate_self_signed_cert(vec!["localhost".to_owned(), "127.0.0.1".to_owned()]);
        let mut client_roots = rustls::RootCertStore::empty();
        client_roots.add(mtls_der.clone()).unwrap();
        #[allow(deprecated)]
        let mtls_provider = Arc::new(rustls::crypto::ring::default_provider());
        let client_verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(client_roots),
            Arc::clone(&mtls_provider),
        )
        .build()
        .unwrap();
        let mut mtls_srv_cfg = ServerConfig::builder_with_provider(mtls_provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(vec![mtls_der], mtls_key)
            .unwrap();
        mtls_srv_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let mtls_srv_cfg = Arc::new(mtls_srv_cfg);
        let mtls_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mtls_addr = mtls_listener.local_addr().unwrap();
        let mtls_thread = thread::spawn(move || {
            if let Ok((mut tcp, _)) = mtls_listener.accept() {
                let _ = tcp.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = tcp.set_write_timeout(Some(Duration::from_secs(2)));
                let mut conn = ServerConnection::new(mtls_srv_cfg).unwrap();
                let _ = conn.complete_io(&mut tcp);
                let _ = conn.write_tls(&mut tcp);
                let _ = tcp.flush();
            }
        });
        {
            let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
            let mut cfg = WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly);
            cfg.allow_tls_root_ca_pem(mtls_pem)
                .tls_use_webpki_roots(false);
            add_wasi_p2_with_config_to_linker(&mut linker, cfg, |c| c).unwrap();
            let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
            let inst = linker.instantiate(&mut store, &comp).unwrap();

            let mtls_auth = format!("127.0.0.1:{}", mtls_addr.port());
            let (disc, name) =
                invoke_wasi_http_request(&mut store, &inst, "GET", "https", &mtls_auth, "/", None)
                    .unwrap_err();
            assert_eq!(
                disc, 14,
                "expected TLS-alert-received (14) when mTLS server sends CertificateRequired alert, got {name}"
            );
            assert_eq!(name, "TLS-alert-received");
        }
        let _ = mtls_thread.join();
    }

    #[test]
    fn https_tls_enforces_absolute_deadlines_on_trickling_handshake_and_first_byte() {
        let engine = Engine::new(&Config::new()).unwrap();
        let comp = NativeComponent::from_binary(
            &engine,
            &build_wasi_passthrough_component(&[
                WASI_IO_POLL,
                WASI_IO_STREAMS,
                WASI_HTTP_TYPES,
                WASI_HTTP_OUTGOING_HANDLER,
            ]),
        )
        .unwrap();

        // 1. Trickling TLS handshake peer: accepts TCP and drips 1 byte of a TLS ServerHello
        //    record header every 25ms, never finishing the handshake. With `connect_timeout = 120ms`,
        //    absolute deadline enforcement inside `complete_io` MUST fail promptly with
        //    `connection-timeout` (discriminant 8).
        let trickle_hs_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let trickle_hs_addr = trickle_hs_listener.local_addr().unwrap();
        let stop_hs = Arc::new(AtomicBool::new(false));
        let stop_hs_bg = Arc::clone(&stop_hs);
        let hs_thread = thread::spawn(move || {
            if let Ok((mut s, _)) = trickle_hs_listener.accept() {
                let _ = s.set_read_timeout(Some(Duration::from_millis(50)));
                let mut client_hello = [0u8; 512];
                let _ = s.read(&mut client_hello);
                // Partial TLS record header (0x16 0x03 0x03 0x00 0x40 + slow body bytes) so
                // rustls keeps looping inside `complete_io` reading more bytes.
                let trickle_bytes = [0x16u8, 0x03, 0x03, 0x00, 0x40, 0x02, 0x00, 0x00, 0x3c, 0x03];
                for &b in &trickle_bytes {
                    if stop_hs_bg.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                    if s.write_all(&[b]).is_err() {
                        break;
                    }
                    let _ = s.flush();
                }
                while !stop_hs_bg.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        });
        {
            let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
            let cfg = WasiP2Config::new()
                .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
                .with_connect_timeout(Duration::from_millis(120))
                .with_io_timeout(Duration::from_secs(2));
            add_wasi_p2_with_config_to_linker(&mut linker, cfg, |c| c).unwrap();
            let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
            let inst = linker.instantiate(&mut store, &comp).unwrap();

            let auth = format!("127.0.0.1:{}", trickle_hs_addr.port());
            let t0 = Instant::now();
            let (disc, name) =
                invoke_wasi_http_request(&mut store, &inst, "GET", "https", &auth, "/", None)
                    .unwrap_err();
            let elapsed = t0.elapsed();
            assert_eq!(
                disc, 8,
                "expected connection-timeout (8) on trickling TLS handshake, got {name}"
            );
            assert_eq!(name, "connection-timeout");
            assert!(
                elapsed < Duration::from_millis(700),
                "trickling TLS handshake bypassed absolute connect_timeout: {elapsed:?}"
            );
        }
        stop_hs.store(true, Ordering::Release);
        let _ = hs_thread.join();

        // 2. Trickling TLS first-byte response: completes a real TLS 1.3 handshake, reads the
        //    HTTP request, then drips 1 byte of an incomplete TLS record every 25ms without
        //    delivering the HTTP response. With `io_timeout = 120ms`, `DeadlineTcpStream` inside
        //    `rustls::StreamOwned` MUST fail promptly with `connection-read-timeout` (disc 9).
        let (cert_pem, cert_der, key_der) =
            generate_self_signed_cert(vec!["localhost".to_owned(), "127.0.0.1".to_owned()]);
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut srv_cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap();
        srv_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let srv_cfg = Arc::new(srv_cfg);

        let fb_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fb_addr = fb_listener.local_addr().unwrap();
        let stop_fb = Arc::new(AtomicBool::new(false));
        let stop_fb_bg = Arc::clone(&stop_fb);
        let fb_thread = thread::spawn(move || {
            if let Ok((tcp, _)) = fb_listener.accept() {
                let _ = tcp.set_read_timeout(Some(Duration::from_secs(2)));
                let _ = tcp.set_write_timeout(Some(Duration::from_secs(2)));
                let conn = ServerConnection::new(srv_cfg).unwrap();
                let mut tls = StreamOwned::new(conn, tcp);
                let mut req_buf = [0u8; 512];
                let _ = tls.read(&mut req_buf);
                // Now drip bytes of an incomplete TLS application-data record directly onto the
                // underlying TCP socket every 25ms so `rustls::StreamOwned::read` loops across
                // multiple socket reads without producing a single plaintext byte.
                let (_, mut raw_sock) = tls.into_parts();
                let partial_record = [0x17u8, 0x03, 0x03, 0x00, 0x40, 0xaa, 0xbb, 0xcc, 0xdd, 0xee];
                for &b in &partial_record {
                    if stop_fb_bg.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                    if raw_sock.write_all(&[b]).is_err() {
                        break;
                    }
                    let _ = raw_sock.flush();
                }
                while !stop_fb_bg.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        });
        {
            let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
            let mut cfg = WasiP2Config::new()
                .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
                .with_connect_timeout(Duration::from_secs(2))
                .with_io_timeout(Duration::from_millis(120));
            cfg.allow_tls_root_ca_pem(cert_pem)
                .tls_use_webpki_roots(false);
            add_wasi_p2_with_config_to_linker(&mut linker, cfg, |c| c).unwrap();
            let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
            let inst = linker.instantiate(&mut store, &comp).unwrap();

            let auth = format!("127.0.0.1:{}", fb_addr.port());
            let t0 = Instant::now();
            let (disc, name) =
                invoke_wasi_http_request(&mut store, &inst, "GET", "https", &auth, "/", None)
                    .unwrap_err();
            let elapsed = t0.elapsed();
            assert_eq!(
                disc, 9,
                "expected connection-read-timeout (9) on trickling TLS first-byte, got {name}"
            );
            assert_eq!(name, "connection-read-timeout");
            assert!(
                elapsed < Duration::from_millis(700),
                "trickling TLS first-byte bypassed absolute first_byte_timeout: {elapsed:?}"
            );
        }
        stop_fb.store(true, Ordering::Release);
        let _ = fb_thread.join();
    }
}

// =============================================================================
// 4. Domain A Dual-Review Remediation Integration Tests
// =============================================================================

fn build_custom_status_and_trailer_handler_component(status: u16, add_trailer: bool) -> Vec<u8> {
    let mut m = CoreMod::new();
    m.import_memory("env", "memory", 4);
    m.data(100, b"x-resp-trailer");
    m.data(120, b"yes");
    m.data(140, b"payload-body");

    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let ty_i32_i32_void = m.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_i32_i32_i32 = m.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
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

    let imp_fields_new = m.import_func("http", "fields-new", ty_void_i32);
    let imp_fields_append = m.import_func("http", "fields-append", ty_fields_app);
    let imp_resp_new = m.import_func("http", "resp-new", ty_i32_i32);
    let imp_resp_status = m.import_func("http", "resp-set-status", ty_i32_i32_i32);
    let imp_resp_body = m.import_func("http", "resp-body", ty_i32_i32_void);
    let imp_out_write = m.import_func("http", "out-body-write", ty_i32_i32_void);
    let imp_out_finish = m.import_func("http", "out-body-finish", ty_out_fin);
    let imp_out_set = m.import_func("http", "outparam-set", ty_out_set);
    let imp_bwrite = m.import_func("streams", "blocking-write", ty_bwrite);

    // handle(req: i32 [0], outparam: i32 [1])
    // locals: 2=fields_h, 3=resp_h, 4=out_body_h, 5=out_stream_h, 6=tr_h
    let mut b = Vec::new();
    push_call(&mut b, imp_fields_new);
    push_local_set(&mut b, 2);

    push_local_get(&mut b, 2);
    push_call(&mut b, imp_resp_new);
    push_local_set(&mut b, 3);

    push_local_get(&mut b, 3);
    push_i32_const(&mut b, i32::from(status));
    push_call(&mut b, imp_resp_status);
    b.push(0x1a); // drop

    push_local_get(&mut b, 3);
    push_i32_const(&mut b, 1320);
    push_call(&mut b, imp_resp_body);
    push_i32_const(&mut b, 1320);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 4);

    push_local_get(&mut b, 4);
    push_i32_const(&mut b, 1340);
    push_call(&mut b, imp_out_write);
    push_i32_const(&mut b, 1340);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 5);

    push_local_get(&mut b, 5);
    push_i32_const(&mut b, 140);
    push_i32_const(&mut b, 12);
    push_i32_const(&mut b, 1360);
    push_call(&mut b, imp_bwrite);

    if add_trailer {
        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 6);
        push_local_get(&mut b, 6);
        push_i32_const(&mut b, 100);
        push_i32_const(&mut b, 14);
        push_i32_const(&mut b, 120);
        push_i32_const(&mut b, 3);
        push_i32_const(&mut b, 1400);
        push_call(&mut b, imp_fields_append);

        push_local_get(&mut b, 4);
        push_i32_const(&mut b, 1);
        push_local_get(&mut b, 6);
        push_i32_const(&mut b, 1384);
        push_call(&mut b, imp_out_finish);
    } else {
        push_local_get(&mut b, 4);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 1384);
        push_call(&mut b, imp_out_finish);
    }

    push_local_get(&mut b, 1);
    push_i32_const(&mut b, 0);
    push_local_get(&mut b, 3);
    push_i32_const(&mut b, 0);
    push_i64_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_call(&mut b, imp_out_set);
    b.push(0x0b);

    let f_handle = m.func(ty_i32_i32_void, &[(5, CORE_I32)], b);
    m.export_func("handle", f_handle);

    let mut cb = CompBuilder::new();
    let empty = cb.empty_instance_type();
    let http_inst_ty = cb.instance_type_with_resources(&["incoming-request", "response-outparam"]);
    let i_http = cb.import_interface(WASI_HTTP_TYPES, http_inst_ty);
    let i_streams = cb.import_interface(WASI_IO_STREAMS, empty);
    let in_req_ty = cb.alias_instance_type(i_http, "incoming-request");
    let outparam_ty = cb.alias_instance_type(i_http, "response-outparam");
    let own_req = cb.own_type(in_req_ty);
    let own_out = cb.own_type(outparam_ty);

    let mut mem_mod = CoreMod::new();
    mem_mod.memory(4);
    mem_mod.export_memory("memory");
    mem_mod.add_bump_realloc(16_384);
    let cm_mem = cb.core_module(&mem_mod.finish());
    let ci_mem = cb.instantiate_core(cm_mem, &[]);
    let mem = cb.alias_core_memory(ci_mem, "memory");
    let realloc = cb.alias_core_func(ci_mem, "cabi_realloc");
    let opts = [
        CanonOptEnc::Utf8,
        CanonOptEnc::Memory(mem),
        CanonOptEnc::Realloc(realloc),
    ];

    let c_fnew = cb.lower_iface(i_http, "[constructor]fields", &[]);
    let c_fapp = cb.lower_iface(i_http, "[method]fields.append", &opts);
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

    let bag_env = cb.core_instance_from_exports(&[("memory", 0x02, mem)]);
    let bag_http = cb.core_instance_from_exports(&[
        ("fields-new", 0x00, c_fnew),
        ("fields-append", 0x00, c_fapp),
        ("resp-new", 0x00, c_rnew),
        ("resp-set-status", 0x00, c_rst),
        ("resp-body", 0x00, c_rbod),
        ("out-body-write", 0x00, c_owr),
        ("out-body-finish", 0x00, c_ofin),
        ("outparam-set", 0x00, c_oset),
    ]);
    let bag_streams = cb.core_instance_from_exports(&[("blocking-write", 0x00, c_bwrite)]);
    let cm_main = cb.core_module(&m.finish());
    let ci_main = cb.instantiate_core(
        cm_main,
        &[
            ("env", bag_env),
            ("http", bag_http),
            ("streams", bag_streams),
        ],
    );
    let cf_handle = cb.alias_core_func(ci_main, "handle");
    let t_handle = cb.func_type(
        &[
            ("request", ValTypeEnc::Idx(own_req)),
            ("response-out", ValTypeEnc::Idx(own_out)),
        ],
        None,
    );
    let lf_handle = cb.canon_lift(cf_handle, &[], t_handle);
    let handler_inst = cb.instance_from_exports(&[("handle", 0x01, lf_handle)]);
    cb.export_interface(WASI_HTTP_INCOMING_HANDLER, handler_inst);
    cb.finish()
}

#[test]
fn sync_wasi_poll_deduplicates_tcp_listener_and_udp_pollables() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(
        &engine,
        &build_wasi_passthrough_component(&[
            WASI_CLOCKS_MONOTONIC,
            WASI_IO_POLL,
            WASI_IO_STREAMS,
            WASI_SOCKETS_INSTANCE_NETWORK,
            WASI_SOCKETS_TCP_CREATE_SOCKET,
            WASI_SOCKETS_TCP,
            WASI_SOCKETS_UDP_CREATE_SOCKET,
            WASI_SOCKETS_UDP,
        ]),
    )
    .unwrap();

    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    let cfg = WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly);
    add_wasi_p2_with_config_to_linker(&mut linker, cfg, |c| c).unwrap();
    let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    let Some(ComponentVal::Own(net_h)) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_INSTANCE_NETWORK,
            "instance-network",
            &[],
        )
        .unwrap()
    else {
        panic!("instance-network failed");
    };

    // 1. Duplicate TcpRead pollables on an idle stream MUST NOT upgrade READABLE+READABLE to BOTH
    //    or busy-spin on writability, and MUST map readiness back to ALL duplicate indices.
    let srv = TcpListener::bind("127.0.0.1:0").unwrap();
    let srv_addr = srv.local_addr().unwrap();
    let peer_handle = thread::spawn(move || {
        let (peer, _) = srv.accept().unwrap();
        peer
    });

    let Some(ComponentVal::Result(Ok(Some(sock_v)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_TCP_CREATE_SOCKET,
            "create-tcp-socket",
            &[ComponentVal::enum_val(0, "ipv4")],
        )
        .unwrap()
    else {
        panic!("create-tcp-socket failed");
    };
    let ComponentVal::Own(sock_h) = *sock_v else {
        panic!("expected tcp socket");
    };
    inst.call_interface(
        &mut store,
        WASI_SOCKETS_TCP,
        "[method]tcp-socket.start-connect",
        &[
            ComponentVal::Borrow(sock_h),
            ComponentVal::Borrow(net_h),
            ipv4_val(127, 0, 0, 1, srv_addr.port()),
        ],
    )
    .unwrap();
    let Some(ComponentVal::Own(conn_poll)) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_TCP,
            "[method]tcp-socket.subscribe",
            &[ComponentVal::Borrow(sock_h)],
        )
        .unwrap()
    else {
        panic!("subscribe failed");
    };
    inst.call_interface(
        &mut store,
        WASI_IO_POLL,
        "[method]pollable.block",
        &[ComponentVal::Borrow(conn_poll)],
    )
    .unwrap();
    inst.drop_resource(&mut store, conn_poll).unwrap();
    let Some(ComponentVal::Result(Ok(Some(pair_v)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_TCP,
            "[method]tcp-socket.finish-connect",
            &[ComponentVal::Borrow(sock_h)],
        )
        .unwrap()
    else {
        panic!("finish-connect failed");
    };
    let ComponentVal::Tuple(mut pair) = *pair_v else {
        panic!("expected tuple");
    };
    let ComponentVal::Own(out_h) = pair.pop().unwrap() else {
        panic!("expected output stream");
    };
    let ComponentVal::Own(in_h) = pair.pop().unwrap() else {
        panic!("expected input stream");
    };
    let mut peer = peer_handle.join().unwrap();

    let Some(ComponentVal::Own(read_p1)) = inst
        .call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]input-stream.subscribe",
            &[ComponentVal::Borrow(in_h)],
        )
        .unwrap()
    else {
        panic!("subscribe read_p1 failed");
    };
    let Some(ComponentVal::Own(read_p2)) = inst
        .call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]input-stream.subscribe",
            &[ComponentVal::Borrow(in_h)],
        )
        .unwrap()
    else {
        panic!("subscribe read_p2 failed");
    };
    let Some(ComponentVal::Own(timer_p)) = inst
        .call_interface(
            &mut store,
            WASI_CLOCKS_MONOTONIC,
            "subscribe-duration",
            &[ComponentVal::U64(35_000_000)],
        )
        .unwrap()
    else {
        panic!("subscribe timer failed");
    };

    let t0 = Instant::now();
    let Some(ComponentVal::List(ready_timer)) = inst
        .call_interface(
            &mut store,
            WASI_IO_POLL,
            "poll",
            &[ComponentVal::List(vec![
                ComponentVal::Borrow(read_p1),
                ComponentVal::Borrow(read_p2),
                ComponentVal::Borrow(timer_p),
            ])],
        )
        .unwrap()
    else {
        panic!("poll failed");
    };
    assert_eq!(ready_timer, vec![ComponentVal::U32(2)]);
    assert!(
        t0.elapsed() >= Duration::from_millis(20),
        "duplicate TcpRead poll must sleep cleanly until timer expires: {:?}",
        t0.elapsed()
    );

    // Now write from peer after 15ms; both duplicate TcpRead indices [0, 1] must report ready.
    let writer_t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        peer.write_all(b"x").unwrap();
    });
    let Some(ComponentVal::List(ready_both)) = inst
        .call_interface(
            &mut store,
            WASI_IO_POLL,
            "poll",
            &[ComponentVal::List(vec![
                ComponentVal::Borrow(read_p1),
                ComponentVal::Borrow(read_p2),
            ])],
        )
        .unwrap()
    else {
        panic!("poll duplicate TcpRead failed");
    };
    writer_t.join().unwrap();
    assert_eq!(ready_both, vec![ComponentVal::U32(0), ComponentVal::U32(1)]);

    inst.drop_resource(&mut store, timer_p).unwrap();
    inst.drop_resource(&mut store, read_p2).unwrap();
    inst.drop_resource(&mut store, read_p1).unwrap();
    inst.drop_resource(&mut store, out_h).unwrap();
    inst.drop_resource(&mut store, in_h).unwrap();
    inst.drop_resource(&mut store, sock_h).unwrap();

    // 2. Duplicate TcpListener pollables must deduplicate cleanly without AlreadyExists spin.
    let Some(ComponentVal::Result(Ok(Some(lsock_v)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_TCP_CREATE_SOCKET,
            "create-tcp-socket",
            &[ComponentVal::enum_val(0, "ipv4")],
        )
        .unwrap()
    else {
        panic!("create listener socket");
    };
    let ComponentVal::Own(lsock_h) = *lsock_v else {
        panic!("expected listener socket");
    };
    inst.call_interface(
        &mut store,
        WASI_SOCKETS_TCP,
        "[method]tcp-socket.start-bind",
        &[
            ComponentVal::Borrow(lsock_h),
            ComponentVal::Borrow(net_h),
            ipv4_val(127, 0, 0, 1, 0),
        ],
    )
    .unwrap();
    inst.call_interface(
        &mut store,
        WASI_SOCKETS_TCP,
        "[method]tcp-socket.finish-bind",
        &[ComponentVal::Borrow(lsock_h)],
    )
    .unwrap();
    inst.call_interface(
        &mut store,
        WASI_SOCKETS_TCP,
        "[method]tcp-socket.start-listen",
        &[ComponentVal::Borrow(lsock_h)],
    )
    .unwrap();
    inst.call_interface(
        &mut store,
        WASI_SOCKETS_TCP,
        "[method]tcp-socket.finish-listen",
        &[ComponentVal::Borrow(lsock_h)],
    )
    .unwrap();
    let Some(ComponentVal::Result(Ok(Some(laddr_v)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_TCP,
            "[method]tcp-socket.local-address",
            &[ComponentVal::Borrow(lsock_h)],
        )
        .unwrap()
    else {
        panic!("local-address failed");
    };
    let lport = match laddr_v.as_ref() {
        ComponentVal::Variant {
            payload: Some(p), ..
        } => match p.as_ref() {
            ComponentVal::Record(fields) => match fields[0].1 {
                ComponentVal::U16(port) => port,
                _ => panic!("expected u16 port"),
            },
            _ => panic!("expected record"),
        },
        _ => panic!("expected variant"),
    };
    let Some(ComponentVal::Own(lp1)) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_TCP,
            "[method]tcp-socket.subscribe",
            &[ComponentVal::Borrow(lsock_h)],
        )
        .unwrap()
    else {
        panic!("subscribe lp1");
    };
    let Some(ComponentVal::Own(lp2)) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_TCP,
            "[method]tcp-socket.subscribe",
            &[ComponentVal::Borrow(lsock_h)],
        )
        .unwrap()
    else {
        panic!("subscribe lp2");
    };
    let connector = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        TcpStream::connect(("127.0.0.1", lport)).unwrap()
    });
    let Some(ComponentVal::List(ready_ls)) = inst
        .call_interface(
            &mut store,
            WASI_IO_POLL,
            "poll",
            &[ComponentVal::List(vec![
                ComponentVal::Borrow(lp1),
                ComponentVal::Borrow(lp2),
            ])],
        )
        .unwrap()
    else {
        panic!("poll duplicate listeners failed");
    };
    let _conn = connector.join().unwrap();
    assert_eq!(ready_ls, vec![ComponentVal::U32(0), ComponentVal::U32(1)]);
    inst.drop_resource(&mut store, lp2).unwrap();
    inst.drop_resource(&mut store, lp1).unwrap();
    inst.drop_resource(&mut store, lsock_h).unwrap();

    // 3. Duplicate UdpIncoming pollables must deduplicate cleanly without AlreadyExists spin.
    let Some(ComponentVal::Result(Ok(Some(usock_v)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP_CREATE_SOCKET,
            "create-udp-socket",
            &[ComponentVal::enum_val(0, "ipv4")],
        )
        .unwrap()
    else {
        panic!("create-udp-socket");
    };
    let ComponentVal::Own(usock_h) = *usock_v else {
        panic!("expected udp socket");
    };
    inst.call_interface(
        &mut store,
        WASI_SOCKETS_UDP,
        "[method]udp-socket.start-bind",
        &[
            ComponentVal::Borrow(usock_h),
            ComponentVal::Borrow(net_h),
            ipv4_val(127, 0, 0, 1, 0),
        ],
    )
    .unwrap();
    inst.call_interface(
        &mut store,
        WASI_SOCKETS_UDP,
        "[method]udp-socket.finish-bind",
        &[ComponentVal::Borrow(usock_h)],
    )
    .unwrap();
    let Some(ComponentVal::Result(Ok(Some(uaddr_v)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]udp-socket.local-address",
            &[ComponentVal::Borrow(usock_h)],
        )
        .unwrap()
    else {
        panic!("udp local-address");
    };
    let uport = match uaddr_v.as_ref() {
        ComponentVal::Variant {
            payload: Some(p), ..
        } => match p.as_ref() {
            ComponentVal::Record(fields) => match fields[0].1 {
                ComponentVal::U16(port) => port,
                _ => panic!("expected u16 port"),
            },
            _ => panic!("expected record"),
        },
        _ => panic!("expected variant"),
    };
    let Some(ComponentVal::Result(Ok(Some(upair_v)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]udp-socket.stream",
            &[ComponentVal::Borrow(usock_h), ComponentVal::none()],
        )
        .unwrap()
    else {
        panic!("udp stream");
    };
    let ComponentVal::Tuple(mut upair) = *upair_v else {
        panic!("expected udp stream pair");
    };
    let ComponentVal::Own(uout_h) = upair.pop().unwrap() else {
        panic!("expected udp outgoing");
    };
    let ComponentVal::Own(uin_h) = upair.pop().unwrap() else {
        panic!("expected udp incoming");
    };
    let Some(ComponentVal::Own(up1)) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]incoming-datagram-stream.subscribe",
            &[ComponentVal::Borrow(uin_h)],
        )
        .unwrap()
    else {
        panic!("udp subscribe 1");
    };
    let Some(ComponentVal::Own(up2)) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]incoming-datagram-stream.subscribe",
            &[ComponentVal::Borrow(uin_h)],
        )
        .unwrap()
    else {
        panic!("udp subscribe 2");
    };
    let udp_sender = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        let tx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.send_to(b"dg", ("127.0.0.1", uport)).unwrap();
    });
    let Some(ComponentVal::List(ready_udp)) = inst
        .call_interface(
            &mut store,
            WASI_IO_POLL,
            "poll",
            &[ComponentVal::List(vec![
                ComponentVal::Borrow(up1),
                ComponentVal::Borrow(up2),
            ])],
        )
        .unwrap()
    else {
        panic!("poll duplicate udp failed");
    };
    udp_sender.join().unwrap();
    assert_eq!(ready_udp, vec![ComponentVal::U32(0), ComponentVal::U32(1)]);

    inst.drop_resource(&mut store, up2).unwrap();
    inst.drop_resource(&mut store, up1).unwrap();
    inst.drop_resource(&mut store, uout_h).unwrap();
    inst.drop_resource(&mut store, uin_h).unwrap();
    inst.drop_resource(&mut store, usock_h).unwrap();
    inst.drop_resource(&mut store, net_h).unwrap();
}

#[test]
fn async_tcp_blocking_read_zero_len_deadline_and_cooperative_write_flush() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(
        &engine,
        &build_wasi_passthrough_component(&[
            WASI_CLOCKS_MONOTONIC,
            WASI_IO_POLL,
            WASI_IO_STREAMS,
            WASI_SOCKETS_INSTANCE_NETWORK,
            WASI_SOCKETS_TCP_CREATE_SOCKET,
            WASI_SOCKETS_TCP,
        ]),
    )
    .unwrap();

    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    let cfg = WasiP2Config::new()
        .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
        .with_io_timeout(Duration::from_millis(120))
        .with_async_io(true);
    add_wasi_p2_with_config_async_to_linker(&mut linker, cfg, |c| c).unwrap();

    // 1. Zero-length async `blocking-read(0)` returns immediately on an idle peer, and
    //    `blocking-read(16)` enforces `io_timeout` cooperatively without blocking sibling tasks.
    let silent_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let silent_addr = silent_listener.local_addr().unwrap();
    let silent_peer = thread::spawn(move || {
        let (peer, _) = silent_listener.accept().unwrap();
        peer
    });

    let mut s_read = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let inst_read = linker.instantiate(&mut s_read, &comp).unwrap();
    let mut s_sibling = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let inst_sibling = linker.instantiate(&mut s_sibling, &comp).unwrap();

    let rt = AsyncComponentRuntime::new();
    let sibling_elapsed = Arc::new(std::sync::Mutex::new(None));
    let sibling_elapsed_bg = Arc::clone(&sibling_elapsed);
    let start = Instant::now();

    let results = rt.run_concurrent(vec![
        Box::pin(async move {
            let Some(ComponentVal::Own(net_h)) = inst_read
                .call_interface(
                    &mut s_read,
                    WASI_SOCKETS_INSTANCE_NETWORK,
                    "instance-network",
                    &[],
                )
                .unwrap()
            else {
                panic!("net");
            };
            let Some(ComponentVal::Result(Ok(Some(sock_v)))) = inst_read
                .call_interface(
                    &mut s_read,
                    WASI_SOCKETS_TCP_CREATE_SOCKET,
                    "create-tcp-socket",
                    &[ComponentVal::enum_val(0, "ipv4")],
                )
                .unwrap()
            else {
                panic!("sock");
            };
            let ComponentVal::Own(sock_h) = *sock_v else {
                panic!("sock handle");
            };
            inst_read
                .call_interface(
                    &mut s_read,
                    WASI_SOCKETS_TCP,
                    "[method]tcp-socket.start-connect",
                    &[
                        ComponentVal::Borrow(sock_h),
                        ComponentVal::Borrow(net_h),
                        ipv4_val(127, 0, 0, 1, silent_addr.port()),
                    ],
                )
                .unwrap();
            let Some(ComponentVal::Own(sp)) = inst_read
                .call_interface(
                    &mut s_read,
                    WASI_SOCKETS_TCP,
                    "[method]tcp-socket.subscribe",
                    &[ComponentVal::Borrow(sock_h)],
                )
                .unwrap()
            else {
                panic!("sub");
            };
            inst_read
                .call_interface_async(
                    &mut s_read,
                    WASI_IO_POLL,
                    "[method]pollable.block",
                    &[ComponentVal::Borrow(sp)],
                )
                .await
                .unwrap();
            inst_read.drop_resource(&mut s_read, sp).unwrap();
            let Some(ComponentVal::Result(Ok(Some(pair_v)))) = inst_read
                .call_interface(
                    &mut s_read,
                    WASI_SOCKETS_TCP,
                    "[method]tcp-socket.finish-connect",
                    &[ComponentVal::Borrow(sock_h)],
                )
                .unwrap()
            else {
                panic!("finish-connect");
            };
            let ComponentVal::Tuple(mut pair) = *pair_v else {
                panic!("tuple");
            };
            let ComponentVal::Own(out_h) = pair.pop().unwrap() else {
                panic!("out");
            };
            let ComponentVal::Own(in_h) = pair.pop().unwrap() else {
                panic!("in");
            };

            // Zero-length blocking-read must return Ok([]) immediately without waiting!
            let t_zero = Instant::now();
            let zero_res = inst_read
                .call_interface_async(
                    &mut s_read,
                    WASI_IO_STREAMS,
                    "[method]input-stream.blocking-read",
                    &[ComponentVal::Borrow(in_h), ComponentVal::U64(0)],
                )
                .await
                .unwrap();
            assert!(
                t_zero.elapsed() < Duration::from_millis(50),
                "zero-length async blocking-read stalled: {:?}",
                t_zero.elapsed()
            );
            let Some(ComponentVal::Result(Ok(Some(empty_v)))) = zero_res else {
                panic!("expected Ok([]) from zero-length read, got {zero_res:?}");
            };
            assert!(empty_v.as_bytes().unwrap().is_empty());

            // Non-zero blocking-read against silent peer must fail with last-operation-failed at
            // `io_timeout` (120ms).
            let t_timeout = Instant::now();
            let timeout_res = inst_read
                .call_interface_async(
                    &mut s_read,
                    WASI_IO_STREAMS,
                    "[method]input-stream.blocking-read",
                    &[ComponentVal::Borrow(in_h), ComponentVal::U64(16)],
                )
                .await
                .unwrap();
            let read_elapsed = t_timeout.elapsed();
            assert!(
                matches!(
                    timeout_res,
                    Some(ComponentVal::Result(Err(Some(ref v))))
                        if matches!(v.as_ref(), ComponentVal::Variant { name, .. } if name == "last-operation-failed")
                ),
                "expected last-operation-failed on silent peer timeout, got {timeout_res:?}"
            );
            assert!(
                read_elapsed < Duration::from_millis(600),
                "async blocking-read exceeded io_timeout: {read_elapsed:?}"
            );

            inst_read.drop_resource(&mut s_read, out_h).unwrap();
            inst_read.drop_resource(&mut s_read, in_h).unwrap();
            inst_read.drop_resource(&mut s_read, sock_h).unwrap();
            inst_read.drop_resource(&mut s_read, net_h).unwrap();
            "reader-done"
        }),
        Box::pin(async move {
            let Some(ComponentVal::Own(tp)) = inst_sibling
                .call_interface(
                    &mut s_sibling,
                    WASI_CLOCKS_MONOTONIC,
                    "subscribe-duration",
                    &[ComponentVal::U64(15_000_000)],
                )
                .unwrap()
            else {
                panic!("timer");
            };
            inst_sibling
                .call_interface_async(
                    &mut s_sibling,
                    WASI_IO_POLL,
                    "[method]pollable.block",
                    &[ComponentVal::Borrow(tp)],
                )
                .await
                .unwrap();
            inst_sibling.drop_resource(&mut s_sibling, tp).unwrap();
            *sibling_elapsed_bg.lock().unwrap() = Some(start.elapsed());
            "sibling-done"
        }),
    ]);
    let _keep_peer = silent_peer.join().unwrap();
    assert_eq!(results, vec!["reader-done", "sibling-done"]);
    let sib_dur = sibling_elapsed.lock().unwrap().unwrap();
    assert!(
        sib_dur < Duration::from_millis(90),
        "sibling task was blocked by async blocking-read: {sib_dur:?}"
    );

    // 2. Cooperative async `blocking-write-and-flush` + `blocking-flush` under heavy socket
    //    backpressure: write 4 MiB while the peer reader runs on the SAME single-threaded
    //    `AsyncComponentRuntime` (a blocking OS write on the executor thread would deadlock!).
    let mut linker_bp = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    let cfg_bp = WasiP2Config::new()
        .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
        .with_io_timeout(Duration::from_secs(3))
        .with_async_io(true);
    add_wasi_p2_with_config_async_to_linker(&mut linker_bp, cfg_bp, |c| c).unwrap();

    let bp_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let bp_addr = bp_listener.local_addr().unwrap();
    bp_listener.set_nonblocking(true).unwrap();

    let mut s_writer = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let inst_writer = linker_bp.instantiate(&mut s_writer, &comp).unwrap();

    const PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
    let payload: Vec<u8> = (0..PAYLOAD_BYTES)
        .map(|i| ((i.wrapping_mul(29) ^ (i >> 5)) & 0xff) as u8)
        .collect();
    let expected_payload = payload.clone();
    let accepted_stream: Arc<std::sync::Mutex<Option<TcpStream>>> =
        Arc::new(std::sync::Mutex::new(None));
    let accepted_for_reader = Arc::clone(&accepted_stream);

    // Connect asynchronously and run writer + same-thread reader concurrently.
    let bp_outs = rt.run_concurrent(vec![
        Box::pin(async move {
            let Some(ComponentVal::Own(net_h)) = inst_writer
                .call_interface(
                    &mut s_writer,
                    WASI_SOCKETS_INSTANCE_NETWORK,
                    "instance-network",
                    &[],
                )
                .unwrap()
            else {
                panic!("net");
            };
            let Some(ComponentVal::Result(Ok(Some(sock_v)))) = inst_writer
                .call_interface(
                    &mut s_writer,
                    WASI_SOCKETS_TCP_CREATE_SOCKET,
                    "create-tcp-socket",
                    &[ComponentVal::enum_val(0, "ipv4")],
                )
                .unwrap()
            else {
                panic!("sock");
            };
            let ComponentVal::Own(sock_h) = *sock_v else {
                panic!("sock_h");
            };
            inst_writer
                .call_interface(
                    &mut s_writer,
                    WASI_SOCKETS_TCP,
                    "[method]tcp-socket.start-connect",
                    &[
                        ComponentVal::Borrow(sock_h),
                        ComponentVal::Borrow(net_h),
                        ipv4_val(127, 0, 0, 1, bp_addr.port()),
                    ],
                )
                .unwrap();
            let Some(ComponentVal::Own(sp)) = inst_writer
                .call_interface(
                    &mut s_writer,
                    WASI_SOCKETS_TCP,
                    "[method]tcp-socket.subscribe",
                    &[ComponentVal::Borrow(sock_h)],
                )
                .unwrap()
            else {
                panic!("sub");
            };
            inst_writer
                .call_interface_async(
                    &mut s_writer,
                    WASI_IO_POLL,
                    "[method]pollable.block",
                    &[ComponentVal::Borrow(sp)],
                )
                .await
                .unwrap();
            inst_writer.drop_resource(&mut s_writer, sp).unwrap();
            let Some(ComponentVal::Result(Ok(Some(pair_v)))) = inst_writer
                .call_interface(
                    &mut s_writer,
                    WASI_SOCKETS_TCP,
                    "[method]tcp-socket.finish-connect",
                    &[ComponentVal::Borrow(sock_h)],
                )
                .unwrap()
            else {
                panic!("finish-connect");
            };
            let ComponentVal::Tuple(mut pair) = *pair_v else {
                panic!("tuple");
            };
            let ComponentVal::Own(out_h) = pair.pop().unwrap() else {
                panic!("out");
            };
            let ComponentVal::Own(in_h) = pair.pop().unwrap() else {
                panic!("in");
            };

            // First queue a small non-blocking write + cooperative `blocking-flush`, then stream
            // the remaining 4 MiB via cooperative `blocking-write-and-flush`!
            let Some(ComponentVal::Result(Ok(Some(permit_v)))) = inst_writer
                .call_interface(
                    &mut s_writer,
                    WASI_IO_STREAMS,
                    "[method]output-stream.check-write",
                    &[ComponentVal::Borrow(out_h)],
                )
                .unwrap()
            else {
                panic!("check-write");
            };
            let ComponentVal::U64(permit) = *permit_v else {
                panic!("expected u64 permit, got {permit_v:?}");
            };
            let prefix = (permit as usize).min(16_384);
            inst_writer
                .call_interface(
                    &mut s_writer,
                    WASI_IO_STREAMS,
                    "[method]output-stream.write",
                    &[
                        ComponentVal::Borrow(out_h),
                        ComponentVal::bytes(&payload[..prefix]),
                    ],
                )
                .unwrap();
            let flush_res = inst_writer
                .call_interface_async(
                    &mut s_writer,
                    WASI_IO_STREAMS,
                    "[method]output-stream.blocking-flush",
                    &[ComponentVal::Borrow(out_h)],
                )
                .await
                .unwrap();
            assert!(
                matches!(flush_res, Some(ComponentVal::Result(Ok(None)))),
                "async blocking-flush failed: {flush_res:?}"
            );

            let write_res = inst_writer
                .call_interface_async(
                    &mut s_writer,
                    WASI_IO_STREAMS,
                    "[method]output-stream.blocking-write-and-flush",
                    &[
                        ComponentVal::Borrow(out_h),
                        ComponentVal::bytes(&payload[prefix..]),
                    ],
                )
                .await
                .unwrap();
            assert!(
                matches!(write_res, Some(ComponentVal::Result(Ok(None)))),
                "async blocking-write-and-flush failed: {write_res:?}"
            );

            inst_writer.drop_resource(&mut s_writer, out_h).unwrap();
            inst_writer.drop_resource(&mut s_writer, in_h).unwrap();
            inst_writer.drop_resource(&mut s_writer, sock_h).unwrap();
            inst_writer.drop_resource(&mut s_writer, net_h).unwrap();
            Vec::new()
        }),
        Box::pin(async move {
            // Same-thread peer task: accept the TCP socket and drain all 4 MiB cooperatively!
            let mut peer = loop {
                match bp_listener.accept() {
                    Ok((s, _)) => {
                        s.set_nonblocking(true).unwrap();
                        break s;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        let mut yielded = false;
                        std::future::poll_fn(|cx| {
                            if yielded {
                                std::task::Poll::Ready(())
                            } else {
                                yielded = true;
                                cx.waker().wake_by_ref();
                                std::task::Poll::Pending
                            }
                        })
                        .await;
                    }
                    Err(e) => panic!("accept failed: {e}"),
                }
            };
            let mut got = Vec::with_capacity(PAYLOAD_BYTES);
            let mut tmp = [0u8; 32_768];
            while got.len() < PAYLOAD_BYTES {
                match peer.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => got.extend_from_slice(&tmp[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        // Yield back to the single-threaded executor so writer task can run!
                        let mut yielded = false;
                        std::future::poll_fn(|cx| {
                            if yielded {
                                std::task::Poll::Ready(())
                            } else {
                                yielded = true;
                                cx.waker().wake_by_ref();
                                std::task::Poll::Pending
                            }
                        })
                        .await;
                    }
                    Err(e) => panic!("peer read error: {e}"),
                }
            }
            *accepted_for_reader.lock().unwrap() = Some(peer);
            got
        }),
    ]);
    assert_eq!(bp_outs[1].len(), PAYLOAD_BYTES);
    assert_eq!(bp_outs[1], expected_payload);
}

#[test]
fn outbound_case_sensitive_method_retry_and_connect_tunnel_never_pooled() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let authority = format!("127.0.0.1:{}", addr.port());
    let accept_count = Arc::new(AtomicUsize::new(0));
    let accept_count_bg = Arc::clone(&accept_count);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);

    let srv = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let reactor = OsReactor::new().unwrap();
        let tok = ReactorToken(1);
        reactor
            .register_tcp_listener(&listener, tok, ReactorInterest::READABLE)
            .unwrap();
        let mut events = Vec::new();
        let mut keep_open_tunnels = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut conn, _)) => {
                    accept_count_bg.fetch_add(1, Ordering::SeqCst);
                    let _ = conn.set_nonblocking(false);
                    let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 2048];
                    let head_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break Some(pos + 4);
                        }
                        match conn.read(&mut tmp) {
                            Ok(0) | Err(_) => break None,
                            Ok(n) => buf.extend_from_slice(&tmp[..n]),
                        }
                    };
                    let Some(end) = head_end else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                    let req_line = head.lines().next().unwrap_or("");
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");

                    if method == "CONNECT" {
                        // Reply 200 Connection Established with NO Content-Length and keep socket
                        // open (simulating a live tunnel). Client must NOT hang for EOF and must
                        // NEVER pool this connection.
                        let _ = conn.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n");
                        let _ = conn.flush();
                        keep_open_tunnels.push(conn);
                    } else if path == "/warm-then-drop" {
                        let body = b"warmed";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                            body.len()
                        );
                        let _ = conn.write_all(resp.as_bytes());
                        let _ = conn.write_all(body);
                        let _ = conn.flush();
                        // Wait for next request byte on the pooled connection, then abruptly
                        // terminate WITHOUT responding so a non-idempotent method must fail while
                        // an idempotent uppercase method retries.
                        let mut one = [0u8; 1];
                        let _ = conn.read(&mut one);
                        drop(conn);
                    } else {
                        let body = format!("{method}:{path}");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = conn.write_all(resp.as_bytes());
                        let _ = conn.flush();
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let _ = reactor.poll(&mut events, Some(Duration::from_millis(15)));
                }
                Err(_) => break,
            }
        }
        let _ = reactor.deregister_token(tok);
    });

    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(
        &engine,
        &build_wasi_passthrough_component(&[
            WASI_IO_POLL,
            WASI_IO_STREAMS,
            WASI_HTTP_TYPES,
            WASI_HTTP_OUTGOING_HANDLER,
        ]),
    )
    .unwrap();
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    let cfg = WasiP2Config::new()
        .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
        .with_io_timeout(Duration::from_secs(2));
    add_wasi_p2_with_config_to_linker(&mut linker, cfg, |c| c).unwrap();
    let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    // 1. Warm pool with `/warm-then-drop` (`accept_count == 1`), then immediately issue lowercase
    //    `method::other("get")`: it MUST NOT be replayed on a fresh connection when the server
    //    abruptly closes the pooled socket!
    let (st_w, body_w, _) = invoke_wasi_http_request(
        &mut store,
        &inst,
        "GET",
        "http",
        &authority,
        "/warm-then-drop",
        None,
    )
    .unwrap();
    assert_eq!(st_w, 200);
    assert_eq!(body_w, b"warmed");
    assert_eq!(accept_count.load(Ordering::SeqCst), 1);

    let err_lower = invoke_wasi_http_request(
        &mut store,
        &inst,
        "get",
        "http",
        &authority,
        "/no-retry",
        None,
    )
    .unwrap_err();
    assert!(
        err_lower.0 == 7 || err_lower.0 == 25,
        "expected connection-terminated or HTTP-response-incomplete, got {err_lower:?}"
    );
    assert_eq!(
        accept_count.load(Ordering::SeqCst),
        1,
        "lowercase method::other(\"get\") MUST NOT be retried on a fresh connection"
    );

    // 2. CONNECT tunnel returns 200 immediately without waiting for EOF and is NEVER pooled.
    let t_conn = Instant::now();
    let (st_c, body_c, _) = invoke_wasi_http_request(
        &mut store,
        &inst,
        "CONNECT",
        "http",
        &authority,
        "example.com:443",
        None,
    )
    .unwrap();
    assert_eq!(st_c, 200);
    assert!(body_c.is_empty());
    assert!(
        t_conn.elapsed() < Duration::from_millis(500),
        "CONNECT 200 hung waiting for EOF: {:?}",
        t_conn.elapsed()
    );
    assert_eq!(accept_count.load(Ordering::SeqCst), 2);

    // Follow-up GET MUST open a fresh connection (`accept_count == 3`), never reusing CONNECT!
    let (st_g, body_g, _) = invoke_wasi_http_request(
        &mut store,
        &inst,
        "GET",
        "http",
        &authority,
        "/after-connect",
        None,
    )
    .unwrap();
    assert_eq!(st_g, 200);
    assert_eq!(body_g, b"GET:/after-connect");
    assert_eq!(
        accept_count.load(Ordering::SeqCst),
        3,
        "CONNECT tunnel socket MUST NOT be reused by subsequent GET"
    );

    stop.store(true, Ordering::Release);
    drop(inst);
    drop(linker);
    let _ = srv.join();
}

#[test]
fn serve_wasi_http_handles_expect_100_continue_and_rejects_oversized_before_continue() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp =
        NativeComponent::from_binary(&engine, &build_keep_alive_echo_handler_component()).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_engine = engine.clone();
    let srv_comp = comp.clone();
    let srv = thread::spawn(move || {
        let cfg = HttpServerConfig {
            wasi_config: WasiP2Config::new().with_max_http_body_bytes(64),
            max_requests: Some(3),
            keep_alive_timeout: Duration::from_secs(2),
            ..HttpServerConfig::default()
        };
        serve_wasi_http(&srv_engine, &srv_comp, listener, cfg, || {
            WasiHostCtxBuilder::new().build()
        })
        .unwrap();
    });

    // 1. Valid `Expect: 100-continue` POST: wait for `HTTP/1.1 100 Continue\r\n\r\n` BEFORE
    //    transmitting body bytes, then send a second Keep-Alive GET on the same connection.
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .write_all(
            b"POST /expect HTTP/1.1\r\nHost: localhost\r\nContent-Length: 11\r\nExpect: 100-continue\r\n\r\n",
        )
        .unwrap();
    stream.flush().unwrap();

    let mut interim = Vec::new();
    let mut byte = [0u8; 1];
    while !interim.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).unwrap();
        assert_eq!(n, 1, "expected 100 Continue interim response before EOF");
        interim.push(byte[0]);
    }
    assert_eq!(
        String::from_utf8_lossy(&interim),
        "HTTP/1.1 100 Continue\r\n\r\n"
    );

    // Now send the request body and read the 200 OK response.
    stream.write_all(b"hello world").unwrap();
    stream.flush().unwrap();

    let mut resp_head = Vec::new();
    while !resp_head.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).unwrap();
        assert_eq!(n, 1);
        resp_head.push(byte[0]);
    }
    let head_str = String::from_utf8_lossy(&resp_head);
    assert!(head_str.starts_with("HTTP/1.1 200 OK\r\n"), "{head_str}");
    let cl: usize = head_str
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("content-length") {
                v.trim().parse().ok()
            } else {
                None
            }
        })
        .unwrap();
    let mut body1 = vec![0u8; cl];
    stream.read_exact(&mut body1).unwrap();
    assert_eq!(body1, b"/expect|hello world|tr=0");

    // Second Keep-Alive request on the same connection succeeds cleanly.
    stream
        .write_all(b"GET /after-expect HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    stream.flush().unwrap();
    let mut second = String::new();
    stream.read_to_string(&mut second).unwrap();
    assert!(second.starts_with("HTTP/1.1 200 OK\r\n"), "{second}");
    assert!(second.ends_with("/after-expect||tr=0"), "{second}");

    // 2. Oversized `Content-Length` with `Expect: 100-continue` MUST be rejected BEFORE sending
    //    `100 Continue`.
    let mut stream2 = TcpStream::connect(addr).unwrap();
    stream2
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream2
        .write_all(
            b"POST /too-big HTTP/1.1\r\nHost: localhost\r\nContent-Length: 9999\r\nExpect: 100-continue\r\n\r\n",
        )
        .unwrap();
    stream2.flush().unwrap();
    let mut rejected = String::new();
    stream2.read_to_string(&mut rejected).unwrap();
    assert!(
        !rejected.contains("100 Continue"),
        "server must not send 100 Continue when Content-Length exceeds max_http_body_bytes: {rejected}"
    );
    assert!(
        rejected.starts_with("HTTP/1.1 400 Bad Request\r\n"),
        "unexpected rejection response: {rejected}"
    );

    srv.join().unwrap();
}

#[test]
fn serve_wasi_http_http10_never_chunks_trailers_and_rejects_lone_1xx_status() {
    let engine = Engine::new(&Config::new()).unwrap();

    // 1. Handler attaches response trailers; an HTTP/1.0 client MUST receive Content-Length
    //    framing (NEVER Transfer-Encoding: chunked) and Connection: close.
    let trailer_comp = NativeComponent::from_binary(
        &engine,
        &build_custom_status_and_trailer_handler_component(200, true),
    )
    .unwrap();
    let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
    let a1 = l1.local_addr().unwrap();
    let e1 = engine.clone();
    let srv1 = thread::spawn(move || {
        let cfg = HttpServerConfig {
            max_requests: Some(1),
            ..HttpServerConfig::default()
        };
        serve_wasi_http(&e1, &trailer_comp, l1, cfg, || {
            WasiHostCtxBuilder::new().build()
        })
        .unwrap();
    });

    let mut c1 = TcpStream::connect(a1).unwrap();
    c1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    c1.write_all(b"GET /http10 HTTP/1.0\r\nConnection: keep-alive\r\n\r\n")
        .unwrap();
    c1.flush().unwrap();
    let mut raw1 = String::new();
    c1.read_to_string(&mut raw1).unwrap();
    assert!(raw1.starts_with("HTTP/1.1 200 OK\r\n"), "{raw1}");
    assert!(
        !raw1.to_ascii_lowercase().contains("transfer-encoding"),
        "HTTP/1.0 response must never emit Transfer-Encoding: chunked: {raw1}"
    );
    assert!(raw1.contains("content-length: 12\r\n"), "{raw1}");
    assert!(raw1.contains("connection: close\r\n"), "{raw1}");
    assert!(raw1.ends_with("\r\n\r\npayload-body"), "{raw1}");
    srv1.join().unwrap();

    // 2. Handler emits lone 103 Early Hints status; single-response HTTP/1.1 server MUST reject
    //    it with 500 Internal Server Error + Connection: close instead of emitting a lone 1xx and
    //    looping for a keep-alive request.
    let info_comp = NativeComponent::from_binary(
        &engine,
        &build_custom_status_and_trailer_handler_component(103, false),
    )
    .unwrap();
    let l2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let a2 = l2.local_addr().unwrap();
    let e2 = engine.clone();
    let srv2 = thread::spawn(move || {
        let cfg = HttpServerConfig {
            max_requests: Some(1),
            ..HttpServerConfig::default()
        };
        serve_wasi_http(&e2, &info_comp, l2, cfg, || {
            WasiHostCtxBuilder::new().build()
        })
        .unwrap();
    });

    let mut c2 = TcpStream::connect(a2).unwrap();
    c2.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    c2.write_all(b"GET /info HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
        .unwrap();
    c2.flush().unwrap();
    let mut raw2 = String::new();
    c2.read_to_string(&mut raw2).unwrap();
    assert!(
        raw2.starts_with("HTTP/1.1 500 Internal Server Error\r\n"),
        "lone 1xx handler status must become 500 Internal Server Error: {raw2}"
    );
    assert!(raw2.contains("connection: close\r\n"), "{raw2}");
    srv2.join().unwrap();
}
