#![forbid(unsafe_code)]
//! Integration tests for Track 2 (`wtime v0.6.0`):
//! 1. Multi-core worker scaling (`HttpServerConfig::workers`) serving 64 concurrent Keep-Alive
//!    clients across 4 OS worker threads with coordinated `max_requests` & `shutdown` cleanup.
//! 2. True incremental SSE / chunked HTTP/1.1 response streaming (zero post-completion buffering,
//!    trailers, Keep-Alive connection reuse, and HTTP/1.0 raw fallback without chunking).
//! 3. True incremental streaming of large chunked incoming request bodies with bounded backpressure,
//!    incremental FNV-1a hashing in Wasm, trailers, Keep-Alive reuse, and `max_http_body_bytes`
//!    enforcement.
//! 4. Inbound HTTPS TLS 1.3 server termination (`TlsServerConfig`, multi-worker HTTPS Keep-Alive,
//!    incremental streaming + trailers over TLS 1.3, slow/non-TLS client isolation, and explicit
//!    error when built without `--features tls`).

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{Config, Engine};
use wtime_component_host::wasi_http::TlsServerConfig;
use wtime_component_host::{
    COMPONENT_HEADER, CORE_WASM_HEADER, HttpServerConfig, NativeComponent, WASI_CLI_STDOUT,
    WASI_CLOCKS_MONOTONIC, WASI_HTTP_INCOMING_HANDLER, WASI_HTTP_TYPES, WASI_IO_POLL,
    WASI_IO_STREAMS, WasiHostCtxBuilder, WasiP2Config, serve_wasi_http, serve_wasi_http_fallible,
};
use wtime_wasi_host::MemoryPipe;

// =============================================================================
// Minimal Zero-Dep Core Wasm & Component Builders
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

fn push_leb_i64(out: &mut Vec<u8>, mut v: i64) {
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
    push_leb_i64(b, v);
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

    /// Ring-resetting `cabi_realloc` so streaming readers can process arbitrarily large request
    /// bodies inside fixed linear memory without running out of heap space.
    fn add_ring_realloc(&mut self, start_offset: i32, limit_offset: i32) {
        let g = self.global_i32(true, start_offset);
        let ty = self.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
        let mut b = Vec::new();
        // local 4 = aligned ptr
        push_global_get(&mut b, g);
        push_local_get(&mut b, 2);
        push_i32_const(&mut b, 1);
        b.push(0x6b);
        b.push(0x6a);
        push_i32_const(&mut b, 0);
        push_local_get(&mut b, 2);
        b.push(0x6b);
        b.push(0x71);
        push_local_set(&mut b, 4);
        // if (ptr + new_size > limit_offset) { ptr = start_offset; }
        push_local_get(&mut b, 4);
        push_local_get(&mut b, 3);
        b.push(0x6a);
        push_i32_const(&mut b, limit_offset);
        b.push(0x4b); // i32.gt_u
        b.extend_from_slice(&[0x04, 0x40]); // if
        push_i32_const(&mut b, start_offset);
        push_local_set(&mut b, 4);
        b.push(0x0b); // end if
        push_local_get(&mut b, 4);
        push_local_get(&mut b, 3);
        b.push(0x6a);
        push_global_set(&mut b, g);
        push_local_get(&mut b, 4);
        b.push(0x0b);
        let f = self.func(ty, &[(1, CORE_I32)], b);
        self.export_func("cabi_realloc", f);
    }

    fn finish(&self) -> Vec<u8> {
        let mut out = CORE_WASM_HEADER.to_vec();
        if !self.types.is_empty() {
            let mut p = Vec::new();
            push_leb_u32(&mut p, self.types.len() as u32);
            for (params, results) in &self.types {
                p.push(0x60);
                push_leb_u32(&mut p, params.len() as u32);
                p.extend_from_slice(params);
                push_leb_u32(&mut p, results.len() as u32);
                p.extend_from_slice(results);
            }
            push_section(&mut out, 1, &p);
        }
        if !self.imports.is_empty() {
            let mut p = Vec::new();
            push_leb_u32(&mut p, self.imports.len() as u32);
            for (m, n, k) in &self.imports {
                push_str(&mut p, m);
                push_str(&mut p, n);
                match *k {
                    CoreImportKind::Func(ty) => {
                        p.push(0x00);
                        push_leb_u32(&mut p, ty);
                    }
                    CoreImportKind::Memory(min_pages) => {
                        p.push(0x02);
                        p.push(0x00);
                        push_leb_u32(&mut p, min_pages);
                    }
                }
            }
            push_section(&mut out, 2, &p);
        }
        if !self.funcs.is_empty() {
            let mut p = Vec::new();
            push_leb_u32(&mut p, self.funcs.len() as u32);
            for (ty, _, _) in &self.funcs {
                push_leb_u32(&mut p, *ty);
            }
            push_section(&mut out, 3, &p);
        }
        if !self.memories.is_empty() {
            let mut p = Vec::new();
            push_leb_u32(&mut p, self.memories.len() as u32);
            for min in &self.memories {
                p.push(0x00);
                push_leb_u32(&mut p, *min);
            }
            push_section(&mut out, 5, &p);
        }
        if !self.globals.is_empty() {
            let mut p = Vec::new();
            push_leb_u32(&mut p, self.globals.len() as u32);
            for &(vt, mutable, init) in &self.globals {
                p.push(vt);
                p.push(u8::from(mutable));
                push_i32_const(&mut p, init);
                p.push(0x0b);
            }
            push_section(&mut out, 6, &p);
        }
        if !self.exports.is_empty() {
            let mut p = Vec::new();
            push_leb_u32(&mut p, self.exports.len() as u32);
            for (name, kind, idx) in &self.exports {
                push_str(&mut p, name);
                p.push(*kind);
                push_leb_u32(&mut p, *idx);
            }
            push_section(&mut out, 7, &p);
        }
        if !self.funcs.is_empty() {
            let mut p = Vec::new();
            push_leb_u32(&mut p, self.funcs.len() as u32);
            for (_, locals, body) in &self.funcs {
                let mut fb = Vec::new();
                push_leb_u32(&mut fb, locals.len() as u32);
                for &(cnt, vt) in locals {
                    push_leb_u32(&mut fb, cnt);
                    fb.push(vt);
                }
                fb.extend_from_slice(body);
                push_leb_u32(&mut p, fb.len() as u32);
                p.extend_from_slice(&fb);
            }
            push_section(&mut out, 10, &p);
        }
        if !self.data.is_empty() {
            let mut p = Vec::new();
            push_leb_u32(&mut p, self.data.len() as u32);
            for (offset, bytes) in &self.data {
                p.push(0x00);
                push_i32_const(&mut p, *offset as i32);
                p.push(0x0b);
                push_leb_u32(&mut p, bytes.len() as u32);
                p.extend_from_slice(bytes);
            }
            push_section(&mut out, 11, &p);
        }
        out
    }
}

#[derive(Clone, Copy)]
enum ValTypeEnc {
    Idx(u32),
}

impl ValTypeEnc {
    fn encode(self, out: &mut Vec<u8>) {
        match self {
            Self::Idx(i) => push_leb_i64(out, i64::from(i)),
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
    fn encode(self, out: &mut Vec<u8>) {
        match self {
            Self::Utf8 => out.push(0x00),
            Self::Memory(m) => {
                out.push(0x03);
                push_leb_u32(out, m);
            }
            Self::Realloc(f) => {
                out.push(0x04);
                push_leb_u32(out, f);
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
        push_leb_u32(&mut p, 1);
        p.push(0x00);
        push_leb_u32(&mut p, module_idx);
        push_leb_u32(&mut p, args.len() as u32);
        for &(name, inst_idx) in args {
            push_str(&mut p, name);
            p.push(0x12);
            push_leb_u32(&mut p, inst_idx);
        }
        push_section(&mut self.bytes, 2, &p);
        idx
    }

    fn core_instance_from_exports(&mut self, items: &[(&str, u8, u32)]) -> u32 {
        let idx = self.core_instances;
        self.core_instances += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x01);
        push_leb_u32(&mut p, items.len() as u32);
        for &(name, sort, item_idx) in items {
            push_str(&mut p, name);
            p.push(sort);
            push_leb_u32(&mut p, item_idx);
        }
        push_section(&mut self.bytes, 2, &p);
        idx
    }

    fn instance_from_exports(&mut self, items: &[(&str, u8, u32)]) -> u32 {
        let idx = self.comp_instances;
        self.comp_instances += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x01);
        push_leb_u32(&mut p, items.len() as u32);
        for &(name, sort, item_idx) in items {
            p.push(0x00);
            push_str(&mut p, name);
            p.push(sort);
            push_leb_u32(&mut p, item_idx);
        }
        push_section(&mut self.bytes, 5, &p);
        idx
    }

    fn alias_core_func(&mut self, ci: u32, name: &str) -> u32 {
        let idx = self.core_funcs;
        self.core_funcs += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x00);
        p.push(0x00);
        p.push(0x01);
        push_leb_u32(&mut p, ci);
        push_str(&mut p, name);
        push_section(&mut self.bytes, 6, &p);
        idx
    }

    fn alias_core_memory(&mut self, ci: u32, name: &str) -> u32 {
        let idx = self.core_mems;
        self.core_mems += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x00);
        p.push(0x02);
        p.push(0x01);
        push_leb_u32(&mut p, ci);
        push_str(&mut p, name);
        push_section(&mut self.bytes, 6, &p);
        idx
    }

    fn alias_instance_func(&mut self, inst: u32, name: &str) -> u32 {
        let idx = self.comp_funcs;
        self.comp_funcs += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x01);
        p.push(0x00);
        push_leb_u32(&mut p, inst);
        push_str(&mut p, name);
        push_section(&mut self.bytes, 6, &p);
        idx
    }

    fn alias_instance_type(&mut self, inst: u32, name: &str) -> u32 {
        let idx = self.comp_types;
        self.comp_types += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x03);
        p.push(0x00);
        push_leb_u32(&mut p, inst);
        push_str(&mut p, name);
        push_section(&mut self.bytes, 6, &p);
        idx
    }

    fn empty_instance_type(&mut self) -> u32 {
        let idx = self.comp_types;
        self.comp_types += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x42);
        push_leb_u32(&mut p, 0);
        push_section(&mut self.bytes, 7, &p);
        idx
    }

    fn instance_type_with_resources(&mut self, resource_names: &[&str]) -> u32 {
        let idx = self.comp_types;
        self.comp_types += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x42);
        push_leb_u32(&mut p, resource_names.len() as u32);
        for name in resource_names {
            p.push(0x04);
            p.push(0x00);
            push_str(&mut p, name);
            p.push(0x03);
            p.push(0x01);
        }
        push_section(&mut self.bytes, 7, &p);
        idx
    }

    fn own_type(&mut self, resource_ty: u32) -> u32 {
        let idx = self.comp_types;
        self.comp_types += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x69);
        push_leb_u32(&mut p, resource_ty);
        push_section(&mut self.bytes, 7, &p);
        idx
    }

    fn func_type(&mut self, params: &[(&str, ValTypeEnc)], result: Option<ValTypeEnc>) -> u32 {
        let idx = self.comp_types;
        self.comp_types += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x40);
        push_leb_u32(&mut p, params.len() as u32);
        for &(name, ty) in params {
            push_str(&mut p, name);
            ty.encode(&mut p);
        }
        match result {
            Some(ty) => {
                p.push(0x00);
                ty.encode(&mut p);
            }
            None => {
                p.push(0x01);
                push_leb_u32(&mut p, 0);
            }
        }
        push_section(&mut self.bytes, 7, &p);
        idx
    }

    fn canon_lift(&mut self, core_func: u32, opts: &[CanonOptEnc], ty_idx: u32) -> u32 {
        let idx = self.comp_funcs;
        self.comp_funcs += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x00);
        p.push(0x00);
        push_leb_u32(&mut p, core_func);
        push_leb_u32(&mut p, opts.len() as u32);
        for opt in opts {
            opt.encode(&mut p);
        }
        push_leb_u32(&mut p, ty_idx);
        push_section(&mut self.bytes, 8, &p);
        idx
    }

    fn canon_lower(&mut self, comp_func: u32, opts: &[CanonOptEnc]) -> u32 {
        let idx = self.core_funcs;
        self.core_funcs += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x01);
        p.push(0x00);
        push_leb_u32(&mut p, comp_func);
        push_leb_u32(&mut p, opts.len() as u32);
        for opt in opts {
            opt.encode(&mut p);
        }
        push_section(&mut self.bytes, 8, &p);
        idx
    }

    fn lower_iface(&mut self, inst: u32, name: &str, opts: &[CanonOptEnc]) -> u32 {
        let f = self.alias_instance_func(inst, name);
        self.canon_lower(f, opts)
    }

    fn import_interface(&mut self, iface: &str, inst_ty: u32) -> u32 {
        let idx = self.comp_instances;
        self.comp_instances += 1;
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x01);
        push_str(&mut p, iface);
        p.push(0x05);
        push_leb_u32(&mut p, inst_ty);
        push_section(&mut self.bytes, 10, &p);
        idx
    }

    fn export_interface(&mut self, iface: &str, inst_idx: u32) {
        let mut p = Vec::new();
        push_leb_u32(&mut p, 1);
        p.push(0x01);
        push_str(&mut p, iface);
        p.push(0x05);
        push_leb_u32(&mut p, inst_idx);
        p.push(0x00);
        push_section(&mut self.bytes, 11, &p);
    }
}

// =============================================================================
// Guest Component Builders for Multi-Worker, SSE Streaming & Streaming Hasher
// =============================================================================

/// Builds a WASI HTTP `incoming-handler` component with dual behavior:
/// - Requests to paths starting with `/sse` immediately call `response-outparam.set` with
///   `content-type: text/event-stream` (NO `Content-Length`), flush `data: tick-1\n\n`, sleep
///   `delay_ms` milliseconds on `wasi:clocks/monotonic-clock`, flush `data: tick-2\n\n`, and
///   call `outgoing-body.finish` with trailer `x-stream-done: yes`.
/// - All other requests echo `"<http|https>|<path>|<body>|tr=<0|1>"` as a standard buffered
///   HTTP/1.1 Keep-Alive response.
fn build_streaming_sse_and_echo_component(delay_ms: u64) -> Vec<u8> {
    let mut m = CoreMod::new();
    m.import_memory("env", "memory", 4);

    // Static strings in low linear memory:
    // 100: "content-type" (12)
    // 120: "text/event-stream" (17)
    // 144: "data: tick-1\n\n" (14)
    // 164: "data: tick-2\n\n" (14)
    // 184: "x-stream-done" (13)
    // 200: "yes" (3)
    // 208: "http|" (5)
    // 216: "https|" (6)
    // 228: "|tr=" (4)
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

    let imp_req_path = m.import_func("http", "req-path", ty_i32_i32_void);
    let imp_req_scheme = m.import_func("http", "req-scheme", ty_i32_i32_void);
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
    let imp_sub_dur = m.import_func("clock", "subscribe-duration", ty_i64_i32);
    let imp_poll_block = m.import_func("poll", "block", ty_i32_void);

    // Helper: memcpy(dst: i32, src: i32, len: i32)
    let ty_copy = m.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let mut cb_copy = Vec::new();
    push_i32_const(&mut cb_copy, 0);
    push_local_set(&mut cb_copy, 3);
    cb_copy.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block { loop {
    push_local_get(&mut cb_copy, 3);
    push_local_get(&mut cb_copy, 2);
    cb_copy.extend_from_slice(&[0x4f, 0x0d, 0x01]); // i32.ge_u; br_if 1
    push_local_get(&mut cb_copy, 0);
    push_local_get(&mut cb_copy, 3);
    cb_copy.push(0x6a);
    push_local_get(&mut cb_copy, 1);
    push_local_get(&mut cb_copy, 3);
    cb_copy.push(0x6a);
    push_i32_load8_u(&mut cb_copy, 0);
    push_i32_store8(&mut cb_copy, 0);
    push_local_get(&mut cb_copy, 3);
    push_i32_const(&mut cb_copy, 1);
    cb_copy.push(0x6a);
    push_local_set(&mut cb_copy, 3);
    cb_copy.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b, 0x0b]);
    let f_copy = m.func(ty_copy, &[(1, CORE_I32)], cb_copy);

    // handle(req: i32 [0], outparam: i32 [1])
    // locals:
    //  2: path_ptr, 3: path_len
    //  4: in_body_h, 5: in_stream_h
    //  6: out_pos (cursor in scratch buffer at 4096)
    //  7: has_tr
    //  8: fields_h, 9: resp_h, 10: out_body_h, 11: out_stream_h
    // 12: tr_fields_h, 13: poll_h
    let mut b = Vec::new();

    // Fetch path-with-query -> ptr @ 1004, len @ 1008
    push_local_get(&mut b, 0);
    push_i32_const(&mut b, 1000);
    push_call(&mut b, imp_req_path);
    push_i32_const(&mut b, 1000);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 2);
    push_i32_const(&mut b, 1000);
    push_i32_load(&mut b, 8);
    push_local_set(&mut b, 3);

    // Check if path starts with "/sse" (len >= 4 && path[1] == 's' && path[2] == 's' && path[3] == 'e')
    push_local_get(&mut b, 3);
    push_i32_const(&mut b, 4);
    b.push(0x4f); // i32.ge_u
    b.extend_from_slice(&[0x04, 0x40]); // if len >= 4
    push_local_get(&mut b, 2);
    push_i32_load8_u(&mut b, 1);
    push_i32_const(&mut b, i32::from(b's'));
    b.push(0x46); // i32.eq
    push_local_get(&mut b, 2);
    push_i32_load8_u(&mut b, 2);
    push_i32_const(&mut b, i32::from(b's'));
    b.push(0x46);
    b.push(0x71); // i32.and
    push_local_get(&mut b, 2);
    push_i32_load8_u(&mut b, 3);
    push_i32_const(&mut b, i32::from(b'e'));
    b.push(0x46);
    b.push(0x71); // i32.and
    b.extend_from_slice(&[0x04, 0x40]); // if "/sse"
    {
        // SSE streaming branch:
        // 1. fields.new + append("content-type", "text/event-stream")
        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 8);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 100);
        push_i32_const(&mut b, 12);
        push_i32_const(&mut b, 120);
        push_i32_const(&mut b, 17);
        push_i32_const(&mut b, 1300);
        push_call(&mut b, imp_fields_append);

        // 2. outgoing-response(fields_h), status = 200
        push_local_get(&mut b, 8);
        push_call(&mut b, imp_resp_new);
        push_local_set(&mut b, 9);
        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 200);
        push_call(&mut b, imp_resp_status);
        b.push(0x1a);

        // 3. take outgoing-body + output-stream BEFORE response-outparam.set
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

        // 4. response-outparam.set(outparam, Ok(resp_h)) FIRST to begin live streaming!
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

        // 5. Write & flush chunk 1: "data: tick-1\n\n"
        push_local_get(&mut b, 11);
        push_i32_const(&mut b, 144);
        push_i32_const(&mut b, 14);
        push_i32_const(&mut b, 1360);
        push_call(&mut b, imp_bwrite);

        // 6. Sleep `delay_ms` on monotonic clock via cooperative async pollable.block()
        push_i64_const(&mut b, (delay_ms * 1_000_000) as i64);
        push_call(&mut b, imp_sub_dur);
        push_local_set(&mut b, 13);
        push_local_get(&mut b, 13);
        push_call(&mut b, imp_poll_block);

        // 7. Write & flush chunk 2: "data: tick-2\n\n"
        push_local_get(&mut b, 11);
        push_i32_const(&mut b, 164);
        push_i32_const(&mut b, 14);
        push_i32_const(&mut b, 1360);
        push_call(&mut b, imp_bwrite);

        // 8. Build trailer fields ("x-stream-done: yes") and call outgoing-body.finish(Some(tr))
        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 12);
        push_local_get(&mut b, 12);
        push_i32_const(&mut b, 184);
        push_i32_const(&mut b, 13);
        push_i32_const(&mut b, 200);
        push_i32_const(&mut b, 3);
        push_i32_const(&mut b, 1400);
        push_call(&mut b, imp_fields_append);

        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 1);
        push_local_get(&mut b, 12);
        push_i32_const(&mut b, 1384);
        push_call(&mut b, imp_out_finish);

        b.push(0x0f); // return
    }
    b.push(0x0b); // end if "/sse"
    b.push(0x0b); // end if len >= 4

    // Standard echo branch: "<http|https>|<path>|<body>|tr=<0|1>"
    push_i32_const(&mut b, 4096);
    push_local_set(&mut b, 6);

    // Check scheme: option<scheme> at 1040 -> some tag @ 1040, variant disc @ 1044 (1 = HTTPS)
    push_local_get(&mut b, 0);
    push_i32_const(&mut b, 1040);
    push_call(&mut b, imp_req_scheme);
    push_i32_const(&mut b, 1040);
    push_i32_load8_u(&mut b, 4);
    push_i32_const(&mut b, 1);
    b.push(0x46); // scheme == HTTPS
    b.extend_from_slice(&[0x04, 0x40]); // if https
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 216);
    push_i32_const(&mut b, 6);
    push_call(&mut b, f_copy);
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 6);
    b.push(0x6a);
    push_local_set(&mut b, 6);
    b.push(0x05); // else http
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 208);
    push_i32_const(&mut b, 5);
    push_call(&mut b, f_copy);
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 5);
    b.push(0x6a);
    push_local_set(&mut b, 6);
    b.push(0x0b); // end if

    // Copy path
    push_local_get(&mut b, 6);
    push_local_get(&mut b, 2);
    push_local_get(&mut b, 3);
    push_call(&mut b, f_copy);
    push_local_get(&mut b, 6);
    push_local_get(&mut b, 3);
    b.push(0x6a);
    push_local_set(&mut b, 6);

    // Append '|'
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 124);
    push_i32_store8(&mut b, 0);
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 1);
    b.push(0x6a);
    push_local_set(&mut b, 6);

    // Consume incoming body & read to EOF
    push_local_get(&mut b, 0);
    push_i32_const(&mut b, 1100);
    push_call(&mut b, imp_req_consume);
    push_i32_const(&mut b, 1100);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 4);

    push_local_get(&mut b, 4);
    push_i32_const(&mut b, 1120);
    push_call(&mut b, imp_in_stream);
    push_i32_const(&mut b, 1120);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 5);

    b.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block { loop {
    push_local_get(&mut b, 5);
    push_i64_const(&mut b, 4096);
    push_i32_const(&mut b, 1140);
    push_call(&mut b, imp_bread);
    push_i32_const(&mut b, 1140);
    push_i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x0d, 0x01]);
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
    b.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b]);

    // Check trailers
    push_local_get(&mut b, 4);
    push_call(&mut b, imp_in_finish);
    push_i32_const(&mut b, 1200);
    push_call(&mut b, imp_tr_get);
    push_i32_const(&mut b, 1200);
    push_i32_load8_u(&mut b, 24);
    push_local_set(&mut b, 7);

    // Append "|tr=" + ('0' + has_tr)
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 228);
    push_i32_const(&mut b, 4);
    push_call(&mut b, f_copy);
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 4);
    b.push(0x6a);
    push_local_set(&mut b, 6);

    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 48);
    push_local_get(&mut b, 7);
    b.push(0x6a);
    push_i32_store8(&mut b, 0);
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 1);
    b.push(0x6a);
    push_local_set(&mut b, 6);

    // Respond 200 OK buffered
    push_call(&mut b, imp_fields_new);
    push_local_set(&mut b, 8);
    push_local_get(&mut b, 8);
    push_call(&mut b, imp_resp_new);
    push_local_set(&mut b, 9);
    push_local_get(&mut b, 9);
    push_i32_const(&mut b, 200);
    push_call(&mut b, imp_resp_status);
    b.push(0x1a);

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
    b.push(0x6b);
    push_i32_const(&mut b, 1360);
    push_call(&mut b, imp_bwrite);

    push_local_get(&mut b, 10);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 1384);
    push_call(&mut b, imp_out_finish);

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

    let f_handle = m.func(ty_i32_i32_void, &[(12, CORE_I32)], b);
    m.export_func("handle", f_handle);

    let mut cb = CompBuilder::new();
    let empty = cb.empty_instance_type();
    let http_inst_ty = cb.instance_type_with_resources(&["incoming-request", "response-outparam"]);
    let i_http = cb.import_interface(WASI_HTTP_TYPES, http_inst_ty);
    let i_streams = cb.import_interface(WASI_IO_STREAMS, empty);
    let i_clock = cb.import_interface(WASI_CLOCKS_MONOTONIC, empty);
    let i_poll = cb.import_interface(WASI_IO_POLL, empty);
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

/// Builds a WASI HTTP `incoming-handler` component that incrementally streams an arbitrarily large
/// incoming request body in 4 KiB chunks inside bounded 2-page linear memory (using ring
/// `cabi_realloc`), computing a 64-bit FNV-1a hash + total byte length + trailer presence, and
/// returns `"len=<8-hex>;fnv64=<16-hex>;tr=<0|1>"` (or status `413` if `blocking-read` reports a
/// `last-operation-failed` stream error).
fn build_streaming_fnv1a_hash_component() -> Vec<u8> {
    let mut m = CoreMod::new();
    m.import_memory("env", "memory", 2);

    // Static strings in low linear memory:
    // 100: "0123456789abcdef" (16)
    // 120: "len=" (4)
    // 128: ";fnv64=" (7)
    // 140: ";tr=" (4)
    // 148: "stream-err" (10)
    m.data(100, b"0123456789abcdef");
    m.data(120, b"len=");
    m.data(128, b";fnv64=");
    m.data(140, b";tr=");
    m.data(148, b"stream-err");

    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let ty_i32_i32_void = m.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_i32_i32_i32 = m.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_i32_i64_i32_void = m.ty(&[CORE_I32, CORE_I64, CORE_I32], &[]);
    let ty_bwrite = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_out_fin = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_out_set = m.ty(
        &[
            CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I64, CORE_I32, CORE_I32, CORE_I32,
            CORE_I32,
        ],
        &[],
    );

    let imp_req_consume = m.import_func("http", "req-consume", ty_i32_i32_void);
    let imp_in_stream = m.import_func("http", "in-stream", ty_i32_i32_void);
    let imp_in_finish = m.import_func("http", "in-finish", ty_i32_i32);
    let imp_tr_get = m.import_func("http", "tr-get", ty_i32_i32_void);
    let imp_fields_new = m.import_func("http", "fields-new", ty_void_i32);
    let imp_resp_new = m.import_func("http", "resp-new", ty_i32_i32);
    let imp_resp_status = m.import_func("http", "resp-set-status", ty_i32_i32_i32);
    let imp_resp_body = m.import_func("http", "resp-body", ty_i32_i32_void);
    let imp_out_write = m.import_func("http", "out-body-write", ty_i32_i32_void);
    let imp_out_finish = m.import_func("http", "out-body-finish", ty_out_fin);
    let imp_out_set = m.import_func("http", "outparam-set", ty_out_set);
    let imp_bread = m.import_func("streams", "blocking-read", ty_i32_i64_i32_void);
    let imp_bwrite = m.import_func("streams", "blocking-write", ty_bwrite);

    // Helper: write_hex_u64(dst: i32 [0], val: i64 [1], digits: i32 [2])
    let ty_hex = m.ty(&[CORE_I32, CORE_I64, CORE_I32], &[]);
    let mut cb_hex = Vec::new();
    // local 3: i (i32)
    push_i32_const(&mut cb_hex, 0);
    push_local_set(&mut cb_hex, 3);
    cb_hex.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block { loop {
    push_local_get(&mut cb_hex, 3);
    push_local_get(&mut cb_hex, 2);
    cb_hex.extend_from_slice(&[0x4f, 0x0d, 0x01]); // i >= digits => break
    // dst[i] = hex_table[(val >> ((digits - 1 - i) * 4)) & 0xf]
    push_local_get(&mut cb_hex, 0);
    push_local_get(&mut cb_hex, 3);
    cb_hex.push(0x6a); // dst + i
    push_i32_const(&mut cb_hex, 100); // hex_table base
    push_local_get(&mut cb_hex, 1); // val
    push_local_get(&mut cb_hex, 2);
    push_i32_const(&mut cb_hex, 1);
    cb_hex.push(0x6b); // digits - 1
    push_local_get(&mut cb_hex, 3);
    cb_hex.push(0x6b); // digits - 1 - i
    push_i32_const(&mut cb_hex, 4);
    cb_hex.push(0x6c); // * 4
    cb_hex.push(0xad); // i64.extend_i32_u
    cb_hex.push(0x88); // i64.shr_u
    push_i64_const(&mut cb_hex, 0xf);
    cb_hex.push(0x83); // i64.and
    cb_hex.push(0xa7); // i32.wrap_i64
    cb_hex.push(0x6a); // 100 + nibble
    push_i32_load8_u(&mut cb_hex, 0);
    push_i32_store8(&mut cb_hex, 0);
    push_local_get(&mut cb_hex, 3);
    push_i32_const(&mut cb_hex, 1);
    cb_hex.push(0x6a);
    push_local_set(&mut cb_hex, 3);
    cb_hex.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b, 0x0b]);
    let f_hex = m.func(ty_hex, &[(1, CORE_I32)], cb_hex);

    // Helper: memcpy(dst: i32, src: i32, len: i32)
    let ty_copy = m.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let mut cb_copy = Vec::new();
    push_i32_const(&mut cb_copy, 0);
    push_local_set(&mut cb_copy, 3);
    cb_copy.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    push_local_get(&mut cb_copy, 3);
    push_local_get(&mut cb_copy, 2);
    cb_copy.extend_from_slice(&[0x4f, 0x0d, 0x01]);
    push_local_get(&mut cb_copy, 0);
    push_local_get(&mut cb_copy, 3);
    cb_copy.push(0x6a);
    push_local_get(&mut cb_copy, 1);
    push_local_get(&mut cb_copy, 3);
    cb_copy.push(0x6a);
    push_i32_load8_u(&mut cb_copy, 0);
    push_i32_store8(&mut cb_copy, 0);
    push_local_get(&mut cb_copy, 3);
    push_i32_const(&mut cb_copy, 1);
    cb_copy.push(0x6a);
    push_local_set(&mut cb_copy, 3);
    cb_copy.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b, 0x0b]);
    let f_copy = m.func(ty_copy, &[(1, CORE_I32)], cb_copy);

    // handle(req: i32 [0], outparam: i32 [1])
    // i32 locals:
    //  2: in_body_h, 3: in_stream_h, 4: chunk_ptr, 5: chunk_len, 6: idx
    //  7: has_tr, 8: stream_failed (0/1), 9: fields_h, 10: resp_h, 11: out_body_h, 12: out_stream_h
    // i64 locals:
    // 13: hash (FNV-1a 64-bit), 14: total_bytes
    let mut b = Vec::new();

    // Init FNV-1a 64-bit offset basis 0xcbf29ce484222325
    push_i64_const(&mut b, 0xcbf29ce484222325u64 as i64);
    push_local_set(&mut b, 13);
    push_i64_const(&mut b, 0);
    push_local_set(&mut b, 14);
    push_i32_const(&mut b, 0);
    push_local_set(&mut b, 8);

    // Consume incoming body & get input-stream
    push_local_get(&mut b, 0);
    push_i32_const(&mut b, 1100);
    push_call(&mut b, imp_req_consume);
    push_i32_const(&mut b, 1100);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 2);

    push_local_get(&mut b, 2);
    push_i32_const(&mut b, 1120);
    push_call(&mut b, imp_in_stream);
    push_i32_const(&mut b, 1120);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 3);

    // Loop blocking-read(4096) until Closed or LastOperationFailed
    b.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block $done { loop $rd {
    push_local_get(&mut b, 3);
    push_i64_const(&mut b, 4096);
    push_i32_const(&mut b, 1140);
    push_call(&mut b, imp_bread);
    // Result tag @ 1140: 0 = Ok(list<u8>), 1 = Err(stream-error)
    // StreamError tag @ 1144: 0 = last-operation-failed, 1 = closed
    push_i32_const(&mut b, 1140);
    push_i32_load8_u(&mut b, 0);
    b.extend_from_slice(&[0x04, 0x40]); // if Err
    push_i32_const(&mut b, 1140);
    push_i32_load8_u(&mut b, 4);
    b.push(0x45); // i32.eqz => tag == 0 (last-operation-failed)
    b.extend_from_slice(&[0x04, 0x40]);
    push_i32_const(&mut b, 1);
    push_local_set(&mut b, 8); // stream_failed = 1
    b.push(0x0b);
    b.extend_from_slice(&[0x0c, 0x02]); // br $done (depth 2: if -> loop -> block)
    b.push(0x0b); // end if

    push_i32_const(&mut b, 1140);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 4); // chunk_ptr
    push_i32_const(&mut b, 1140);
    push_i32_load(&mut b, 8);
    push_local_set(&mut b, 5); // chunk_len

    // total_bytes += chunk_len
    push_local_get(&mut b, 14);
    push_local_get(&mut b, 5);
    b.push(0xad); // i64.extend_i32_u
    b.push(0x7c); // i64.add
    push_local_set(&mut b, 14);

    // Update FNV-1a over chunk[0..chunk_len]
    push_i32_const(&mut b, 0);
    push_local_set(&mut b, 6);
    b.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block { loop {
    push_local_get(&mut b, 6);
    push_local_get(&mut b, 5);
    b.extend_from_slice(&[0x4f, 0x0d, 0x01]);
    push_local_get(&mut b, 13);
    push_local_get(&mut b, 4);
    push_local_get(&mut b, 6);
    b.push(0x6a);
    push_i32_load8_u(&mut b, 0);
    b.push(0xad); // i64.extend_i32_u
    b.push(0x85); // i64.xor
    push_i64_const(&mut b, 0x100000001b3i64);
    b.push(0x7e); // i64.mul
    push_local_set(&mut b, 13);
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 1);
    b.push(0x6a);
    push_local_set(&mut b, 6);
    b.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b]); // end inner hash loop

    b.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b]); // end outer read loop

    // Build response
    push_call(&mut b, imp_fields_new);
    push_local_set(&mut b, 9);
    push_local_get(&mut b, 9);
    push_call(&mut b, imp_resp_new);
    push_local_set(&mut b, 10);

    // If stream_failed != 0 -> return 413 with "stream-err"
    push_local_get(&mut b, 8);
    b.extend_from_slice(&[0x04, 0x40]); // if stream_failed
    {
        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 413);
        push_call(&mut b, imp_resp_status);
        b.push(0x1a);
        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 1320);
        push_call(&mut b, imp_resp_body);
        push_i32_const(&mut b, 1320);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 11);
        push_local_get(&mut b, 11);
        push_i32_const(&mut b, 1340);
        push_call(&mut b, imp_out_write);
        push_i32_const(&mut b, 1340);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 12);
        push_local_get(&mut b, 12);
        push_i32_const(&mut b, 148);
        push_i32_const(&mut b, 10);
        push_i32_const(&mut b, 1360);
        push_call(&mut b, imp_bwrite);
        push_local_get(&mut b, 11);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 1384);
        push_call(&mut b, imp_out_finish);
        push_local_get(&mut b, 1);
        push_i32_const(&mut b, 0);
        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 0);
        push_i64_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_call(&mut b, imp_out_set);
        b.push(0x0f);
    }
    b.push(0x0b);

    // Finish incoming-body and inspect trailers
    push_local_get(&mut b, 2);
    push_call(&mut b, imp_in_finish);
    push_i32_const(&mut b, 1200);
    push_call(&mut b, imp_tr_get);
    push_i32_const(&mut b, 1200);
    push_i32_load8_u(&mut b, 24);
    push_local_set(&mut b, 7);

    // Format output at address 2048:
    // "len=" (4) + 8 hex digits (8) + ";fnv64=" (7) + 16 hex digits (16) + ";tr=" (4) + digit (1) = 40 bytes
    push_i32_const(&mut b, 2048);
    push_i32_const(&mut b, 120);
    push_i32_const(&mut b, 4);
    push_call(&mut b, f_copy);

    push_i32_const(&mut b, 2052);
    push_local_get(&mut b, 14);
    push_i32_const(&mut b, 8);
    push_call(&mut b, f_hex);

    push_i32_const(&mut b, 2060);
    push_i32_const(&mut b, 128);
    push_i32_const(&mut b, 7);
    push_call(&mut b, f_copy);

    push_i32_const(&mut b, 2067);
    push_local_get(&mut b, 13);
    push_i32_const(&mut b, 16);
    push_call(&mut b, f_hex);

    push_i32_const(&mut b, 2083);
    push_i32_const(&mut b, 140);
    push_i32_const(&mut b, 4);
    push_call(&mut b, f_copy);

    push_i32_const(&mut b, 2087);
    push_i32_const(&mut b, 48);
    push_local_get(&mut b, 7);
    b.push(0x6a);
    push_i32_store8(&mut b, 0);

    // Send 200 OK
    push_local_get(&mut b, 10);
    push_i32_const(&mut b, 200);
    push_call(&mut b, imp_resp_status);
    b.push(0x1a);

    push_local_get(&mut b, 10);
    push_i32_const(&mut b, 1320);
    push_call(&mut b, imp_resp_body);
    push_i32_const(&mut b, 1320);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 11);

    push_local_get(&mut b, 11);
    push_i32_const(&mut b, 1340);
    push_call(&mut b, imp_out_write);
    push_i32_const(&mut b, 1340);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 12);

    push_local_get(&mut b, 12);
    push_i32_const(&mut b, 2048);
    push_i32_const(&mut b, 40);
    push_i32_const(&mut b, 1360);
    push_call(&mut b, imp_bwrite);

    push_local_get(&mut b, 11);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 1384);
    push_call(&mut b, imp_out_finish);

    push_local_get(&mut b, 1);
    push_i32_const(&mut b, 0);
    push_local_get(&mut b, 10);
    push_i32_const(&mut b, 0);
    push_i64_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 0);
    push_call(&mut b, imp_out_set);
    b.push(0x0b);

    let f_handle = m.func(ty_i32_i32_void, &[(11, CORE_I32), (2, CORE_I64)], b);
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
    // Strictly 2 pages (128 KiB) total linear memory — proves 256 KiB+ upload is streamed!
    mem_mod.memory(2);
    mem_mod.export_memory("memory");
    mem_mod.add_ring_realloc(8_192, 120_000);
    let cm_mem = cb.core_module(&mem_mod.finish());
    let ci_mem = cb.instantiate_core(cm_mem, &[]);
    let mem = cb.alias_core_memory(ci_mem, "memory");
    let realloc = cb.alias_core_func(ci_mem, "cabi_realloc");
    let opts = [
        CanonOptEnc::Utf8,
        CanonOptEnc::Memory(mem),
        CanonOptEnc::Realloc(realloc),
    ];

    let c_rcons = cb.lower_iface(i_http, "[method]incoming-request.consume", &opts);
    let c_istr = cb.lower_iface(i_http, "[method]incoming-body.stream", &opts);
    let c_ifin = cb.lower_iface(i_http, "[static]incoming-body.finish", &[]);
    let c_tget = cb.lower_iface(i_http, "[method]future-trailers.get", &opts);
    let c_fnew = cb.lower_iface(i_http, "[constructor]fields", &[]);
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
        ("req-consume", 0x00, c_rcons),
        ("in-stream", 0x00, c_istr),
        ("in-finish", 0x00, c_ifin),
        ("tr-get", 0x00, c_tget),
        ("fields-new", 0x00, c_fnew),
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

// =============================================================================
// Generic Client HTTP/1.1 Streaming Reader (works over plain TCP or rustls TLS)
// =============================================================================

struct StreamingHttpClient<S: Read + Write> {
    stream: S,
    buf: Vec<u8>,
    pos: usize,
}

impl<S: Read + Write> StreamingHttpClient<S> {
    fn new(stream: S) -> Self {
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

    fn fill_more(&mut self) -> io::Result<usize> {
        let mut tmp = [0u8; 4096];
        loop {
            match self.stream.read(&mut tmp) {
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    fn read_head(&mut self) -> String {
        loop {
            if let Some(idx) = self.avail().windows(4).position(|w| w == b"\r\n\r\n") {
                let end = idx + 4;
                let head = String::from_utf8(self.avail()[..end].to_vec()).unwrap();
                self.consume(end);
                return head;
            }
            let n = self.fill_more().expect("read head failed");
            assert!(n > 0, "unexpected EOF while reading HTTP response head");
        }
    }

    fn read_crlf_line(&mut self) -> String {
        loop {
            if let Some(idx) = self.avail().windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8(self.avail()[..idx].to_vec()).unwrap();
                self.consume(idx + 2);
                return line;
            }
            let n = self.fill_more().expect("read line failed");
            assert!(n > 0, "unexpected EOF while reading CRLF line");
        }
    }

    fn read_exact(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            if !self.avail().is_empty() {
                let take = self.avail().len().min(len - out.len());
                out.extend_from_slice(&self.avail()[..take]);
                self.consume(take);
            } else {
                let n = self.fill_more().expect("read exact failed");
                assert!(n > 0, "unexpected EOF in read_exact");
            }
        }
        out
    }

    /// Reads the next HTTP/1.1 chunk from a chunked response. Returns `Some(chunk_bytes)` for
    /// non-zero chunks, or `None` plus parsed trailer lines when `0\r\n` is received.
    fn read_next_chunk(&mut self) -> (Option<Vec<u8>>, Vec<String>) {
        let size_line = self.read_crlf_line();
        let hex = size_line
            .split_once(';')
            .map(|(h, _)| h)
            .unwrap_or(&size_line)
            .trim();
        let size = usize::from_str_radix(hex, 16).expect("valid chunk size hex");
        if size == 0 {
            let mut trailers = Vec::new();
            loop {
                let line = self.read_crlf_line();
                if line.is_empty() {
                    break;
                }
                trailers.push(line);
            }
            return (None, trailers);
        }
        let data = self.read_exact(size);
        let crlf = self.read_exact(2);
        assert_eq!(crlf, b"\r\n");
        (Some(data), Vec::new())
    }

    fn read_content_length_response(&mut self) -> (String, Vec<u8>) {
        let head = self.read_head();
        let cl = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or_else(|| panic!("expected content-length header in:\n{head}"));
        let body = self.read_exact(cl);
        (head, body)
    }
}

fn fnv1a_64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in data {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

// =============================================================================
// 1. Multi-Core Worker Scaling Test (4 Workers, 64 Concurrent Keep-Alive Clients)
// =============================================================================

#[test]
fn multi_worker_serves_64_concurrent_keep_alive_clients_and_shuts_down_cleanly() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp =
        NativeComponent::from_binary(&engine, &build_streaming_sse_and_echo_component(0)).unwrap();

    // (A) 4 OS worker threads serving 64 concurrent Keep-Alive clients (2 reqs each = 128 total)
    //     with coordinated atomic `max_requests` shutdown and zero hung threads.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let ctx_calls = Arc::new(AtomicUsize::new(0));
        let ctx_calls_srv = Arc::clone(&ctx_calls);

        let srv_engine = engine.clone();
        let srv_comp = comp.clone();
        let srv_thread = thread::spawn(move || {
            let cfg = HttpServerConfig {
                workers: 4,
                max_requests: Some(128),
                max_concurrent_connections: 64,
                keep_alive_timeout: Duration::from_secs(5),
                max_requests_per_connection: 10,
                ..HttpServerConfig::default()
            };
            serve_wasi_http(&srv_engine, &srv_comp, listener, cfg, move || {
                ctx_calls_srv.fetch_add(1, Ordering::Relaxed);
                WasiHostCtxBuilder::new().build()
            })
            .unwrap();
        });

        let mut handles = Vec::with_capacity(64);
        for cid in 0..64usize {
            handles.push(thread::spawn(move || {
                let stream = TcpStream::connect(addr).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut client = StreamingHttpClient::new(stream);

                // Req 1: Keep-Alive GET
                let req1 = format!("GET /w-{cid}-1 HTTP/1.1\r\nHost: localhost\r\n\r\n");
                client.stream.write_all(req1.as_bytes()).unwrap();
                let (h1, b1) = client.read_content_length_response();
                assert!(h1.starts_with("HTTP/1.1 200 OK\r\n"), "cid {cid}: {h1}");
                assert_eq!(b1, format!("http|/w-{cid}-1||tr=0").as_bytes());

                // Req 2: Keep-Alive POST on the same TCP connection
                let payload = format!("body-{cid}");
                let req2 = format!(
                    "POST /w-{cid}-2 HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                client.stream.write_all(req2.as_bytes()).unwrap();
                let (h2, b2) = client.read_content_length_response();
                assert!(h2.starts_with("HTTP/1.1 200 OK\r\n"), "cid {cid}: {h2}");
                assert!(h2.to_ascii_lowercase().contains("connection: close\r\n"));
                assert_eq!(b2, format!("http|/w-{cid}-2|{payload}|tr=0").as_bytes());
            }));
        }

        for h in handles {
            h.join().unwrap();
        }
        srv_thread.join().unwrap();
        assert_eq!(ctx_calls.load(Ordering::Relaxed), 128);
    }

    // (B) `workers: 0` (auto-detect CPUs) + cooperative `shutdown` atomic shuts down all workers.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_srv = Arc::clone(&shutdown);
        let srv_engine = engine.clone();
        let srv_comp = comp;
        let srv_thread = thread::spawn(move || {
            let cfg = HttpServerConfig {
                workers: 0,
                shutdown: Some(shutdown_srv),
                keep_alive_timeout: Duration::from_secs(5),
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
        let mut client = StreamingHttpClient::new(stream);
        client
            .stream
            .write_all(b"GET /auto-workers HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let (h, b) = client.read_content_length_response();
        assert!(h.starts_with("HTTP/1.1 200 OK\r\n"));
        assert_eq!(b, b"http|/auto-workers||tr=0");

        // Trigger coordinated shutdown while the Keep-Alive client is still idle-open!
        shutdown.store(true, Ordering::Release);
        srv_thread.join().unwrap();
    }
}

// =============================================================================
// 2. True Incremental SSE / Chunked Response Streaming & Keep-Alive Reuse
// =============================================================================

#[test]
fn streaming_sse_chunked_response_delivers_chunk1_before_chunk2_and_reuses_keep_alive() {
    let engine = Engine::new(&Config::new()).unwrap();
    // Guest sleeps 240ms between flushing chunk 1 and flushing chunk 2.
    let comp = NativeComponent::from_binary(&engine, &build_streaming_sse_and_echo_component(240))
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_engine = engine.clone();
    let srv_comp = comp;
    let srv_thread = thread::spawn(move || {
        let cfg = HttpServerConfig {
            max_requests: Some(3),
            keep_alive_timeout: Duration::from_secs(5),
            ..HttpServerConfig::default()
        };
        serve_wasi_http(&srv_engine, &srv_comp, listener, cfg, || {
            WasiHostCtxBuilder::new().build()
        })
        .unwrap();
    });

    // (A) HTTP/1.1 Keep-Alive client receives chunk 1 BEFORE chunk 2 is written, receives trailers,
    //     and reuses the exact same TCP connection for a follow-up GET request!
    {
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut client = StreamingHttpClient::new(stream);

        client
            .stream
            .write_all(b"GET /sse HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        client.stream.flush().unwrap();

        let head = client.read_head();
        let head_lc = head.to_ascii_lowercase();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "head: {head}");
        assert!(
            head_lc.contains("content-type: text/event-stream\r\n"),
            "missing SSE content-type: {head}"
        );
        assert!(
            head_lc.contains("transfer-encoding: chunked\r\n"),
            "expected chunked streaming header: {head}"
        );
        assert!(
            head_lc.contains("connection: keep-alive\r\n"),
            "expected keep-alive header: {head}"
        );

        // Read chunk 1 immediately and timestamp arrival BEFORE chunk 2 is even emitted by guest!
        let (chunk1, _) = client.read_next_chunk();
        let t_chunk1 = Instant::now();
        assert_eq!(chunk1.as_deref(), Some(&b"data: tick-1\n\n"[..]));

        // Read chunk 2 and timestamp arrival.
        let (chunk2, _) = client.read_next_chunk();
        let t_chunk2 = Instant::now();
        assert_eq!(chunk2.as_deref(), Some(&b"data: tick-2\n\n"[..]));

        let gap = t_chunk2.duration_since(t_chunk1);
        assert!(
            gap >= Duration::from_millis(120),
            "expected true zero-buffering streaming gap >= 120ms between chunk 1 and chunk 2, got {gap:?}"
        );

        // Read terminating 0-chunk and trailers.
        let (end_chunk, trailers) = client.read_next_chunk();
        assert!(end_chunk.is_none(), "expected terminating 0-chunk");
        assert!(
            trailers
                .iter()
                .any(|t| t.eq_ignore_ascii_case("x-stream-done: yes")),
            "expected x-stream-done trailer, got {trailers:?}"
        );

        // Reuse the EXACT SAME TCP connection for a follow-up Keep-Alive request!
        client
            .stream
            .write_all(b"GET /after-sse HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        client.stream.flush().unwrap();
        let (h2, b2) = client.read_content_length_response();
        assert!(h2.starts_with("HTTP/1.1 200 OK\r\n"), "h2: {h2}");
        assert!(h2.to_ascii_lowercase().contains("connection: close\r\n"));
        assert_eq!(b2, b"http|/after-sse||tr=0");

        let mut eof = [0u8; 8];
        assert_eq!(client.stream.read(&mut eof).unwrap(), 0);
    }

    // (B) HTTP/1.0 streaming client: MUST NEVER receive `Transfer-Encoding: chunked`, MUST receive
    //     chunk 1 incrementally before chunk 2, and close cleanly on completion.
    {
        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut client = StreamingHttpClient::new(stream);
        client
            .stream
            .write_all(b"GET /sse HTTP/1.0\r\n\r\n")
            .unwrap();
        client.stream.flush().unwrap();

        let head = client.read_head();
        let head_lc = head.to_ascii_lowercase();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "head: {head}");
        assert!(
            !head_lc.contains("transfer-encoding"),
            "HTTP/1.0 streaming response must NEVER emit Transfer-Encoding: {head}"
        );
        assert!(
            head_lc.contains("connection: close\r\n"),
            "HTTP/1.0 streaming response must emit Connection: close: {head}"
        );

        let first = client.read_exact(14);
        let t1 = Instant::now();
        assert_eq!(first, b"data: tick-1\n\n");

        let second = client.read_exact(14);
        let t2 = Instant::now();
        assert_eq!(second, b"data: tick-2\n\n");
        assert!(
            t2.duration_since(t1) >= Duration::from_millis(120),
            "expected incremental HTTP/1.0 streaming gap >= 120ms, got {:?}",
            t2.duration_since(t1)
        );

        // Clean EOF after completion.
        let mut rest = Vec::new();
        client.stream.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty(), "expected clean EOF, got trailing {rest:?}");
    }

    srv_thread.join().unwrap();
}

// =============================================================================
// 3. Streaming Large Incoming Chunked Request Body + Bounded Backpressure
// =============================================================================

#[test]
fn streaming_large_chunked_incoming_request_body_hashes_incrementally_and_enforces_cap() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp =
        NativeComponent::from_binary(&engine, &build_streaming_fnv1a_hash_component()).unwrap();

    // (A) Stream 256 KiB (32 chunks x 8 KiB) into a guest with ONLY 128 KiB total linear memory!
    //     Exceeds both guest RAM and INCOMING_BODY_HIGH_WATER (64 KiB), proving true incremental
    //     chunk decoding + bounded backpressure + Keep-Alive reuse.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_engine = engine.clone();
        let srv_comp = comp.clone();
        let srv = thread::spawn(move || {
            let cfg = HttpServerConfig {
                wasi_config: WasiP2Config::new().with_max_http_body_bytes(512 * 1024),
                max_requests: Some(2),
                keep_alive_timeout: Duration::from_secs(5),
                ..HttpServerConfig::default()
            };
            serve_wasi_http(&srv_engine, &srv_comp, listener, cfg, || {
                WasiHostCtxBuilder::new().build()
            })
            .unwrap();
        });

        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut client = StreamingHttpClient::new(stream);

        // Send headers first so the guest begins executing immediately while chunks stream in.
        client
            .stream
            .write_all(
                b"POST /hash HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .unwrap();
        client.stream.flush().unwrap();

        let mut all_sent = Vec::with_capacity(32 * 8192);
        for chunk_idx in 0..32u8 {
            let mut chunk = vec![0u8; 8192];
            for (i, b) in chunk.iter_mut().enumerate() {
                *b = chunk_idx
                    .wrapping_mul(31)
                    .wrapping_add((i & 0xff) as u8)
                    .wrapping_add(((i >> 8) & 0xff) as u8);
            }
            all_sent.extend_from_slice(&chunk);
            let hdr = format!("{:x}\r\n", chunk.len());
            client.stream.write_all(hdr.as_bytes()).unwrap();
            client.stream.write_all(&chunk).unwrap();
            client.stream.write_all(b"\r\n").unwrap();
            if chunk_idx % 8 == 7 {
                client.stream.flush().unwrap();
                thread::sleep(Duration::from_millis(10));
            }
        }
        client
            .stream
            .write_all(b"0\r\nX-Stream-Checksum: verified\r\n\r\n")
            .unwrap();
        client.stream.flush().unwrap();

        let expected_hash = fnv1a_64(&all_sent);
        let expected_body = format!("len={:08x};fnv64={expected_hash:016x};tr=1", all_sent.len());

        let (h1, b1) = client.read_content_length_response();
        assert!(h1.starts_with("HTTP/1.1 200 OK\r\n"), "h1: {h1}");
        assert!(
            h1.to_ascii_lowercase()
                .contains("connection: keep-alive\r\n")
        );
        assert_eq!(String::from_utf8(b1).unwrap(), expected_body);

        // Second Keep-Alive Content-Length request on the same connection.
        let body2 = b"follow-up-keepalive-payload";
        let req2 = format!(
            "POST /hash2 HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body2.len()
        );
        client.stream.write_all(req2.as_bytes()).unwrap();
        client.stream.write_all(body2).unwrap();
        client.stream.flush().unwrap();

        let (h2, b2) = client.read_content_length_response();
        assert!(h2.starts_with("HTTP/1.1 200 OK\r\n"), "h2: {h2}");
        let expected2 = format!(
            "len={:08x};fnv64={:016x};tr=0",
            body2.len(),
            fnv1a_64(body2)
        );
        assert_eq!(String::from_utf8(b2).unwrap(), expected2);

        srv.join().unwrap();
    }

    // (B) Oversized chunked streaming body strictly enforces `max_http_body_bytes` cap!
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_engine = engine.clone();
        let srv_comp = comp;
        let srv = thread::spawn(move || {
            let cfg = HttpServerConfig {
                wasi_config: WasiP2Config::new().with_max_http_body_bytes(4096),
                max_requests: Some(1),
                ..HttpServerConfig::default()
            };
            serve_wasi_http(&srv_engine, &srv_comp, listener, cfg, || {
                WasiHostCtxBuilder::new().build()
            })
            .unwrap();
        });

        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let chunk = vec![b'A'; 5000];
        let mut req =
            b"POST /too-big HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n"
                .to_vec();
        req.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        req.extend_from_slice(&chunk);
        req.extend_from_slice(b"\r\n0\r\n\r\n");
        let _ = stream.write_all(&req);
        let _ = stream.flush();

        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 413 ") || resp.starts_with("HTTP/1.1 400 "),
            "expected 413/400 rejection for oversized chunked upload, got: {resp}"
        );
        assert!(
            resp.to_ascii_lowercase().contains("connection: close\r\n"),
            "oversized upload rejection must close connection: {resp}"
        );

        srv.join().unwrap();
    }
}

// =============================================================================
// 4. Inbound HTTPS TLS 1.3 Server Termination Tests
// =============================================================================

#[cfg(not(feature = "tls"))]
#[test]
fn inbound_tls_server_without_tls_feature_returns_explicit_error() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp =
        NativeComponent::from_binary(&engine, &build_streaming_sse_and_echo_component(0)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = HttpServerConfig {
        tls_server: Some(TlsServerConfig::from_pem(b"dummy-cert", b"dummy-key")),
        ..HttpServerConfig::default()
    };
    let err = serve_wasi_http(&engine, &comp, listener, cfg, || {
        WasiHostCtxBuilder::new().build()
    })
    .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("--features tls"),
        "expected explicit --features tls error, got: {msg}"
    );
}

#[cfg(feature = "tls")]
mod https_server_e2e {
    use super::*;
    use rcgen::{CertificateParams, PublicKeyData, SignatureAlgorithm, SigningKey};
    use ring::rand::{SecureRandom, SystemRandom};
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use rustls::pki_types::ServerName;
    use rustls::{ClientConfig, ClientConnection, ProtocolVersion, RootCertStore, StreamOwned};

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
        let cert_pem = cert.pem().into_bytes();
        let key_pem = encode_pem("PRIVATE KEY", &key.pkcs8_der);
        (cert_pem, key_pem)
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
    fn inbound_https_tls13_multi_worker_keep_alive_streaming_and_bad_client_isolation() {
        let engine = Engine::new(&Config::new()).unwrap();
        let comp =
            NativeComponent::from_binary(&engine, &build_streaming_sse_and_echo_component(220))
                .unwrap();

        let (cert_pem, key_pem) =
            generate_self_signed_pem_pair(vec!["localhost".into(), "127.0.0.1".into()]);

        // Verify invalid PEM is rejected upfront before accepting connections.
        {
            let bad_listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let bad_cfg = HttpServerConfig {
                tls_server: Some(TlsServerConfig::from_pem(b"not-a-cert", b"not-a-key")),
                ..HttpServerConfig::default()
            };
            assert!(
                serve_wasi_http(&engine, &comp, bad_listener, bad_cfg, || {
                    WasiHostCtxBuilder::new().build()
                })
                .is_err()
            );
        }

        // Verify `TlsServerConfig::from_pem_files` loads PEM files cleanly.
        let tmp_dir =
            std::env::temp_dir().join(format!("wtime_streaming_https_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp_dir);
        let cert_path = tmp_dir.join("server-cert.pem");
        let key_path = tmp_dir.join("server-key.pem");
        std::fs::write(&cert_path, &cert_pem).unwrap();
        std::fs::write(&key_path, &key_pem).unwrap();
        let tls_server = TlsServerConfig::from_pem_files(&cert_path, &key_path).unwrap();
        let _ = std::fs::remove_file(&cert_path);
        let _ = std::fs::remove_file(&key_path);
        let _ = std::fs::remove_dir(&tmp_dir);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_srv = Arc::clone(&shutdown);

        let srv_engine = engine.clone();
        let srv_comp = comp;
        let srv_thread = thread::spawn(move || {
            let cfg = HttpServerConfig {
                workers: 2,
                tls_server: Some(tls_server),
                read_timeout: Duration::from_millis(450),
                write_timeout: Duration::from_secs(5),
                keep_alive_timeout: Duration::from_secs(5),
                shutdown: Some(shutdown_srv),
                ..HttpServerConfig::default()
            };
            serve_wasi_http(&srv_engine, &srv_comp, listener, cfg, || {
                WasiHostCtxBuilder::new().build()
            })
            .unwrap();
        });

        let client_cfg = build_client_config(&cert_pem);

        // (A) Single TLS 1.3 connection: GET + POST + true incremental streaming SSE with trailers
        //     + final Keep-Alive GET with `Connection: close`!
        {
            let tcp = TcpStream::connect(addr).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            tcp.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut tls_conn = ClientConnection::new(
                Arc::clone(&client_cfg),
                ServerName::try_from("localhost").unwrap(),
            )
            .unwrap();
            let mut tcp = tcp;
            while tls_conn.is_handshaking() {
                tls_conn.complete_io(&mut tcp).unwrap();
            }
            assert_eq!(
                tls_conn.protocol_version(),
                Some(ProtocolVersion::TLSv1_3),
                "expected TLS 1.3 negotiation"
            );
            assert_eq!(
                tls_conn.alpn_protocol(),
                Some(&b"http/1.1"[..]),
                "expected http/1.1 ALPN"
            );

            let tls_stream = StreamOwned::new(tls_conn, tcp);
            let mut client = StreamingHttpClient::new(tls_stream);

            // 1. Keep-Alive GET over TLS 1.3 -> verify scheme == "https"
            client
                .stream
                .write_all(b"GET /tls-get HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            client.stream.flush().unwrap();
            let (h1, b1) = client.read_content_length_response();
            assert!(h1.starts_with("HTTP/1.1 200 OK\r\n"), "h1: {h1}");
            assert!(
                h1.to_ascii_lowercase()
                    .contains("connection: keep-alive\r\n")
            );
            assert_eq!(b1, b"https|/tls-get||tr=0");

            // 2. Keep-Alive POST over SAME TLS 1.3 connection
            client
                .stream
                .write_all(
                    b"POST /tls-post HTTP/1.1\r\nHost: localhost\r\nContent-Length: 12\r\n\r\nencrypted-ok",
                )
                .unwrap();
            client.stream.flush().unwrap();
            let (h2, b2) = client.read_content_length_response();
            assert!(h2.starts_with("HTTP/1.1 200 OK\r\n"), "h2: {h2}");
            assert!(
                h2.to_ascii_lowercase()
                    .contains("connection: keep-alive\r\n")
            );
            assert_eq!(b2, b"https|/tls-post|encrypted-ok|tr=0");

            // 3. True incremental SSE chunked streaming + trailers over SAME TLS 1.3 connection!
            client
                .stream
                .write_all(b"GET /sse HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            client.stream.flush().unwrap();
            let h3 = client.read_head();
            let h3_lc = h3.to_ascii_lowercase();
            assert!(h3.starts_with("HTTP/1.1 200 OK\r\n"), "h3: {h3}");
            assert!(h3_lc.contains("transfer-encoding: chunked\r\n"));
            assert!(h3_lc.contains("content-type: text/event-stream\r\n"));
            assert!(h3_lc.contains("connection: keep-alive\r\n"));

            let (c1, _) = client.read_next_chunk();
            let t1 = Instant::now();
            assert_eq!(c1.as_deref(), Some(&b"data: tick-1\n\n"[..]));

            let (c2, _) = client.read_next_chunk();
            let t2 = Instant::now();
            assert_eq!(c2.as_deref(), Some(&b"data: tick-2\n\n"[..]));
            assert!(
                t2.duration_since(t1) >= Duration::from_millis(100),
                "expected incremental TLS streaming gap >= 100ms, got {:?}",
                t2.duration_since(t1)
            );

            let (end_c, trailers) = client.read_next_chunk();
            assert!(end_c.is_none());
            assert!(
                trailers
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case("x-stream-done: yes")),
                "missing TLS trailer: {trailers:?}"
            );

            // 4. Final Keep-Alive request on SAME TLS 1.3 connection with Connection: close
            client
                .stream
                .write_all(
                    b"GET /tls-final HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            client.stream.flush().unwrap();
            let (h4, b4) = client.read_content_length_response();
            assert!(h4.starts_with("HTTP/1.1 200 OK\r\n"), "h4: {h4}");
            assert!(h4.to_ascii_lowercase().contains("connection: close\r\n"));
            assert_eq!(b4, b"https|/tls-final||tr=0");
        }

        // (B) Plaintext garbage client + stalled slowloris TLS clients MUST NOT stall healthy
        //     sibling TLS 1.3 clients, and MUST close cleanly!
        {
            // 1. Plaintext HTTP sent to HTTPS port -> server sends TLS alert / closes cleanly.
            let mut plain = TcpStream::connect(addr).unwrap();
            plain
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            plain
                .write_all(b"GET /plain HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let mut junk = Vec::new();
            let _ = plain.read_to_end(&mut junk);

            // 2. Open 2 stalled TCP connections that send zero bytes (stalling TLS handshake).
            let mut slow1 = TcpStream::connect(addr).unwrap();
            let mut slow2 = TcpStream::connect(addr).unwrap();
            slow1
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            slow2
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();

            // 3. Concurrently run a healthy TLS 1.3 client — must complete MUCH faster than
            //    the 450ms `read_timeout` of slow1/slow2!
            let healthy_start = Instant::now();
            let mut tcp = TcpStream::connect(addr).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut tls_conn = ClientConnection::new(
                Arc::clone(&client_cfg),
                ServerName::try_from("localhost").unwrap(),
            )
            .unwrap();
            while tls_conn.is_handshaking() {
                tls_conn.complete_io(&mut tcp).unwrap();
            }
            let mut healthy = StreamingHttpClient::new(StreamOwned::new(tls_conn, tcp));
            healthy
                .stream
                .write_all(
                    b"GET /healthy-while-slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            healthy.stream.flush().unwrap();
            let (hh, hb) = healthy.read_content_length_response();
            let healthy_elapsed = healthy_start.elapsed();
            assert!(hh.starts_with("HTTP/1.1 200 OK\r\n"), "hh: {hh}");
            assert_eq!(hb, b"https|/healthy-while-slow||tr=0");
            assert!(
                healthy_elapsed < Duration::from_millis(350),
                "healthy TLS client was stalled behind slow handshake clients: {healthy_elapsed:?}"
            );

            // 4. Verify stalled TLS handshake clients are closed cleanly after `read_timeout`.
            // Fail loudly on TimedOut / WouldBlock instead of masking them with unwrap_or(0).
            for (idx, sock) in [(1, &mut slow1), (2, &mut slow2)] {
                let mut buf = [0u8; 16];
                match sock.read(&mut buf) {
                    Ok(0) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
                        ) => {}
                    other => panic!(
                        "expected stalled TLS client {idx} to close cleanly after read_timeout, got {other:?}"
                    ),
                }
            }
        }

        shutdown.store(true, Ordering::Release);
        srv_thread.join().unwrap();
    }

    #[test]
    fn tls_handshake_stalled_peer_wakes_immediately_on_max_requests_and_aborted_http10_skips_close_notify()
     {
        let engine = Engine::new(&Config::new()).unwrap();
        let (cert_pem, key_pem) =
            generate_self_signed_pem_pair(vec!["localhost".into(), "127.0.0.1".into()]);
        let client_cfg = build_client_config(&cert_pem);

        // (A) Stalled TLS handshake peer MUST wake immediately when `max_requests` stops the server
        //     instead of blocking for the full 10s `read_timeout`.
        {
            let comp =
                NativeComponent::from_binary(&engine, &build_streaming_sse_and_echo_component(0))
                    .unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let tls_server = TlsServerConfig::from_pem(cert_pem.clone(), key_pem.clone());
            let srv_engine = engine.clone();
            let srv_thread = thread::spawn(move || {
                let cfg = HttpServerConfig {
                    workers: 2,
                    max_requests: Some(1),
                    tls_server: Some(tls_server),
                    read_timeout: Duration::from_secs(10),
                    write_timeout: Duration::from_secs(5),
                    keep_alive_timeout: Duration::from_secs(10),
                    ..HttpServerConfig::default()
                };
                serve_wasi_http(&srv_engine, &comp, listener, cfg, || {
                    WasiHostCtxBuilder::new().build()
                })
                .unwrap();
            });

            // Open a stalled TCP peer that sends zero bytes (blocks in AsyncTlsHandshakeFuture).
            let mut stalled = TcpStream::connect(addr).unwrap();
            stalled
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            thread::sleep(Duration::from_millis(40));

            // Complete 1 healthy HTTPS request -> hits `max_requests: Some(1)`!
            let start = Instant::now();
            let mut tcp = TcpStream::connect(addr).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut tls_conn = ClientConnection::new(
                Arc::clone(&client_cfg),
                ServerName::try_from("localhost").unwrap(),
            )
            .unwrap();
            while tls_conn.is_handshaking() {
                tls_conn.complete_io(&mut tcp).unwrap();
            }
            let mut healthy = StreamingHttpClient::new(StreamOwned::new(tls_conn, tcp));
            healthy
                .stream
                .write_all(b"GET /cap-hit HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            healthy.stream.flush().unwrap();
            let (h, b) = healthy.read_content_length_response();
            assert!(h.starts_with("HTTP/1.1 200 OK\r\n"), "h: {h}");
            assert_eq!(b, b"https|/cap-hit||tr=0");

            srv_thread.join().unwrap();
            let elapsed = start.elapsed();
            assert!(
                elapsed < Duration::from_secs(2),
                "server with stalled TLS handshake peer took too long to stop on max_requests: {elapsed:?}"
            );

            let mut buf = [0u8; 8];
            match stalled.read(&mut buf) {
                Ok(0) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
                    ) => {}
                other => panic!("expected stalled TLS peer to close promptly, got {other:?}"),
            }
        }

        // (B) Aborted HTTP/1.0 close-delimited HTTPS streaming response MUST skip TLS
        //     `close_notify` so the TLS client observes `UnexpectedEof` (truncation) instead of
        //     a clean authenticated EOF!
        {
            let comp =
                NativeComponent::from_binary(&engine, &build_domain2_remediation_component())
                    .unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let tls_server = TlsServerConfig::from_pem(cert_pem, key_pem);
            let srv_engine = engine.clone();
            let srv_thread = thread::spawn(move || {
                let cfg = HttpServerConfig {
                    workers: 1,
                    max_requests: Some(1),
                    tls_server: Some(tls_server),
                    read_timeout: Duration::from_secs(5),
                    write_timeout: Duration::from_secs(5),
                    ..HttpServerConfig::default()
                };
                serve_wasi_http(&srv_engine, &comp, listener, cfg, || {
                    WasiHostCtxBuilder::new().build()
                })
                .unwrap();
            });

            let mut tcp = TcpStream::connect(addr).unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut tls_conn = ClientConnection::new(
                Arc::clone(&client_cfg),
                ServerName::try_from("localhost").unwrap(),
            )
            .unwrap();
            while tls_conn.is_handshaking() {
                tls_conn.complete_io(&mut tcp).unwrap();
            }
            let mut tls_stream = StreamOwned::new(tls_conn, tcp);
            tls_stream.write_all(b"GET /d HTTP/1.0\r\n\r\n").unwrap();
            tls_stream.flush().unwrap();

            let mut data = Vec::new();
            let read_res = tls_stream.read_to_end(&mut data);
            srv_thread.join().unwrap();
            let text = String::from_utf8_lossy(&data);
            assert!(
                text.contains("HTTP/1.1 200 OK\r\n") && text.contains("chunk1"),
                "expected partial HTTP/1.0 streaming body before abort, got: {text:?}"
            );
            let err = read_res.expect_err(
                "aborted close-delimited HTTPS response must skip close_notify and trigger UnexpectedEof",
            );
            assert!(
                matches!(
                    err.kind(),
                    io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                ),
                "expected UnexpectedEof / reset on aborted HTTPS stream, got {err:?}"
            );
        }
    }
}

// =============================================================================
// 5. Domain 2 Remediation Regression Tests
// =============================================================================

fn push_i64_load(b: &mut Vec<u8>, offset: u32) {
    b.push(0x29);
    b.push(3);
    push_leb_u32(b, offset);
}

/// Multi-route WASI HTTP `incoming-handler` component exercising Domain 2 edge cases, routed by
/// the single character at `path[1]`:
/// - `/f` (`incoming-body.finish` discard): consumes request body, calls `incoming-body.finish`
///   immediately without reading the body, awaits `future-trailers.subscribe()` via
///   `pollable.block()`, and responds `200 OK` with `"tr=<0|1>"`.
/// - `/e` (early response finish): responds `200 OK` `"early-ok"` and finishes `outgoing-body`
///   immediately, sleeps 40ms, then reads the entire incoming request body + trailers and writes
///   `"bytes=<8-hex>;tr=<0|1>"` to stdout.
/// - `/u` (uncommitted drop): takes `outgoing-body`, writes `"partial"`, sets `response-outparam`,
///   and returns `Ok(())` WITHOUT calling `outgoing-body.finish` before headers commit.
/// - `/d` (streaming drop): sets `response-outparam` first, flushes `"chunk1"`, sleeps 25ms, and
///   returns `Ok(())` WITHOUT calling `outgoing-body.finish` after headers committed.
/// - `/n` (no response): returns `Ok(())` without setting `response-outparam`.
/// - `/i` (ignore read error + 200): calls `blocking-read` once (ignoring error), then responds
///   `200 OK` `"guest-200"` so the server's recorded framing/size error must take precedence.
/// - `/p` (prohibited trailer): writes `"ok"`, calls `outgoing-body.finish(Some([("content-length","99")]))`,
///   writes `"fin_err=<0|1>"` to stdout, then sets `response-outparam`.
/// - `/c` (committed Content-Length + trailers): sets `Content-Length: 5`, commits streaming
///   headers by flushing `"hello"`, then calls `outgoing-body.finish(Some([("x-check","ok")]))`
///   and writes `"cl_err=<0|1>"` to stdout.
/// - `/t` (declared `Trailer` + `Content-Length`): sets both `Content-Length: 5` and
///   `Trailer: x-check`, commits streaming headers by flushing `"hello"`, then finishes with
///   trailer `x-check: ok`.
/// - `/m` (`max_http_body_bytes` check-write cap): sets `response-outparam`, checks write & writes
///   16 bytes (`"0123456789abcdef"`), calls `check-write` again (expecting terminal stream error),
///   calls `flush()` and `outgoing-body.finish(None)`, and writes `"cw=<tag>:<se>;fl=<tag>;fn=<tag>"`
///   to stdout.
/// - `/s` (`blocking-splice` destination-first): consumes incoming body, sets `response-outparam`,
///   calls `blocking-splice(out, in, 20)` twice (with `max_http_body_bytes = 10`), reads remaining
///   bytes from `in`, finishes `outgoing-body`, and writes `"s1=<2-hex>;s2=<tag>;rem=<2-hex>"` to stdout.
fn build_domain2_remediation_component() -> Vec<u8> {
    let mut m = CoreMod::new();
    m.import_memory("env", "memory", 4);

    // Static strings in low memory:
    //  100: "0123456789abcdef" (16)
    //  120: "tr=" (3)
    //  128: "early-ok" (8)
    //  140: "bytes=" (6)
    //  148: ";tr=" (4)
    //  156: "partial" (7)
    //  168: "chunk1" (6)
    //  176: "guest-200" (9)
    //  188: "ok" (2)
    //  192: "content-length" (14)
    //  208: "99" (2)
    //  212: "5" (1)
    //  216: "hello" (5)
    //  224: "x-check" (7)
    //  232: "trailer" (7)
    //  240: "fin_err=" (8)
    //  252: "cl_err=" (7)
    //  264: "cw=" (3)
    //  268: ";fl=" (4)
    //  276: ";fn=" (4)
    //  284: "s1=" (3)
    //  288: ";s2=" (4)
    //  296: ";rem=" (5)
    m.data(100, b"0123456789abcdef");
    m.data(120, b"tr=");
    m.data(128, b"early-ok");
    m.data(140, b"bytes=");
    m.data(148, b";tr=");
    m.data(156, b"partial");
    m.data(168, b"chunk1");
    m.data(176, b"guest-200");
    m.data(188, b"ok");
    m.data(192, b"content-length");
    m.data(208, b"99");
    m.data(212, b"5");
    m.data(216, b"hello");
    m.data(224, b"x-check");
    m.data(232, b"trailer");
    m.data(240, b"fin_err=");
    m.data(252, b"cl_err=");
    m.data(264, b"cw=");
    m.data(268, b";fl=");
    m.data(276, b";fn=");
    m.data(284, b"s1=");
    m.data(288, b";s2=");
    m.data(296, b";rem=");

    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let ty_i32_void = m.ty(&[CORE_I32], &[]);
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let ty_i64_i32 = m.ty(&[CORE_I64], &[CORE_I32]);
    let ty_i32_i32_void = m.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_i32_i32_i32 = m.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_i32_i64_i32_void = m.ty(&[CORE_I32, CORE_I64, CORE_I32], &[]);
    let ty_i32_i32_i64_i32_void = m.ty(&[CORE_I32, CORE_I32, CORE_I64, CORE_I32], &[]);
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
    let imp_tr_sub = m.import_func("http", "tr-sub", ty_i32_i32);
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
    let imp_check_write = m.import_func("streams", "check-write", ty_i32_i32_void);
    let imp_write = m.import_func("streams", "write", ty_bwrite);
    let imp_flush = m.import_func("streams", "flush", ty_i32_i32_void);
    let imp_bwrite = m.import_func("streams", "blocking-write", ty_bwrite);
    let imp_bsplice = m.import_func("streams", "blocking-splice", ty_i32_i32_i64_i32_void);
    let imp_sub_dur = m.import_func("clock", "subscribe-duration", ty_i64_i32);
    let imp_poll_block = m.import_func("poll", "block", ty_i32_void);
    let imp_stdout = m.import_func("cli", "get-stdout", ty_void_i32);

    // Helper: write_hex_u32(dst: i32 [0], val: i32 [1], digits: i32 [2])
    let ty_hex = m.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let mut cb_hex = Vec::new();
    push_i32_const(&mut cb_hex, 0);
    push_local_set(&mut cb_hex, 3);
    cb_hex.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    push_local_get(&mut cb_hex, 3);
    push_local_get(&mut cb_hex, 2);
    cb_hex.extend_from_slice(&[0x4f, 0x0d, 0x01]);
    push_local_get(&mut cb_hex, 0);
    push_local_get(&mut cb_hex, 3);
    cb_hex.push(0x6a);
    push_i32_const(&mut cb_hex, 100);
    push_local_get(&mut cb_hex, 1);
    push_local_get(&mut cb_hex, 2);
    push_i32_const(&mut cb_hex, 1);
    cb_hex.push(0x6b);
    push_local_get(&mut cb_hex, 3);
    cb_hex.push(0x6b);
    push_i32_const(&mut cb_hex, 4);
    cb_hex.push(0x6c);
    cb_hex.push(0x76); // i32.shr_u
    push_i32_const(&mut cb_hex, 0xf);
    cb_hex.push(0x71);
    cb_hex.push(0x6a);
    push_i32_load8_u(&mut cb_hex, 0);
    push_i32_store8(&mut cb_hex, 0);
    push_local_get(&mut cb_hex, 3);
    push_i32_const(&mut cb_hex, 1);
    cb_hex.push(0x6a);
    push_local_set(&mut cb_hex, 3);
    cb_hex.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b, 0x0b]);
    let f_hex = m.func(ty_hex, &[(1, CORE_I32)], cb_hex);

    // Helper: memcpy(dst: i32, src: i32, len: i32)
    let ty_copy = m.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let mut cb_copy = Vec::new();
    push_i32_const(&mut cb_copy, 0);
    push_local_set(&mut cb_copy, 3);
    cb_copy.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    push_local_get(&mut cb_copy, 3);
    push_local_get(&mut cb_copy, 2);
    cb_copy.extend_from_slice(&[0x4f, 0x0d, 0x01]);
    push_local_get(&mut cb_copy, 0);
    push_local_get(&mut cb_copy, 3);
    cb_copy.push(0x6a);
    push_local_get(&mut cb_copy, 1);
    push_local_get(&mut cb_copy, 3);
    cb_copy.push(0x6a);
    push_i32_load8_u(&mut cb_copy, 0);
    push_i32_store8(&mut cb_copy, 0);
    push_local_get(&mut cb_copy, 3);
    push_i32_const(&mut cb_copy, 1);
    cb_copy.push(0x6a);
    push_local_set(&mut cb_copy, 3);
    cb_copy.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b, 0x0b]);
    let f_copy = m.func(ty_copy, &[(1, CORE_I32)], cb_copy);

    // Helper: write_stdout(ptr: i32 [0], len: i32 [1])
    let mut cb_out = Vec::new();
    push_call(&mut cb_out, imp_stdout);
    push_local_get(&mut cb_out, 0);
    push_local_get(&mut cb_out, 1);
    push_i32_const(&mut cb_out, 1900);
    push_call(&mut cb_out, imp_bwrite);
    cb_out.push(0x0b);
    let f_stdout = m.func(ty_i32_i32_void, &[], cb_out);

    // Helper: send_ok_buffered(outparam: i32 [0], ptr: i32 [1], len: i32 [2])
    // locals: 3=fields, 4=resp, 5=out_body, 6=out_stream
    let mut cb_ok = Vec::new();
    push_call(&mut cb_ok, imp_fields_new);
    push_local_set(&mut cb_ok, 3);
    push_local_get(&mut cb_ok, 3);
    push_call(&mut cb_ok, imp_resp_new);
    push_local_set(&mut cb_ok, 4);
    push_local_get(&mut cb_ok, 4);
    push_i32_const(&mut cb_ok, 200);
    push_call(&mut cb_ok, imp_resp_status);
    cb_ok.push(0x1a);
    push_local_get(&mut cb_ok, 4);
    push_i32_const(&mut cb_ok, 1320);
    push_call(&mut cb_ok, imp_resp_body);
    push_i32_const(&mut cb_ok, 1320);
    push_i32_load(&mut cb_ok, 4);
    push_local_set(&mut cb_ok, 5);
    push_local_get(&mut cb_ok, 5);
    push_i32_const(&mut cb_ok, 1340);
    push_call(&mut cb_ok, imp_out_write);
    push_i32_const(&mut cb_ok, 1340);
    push_i32_load(&mut cb_ok, 4);
    push_local_set(&mut cb_ok, 6);
    push_local_get(&mut cb_ok, 6);
    push_local_get(&mut cb_ok, 1);
    push_local_get(&mut cb_ok, 2);
    push_i32_const(&mut cb_ok, 1360);
    push_call(&mut cb_ok, imp_bwrite);
    push_local_get(&mut cb_ok, 5);
    push_i32_const(&mut cb_ok, 0);
    push_i32_const(&mut cb_ok, 0);
    push_i32_const(&mut cb_ok, 1384);
    push_call(&mut cb_ok, imp_out_finish);
    push_local_get(&mut cb_ok, 0);
    push_i32_const(&mut cb_ok, 0);
    push_local_get(&mut cb_ok, 4);
    push_i32_const(&mut cb_ok, 0);
    push_i64_const(&mut cb_ok, 0);
    push_i32_const(&mut cb_ok, 0);
    push_i32_const(&mut cb_ok, 0);
    push_i32_const(&mut cb_ok, 0);
    push_i32_const(&mut cb_ok, 0);
    push_call(&mut cb_ok, imp_out_set);
    cb_ok.push(0x0b);
    let f_send_ok = m.func(ty_copy, &[(4, CORE_I32)], cb_ok);

    // handle(req: i32 [0], outparam: i32 [1])
    // locals:
    //  2: route_ch, 3: in_body_h, 4: in_stream_h, 5: fut_tr_h, 6: poll_h
    //  7: fields_h, 8: resp_h, 9: out_body_h, 10: out_stream_h, 11: tr_h
    // 12: acc1, 13: acc2, 14: acc3
    let mut b = Vec::new();
    push_local_get(&mut b, 0);
    push_i32_const(&mut b, 1000);
    push_call(&mut b, imp_req_path);
    push_i32_const(&mut b, 1000);
    push_i32_load(&mut b, 4);
    push_i32_load8_u(&mut b, 1);
    push_local_set(&mut b, 2);

    // Route '/f': incoming-body.finish discard >64 KiB + deliver trailers
    push_local_get(&mut b, 2);
    push_i32_const(&mut b, i32::from(b'f'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        push_local_get(&mut b, 0);
        push_i32_const(&mut b, 1100);
        push_call(&mut b, imp_req_consume);
        push_i32_const(&mut b, 1100);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 3);

        // Call incoming-body.finish immediately without reading!
        push_local_get(&mut b, 3);
        push_call(&mut b, imp_in_finish);
        push_local_set(&mut b, 5);

        push_local_get(&mut b, 5);
        push_call(&mut b, imp_tr_sub);
        push_local_set(&mut b, 6);
        push_local_get(&mut b, 6);
        push_call(&mut b, imp_poll_block);

        push_local_get(&mut b, 5);
        push_i32_const(&mut b, 1200);
        push_call(&mut b, imp_tr_get);
        push_i32_const(&mut b, 1200);
        push_i32_load8_u(&mut b, 24);
        push_local_set(&mut b, 12);

        push_i32_const(&mut b, 4096);
        push_i32_const(&mut b, 120);
        push_i32_const(&mut b, 3);
        push_call(&mut b, f_copy);
        push_i32_const(&mut b, 4099);
        push_i32_const(&mut b, 48);
        push_local_get(&mut b, 12);
        b.push(0x6a);
        push_i32_store8(&mut b, 0);

        push_local_get(&mut b, 1);
        push_i32_const(&mut b, 4096);
        push_i32_const(&mut b, 4);
        push_call(&mut b, f_send_ok);
        b.push(0x0f);
    }
    b.push(0x0b);

    // Route '/e': finish response early while handler STILL reads incoming body + trailers!
    push_local_get(&mut b, 2);
    push_i32_const(&mut b, i32::from(b'e'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        // Send finished buffered 200 OK FIRST.
        push_local_get(&mut b, 1);
        push_i32_const(&mut b, 128);
        push_i32_const(&mut b, 8);
        push_call(&mut b, f_send_ok);

        // Sleep 40ms so pump commits & transmits response while handler is still running.
        push_i64_const(&mut b, 40_000_000);
        push_call(&mut b, imp_sub_dur);
        push_local_set(&mut b, 6);
        push_local_get(&mut b, 6);
        push_call(&mut b, imp_poll_block);

        // NOW consume incoming request body and read to EOF.
        push_local_get(&mut b, 0);
        push_i32_const(&mut b, 1100);
        push_call(&mut b, imp_req_consume);
        push_i32_const(&mut b, 1100);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 3);

        push_local_get(&mut b, 3);
        push_i32_const(&mut b, 1120);
        push_call(&mut b, imp_in_stream);
        push_i32_const(&mut b, 1120);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 4);

        push_i32_const(&mut b, 0);
        push_local_set(&mut b, 12);
        b.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
        push_local_get(&mut b, 4);
        push_i64_const(&mut b, 4096);
        push_i32_const(&mut b, 1140);
        push_call(&mut b, imp_bread);
        push_i32_const(&mut b, 1140);
        push_i32_load8_u(&mut b, 0);
        b.extend_from_slice(&[0x0d, 0x01]);
        push_local_get(&mut b, 12);
        push_i32_const(&mut b, 1140);
        push_i32_load(&mut b, 8);
        b.push(0x6a);
        push_local_set(&mut b, 12);
        b.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b]);

        push_local_get(&mut b, 3);
        push_call(&mut b, imp_in_finish);
        push_local_set(&mut b, 5);
        push_local_get(&mut b, 5);
        push_call(&mut b, imp_tr_sub);
        push_local_set(&mut b, 6);
        push_local_get(&mut b, 6);
        push_call(&mut b, imp_poll_block);
        push_local_get(&mut b, 5);
        push_i32_const(&mut b, 1200);
        push_call(&mut b, imp_tr_get);
        push_i32_const(&mut b, 1200);
        push_i32_load8_u(&mut b, 24);
        push_local_set(&mut b, 13);

        // Format "bytes=<8-hex>;tr=<0|1>" (6+8+4+1 = 19 bytes) @ 4096 -> stdout
        push_i32_const(&mut b, 4096);
        push_i32_const(&mut b, 140);
        push_i32_const(&mut b, 6);
        push_call(&mut b, f_copy);
        push_i32_const(&mut b, 4102);
        push_local_get(&mut b, 12);
        push_i32_const(&mut b, 8);
        push_call(&mut b, f_hex);
        push_i32_const(&mut b, 4110);
        push_i32_const(&mut b, 148);
        push_i32_const(&mut b, 4);
        push_call(&mut b, f_copy);
        push_i32_const(&mut b, 4114);
        push_i32_const(&mut b, 48);
        push_local_get(&mut b, 13);
        b.push(0x6a);
        push_i32_store8(&mut b, 0);
        push_i32_const(&mut b, 4096);
        push_i32_const(&mut b, 19);
        push_call(&mut b, f_stdout);
        b.push(0x0f);
    }
    b.push(0x0b);

    // Route '/u': uncommitted unfinished outgoing-body dropped/returned without finish
    push_local_get(&mut b, 2);
    push_i32_const(&mut b, i32::from(b'u'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 7);
        push_local_get(&mut b, 7);
        push_call(&mut b, imp_resp_new);
        push_local_set(&mut b, 8);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 200);
        push_call(&mut b, imp_resp_status);
        b.push(0x1a);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 1320);
        push_call(&mut b, imp_resp_body);
        push_i32_const(&mut b, 1320);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 9);
        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 1340);
        push_call(&mut b, imp_out_write);
        push_i32_const(&mut b, 1340);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 10);
        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 156);
        push_i32_const(&mut b, 7);
        push_i32_const(&mut b, 1360);
        push_call(&mut b, imp_bwrite);
        push_local_get(&mut b, 1);
        push_i32_const(&mut b, 0);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 0);
        push_i64_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_call(&mut b, imp_out_set);
        // Deliberately DO NOT call outgoing-body.finish!
        b.push(0x0f);
    }
    b.push(0x0b);

    // Route '/d': streaming headers committed, chunk1 flushed, then returned WITHOUT finish
    push_local_get(&mut b, 2);
    push_i32_const(&mut b, i32::from(b'd'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 7);
        push_local_get(&mut b, 7);
        push_call(&mut b, imp_resp_new);
        push_local_set(&mut b, 8);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 200);
        push_call(&mut b, imp_resp_status);
        b.push(0x1a);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 1320);
        push_call(&mut b, imp_resp_body);
        push_i32_const(&mut b, 1320);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 9);
        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 1340);
        push_call(&mut b, imp_out_write);
        push_i32_const(&mut b, 1340);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 10);
        push_local_get(&mut b, 1);
        push_i32_const(&mut b, 0);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 0);
        push_i64_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_call(&mut b, imp_out_set);
        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 168);
        push_i32_const(&mut b, 6);
        push_i32_const(&mut b, 1360);
        push_call(&mut b, imp_bwrite);
        push_i64_const(&mut b, 25_000_000);
        push_call(&mut b, imp_sub_dur);
        push_local_set(&mut b, 6);
        push_local_get(&mut b, 6);
        push_call(&mut b, imp_poll_block);
        // Deliberately DO NOT call outgoing-body.finish!
        b.push(0x0f);
    }
    b.push(0x0b);

    // Route '/n': exit without setting response-outparam
    push_local_get(&mut b, 2);
    push_i32_const(&mut b, i32::from(b'n'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        b.push(0x0f);
    }
    b.push(0x0b);

    // Route '/i': read incoming stream once (ignoring any error), then try to return 200 OK
    push_local_get(&mut b, 2);
    push_i32_const(&mut b, i32::from(b'i'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        push_local_get(&mut b, 0);
        push_i32_const(&mut b, 1100);
        push_call(&mut b, imp_req_consume);
        push_i32_const(&mut b, 1100);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 3);
        push_local_get(&mut b, 3);
        push_i32_const(&mut b, 1120);
        push_call(&mut b, imp_in_stream);
        push_i32_const(&mut b, 1120);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 4);
        // Drain until Err (Closed or LastOperationFailed)
        b.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
        push_local_get(&mut b, 4);
        push_i64_const(&mut b, 4096);
        push_i32_const(&mut b, 1140);
        push_call(&mut b, imp_bread);
        push_i32_const(&mut b, 1140);
        push_i32_load8_u(&mut b, 0);
        b.extend_from_slice(&[0x0d, 0x01]);
        b.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b]);

        push_local_get(&mut b, 1);
        push_i32_const(&mut b, 176);
        push_i32_const(&mut b, 9);
        push_call(&mut b, f_send_ok);
        b.push(0x0f);
    }
    b.push(0x0b);

    // Route '/p': prohibited trailer ("content-length: 99") rejected by outgoing-body.finish
    push_local_get(&mut b, 2);
    push_i32_const(&mut b, i32::from(b'p'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 7);
        push_local_get(&mut b, 7);
        push_call(&mut b, imp_resp_new);
        push_local_set(&mut b, 8);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 200);
        push_call(&mut b, imp_resp_status);
        b.push(0x1a);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 1320);
        push_call(&mut b, imp_resp_body);
        push_i32_const(&mut b, 1320);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 9);
        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 1340);
        push_call(&mut b, imp_out_write);
        push_i32_const(&mut b, 1340);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 10);
        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 188);
        push_i32_const(&mut b, 2);
        push_i32_const(&mut b, 1360);
        push_call(&mut b, imp_bwrite);

        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 11);
        push_local_get(&mut b, 11);
        push_i32_const(&mut b, 192);
        push_i32_const(&mut b, 14);
        push_i32_const(&mut b, 208);
        push_i32_const(&mut b, 2);
        push_i32_const(&mut b, 1400);
        push_call(&mut b, imp_fields_append);

        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 1);
        push_local_get(&mut b, 11);
        push_i32_const(&mut b, 1384);
        push_call(&mut b, imp_out_finish);
        push_i32_const(&mut b, 1384);
        push_i32_load8_u(&mut b, 0);
        push_local_set(&mut b, 12);

        push_i32_const(&mut b, 4096);
        push_i32_const(&mut b, 240);
        push_i32_const(&mut b, 8);
        push_call(&mut b, f_copy);
        push_i32_const(&mut b, 4104);
        push_i32_const(&mut b, 48);
        push_local_get(&mut b, 12);
        b.push(0x6a);
        push_i32_store8(&mut b, 0);
        push_i32_const(&mut b, 4096);
        push_i32_const(&mut b, 9);
        push_call(&mut b, f_stdout);

        push_local_get(&mut b, 1);
        push_i32_const(&mut b, 0);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 0);
        push_i64_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_call(&mut b, imp_out_set);
        b.push(0x0f);
    }
    b.push(0x0b);

    // Route '/c': committed streaming fixed Content-Length rejects trailers at outgoing-body.finish
    push_local_get(&mut b, 2);
    push_i32_const(&mut b, i32::from(b'c'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 7);
        push_local_get(&mut b, 7);
        push_i32_const(&mut b, 192);
        push_i32_const(&mut b, 14);
        push_i32_const(&mut b, 212);
        push_i32_const(&mut b, 1);
        push_i32_const(&mut b, 1400);
        push_call(&mut b, imp_fields_append);
        push_local_get(&mut b, 7);
        push_call(&mut b, imp_resp_new);
        push_local_set(&mut b, 8);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 200);
        push_call(&mut b, imp_resp_status);
        b.push(0x1a);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 1320);
        push_call(&mut b, imp_resp_body);
        push_i32_const(&mut b, 1320);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 9);
        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 1340);
        push_call(&mut b, imp_out_write);
        push_i32_const(&mut b, 1340);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 10);
        push_local_get(&mut b, 1);
        push_i32_const(&mut b, 0);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 0);
        push_i64_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_call(&mut b, imp_out_set);
        // Commit fixed Content-Length headers by flushing "hello".
        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 216);
        push_i32_const(&mut b, 5);
        push_i32_const(&mut b, 1360);
        push_call(&mut b, imp_bwrite);

        // Now supply valid trailer -> must fail with HttpProtocolError!
        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 11);
        push_local_get(&mut b, 11);
        push_i32_const(&mut b, 224);
        push_i32_const(&mut b, 7);
        push_i32_const(&mut b, 188);
        push_i32_const(&mut b, 2);
        push_i32_const(&mut b, 1400);
        push_call(&mut b, imp_fields_append);
        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 1);
        push_local_get(&mut b, 11);
        push_i32_const(&mut b, 1384);
        push_call(&mut b, imp_out_finish);
        push_i32_const(&mut b, 1384);
        push_i32_load8_u(&mut b, 0);
        push_local_set(&mut b, 12);

        push_i32_const(&mut b, 4096);
        push_i32_const(&mut b, 252);
        push_i32_const(&mut b, 7);
        push_call(&mut b, f_copy);
        push_i32_const(&mut b, 4103);
        push_i32_const(&mut b, 48);
        push_local_get(&mut b, 12);
        b.push(0x6a);
        push_i32_store8(&mut b, 0);
        push_i32_const(&mut b, 4096);
        push_i32_const(&mut b, 8);
        push_call(&mut b, f_stdout);
        b.push(0x0f);
    }
    b.push(0x0b);

    // Route '/t': declared `Trailer: x-check` + `Content-Length: 5` prefers chunked streaming!
    push_local_get(&mut b, 2);
    push_i32_const(&mut b, i32::from(b't'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 7);
        push_local_get(&mut b, 7);
        push_i32_const(&mut b, 192);
        push_i32_const(&mut b, 14);
        push_i32_const(&mut b, 212);
        push_i32_const(&mut b, 1);
        push_i32_const(&mut b, 1400);
        push_call(&mut b, imp_fields_append);
        push_local_get(&mut b, 7);
        push_i32_const(&mut b, 232);
        push_i32_const(&mut b, 7);
        push_i32_const(&mut b, 224);
        push_i32_const(&mut b, 7);
        push_i32_const(&mut b, 1400);
        push_call(&mut b, imp_fields_append);
        push_local_get(&mut b, 7);
        push_call(&mut b, imp_resp_new);
        push_local_set(&mut b, 8);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 200);
        push_call(&mut b, imp_resp_status);
        b.push(0x1a);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 1320);
        push_call(&mut b, imp_resp_body);
        push_i32_const(&mut b, 1320);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 9);
        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 1340);
        push_call(&mut b, imp_out_write);
        push_i32_const(&mut b, 1340);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 10);
        push_local_get(&mut b, 1);
        push_i32_const(&mut b, 0);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 0);
        push_i64_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_call(&mut b, imp_out_set);
        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 216);
        push_i32_const(&mut b, 5);
        push_i32_const(&mut b, 1360);
        push_call(&mut b, imp_bwrite);

        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 11);
        push_local_get(&mut b, 11);
        push_i32_const(&mut b, 224);
        push_i32_const(&mut b, 7);
        push_i32_const(&mut b, 188);
        push_i32_const(&mut b, 2);
        push_i32_const(&mut b, 1400);
        push_call(&mut b, imp_fields_append);
        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 1);
        push_local_get(&mut b, 11);
        push_i32_const(&mut b, 1384);
        push_call(&mut b, imp_out_finish);
        b.push(0x0f);
    }
    b.push(0x0b);

    // Route '/m': max_http_body_bytes == 16 terminal check-write error while flush & finish succeed
    push_local_get(&mut b, 2);
    push_i32_const(&mut b, i32::from(b'm'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 7);
        push_local_get(&mut b, 7);
        push_call(&mut b, imp_resp_new);
        push_local_set(&mut b, 8);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 200);
        push_call(&mut b, imp_resp_status);
        b.push(0x1a);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 1320);
        push_call(&mut b, imp_resp_body);
        push_i32_const(&mut b, 1320);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 9);
        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 1340);
        push_call(&mut b, imp_out_write);
        push_i32_const(&mut b, 1340);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 10);
        push_local_get(&mut b, 1);
        push_i32_const(&mut b, 0);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 0);
        push_i64_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_call(&mut b, imp_out_set);

        // check-write -> write 16 bytes -> check-write again (must Err(last-operation-failed)!)
        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 1504);
        push_call(&mut b, imp_check_write);
        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 100);
        push_i32_const(&mut b, 16);
        push_i32_const(&mut b, 1536);
        push_call(&mut b, imp_write);

        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 1504);
        push_call(&mut b, imp_check_write);
        push_i32_const(&mut b, 1504);
        push_i32_load8_u(&mut b, 0);
        push_local_set(&mut b, 12); // cw tag (expect 1 = Err)
        push_i32_const(&mut b, 1504);
        push_i32_load8_u(&mut b, 8);
        push_local_set(&mut b, 13); // stream-error tag (expect 0 = last-op-failed)

        // flush() MUST still succeed (tag == 0)!
        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 1568);
        push_call(&mut b, imp_flush);
        push_i32_const(&mut b, 1568);
        push_i32_load8_u(&mut b, 0);
        push_local_set(&mut b, 14);

        // outgoing-body.finish(None) MUST still succeed (tag == 0)!
        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 1384);
        push_call(&mut b, imp_out_finish);

        // Format "cw=<cw>:<se>;fl=<fl>;fn=<fn>" (16 bytes) @ 4096 -> stdout
        push_i32_const(&mut b, 4096);
        push_i32_const(&mut b, 264);
        push_i32_const(&mut b, 3);
        push_call(&mut b, f_copy);
        push_i32_const(&mut b, 4099);
        push_i32_const(&mut b, 48);
        push_local_get(&mut b, 12);
        b.push(0x6a);
        push_i32_store8(&mut b, 0);
        push_i32_const(&mut b, 4100);
        push_i32_const(&mut b, i32::from(b':'));
        push_i32_store8(&mut b, 0);
        push_i32_const(&mut b, 4101);
        push_i32_const(&mut b, 48);
        push_local_get(&mut b, 13);
        b.push(0x6a);
        push_i32_store8(&mut b, 0);
        push_i32_const(&mut b, 4102);
        push_i32_const(&mut b, 268);
        push_i32_const(&mut b, 4);
        push_call(&mut b, f_copy);
        push_i32_const(&mut b, 4106);
        push_i32_const(&mut b, 48);
        push_local_get(&mut b, 14);
        b.push(0x6a);
        push_i32_store8(&mut b, 0);
        push_i32_const(&mut b, 4107);
        push_i32_const(&mut b, 276);
        push_i32_const(&mut b, 4);
        push_call(&mut b, f_copy);
        push_i32_const(&mut b, 4111);
        push_i32_const(&mut b, 48);
        push_i32_const(&mut b, 1384);
        push_i32_load8_u(&mut b, 0);
        b.push(0x6a);
        push_i32_store8(&mut b, 0);
        push_i32_const(&mut b, 4096);
        push_i32_const(&mut b, 16);
        push_call(&mut b, f_stdout);
        b.push(0x0f);
    }
    b.push(0x0b);

    // Route '/s': blocking-splice checks destination first & caps read to destination permit
    push_local_get(&mut b, 2);
    push_i32_const(&mut b, i32::from(b's'));
    b.push(0x46);
    b.extend_from_slice(&[0x04, 0x40]);
    {
        push_local_get(&mut b, 0);
        push_i32_const(&mut b, 1100);
        push_call(&mut b, imp_req_consume);
        push_i32_const(&mut b, 1100);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 3);
        push_local_get(&mut b, 3);
        push_i32_const(&mut b, 1120);
        push_call(&mut b, imp_in_stream);
        push_i32_const(&mut b, 1120);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 4);

        push_call(&mut b, imp_fields_new);
        push_local_set(&mut b, 7);
        push_local_get(&mut b, 7);
        push_call(&mut b, imp_resp_new);
        push_local_set(&mut b, 8);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 200);
        push_call(&mut b, imp_resp_status);
        b.push(0x1a);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 1320);
        push_call(&mut b, imp_resp_body);
        push_i32_const(&mut b, 1320);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 9);
        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 1340);
        push_call(&mut b, imp_out_write);
        push_i32_const(&mut b, 1340);
        push_i32_load(&mut b, 4);
        push_local_set(&mut b, 10);
        push_local_get(&mut b, 1);
        push_i32_const(&mut b, 0);
        push_local_get(&mut b, 8);
        push_i32_const(&mut b, 0);
        push_i64_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_call(&mut b, imp_out_set);

        // Pre-write 6 bytes ("chunk1") so dst has only 10 bytes remaining under max_http_body_bytes=16.
        push_local_get(&mut b, 10);
        push_i32_const(&mut b, 168);
        push_i32_const(&mut b, 6);
        push_i32_const(&mut b, 1360);
        push_call(&mut b, imp_bwrite);

        // First blocking-splice(out, in, 20) with 10 bytes remaining -> transfers exactly 10 of 16!
        push_local_get(&mut b, 10);
        push_local_get(&mut b, 4);
        push_i64_const(&mut b, 20);
        push_i32_const(&mut b, 1600);
        push_call(&mut b, imp_bsplice);
        push_i32_const(&mut b, 1600);
        push_i64_load(&mut b, 8);
        b.push(0xa7); // i32.wrap_i64
        push_local_set(&mut b, 12); // s1 count (expect 10 = 0x0a)

        // Second blocking-splice(out, in, 20) -> dst at limit, must Err BEFORE reading src!
        push_local_get(&mut b, 10);
        push_local_get(&mut b, 4);
        push_i64_const(&mut b, 20);
        push_i32_const(&mut b, 1632);
        push_call(&mut b, imp_bsplice);
        push_i32_const(&mut b, 1632);
        push_i32_load8_u(&mut b, 0);
        push_local_set(&mut b, 13); // s2 tag (expect 1 = Err)

        // Remaining untouched bytes in `in` must equal 6!
        push_i32_const(&mut b, 0);
        push_local_set(&mut b, 14);
        b.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
        push_local_get(&mut b, 4);
        push_i64_const(&mut b, 64);
        push_i32_const(&mut b, 1140);
        push_call(&mut b, imp_bread);
        push_i32_const(&mut b, 1140);
        push_i32_load8_u(&mut b, 0);
        b.extend_from_slice(&[0x0d, 0x01]);
        push_local_get(&mut b, 14);
        push_i32_const(&mut b, 1140);
        push_i32_load(&mut b, 8);
        b.push(0x6a);
        push_local_set(&mut b, 14);
        b.extend_from_slice(&[0x0c, 0x00, 0x0b, 0x0b]);

        // Finish outgoing-body cleanly.
        push_local_get(&mut b, 9);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 0);
        push_i32_const(&mut b, 1384);
        push_call(&mut b, imp_out_finish);

        // Format "s1=<2-hex>;s2=<tag>;rem=<2-hex>" (3+2+4+1+5+2 = 17 bytes) -> stdout
        push_i32_const(&mut b, 4096);
        push_i32_const(&mut b, 284);
        push_i32_const(&mut b, 3);
        push_call(&mut b, f_copy);
        push_i32_const(&mut b, 4099);
        push_local_get(&mut b, 12);
        push_i32_const(&mut b, 2);
        push_call(&mut b, f_hex);
        push_i32_const(&mut b, 4101);
        push_i32_const(&mut b, 288);
        push_i32_const(&mut b, 4);
        push_call(&mut b, f_copy);
        push_i32_const(&mut b, 4105);
        push_i32_const(&mut b, 48);
        push_local_get(&mut b, 13);
        b.push(0x6a);
        push_i32_store8(&mut b, 0);
        push_i32_const(&mut b, 4106);
        push_i32_const(&mut b, 296);
        push_i32_const(&mut b, 5);
        push_call(&mut b, f_copy);
        push_i32_const(&mut b, 4111);
        push_local_get(&mut b, 14);
        push_i32_const(&mut b, 2);
        push_call(&mut b, f_hex);
        push_i32_const(&mut b, 4096);
        push_i32_const(&mut b, 17);
        push_call(&mut b, f_stdout);
        b.push(0x0f);
    }
    b.push(0x0b);

    // Fallback: 200 OK "ok"
    push_local_get(&mut b, 1);
    push_i32_const(&mut b, 188);
    push_i32_const(&mut b, 2);
    push_call(&mut b, f_send_ok);
    b.push(0x0b);

    let f_handle = m.func(ty_i32_i32_void, &[(13, CORE_I32)], b);
    m.export_func("handle", f_handle);

    let mut cb = CompBuilder::new();
    let empty = cb.empty_instance_type();
    let http_inst_ty = cb.instance_type_with_resources(&["incoming-request", "response-outparam"]);
    let i_http = cb.import_interface(WASI_HTTP_TYPES, http_inst_ty);
    let i_streams = cb.import_interface(WASI_IO_STREAMS, empty);
    let i_clock = cb.import_interface(WASI_CLOCKS_MONOTONIC, empty);
    let i_poll = cb.import_interface(WASI_IO_POLL, empty);
    let i_stdout = cb.import_interface(WASI_CLI_STDOUT, empty);
    let in_req_ty = cb.alias_instance_type(i_http, "incoming-request");
    let outparam_ty = cb.alias_instance_type(i_http, "response-outparam");
    let own_req = cb.own_type(in_req_ty);
    let own_out = cb.own_type(outparam_ty);

    let mut mem_mod = CoreMod::new();
    mem_mod.memory(4);
    mem_mod.export_memory("memory");
    mem_mod.add_ring_realloc(16_384, 240_000);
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
    let c_tsub = cb.lower_iface(i_http, "[method]future-trailers.subscribe", &[]);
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
    let c_chk = cb.lower_iface(i_streams, "[method]output-stream.check-write", &opts);
    let c_wr = cb.lower_iface(i_streams, "[method]output-stream.write", &opts);
    let c_fl = cb.lower_iface(i_streams, "[method]output-stream.flush", &opts);
    let c_bwrite = cb.lower_iface(
        i_streams,
        "[method]output-stream.blocking-write-and-flush",
        &opts,
    );
    let c_bsplice = cb.lower_iface(i_streams, "[method]output-stream.blocking-splice", &opts);
    let c_sub_dur = cb.lower_iface(i_clock, "subscribe-duration", &[]);
    let c_pblock = cb.lower_iface(i_poll, "[method]pollable.block", &[]);
    let c_stdout = cb.lower_iface(i_stdout, "get-stdout", &[]);

    let bag_env = cb.core_instance_from_exports(&[("memory", 0x02, mem)]);
    let bag_http = cb.core_instance_from_exports(&[
        ("req-path", 0x00, c_rpath),
        ("req-consume", 0x00, c_rcons),
        ("in-stream", 0x00, c_istr),
        ("in-finish", 0x00, c_ifin),
        ("tr-sub", 0x00, c_tsub),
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
        ("check-write", 0x00, c_chk),
        ("write", 0x00, c_wr),
        ("flush", 0x00, c_fl),
        ("blocking-write", 0x00, c_bwrite),
        ("blocking-splice", 0x00, c_bsplice),
    ]);
    let bag_clock = cb.core_instance_from_exports(&[("subscribe-duration", 0x00, c_sub_dur)]);
    let bag_poll = cb.core_instance_from_exports(&[("block", 0x00, c_pblock)]);
    let bag_cli = cb.core_instance_from_exports(&[("get-stdout", 0x00, c_stdout)]);

    let cm_main = cb.core_module(&m.finish());
    let ci_main = cb.instantiate_core(
        cm_main,
        &[
            ("env", bag_env),
            ("http", bag_http),
            ("streams", bag_streams),
            ("clock", bag_clock),
            ("poll", bag_poll),
            ("cli", bag_cli),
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
fn worker_panic_stops_all_sibling_workers_without_hanging() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp =
        NativeComponent::from_binary(&engine, &build_domain2_remediation_component()).unwrap();

    // Test both: (A) a spawned worker panicking (`wtime-http-worker-*`), and (B) worker 0 panicking.
    for panic_on_spawned in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let panicked_once = Arc::new(AtomicBool::new(false));
        let panicked_srv = Arc::clone(&panicked_once);
        let srv_engine = engine.clone();
        let srv_comp = comp.clone();
        let srv_thread = thread::spawn(move || {
            let cfg = HttpServerConfig {
                workers: 4,
                keep_alive_timeout: Duration::from_secs(10),
                read_timeout: Duration::from_secs(10),
                ..HttpServerConfig::default()
            };
            serve_wasi_http(&srv_engine, &srv_comp, listener, cfg, move || {
                let is_spawned = thread::current()
                    .name()
                    .is_some_and(|n| n.starts_with("wtime-http-worker-"));
                if is_spawned == panic_on_spawned && !panicked_srv.swap(true, Ordering::AcqRel) {
                    panic!("simulated worker panic (spawned={panic_on_spawned})");
                }
                WasiHostCtxBuilder::new().build()
            })
        });

        // Keep an idle connection open so sibling workers also have active idle waiters.
        let _idle = TcpStream::connect(addr).unwrap();
        let start = Instant::now();
        // Send requests until the targeted worker accepts one and panics.
        for _ in 0..64 {
            if panicked_once.load(Ordering::Acquire) {
                break;
            }
            if let Ok(mut c) = TcpStream::connect(addr) {
                let _ = c.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = c
                    .write_all(b"GET /ok HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
                let mut sink = [0u8; 256];
                let _ = c.read(&mut sink);
            }
        }
        assert!(
            panicked_once.load(Ordering::Acquire),
            "expected targeted worker (spawned={panic_on_spawned}) to handle a request and panic"
        );

        let join_res = srv_thread.join();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "sibling workers hung after worker panic (spawned={panic_on_spawned}): {elapsed:?}"
        );
        if panic_on_spawned {
            let err = join_res
                .expect("main server thread should return Err rather than unwinding")
                .expect_err("panicked spawned worker must return Err");
            assert!(
                err.to_string().contains("panicked"),
                "expected panic error message, got: {err}"
            );
        } else {
            assert!(
                join_res.is_err(),
                "worker 0 panic should unwind promptly after stopping all siblings"
            );
        }
    }
}

#[test]
fn incoming_body_finish_discards_over_64kib_unread_body_and_delivers_trailers() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp =
        NativeComponent::from_binary(&engine, &build_domain2_remediation_component()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_engine = engine.clone();
    let srv_thread = thread::spawn(move || {
        let cfg = HttpServerConfig {
            wasi_config: WasiP2Config::new().with_max_http_body_bytes(256 * 1024),
            max_requests: Some(2),
            read_timeout: Duration::from_secs(5),
            keep_alive_timeout: Duration::from_secs(5),
            ..HttpServerConfig::default()
        };
        serve_wasi_http(&srv_engine, &comp, listener, cfg, || {
            WasiHostCtxBuilder::new().build()
        })
        .unwrap();
    });

    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut client = StreamingHttpClient::new(stream);

    // Send 128 KiB (> STREAM_BODY_HIGH_WATER = 64 KiB) chunked body + trailer to `/f`.
    client
        .stream
        .write_all(b"POST /f HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n")
        .unwrap();
    let chunk = vec![b'Z'; 16 * 1024];
    for _ in 0..8 {
        client
            .stream
            .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
            .unwrap();
        client.stream.write_all(&chunk).unwrap();
        client.stream.write_all(b"\r\n").unwrap();
    }
    client
        .stream
        .write_all(b"0\r\nX-Finish-Trailer: arrived\r\n\r\n")
        .unwrap();
    client.stream.flush().unwrap();

    let (h1, b1) = client.read_content_length_response();
    assert!(h1.starts_with("HTTP/1.1 200 OK\r\n"), "h1: {h1}");
    assert_eq!(
        b1, b"tr=1",
        "expected future-trailers to resolve after discarding >64 KiB body"
    );

    // Verify Keep-Alive remains synchronized for a follow-up request on the same socket.
    client
        .stream
        .write_all(b"GET /ok HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    client.stream.flush().unwrap();
    let (h2, b2) = client.read_content_length_response();
    assert!(h2.starts_with("HTTP/1.1 200 OK\r\n"), "h2: {h2}");
    assert_eq!(b2, b"ok");

    srv_thread.join().unwrap();
}

#[test]
fn early_response_finish_keeps_delivering_live_request_body_and_trailers_to_handler() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp =
        NativeComponent::from_binary(&engine, &build_domain2_remediation_component()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let stdout_pipe = MemoryPipe::new();
    let pipe_srv = stdout_pipe.clone();

    let srv_engine = engine.clone();
    let srv_thread = thread::spawn(move || {
        let cfg = HttpServerConfig {
            wasi_config: WasiP2Config::new().with_max_http_body_bytes(256 * 1024),
            max_requests: Some(1),
            read_timeout: Duration::from_secs(5),
            ..HttpServerConfig::default()
        };
        serve_wasi_http(&srv_engine, &comp, listener, cfg, move || {
            WasiHostCtxBuilder::new()
                .stdout_pipe(pipe_srv.clone())
                .build()
        })
        .unwrap();
    });

    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut client = StreamingHttpClient::new(stream);

    // Send request head + first 8 KiB chunk.
    client
        .stream
        .write_all(b"POST /e HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n")
        .unwrap();
    let chunk = vec![b'E'; 8192];
    client.stream.write_all(b"2000\r\n").unwrap();
    client.stream.write_all(&chunk).unwrap();
    client.stream.write_all(b"\r\n").unwrap();
    client.stream.flush().unwrap();

    // Guest finishes and transmits buffered `200 OK` ("early-ok") BEFORE reading request body!
    let (h, b) = client.read_content_length_response();
    assert!(h.starts_with("HTTP/1.1 200 OK\r\n"), "h: {h}");
    assert_eq!(b, b"early-ok");

    // Client now sends remaining 10 chunks (total 11 * 8192 = 90112 = 0x16000 bytes) + trailer.
    for _ in 0..10 {
        client.stream.write_all(b"2000\r\n").unwrap();
        client.stream.write_all(&chunk).unwrap();
        client.stream.write_all(b"\r\n").unwrap();
    }
    client
        .stream
        .write_all(b"0\r\nX-Late-Trailer: ok\r\n\r\n")
        .unwrap();
    client.stream.flush().unwrap();

    srv_thread.join().unwrap();
    let observed = stdout_pipe.contents_string();
    assert_eq!(
        observed, "bytes=00016000;tr=1",
        "guest handler must receive full request body + trailers even after early response finish"
    );
}

#[test]
fn dropped_unfinished_body_head_errors_framing_precedence_and_cumulative_read_timeout() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp =
        NativeComponent::from_binary(&engine, &build_domain2_remediation_component()).unwrap();

    // (A) Dropped/unfinished outgoing-body before headers commit -> 500 (never 200 OK).
    // (B) Dropped/unfinished outgoing-body after streaming headers commit -> truncated (no 0\r\n\r\n).
    // (C) HEAD hitting guest no-response error -> 500 with ZERO body bytes.
    // (D) HEAD hitting `make_ctx` error -> 500 with ZERO body bytes.
    // (E) Oversized chunked POST where guest ignores read error and sets 200 OK -> 413 precedence.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let fail_ctx = Arc::new(AtomicBool::new(false));
        let fail_ctx_srv = Arc::clone(&fail_ctx);

        let srv_engine = engine.clone();
        let srv_comp = comp.clone();
        let srv_thread = thread::spawn(move || {
            let cfg = HttpServerConfig {
                wasi_config: WasiP2Config::new().with_max_http_body_bytes(1024),
                max_requests: Some(5),
                read_timeout: Duration::from_secs(5),
                ..HttpServerConfig::default()
            };
            serve_wasi_http_fallible(&srv_engine, &srv_comp, listener, cfg, move || {
                if fail_ctx_srv.load(Ordering::Acquire) {
                    return Err(wtime_component_host::component_err(
                        wtime_component_host::ComponentError::canon("simulated make_ctx failure"),
                    ));
                }
                Ok(WasiHostCtxBuilder::new().build())
            })
            .unwrap();
        });

        // (A) Uncommitted dropped outgoing-body -> 500
        {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.write_all(b"GET /u HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).unwrap();
            assert!(
                resp.starts_with("HTTP/1.1 500 "),
                "uncommitted unfinished outgoing-body must return 500, got: {resp}"
            );
            assert!(
                !resp.contains("partial"),
                "partial body must not be serialized as a complete response: {resp}"
            );
        }

        // (B) Streaming dropped outgoing-body -> truncated without terminating 0\r\n\r\n
        {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.write_all(b"GET /d HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).unwrap();
            assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "resp: {resp}");
            assert!(resp.contains("chunk1"), "resp: {resp}");
            assert!(
                !resp.contains("0\r\n\r\n"),
                "aborted chunked stream must NEVER emit terminating 0-chunk: {resp}"
            );
        }

        // (C) HEAD hitting handler error (no response-outparam set) -> 500 with empty body
        {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.write_all(b"HEAD /n HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).unwrap();
            let text = String::from_utf8(resp).unwrap();
            assert!(text.starts_with("HTTP/1.1 500 "), "HEAD err: {text}");
            assert!(
                text.ends_with("\r\n\r\n"),
                "HEAD error response must emit zero body bytes, got: {text:?}"
            );
        }

        // (E) Oversized chunked POST where guest ignores read error and sets 200 OK -> 413!
        {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let big = vec![b'X'; 2048];
            let mut req =
                b"POST /i HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n"
                    .to_vec();
            req.extend_from_slice(format!("{:x}\r\n", big.len()).as_bytes());
            req.extend_from_slice(&big);
            req.extend_from_slice(b"\r\n0\r\n\r\n");
            let _ = s.write_all(&req);
            let _ = s.flush();
            let mut resp = String::new();
            s.read_to_string(&mut resp).unwrap();
            assert!(
                resp.starts_with("HTTP/1.1 413 "),
                "known incoming 413 error must override uncommitted guest 200 OK, got: {resp}"
            );
            assert!(resp.to_ascii_lowercase().contains("connection: close\r\n"));
        }

        // (D) HEAD hitting `make_ctx` error -> 500 with empty body
        fail_ctx.store(true, Ordering::Release);
        {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.write_all(b"HEAD /ctx-err HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).unwrap();
            let text = String::from_utf8(resp).unwrap();
            assert!(
                text.starts_with("HTTP/1.1 500 "),
                "HEAD make_ctx err: {text}"
            );
            assert!(
                text.ends_with("\r\n\r\n"),
                "HEAD make_ctx error must emit zero body bytes, got: {text:?}"
            );
        }

        srv_thread.join().unwrap();
    }

    // (F) Cumulative per-request `read_timeout` stops a trickle body client past `read_timeout`.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_engine = engine.clone();
        let srv_thread = thread::spawn(move || {
            let cfg = HttpServerConfig {
                max_requests: Some(1),
                read_timeout: Duration::from_millis(250),
                write_timeout: Duration::from_secs(2),
                ..HttpServerConfig::default()
            };
            serve_wasi_http(&srv_engine, &comp, listener, cfg, || {
                WasiHostCtxBuilder::new().build()
            })
            .unwrap();
        });

        let start = Instant::now();
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(b"POST /i HTTP/1.1\r\nHost: localhost\r\nContent-Length: 40\r\n\r\n")
            .unwrap();
        s.flush().unwrap();
        // Trickle 1 byte every 50ms: without cumulative deadline this would take 2000ms+.
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(50));
            if s.write_all(b"a").is_err() || s.flush().is_err() {
                break;
            }
            if start.elapsed() > Duration::from_millis(900) {
                break;
            }
        }
        srv_thread.join().unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(1200),
            "trickle body client bypassed cumulative read_timeout: {elapsed:?}"
        );
    }
}

#[test]
fn trailers_validation_check_write_cap_and_blocking_splice_destination_first() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp =
        NativeComponent::from_binary(&engine, &build_domain2_remediation_component()).unwrap();

    // (A) Prohibited trailer (`/p`), committed Content-Length + trailer (`/c`), and declared
    //     `Trailer` + `Content-Length` preferring chunked (`/t`).
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let pipe = MemoryPipe::new();
        let pipe_srv = pipe.clone();
        let srv_engine = engine.clone();
        let srv_comp = comp.clone();
        let srv_thread = thread::spawn(move || {
            let cfg = HttpServerConfig {
                max_requests: Some(3),
                read_timeout: Duration::from_secs(5),
                ..HttpServerConfig::default()
            };
            serve_wasi_http(&srv_engine, &srv_comp, listener, cfg, move || {
                WasiHostCtxBuilder::new()
                    .stdout_pipe(pipe_srv.clone())
                    .build()
            })
            .unwrap();
        });

        // 1. Prohibited trailer ("content-length") -> outgoing-body.finish returns Err + HTTP 500
        {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.write_all(b"GET /p HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).unwrap();
            assert!(
                resp.starts_with("HTTP/1.1 500 "),
                "prohibited trailer must abort uncommitted response with 500, got: {resp}"
            );
            assert_eq!(
                pipe.contents_string(),
                "fin_err=1",
                "outgoing-body.finish must return Err on prohibited trailer"
            );
        }

        // 2. Committed fixed Content-Length + trailers -> outgoing-body.finish returns Err
        {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.write_all(b"GET /c HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            let mut resp = String::new();
            s.read_to_string(&mut resp).unwrap();
            assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "resp: {resp}");
            assert!(resp.to_ascii_lowercase().contains("content-length: 5\r\n"));
            assert_eq!(
                pipe.contents_string(),
                "fin_err=1cl_err=1",
                "outgoing-body.finish must return Err when trailers supplied on committed Content-Length"
            );
        }

        // 3. Declared `Trailer: x-check` + `Content-Length: 5` -> server prefers chunked & emits trailer
        {
            let stream = TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut client = StreamingHttpClient::new(stream);
            client
                .stream
                .write_all(b"GET /t HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .unwrap();
            client.stream.flush().unwrap();
            let head = client.read_head();
            let head_lc = head.to_ascii_lowercase();
            assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "head: {head}");
            assert!(
                head_lc.contains("transfer-encoding: chunked\r\n"),
                "declared Trailer header must select chunked framing: {head}"
            );
            assert!(
                !head_lc.contains("content-length:"),
                "chunked response must not also emit Content-Length: {head}"
            );
            let (c1, _) = client.read_next_chunk();
            assert_eq!(c1.as_deref(), Some(&b"hello"[..]));
            let (end, trailers) = client.read_next_chunk();
            assert!(end.is_none());
            assert!(
                trailers
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case("x-check: ok")),
                "expected x-check trailer, got: {trailers:?}"
            );
        }

        srv_thread.join().unwrap();
    }

    // (B) `max_http_body_bytes` terminal `check-write` error while `flush` & `finish` still work (`/m`).
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let pipe = MemoryPipe::new();
        let pipe_srv = pipe.clone();
        let srv_engine = engine.clone();
        let srv_comp = comp.clone();
        let srv_thread = thread::spawn(move || {
            let cfg = HttpServerConfig {
                wasi_config: WasiP2Config::new().with_max_http_body_bytes(16),
                max_requests: Some(1),
                read_timeout: Duration::from_secs(5),
                ..HttpServerConfig::default()
            };
            serve_wasi_http(&srv_engine, &srv_comp, listener, cfg, move || {
                WasiHostCtxBuilder::new()
                    .stdout_pipe(pipe_srv.clone())
                    .build()
            })
            .unwrap();
        });

        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut client = StreamingHttpClient::new(stream);
        client
            .stream
            .write_all(b"GET /m HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let (head, body) = client.read_content_length_response();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "head: {head}");
        assert_eq!(body, b"0123456789abcdef");

        srv_thread.join().unwrap();
        assert_eq!(
            pipe.contents_string(),
            "cw=1:0;fl=0;fn=0",
            "check-write at max_http_body_bytes must return Err(last-operation-failed) while flush & finish succeed"
        );
    }

    // (C) `blocking-splice` checks destination permit/error first without consuming extra source bytes (`/s`).
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let pipe = MemoryPipe::new();
        let pipe_srv = pipe.clone();
        let srv_engine = engine.clone();
        let srv_thread = thread::spawn(move || {
            let cfg = HttpServerConfig {
                wasi_config: WasiP2Config::new().with_max_http_body_bytes(16),
                max_requests: Some(1),
                read_timeout: Duration::from_secs(5),
                ..HttpServerConfig::default()
            };
            serve_wasi_http(&srv_engine, &comp, listener, cfg, move || {
                WasiHostCtxBuilder::new()
                    .stdout_pipe(pipe_srv.clone())
                    .build()
            })
            .unwrap();
        });

        let stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut client = StreamingHttpClient::new(stream);
        client
            .stream
            .write_all(
                b"POST /s HTTP/1.1\r\nHost: localhost\r\nContent-Length: 16\r\nConnection: close\r\n\r\n0123456789abcdef",
            )
            .unwrap();
        client.stream.flush().unwrap();
        let head = client.read_head();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "head: {head}");
        let mut body = Vec::new();
        while let (Some(c), _) = client.read_next_chunk() {
            body.extend_from_slice(&c);
        }
        assert_eq!(body, b"chunk10123456789");

        srv_thread.join().unwrap();
        assert_eq!(
            pipe.contents_string(),
            "s1=0a;s2=1;rem=06",
            "blocking-splice must cap to destination permit (10) and fail when full without consuming remaining 6 source bytes"
        );
    }
}
